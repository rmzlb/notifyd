//! Message content leaves `jobs.payload` once nothing can read it again.
//!
//! A job's payload holds what the caller asked to send: subject, body,
//! rendered HTML, template variables, links (a one-time answer link in an
//! SMS, a reset URL), attachments. The worker needs it until the provider
//! accepts the message; after that, only metadata is read: the e-mail
//! envelope (`cc`, `reply_to`) for `GET /v1/jobs/:id` and the `tags` for the
//! template metrics. Everything else is dropped by the SQL function
//! `redact_job_payload` (migration 026), which replaces the payload with the
//! kept keys plus `redacted_at` and `content_bytes` (the size of what left).
//!
//! When:
//! - `sent` (the provider accepted, or the job was skipped): in the same
//!   write that records the send (worker.rs `mark_sent`, `mark_sent_batch`,
//!   `mark_skipped`), so no copy of the content outlives the send. One
//!   exception: an SMS smsmode accepted while a fallback is set keeps it until
//!   its delivery report, which may refuse the message (sms_relay.rs); the
//!   hourly sweep ends that wait past ten minutes;
//! - `failed` / `cancelled`: a human may still retry the job
//!   (`POST /v1/jobs/:id/retry`), which re-renders from the payload, so the
//!   content stays for [`RETRY_WINDOW`] after the last attempt. The hourly
//!   sweep ([`redact_final_jobs`]) then redacts it and `retry_job` refuses the
//!   job: an empty message must never go out;
//! - `pending` / `retry` / `processing`: never, the worker still needs it.
//!
//! `bounced` only follows `sent`; the sweep also covers it, and any `sent`
//! row an older binary left unredacted.

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::PgPool;

/// How long a `failed` or `cancelled` job keeps its content so an operator
/// can retry it after fixing the cause. Past it the content is redacted and
/// the retry is refused. Aligned with the 7-day retention of sent jobs.
pub const RETRY_WINDOW: Duration = Duration::days(7);

/// Redact every job in a final state whose content nothing can read any
/// more (see the module doc). Returns how many rows changed.
pub async fn redact_final_jobs(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let count: i64 =
        sqlx::query_scalar("SELECT redact_final_job_payloads(make_interval(secs => $1))")
            .bind(RETRY_WINDOW.num_seconds() as f64)
            .fetch_one(pool)
            .await?;
    Ok(count.max(0) as u64)
}

