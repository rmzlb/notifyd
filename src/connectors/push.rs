use super::{http_outcome, Channel, Connector, Delivery, ProviderError, SendRequest, SendResult};
use crate::config::PushConfig;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::info;
use web_push::{
    request_builder, ContentEncoding, SubscriptionInfo, VapidSignatureBuilder, WebPushError,
    WebPushMessage, WebPushMessageBuilder,
};

/// Push services answer in well under a second; a hung endpoint must not
/// hold a worker slot.
const WEB_PUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Same cap as web-push's own clients: error bodies are small JSON.
const WEB_PUSH_MAX_RESPONSE: usize = 64 * 1024;
const DEFAULT_GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const FCM_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
const FCM_TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Deserialize)]
struct FcmServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
    #[serde(default)]
    token_uri: Option<String>,
}

#[derive(Serialize)]
struct GoogleJwtClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

#[derive(Deserialize)]
struct GoogleTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

fn parse_fcm_service_account(raw: &str) -> Result<FcmServiceAccount, ProviderError> {
    let trimmed = raw.trim();
    let json_text = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(trimmed.as_bytes())
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed.as_bytes()))
            .or_else(|_| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed.as_bytes())
            })
            .map_err(|e| {
                ProviderError::permanent(
                    "fcm",
                    format!("FCM_SERVICE_ACCOUNT_JSON is neither JSON nor valid base64: {e}"),
                )
            })?;
        String::from_utf8(decoded).map_err(|e| {
            ProviderError::permanent(
                "fcm",
                format!("FCM_SERVICE_ACCOUNT_JSON decoded bytes are not UTF-8: {e}"),
            )
        })?
    };

    let mut sa: FcmServiceAccount = serde_json::from_str(&json_text).map_err(|e| {
        ProviderError::permanent("fcm", format!("invalid FCM_SERVICE_ACCOUNT_JSON: {e}"))
    })?;
    sa.private_key = sa.private_key.replace("\\n", "\n");
    if sa.project_id.trim().is_empty()
        || sa.client_email.trim().is_empty()
        || sa.private_key.trim().is_empty()
    {
        return Err(ProviderError::permanent(
            "fcm",
            "FCM_SERVICE_ACCOUNT_JSON missing project_id, client_email, or private_key",
        ));
    }
    Ok(sa)
}

fn flatten_fcm_data(metadata: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(obj) = metadata.as_object() else {
        return out;
    };
    let push_string = |map: &mut Map<String, Value>, k: &str, v: &Value| match v {
        Value::String(s) => {
            map.insert(k.to_string(), Value::String(s.clone()));
        }
        Value::Number(n) => {
            map.insert(k.to_string(), Value::String(n.to_string()));
        }
        Value::Bool(b) => {
            map.insert(k.to_string(), Value::String(b.to_string()));
        }
        _ => {}
    };
    for (k, v) in obj {
        if k == "web_push" || k == "push" {
            continue;
        }
        push_string(&mut out, k, v);
    }
    if let Some(push) = obj.get("push").and_then(Value::as_object) {
        if let Some(thread_id) = push.get("thread_id") {
            push_string(&mut out, "thread_id", thread_id);
        }
        if let Some(extra) = push.get("data").and_then(Value::as_object) {
            for (k, v) in extra {
                push_string(&mut out, k, v);
            }
        }
    }
    out
}

