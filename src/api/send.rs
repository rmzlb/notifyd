use crate::{middleware, AppState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

// ─── Auth helper ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Project {
    pub id: String,
    #[allow(dead_code)]
    pub rate_limit: u32,
    pub channels: Vec<String>,
}

pub fn extract_api_key(headers: &HeaderMap) -> &str {
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        })
        .unwrap_or("")
        .trim()
}

/// The project of a request, within its rate limit.
pub async fn extract_project(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Project, (StatusCode, Json<Value>)> {
    let project = find_project(state, extract_api_key(headers)).await?;
    if !state
        .rate_limiter
        .check(&project.id, project.rate_limit)
        .await
    {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": "Rate limit exceeded"})),
        ));
    }
    Ok(project)
}

/// The project that holds this key. Costs it nothing of its rate limit.
pub async fn find_project(
    state: &AppState,
    api_key: &str,
) -> Result<Project, (StatusCode, Json<Value>)> {
    if api_key.is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Missing API key (X-Api-Key header)"})),
        ));
    }

    // 1. Check TOML config (fast path, constant-time compare)
    for (id, proj) in &state.config.projects {
        if constant_time_eq(proj.api_key.as_bytes(), api_key.as_bytes()) {
            return Ok(Project {
                id: id.clone(),
                rate_limit: 600,
                channels: proj.channels.clone(),
            });
        }
    }

    // 2. Check DB (hash the incoming key and compare against stored hashes)
    // BUG FIX #3: Never compare plaintext API keys in SQL
    let api_key_hash = crate::api::projects::hash_key(api_key);
    let row: Option<(String, Option<i32>, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT id, rate_limit_per_min, channels FROM projects WHERE api_key_hash = $1 OR secondary_api_key_hash = $1"
    )
    .bind(&api_key_hash)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "DB error"}))))?;

    let (id, rate_limit, channels) = row.ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid API key"})),
        )
    })?;
    Ok(Project {
        id,
        rate_limit: rate_limit.unwrap_or(600) as u32,
        channels: channels.unwrap_or_default(),
    })
}

/// Constant-time byte comparison to prevent timing attacks on API key validation
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ─── Request types ────────────────────────────────────────────────────────────

/// `reply_to` of a send: one address, or several that all receive the reply.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ReplyTo {
    One(String),
    Many(Vec<String>),
}

impl ReplyTo {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            ReplyTo::One(address) => vec![address],
            ReplyTo::Many(addresses) => addresses,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SendRequest {
    pub channel: Option<String>,
    pub channels: Option<Vec<String>>,
    pub to: Option<String>,
    pub subscriber_id: Option<String>,
    pub template: Option<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub body_html: Option<String>,
    pub vars: Option<Value>,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub idempotency_key: Option<String>,
    pub icon: Option<String>,
    pub url: Option<String>,
    /// Optional MIME headers to attach to the outgoing email. Forwarded
    /// to the email connector via `metadata.email_headers`. Used for
    /// List-Unsubscribe / List-Unsubscribe-Post (RFC 8058) and similar.
    /// Format: `{ "Header-Name": "value", ... }`.
    pub email_headers: Option<Value>,
    /// Optional Resend tags for dashboard categorization & filtering.
    /// Format: `[ {"name":"category","value":"campaign"}, ... ]`.
    /// See https://resend.com/docs/api-reference/emails/send-email#body-parameters
    pub tags: Option<Value>,
    /// Optional email attachments. Forwarded to the email connector via
    /// `metadata.attachments`. Resend's single-send `/emails` endpoint
    /// supports these natively; the `/emails/batch` endpoint does NOT, so
    /// the worker routes any email carrying attachments through the
    /// single-send path. Format:
    /// `[ {"filename": "facture.pdf", "content": "<base64>", "content_type": "application/pdf"} ]`.
    pub attachments: Option<Value>,
    /// Carbon-copy recipients for email deliveries. These are part of the
    /// durable job payload so retries preserve the exact envelope.
    pub cc: Option<Vec<String>>,
    /// Address that receives replies to the email: one, or a list (Resend only).
    pub reply_to: Option<ReplyTo>,
    /// Display name of the sender for this email only ("Centre Foch"). The
    /// address stays the project's: only its domain is verified.
    pub from_name: Option<String>,
    /// Local part of the sender address for this email only ("cdmf" gives
    /// cdmf@<project domain>). The domain stays the project's.
    pub from_local_part: Option<String>,
    /// Queue priority: `"critical"` (10), `"high"` (30), `"normal"` (50,
    /// default), `"low"` (70), `"bulk"` (80) or a number 0–100. Lower goes
    /// first. Transactional traffic keeps the default; marketing uses `bulk`.
    pub priority: Option<Value>,
    /// Send window override: `{start, end, tz?, days?, applies_to?}` or
    /// `false` to bypass the project's window for this request.
    pub send_window: Option<Value>,
    /// Subscriber-facing stream ("tips", "billing"); falls back to the
    /// template's topic. Preferences can opt out of it per channel.
    pub topic: Option<String>,
    /// Open/click tracking for this email: `false`, or `{"opens": bool, "clicks": bool}`.
    /// Can only narrow what the project allows.
    pub track: Option<Value>,
    /// Push extras: `{"badge", "sound", "thread_id", "category", "collapse_id",
    /// "mutable_content", "background", "ttl_secs", "data"}` (see connectors/apns.rs).
    pub push: Option<Value>,
    /// Chat extras: `{"text", "telegram_thread_id"}` (see connectors/chat.rs).
    /// `text` replaces the built message; `telegram_thread_id` targets a topic
    /// of a Telegram forum group, which Telegram silently ignores when absent
    /// by posting to General instead of failing.
    pub chat: Option<Value>,
    /// SMS extras: `{"from"}`. `from` replaces the instance's `SMS_FROM` for
    /// this message, so one project can send under several identities (one
    /// per shop, clinic…). See `connectors::sms::valid_sender`.
    pub sms: Option<Value>,
    /// RCS extras: `{"from", "replies", "dial", "suggestions", "card", "carousel", "file_url", "body"}`
    /// (see `connectors/rcs.rs`).
    pub rcs: Option<Value>,
    /// Marks a message the subscriber cannot decline: password reset, magic
    /// link, email verification, order receipt, security alert. Subscription
    /// preferences (topic, workflow, channel and global opt-outs) are skipped
    /// at enqueue *and* at send, so an opt-out can never lock somebody out of
    /// their own account. Suppressions still apply: a hard bounce or a spam
    /// complaint keeps blocking the address, because that is a deliverability
    /// signal, not a choice. Never set this on marketing — `/v1/batch` does
    /// not accept it at all.
    pub transactional: Option<bool>,
}

/// Effective send window for a request: the request's own object wins,
/// `false` disables, otherwise the project's `settings.send_window`.
pub async fn effective_send_window(
    state: &Arc<AppState>,
    project_id: &str,
    requested: Option<&Value>,
) -> Result<Option<crate::send_window::SendWindow>, String> {
    match requested {
        Some(Value::Bool(false)) => return Ok(None),
        Some(v) if v.is_object() => {
            return crate::send_window::SendWindow::parse(v)
                .map(Some)
                .map_err(|e| e.to_string())
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err("send_window must be an object or false".to_string()),
    }
    let settings: Option<Value> = sqlx::query_scalar("SELECT settings FROM projects WHERE id = $1")
        .bind(project_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    match settings.as_ref().and_then(|s| s.get("send_window")) {
        Some(v) if v.is_object() => crate::send_window::SendWindow::parse(v)
            .map(Some)
            .map_err(|e| format!("project send_window is invalid: {e}")),
        _ => Ok(None),
    }
}

/// Recipient timezone from the subscriber record, when the job names one.
pub async fn subscriber_timezone(
    state: &Arc<AppState>,
    project_id: &str,
    subscriber_id: Option<&str>,
) -> Option<String> {
    let id = subscriber_id?;
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT timezone FROM subscribers WHERE project_id = $1 AND id = $2",
    )
    .bind(project_id)
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Apply the window to a job's schedule. Marketing jobs always obey it;
/// other jobs only when the window says `applies_to: all`.
pub fn windowed_schedule(
    window: Option<&crate::send_window::SendWindow>,
    scheduled_at: DateTime<Utc>,
    marketing: bool,
    recipient_tz: Option<&str>,
) -> DateTime<Utc> {
    match window {
        Some(w) if marketing || w.applies_to_all => w.next_allowed(scheduled_at, recipient_tz),
        _ => scheduled_at,
    }
}

/// Resolve the `priority` request field to the 0–100 column value.
pub fn resolve_priority(value: Option<&Value>, default: i16) -> Result<i16, String> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|p| (0..=100).contains(p))
            .map(|p| p as i16)
            .ok_or_else(|| "priority must be an integer between 0 and 100".to_string()),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "critical" => Ok(PRIORITY_CRITICAL),
            "high" => Ok(PRIORITY_HIGH),
            "normal" => Ok(PRIORITY_NORMAL),
            "low" => Ok(PRIORITY_LOW),
            "bulk" => Ok(PRIORITY_BULK),
            other => other
                .parse::<i64>()
                .ok()
                .filter(|p| (0..=100).contains(p))
                .map(|p| p as i16)
                .ok_or_else(|| {
                    "priority must be critical, high, normal, low, bulk or 0–100".to_string()
                }),
        },
        Some(_) => Err("priority must be a string or a number".to_string()),
    }
}

