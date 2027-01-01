//! Provider failover for email: a circuit breaker in front of the primary
//! connector. A 429 or a transient error trips it; while it is open the
//! worker sends through the fallback connector, then the primary is tried
//! again after the cooldown. Permanent errors never trip it: a bad address
//! fails the same way at every provider.

use crate::connectors::{
    Channel, Connector, ProviderError, ProviderErrorKind, SendRequest, SendResult,
};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct Breaker {
    open_until: Mutex<Option<Instant>>,
    trips: Mutex<u64>,
}

impl Breaker {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while the primary should not be used.
    pub fn is_open(&self) -> bool {
        let mut guard = self.open_until.lock().expect("breaker mutex");
        match *guard {
            Some(until) if until > Instant::now() => true,
            Some(_) => {
                *guard = None;
                false
            }
            None => false,
        }
    }

    /// Open the breaker for `cooldown`. Extends an open breaker, never
    /// shortens it.
    pub fn trip(&self, cooldown: Duration) {
        let until = Instant::now() + cooldown;
        let mut guard = self.open_until.lock().expect("breaker mutex");
        if guard.map(|u| until > u).unwrap_or(true) {
            *guard = Some(until);
        }
        *self.trips.lock().expect("breaker mutex") += 1;
    }

    pub fn trips(&self) -> u64 {
        *self.trips.lock().expect("breaker mutex")
    }

    /// Seconds left before the primary is tried again, if open.
    pub fn open_for(&self) -> Option<Duration> {
        let guard = self.open_until.lock().expect("breaker mutex");
        guard.and_then(|u| u.checked_duration_since(Instant::now()))
    }
}

/// The fallback, which never has the last word: it can refuse what the
/// primary takes (its size limit, a domain or a right missing there). Its
/// refusal leaves the job to retry, and the primary answers for good.
pub struct Backup(pub Box<dyn Connector>);

#[async_trait::async_trait]
impl Connector for Backup {
    fn channel(&self) -> Channel {
        self.0.channel()
    }

    fn provider(&self) -> &'static str {
        self.0.provider()
    }

    fn accepts(&self, req: &SendRequest) -> bool {
        self.0.accepts(req)
    }

    async fn send(&self, req: &SendRequest) -> SendResult {
        let sent = self.0.send(req).await;
        sent.map_err(|refusal| match refusal.kind {
            ProviderErrorKind::Permanent => {
                ProviderError::transient(refusal.provider, refusal.message)
            }
            _ => refusal,
        })
    }
}

/// The connector a message leaves through, then the one that takes over.
/// While the primary rests the backup has its seat, so nothing waits on a
/// provider that just told us to stop; a message the backup cannot carry
/// keeps the primary alone.
pub fn seats(
    primary: Box<dyn Connector>,
    backup: Option<Box<dyn Connector>>,
    resting: bool,
    req: Option<&SendRequest>,
) -> (Box<dyn Connector>, Option<Box<dyn Connector>>) {
    match backup.filter(|backup| req.is_none_or(|req| backup.accepts(req))) {
        Some(backup) if resting => (Box::new(Backup(backup)), None),
        Some(backup) => (primary, Some(Box::new(Backup(backup)))),
        None => (primary, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::{cloudflare::CloudflareEmailConnector, Delivery};
    use serde_json::json;

    struct Scripted(&'static str, SendResult);

    #[async_trait::async_trait]
    impl Connector for Scripted {
        fn channel(&self) -> Channel {
            Channel::Email
        }
        fn provider(&self) -> &'static str {
            self.0
        }
        async fn send(&self, _: &SendRequest) -> SendResult {
            self.1.clone()
        }
    }

    fn email(metadata: serde_json::Value) -> SendRequest {
        SendRequest {
            recipient: "jane@example.com".into(),
            subject: Some("Invoice".into()),
            body: "Attached".into(),
            body_html: None,
            from_email: None,
            from_name: None,
            metadata,
        }
    }

    fn files(mib: usize) -> serde_json::Value {
        json!({ "attachments": [{ "filename": "a.pdf", "content": "A".repeat(mib * 1_048_576) }] })
    }

    /// How a backup can lose an email the primary would have sent: a refusal
    /// of its own that closes the job.
    #[tokio::test]
    async fn a_refusal_of_the_backup_never_closes_the_job() {
        let refused = ProviderError::permanent("cloudflare", "HTTP 403: sender_not_configured");
        let paused = ProviderError::rate_limited("cloudflare", None, "HTTP 429");
        for (answer, kind) in [
            (refused, ProviderErrorKind::Transient),
            (paused.clone(), paused.kind),
        ] {
            let said = answer.message.clone();
            let backup = Backup(Box::new(Scripted("cloudflare", Err(answer))));
            let error = backup.send(&email(json!({}))).await.expect_err("refused");
            assert_eq!((error.kind, error.message), (kind, said));
        }
        let sent = Ok(Delivery::new("cloudflare", Some("id".into())));
        let backup = Backup(Box::new(Scripted("cloudflare", sent)));
        let sent = backup.send(&email(json!({}))).await.expect("sent");
        assert_eq!(sent.provider, "cloudflare");
    }

    /// Cloudflare carries 25 MiB and one reply address; Resend 40 MB and
    /// several. What only Resend can carry never goes to Cloudflare, not even
    /// while Resend rests: it would be refused, or lose a reply address.
    #[test]
    fn the_primary_keeps_what_its_backup_cannot_carry() {
        let cloudflare = || -> Box<dyn Connector> {
            Box::new(CloudflareEmailConnector::new(crate::config::EmailConfig {
                provider: "cloudflare".into(),
                api_key: "token".into(),
                from: "a@example.com".into(),
                from_name: None,
                account_id: Some("acct".into()),
                smtp: None,
            }))
        };
        let seated = |resting: bool, req: Option<&SendRequest>| {
            let primary = Box::new(Scripted("resend", Ok(Delivery::new("resend", None))));
            let (first, second) = seats(primary, Some(cloudflare()), resting, req);
            (first.provider(), second.map(|backup| backup.provider()))
        };
        let two_desks = json!({ "reply_to": ["a@example.com", "b@example.com"] });
        for kept in [email(files(25)), email(two_desks)] {
            assert_eq!(seated(false, Some(&kept)), ("resend", None));
            assert_eq!(seated(true, Some(&kept)), ("resend", None));
        }
        let one_desk = json!({ "reply_to": "a@example.com" });
        for shared in [email(files(23)), email(one_desk)] {
            assert_eq!(seated(false, Some(&shared)), ("resend", Some("cloudflare")));
            assert_eq!(seated(true, Some(&shared)), ("cloudflare", None));
        }
        assert_eq!(seated(false, None), ("resend", Some("cloudflare")));
        assert_eq!(seated(true, None), ("cloudflare", None));
    }

    #[test]
    fn breaker_opens_and_closes() {
        let b = Breaker::new();
        assert!(!b.is_open());
        b.trip(Duration::from_millis(50));
        assert!(b.is_open());
        assert_eq!(b.trips(), 1);
        std::thread::sleep(Duration::from_millis(70));
        assert!(!b.is_open());
        assert!(b.open_for().is_none());
    }

    #[test]
    fn trip_never_shortens() {
        let b = Breaker::new();
        b.trip(Duration::from_secs(60));
        b.trip(Duration::from_millis(10));
        assert!(b.open_for().unwrap() > Duration::from_secs(50));
    }
}
