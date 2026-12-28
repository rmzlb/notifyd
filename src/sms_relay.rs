//! An SMS smsmode accepts and refuses a moment later leaves through the
//! fallback.
//!
//! smsmode answers `201` before it checks a message: `SPAM` (a link whose
//! domain it has not whitelisted), `ROUTE_NOT_AVAILABLE` or a reached limit
//! only come with the delivery report, after the worker recorded the send.
//! The report then puts the job back in the queue ([`relay`]) and the worker
//! sends it through `SMS_FALLBACK_PROVIDER` only (worker.rs `send_sms`).
//!
//! That needs the text, so a job smsmode accepted keeps its content until its
//! report when a fallback is set: a tenth of a second as a rule. Without a
//! report, the hourly sweep of redaction.rs drops it once ten minutes have
//! passed. Without its content the job bounces instead: an empty SMS must
//! never leave.

use crate::config::ConnectorsConfig;
use sqlx::PgPool;
use uuid::Uuid;

impl ConnectorsConfig {
    /// Whether an SMS smsmode refuses in its report has another way out.
    pub(crate) fn relays_refused_sms(&self) -> bool {
        self.sms_fallback.is_some()
            && self
                .sms
                .as_ref()
                .is_some_and(|sms| sms.provider == "smsmode" && sms.webhook_secret.is_some())
    }
}