/// Marketing traffic identified by its provider tag defaults to `bulk`, so
/// clients that already tag campaigns get the priority lane for free.
pub fn default_priority_from_tags(tags: Option<&Value>) -> i16 {
    let is_marketing = tags
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().any(|tag| {
                tag.get("name").and_then(Value::as_str) == Some("category")
                    && matches!(
                        tag.get("value").and_then(Value::as_str),
                        Some("campaign") | Some("marketing") | Some("newsletter") | Some("bulk")
                    )
            })
        })
        .unwrap_or(false);
    if is_marketing {
        PRIORITY_BULK
    } else {
        PRIORITY_NORMAL
    }
}

pub const PRIORITY_CRITICAL: i16 = 10;
pub const PRIORITY_HIGH: i16 = 30;
pub const PRIORITY_NORMAL: i16 = 50;
pub const PRIORITY_LOW: i16 = 70;
pub const PRIORITY_BULK: i16 = 80;

#[derive(Debug, Deserialize)]
pub struct BatchRequest {
    pub channel: Option<String>,
    pub channels: Option<Vec<String>>,
    /// Explicit recipients. Either this or `segment`.
    #[serde(default)]
    pub subscribers: Vec<String>,
    /// Every subscriber matching a filter (see `segments.rs`). Either this or `subscribers`.
    pub segment: Option<crate::segments::Segment>,
    pub template: Option<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub body_html: Option<String>,
    pub vars: Option<Value>,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub icon: Option<String>,
    pub url: Option<String>,
    /// Same values as on `/v1/send`. A fan-out is marketing by default:
    /// `bulk` (80) unless the caller says otherwise.
    pub priority: Option<Value>,
    /// Dedupes the whole fan-out: the key is declined per subscriber and
    /// channel (`<key>-<subscriber>-<channel>`), so replaying the call
    /// creates no second job for anyone already queued or sent.
    pub idempotency_key: Option<String>,
    /// Send window override, see `/v1/send`.
    pub send_window: Option<Value>,
    /// Topic of the campaign, see `/v1/send`.
    pub topic: Option<String>,
    /// Tracking override, see `/v1/send`.
    pub track: Option<Value>,
    /// Rejected here on purpose. A fan-out is marketing by definition, and
    /// `transactional` disables the opt-out check — accepting it on a batch
    /// would be a way to mail people who declined. Without this field serde
    /// would drop it silently and the caller would believe it worked.
    pub transactional: Option<bool>,
    /// Push extras, see `/v1/send`.
    pub push: Option<Value>,
    /// Chat extras, see `/v1/send`.
    pub chat: Option<Value>,
    /// SMS extras, see `/v1/send`.
    pub sms: Option<Value>,
    /// RCS extras, see `/v1/send`.
    pub rcs: Option<Value>,
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

pub async fn send_notification(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SendRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project = extract_project(&state, &headers).await?;

    // Audit
    tokio::spawn({
        let pool = state.pool.clone();
        let pid = project.id.clone();
        async move {
            middleware::audit(&pool, &pid, "api_key", "send", None, None).await;
        }
    });

    let channels: Vec<String> = req.channels.clone().unwrap_or_else(|| {
        req.channel
            .as_deref()
            .unwrap_or("in_app")
            .split(',')
            .map(|s| s.trim().to_string())
            .collect()
    });

    if !project.channels.is_empty() {
        for ch in &channels {
            if !project.channels.iter().any(|allowed| allowed == ch) {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "channel_not_allowed",
                        "message": format!("Project '{}' is not allowed to send on channel '{}'", project.id, ch),
                    })),
                ));
            }
        }
    }

    if req.to.is_none() && req.subscriber_id.is_none() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "Missing 'to' or 'subscriber_id'"})),
        ));
    }
    let sms = req
        .sms
        .as_ref()
        .map(validate_sms_extras)
        .transpose()
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let sms_from = sms
        .as_ref()
        .and_then(|sms| sms.get("from"))
        .and_then(Value::as_str);
    let rcs = req
        .rcs
        .as_ref()
        .map(crate::connectors::rcs::validate_extras)
        .transpose()
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let rcs_from = rcs
        .as_ref()
        .and_then(|rcs| rcs.get("from"))
        .and_then(Value::as_str);
    // Without `to`, each channel takes its address from the subscriber record
    // (email, phone, data.telegram_chat_id…); in_app and push use the id.
    let addresses = match (&req.to, req.subscriber_id.as_deref()) {
        (None, Some(sub)) => crate::addresses::load(&state.pool, &project.id, &[sub.to_string()])
            .await
            .map_err(|e| {
                (StatusCode::INTERNAL_SERVER_ERROR, {
                    tracing::error!("DB error: {}", e);
                    Json(json!({"error": "Internal server error"}))
                })
            })?
            .remove(sub),
        _ => None,
    };
    let mut skipped: Vec<Value> = Vec::new();
    let mut refusals: Vec<String> = Vec::new();
    let mut recipients: Vec<(String, String)> = Vec::with_capacity(channels.len());
    for channel in &channels {
        // Queued, it would only fail in the worker while the caller took the
        // 200 for a send.
        let sender_override = match channel.as_str() {
            "sms" => sms_from,
            "rcs" => rcs_from,
            _ => None,
        };
        if let Some(reason) =
            state
                .config
                .connectors
                .project_refusal(&project.id, channel, sender_override)
        {
            tracing::warn!("project {} asked for {}: {}", project.id, channel, reason);
            skipped.push(json!({ "channel": channel, "reason": reason }));
            refusals.push(reason);
            continue;
        }
        let address = match (&req.to, &addresses, req.subscriber_id.as_deref()) {
            (Some(to), _, _) => Some(to.clone()),
            (None, Some(sub), _) => sub.for_channel(channel),
            (None, None, Some(id)) => {
                let needs_address = crate::connectors::Channel::from_str(channel)
                    .map(|c| c.needs_address())
                    .unwrap_or(true);
                if needs_address {
                    None
                } else {
                    Some(id.to_string())
                }
            }
            (None, None, None) => None,
        };
        match address {
            Some(a) => recipients.push((channel.clone(), a)),
            None => skipped.push(json!({
                "channel": channel,
                "reason": if addresses.is_none() && req.subscriber_id.is_some() {
                    format!("unknown subscriber '{}'", req.subscriber_id.as_deref().unwrap_or_default())
                } else {
                    crate::addresses::missing_reason(channel)
                },
            })),
        }
    }
    let channels: Vec<String> = recipients.iter().map(|(c, _)| c.clone()).collect();
    let email_recipient = recipients
        .iter()
        .find(|(c, _)| c == "email")
        .map(|(_, a)| a.clone())
        .unwrap_or_default();

    let reply_to_requested = req
        .reply_to
        .clone()
        .map(ReplyTo::into_vec)
        .unwrap_or_default();
    let (cc, reply_to) = validate_email_envelope(
        &channels,
        &email_recipient,
        req.cc.as_deref(),
        &reply_to_requested,
        &state.config.connectors.email_providers(),
    )
    .map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    let from_name = validate_sender_name(&channels, req.from_name.as_deref()).map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    let from_local_part = validate_sender_local_part(&channels, req.from_local_part.as_deref())
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;

    let priority = resolve_priority(
        req.priority.as_ref(),
        default_priority_from_tags(req.tags.as_ref()),
    )
    .map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    let window = effective_send_window(&state, &project.id, req.send_window.as_ref())
        .await
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let recipient_tz = subscriber_timezone(&state, &project.id, req.subscriber_id.as_deref()).await;
    let topic = crate::topics::resolve(
        &state.pool,
        &project.id,
        req.topic.as_deref(),
        req.template.as_deref(),
    )
    .await
    .map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    // Opt-outs are honoured at enqueue: no job is created for a channel the
    // subscriber declined (the worker re-checks, so a change of mind between
    // enqueue and send still counts). A transactional message skips the
    // preference check entirely: an opt-out must not be able to withhold a
    // password reset or an order receipt.
    let transactional = req.transactional.unwrap_or(false);
    let channels: Vec<String> = match req.subscriber_id.as_deref() {
        // Undeclinable: skip the preference lookup entirely rather than load
        // rows we are not allowed to act on.
        Some(_) if transactional => channels,
        Some(sub) => {
            let prefs = crate::topics::load_rows(&state.pool, &project.id, &[sub.to_string()])
                .await
                .map_err(|e| {
                    (StatusCode::INTERNAL_SERVER_ERROR, {
                        tracing::error!("DB error: {}", e);
                        Json(json!({"error": "Internal server error"}))
                    })
                })?;
            let rows = prefs.get(sub).map(Vec::as_slice).unwrap_or(&[]);
            permitted_channels(
                channels,
                rows,
                topic.as_deref(),
                req.template.as_deref(),
                transactional,
                &mut skipped,
            )
        }
        None => channels,
    };
    if channels.is_empty() && !refusals.is_empty() {
        return Err(channel_not_configured(&refusals, skipped));
    }
    let marketing =
        priority >= PRIORITY_BULK || default_priority_from_tags(req.tags.as_ref()) == PRIORITY_BULK;
    let scheduled_at = windowed_schedule(
        window.as_ref(),
        req.scheduled_at.unwrap_or_else(Utc::now),
        marketing,
        recipient_tz.as_deref(),
    );

    let mut payload = json!({
        "subject": req.subject,
        "body": req.body,
        "body_html": req.body_html,
        "icon": req.icon.as_deref().unwrap_or("bell"),
        "url": req.url,
    });

    // Forward optional MIME headers (List-Unsubscribe etc.) into the job
    // payload so the email connector picks them up via `metadata.email_headers`.
    if let Some(headers) = &req.email_headers {
        if let Some(p) = payload.as_object_mut() {
            p.insert("email_headers".to_string(), headers.clone());
        }
    }

    // Forward Resend tags (categorize emails: transactional / campaign / test).
    if let Some(tags) = &req.tags {
        if let Some(p) = payload.as_object_mut() {
            p.insert("tags".to_string(), tags.clone());
        }
    }

    // Forward email attachments (base64). The connector adds them to the
    // Resend single-send body; the worker keeps attachment-bearing emails
    // out of the batch path (Resend batch doesn't support attachments).
    if let Some(attachments) = &req.attachments {
        if let Some(p) = payload.as_object_mut() {
            p.insert("attachments".to_string(), attachments.clone());
        }
    }

    if !cc.is_empty() {
        if let Some(p) = payload.as_object_mut() {
            p.insert("cc".to_string(), json!(cc));
        }
    }

    // One address stays a string in the job, as before; several are a list.
    if !reply_to.is_empty() {
        if let Some(p) = payload.as_object_mut() {
            let value = match reply_to.as_slice() {
                [one] => json!(one),
                several => json!(several),
            };
            p.insert("reply_to".to_string(), value);
        }
    }

    if let Some(from_name) = from_name {
        if let Some(p) = payload.as_object_mut() {
            p.insert("from_name".to_string(), json!(from_name));
        }
    }

    if let Some(from_local_part) = from_local_part {
        if let Some(p) = payload.as_object_mut() {
            p.insert("from_local_part".to_string(), json!(from_local_part));
        }
    }

    if let Some(track) = &req.track {
        if let Some(p) = payload.as_object_mut() {
            p.insert("track".to_string(), track.clone());
        }
    }

    if let Some(push) = &req.push {
        if let Some(p) = payload.as_object_mut() {
            p.insert("push".to_string(), push.clone());
        }
    }

    if let Some(chat) = &req.chat {
        if let Some(p) = payload.as_object_mut() {
            p.insert("chat".to_string(), chat.clone());
        }
    }

    // Always present, so a `vars.sms` / `vars.rcs` merged below cannot stand
    // in for the validated extras.
    if let Some(p) = payload.as_object_mut() {
        p.insert("sms".to_string(), sms.unwrap_or(Value::Null));
        p.insert("rcs".to_string(), rcs.unwrap_or(Value::Null));
    }

    // Durable: the worker re-checks preferences when it claims the job, so the
    // exemption has to survive in the payload or the send would still be
    // skipped one step later.
    if transactional {
        if let Some(p) = payload.as_object_mut() {
            p.insert("transactional".to_string(), json!(true));
        }
    }

    if let Some(vars) = &req.vars {
        if let (Some(p), Some(v)) = (payload.as_object_mut(), vars.as_object()) {
            p.insert("vars".to_string(), vars.clone());
            for (k, val) in v {
                // A template variable is not a sender: `from_name` and
                // `from_local_part` only come from the validated request fields.
                if k == "from_name" || k == "from_local_part" {
                    continue;
                }
                p.entry(k).or_insert(val.clone());
            }
        }
    }

    let mut job_ids: Vec<Uuid> = Vec::new();

    for channel in &channels {
        let recipient = recipients
            .iter()
            .find(|(c, _)| c == channel)
            .map(|(_, a)| a.clone())
            .unwrap_or_default();
        let idem_key = req
            .idempotency_key
            .as_ref()
            .map(|k| format!("{}-{}", k, channel));

        // Stripe-like idempotency: a key held by a live or succeeded job
        // returns THAT job untouched — re-POSTing must never re-arm a sent
        // notification (the old DO UPDATE reset it to 'pending' and the
        // email went out twice). A failed/cancelled job releases its key
        // (partial unique index, migration 014), so the retry inserts a
        // fresh row and the history keeps both.
        let inserted: Option<Uuid> = sqlx::query_scalar(
            r#"
            INSERT INTO jobs (project_id, channel, subscriber_id, recipient, template_id, payload, scheduled_at, idempotency_key, priority, max_attempts, topic)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (project_id, idempotency_key)
                WHERE idempotency_key IS NOT NULL
                  AND status NOT IN ('failed', 'cancelled')
                DO NOTHING
            RETURNING id
            "#,
        )
        .bind(&project.id)
        .bind(channel)
        .bind(req.subscriber_id.as_deref())
        .bind(&recipient)
        .bind(req.template.as_deref())
        .bind(&payload)
        .bind(scheduled_at)
        .bind(idem_key.as_deref())
        .bind(priority)
        .bind(state.config.worker.max_attempts)
        .bind(topic.as_deref())
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, { tracing::error!("DB error: {}", e); Json(json!({"error": "Internal server error"})) }))?;

        let job_id: Uuid = match inserted {
            Some(id) => id,
            None => sqlx::query_scalar(
                "SELECT id FROM jobs
                 WHERE project_id = $1 AND idempotency_key = $2
                   AND status NOT IN ('failed', 'cancelled')
                 ORDER BY created_at DESC
                 LIMIT 1",
            )
            .bind(&project.id)
            .bind(idem_key.as_deref())
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| {
                (StatusCode::INTERNAL_SERVER_ERROR, {
                    tracing::error!("DB error: {}", e);
                    Json(json!({"error": "Internal server error"}))
                })
            })?
            .ok_or_else(|| {
                // Only reachable if the holder flipped to failed between the
                // two statements — the caller can simply retry.
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error": "Idempotency key contention, retry the request"})),
                )
            })?,
        };

        job_ids.push(job_id);
    }

    Ok(Json(json!({
        "success": true,
        "job_ids": job_ids,
        "scheduled_at": scheduled_at,
        "channels": channels,
        "topic": topic,
        "skipped": skipped,
    })))
}

