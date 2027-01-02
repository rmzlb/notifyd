//! Cloudflare Email Service (outbound), REST API.
//! `POST https://api.cloudflare.com/client/v4/accounts/{account_id}/email/sending/send`
//! Bearer token with the Email Sending permission. Documented at
//! https://developers.cloudflare.com/email-service/api/send-emails/rest-api/
//! (2026-06): body `to`, `from` (string or `{address, name}`), `cc`, `bcc`,
//! `reply_to`, `subject`, `html`, `text`, `headers`, `attachments`
//! (`{content(base64), filename, type, disposition}`); response
//! `result.delivered / queued / permanent_bounces / message_id` (message_id
//! in the API reference since 2026-10, read by cloudflare_events.rs to map
//! delivery events back to the job); 429 code 10004
//! `email.sending.error.throttled`. Limits: 50 recipients, 25 MiB per message.

use super::{
    email::{cc_recipients, normalized_attachments, reply_to},
    Channel, Connector, Delivery, ProviderError, SendRequest, SendResult,
};
use crate::config::EmailConfig;
use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::info;

/// A message, files included, as Cloudflare counts it.
const MESSAGE_MAX: usize = 25 * 1_048_576;

pub struct CloudflareEmailConnector {
    config: EmailConfig,
    client: reqwest::Client,
}

impl CloudflareEmailConnector {
    pub fn new(config: EmailConfig) -> Self {
        Self {
            config,
            client: super::email::http_client(),
        }
    }

    fn endpoint(&self) -> String {
        format!(
            "https://api.cloudflare.com/client/v4/accounts/{}/email/sending/send",
            self.config.account_id.as_deref().unwrap_or_default()
        )
    }

    /// Named sender as Cloudflare's `{address, name}` object, bare address
    /// otherwise. Same override rule as every email connector.
    fn from_value(&self, req: &SendRequest) -> Value {
        let (email, name) = super::sender(req, &self.config.from, self.config.from_name.as_deref());
        match name {
            Some(n) => json!({ "address": email, "name": n }),
            None => json!(email),
        }
    }

    pub fn build_body(&self, req: &SendRequest) -> Value {
        let mut body = json!({
            "to": req.recipient,
            "from": self.from_value(req),
            "subject": req.subject.as_deref().unwrap_or("Notification"),
            "html": req.body_html.as_deref().unwrap_or(&req.body),
            "text": req.body,
        });
        let obj = body.as_object_mut().expect("json object");
        if let Some(headers) = req.metadata.get("email_headers").filter(|h| h.is_object()) {
            obj.insert("headers".to_string(), headers.clone());
        }
        let cc = cc_recipients(&req.metadata);
        if !cc.is_empty() {
            obj.insert("cc".to_string(), json!(cc));
        }
        if let Some(reply_to) = reply_to(&req.metadata) {
            obj.insert("reply_to".to_string(), json!(reply_to));
        }
        let attachments: Vec<Value> = normalized_attachments(&req.metadata)
            .into_iter()
            .map(|a| {
                let mut item = json!({
                    "content": a["content"],
                    "filename": a["filename"],
                    "disposition": "attachment",
                });
                if let Some(ct) = a.get("content_type") {
                    item["type"] = ct.clone();
                }
                item
            })
            .collect();
        if !attachments.is_empty() {
            obj.insert("attachments".to_string(), Value::Array(attachments));
        }
        body
    }
}

/// Cloudflare answers 200 even when the recipient bounced at once: the
/// address then sits in `result.permanent_bounces`. That is a permanent
/// error for this job, not a success. Same for `result.suppressed_recipients`
/// (sending domains with "drop suppressed recipients" on): nothing was sent.
pub fn outcome_from_result(recipient: &str, result: &Value) -> Result<(), ProviderError> {
    let listed = |field: &str| {
        result
            .get(field)
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .any(|address| address.eq_ignore_ascii_case(recipient))
            })
            .unwrap_or(false)
    };
    if listed("suppressed_recipients") {
        return Err(ProviderError::permanent(
            "cloudflare",
            format!(
                "recipient {} is on the Cloudflare suppression list",
                crate::pii::mask_email(recipient)
            ),
        ));
    }
    if listed("permanent_bounces") {
        return Err(ProviderError::permanent(
            "cloudflare",
            format!(
                "recipient {} bounced permanently",
                crate::pii::mask_email(recipient)
            ),
        ));
    }
    Ok(())
}

/// A refusal is about this account, sender domain, recipient (on Cloudflare's
/// list: hard bounce, or a soft one for 24 hours), header or size: another
/// provider may take the message. 409: the domain is not ready yet, later
/// it is.
fn refusal(
    status: reqwest::StatusCode,
    retry_after: Option<std::time::Duration>,
    body: &str,
) -> ProviderError {
    let error = super::classify_status("cloudflare", status, retry_after, body);
    match error.kind {
        super::ProviderErrorKind::Permanent if status == reqwest::StatusCode::CONFLICT => {
            ProviderError::transient("cloudflare", error.message)
        }
        super::ProviderErrorKind::Permanent => {
            ProviderError::other_provider("cloudflare", error.message)
        }
        _ => error,
    }
}

/// The id Cloudflare gives the message, stored as the job's
/// provider_message_id without its angle brackets (delivery events carry it).
pub fn message_id(result: &Value) -> Option<String> {
    result
        .get("message_id")
        .and_then(Value::as_str)
        .map(crate::cloudflare_events::normalize_message_id)
        .filter(|id| !id.is_empty())
}

#[async_trait]
impl Connector for CloudflareEmailConnector {
    fn channel(&self) -> Channel {
        Channel::Email
    }