fn build_fcm_v1_payload(req: &SendRequest) -> Value {
    let push_meta = req.metadata.get("push").and_then(Value::as_object);
    let channel_id = push_meta
        .and_then(|p| p.get("channel_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default");
    let sound = push_meta
        .and_then(|p| p.get("sound"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default");
    let tag = push_meta
        .and_then(|p| p.get("collapse_id").or_else(|| p.get("thread_id")))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());

    let mut android_notification = json!({
        "sound": sound,
        "channel_id": channel_id,
    });
    if let Some(tag_value) = tag {
        android_notification["tag"] = Value::String(tag_value.to_string());
    }

    let mut message = json!({
        "token": req.recipient,
        "notification": {
            "title": req.subject.as_deref().unwrap_or("Notification"),
            "body": req.body,
        },
        "android": {
            "priority": "HIGH",
            "notification": android_notification,
        },
    });
    let data = flatten_fcm_data(&req.metadata);
    if !data.is_empty() {
        message["data"] = Value::Object(data);
    }
    json!({ "message": message })
}

fn classify_fcm_v1_error(status: u16, body: &str) -> ProviderError {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error_obj = parsed.as_ref().and_then(|v| v.get("error"));
    let message = error_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(body)
        .trim()
        .to_string();
    let error_code = error_obj
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("errorCode").and_then(Value::as_str))
        })
        .unwrap_or("");
    let grpc_status = error_obj
        .and_then(|e| e.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let summary = if error_code.is_empty() {
        format!("HTTP {status}: {message}")
    } else {
        format!("HTTP {status} ({error_code}): {message}")
    };

    if error_code == "UNREGISTERED" || status == 404 {
        return ProviderError::dead_recipient("fcm", summary);
    }
    if error_code == "INVALID_ARGUMENT"
        && message.to_ascii_lowercase().contains("registration token")
    {
        return ProviderError::dead_recipient("fcm", summary);
    }
    if error_code == "QUOTA_EXCEEDED" || status == 429 {
        return ProviderError::rate_limited("fcm", None, summary);
    }
    if matches!(error_code, "UNAVAILABLE" | "INTERNAL")
        || matches!(grpc_status, "UNAVAILABLE" | "INTERNAL")
        || status >= 500
    {
        return ProviderError::transient("fcm", summary);
    }
    ProviderError::permanent("fcm", summary)
}

pub struct PushConnector {
    config: PushConfig,
    client: reqwest::Client,
    fcm_token_cache: Mutex<Option<(String, Instant)>>,
}

impl PushConnector {
    pub fn new(config: PushConfig) -> Self {
        Self {
            config,
            // A push service that redirects would turn the POST into a GET
            // without payload and still answer 2xx: never follow.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(WEB_PUSH_TIMEOUT)
                .build()
                .expect("push HTTP client"),
            fcm_token_cache: Mutex::new(None),
        }
    }

    pub fn vapid_public_key(config: &PushConfig) -> Result<String> {
        if let Some(public_key) = config
            .vapid_public_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Ok(public_key.to_string());
        }