/// `sms` extras with a trimmed `from`, or why they are refused. A sender the
/// carrier would reject fails here, not after the job was accepted.
fn validate_sms_extras(sms: &Value) -> Result<Value, String> {
    let Some(extras) = sms.as_object() else {
        return Err("sms must be an object".to_string());
    };
    let mut extras = extras.clone();
    match extras.get("from") {
        None | Some(Value::Null) => {}
        Some(Value::String(from)) => {
            let from = from.trim().to_string();
            if !crate::connectors::sms::valid_sender(&from) {
                return Err(format!(
                    "invalid sms.from '{from}': an E.164 number, or 1 to 11 letters, digits or spaces with at least one letter"
                ));
            }
            extras.insert("from".to_string(), json!(from));
        }
        Some(_) => return Err("sms.from must be a string".to_string()),
    }
    Ok(Value::Object(extras))
}

/// 422 for a request whose every job would have failed in the worker (no
/// connector, or a sender the provider refuses): nothing was queued, and the
/// caller must not report a send.
fn channel_not_configured(refusals: &[String], skipped: Vec<Value>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "channel_not_configured",
            "message": refusals.join("; "),
            "skipped": skipped,
        })),
    )
}

/// Channels the subscriber still accepts, recording each refusal in `skipped`.
/// A transactional message is undeclinable: preferences are not consulted at
/// all, so a password reset or an order receipt goes out even to somebody who
/// opted out of everything. Suppressions are a separate concern and still
/// apply downstream.
fn permitted_channels(
    channels: Vec<String>,
    rows: &[crate::topics::PreferenceRow],
    topic: Option<&str>,
    template: Option<&str>,
    transactional: bool,
    skipped: &mut Vec<Value>,
) -> Vec<String> {
    if transactional {
        return channels;
    }
    channels
        .into_iter()
        .filter(|channel| {
            let ok = crate::topics::allowed(rows, channel, topic, template);
            if !ok {
                skipped.push(json!({
                    "channel": channel,
                    "reason": crate::topics::skip_reason(channel, topic),
                }));
            }
            ok
        })
        .collect()
}

