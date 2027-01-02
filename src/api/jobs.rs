use crate::{api::send::extract_project, db::Job, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::Arc;
use uuid::Uuid;

fn email_envelope(channel: &str, recipient: &str, payload: &Value) -> Option<Value> {
    if channel != "email" {
        return None;
    }

    let cc = payload
        .get("cc")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // One address (a string) or several (a list), as the job holds it.
    let reply_to = payload.get("reply_to").filter(|value| {
        value.as_str().is_some_and(|one| !one.trim().is_empty())
            || value.as_array().is_some_and(|several| !several.is_empty())
    });

    Some(json!({
        "to": [recipient],
        "cc": cc,
        "reply_to": reply_to,
    }))
}

pub async fn get_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project = extract_project(&state, &headers).await?;

    let job: Option<Job> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM jobs WHERE id=$1 AND project_id=$2",
        crate::db::JOB_COLUMNS
    )))
    .bind(id)
    .bind(&project.id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, {
            tracing::error!("DB error: {}", e);
            Json(json!({"error": "Internal server error"}))
        })
    })?;

    let job = job.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Job not found"})),
        )
    })?;

    let delivery: (
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as("SELECT delivered_at, bounced_at, opened_at, clicked_at FROM jobs WHERE id=$1 AND project_id=$2")
        .bind(id)
        .bind(&project.id)
        .fetch_one(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!("DB error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
        })?;

    let event_rows = sqlx::query(
        "SELECT provider, event_type, payload, received_at
         FROM provider_events
         WHERE job_id=$1
         ORDER BY received_at ASC, id ASC",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| {
        tracing::error!("DB error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Internal server error"})),
        )
    })?;

    let provider_events: Vec<Value> = event_rows
        .into_iter()
        .map(|row| {
            event_view(
                row.get("provider"),
                row.get("event_type"),
                &row.get("payload"),
                row.get("received_at"),
            )
        })
        .collect();

    let envelope = email_envelope(&job.channel, &job.recipient, &job.payload);

    Ok(Json(json!({
        "id": job.id,
        "channel": job.channel,
        "subscriber_id": job.subscriber_id,
        "recipient": job.recipient,
        "template_id": job.template_id,
        "topic": job.topic,
        "status": job.status,
        "scheduled_at": job.scheduled_at,
        "attempts": job.attempts,
        "max_attempts": job.max_attempts,
        "priority": job.priority,
        "provider": job.provider,
        "provider_message_id": job.provider_message_id,
        "created_at": job.created_at,
        "sent_at": job.sent_at,
        "delivered_at": delivery.0,
        "bounced_at": delivery.1,
        "opened_at": delivery.2,
        "clicked_at": delivery.3,
        "provider_events": provider_events,
        "email_envelope": envelope,
        "content_redacted_at": crate::redaction::redacted_at(&job.payload),
        "error": job.error,
    })))
}

/// A stored event as a project reads it, in the same fields whatever the
/// provider: Resend's events carry a list of addresses, Cloudflare's one.
fn event_view(
    provider: &str,
    event_type: &str,
    payload: &Value,
    received_at: chrono::DateTime<chrono::Utc>,
) -> Value {
    let at = |pointer: &str| payload.pointer(pointer).cloned();
    let (occurred_at, message_id, recipients, error) = if provider == "cloudflare" {
        (
            at("/metadata/eventTimestamp"),
            payload
                .pointer("/payload/messageId")
                .and_then(Value::as_str)
                .map(|id| json!(crate::cloudflare_events::normalize_message_id(id))),
            at("/payload/recipient").map(|recipient| json!([recipient])),
            crate::cloudflare_events::failure_reason(payload).map(Value::from),
        )
    } else {
        (
            at("/created_at"),
            at("/data/email_id"),
            at("/data/to"),
            at("/data/bounce/message").or_else(|| at("/data/error")),
        )
    };
    json!({
        "provider": provider,
        "type": event_type,
        "occurred_at": occurred_at.unwrap_or_else(|| json!(received_at)),
        "provider_message_id": message_id,
        "recipients": recipients.unwrap_or_else(|| json!([])),
        "error": error,
    })
}