        let bytes = if let Some(pem) = config
            .vapid_private_key_pem
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            VapidSignatureBuilder::from_pem_no_sub(pem.as_bytes())?.get_public_key()
        } else if let Some(private_key) = config
            .vapid_private_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            VapidSignatureBuilder::from_base64_no_sub(private_key)?.get_public_key()
        } else {
            return Err(anyhow!("VAPID private or public key not configured"));
        };

        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    async fn fcm_access_token(
        &self,
        sa: &FcmServiceAccount,
        force_refresh: bool,
    ) -> Result<String, ProviderError> {
        let mut cache = self.fcm_token_cache.lock().await;
        if !force_refresh {
            if let Some((token, expires_at)) = cache.as_ref() {
                if Instant::now() < *expires_at {
                    return Ok(token.clone());
                }
            }
        }

        let token_uri = sa
            .token_uri
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| ProviderError::permanent("fcm", format!("system clock error: {e}")))?
            .as_secs();
        let claims = GoogleJwtClaims {
            iss: &sa.client_email,
            scope: FCM_OAUTH_SCOPE,
            aud: token_uri,
            iat: now,
            exp: now + 3600,
        };
        let key = EncodingKey::from_rsa_pem(sa.private_key.as_bytes()).map_err(|e| {
            ProviderError::permanent("fcm", format!("invalid FCM service account RSA key: {e}"))
        })?;
        let assertion = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
            .map_err(|e| ProviderError::permanent("fcm", format!("JWT signing failed: {e}")))?;

        let response = self
            .client
            .post(token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|e| ProviderError::transport("fcm", e))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| ProviderError::transport("fcm", e))?;
        if !(200..300).contains(&status) {
            return Err(if status >= 500 || status == 429 {
                ProviderError::transient("fcm", format!("OAuth token HTTP {status}: {text}"))
            } else {
                ProviderError::permanent("fcm", format!("OAuth token HTTP {status}: {text}"))
            });
        }
        let parsed: GoogleTokenResponse = serde_json::from_str(&text).map_err(|e| {
            ProviderError::transient("fcm", format!("invalid OAuth token response: {e}"))
        })?;
        let ttl = Duration::from_secs(parsed.expires_in)
            .saturating_sub(FCM_TOKEN_REFRESH_MARGIN)
            .max(Duration::from_secs(60));
        *cache = Some((parsed.access_token.clone(), Instant::now() + ttl));
        Ok(parsed.access_token)
    }

    async fn send_fcm_v1(&self, sa_raw: &str, req: &SendRequest) -> SendResult {
        let sa = parse_fcm_service_account(sa_raw)?;
        let endpoint = format!(
            "https://fcm.googleapis.com/v1/projects/{}/messages:send",
            sa.project_id.trim()
        );
        let payload = build_fcm_v1_payload(req);

        let mut token = self.fcm_access_token(&sa, false).await?;
        let mut response = self
            .client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ProviderError::transport("fcm", e))?;
        if response.status().as_u16() == 401 {
            token = self.fcm_access_token(&sa, true).await?;
            response = self
                .client
                .post(&endpoint)
                .bearer_auth(&token)
                .json(&payload)
                .send()
                .await
                .map_err(|e| ProviderError::transport("fcm", e))?;
        }

        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| ProviderError::transport("fcm", e))?;
        if !(200..300).contains(&status) {
            return Err(classify_fcm_v1_error(status, &text));
        }
        let message_id = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("name").and_then(Value::as_str).map(String::from));
        info!(
            "Push sent via FCM HTTP v1 to {}",
            crate::pii::mask_recipient("push", &req.recipient)
        );
        Ok(Delivery::new("fcm", message_id))
    }

    async fn send_fcm(&self, req: &SendRequest) -> SendResult {
        if let Some(sa_raw) = self
            .config
            .fcm_service_account_json
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return self.send_fcm_v1(sa_raw, req).await;
        }

        let server_key = self
            .config
            .fcm_server_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                ProviderError::permanent(
                    "fcm",
                    "FCM not configured (set FCM_SERVICE_ACCOUNT_JSON or FCM_SERVICE_ACCOUNT_PATH)",
                )
            })?;

        // Legacy fallback only: Google retired `/fcm/send` in June 2024 in favor of HTTP v1.
        let body = json!({
            "to": req.recipient,
            "notification": {
                "title": req.subject.as_deref().unwrap_or("Notification"),
                "body": req.body,
            },
            "data": req.metadata,
        });

        let response = self
            .client
            .post("https://fcm.googleapis.com/fcm/send")
            .header("Authorization", format!("key={}", server_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| ProviderError::transport("fcm", e))?;
        let delivery = http_outcome("fcm", response, |json| {
            json.get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
                .and_then(|r| r.get("message_id"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .await?;
        info!(
            "Push sent via legacy FCM to {}",
            crate::pii::mask_recipient("push", &req.recipient)
        );
        Ok(delivery)
    }

    async fn send_web_push(&self, req: &SendRequest) -> Result<()> {
        let web_push = req
            .metadata
            .get("web_push")
            .and_then(|v| v.as_object())
            .ok_or_else(|| anyhow!("Missing web_push metadata"))?;

        let endpoint = web_push
            .get("endpoint")
            .and_then(|v| v.as_str())
            .unwrap_or(req.recipient.as_str());
        let p256dh = web_push
            .get("p256dh")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing web_push.p256dh"))?;
        let auth = web_push
            .get("auth")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing web_push.auth"))?;

        let subscription_info = SubscriptionInfo::new(endpoint, p256dh, auth);
        let mut message_builder = WebPushMessageBuilder::new(&subscription_info);
        let payload = json!({
            "title": req.subject.as_deref().unwrap_or("Notification"),
            "body": req.body,
            "icon": req.metadata.get("icon").and_then(|v| v.as_str()).unwrap_or("/icons/icon-192.png"),
            "badge": req.metadata.get("badge").and_then(|v| v.as_str()).unwrap_or("/icons/icon-192.png"),
            "url": req.metadata.get("url").and_then(|v| v.as_str()).unwrap_or("/"),
            "data": req.metadata,
        });
        let payload_bytes = serde_json::to_vec(&payload)?;
        message_builder.set_payload(ContentEncoding::Aes128Gcm, &payload_bytes);

        let mut signature_builder = if let Some(pem) = self
            .config
            .vapid_private_key_pem
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            VapidSignatureBuilder::from_pem(pem.as_bytes(), &subscription_info)?
        } else if let Some(private_key) = self
            .config
            .vapid_private_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            VapidSignatureBuilder::from_base64(private_key, &subscription_info)?
        } else {
            return Err(anyhow!("VAPID private key not configured"));
        };

        if let Some(subject) = self
            .config
            .vapid_subject
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            signature_builder.add_claim("sub", subject);
        }

        message_builder.set_vapid_signature(signature_builder.build()?);
        self.post_web_push(message_builder.build()?).await?;

        info!(
            "Push sent via Web Push to {}",
            crate::pii::mask_recipient("push", endpoint)
        );
        Ok(())
    }
}