fn looks_like_email(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() <= 254
        && !trimmed.contains(char::is_whitespace)
        && trimmed
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
}

/// Several reply addresses are sent only by the `resend` provider, primary or
/// fallback, whose API takes a list; the others take one address, so several
/// are refused here rather than cut down in the connector.
fn validate_email_envelope(
    channels: &[String],
    recipient: &str,
    cc: Option<&[String]>,
    reply_to: &[String],
    email_providers: &[&str],
) -> Result<(Vec<String>, Vec<String>), String> {
    const MAX_CC_RECIPIENTS: usize = 10;
    const MAX_REPLY_TO_ADDRESSES: usize = 10;

    let has_email = channels.iter().any(|channel| channel == "email");
    if !has_email && (cc.is_some() || !reply_to.is_empty()) {
        return Err("cc and reply_to can only be used with the email channel".to_string());
    }

    let mut seen = HashSet::new();
    seen.insert(recipient.trim().to_ascii_lowercase());
    let mut normalized_cc = Vec::new();
    for address in cc.unwrap_or_default() {
        let address = address.trim();
        if !looks_like_email(address) {
            return Err(format!("Invalid CC email address: {address}"));
        }
        if seen.insert(address.to_ascii_lowercase()) {
            normalized_cc.push(address.to_string());
        }
    }
    if normalized_cc.len() > MAX_CC_RECIPIENTS {
        return Err(format!(
            "An email cannot contain more than {MAX_CC_RECIPIENTS} CC recipients"
        ));
    }

    let mut seen_reply_to = HashSet::new();
    let mut normalized_reply_to = Vec::new();
    for address in reply_to.iter().map(|address| address.trim()) {
        if address.is_empty() {
            continue;
        }
        if !looks_like_email(address) {
            return Err(format!("Invalid reply_to email address: {address}"));
        }
        if seen_reply_to.insert(address.to_ascii_lowercase()) {
            normalized_reply_to.push(address.to_string());
        }
    }
    if normalized_reply_to.len() > MAX_REPLY_TO_ADDRESSES {
        return Err(format!(
            "An email cannot contain more than {MAX_REPLY_TO_ADDRESSES} reply_to addresses"
        ));
    }
    if normalized_reply_to.len() > 1 && !email_providers.contains(&"resend") {
        return Err(
            "Several reply_to addresses need the resend email provider: this instance takes one"
                .to_string(),
        );
    }

    Ok((normalized_cc, normalized_reply_to))
}