/// When the payload's content was redacted, if it was.
pub fn redacted_at(payload: &Value) -> Option<DateTime<Utc>> {
    payload
        .get("redacted_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|at| at.with_timezone(&Utc))
}

/// Database tests, on a real Postgres like the schema smoke test: they need
/// `DATABASE_URL` pointing at a `*_test` database (CI sets one) and remove
/// what they insert.
///
/// How redaction can fail, and the test that catches each:
/// 1. content still present after the provider accepted, on one of the
///    three writes that record a send → `db_sent_jobs_lose_their_content`;
/// 2. content gone before a retry needs it (a job in `pending`, `retry`,
///    `processing`, or `failed` within the window) → `db_the_sweep_spares_
///    jobs_that_may_still_run`;
/// 3. a retry of a redacted job sends an empty message → `db_retry_needs_
///    the_content`;
/// 4. a delivery report or a webhook breaks on a redacted job → `db_delivery_
///    reports_land_on_a_redacted_job` (the e-mail envelope is covered by 1:
///    `cc` and `reply_to` are kept);
/// 5. the hourly sweep and the migration backfill (same function) are not
///    idempotent → `db_the_sweep_spares_jobs_that_may_still_run` runs it twice.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::Delivery;
    use serde_json::json;
    use uuid::Uuid;

    async fn test_pool() -> Option<PgPool> {
        let url = std::env::var("DATABASE_URL").ok().filter(|url| {
            let without_query = url.split('?').next().unwrap_or_default();
            without_query
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .ends_with("_test")
        })?;
        let pool = PgPool::connect(&url).await.expect("connect");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrate");
        Some(pool)
    }

    async fn project(pool: &PgPool) -> String {
        let id = format!("test-redaction-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $1)")
            .bind(&id)
            .execute(pool)
            .await
            .expect("project");
        id
    }

    async fn remove_project(pool: &PgPool, project: &str) {
        sqlx::query("DELETE FROM jobs WHERE project_id = $1")
            .bind(project)
            .execute(pool)
            .await
            .expect("remove jobs");
        sqlx::query("DELETE FROM projects WHERE id = $1")
            .bind(project)
            .execute(pool)
            .await
            .expect("remove project");
    }

    /// An e-mail with everything a caller can put in a payload. No real
    /// address, link or token: `example.invalid` never resolves.
    fn full_payload() -> Value {
        json!({
            "subject": "Your appointment on {{day}}",
            "body": "Answer here: https://example.invalid/r/one-time-token-placeholder",
            "body_html": "<p>Answer <a href=\"https://example.invalid/r/one-time-token-placeholder\">here</a></p>",
            "url": "https://example.invalid/r/one-time-token-placeholder",
            "icon": "bell",
            "vars": {"day": "Monday", "first_name": "Placeholder"},
            "day": "Monday",
            "first_name": "Placeholder",
            "attachments": [{"filename": "a.pdf", "content": "QUJD"}],
            "email_headers": {"X-Entity-Ref-ID": "ref-1"},
            "track": {"opens": false},
            "transactional": true,
            "from_name": "Centre Placeholder",
            "cc": ["copy@example.invalid"],
            "reply_to": "orders@example.invalid",
            "tags": [{"name": "category", "value": "transactional"}],
        })
    }

    /// A job inserted as the API or an older binary would leave it:
    /// `claimed_at` says when its last attempt was.
    async fn job(
        pool: &PgPool,
        project: &str,
        channel: &str,
        status: &str,
        payload: &Value,
        claimed_days_ago: Option<i64>,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO jobs (project_id, channel, recipient, status, payload, claimed_at)
             VALUES ($1, $2, 'recipient@example.invalid', $3, $4,
                     CASE WHEN $5::bigint IS NULL THEN NULL
                          ELSE now() - make_interval(days => $5::int) END)
             RETURNING id",
        )
        .bind(project)
        .bind(channel)
        .bind(status)
        .bind(payload)
        .bind(claimed_days_ago)
        .fetch_one(pool)
        .await
        .expect("job")
    }

    async fn payload_of(pool: &PgPool, id: Uuid) -> Value {
        sqlx::query_scalar("SELECT payload FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("payload")
    }

    async fn status_of(pool: &PgPool, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("status")
    }

    /// Only the keys a post-send reader uses survive, plus the two markers.
    fn assert_redacted(payload: &Value, original: &Value) {
        let keys: Vec<&str> = payload
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["cc", "content_bytes", "redacted_at", "reply_to", "tags"],
            "redacted payload: {payload}"
        );
        assert_eq!(payload["cc"], original["cc"]);
        assert_eq!(payload["reply_to"], original["reply_to"]);
        assert_eq!(payload["tags"], original["tags"]);
        assert!(redacted_at(payload).is_some(), "redacted_at: {payload}");
        assert!(
            payload["content_bytes"].as_i64().unwrap_or(0) > 100,
            "content_bytes: {payload}"
        );
        let text = payload.to_string();
        assert!(
            !text.contains("one-time-token-placeholder") && !text.contains("Placeholder"),
            "content left in {text}"
        );
    }

    fn assert_intact(payload: &Value, original: &Value) {
        assert_eq!(payload, original, "payload changed: {payload}");
        assert!(redacted_at(payload).is_none());
    }

    #[tokio::test]
    async fn db_sent_jobs_lose_their_content() {
        let Some(pool) = test_pool().await else {
            eprintln!("DATABASE_URL not set to a *_test database: skipping DB test");
            return;
        };
        let project = project(&pool).await;
        let original = full_payload();

        // Single send, the per-job path.
        let single = job(&pool, &project, "email", "processing", &original, Some(0)).await;
        crate::worker::mark_sent(&pool, single, &Delivery::new("resend", Some("m-1".into())), false)
            .await
            .expect("mark_sent");
        assert_redacted(&payload_of(&pool, single).await, &original);
        assert_eq!(status_of(&pool, single).await, "sent");

        // The e-mail batch path: one UPDATE for the chunk.
        let first = job(&pool, &project, "email", "processing", &original, Some(0)).await;
        let second = job(&pool, &project, "email", "processing", &original, Some(0)).await;
        crate::worker::mark_sent_batch(
            &pool,
            &[
                (first, Delivery::new("resend", Some("m-2".into()))),
                (second, Delivery::new("resend", Some("m-3".into()))),
            ],
        )
        .await
        .expect("mark_sent_batch");
        assert_redacted(&payload_of(&pool, first).await, &original);
        assert_redacted(&payload_of(&pool, second).await, &original);

        // Skipped on an opt-out: terminal too, nothing will read it.
        let skipped = job(&pool, &project, "email", "processing", &original, Some(0)).await;
        crate::worker::mark_skipped(&pool, skipped)
            .await
            .expect("mark_skipped");
        assert_redacted(&payload_of(&pool, skipped).await, &original);

        remove_project(&pool, &project).await;
    }

    #[tokio::test]
    async fn db_the_sweep_spares_jobs_that_may_still_run() {
        let Some(pool) = test_pool().await else {
            eprintln!("DATABASE_URL not set to a *_test database: skipping DB test");
            return;
        };
        let project = project(&pool).await;
        let original = full_payload();

        let pending = job(&pool, &project, "email", "pending", &original, None).await;
        let retry = job(&pool, &project, "sms", "retry", &original, Some(10)).await;
        let processing = job(&pool, &project, "email", "processing", &original, Some(0)).await;
        let failed_recent = job(&pool, &project, "sms", "failed", &original, Some(6)).await;
        let failed_old = job(&pool, &project, "sms", "failed", &original, Some(8)).await;
        let cancelled_old = job(&pool, &project, "email", "cancelled", &original, Some(8)).await;
        // Left by a binary that did not redact on send; a bounced e-mail is
        // never deleted by the cleanup, so it would have kept its content forever.
        let sent_unredacted = job(&pool, &project, "email", "sent", &original, Some(0)).await;
        let bounced = job(&pool, &project, "email", "bounced", &original, Some(40)).await;

        // No count check: the other tests' sweeps run concurrently on the
        // same table, the rows say what happened.
        redact_final_jobs(&pool).await.expect("sweep");

        for id in [pending, retry, processing, failed_recent] {
            assert_intact(&payload_of(&pool, id).await, &original);
        }
        for id in [failed_old, cancelled_old, sent_unredacted, bounced] {
            assert_redacted(&payload_of(&pool, id).await, &original);
        }

        // Idempotent: a second pass (the migration backfill runs the same
        // function) changes nothing, not even the markers.
        let before = payload_of(&pool, failed_old).await;
        redact_final_jobs(&pool).await.expect("second sweep");
        assert_eq!(payload_of(&pool, failed_old).await, before);
        assert_intact(&payload_of(&pool, failed_recent).await, &original);

        remove_project(&pool, &project).await;
    }

    #[tokio::test]
    async fn db_retry_needs_the_content() {
        let Some(pool) = test_pool().await else {
            eprintln!("DATABASE_URL not set to a *_test database: skipping DB test");
            return;
        };
        let project = project(&pool).await;
        let original = full_payload();

        // Within the window: the retry re-arms the job with its content.
        let recent = job(&pool, &project, "sms", "failed", &original, Some(2)).await;
        let retried = crate::ops::retry_job(&pool, recent, Some(&project))
            .await
            .expect("retry within the window");
        assert_eq!(retried["status"], json!("retry"));
        assert_intact(&payload_of(&pool, recent).await, &original);

        // Past the window the sweep ran: the retry is refused, with the reason.
        let old = job(&pool, &project, "sms", "failed", &original, Some(8)).await;
        redact_final_jobs(&pool).await.expect("sweep");
        let refused = crate::ops::retry_job(&pool, old, Some(&project))
            .await
            .expect_err("retry of a redacted job");
        assert!(
            refused.to_string().contains("redacted"),
            "reason: {refused}"
        );
        assert_eq!(status_of(&pool, old).await, "failed");
        // Admin scope (no project) is refused the same way.
        assert!(crate::ops::retry_job(&pool, old, None).await.is_err());

        remove_project(&pool, &project).await;
    }

    #[tokio::test]
    async fn db_delivery_reports_land_on_a_redacted_job() {
        let Some(pool) = test_pool().await else {
            eprintln!("DATABASE_URL not set to a *_test database: skipping DB test");
            return;
        };
        let project = project(&pool).await;
        let original = json!({
            "body": "Answer here: https://example.invalid/r/one-time-token-placeholder",
            "sms": null,
            "rcs": null,
        });
        const SID: &str = "SM00000000000000000000000000000099";

        let sms = job(&pool, &project, "sms", "processing", &original, Some(0)).await;
        crate::worker::mark_sent(&pool, sms, &Delivery::new("twilio", Some(SID.into())), false)
            .await
            .expect("mark_sent");
        assert!(redacted_at(&payload_of(&pool, sms).await).is_some());

        let changed = crate::sms_status::record(
            &pool,
            "twilio",
            sms,
            SID,
            &crate::sms_status::Report::Delivered,
        )
        .await
        .expect("record")
        .expect("the report changes the job");
        assert_eq!(changed.event, "job.delivered");
        assert_eq!(changed.project_id, project);
        let delivered: bool =
            sqlx::query_scalar("SELECT delivered_at IS NOT NULL FROM jobs WHERE id = $1")
                .bind(sms)
                .fetch_one(&pool)
                .await
                .expect("delivered_at");
        assert!(delivered);

        remove_project(&pool, &project).await;
    }

    #[test]
    fn redacted_at_reads_the_marker_postgres_writes() {
        let at = redacted_at(&json!({"redacted_at": "2026-12-17T11:20:33.123456+00:00"}));
        assert_eq!(
            at.map(|t| t.to_rfc3339()),
            Some("2026-12-17T11:20:33.123456+00:00".to_string())
        );
        assert!(redacted_at(&json!({"subject": "still here"})).is_none());
        assert!(redacted_at(&json!({"redacted_at": 12})).is_none());
    }
}