impl PushConnector {
    /// Sends a built Web Push message with notifyd's own HTTP client (no
    /// libcurl) and reads the answer with web-push's response parser.
    async fn post_web_push(&self, message: WebPushMessage) -> Result<()> {
        let (parts, body) = request_builder::build_request::<Vec<u8>>(message).into_parts();
        let target_url = crate::webhooks::validate_outbound_url(&parts.uri.to_string(), true)
            .await
            .map_err(|_| WebPushError::InvalidUri)?;
        let mut request = self
            .client
            .post(target_url)
            .timeout(WEB_PUSH_TIMEOUT)
            .body(body);
        for (name, value) in parts.headers.iter() {
            request = request.header(name.as_str(), value.as_bytes());
        }
        let mut response = request.send().await.map_err(transport_error)?;
        let status = http02::StatusCode::from_u16(response.status().as_u16())
            .map_err(|_| WebPushError::InvalidResponse)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if body.len() + chunk.len() > WEB_PUSH_MAX_RESPONSE {
                return Err(WebPushError::ResponseTooLarge.into());
            }
            body.extend_from_slice(&chunk);
        }
        request_builder::parse_response(status, body)?;
        Ok(())
    }
}

/// A network failure is retryable, like web-push's own clients report it.
fn transport_error(error: reqwest::Error) -> WebPushError {
    WebPushError::Io(std::io::Error::other(error))
}

#[async_trait]
impl Connector for PushConnector {
    fn channel(&self) -> Channel {
        Channel::Push
    }

    fn provider(&self) -> &'static str {
        "web-push"
    }

    async fn send(&self, req: &SendRequest) -> SendResult {
        if req.metadata.get("web_push").is_some() || req.recipient.starts_with("https://") {
            self.send_web_push(req)
                .await
                .map(|_| Delivery::new("web-push", None))
                .map_err(classify_web_push_error)
        } else {
            self.send_fcm(req).await
        }
    }
}