/// Per-message sender display name: email channel only, validated like the
/// connectors expect it (see `connectors::normalize_sender_name`).
fn validate_sender_name(channels: &[String], raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if !channels.iter().any(|channel| channel == "email") {
        return Err("from_name can only be used with the email channel".to_string());
    }
    crate::connectors::normalize_sender_name(raw)
}

/// Per-message local part of the sender address: email channel only (see
/// `connectors::normalize_sender_local_part`).
fn validate_sender_local_part(
    channels: &[String],
    raw: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if !channels.iter().any(|channel| channel == "email") {
        return Err("from_local_part can only be used with the email channel".to_string());
    }
    crate::connectors::normalize_sender_local_part(raw)
}

#[cfg(test)]
mod priority_tests {
    use super::*;

    #[test]
    fn named_and_numeric_priorities() {
        assert_eq!(resolve_priority(Some(&json!("critical")), 50).unwrap(), 10);
        assert_eq!(resolve_priority(Some(&json!("BULK")), 50).unwrap(), 80);
        assert_eq!(resolve_priority(Some(&json!(42)), 50).unwrap(), 42);
        assert_eq!(resolve_priority(Some(&json!("7")), 50).unwrap(), 7);
        assert_eq!(resolve_priority(None, 80).unwrap(), 80);
        assert!(resolve_priority(Some(&json!(101)), 50).is_err());
        assert!(resolve_priority(Some(&json!("urgentissime")), 50).is_err());
        assert!(resolve_priority(Some(&json!(true)), 50).is_err());
    }

