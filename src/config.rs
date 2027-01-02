use crate::connectors::apns::projects::AppleProjects;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub worker: WorkerConfig,
    pub connectors: ConnectorsConfig,
    #[serde(default)]
    pub projects: HashMap<String, ProjectConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub port: u16,
    pub jwt_secret: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    pub url: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    10
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkerConfig {
    #[serde(default = "default_poll_interval")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_batch_size")]
    pub batch_size: i64,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: i32,
    /// Outbound pacing per channel, in provider requests per second. A batch
    /// call counts as one request. Zero disables pacing for that channel.
    #[serde(default)]
    pub pacing: PacingConfig,
}

fn default_poll_interval() -> u64 {
    500
}
fn default_batch_size() -> i64 {
    50
}
/// Five attempts with the worker's backoff (30 s, 2 min, 10 min, 30 min)
/// covers a provider incident of about 45 minutes without losing a job.
fn default_max_attempts() -> i32 {
    5
}

#[derive(Debug, Clone, Deserialize)]
pub struct PacingConfig {
    /// Resend allows 10 requests/s per team; 8 leaves room for the
    /// application's own direct calls (webhook provisioning, audiences).
    #[serde(default = "default_email_per_sec")]
    pub email_per_sec: f64,
    #[serde(default = "default_sms_per_sec")]
    pub sms_per_sec: f64,
    #[serde(default = "default_sms_per_sec")]
    pub rcs_per_sec: f64,
    #[serde(default = "default_sms_per_sec")]
    pub whatsapp_per_sec: f64,
    #[serde(default = "default_push_per_sec")]
    pub push_per_sec: f64,
    /// Telegram allows about 30 messages/s per bot.
    #[serde(default = "default_telegram_per_sec")]
    pub telegram_per_sec: f64,
    /// Slack: one message per second per channel is the documented tier.
    #[serde(default = "default_slack_per_sec")]
    pub slack_per_sec: f64,
    /// Discord webhooks: 30 requests per minute per webhook.
    #[serde(default = "default_discord_per_sec")]
    pub discord_per_sec: f64,
    /// Lane pause after a 429 without `Retry-After`, in seconds.
    #[serde(default = "default_rate_limit_pause_secs")]
    pub rate_limit_pause_secs: u64,
    /// How long the primary email provider rests after tripping the
    /// failover breaker, in seconds.
    #[serde(default = "default_failover_cooldown_secs")]
    pub failover_cooldown_secs: u64,
}

impl Default for PacingConfig {
    fn default() -> Self {
        Self {
            email_per_sec: default_email_per_sec(),
            sms_per_sec: default_sms_per_sec(),
            rcs_per_sec: default_sms_per_sec(),
            whatsapp_per_sec: default_sms_per_sec(),
            push_per_sec: default_push_per_sec(),
            telegram_per_sec: default_telegram_per_sec(),
            slack_per_sec: default_slack_per_sec(),
            discord_per_sec: default_discord_per_sec(),
            rate_limit_pause_secs: default_rate_limit_pause_secs(),
            failover_cooldown_secs: default_failover_cooldown_secs(),
        }
    }
}

fn default_failover_cooldown_secs() -> u64 {
    60
}