/// A dead endpoint (404/410) or a rejected payload will not get better by
/// retrying; the subscription should be dropped instead. Push service
/// outages are transient.
pub fn classify_web_push_error(error: anyhow::Error) -> ProviderError {
    let message = error.to_string();
    match error.downcast_ref::<WebPushError>() {
        Some(WebPushError::ServerError { .. }) => ProviderError::transient("web-push", message),
        Some(WebPushError::EndpointNotValid(_))
        | Some(WebPushError::EndpointNotFound(_))
        | Some(WebPushError::InvalidUri)
        | Some(WebPushError::Unauthorized(_))
        | Some(WebPushError::BadRequest(_))
        | Some(WebPushError::PayloadTooLarge)
        | Some(WebPushError::InvalidTtl)
        | Some(WebPushError::InvalidTopic) => ProviderError::permanent("web-push", message),
        Some(_) => ProviderError::transient("web-push", message),
        None => ProviderError::permanent("web-push", message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::ProviderErrorKind;

    #[test]
    fn parses_service_account_raw_and_base64() {
        let raw = r#"{"project_id":"renium-prod","client_email":"fcm@renium-prod.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----\\nabc\\n-----END PRIVATE KEY-----\\n"}"#;
        let parsed = parse_fcm_service_account(raw).expect("raw json");
        assert_eq!(parsed.project_id, "renium-prod");
        assert!(parsed.private_key.contains('\n'));

        let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
        let parsed_b64 = parse_fcm_service_account(&b64).expect("base64 json");
        assert_eq!(parsed_b64.client_email, parsed.client_email);
    }

    #[test]
    fn builds_fcm_v1_payload_with_string_data() {
        let req = SendRequest {
            recipient: "fcm-tok-123".into(),
            subject: Some("Yacine".into()),
            body: "Salut".into(),
            body_html: None,
            from_email: None,
            from_name: None,
            metadata: json!({
                "url": "/app/messages?canal=abc",
                "count": 3,
                "nested": { "ignored": true },
                "push": { "thread_id": "abc", "data": { "kind": "dm", "urgent": true } }
            }),
        };
        let payload = build_fcm_v1_payload(&req);
        assert_eq!(payload["message"]["token"], "fcm-tok-123");
        assert_eq!(payload["message"]["android"]["priority"], "HIGH");
        assert_eq!(
            payload["message"]["android"]["notification"]["channel_id"],
            "default"
        );
        assert_eq!(
            payload["message"]["android"]["notification"]["sound"],
            "default"
        );
        assert_eq!(payload["message"]["android"]["notification"]["tag"], "abc");
        assert_eq!(payload["message"]["data"]["url"], "/app/messages?canal=abc");
        assert_eq!(payload["message"]["data"]["count"], "3");
        assert_eq!(payload["message"]["data"]["thread_id"], "abc");
        assert_eq!(payload["message"]["data"]["kind"], "dm");
        assert_eq!(payload["message"]["data"]["urgent"], "true");
        assert!(payload["message"]["data"].get("nested").is_none());
    }

    #[test]
    fn classifies_fcm_v1_errors() {
        let unregistered = classify_fcm_v1_error(
            404,
            r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND","details":[{"errorCode":"UNREGISTERED"}]}}"#,
        );
        assert!(unregistered.dead_recipient);
        assert_eq!(unregistered.kind, ProviderErrorKind::Permanent);

        let quota = classify_fcm_v1_error(
            429,
            r#"{"error":{"code":429,"message":"Quota exceeded","details":[{"errorCode":"QUOTA_EXCEEDED"}]}}"#,
        );
        assert!(matches!(quota.kind, ProviderErrorKind::RateLimited { .. }));

        let unavailable = classify_fcm_v1_error(
            503,
            r#"{"error":{"code":503,"message":"Backend unavailable","status":"UNAVAILABLE"}}"#,
        );
        assert_eq!(unavailable.kind, ProviderErrorKind::Transient);
    }
}