    fn provider(&self) -> &'static str {
        "cloudflare"
    }

    /// Within its size, files counted as the base64 lines they become (76
    /// characters, then a line break), and for one reply address: it takes
    /// no list.
    fn accepts(&self, req: &SendRequest) -> bool {
        let files: usize = normalized_attachments(&req.metadata)
            .iter()
            .filter_map(|file| file["content"].as_str())
            .map(|content| content.len() + content.len() / 38)
            .sum();
        let text = req.body.len() + req.body_html.as_deref().map_or(0, str::len);
        let one_reply_address = !req.metadata.get("reply_to").is_some_and(Value::is_array);
        files + text <= MESSAGE_MAX && one_reply_address
    }

    async fn send(&self, req: &SendRequest) -> SendResult {
        let body = self.build_body(req);
        let response = self
            .client
            .post(self.endpoint())
            .bearer_auth(&self.config.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| ProviderError::transport("cloudflare", e))?;

        let status = response.status();
        let retry_after = super::parse_retry_after(response.headers());
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(refusal(status, retry_after, &text));
        }
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if parsed.get("success").and_then(Value::as_bool) == Some(false) {
            let message = parsed
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| errors.first())
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("request rejected")
                .to_string();
            return Err(ProviderError::other_provider("cloudflare", message));
        }
        let result = parsed.get("result").unwrap_or(&Value::Null);
        outcome_from_result(&req.recipient, result)?;
        info!(
            "Email sent via Cloudflare Email Service to {}",
            crate::pii::mask_email(&req.recipient)
        );
        Ok(Delivery::new("cloudflare", message_id(result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connector() -> CloudflareEmailConnector {
        CloudflareEmailConnector::new(EmailConfig {
            provider: "cloudflare".to_string(),
            api_key: "token".to_string(),
            from: "orders@philoeparis.fr".to_string(),
            from_name: Some("Philoé".to_string()),
            account_id: Some("acct123".to_string()),
            smtp: None,
        })
    }

    fn request(metadata: Value) -> SendRequest {
        SendRequest {
            recipient: "jane@example.com".to_string(),
            subject: Some("Your invoice".to_string()),
            body: "Invoice attached".to_string(),
            body_html: Some("<h1>Invoice</h1>".to_string()),
            from_email: None,
            from_name: None,
            metadata,
        }
    }

    #[test]
    fn body_follows_cloudflare_schema() {
        let body = connector().build_body(&request(json!({
            "reply_to": "support@philoeparis.fr",
            "cc": ["manager@example.com"],
            "email_headers": {"List-Unsubscribe": "<https://x/u>"},
            "attachments": [{"filename": "f.pdf", "content": "QUJD", "content_type": "application/pdf"}]
        })));
        assert_eq!(body["to"], "jane@example.com");
        assert_eq!(
            body["from"],
            json!({"address": "orders@philoeparis.fr", "name": "Philoé"})
        );
        assert_eq!(body["reply_to"], "support@philoeparis.fr");
        assert_eq!(body["cc"], json!(["manager@example.com"]));
        assert_eq!(body["headers"]["List-Unsubscribe"], "<https://x/u>");
        assert_eq!(body["attachments"][0]["type"], "application/pdf");
        assert_eq!(body["attachments"][0]["disposition"], "attachment");
        assert_eq!(
            connector().endpoint(),
            "https://api.cloudflare.com/client/v4/accounts/acct123/email/sending/send"
        );
    }

    #[test]
    fn recipient_on_cloudflare_suppression_list_is_a_permanent_error() {
        let result = json!({"delivered": [], "suppressed_recipients": ["Jane@example.com"]});
        let err = outcome_from_result("jane@example.com", &result).unwrap_err();
        assert_eq!(err.kind, super::super::ProviderErrorKind::Permanent);
        assert!(outcome_from_result("other@example.com", &result).is_ok());
    }

    /// What Cloudflare refuses for its own reasons (account, sender domain,
    /// suppressed recipient, header, size) another provider may take: with a
    /// fallback the message leaves, without one it fails as before.
    #[test]
    fn a_refusal_of_cloudflare_is_offered_to_the_other_provider() {
        use super::super::ProviderErrorKind::{Permanent, RateLimited, Transient};
        let limited = RateLimited { retry_after: None };
        for (status, kind, elsewhere) in [
            (400, Permanent, true),
            (401, Permanent, true),
            (403, Permanent, true),
            (409, Transient, false), // the domain is not ready yet
            (429, limited, false),
            (503, Transient, false),
        ] {
            let status = reqwest::StatusCode::from_u16(status).expect("status");
            let refusal = refusal(status, None, "{}");
            assert_eq!(
                (refusal.kind, refusal.other_provider),
                (kind, elsewhere),
                "{status}"
            );
        }
    }

    #[test]
    fn message_id_is_kept_without_angle_brackets() {
        let result =
            json!({"delivered": ["jane@example.com"], "message_id": "<aB3x@philoeparis.fr>"});
        assert_eq!(message_id(&result).as_deref(), Some("aB3x@philoeparis.fr"));
        assert_eq!(message_id(&json!({"delivered": []})), None);
        assert_eq!(message_id(&json!({"message_id": " <> "})), None);
    }

    #[test]
    fn permanent_bounce_in_result_is_a_permanent_error() {
        let result =
            json!({"delivered": [], "permanent_bounces": ["JANE@example.com"], "queued": []});
        let err = outcome_from_result("jane@example.com", &result).unwrap_err();
        assert_eq!(err.kind, super::super::ProviderErrorKind::Permanent);
        assert!(outcome_from_result("other@example.com", &result).is_ok());
    }
}