fn default_email_per_sec() -> f64 {
    8.0
}
fn default_sms_per_sec() -> f64 {
    10.0
}
fn default_push_per_sec() -> f64 {
    50.0
}
fn default_telegram_per_sec() -> f64 {
    20.0
}
fn default_slack_per_sec() -> f64 {
    1.0
}
fn default_discord_per_sec() -> f64 {
    0.5
}
fn default_rate_limit_pause_secs() -> u64 {
    2
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectorsConfig {
    pub email: Option<EmailConfig>,
    /// Second email provider, used when the primary answers 429 or 5xx:
    /// the failing message goes out through it at once and the primary
    /// rests for `pacing.failover_cooldown_secs`. Same sender identity: the
    /// domain must be verified at both providers.
    #[serde(default)]
    pub email_fallback: Option<EmailConfig>,
    pub sms: Option<SmsConfig>,
    /// Second SMS provider: a message the primary cannot take (outage, 429,
    /// credit or limit reached, key refused, no route) leaves through it in
    /// the same worker tick. `from` is the sender it uses when the message
    /// names none: senders are the provider's own.
    #[serde(default)]
    pub sms_fallback: Option<SmsConfig>,
    #[serde(default)]
    pub rcs: Option<RcsConfig>,
    #[serde(default)]
    pub whatsapp: Option<WhatsappConfig>,
    pub push: Option<PushConfig>,
    /// Native APNs for `push_tokens.platform = 'apns'`.
    #[serde(default)]
    pub apns: Option<ApnsConfig>,
    #[serde(default)]
    pub apns_projects: AppleProjects,
    /// Telegram / Slack tokens for the chat channels.
    #[serde(default)]
    pub chat: ChatConfig,
}

impl ConnectorsConfig {
    /// The providers an email can leave through: primary, then fallback.
    pub fn email_providers(&self) -> Vec<&str> {
        [&self.email, &self.email_fallback]
            .into_iter()
            .flatten()
            .map(|email| email.provider.as_str())
            .collect()
    }

    // When multiple projects share one server, only the matching project's
    // Apple configuration can satisfy a push request.
    pub fn project_refusal(
        &self,
        project: &str,
        channel: &str,
        sms_from: Option<&str>,
    ) -> Option<String> {
        use crate::connectors::Channel;
        if Channel::from_str(channel) == Some(Channel::Push) && self.apns_projects.has(project) {
            return None;
        }
        self.refusal(channel, sms_from)
    }

    /// Why the worker would fail `channel` on this instance, by the rules it
    /// applies when it claims the job; `None` when it can deliver it. The API
    /// refuses at enqueue what would otherwise fail one step later. `sms_from`
    /// is the message's own sender; without one, `SMS_FROM` / `RCS_FROM`
    /// applies. Chat channels and unknown names are not judged here: a project
    /// can bring its own Telegram bot, and the worker reports an unknown
    /// channel itself.
    pub fn refusal(&self, channel: &str, sms_from: Option<&str>) -> Option<String> {
        use crate::connectors::Channel;
        let missing = || Some(format!("{channel} connector not configured"));
        match Channel::from_str(channel) {
            Some(Channel::Email) if self.email.is_none() => missing(),
            Some(Channel::Whatsapp) if self.whatsapp.is_none() => missing(),
            // Both config paths fill `push` from the environment at startup.
            Some(Channel::Push) if self.push.is_none() && self.apns.is_none() => missing(),
            Some(Channel::Sms) => match &self.sms {
                None => missing(),
                Some(sms) => {
                    let from = sms_from.unwrap_or(sms.from.as_str());
                    sms.sender_refusal(from)
                        .map(|why| format!("sms cannot be sent from '{from}': {why}"))
                }
            },
            Some(Channel::Rcs) => match &self.rcs {
                None => missing(),
                Some(rcs) => rcs.sender_refusal(sms_from).map(|why| {
                    format!(
                        "rcs cannot be sent from '{}': {why}",
                        sms_from.or(rcs.from.as_deref()).unwrap_or_default()
                    )
                }),
            },
            _ => None,
        }
    }

    /// Secret smsmode signs its delivery and read reports with, whether SMS,
    /// RCS or both are configured.
    pub fn smsmode_webhook_secret(&self) -> Option<&str> {
        self.sms
            .as_ref()
            .and_then(|s| s.webhook_secret.as_deref())
            .or_else(|| self.rcs.as_ref().and_then(|r| r.webhook_secret.as_deref()))
    }
}

/// Email provider. `provider` selects the connector:
/// - `resend`     : `api_key` = Resend key
/// - `agentmail`  : `api_key` = AgentMail token, `from` = inbox address
/// - `cloudflare` : `api_key` = Cloudflare API token with Email Sending
///                  permission, `account_id` = Cloudflare account
/// - `smtp`       : `smtp` block (any SMTP submission service)
/// - `log`        : nothing is sent; every message is logged as accepted.
///                  For development and previews only.
#[derive(Debug, Clone, Deserialize)]
pub struct EmailConfig {
    pub provider: String,
    #[serde(default)]
    pub api_key: String,
    pub from: String,
    pub from_name: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub smtp: Option<SmtpConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SmtpConfig {
    pub host: String,
    #[serde(default = "default_smtp_port")]
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// `starttls` (port 587, default), `tls` (implicit TLS, port 465) or
    /// `none` (plain text, local relays only).
    #[serde(default = "default_smtp_security")]
    pub security: String,
}

fn default_smtp_port() -> u16 {
    587
}
fn default_smtp_security() -> String {
    "starttls".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SmsConfig {
    pub provider: String, // "twilio" | "smsmode" | "telnyx"
    // Twilio. With smsmode, the Twilio token left in place keeps checking the
    // status callbacks of the messages Twilio still holds.
    pub account_sid: Option<String>,
    pub auth_token: Option<String>,
    // Telnyx or smsmode
    pub api_key: Option<String>,
    pub messaging_profile_id: Option<String>,
    // smsmode: the key smsmode signs its callbacks with
    #[serde(default)]
    pub webhook_secret: Option<String>,
    // Common
    pub from: String,
}

impl SmsConfig {
    /// `SMS_PROVIDER=telnyx` with `TELNYX_API_KEY` (+ optional
    /// `TELNYX_MESSAGING_PROFILE_ID`), `SMS_PROVIDER=twilio` with
    /// `TWILIO_ACCOUNT_SID` and `TWILIO_AUTH_TOKEN`, or
    /// `SMS_PROVIDER=smsmode` with `SMSMODE_API_KEY` (+ optional
    /// `SMSMODE_WEBHOOK_SECRET`, and the Twilio variables while Twilio still
    /// reports on earlier messages). All need `SMS_FROM`.
    pub fn from_env() -> Option<Self> {
        Self::for_provider(env_non_empty("SMS_PROVIDER")?, env_non_empty("SMS_FROM")?)
    }

    /// `SMS_FALLBACK_PROVIDER` with `SMS_FALLBACK_FROM`; the credentials come
    /// from the same variables as if it were primary. Incomplete, it stops the
    /// start: a fallback nobody has is found out on the day it is needed.
    pub fn fallback_from_env() -> anyhow::Result<Option<Self>> {
        let Some(provider) = env_non_empty("SMS_FALLBACK_PROVIDER") else {
            return Ok(None);
        };
        let from = required(
            "SMS_FALLBACK_FROM",
            &format!("SMS_FALLBACK_PROVIDER={provider}"),
        )?;
        Self::for_provider(provider.clone(), from)
            .map(Some)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "SMS_FALLBACK_PROVIDER={provider}: unknown provider or missing credentials"
                )
            })
    }

    fn for_provider(provider: String, from: String) -> Option<Self> {
        match provider.as_str() {
            "telnyx" => Some(Self {
                provider,
                account_sid: None,
                auth_token: None,
                api_key: Some(env_non_empty("TELNYX_API_KEY")?),
                messaging_profile_id: env_non_empty("TELNYX_MESSAGING_PROFILE_ID"),
                webhook_secret: None,
                from,
            }),
            "twilio" => Some(Self {
                provider,
                account_sid: Some(env_non_empty("TWILIO_ACCOUNT_SID")?),
                auth_token: Some(env_non_empty("TWILIO_AUTH_TOKEN")?),
                api_key: None,
                messaging_profile_id: None,
                webhook_secret: env_non_empty("SMSMODE_WEBHOOK_SECRET"),
                from,
            }),
            "smsmode" => Some(Self {
                provider,
                account_sid: env_non_empty("TWILIO_ACCOUNT_SID"),
                auth_token: env_non_empty("TWILIO_AUTH_TOKEN"),
                api_key: Some(env_non_empty("SMSMODE_API_KEY")?),
                messaging_profile_id: None,
                webhook_secret: env_non_empty("SMSMODE_WEBHOOK_SECRET"),
                from,
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RcsConfig {
    pub provider: String, // "smsmode"
    pub api_key: Option<String>,
    #[serde(default)]
    pub webhook_secret: Option<String>,
    /// Optional default RCS agent identifier (`from`, 1..=40 characters).
    /// When omitted, smsmode uses the channel's default RCS Agent.
    #[serde(default)]
    pub from: Option<String>,
}

impl RcsConfig {
    /// `RCS_PROVIDER=smsmode` with `SMSMODE_RCS_API_KEY` (falls back to
    /// `SMSMODE_API_KEY`), or `SMSMODE_RCS_API_KEY` alone. `RCS_FROM` is
    /// optional (when unset, smsmode uses the channel's default RCS Agent).
    pub fn from_env() -> Option<Self> {
        let provider = match env_non_empty("RCS_PROVIDER") {
            Some(p) => p,
            None if env_non_empty("SMSMODE_RCS_API_KEY").is_some() => "smsmode".to_string(),
            None => return None,
        };
        match provider.as_str() {
            "smsmode" => {
                let api_key = env_non_empty("SMSMODE_RCS_API_KEY")
                    .or_else(|| env_non_empty("SMSMODE_API_KEY"))?;
                Some(Self {
                    provider,
                    api_key: Some(api_key),
                    webhook_secret: env_non_empty("SMSMODE_WEBHOOK_SECRET"),
                    from: env_non_empty("RCS_FROM"),
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhatsappConfig {
    pub provider: String, // "telnyx"
    pub api_key: Option<String>,
    pub messaging_profile_id: Option<String>,
    pub from: String, // WhatsApp-enabled E.164 number
}

impl WhatsappConfig {
    pub fn from_env() -> Option<Self> {
        let api_key =
            env_non_empty("TELNYX_WHATSAPP_API_KEY").or_else(|| env_non_empty("TELNYX_API_KEY"))?;
        let from = env_non_empty("WHATSAPP_FROM")?;
        Some(Self {
            provider: "telnyx".to_string(),
            api_key: Some(api_key),
            messaging_profile_id: env_non_empty("TELNYX_MESSAGING_PROFILE_ID"),
            from,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PushConfig {
    /// Firebase service account JSON (raw JSON or standard base64) for FCM HTTP v1 API.
    #[serde(default)]
    pub fcm_service_account_json: Option<String>,
    /// Legacy FCM server key (deprecated/removed by Google in June 2024; kept as fallback only).
    #[serde(default)]
    pub fcm_server_key: Option<String>,
    /// URL-safe base64-encoded raw VAPID private key, without padding.
    pub vapid_private_key: Option<String>,
    /// PEM-encoded VAPID private key. Env values may use literal "\n".
    pub vapid_private_key_pem: Option<String>,
    /// Optional precomputed URL-safe base64 public key. If omitted, notifyd
    /// derives it from the private key when the public-key endpoint is called.
    pub vapid_public_key: Option<String>,
    /// VAPID subject, usually "mailto:ops@example.com" or an HTTPS contact URL.
    pub vapid_subject: Option<String>,
}

/// Telegram and Slack credentials (Discord webhooks carry their own).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatConfig {
    pub telegram_bot_token: Option<String>,
    /// Needed to post to Slack channel ids; incoming webhook URLs need nothing.
    pub slack_bot_token: Option<String>,
    /// Bot API base, for a self-hosted `telegram-bot-api` or a proxy
    /// (`TELEGRAM_API_BASE`, default `https://api.telegram.org`).
    pub telegram_api_base: Option<String>,
    /// `SLACK_API_BASE`, default `https://slack.com/api`.
    pub slack_api_base: Option<String>,
}

impl ChatConfig {
    pub fn from_env() -> Self {
        Self {
            telegram_bot_token: env_non_empty("TELEGRAM_BOT_TOKEN"),
            slack_bot_token: env_non_empty("SLACK_BOT_TOKEN"),
            telegram_api_base: env_non_empty("TELEGRAM_API_BASE"),
            slack_api_base: env_non_empty("SLACK_API_BASE"),
        }
    }
}

/// Apple Push Notification service, token-based auth (`.p8` key).
#[derive(Debug, Clone, Deserialize)]
pub struct ApnsConfig {
    pub key_id: String,
    pub team_id: String,
    /// Contents of the `.p8` file (PKCS#8 EC PEM). Env values may use literal "\n".
    pub private_key_pem: String,
    /// The app's bundle identifier (`apns-topic`).
    pub topic: String,
    /// `api.sandbox.push.apple.com` instead of production.
    #[serde(default)]
    pub sandbox: bool,
}

impl ApnsConfig {
    /// `APNS_KEY_ID`, `APNS_TEAM_ID`, `APNS_PRIVATE_KEY` or `APNS_PRIVATE_KEY_PATH`,
    /// `APNS_TOPIC`, `APNS_ENVIRONMENT`. All of the first four are needed;
    /// a partial set is a configuration error, reported at start-up.
    pub fn from_env() -> Result<Option<Self>, String> {
        let key_id = env_non_empty("APNS_KEY_ID");
        let team_id = env_non_empty("APNS_TEAM_ID");
        let topic = env_non_empty("APNS_TOPIC");
        let pem = match (
            env_non_empty("APNS_PRIVATE_KEY"),
            env_non_empty("APNS_PRIVATE_KEY_PATH"),
        ) {
            (Some(inline), _) => Some(inline.replace("\\n", "\n")),
            (None, Some(path)) => Some(
                std::fs::read_to_string(&path)
                    .map_err(|e| format!("APNS_PRIVATE_KEY_PATH {path}: {e}"))?,
            ),
            (None, None) => None,
        };
        if key_id.is_none() && team_id.is_none() && topic.is_none() && pem.is_none() {
            return Ok(None);
        }
        let missing: Vec<&str> = [
            ("APNS_KEY_ID", key_id.is_some()),
            ("APNS_TEAM_ID", team_id.is_some()),
            ("APNS_TOPIC", topic.is_some()),
            ("APNS_PRIVATE_KEY (or APNS_PRIVATE_KEY_PATH)", pem.is_some()),
        ]
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(name, _)| *name)
        .collect();
        if !missing.is_empty() {
            return Err(format!(
                "APNs is partly configured, missing: {}",
                missing.join(", ")
            ));
        }
        let sandbox = matches!(
            env_non_empty("APNS_ENVIRONMENT")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("sandbox") | Some("development")
        );
        Ok(Some(Self {
            key_id: key_id.unwrap_or_default(),
            team_id: team_id.unwrap_or_default(),
            private_key_pem: pem.unwrap_or_default(),
            topic: topic.unwrap_or_default(),
            sandbox,
        }))
    }
}

impl PushConfig {
    pub fn from_env() -> Option<Self> {
        let fcm_service_account_json = std::env::var("FCM_SERVICE_ACCOUNT_JSON")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var("FCM_SERVICE_ACCOUNT_PATH")
                    .ok()
                    .and_then(|p| std::fs::read_to_string(p.trim()).ok())
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            });
        let fcm_server_key = std::env::var("FCM_SERVER_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let vapid_private_key = std::env::var("VAPID_PRIVATE_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let vapid_private_key_pem = std::env::var("VAPID_PRIVATE_KEY_PEM")
            .ok()
            .map(|v| v.replace("\\n", "\n"))
            .filter(|v| !v.trim().is_empty());
        let vapid_public_key = std::env::var("VAPID_PUBLIC_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let vapid_subject = std::env::var("VAPID_SUBJECT")
            .ok()
            .filter(|v| !v.trim().is_empty());

        if fcm_service_account_json.is_none()
            && fcm_server_key.is_none()
            && vapid_private_key.is_none()
            && vapid_private_key_pem.is_none()
            && vapid_public_key.is_none()
        {
            return None;
        }

        Some(Self {
            fcm_service_account_json,
            fcm_server_key,
            vapid_private_key,
            vapid_private_key_pem,
            vapid_public_key,
            vapid_subject,
        })
    }

    pub fn has_web_push_private_key(&self) -> bool {
        self.vapid_private_key
            .as_deref()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            || self
                .vapid_private_key_pem
                .as_deref()
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectConfig {
    pub api_key: String,
    pub channels: Vec<String>,
    // Per-project sender identity (email channel). None = instance default.
    #[serde(default)]
    pub from_email: Option<String>,
    #[serde(default)]
    pub from_name: Option<String>,
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    env_non_empty(name)
        .and_then(|value| value.parse::<T>().ok())
        .unwrap_or(default)
}

impl EmailConfig {
    /// `EMAIL_PROVIDER` selects the connector. When unset, `RESEND_API_KEY`
    /// alone still means Resend, so existing deployments keep working.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let provider = match env_non_empty("EMAIL_PROVIDER") {
            Some(p) => p,
            None => {
                if env_non_empty("RESEND_API_KEY").is_some() {
                    "resend".to_string()
                } else {
                    return Ok(None);
                }
            }
        };
        Self::for_provider(&provider, "EMAIL_PROVIDER").map(Some)
    }

    /// `EMAIL_FALLBACK_PROVIDER` names the second provider; its credentials
    /// come from the same variables as if it were primary (each provider has
    /// its own: RESEND_API_KEY, SMTP_*, CLOUDFLARE_*…).
    pub fn fallback_from_env() -> anyhow::Result<Option<Self>> {
        match env_non_empty("EMAIL_FALLBACK_PROVIDER") {
            None => Ok(None),
            Some(p) => Self::for_provider(&p, "EMAIL_FALLBACK_PROVIDER").map(Some),
        }
    }

    fn for_provider(provider: &str, variable: &str) -> anyhow::Result<Self> {
        let from =
            env_non_empty("EMAIL_FROM").unwrap_or_else(|| "notifications@example.com".to_string());
        let from_name = env_non_empty("EMAIL_FROM_NAME");
        let provider = provider.to_string();
        let config = match provider.as_str() {
            "resend" => Self {
                provider,
                api_key: required("RESEND_API_KEY", &format!("{variable}=resend"))?,
                from,
                from_name,
                account_id: None,
                smtp: None,
            },
            "agentmail" => Self {
                provider,
                api_key: required("AGENTMAIL_API_KEY", &format!("{variable}=agentmail"))?,
                from,
                from_name,
                account_id: None,
                smtp: None,
            },
            "cloudflare" => Self {
                provider,
                api_key: required(
                    "CLOUDFLARE_EMAIL_API_TOKEN",
                    &format!("{variable}=cloudflare"),
                )?,
                from,
                from_name,
                account_id: Some(required(
                    "CLOUDFLARE_ACCOUNT_ID",
                    &format!("{variable}=cloudflare"),
                )?),
                smtp: None,
            },
            "smtp" => Self {
                provider,
                api_key: String::new(),
                from,
                from_name,
                account_id: None,
                smtp: Some(SmtpConfig {
                    host: required("SMTP_HOST", &format!("{variable}=smtp"))?,
                    port: env_parse("SMTP_PORT", default_smtp_port()),
                    username: env_non_empty("SMTP_USERNAME"),
                    password: env_non_empty("SMTP_PASSWORD"),
                    security: env_non_empty("SMTP_SECURITY").unwrap_or_else(default_smtp_security),
                }),
            },
            "log" => Self {
                provider,
                api_key: String::new(),
                from,
                from_name,
                account_id: None,
                smtp: None,
            },
            other => anyhow::bail!(
                "{variable}={other} is not supported (resend, agentmail, cloudflare, smtp, log)"
            ),
        };
        Ok(config)
    }
}

fn required(name: &str, context: &str) -> anyhow::Result<String> {
    env_non_empty(name).ok_or_else(|| anyhow::anyhow!("{name} is required with {context}"))
}

fn generate_ephemeral_jwt_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

impl Config {
    fn validate_apple_settings(self) -> anyhow::Result<Self> {
        if self.connectors.apns.is_some() && !self.connectors.apns_projects.is_empty() {
            anyhow::bail!("Use project-specific APNs settings or a legacy APNs topic, never both");
        }
        Ok(self)
    }

    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let mut config: Config = toml::from_str(&content)?;
        if config.server.jwt_secret.trim().is_empty()
            || config.server.jwt_secret == "change-me-in-production"
        {
            config.server.jwt_secret =
                env_non_empty("JWT_SECRET").unwrap_or_else(generate_ephemeral_jwt_secret);
        }
        if config.connectors.apns_projects.is_empty() {
            config.connectors.apns_projects = AppleProjects::from_env()?;
        }
        if config.connectors.push.is_none() {
            config.connectors.push = PushConfig::from_env();
        }
        if config.connectors.whatsapp.is_none() {
            config.connectors.whatsapp = WhatsappConfig::from_env();
        }
        if config.connectors.sms.is_none() {
            config.connectors.sms = SmsConfig::from_env();
        }
        if config.connectors.sms_fallback.is_none() {
            config.connectors.sms_fallback = SmsConfig::fallback_from_env()?;
        }
        if config.connectors.rcs.is_none() {
            config.connectors.rcs = RcsConfig::from_env();
        }
        config.validate_apple_settings()
    }

    pub fn from_env() -> anyhow::Result<Self> {
        // Try file first, then env vars
        let path = std::env::var("NOTIFYD_CONFIG").unwrap_or_else(|_| "notifyd.toml".to_string());
        if std::path::Path::new(&path).exists() {
            return Self::from_file(&path);
        }
        let config = Config {
            server: ServerConfig {
                port: env_parse("PORT", 3400),
                jwt_secret: env_non_empty("JWT_SECRET")
                    .filter(|s| s != "change-me-in-production")
                    .unwrap_or_else(generate_ephemeral_jwt_secret),
            },
            database: DatabaseConfig {
                url: std::env::var("DATABASE_URL").map_err(|_| {
                    anyhow::anyhow!(
                        "DATABASE_URL is required (postgres://user:password@host:5432/notifyd), \
                         or point NOTIFYD_CONFIG at a notifyd.toml"
                    )
                })?,
                max_connections: env_parse("DATABASE_MAX_CONNECTIONS", default_max_connections()),
            },
            worker: WorkerConfig {
                poll_interval_ms: env_parse("WORKER_POLL_INTERVAL_MS", default_poll_interval()),
                batch_size: env_parse("WORKER_BATCH_SIZE", default_batch_size()),
                max_attempts: env_parse("WORKER_MAX_ATTEMPTS", default_max_attempts()),
                pacing: PacingConfig {
                    email_per_sec: env_parse("EMAIL_RATE_PER_SEC", default_email_per_sec()),
                    sms_per_sec: env_parse("SMS_RATE_PER_SEC", default_sms_per_sec()),
                    rcs_per_sec: env_parse("RCS_RATE_PER_SEC", default_sms_per_sec()),
                    whatsapp_per_sec: env_parse("WHATSAPP_RATE_PER_SEC", default_sms_per_sec()),
                    push_per_sec: env_parse("PUSH_RATE_PER_SEC", default_push_per_sec()),
                    telegram_per_sec: env_parse(
                        "TELEGRAM_RATE_PER_SEC",
                        default_telegram_per_sec(),
                    ),
                    slack_per_sec: env_parse("SLACK_RATE_PER_SEC", default_slack_per_sec()),
                    discord_per_sec: env_parse("DISCORD_RATE_PER_SEC", default_discord_per_sec()),
                    rate_limit_pause_secs: env_parse(
                        "RATE_LIMIT_PAUSE_SECS",
                        default_rate_limit_pause_secs(),
                    ),
                    failover_cooldown_secs: env_parse(
                        "EMAIL_FAILOVER_COOLDOWN_SECS",
                        default_failover_cooldown_secs(),
                    ),
                },
            },
            connectors: ConnectorsConfig {
                email: EmailConfig::from_env()?,
                email_fallback: EmailConfig::fallback_from_env()?,
                sms: SmsConfig::from_env(),
                sms_fallback: SmsConfig::fallback_from_env()?,
                rcs: RcsConfig::from_env(),
                whatsapp: WhatsappConfig::from_env(),
                push: PushConfig::from_env(),
                apns: ApnsConfig::from_env().map_err(anyhow::Error::msg)?,
                apns_projects: AppleProjects::from_env()?,
                chat: ChatConfig::from_env(),
            },
            projects: HashMap::new(),
        };
        config.validate_apple_settings()
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectorsConfig;

    fn connectors(text: &str) -> ConnectorsConfig {
        toml::from_str(text).expect("valid connectors table")
    }

    #[test]
    fn refuses_only_the_channels_it_has_no_connector_for() {
        let email_only = connectors(
            r#"
            [email]
            provider = "log"
            from = "noreply@example.com"
            "#,
        );
        assert_eq!(email_only.refusal("email", None), None);
        assert_eq!(
            email_only.refusal("sms", Some("Helmai")).as_deref(),
            Some("sms connector not configured")
        );
        assert!(email_only.refusal("whatsapp", None).is_some());
        assert!(email_only.refusal("push", None).is_some());
        // Always available, or checked by the worker itself.
        assert_eq!(email_only.refusal("in_app", None), None);
        assert_eq!(email_only.refusal("telegram", None), None);

        let sms_and_push = connectors(
            r#"
            [sms]
            provider = "telnyx"
            api_key = "KEY"
            messaging_profile_id = "PROFILE"
            from = "Helmai"

            [push]
            vapid_public_key = "PUBLIC"
            "#,
        );
        assert_eq!(sms_and_push.refusal("sms", None), None);
        assert_eq!(sms_and_push.refusal("sms", Some("CDMF")), None);
        assert_eq!(sms_and_push.refusal("push", None), None);
        assert!(sms_and_push.refusal("email", None).is_some());
    }

    #[test]
    fn telnyx_without_profile_refuses_an_alphanumeric_sender() {
        let numbers_only = connectors(
            r#"
            [sms]
            provider = "telnyx"
            api_key = "KEY"
            from = "+33600000000"
            "#,
        );
        assert_eq!(numbers_only.refusal("sms", None), None);
        assert_eq!(numbers_only.refusal("sms", Some("+33611111111")), None);
        assert_eq!(
            numbers_only.refusal("sms", Some("CDMF")).as_deref(),
            Some("sms cannot be sent from 'CDMF': an alphanumeric sender needs TELNYX_MESSAGING_PROFILE_ID")
        );

        // Twilio takes an alphanumeric sender without a profile.
        let twilio = connectors(
            r#"
            [sms]
            provider = "twilio"
            account_sid = "SID"
            auth_token = "TOKEN"
            from = "Helmai"
            "#,
        );
        assert_eq!(twilio.refusal("sms", None), None);
    }
}