pub async fn cancel_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project = extract_project(&state, &headers).await?;

    let result = sqlx::query(
        "UPDATE jobs SET status='cancelled' WHERE id=$1 AND project_id=$2 AND status IN ('pending', 'retry')"
    )
    .bind(id)
    .bind(&project.id)
    .execute(&state.pool)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, { tracing::error!("DB error: {}", e); Json(json!({"error": "Internal server error"})) }))?;

    if result.rows_affected() == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Job not found or not cancellable"})),
        ));
    }

    Ok(Json(json!({"success": true, "id": id})))
}

#[cfg(test)]
mod tests {
    use super::{email_envelope, event_view};
    use serde_json::json;

    /// A project follows an email by these fields: each recipient, when, and
    /// why it failed, whichever provider says it.
    #[test]
    fn an_event_reads_the_same_from_either_provider() {
        let received = chrono::DateTime::parse_from_rfc3339("2027-01-02T10:00:09Z")
            .expect("date")
            .to_utc();
        let resend = event_view(
            "resend",
            "email.bounced",
            &json!({
                "created_at": "2027-01-02T10:00:00Z",
                "data": {"email_id": "re_1", "to": ["a@example.com"], "bounce": {"message": "no such user"}}
            }),
            received,
        );
        assert_eq!(
            resend,
            json!({
                "provider": "resend", "type": "email.bounced", "occurred_at": "2027-01-02T10:00:00Z",
                "provider_message_id": "re_1", "recipients": ["a@example.com"], "error": "no such user"
            })
        );
        let cloudflare = |event_type: &str, payload: serde_json::Value| {
            let event =
                json!({"payload": payload, "metadata": {"eventTimestamp": "2027-01-02T10:00:00Z"}});
            event_view("cloudflare", event_type, &event, received)
        };
        assert_eq!(
            cloudflare(
                "email.bounced",
                json!({
                    "messageId": "<cf-1@example.com>", "recipient": "a@example.com",
                    "delivery": {"smtpResponse": "550"}, "bounce": {"reason": "no such user"}
                })
            ),
            json!({
                "provider": "cloudflare", "type": "email.bounced", "occurred_at": "2027-01-02T10:00:00Z",
                "provider_message_id": "cf-1@example.com", "recipients": ["a@example.com"], "error": "no such user"
            })
        );
        let delivered = cloudflare(
            "email.delivered",
            json!({"messageId": "cf-2", "recipient": "copy@example.com", "delivery": {"smtpResponse": "250 OK"}}),
        );
        assert_eq!(delivered["recipients"], json!(["copy@example.com"]));
        assert_eq!(delivered["error"], json!(null));
    }

    #[test]
    fn exposes_the_exact_persisted_email_envelope() {
        let envelope = email_envelope(
            "email",
            "supplier@example.com",
            &json!({
                "cc": ["buyer@example.com", "orders@example.com"],
                "reply_to": "orders@example.com"
            }),
        )
        .expect("email envelope");

        assert_eq!(envelope["to"], json!(["supplier@example.com"]));
        assert_eq!(
            envelope["cc"],
            json!(["buyer@example.com", "orders@example.com"])
        );
        assert_eq!(envelope["reply_to"], json!("orders@example.com"));
    }

    #[test]
    fn legacy_jobs_prove_that_no_copy_was_sent() {
        let envelope = email_envelope(
            "email",
            "supplier@example.com",
            &json!({"subject": "Legacy order"}),
        )
        .expect("email envelope");

        assert_eq!(envelope["to"], json!(["supplier@example.com"]));
        assert_eq!(envelope["cc"], json!([]));
        assert!(envelope["reply_to"].is_null());
        assert!(email_envelope("in_app", "subscriber-1", &json!({})).is_none());
    }
}
