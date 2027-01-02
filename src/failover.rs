//! Provider failover for email: a circuit breaker in front of the primary
//! connector. A 429 or a transient error trips it; while it is open the
//! worker sends through the fallback connector, then the primary is tried
//! again after the cooldown. Permanent errors never trip it: they are about
//! one message, which the fallback is offered when the provider says another
//! one may take it (`ProviderError::other_provider`).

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

/// The fallback while the primary rests. It does not have the last word: it
/// can refuse what the primary takes (its size limit, a domain or a right
/// missing there). Its refusal leaves the job to retry, for the primary.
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
        self.0.send(req).await.map_err(not_final)
    }
}

fn not_final(refusal: ProviderError) -> ProviderError {
    match refusal.kind {
        ProviderErrorKind::Permanent => ProviderError::transient(refusal.provider, refusal.message),
        _ => refusal,
    }
}

/// What a message refused by the primary, then by the backup, comes to: over
/// when both refused it for good, tried again otherwise.
pub fn after_both(primary: &ProviderError, backup: ProviderError) -> ProviderError {
    match primary.kind {
        ProviderErrorKind::Permanent => backup,
        _ => not_final(backup),
    }
}

/// True when the refusal says the provider is in trouble, not that it does
/// not take this message.
pub fn rests(refusal: &ProviderError) -> bool {
    matches!(
        refusal.kind,
        ProviderErrorKind::Transient | ProviderErrorKind::RateLimited { .. }
    )
}

/// The connector a message leaves through, then the one that takes over
/// (`after_both` reads its answer). While the primary rests the backup has
/// its seat, so nothing waits on a provider that just told us to stop. A
/// message only one of them can carry goes to that one alone, which answers
/// for good.
pub fn seats(
    primary: Box<dyn Connector>,
    backup: Option<Box<dyn Connector>>,
    resting: bool,
    req: Option<&SendRequest>,
) -> (Box<dyn Connector>, Option<Box<dyn Connector>>) {
    let carries = |connector: &dyn Connector| req.is_none_or(|req| connector.accepts(req));
    match backup.filter(|backup| carries(backup.as_ref())) {
        Some(backup) if !carries(primary.as_ref()) => (backup, None),
        Some(backup) if resting => (Box::new(Backup(backup)), None),
        backup => (primary, backup),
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

    fn cloudflare() -> Box<dyn Connector> {
        Box::new(CloudflareEmailConnector::new(crate::config::EmailConfig {
            provider: "cloudflare".into(),
            api_key: "token".into(),
            from: "a@example.com".into(),
            from_name: None,
            account_id: Some("acct".into()),
            smtp: None,
        }))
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

    /// The other way round: Cloudflare first. What only Resend carries goes
    /// to Resend at once, and as the one provider of the message its refusal
    /// closes the job, which would otherwise be tried again for nothing.
    #[tokio::test]
    async fn what_the_primary_cannot_carry_leaves_through_the_backup() {
        let seated = |resting: bool, req: Option<&SendRequest>| {
            let refused = Err(ProviderError::permanent("resend", "HTTP 422"));
            let (first, second) = seats(
                cloudflare(),
                Some(Box::new(Scripted("resend", refused))),
                resting,
                req,
            );
            (first, second.map(|backup| backup.provider()))
        };
        let two_desks = json!({ "reply_to": ["a@example.com", "b@example.com"] });
        for alone in [email(files(25)), email(two_desks)] {
            for resting in [false, true] {
                let (first, second) = seated(resting, Some(&alone));
                assert_eq!((first.provider(), second), ("resend", None));
                let error = first.send(&alone).await.expect_err("refused");
                assert_eq!(error.kind, ProviderErrorKind::Permanent);
            }
        }
        let shared = email(files(23));
        let (first, second) = seated(false, Some(&shared));
        assert_eq!((first.provider(), second), ("cloudflare", Some("resend")));
        let (first, second) = seated(true, Some(&shared));
        assert_eq!((first.provider(), second), ("resend", None));
        let error = first.send(&shared).await.expect_err("refused");
        assert_eq!(error.kind, ProviderErrorKind::Transient);
        // Nobody carries it: the primary says so.
        let (first, second) = seats(
            cloudflare(),
            Some(cloudflare()),
            true,
            Some(&email(files(25))),
        );
        assert_eq!((first.provider(), second.is_none()), ("cloudflare", true));
    }

    /// A job refused for good by both providers is over; refused by the
    /// primary for now, it stays to be tried again.
    #[test]
    fn two_final_refusals_close_the_job() {
        let for_good = |provider| ProviderError::other_provider(provider, "HTTP 400");
        let for_now = |provider| ProviderError::transient(provider, "HTTP 503");
        for (first, second, kind) in [
            (
                for_good("cloudflare"),
                for_good("resend"),
                ProviderErrorKind::Permanent,
            ),
            (
                for_good("cloudflare"),
                for_now("resend"),
                ProviderErrorKind::Transient,
            ),
            (
                for_now("cloudflare"),
                for_good("resend"),
                ProviderErrorKind::Transient,
            ),
            (
                for_now("cloudflare"),
                for_now("resend"),
                ProviderErrorKind::Transient,
            ),
        ] {
            let both = after_both(&first, second);
            assert_eq!((both.provider, both.kind), ("resend", kind), "{first:?}");
        }
    }

    /// The primary rests when it is in trouble, not when it refuses one
    /// recipient or one sender: the next message may be fine there.
    #[test]
    fn a_refusal_of_one_message_does_not_rest_the_primary() {
        assert!(rests(&ProviderError::transient("cloudflare", "HTTP 503")));
        assert!(rests(&ProviderError::rate_limited(
            "cloudflare",
            None,
            "HTTP 429"
        )));
        assert!(!rests(&ProviderError::other_provider(
            "cloudflare",
            "HTTP 400"
        )));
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