/// Puts the SMS job `job_id` back in the queue after smsmode refused its
/// message `message_id`. False when the job is not waiting for that report
/// any more, or has lost its content: the refusal then bounces it.
pub(crate) async fn relay(
    pool: &PgPool,
    job_id: Uuid,
    message_id: &str,
    error: &str,
) -> Result<bool, sqlx::Error> {
    // `provider` and `provider_message_id` are NULL until the worker records
    // the send, which a report can beat by a few milliseconds; the worker's
    // write then leaves the job in the queue (worker.rs `mark_sent`).
    let queued = sqlx::query(
        "UPDATE jobs SET status = 'retry', next_retry_at = now(), error = $3, sent_at = NULL,
             provider = NULL, provider_message_id = NULL, refused_message_id = $2
         WHERE id = $1 AND channel = 'sms' AND status IN ('sent', 'processing')
           AND delivered_at IS NULL AND refused_message_id IS NULL
           AND (provider = 'smsmode' OR provider IS NULL)
           AND (provider_message_id = $2 OR provider_message_id IS NULL)
           AND NOT (payload ? 'redacted_at')",
    )
    .bind(job_id)
    .bind(message_id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(queued.rows_affected() > 0)
}

/// Database tests, on a real Postgres: they need `DATABASE_URL` pointing at a
/// `*_test` database and remove what they insert.
///
/// How the relay can fail, and the test that catches each:
/// 1. the SMS is lost: refused in the report and never queued again →
///    `db_a_refused_sms_is_queued_once_with_its_text`;
/// 2. the SMS leaves twice: a repeated report queues it again or bounces it
///    → the same test;
/// 3. the worker's late write of the first send takes the job out of the
///    queue → `db_a_report_that_beats_the_worker_still_relays`;
/// 4. an empty SMS leaves, its content already dropped →
///    `db_without_its_text_the_job_bounces`;
/// 5. the content outlives its report, or stays without a fallback →
///    `db_the_text_leaves_with_the_report`; the sweep drops it while the
///    report is on its way, or never does →
///    `db_the_sweep_waits_for_the_report_then_drops_the_text`;
/// 6. the fallback's own receipt is not recorded →
///    `db_the_fallback_s_receipt_lands_on_the_relayed_job`;
/// 7. the relayed job goes back to smsmode, in a loop → worker.rs
///    `a_relayed_sms_is_never_offered_to_the_primary_again`;
/// 8. a person who must not or cannot be reached is tried again →
///    smsmode_status.rs `only_what_another_provider_can_carry_is_relayed`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::Delivery;
    use crate::sms_status::{record, Report};
    use crate::worker::mark_sent;
    use serde_json::{json, Value};

    const REFUSED: &str = "smsmode-message-1";
    const TWILIO: &str = "SM00000000000000000000000000000001";

    async fn test_pool() -> Option<PgPool> {
        let url = std::env::var("DATABASE_URL").ok().filter(|url| {
            let without_query = url.split('?').next().unwrap_or_default();
            without_query
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .ends_with("_test")
        });
        let Some(url) = url else {
            eprintln!("DATABASE_URL not set to a *_test database: skipping DB test");
            return None;
        };
        let pool = PgPool::connect(&url).await.expect("connect");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrate");
        Some(pool)
    }

    /// An SMS job as the worker claims it, in its own project.
    async fn claimed_job(pool: &PgPool) -> Uuid {
        let project = format!("test-sms-relay-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $1)")
            .bind(&project)
            .execute(pool)
            .await
            .expect("project");
        sqlx::query_scalar(
            "INSERT INTO jobs (project_id, channel, recipient, status, payload, attempts, claimed_at)
             VALUES ($1, 'sms', '+33600000000', 'processing', $2, 1, now()) RETURNING id",
        )
        .bind(&project)
        .bind(json!({"body": "https://example.invalid/r/x", "sms": {"from": "CDMF"}}))
        .fetch_one(pool)
        .await
        .expect("job")
    }

    async fn remove(pool: &PgPool, job: Uuid) {
        let project: String =
            sqlx::query_scalar("DELETE FROM jobs WHERE id = $1 RETURNING project_id")
                .bind(job)
                .fetch_one(pool)
                .await
                .expect("remove job");
        sqlx::query("DELETE FROM projects WHERE id = $1")
            .bind(&project)
            .execute(pool)
            .await
            .expect("remove project");
    }

    /// Status, whether the text is still there, the message the job holds.
    async fn state(pool: &PgPool, job: Uuid) -> (String, bool, Option<String>) {
        let (status, payload, held): (String, Value, Option<String>) =
            sqlx::query_as("SELECT status, payload, provider_message_id FROM jobs WHERE id = $1")
                .bind(job)
                .fetch_one(pool)
                .await
                .expect("job state");
        (status, payload.get("body").is_some(), held)
    }

    fn state_is(status: &str, text: bool, held: Option<&str>) -> (String, bool, Option<String>) {
        (status.to_string(), text, held.map(str::to_string))
    }

    async fn accepted(pool: &PgPool, job: Uuid, by: &'static str, id: &str, keep: bool) {
        mark_sent(pool, job, &Delivery::new(by, Some(id.to_string())), keep)
            .await
            .expect("mark_sent");
    }

    async fn refuse(pool: &PgPool, job: Uuid) -> bool {
        relay(pool, job, REFUSED, "smsmode SPAM")
            .await
            .expect("relay")
    }

    async fn report(pool: &PgPool, job: Uuid, by: &'static str, id: &str, report: Report) -> bool {
        record(pool, by, job, id, &report)
            .await
            .expect("record")
            .is_some()
    }

    fn spam() -> Report {
        Report::Failed("smsmode SPAM".to_string())
    }

    #[tokio::test]
    async fn db_a_refused_sms_is_queued_once_with_its_text() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        accepted(&pool, job, "smsmode", REFUSED, true).await;
        assert_eq!(
            state(&pool, job).await,
            state_is("sent", true, Some(REFUSED))
        );

        assert!(refuse(&pool, job).await);
        assert_eq!(state(&pool, job).await, state_is("retry", true, None));
        let due: bool = sqlx::query_scalar("SELECT next_retry_at <= now() FROM jobs WHERE id = $1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .expect("next_retry_at");
        assert!(due);

        // smsmode repeats its report: nothing moves, before or during the
        // second send.
        for status in ["retry", "processing"] {
            sqlx::query("UPDATE jobs SET status = $2 WHERE id = $1")
                .bind(job)
                .bind(status)
                .execute(&pool)
                .await
                .expect("status");
            assert!(!refuse(&pool, job).await);
            assert!(!report(&pool, job, "smsmode", REFUSED, spam()).await);
            assert_eq!(state(&pool, job).await, state_is(status, true, None));
        }
        remove(&pool, job).await;
    }

    #[tokio::test]
    async fn db_a_report_that_beats_the_worker_still_relays() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        assert!(refuse(&pool, job).await);
        accepted(&pool, job, "smsmode", REFUSED, true).await;
        assert_eq!(state(&pool, job).await, state_is("retry", true, None));
        remove(&pool, job).await;
    }

    #[tokio::test]
    async fn db_without_its_text_the_job_bounces() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        accepted(&pool, job, "smsmode", REFUSED, false).await;
        assert!(!refuse(&pool, job).await);
        assert!(report(&pool, job, "smsmode", REFUSED, spam()).await);
        assert_eq!(
            state(&pool, job).await,
            state_is("bounced", false, Some(REFUSED))
        );
        remove(&pool, job).await;
    }

    #[tokio::test]
    async fn db_the_text_leaves_with_the_report() {
        let Some(pool) = test_pool().await else {
            return;
        };
        for (outcome, status) in [(Report::Delivered, "sent"), (spam(), "bounced")] {
            // The report comes after the worker's write.
            let job = claimed_job(&pool).await;
            accepted(&pool, job, "smsmode", REFUSED, true).await;
            assert!(report(&pool, job, "smsmode", REFUSED, outcome).await);
            assert_eq!(
                state(&pool, job).await,
                state_is(status, false, Some(REFUSED))
            );
            remove(&pool, job).await;
        }

        // The receipt comes before it.
        let job = claimed_job(&pool).await;
        assert!(report(&pool, job, "smsmode", REFUSED, Report::Delivered).await);
        accepted(&pool, job, "smsmode", REFUSED, true).await;
        assert_eq!(
            state(&pool, job).await,
            state_is("sent", false, Some(REFUSED))
        );
        remove(&pool, job).await;
    }

    #[tokio::test]
    async fn db_the_sweep_waits_for_the_report_then_drops_the_text() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        accepted(&pool, job, "smsmode", REFUSED, true).await;
        for (minutes, text) in [(0, true), (11, false)] {
            sqlx::query(
                "UPDATE jobs SET sent_at = now() - make_interval(mins => $2) WHERE id = $1",
            )
            .bind(job)
            .bind(minutes)
            .execute(&pool)
            .await
            .expect("sent_at");
            crate::redaction::redact_final_jobs(&pool)
                .await
                .expect("sweep");
            assert_eq!(
                state(&pool, job).await,
                state_is("sent", text, Some(REFUSED)),
                "{minutes} min"
            );
        }
        remove(&pool, job).await;
    }

    #[tokio::test]
    async fn db_the_fallback_s_receipt_lands_on_the_relayed_job() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        accepted(&pool, job, "smsmode", REFUSED, true).await;
        assert!(refuse(&pool, job).await);
        sqlx::query("UPDATE jobs SET status = 'processing' WHERE id = $1")
            .bind(job)
            .execute(&pool)
            .await
            .expect("claim");

        // Twilio's receipt may beat the worker's write of the second send.
        assert!(report(&pool, job, "twilio", TWILIO, Report::Delivered).await);
        accepted(&pool, job, "twilio", TWILIO, false).await;
        assert!(!report(&pool, job, "smsmode", REFUSED, spam()).await);
        assert_eq!(
            state(&pool, job).await,
            state_is("sent", false, Some(TWILIO))
        );
        remove(&pool, job).await;
    }

    /// A provider that gives no message id still gets its send recorded.
    #[tokio::test]
    async fn db_a_send_without_a_message_id_is_recorded() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let job = claimed_job(&pool).await;
        mark_sent(&pool, job, &Delivery::new("telnyx", None), false)
            .await
            .expect("mark_sent");
        assert_eq!(state(&pool, job).await, state_is("sent", false, None));
        remove(&pool, job).await;
    }
}