    #[test]
    fn campaign_tag_defaults_to_bulk() {
        let tags = json!([{"name": "category", "value": "campaign"}]);
        assert_eq!(default_priority_from_tags(Some(&tags)), PRIORITY_BULK);
        let tags = json!([{"name": "category", "value": "transactional"}]);
        assert_eq!(default_priority_from_tags(Some(&tags)), PRIORITY_NORMAL);
        assert_eq!(default_priority_from_tags(None), PRIORITY_NORMAL);
    }
}

#[cfg(test)]
mod tests {
    use super::channel_not_configured;
    use super::permitted_channels;
    use super::validate_email_envelope;
    use super::validate_sender_local_part;
    use super::validate_sender_name;
    use super::validate_sms_extras;
    use axum::{http::StatusCode, Json};
    use serde_json::json;

    fn prefs(items: &[(&str, &str, bool)]) -> Vec<crate::topics::PreferenceRow> {
        items
            .iter()
            .map(|(c, s, e)| (c.to_string(), s.to_string(), *e))
            .collect()
    }

    #[test]
    fn opt_out_withholds_the_channel_and_says_why() {
        let rows = prefs(&[("email", "*", false), ("in_app", "*", false)]);
        let mut skipped = Vec::new();

        let channels = permitted_channels(
            vec!["email".to_string(), "in_app".to_string()],
            &rows,
            None,
            Some("password_reset"),
            false,
            &mut skipped,
        );

        assert!(channels.is_empty());
        assert_eq!(skipped.len(), 2);
    }

    /// The reason this flag exists: a global opt-out must never be able to
    /// withhold a password reset or an order receipt.
    #[test]
    fn transactional_send_ignores_every_opt_out() {
        let rows = prefs(&[
            ("*", "*", false),
            ("email", "*", false),
            ("in_app", "*", false),
            ("email", "password_reset", false),
        ]);
        let requested = vec!["email".to_string(), "in_app".to_string()];

        // Opted out on every scope: without the exemption both channels drop.
        let mut skipped = Vec::new();
        let declined = permitted_channels(
            requested.clone(),
            &rows,
            None,
            Some("password_reset"),
            false,
            &mut skipped,
        );
        assert!(declined.is_empty(), "opt-out must hold for normal sends");
        assert_eq!(skipped.len(), 2);

        // Same subscriber, same refusals, `transactional: true`: every channel
        // survives and nothing is reported as skipped.
        let mut skipped = Vec::new();
        let allowed = permitted_channels(
            requested.clone(),
            &rows,
            None,
            Some("password_reset"),
            true,
            &mut skipped,
        );
        assert_eq!(allowed, requested);
        assert!(skipped.is_empty());
    }

    #[test]
    fn missing_connector_is_a_422_that_names_the_channel() {
        let skipped = vec![
            json!({"channel": "email", "reason": "no email address"}),
            json!({"channel": "sms", "reason": "sms connector not configured"}),
        ];
        let (status, Json(body)) =
            channel_not_configured(&["sms connector not configured".to_string()], skipped);

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "channel_not_configured");
        assert_eq!(body["message"], "sms connector not configured");
        assert_eq!(body["skipped"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn sms_sender_is_trimmed_and_checked_at_enqueue() {
        let extras = validate_sms_extras(&json!({"from": "  CDMF  "})).expect("valid sender");
        assert_eq!(extras["from"], "CDMF");
        assert!(validate_sms_extras(&json!({})).is_ok());
        assert!(validate_sms_extras(&json!({"from": "Cabinet dentaire"})).is_err());
        assert!(validate_sms_extras(&json!({"from": ""})).is_err());
        assert!(validate_sms_extras(&json!({"from": 33})).is_err());
        assert!(validate_sms_extras(&json!("CDMF")).is_err());
    }

    #[test]
    fn email_envelope_is_normalized_without_duplicate_primary_recipient() {
        let channels = vec!["email".to_string()];
        let cc = vec![
            " Buyer@example.com ".to_string(),
            "supplier@example.com".to_string(),
            "buyer@example.com".to_string(),
        ];

        let (cc, reply_to) = validate_email_envelope(
            &channels,
            "SUPPLIER@example.com",
            Some(&cc),
            &[" orders@example.com ".to_string()],
            &["cloudflare"],
        )
        .expect("valid envelope");

        assert_eq!(cc, vec!["Buyer@example.com"]);
        assert_eq!(reply_to, vec!["orders@example.com"]);
    }

    #[test]
    fn several_reply_to_addresses_leave_through_a_resend_fallback() {
        let email = vec!["email".to_string()];
        let several = vec![
            "orders@example.com".to_string(),
            "desk@example.com".to_string(),
        ];
        let sent_by = |providers: &[&str]| {
            validate_email_envelope(&email, "supplier@example.com", None, &several, providers)
                .map(|(_, reply_to)| reply_to)
        };
        assert_eq!(sent_by(&["cloudflare", "resend"]), Ok(several.clone()));
        assert!(sent_by(&["cloudflare", "smtp"]).is_err());
    }

    #[test]
    fn several_reply_to_addresses_need_resend() {
        let email = vec!["email".to_string()];
        let several = vec![
            " Reply+42@helmai.ai ".to_string(),
            "desk@example.com".to_string(),
            "reply+42@helmai.ai".to_string(),
        ];

        let (_, reply_to) =
            validate_email_envelope(&email, "insurer@example.com", None, &several, &["resend"])
                .expect("Resend takes several reply addresses");
        assert_eq!(reply_to, vec!["Reply+42@helmai.ai", "desk@example.com"]);

        for providers in [&["cloudflare"][..], &["smtp"], &["agentmail"], &[]] {
            assert!(
                validate_email_envelope(&email, "insurer@example.com", None, &several, providers)
                    .is_err(),
                "{providers:?} must refuse several reply addresses"
            );
        }
        assert!(validate_email_envelope(
            &email,
            "insurer@example.com",
            None,
            &["desk@example.com".to_string(), "not-an-address".to_string()],
            &["resend"],
        )
        .is_err());
    }

    #[test]
    fn reply_to_is_one_address_or_a_list() {
        let one: super::SendRequest =
            serde_json::from_value(json!({ "to": "a@example.com", "reply_to": "b@example.com" }))
                .expect("a string");
        assert_eq!(
            one.reply_to.map(super::ReplyTo::into_vec),
            Some(vec!["b@example.com".to_string()])
        );
        let many: super::SendRequest = serde_json::from_value(
            json!({ "to": "a@example.com", "reply_to": ["b@example.com", "c@example.com"] }),
        )
        .expect("a list");
        assert_eq!(
            many.reply_to.map(super::ReplyTo::into_vec),
            Some(vec![
                "b@example.com".to_string(),
                "c@example.com".to_string()
            ])
        );
    }

    #[test]
    fn email_only_fields_fail_closed_on_invalid_input() {
        assert!(validate_email_envelope(
            &["in_app".to_string()],
            "subscriber-1",
            Some(&["buyer@example.com".to_string()]),
            &[],
            &["resend"],
        )
        .is_err());
        assert!(validate_email_envelope(
            &["email".to_string()],
            "supplier@example.com",
            Some(&["invalid".to_string()]),
            &[],
            &["resend"],
        )
        .is_err());
    }

    #[test]
    fn sender_local_part_is_an_email_field() {
        let email = vec!["email".to_string()];
        assert_eq!(
            validate_sender_local_part(&email, Some(" cdmf ")).unwrap(),
            Some("cdmf".to_string())
        );
        assert_eq!(validate_sender_local_part(&email, None).unwrap(), None);
        assert!(validate_sender_local_part(&["in_app".to_string()], Some("cdmf")).is_err());
        assert!(validate_sender_local_part(&email, Some("cdmf@evil.example")).is_err());
    }

    #[test]
    fn sender_name_is_an_email_field() {
        let email = vec!["email".to_string()];
        assert_eq!(
            validate_sender_name(&email, Some(" Centre Foch ")).unwrap(),
            Some("Centre Foch".to_string())
        );
        assert_eq!(validate_sender_name(&email, None).unwrap(), None);
        assert!(validate_sender_name(&["in_app".to_string()], Some("Centre Foch")).is_err());
        assert_eq!(
            validate_sender_name(&["in_app".to_string()], None).unwrap(),
            None
        );
        assert!(validate_sender_name(&email, Some("Foch\r\nBcc: x@example.com")).is_err());
    }
}

pub async fn batch_notification(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<BatchRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project = extract_project(&state, &headers).await?;

    tokio::spawn({
        let pool = state.pool.clone();
        let pid = project.id.clone();
        async move {
            middleware::audit(&pool, &pid, "api_key", "batch", None, None).await;
        }
    });

    let channels: Vec<String> = req.channels.clone().unwrap_or_else(|| {
        req.channel
            .as_deref()
            .unwrap_or("in_app")
            .split(',')
            .map(|s| s.trim().to_string())
            .collect()
    });

    if !project.channels.is_empty() {
        for ch in &channels {
            if !project.channels.iter().any(|allowed| allowed == ch) {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "channel_not_allowed",
                        "message": format!("Project '{}' is not allowed to send on channel '{}'", project.id, ch),
                    })),
                ));
            }
        }
    }

    // A fan-out never bypasses opt-outs. Refuse loudly instead of ignoring the
    // field, so nobody ships a campaign believing it reached people who
    // unsubscribed.
    if req.transactional == Some(true) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "'transactional' is not accepted on /v1/batch: a fan-out must honour opt-outs. Send undeclinable messages one by one through /v1/send."
            })),
        ));
    }

    let sms = req
        .sms
        .as_ref()
        .map(validate_sms_extras)
        .transpose()
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let sms_from = sms
        .as_ref()
        .and_then(|sms| sms.get("from"))
        .and_then(Value::as_str);
    let rcs = req
        .rcs
        .as_ref()
        .map(crate::connectors::rcs::validate_extras)
        .transpose()
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let rcs_from = rcs
        .as_ref()
        .and_then(|rcs| rcs.get("from"))
        .and_then(Value::as_str);
    // Stricter than /v1/send: a campaign is refused whole rather than sent on
    // part of the channels it names.
    let refused: Vec<(&String, String)> = channels
        .iter()
        .filter_map(|channel| {
            let sender_override = match channel.as_str() {
                "sms" => sms_from,
                "rcs" => rcs_from,
                _ => None,
            };
            let reason =
                state
                    .config
                    .connectors
                    .project_refusal(&project.id, channel, sender_override)?;
            Some((channel, reason))
        })
        .collect();
    if !refused.is_empty() {
        let skipped = refused
            .iter()
            .map(|(channel, reason)| json!({ "channel": channel, "reason": reason }))
            .collect();
        let refusals: Vec<String> = refused.into_iter().map(|(_, reason)| reason).collect();
        return Err(channel_not_configured(&refusals, skipped));
    }

    // Recipients: an explicit list, or a segment resolved to (id, timezone) pairs.
    let subscribers: Vec<String> = match (&req.segment, req.subscribers.is_empty()) {
        (Some(_), false) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": "give either 'subscribers' or 'segment', not both"})),
            ))
        }
        (Some(segment), true) => {
            let rows = crate::segments::resolve(&state.pool, &project.id, segment)
                .await
                .map_err(|error| {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": error })),
                    )
                })?;
            rows.into_iter().map(|(id, _)| id).collect()
        }
        (None, true) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    json!({"error": "'subscribers' (list of ids) or 'segment' (filter) is required"}),
                ),
            ))
        }
        (None, false) => req.subscribers.clone(),
    };

    let requested_at = req.scheduled_at.unwrap_or_else(Utc::now);
    let priority = resolve_priority(req.priority.as_ref(), PRIORITY_BULK).map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    let window = effective_send_window(&state, &project.id, req.send_window.as_ref())
        .await
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    let marketing = priority >= PRIORITY_BULK;
    let topic = crate::topics::resolve(
        &state.pool,
        &project.id,
        req.topic.as_deref(),
        req.template.as_deref(),
    )
    .await
    .map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": error })),
        )
    })?;
    let prefs = crate::topics::load_rows(&state.pool, &project.id, &subscribers)
        .await
        .map_err(|e| {
            (StatusCode::INTERNAL_SERVER_ERROR, {
                tracing::error!("DB error: {}", e);
                Json(json!({"error": "Internal server error"}))
            })
        })?;

    let payload = json!({
        "subject": req.subject,
        "body": req.body,
        "body_html": req.body_html,
        "vars": req.vars,
        "icon": req.icon.as_deref().unwrap_or("bell"),
        "url": req.url,
        "track": req.track,
        "push": req.push,
        "chat": req.chat,
        "sms": sms,
        "rcs": rcs,
    });

    // Addresses and timezones of every recipient in one query: each job
    // carries the real address of its channel (an id that is not a known
    // subscriber, or a subscriber without that address, gets no job).
    let addresses = crate::addresses::load(&state.pool, &project.id, &subscribers)
        .await
        .map_err(|e| {
            (StatusCode::INTERNAL_SERVER_ERROR, {
                tracing::error!("DB error: {}", e);
                Json(json!({"error": "Internal server error"}))
            })
        })?;

    // One set-based INSERT per request: a 5 000-recipient campaign is one
    // round trip, not 5 000. Same idempotency rule as /v1/send: a key held
    // by a live or succeeded job returns it untouched (partial unique index,
    // migration 014).
    let mut col_channel: Vec<String> = Vec::new();
    let mut col_subscriber: Vec<String> = Vec::new();
    let mut col_scheduled: Vec<DateTime<Utc>> = Vec::new();
    let mut col_idem: Vec<Option<String>> = Vec::new();
    let mut col_recipient: Vec<String> = Vec::new();
    let mut jobs_skipped = 0usize;
    let mut jobs_without_address = 0usize;
    for subscriber_id in &subscribers {
        let Some(address_book) = addresses.get(subscriber_id) else {
            jobs_without_address += channels.len();
            continue;
        };
        let scheduled_at = windowed_schedule(
            window.as_ref(),
            requested_at,
            marketing,
            address_book.timezone.as_deref(),
        );
        let rows = prefs.get(subscriber_id).map(Vec::as_slice).unwrap_or(&[]);
        for channel in &channels {
            if !crate::topics::allowed(rows, channel, topic.as_deref(), req.template.as_deref()) {
                jobs_skipped += 1;
                continue;
            }
            let Some(address) = address_book.for_channel(channel) else {
                jobs_without_address += 1;
                continue;
            };
            col_channel.push(channel.clone());
            col_subscriber.push(subscriber_id.clone());
            col_recipient.push(address);
            col_scheduled.push(scheduled_at);
            col_idem.push(
                req.idempotency_key
                    .as_ref()
                    .map(|k| format!("{}-{}-{}", k, subscriber_id, channel)),
            );
        }
    }
    let requested_total = col_channel.len();
    let inserted = sqlx::query(
        r#"
        INSERT INTO jobs (project_id, channel, subscriber_id, recipient, template_id, payload, scheduled_at, priority, max_attempts, idempotency_key, topic)
        SELECT $1, c, s, r, $2, $3, t, $4, $5, k, $10
        FROM unnest($6::text[], $7::text[], $8::timestamptz[], $9::text[], $11::text[]) AS rows(c, s, t, k, r)
        ON CONFLICT (project_id, idempotency_key)
            WHERE idempotency_key IS NOT NULL
              AND status NOT IN ('failed', 'cancelled')
            DO NOTHING
        "#,
    )
    .bind(&project.id)
    .bind(req.template.as_deref())
    .bind(&payload)
    .bind(priority)
    .bind(state.config.worker.max_attempts)
    .bind(&col_channel)
    .bind(&col_subscriber)
    .bind(&col_scheduled)
    .bind(&col_idem)
    .bind(topic.as_deref())
    .bind(&col_recipient)
    .execute(&state.pool)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, { tracing::error!("DB error: {}", e); Json(json!({"error": "Internal server error"})) }))?;
    let total = inserted.rows_affected() as usize;
    let deduplicated = requested_total.saturating_sub(total);

    Ok(Json(json!({
        "success": true,
        "jobs_created": total,
        "jobs_deduplicated": deduplicated,
        "jobs_skipped": jobs_skipped,
        "jobs_without_address": jobs_without_address,
        "subscribers": subscribers.len(),
        "channels": channels,
        "topic": topic,
    })))
}

/// POST /v1/segments/preview — how many subscribers a segment matches, with
/// a few ids, before spending a batch on it.
pub async fn preview_segment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(segment): Json<crate::segments::Segment>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project = extract_project(&state, &headers).await?;
    let (count, sample) = crate::segments::preview(&state.pool, &project.id, &segment)
        .await
        .map_err(|error| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": error })),
            )
        })?;
    Ok(Json(json!({ "count": count, "sample": sample })))
}
