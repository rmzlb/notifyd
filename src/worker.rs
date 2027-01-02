mod ios;

use crate::{
    connectors::{
        email::create_email_connector, in_app::InAppConnector, sms::SmsConnector, Channel,
        Connector, Delivery, ProviderError, ProviderErrorKind, SendRequest, SendResult,
    },
    db::{Job, JOB_COLUMNS},
    metrics, templates, workflow_engine, AppState,
};
use anyhow::Result;
use chrono::{Duration, Utc};
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;
use tracing::{error, info, warn};

pub async fn run(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    let interval = std::time::Duration::from_millis(state.config.worker.poll_interval_ms);
    info!(
        "Worker started, polling every {}ms, max {} attempts, email pacing {}/s",
        state.config.worker.poll_interval_ms,
        state.config.worker.max_attempts,
        state.config.worker.pacing.email_per_sec
    );

    let mut cleanup_interval = tokio::time::interval(std::time::Duration::from_secs(3600));
    cleanup_interval.tick().await; // skip first immediate tick
    let mut reaper_interval = tokio::time::interval(std::time::Duration::from_secs(60));
    reaper_interval.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                info!("Worker received shutdown signal");
                break;
            }
            _ = tokio::time::sleep(interval) => {
                if let Err(e) = process_batch(&state).await {
                    error!("Worker batch error: {}", e);
                }
                if let Err(e) = workflow_engine::resume_paused_runs(&state).await {
                    error!("Workflow resume error: {}", e);
                }
            }
            _ = cleanup_interval.tick() => {
                if let Err(e) = cleanup_old_jobs(&state).await {
                    error!("Job cleanup error: {}", e);
                }
            }
            _ = reaper_interval.tick() => {
                if let Err(e) = requeue_stuck_jobs(&state).await {
                    error!("Stuck job reaper error: {}", e);
                }
            }
        }
    }

    info!("Worker stopped");
}

/// Claim due jobs, most urgent first, skipping the lanes a provider asked
/// us to pause. The claim runs in one transaction with `FOR UPDATE SKIP
/// LOCKED`, so several workers never take the same job.
async fn process_batch(state: &Arc<AppState>) -> Result<()> {
    let now = Utc::now();
    let batch_size = state.config.worker.batch_size;
    let paused = state.pacer.paused_channels();

    let mut tx = state.pool.begin().await?;

    let jobs: Vec<Job> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        r#"
        SELECT {JOB_COLUMNS}
        FROM jobs
        WHERE status IN ('pending', 'retry')
          AND scheduled_at <= $1
          AND (next_retry_at IS NULL OR next_retry_at <= $1)
          AND NOT (channel = ANY($3))
        ORDER BY priority ASC, scheduled_at ASC
        LIMIT $2
        FOR UPDATE SKIP LOCKED
        "#
    )))
    .bind(now)
    .bind(batch_size)
    .bind(&paused)
    .fetch_all(&mut *tx)
    .await?;

    if jobs.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    info!("Processing {} jobs", jobs.len());

    let ids: Vec<uuid::Uuid> = jobs.iter().map(|j| j.id).collect();
    sqlx::query(
        "UPDATE jobs SET status='processing', attempts=attempts+1, claimed_at=now() WHERE id = ANY($1)",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // Plain emails go through the connector's batch path (one provider call
    // for up to `batch_max` messages); those not every provider carries and
    // every other channel dispatch one by one, a few in flight at a time.
    let (email_jobs, mut other_jobs): (Vec<_>, Vec<_>) =
        jobs.into_iter().partition(|j| j.channel == "email");
    let (email_batch_jobs, single_email_jobs): (Vec<_>, Vec<_>) = email_jobs
        .into_iter()
        .partition(|j| !leaves_alone(&j.payload));
    other_jobs.extend(single_email_jobs);

    if !email_batch_jobs.is_empty() {
        process_email_batch(state, email_batch_jobs).await;
    }

    if !other_jobs.is_empty() {
        use futures::stream::{self, StreamExt};
        const PARALLEL_DISPATCH: usize = 4;
        stream::iter(other_jobs)
            .for_each_concurrent(PARALLEL_DISPATCH, |job| async move {
                let result = dispatch_job(state, &job).await;
                finalize_job_result(state, &job, result).await;
            })
            .await;
    }

    Ok(())
}

/// Route plain email jobs through `send_batch()`: for Resend that is
/// `POST /emails/batch`; connectors without native batch loop `send()`.
async fn process_email_batch(state: &Arc<AppState>, jobs: Vec<Job>) {
    let config = match &state.config.connectors.email {
        Some(c) => c.clone(),
        None => {
            error!(
                "Email connector not configured — failing {} jobs",
                jobs.len()
            );
            for job in &jobs {
                finalize_job_result(
                    state,
                    job,
                    Err(ProviderError::permanent(
                        "none",
                        "email connector not configured",
                    )),
                )
                .await;
            }
            return;
        }
    };

    let ctx = EmailContext::load(state, &jobs).await;
    let mut prepared: Vec<(Job, SendRequest)> = Vec::with_capacity(jobs.len());
    for job in jobs {
        // A transactional job skips the preference re-check: the API already
        // marked it undeclinable, and the worker must not undo that decision.
        // Suppressions are handled elsewhere and still apply.
        if let Some(sub_id) = job
            .subscriber_id
            .as_ref()
            .filter(|_| !is_transactional(&job.payload))
        {
            let allowed = if ctx.preferences_loaded {
                ctx.preference_allows(
                    &job.project_id,
                    sub_id,
                    &job.channel,
                    job.topic.as_deref(),
                    job.template_id.as_deref(),
                )
            } else {
                workflow_engine::check_preference(
                    state,
                    &job.project_id,
                    sub_id,
                    &job.channel,
                    job.topic.as_deref(),
                    job.template_id.as_deref(),
                )
                .await
            };
            if !allowed {
                info!(
                    "Job {} skipped ({})",
                    job.id,
                    crate::topics::skip_reason(&job.channel, job.topic.as_deref())
                );
                finalize_skipped(state, &job).await;
                continue;
            }
        }

        match build_send_request(state, &job, Some(&ctx)).await {
            Ok(req) => prepared.push((job, req)),
            Err(e) => finalize_job_result(state, &job, Err(e)).await,
        }
    }

    if prepared.is_empty() {
        return;
    }

    let (connector, fallback) = email_connectors(state, config, None);
    let chunk_size = connector.batch_max().max(1);
    for chunk in prepared.chunks(chunk_size) {
        // One provider request per chunk: one token.
        state.pacer.acquire("email").await;
        let reqs: Vec<SendRequest> = chunk.iter().map(|(_, r)| r.clone()).collect();
        let started = Instant::now();
        let mut results = connector.send_batch(&reqs).await;
        metrics::observe_latency(
            "email",
            connector.provider(),
            started.elapsed().as_secs_f64(),
        );

        // A provider rejects a whole batch (4xx) when a single item is bad,
        // e.g. one malformed address among a hundred. Sending the items one
        // by one lets the 99 good ones go and pins the failure on the bad one.
        if chunk.len() > 1 && all_permanent(&results) {
            warn!(
                "Email batch of {} rejected permanently — retrying items individually",
                chunk.len()
            );
            results = Vec::with_capacity(reqs.len());
            for req in &reqs {
                state.pacer.acquire("email").await;
                results.push(connector.send(req).await);
            }
        }

        // Failover: what the primary could not take (429, 5xx, network) goes
        // out through the fallback now, and the primary rests.
        if let Some(fallback) = &fallback {
            results =
                failover_results(state, connector.as_ref(), fallback.as_ref(), &reqs, results)
                    .await;
        }

        // Accepted messages: one UPDATE for the chunk; failures keep the
        // per-job path (rare, and each needs its own decision).
        let mut sent: Vec<(&Job, Delivery)> = Vec::new();
        for ((job, _), result) in chunk.iter().zip(results.into_iter()) {
            match result {
                Ok(delivery) => sent.push((job, delivery)),
                Err(err) => finalize_job_result(state, job, Err(err)).await,
            }
        }
        finalize_sent_batch(state, &sent, &ctx.webhook_projects).await;
    }
}

/// Mark a chunk of accepted jobs `sent` in one statement, then metrics and
/// webhooks per job. Falls back to per-job updates if the batch update fails.
async fn finalize_sent_batch(
    state: &Arc<AppState>,
    sent: &[(&Job, Delivery)],
    webhook_projects: &std::collections::HashSet<String>,
) {
    if sent.is_empty() {
        return;
    }
    let accepted: Vec<(uuid::Uuid, Delivery)> =
        sent.iter().map(|(j, d)| (j.id, d.clone())).collect();
    if let Err(e) = mark_sent_batch(&state.pool, &accepted).await {
        warn!("batch sent update failed ({}), marking jobs one by one", e);
        for (job, delivery) in sent {
            finalize_job_result(state, job, Ok(delivery.clone())).await;
        }
        return;
    }
    for (job, delivery) in sent {
        metrics::record_outcome(&job.channel, delivery.provider, "sent");
        if webhook_projects.contains(&job.project_id) {
            fire_terminal_webhooks(state, job, "sent");
        }
    }
    info!("{} job(s) sent via {}", sent.len(), sent[0].1.provider);
}

/// The email connectors of one message, or of messages without files
/// (`failover::seats`).
fn email_connectors(
    state: &Arc<AppState>,
    primary: crate::config::EmailConfig,
    req: Option<&SendRequest>,
) -> (Box<dyn Connector>, Option<Box<dyn Connector>>) {
    let fallback = state.config.connectors.email_fallback.clone();
    let resting = fallback.is_some() && state.email_breaker.is_open();
    if resting {
        info!(
            "Email primary provider resting ({:?} left)",
            state.email_breaker.open_for().unwrap_or_default()
        );
    }
    crate::failover::seats(
        create_email_connector(primary),
        fallback.map(create_email_connector),
        resting,
        req,
    )
}

fn should_fail_over(result: &SendResult) -> bool {
    matches!(result, Err(e) if e.other_provider || crate::failover::rests(e))
}

/// One SMS through `primary`, else through `fallback` when the primary cannot
/// take it. No breaker: SMS leave one by one, and asking the primary again
/// costs one request. With both refusing, the fallback's answer decides.
/// A message the primary took and refused in its report (sms_relay.rs) is
/// never offered to it again.
async fn send_sms(
    primary: &dyn Connector,
    fallback: Option<&dyn Connector>,
    refused_after_accepting: bool,
    req: &SendRequest,
) -> SendResult {
    let first = if refused_after_accepting {
        Err(ProviderError::other_provider(
            primary.provider(),
            "refused in its delivery report",
        ))
    } else {
        timed_send(primary, req).await
    };
    let (Some(fallback), Err(why)) = (fallback.filter(|_| should_fail_over(&first)), &first) else {
        return first;
    };
    warn!(
        "SMS failover: refused by {} ({}), sending through {}",
        primary.provider(),
        why.kind_label(),
        fallback.provider()
    );
    let second = timed_send(fallback, req).await;
    let outcome = if second.is_ok() { "sent" } else { "failed" };
    metrics::record_sms_failover(primary.provider(), fallback.provider(), outcome);
    second
}

async fn timed_send(connector: &dyn Connector, req: &SendRequest) -> SendResult {
    let started = Instant::now();
    let result = connector.send(req).await;
    metrics::observe_latency(
        connector.channel().as_str(),
        connector.provider(),
        started.elapsed().as_secs_f64(),
    );
    result
}

/// Re-send through `fallback` every request the primary refused and another
/// provider may take. The primary rests when it is the one in trouble.
async fn failover_results(
    state: &Arc<AppState>,
    primary: &dyn Connector,
    fallback: &dyn Connector,
    reqs: &[SendRequest],
    mut results: Vec<SendResult>,
) -> Vec<SendResult> {
    let to_retry: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, r)| should_fail_over(r))
        .map(|(i, _)| i)
        .collect();
    if to_retry.is_empty() {
        return results;
    }
    let in_trouble = results
        .iter()
        .any(|result| matches!(result, Err(e) if crate::failover::rests(e)));
    if in_trouble {
        let seconds = state.config.worker.pacing.failover_cooldown_secs.max(1);
        state
            .email_breaker
            .trip(std::time::Duration::from_secs(seconds));
    }
    for i in to_retry {
        let Err(refusal) = results[i].clone() else {
            continue;
        };
        warn!(
            "Email failover: refused by {} ({}), sending through {}{}",
            primary.provider(),
            refusal.message,
            fallback.provider(),
            if in_trouble { ", primary rests" } else { "" }
        );
        state.pacer.acquire("email").await;
        let started = Instant::now();
        let second = fallback.send(&reqs[i]).await;
        metrics::observe_latency(
            "email",
            fallback.provider(),
            started.elapsed().as_secs_f64(),
        );
        let outcome = if second.is_ok() { "sent" } else { "failed" };
        metrics::record_failover(primary.provider(), fallback.provider(), outcome);
        match second {
            Ok(delivery) => results[i] = Ok(delivery),
            Err(second) => results[i] = Err(crate::failover::after_both(&refusal, second)),
        }
    }
    results
}

fn all_permanent(results: &[SendResult]) -> bool {
    !results.is_empty()
        && results
            .iter()
            .all(|r| matches!(r, Err(e) if e.kind == ProviderErrorKind::Permanent))
}

/// Backoff for transient errors, by attempt number (1-based), with ±20 %
/// jitter so a burst of failures does not come back as one burst of retries.
pub fn retry_delay(attempt: i32) -> Duration {
    const SCHEDULE_SECS: [i64; 5] = [30, 120, 600, 1800, 7200];
    let index = (attempt.max(1) as usize - 1).min(SCHEDULE_SECS.len() - 1);
    let base = SCHEDULE_SECS[index];
    let jitter = jitter_fraction();
    let with_jitter = (base as f64 * (1.0 + jitter)).round() as i64;
    Duration::seconds(with_jitter.max(1))
}

/// Uniform in [-0.2, 0.2] from the clock: no RNG dependency needed for
/// spreading retries.
fn jitter_fraction() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos % 401) as f64 / 1000.0 - 0.2
}

async fn finalize_skipped(state: &Arc<AppState>, job: &Job) {
    if let Err(e) = mark_skipped(&state.pool, job.id).await {
        error!("Failed to mark job {} as skipped: {}", job.id, e);
        return;
    }
    metrics::record_outcome(&job.channel, "skipped", "skipped");
    fire_terminal_webhooks(state, job, "sent");
}

/// Skipped on an opt-out: terminal, recorded as `sent` by `skipped`, and
/// the content leaves the payload like after a send.
pub(crate) async fn mark_skipped(pool: &sqlx::PgPool, job_id: uuid::Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE jobs SET status='sent', sent_at=now(), error=NULL, provider='skipped',
             payload = redact_job_payload(payload)
         WHERE id=$1",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// One UPDATE for a chunk of accepted e-mails (the batch path); same
/// redaction as [`mark_sent`].
pub(crate) async fn mark_sent_batch(
    pool: &sqlx::PgPool,
    sent: &[(uuid::Uuid, Delivery)],
) -> Result<()> {
    let ids: Vec<uuid::Uuid> = sent.iter().map(|(id, _)| *id).collect();
    let providers: Vec<String> = sent.iter().map(|(_, d)| d.provider.to_string()).collect();
    let message_ids: Vec<Option<String>> = sent
        .iter()
        .map(|(_, d)| d.provider_message_id.clone())
        .collect();
    sqlx::query(
        r#"
        UPDATE jobs SET status='sent', sent_at=now(), error=NULL, provider=r.provider, provider_message_id=r.mid,
                        payload = redact_job_payload(payload)
        FROM unnest($1::uuid[], $2::text[], $3::text[]) AS r(id, provider, mid)
        WHERE jobs.id = r.id
        "#,
    )
    .bind(&ids)
    .bind(&providers)
    .bind(&message_ids)
    .execute(pool)
    .await?;
    Ok(())
}

/// Move the job to its next state from the provider's answer:
/// - accepted → `sent`, with provider and provider_message_id;
/// - rate limited → back to `retry` without consuming an attempt, and the
///   lane pauses for `Retry-After` (or the default pause);
/// - permanent or suppressed → `failed` now;
/// - transient → `retry` with backoff, `failed` after `max_attempts`.
async fn finalize_job_result(state: &Arc<AppState>, job: &Job, result: SendResult) {
    let new_status = match result {
        Ok(delivery) => {
            // The text may still be needed: see sms_relay.rs.
            let keep_content = job.channel == "sms"
                && delivery.provider == "smsmode"
                && state.config.connectors.relays_refused_sms();
            if let Err(e) = mark_sent(&state.pool, job.id, &delivery, keep_content).await {
                error!("Failed to mark job {} as sent: {}", job.id, e);
                return;
            }
            metrics::record_outcome(&job.channel, delivery.provider, "sent");
            info!(
                "Job {} sent via {}{}",
                job.id,
                delivery.provider,
                delivery
                    .provider_message_id
                    .as_deref()
                    .map(|id| format!(" ({id})"))
                    .unwrap_or_default()
            );
            "sent"
        }
        Err(err) => {
            metrics::record_provider_error(&job.channel, err.provider, err.kind_label());
            let attempts = job.attempts + 1; // the claim already incremented the row
            let max = job.max_attempts.max(1);
            let err_msg = err.to_string();

            match &err.kind {
                ProviderErrorKind::RateLimited { retry_after } => {
                    let pause = state.pacer.pause(&job.channel, *retry_after);
                    metrics::record_lane_pause(&job.channel);
                    metrics::record_outcome(&job.channel, err.provider, "rate_limited");
                    let next_retry = Utc::now() + Duration::milliseconds(pause.as_millis() as i64);
                    if let Err(db_e) = sqlx::query(
                        "UPDATE jobs SET status='retry', attempts=GREATEST(attempts-1, 0), error=$2, next_retry_at=$3 WHERE id=$1",
                    )
                    .bind(job.id)
                    .bind(&err_msg)
                    .bind(next_retry)
                    .execute(&state.pool)
                    .await
                    {
                        error!("Failed to requeue rate-limited job {}: {}", job.id, db_e);
                        return;
                    }
                    warn!(
                        "Job {} rate limited by {} — lane {} paused {:?}",
                        job.id, err.provider, job.channel, pause
                    );
                    "retry"
                }
                ProviderErrorKind::Permanent | ProviderErrorKind::Suppressed => {
                    if let Err(db_e) = mark_failed(state, job, &err_msg).await {
                        error!("Failed to mark job {} as failed: {}", job.id, db_e);
                        return;
                    }
                    metrics::record_outcome(&job.channel, err.provider, "failed");
                    warn!(
                        "Job {} failed without retry ({}): {}",
                        job.id,
                        err.kind_label(),
                        err_msg
                    );
                    "failed"
                }
                ProviderErrorKind::Transient if attempts >= max => {
                    if let Err(db_e) = mark_failed(state, job, &err_msg).await {
                        error!("Failed to mark job {} as failed: {}", job.id, db_e);
                        return;
                    }
                    metrics::record_outcome(&job.channel, err.provider, "failed");
                    error!(
                        "Job {} failed permanently after {} attempts: {}",
                        job.id, attempts, err_msg
                    );
                    "failed"
                }
                ProviderErrorKind::Transient => {
                    let delay = retry_delay(attempts);
                    let next_retry = Utc::now() + delay;
                    if let Err(db_e) = sqlx::query(
                        "UPDATE jobs SET status='retry', error=$2, next_retry_at=$3 WHERE id=$1",
                    )
                    .bind(job.id)
                    .bind(&err_msg)
                    .bind(next_retry)
                    .execute(&state.pool)
                    .await
                    {
                        error!("Failed to mark job {} as retry: {}", job.id, db_e);
                        return;
                    }
                    metrics::record_outcome(&job.channel, err.provider, "retry");
                    warn!(
                        "Job {} retry in {}s (attempt {}/{}): {}",
                        job.id,
                        delay.num_seconds(),
                        attempts,
                        max,
                        err_msg
                    );
                    "retry"
                }
            }
        }
    };

    if new_status == "sent" || new_status == "failed" {
        fire_terminal_webhooks(state, job, new_status);
    }
}

/// `sent`, unless a Twilio failure callback for this very message got in
/// first and bounced the job (twilio_status.rs): that bounce stays. A bounce
/// of another message, from an earlier attempt Twilio took after all, is
/// cleared: the job now stands for the message just sent.
///
/// The same write drops the message content from the payload (migration
/// 026, src/redaction.rs): nothing reads it after the provider has it, unless
/// `keep_content` says a report still to come may need it (sms_relay.rs). When
/// that report already put the job back in the queue, nothing is written.
pub(crate) async fn mark_sent(
    pool: &sqlx::PgPool,
    job_id: uuid::Uuid,
    delivery: &Delivery,
    keep_content: bool,
) -> Result<()> {
    sqlx::query(
        "UPDATE jobs SET
             status = CASE WHEN status = 'bounced' AND provider_message_id = $3 THEN 'bounced' ELSE 'sent' END,
             error = CASE WHEN status = 'bounced' AND provider_message_id = $3 THEN error END,
             bounced_at = CASE WHEN status = 'bounced' AND provider_message_id = $3 THEN bounced_at END,
             sent_at = now(), provider = $2, provider_message_id = $3,
             payload = CASE WHEN $4 AND status = 'processing' AND delivered_at IS NULL
                            THEN payload ELSE redact_job_payload(payload) END
         WHERE id = $1 AND (refused_message_id IS NULL OR refused_message_id IS DISTINCT FROM $3)",
    )
    .bind(job_id)
    .bind(delivery.provider)
    .bind(&delivery.provider_message_id)
    .bind(keep_content)
    .execute(pool)
    .await?;
    Ok(())
}

async fn mark_failed(state: &Arc<AppState>, job: &Job, error: &str) -> Result<()> {
    sqlx::query("UPDATE jobs SET status='failed', error=$2 WHERE id=$1")
        .bind(job.id)
        .bind(error)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Outbound webhooks on terminal states, decoupled from the DB update.
fn fire_terminal_webhooks(state: &Arc<AppState>, job: &Job, status: &str) {
    let pool = state.pool.clone();
    let job_id = job.id;
    let channel = job.channel.clone();
    let subscriber_id = job.subscriber_id.clone();
    let project_id = job.project_id.clone();
    let status = status.to_string();
    tokio::spawn(async move {
        if let Err(e) = crate::webhooks::fire_webhooks(
            &pool,
            &project_id,
            &format!("job.{}", status),
            job_id,
            &channel,
            subscriber_id.as_deref(),
        )
        .await
        {
            warn!("Webhook fire error: {}", e);
        }
    });
}

/// Resolve the per-project sender override for the email channel.
/// TOML-configured projects win (static config), then the projects table.
/// Any lookup failure falls back to the instance default — a bad from
/// must never block a send.
/// `settings.tracking` of a project; on when unset or unreadable.
async fn resolve_project_tracking(
    state: &Arc<AppState>,
    project_id: &str,
) -> crate::tracking::Tracking {
    match sqlx::query_scalar::<_, Option<Value>>("SELECT settings FROM projects WHERE id = $1")
        .bind(project_id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(settings) => crate::tracking::Tracking::from_settings(settings.flatten().as_ref()),
        Err(e) => {
            warn!("tracking settings lookup failed for {} ({})", project_id, e);
            crate::tracking::Tracking::ON
        }
    }
}

async fn resolve_project_from(
    state: &Arc<AppState>,
    project_id: &str,
) -> (Option<String>, Option<String>) {
    if let Some(p) = state.config.projects.get(project_id) {
        if p.from_email.is_some() {
            return (p.from_email.clone(), p.from_name.clone());
        }
    }
    match sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT from_email, from_name FROM projects WHERE id = $1",
    )
    .bind(project_id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => (None, None),
        Err(e) => {
            warn!(
                "from_email lookup failed for project {} ({}) — using instance default",
                project_id, e
            );
            (None, None)
        }
    }
}

/// Sender of one email job: the project's identity, whose display name the
/// request's `from_name` replaces when it is valid. `from_local_part` may
/// change what precedes the `@` of the project address, never its domain:
/// that domain is the one verified with the provider.
fn job_sender(
    project: (Option<String>, Option<String>),
    payload: &Value,
) -> (Option<String>, Option<String>) {
    let requested = payload
        .get("from_name")
        .and_then(Value::as_str)
        .and_then(|raw| crate::connectors::normalize_sender_name(raw).ok().flatten());
    let local_part = payload
        .get("from_local_part")
        .and_then(Value::as_str)
        .and_then(|raw| {
            crate::connectors::normalize_sender_local_part(raw)
                .ok()
                .flatten()
        });
    match project {
        (Some(email), project_name) => {
            let address = local_part
                .and_then(|local| crate::connectors::address_with_local_part(&email, &local))
                .unwrap_or(email);
            (Some(address), requested.or(project_name))
        }
        // No project address: the connector falls back to the instance's,
        // which only a per-message name may rename.
        (None, _) => (None, requested),
    }
}

/// Build the `SendRequest` for a job (template render + metadata). Shared by
/// the email batch path and the per-job dispatch.
/// Per-batch lookups done once instead of once per job: sender identity per
/// project and active suppressions for the recipients of the batch.
#[derive(Default)]
struct EmailContext {
    /// False when the suppression prefetch failed: fall back to per-job checks
    /// rather than sending to an address that may be blocked.
    suppressions_loaded: bool,
    senders: std::collections::HashMap<String, (Option<String>, Option<String>)>,
    /// Per-project open/click tracking switches (`settings.tracking`).
    tracking: std::collections::HashMap<String, crate::tracking::Tracking>,
    /// (project, lower(email)) → (reason, scope, since)
    suppressions:
        std::collections::HashMap<(String, String), (String, String, chrono::DateTime<Utc>)>,
    /// (project, subscriber) → [(channel, workflow_id, enabled)]
    preferences: std::collections::HashMap<(String, String), Vec<(String, String, bool)>>,
    preferences_loaded: bool,
    /// Projects with at least one enabled outbound webhook.
    webhook_projects: std::collections::HashSet<String>,
}

impl EmailContext {
    async fn load(state: &Arc<AppState>, jobs: &[Job]) -> Self {
        let mut ctx = Self::default();
        let mut projects: Vec<String> = jobs.iter().map(|j| j.project_id.clone()).collect();
        projects.sort();
        projects.dedup();
        for project in &projects {
            let from = resolve_project_from(state, project).await;
            ctx.senders.insert(project.clone(), from);
            ctx.tracking.insert(
                project.clone(),
                resolve_project_tracking(state, project).await,
            );
        }
        ctx.webhook_projects =
            crate::webhooks::projects_with_webhooks(&state.pool, &projects).await;
        let recipients: Vec<String> = jobs.iter().map(|j| j.recipient.to_lowercase()).collect();
        let rows: Result<
            Vec<(String, String, String, String, chrono::DateTime<Utc>)>,
            sqlx::Error,
        > = sqlx::query_as(
            "SELECT project_id, lower(email), reason, scope, created_at FROM email_suppressions
             WHERE project_id = ANY($1) AND lower(email) = ANY($2) AND released_at IS NULL",
        )
        .bind(&projects)
        .bind(&recipients)
        .fetch_all(&state.pool)
        .await;
        let rows = match rows {
            Ok(rows) => {
                ctx.suppressions_loaded = true;
                rows
            }
            Err(e) => {
                warn!(
                    "suppression prefetch failed ({}), falling back to per-job checks",
                    e
                );
                Vec::new()
            }
        };
        let subscribers: Vec<String> = jobs
            .iter()
            .filter_map(|j| j.subscriber_id.clone())
            .collect();
        if !subscribers.is_empty() {
            let prefs: Result<Vec<(String, String, String, String, bool)>, sqlx::Error> = sqlx::query_as(
                "SELECT project_id, subscriber_id, channel, workflow_id, enabled FROM subscriber_preferences
                 WHERE project_id = ANY($1) AND subscriber_id = ANY($2)",
            )
            .bind(&projects)
            .bind(&subscribers)
            .fetch_all(&state.pool)
            .await;
            match prefs {
                Ok(rows) => {
                    ctx.preferences_loaded = true;
                    for (project, sub, channel, workflow, enabled) in rows {
                        ctx.preferences
                            .entry((project, sub))
                            .or_default()
                            .push((channel, workflow, enabled));
                    }
                }
                Err(e) => warn!(
                    "preference prefetch failed ({}), falling back to per-job checks",
                    e
                ),
            }
        } else {
            ctx.preferences_loaded = true;
        }
        for (project, email, reason, scope, since) in rows {
            // 'all' wins over 'marketing' for the same address.
            let entry = ctx.suppressions.entry((project, email)).or_insert((
                reason.clone(),
                scope.clone(),
                since,
            ));
            if scope == "all" {
                *entry = (reason, scope, since);
            }
        }
        ctx
    }

    /// Same decision as `workflow_engine::check_preference`, from memory:
    /// topic, then workflow, then channel, then global; default allowed.
    /// Callers must skip this for transactional jobs, see [`is_transactional`].
    fn preference_allows(
        &self,
        project: &str,
        subscriber: &str,
        channel: &str,
        topic: Option<&str>,
        workflow: Option<&str>,
    ) -> bool {
        match self
            .preferences
            .get(&(project.to_string(), subscriber.to_string()))
        {
            Some(rows) => crate::topics::allowed(rows, channel, topic, workflow),
            None => true,
        }
    }

    /// Same answer as `deliverability::active_suppression`, from memory.
    fn suppression(&self, project: &str, email: &str, marketing: bool) -> Option<String> {
        let (reason, scope, since) = self
            .suppressions
            .get(&(project.to_string(), email.to_lowercase()))?;
        if scope == "all" || marketing {
            Some(format!(
                "{} on {} — release it via DELETE /v1/suppressions to send again",
                reason,
                since.format("%Y-%m-%d")
            ))
        } else {
            None
        }
    }
}

async fn build_send_request(
    state: &Arc<AppState>,
    job: &Job,
    ctx: Option<&EmailContext>,
) -> Result<SendRequest, ProviderError> {
    let (subject, body, body_html) = if let Some(tmpl_id) = &job.template_id {
        let tmpl: Option<crate::db::Template> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM templates WHERE project_id=$1 AND id=$2 AND channel=$3",
            crate::db::TEMPLATE_COLUMNS
        )))
        .bind(&job.project_id)
        .bind(tmpl_id)
        .bind(&job.channel)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| ProviderError::transient("database", e.to_string()))?;

        if let Some(t) = tmpl {
            let vars = job
                .payload
                .get("vars")
                .cloned()
                .unwrap_or(job.payload.clone());
            (
                t.subject.map(|s| templates::render(&s, &vars)),
                templates::render(&t.body, &vars),
                t.body_html.map(|h| templates::render(&h, &vars)),
            )
        } else {
            inline_from_payload(&job.payload)
        }
    } else {
        inline_from_payload(&job.payload)
    };

    let mut metadata = job.payload.clone();
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("project_id".into(), Value::String(job.project_id.clone()));
        if let Some(sid) = &job.subscriber_id {
            obj.insert("subscriber_id".into(), Value::String(sid.clone()));
        }
        // Twilio and smsmode report SMS/RCS delivery to a URL naming its job.
        if matches!(job.channel.as_str(), "sms" | "rcs") {
            obj.insert(
                crate::connectors::sms::JOB_ID_METADATA.into(),
                Value::String(job.id.to_string()),
            );
        }
    }

    if job.channel == "email" {
        let marketing = is_marketing_email(job);

        // Suppressed address: fail before the provider. A commercial
        // unsubscribe only stops marketing; bounces and complaints stop all.
        let suppressed = match ctx {
            Some(c) if c.suppressions_loaded => {
                c.suppression(&job.project_id, &job.recipient, marketing)
            }
            _ => crate::deliverability::active_suppression(
                &state.pool,
                &job.project_id,
                &job.recipient,
                marketing,
            )
            .await
            .map_err(|e| ProviderError::transient("database", e.to_string()))?,
        };
        if let Some(reason) = suppressed {
            return Err(ProviderError::suppressed(reason));
        }

        // Bulk email leaves with List-Unsubscribe + one-click (RFC 8058),
        // unless the caller already set its own. Needs PUBLIC_URL to build
        // the link this instance hosts.
        if marketing {
            if let Some(public_url) = crate::unsubscribe::public_url() {
                if let Some(obj) = metadata.as_object_mut() {
                    let headers = obj
                        .entry("email_headers")
                        .or_insert_with(|| Value::Object(Default::default()));
                    if let Some(h) = headers.as_object_mut() {
                        let already = h.keys().any(|k| k.eq_ignore_ascii_case("List-Unsubscribe"));
                        if !already {
                            let generated = crate::unsubscribe::headers_for(
                                &state.config.server.jwt_secret,
                                &public_url,
                                &job.project_id,
                                &job.recipient,
                                job.topic.as_deref(),
                            );
                            if let Some(g) = generated.as_object() {
                                for (k, v) in g {
                                    h.insert(k.clone(), v.clone());
                                }
                            }
                            info!(
                                "Job {}: List-Unsubscribe headers added (bulk email)",
                                job.id
                            );
                        }
                    }
                }
            }
        }

        // Tag the outgoing email with its job id: Resend echoes tags back in
        // webhook events, which is how a bounce finds its way to this job.
        if let Some(obj) = metadata.as_object_mut() {
            let tags = obj
                .entry("tags")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = tags.as_array_mut() {
                arr.push(serde_json::json!({
                    "name": crate::deliverability::JOB_ID_TAG,
                    "value": job.id.to_string(),
                }));
            }
        }
    }

    let (from_email, from_name) = if job.channel == "email" {
        let project = match ctx.and_then(|c| c.senders.get(&job.project_id)) {
            Some(from) => from.clone(),
            None => resolve_project_from(state, &job.project_id).await,
        };
        job_sender(project, &job.payload)
    } else {
        (None, None)
    };

    // Open pixel and tracked links, when this instance has a public URL and
    // neither the project nor the request turned tracking off.
    let body_html = match (
        &body_html,
        job.channel.as_str(),
        crate::unsubscribe::public_url(),
    ) {
        (Some(html), "email", Some(public_url)) => {
            let project_tracking = match ctx.and_then(|c| c.tracking.get(&job.project_id)) {
                Some(t) => *t,
                None => resolve_project_tracking(state, &job.project_id).await,
            };
            let tracking = project_tracking.with_request(&job.payload);
            let in_scope = tracking.applies(is_marketing_email(job), &job.payload);
            if !in_scope || (!tracking.opens && !tracking.clicks) {
                body_html.clone()
            } else {
                Some(crate::tracking::instrument(
                    html,
                    &state.config.server.jwt_secret,
                    &public_url,
                    job.id,
                    tracking,
                ))
            }
        }
        _ => body_html,
    };

    Ok(SendRequest {
        recipient: job.recipient.clone(),
        subject,
        body,
        body_html,
        from_email,
        from_name,
        metadata,
    })
}

/// A job claimed more than `STUCK_AFTER` ago and still `processing` was in
/// the hands of a worker that died (crash, OOM, hard restart) before it could
/// record an outcome. Put it back in the queue; the attempt it consumed
/// stays consumed, so a job that crashes the worker every time still ends
/// `failed` instead of looping forever.
pub const STUCK_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

async fn requeue_stuck_jobs(state: &Arc<AppState>) -> Result<()> {
    let requeued = sqlx::query(
        r#"
        UPDATE jobs
        SET status = CASE WHEN attempts >= max_attempts THEN 'failed' ELSE 'retry' END,
            next_retry_at = now(),
            error = COALESCE(error, '') || ' [requeued: worker lost the job while processing]'
        WHERE status = 'processing'
          AND claimed_at IS NOT NULL
          AND claimed_at < now() - make_interval(secs => $1)
        "#,
    )
    .bind(STUCK_AFTER.as_secs_f64())
    .execute(&state.pool)
    .await?;
    if requeued.rows_affected() > 0 {
        warn!(
            "Reaper: {} job(s) stuck in processing were re-queued",
            requeued.rows_affected()
        );
        metrics::record_outcome("all", "reaper", "requeued");
    }
    Ok(())
}

/// Hourly: drop the content of failed and cancelled jobs past their retry
/// window (and of any sent job left unredacted), then delete old rows.
async fn cleanup_old_jobs(state: &Arc<AppState>) -> Result<()> {
    let redacted = crate::redaction::redact_final_jobs(&state.pool).await?;
    if redacted > 0 {
        info!("Job cleanup: content redacted on {} final job(s)", redacted);
    }

    let sent_deleted = sqlx::query(
        "DELETE FROM jobs WHERE status IN ('sent', 'cancelled') AND created_at < now() - interval '7 days'"
    )
    .execute(&state.pool)
    .await?;

    // A bounced SMS or RCS is a failed send that holds a phone number: same 30 days.
    let failed_deleted = sqlx::query(
        "DELETE FROM jobs WHERE (status = 'failed' OR (status = 'bounced' AND channel IN ('sms', 'rcs')))
         AND created_at < now() - interval '30 days'",
    )
    .execute(&state.pool)
    .await?;

    let total = sent_deleted.rows_affected() + failed_deleted.rows_affected();
    if total > 0 {
        info!(
            "Job cleanup: removed {} sent/cancelled, {} failed or bounced SMS",
            sent_deleted.rows_affected(),
            failed_deleted.rows_affected()
        );
    }

    Ok(())
}

async fn dispatch_job(state: &Arc<AppState>, job: &Job) -> SendResult {
    // Same exemption as the batch path above: a transactional job carries its
    // own permission in the payload and must not be re-filtered here. Without
    // this guard the flag only held for email (which goes through the grouped
    // path) and a Telegram password reset was still dropped on an opt-out.
    if let Some(sub_id) = job
        .subscriber_id
        .as_ref()
        .filter(|_| !is_transactional(&job.payload))
    {
        if !workflow_engine::check_preference(
            state,
            &job.project_id,
            sub_id,
            &job.channel,
            job.topic.as_deref(),
            job.template_id.as_deref(),
        )
        .await
        {
            info!(
                "Job {} skipped ({})",
                job.id,
                crate::topics::skip_reason(&job.channel, job.topic.as_deref())
            );
            return Ok(Delivery::new("skipped", None));
        }
    }

    let mut req = build_send_request(state, job, None).await?;

    // Per-user Telegram route: payload chat.telegram_route_id (UUID = credential id)
    // overrides the instance bot. Present but invalid/missing → permanent failure, no fallback.
    if job.channel == "telegram" {
        if let Some(rid_str) = job
            .payload
            .get("chat")
            .and_then(|v| v.get("telegram_route_id"))
            .and_then(Value::as_str)
        {
            let route_id = match uuid::Uuid::parse_str(rid_str) {
                Ok(id) => id,
                Err(_) => {
                    return Err(ProviderError::permanent(
                        "telegram",
                        "invalid telegram_route_id: not a UUID",
                    ))
                }
            };
            return match crate::api::telegram::load_telegram_route(
                &state.pool,
                route_id,
                &job.project_id,
            )
            .await
            {
                None => Err(ProviderError::permanent(
                    "telegram",
                    "route not found, unverified, or credential unavailable",
                )),
                Some(r) => {
                    if r.address != job.recipient {
                        return Err(ProviderError::permanent(
                            "telegram",
                            "route address mismatch",
                        ));
                    }
                    if let Some(tid) = r.telegram_thread_id {
                        if let Some(obj) = req.metadata.as_object_mut() {
                            let chat = obj.entry("chat").or_insert_with(|| serde_json::json!({}));
                            if let Some(c) = chat.as_object_mut() {
                                c.entry("telegram_thread_id")
                                    .or_insert(serde_json::json!(tid));
                            }
                        }
                    }
                    let cfg = crate::config::ChatConfig {
                        telegram_bot_token: Some(r.bot_token),
                        telegram_api_base: state.config.connectors.chat.telegram_api_base.clone(),
                        ..Default::default()
                    };
                    let connector =
                        crate::connectors::chat::ChatConnector::new(Channel::Telegram, cfg);
                    state.pacer.acquire("telegram").await;
                    let started = Instant::now();
                    let result = connector.send(&req).await;
                    metrics::observe_latency(
                        "telegram",
                        connector.provider(),
                        started.elapsed().as_secs_f64(),
                    );
                    result
                }
            };
        }
    }

    let connector: Box<dyn Connector> = match Channel::from_str(&job.channel) {
        Some(Channel::Email) => {
            let config = state.config.connectors.email.as_ref().ok_or_else(|| {
                ProviderError::permanent("none", "email connector not configured")
            })?;
            let (primary, fallback) = email_connectors(state, config.clone(), Some(&req));
            state.pacer.acquire("email").await;
            let started = Instant::now();
            let first = primary.send(&req).await;
            metrics::observe_latency("email", primary.provider(), started.elapsed().as_secs_f64());
            return match fallback {
                Some(fallback) if should_fail_over(&first) => {
                    let mut results = failover_results(
                        state,
                        primary.as_ref(),
                        fallback.as_ref(),
                        std::slice::from_ref(&req),
                        vec![first],
                    )
                    .await;
                    results.pop().expect("one result")
                }
                _ => first,
            };
        }
        Some(Channel::Sms) => {
            let config =
                state.config.connectors.sms.as_ref().ok_or_else(|| {
                    ProviderError::permanent("none", "SMS connector not configured")
                })?;
            let fallback = state
                .config
                .connectors
                .sms_fallback
                .clone()
                .map(SmsConnector::new);
            state.pacer.acquire("sms").await;
            return send_sms(
                &SmsConnector::new(config.clone()),
                fallback.as_ref().map(|c| c as &dyn Connector),
                job.refused_message_id.is_some(),
                &req,
            )
            .await;
        }
        Some(Channel::Rcs) => {
            let config =
                state.config.connectors.rcs.as_ref().ok_or_else(|| {
                    ProviderError::permanent("none", "RCS connector not configured")
                })?;
            Box::new(crate::connectors::rcs::RcsConnector::new(config.clone()))
        }
        Some(Channel::Whatsapp) => {
            let config = state.config.connectors.whatsapp.as_ref().ok_or_else(|| {
                ProviderError::permanent("none", "WhatsApp connector not configured")
            })?;
            Box::new(crate::connectors::whatsapp::WhatsappConnector::new(
                config.clone(),
            ))
        }
        Some(Channel::InApp) => Box::new(InAppConnector::new(
            state.pool.clone(),
            state.broadcaster.clone(),
        )),
        Some(Channel::Push) => return dispatch_push(state, job, req).await,
        Some(chat @ (Channel::Telegram | Channel::Slack | Channel::Discord)) => Box::new(
            crate::connectors::chat::ChatConnector::new(chat, state.config.connectors.chat.clone()),
        ),
        None => {
            return Err(ProviderError::permanent(
                "none",
                format!("unknown channel: {}", job.channel),
            ))
        }
    };

    let lane = connector.channel().as_str();
    state.pacer.acquire(lane).await;
    let started = Instant::now();
    let result = connector.send(&req).await;
    metrics::observe_latency(lane, connector.provider(), started.elapsed().as_secs_f64());
    result
}

/// Push fans out to every registered token of the subscriber. The job is
/// accepted when at least one token accepted it; a token that the push
/// service rejects permanently is dropped so it stops failing every send.
pub(crate) async fn dispatch_push(
    state: &Arc<AppState>,
    job: &Job,
    req: SendRequest,
) -> SendResult {
    let Some(sub_id) = &job.subscriber_id else {
        return Err(ProviderError::permanent(
            "web-push",
            "push requires subscriber_id",
        ));
    };
    let tokens: Vec<PushTokenRow> = sqlx::query_as(
        r#"
        SELECT id, token, platform, endpoint, p256dh, auth
        FROM push_tokens
        WHERE project_id=$1 AND subscriber_id=$2
        ORDER BY last_used_at DESC NULLS LAST, created_at DESC
        "#,
    )
    .bind(&job.project_id)
    .bind(sub_id)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| ProviderError::transient("database", e.to_string()))?;

    let ios_result = ios::deliver(state, job).await;
    if tokens.is_empty() {
        return ios_result.unwrap_or_else(|| Ok(Delivery::new("skipped", None)));
    }

    // Web Push / FCM share one connector; APNs device tokens go to Apple
    // directly. Either can be absent: a token whose service is not configured
    // fails permanently but is kept (a configuration problem is not a dead device).
    let web_or_fcm = state
        .config
        .connectors
        .push
        .clone()
        .or_else(crate::config::PushConfig::from_env)
        .map(crate::connectors::push::PushConnector::new);
    let apns = match &state.config.connectors.apns {
        Some(cfg) => Some(crate::connectors::apns::ApnsConnector::new(cfg.clone())?),
        None => None,
    };
    if web_or_fcm.is_none() && apns.is_none() {
        return ios_result.unwrap_or_else(|| {
            Err(ProviderError::permanent(
                "none",
                "push connector not configured",
            ))
        });
    }

    let (mut accepted, mut last_error) = match ios_result {
        Some(Ok(delivery)) => (Some(delivery), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    for token in tokens {
        let mut push_req = req.clone();
        let is_apns = token.platform.eq_ignore_ascii_case("apns");
        let connector: &dyn Connector = if is_apns {
            match &apns {
                Some(c) => c,
                None => {
                    last_error = Some(ProviderError::permanent(
                        "apns",
                        "APNs not configured (APNS_KEY_ID, APNS_TEAM_ID, APNS_PRIVATE_KEY, APNS_TOPIC)",
                    ));
                    continue;
                }
            }
        } else {
            match &web_or_fcm {
                Some(c) => c,
                None => {
                    last_error = Some(ProviderError::permanent(
                        "web-push",
                        "web push / FCM not configured",
                    ));
                    continue;
                }
            }
        };
        if let (Some(endpoint), Some(p256dh), Some(auth)) =
            (&token.endpoint, &token.p256dh, &token.auth)
        {
            push_req.recipient = endpoint.clone();
            if let Some(obj) = push_req.metadata.as_object_mut() {
                obj.insert(
                    "web_push".into(),
                    serde_json::json!({
                        "endpoint": endpoint,
                        "p256dh": p256dh,
                        "auth": auth,
                        "platform": token.platform,
                        "token_id": token.id,
                    }),
                );
            }
        } else {
            push_req.recipient = token.token.clone();
        }
        state.pacer.acquire("push").await;
        let started = Instant::now();
        let result = connector.send(&push_req).await;
        metrics::observe_latency(
            "push",
            connector.provider(),
            started.elapsed().as_secs_f64(),
        );
        match result {
            Ok(delivery) => accepted = Some(delivery),
            Err(err) => {
                // APNs says precisely when a device is gone; the other services
                // keep the historical rule (any permanent rejection drops the token).
                let dead =
                    err.dead_recipient || (!is_apns && err.kind == ProviderErrorKind::Permanent);
                if dead {
                    if let Err(db_e) = sqlx::query("DELETE FROM push_tokens WHERE id=$1")
                        .bind(token.id)
                        .execute(&state.pool)
                        .await
                    {
                        warn!("Could not drop dead push token {}: {}", token.id, db_e);
                    } else {
                        info!("Dropped dead push token {} ({})", token.id, err.message);
                    }
                }
                last_error = Some(err);
            }
        }
    }
    match (accepted, last_error) {
        (Some(delivery), _) => Ok(delivery),
        (None, Some(err)) => Err(err),
        (None, None) => Ok(Delivery::new("skipped", None)),
    }
}

#[derive(Debug, sqlx::FromRow)]
struct PushTokenRow {
    id: uuid::Uuid,
    token: String,
    platform: String,
    endpoint: Option<String>,
    p256dh: Option<String>,
    auth: Option<String>,
}

/// Marketing email: bulk priority, or a `category` tag naming a campaign.
/// Drives the unsubscribe headers and which suppressions apply.
pub fn is_marketing_email(job: &Job) -> bool {
    if job.priority >= crate::api::send::PRIORITY_BULK {
        return true;
    }
    job.payload
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter().any(|t| {
                t.get("name").and_then(Value::as_str) == Some("category")
                    && matches!(
                        t.get("value").and_then(Value::as_str),
                        Some("campaign") | Some("marketing") | Some("newsletter") | Some("bulk")
                    )
            })
        })
        .unwrap_or(false)
}

/// True when the job was enqueued as transactional (`transactional: true` on
/// `/v1/send`): a password reset, a magic link, an order receipt. Subscription
/// preferences do not apply to those, so the worker skips the preference
/// re-check it normally runs when it claims the job. Suppressions are a
/// separate concern and keep applying.
fn is_transactional(payload: &Value) -> bool {
    payload
        .get("transactional")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// True for an email with attachments, which Resend's `/emails/batch`
/// rejects, or several reply addresses, which a fallback may not carry: the
/// worker sends it on its own.
fn leaves_alone(payload: &Value) -> bool {
    payload
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|files| !files.is_empty())
        || payload.get("reply_to").is_some_and(Value::is_array)
}

/// Inline subject/body/body_html from the request, with `{{vars}}` filled in
/// exactly as for a stored template (`vars` object, else the payload itself).
fn inline_from_payload(payload: &Value) -> (Option<String>, String, Option<String>) {
    let vars = payload.get("vars").cloned().unwrap_or(payload.clone());
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(|v| v.as_str())
            .map(|t| templates::render(t, &vars))
    };
    (
        text("subject"),
        text("body").unwrap_or_default(),
        text("body_html"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqare() -> (Option<String>, Option<String>) {
        (
            Some("noreply@sqarex.com".to_string()),
            Some("Sqare".to_string()),
        )
    }

    #[test]
    fn job_without_sender_name_keeps_the_project_identity() {
        assert_eq!(job_sender(sqare(), &serde_json::json!({})), sqare());
        assert_eq!(
            job_sender(sqare(), &serde_json::json!({"from_name": 12})),
            sqare()
        );
    }

    #[test]
    fn job_sender_name_replaces_the_name_not_the_address() {
        assert_eq!(
            job_sender(sqare(), &serde_json::json!({"from_name": " Centre Foch "})),
            (
                Some("noreply@sqarex.com".to_string()),
                Some("Centre Foch".to_string())
            )
        );
    }

    #[test]
    fn job_sender_name_that_fails_validation_is_ignored() {
        assert_eq!(
            job_sender(
                sqare(),
                &serde_json::json!({"from_name": "Foch\r\nBcc: x@example.com"})
            ),
            sqare()
        );
    }

    #[test]
    fn project_without_address_leaves_the_instance_name_alone() {
        // The connector then sends from the instance address: a project name
        // must not be glued onto it, only an explicit per-message name.
        let nameless = (None, Some("HelmAI".to_string()));
        assert_eq!(
            job_sender(nameless.clone(), &serde_json::json!({})),
            (None, None)
        );
        assert_eq!(
            job_sender(nameless, &serde_json::json!({"from_name": "Centre Foch"})),
            (None, Some("Centre Foch".to_string()))
        );
    }

    #[test]
    fn job_sender_local_part_changes_the_address_on_the_project_domain() {
        assert_eq!(
            job_sender(
                sqare(),
                &serde_json::json!({"from_name": "Centre Dentaire Maréchal Foch", "from_local_part": "MarechalFoch"})
            ),
            (
                Some("MarechalFoch@sqarex.com".to_string()),
                Some("Centre Dentaire Maréchal Foch".to_string())
            )
        );
    }

    #[test]
    fn job_sender_local_part_that_fails_validation_keeps_the_project_address() {
        for raw in [
            serde_json::json!("foch@evil.example"),
            serde_json::json!("foch\r\nBcc: x@example.com"),
            serde_json::json!(12),
        ] {
            assert_eq!(
                job_sender(sqare(), &serde_json::json!({"from_local_part": raw})),
                sqare()
            );
        }
    }

    #[test]
    fn project_without_address_ignores_the_local_part() {
        // Without a project address the connector sends from the instance's:
        // a per-message local part never rewrites another project's identity.
        assert_eq!(
            job_sender(
                (None, None),
                &serde_json::json!({"from_local_part": "cdmf"})
            ),
            (None, None)
        );
    }

    #[test]
    fn inline_bodies_get_their_variables() {
        let payload = serde_json::json!({
            "subject": "Order {{order}} shipped",
            "body": "Hi {{first_name}}, parcel {{parcel}} is on its way.",
            "body_html": "<p>Hi {{first_name}}</p>",
            "vars": {"first_name": "Alice", "parcel": "FR-2041", "order": 2041}
        });
        let (subject, body, html) = inline_from_payload(&payload);
        assert_eq!(subject.as_deref(), Some("Order 2041 shipped"));
        assert_eq!(body, "Hi Alice, parcel FR-2041 is on its way.");
        assert_eq!(html.as_deref(), Some("<p>Hi Alice</p>"));
        // Without `vars`, top-level keys still fill placeholders (old behaviour kept).
        let flat = serde_json::json!({"body": "Hello {{name}}", "name": "Bob"});
        assert_eq!(inline_from_payload(&flat).1, "Hello Bob");
        assert_eq!(
            inline_from_payload(&serde_json::json!({"body": "no vars {{x}}"})).1,
            "no vars {{x}}"
        );
    }

    #[test]
    fn retry_schedule_grows_and_caps() {
        let seconds: Vec<i64> = (1..=7).map(|a| retry_delay(a).num_seconds()).collect();
        // Within ±20 % of 30 s, 2 min, 10 min, 30 min, 2 h, then capped at 2 h.
        let expected = [30, 120, 600, 1800, 7200, 7200, 7200];
        for (got, want) in seconds.iter().zip(expected.iter()) {
            let (lo, hi) = ((*want as f64 * 0.79) as i64, (*want as f64 * 1.21) as i64);
            assert!(*got >= lo && *got <= hi, "got {got} for expected ~{want}");
        }
    }

    /// In a batch, the fallback would drop the second reply address.
    #[test]
    fn an_email_not_every_provider_carries_leaves_alone() {
        for (payload, alone) in [
            (serde_json::json!({"reply_to": "a@example.com"}), false),
            (serde_json::json!({"attachments": []}), false),
            (
                serde_json::json!({"attachments": [{"content": "QUJD"}]}),
                true,
            ),
            (
                serde_json::json!({"reply_to": ["a@example.com", "b@example.com"]}),
                true,
            ),
        ] {
            assert_eq!(leaves_alone(&payload), alone, "{payload}");
        }
    }

    #[test]
    fn only_transient_and_rate_limited_fail_over() {
        assert!(should_fail_over(&Err(ProviderError::transient(
            "resend", "503"
        ))));
        assert!(should_fail_over(&Err(ProviderError::rate_limited(
            "resend", None, "429"
        ))));
        assert!(!should_fail_over(&Err(ProviderError::permanent(
            "resend", "422"
        ))));
        assert!(!should_fail_over(&Err(ProviderError::suppressed("bounce"))));
        assert!(!should_fail_over(&Ok(Delivery::new("resend", None))));
    }

    /// Answers what the test gives it and counts the calls; no network.
    struct Scripted {
        provider: &'static str,
        answer: SendResult,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Scripted {
        fn new(provider: &'static str, answer: SendResult) -> Self {
            Self {
                provider,
                answer,
                calls: Default::default(),
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Connector for Scripted {
        fn channel(&self) -> Channel {
            Channel::Sms
        }
        fn provider(&self) -> &'static str {
            self.provider
        }
        async fn send(&self, _: &SendRequest) -> SendResult {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.answer.clone()
        }
    }

    /// How the SMS fallback can fail: an SMS lost while the fallback could
    /// send it, the same SMS sent twice, or a refused person reached anyway.
    #[tokio::test]
    async fn an_sms_leaves_once_through_the_fallback_only_when_the_primary_cannot_take_it() {
        let req = SendRequest {
            recipient: "+33639980000".into(),
            subject: None,
            body: "hello".into(),
            body_html: None,
            from_email: None,
            from_name: None,
            metadata: serde_json::json!({}),
        };
        let twilio = || Scripted::new("twilio", Ok(Delivery::new("twilio", Some("SM1".into()))));
        for refused in [
            ProviderError::other_provider("smsmode", "INSUFFICIENT_CREDIT"),
            ProviderError::transient("smsmode", "HTTP 503"),
            ProviderError::rate_limited("smsmode", None, "HTTP 429"),
        ] {
            let (primary, fallback) = (Scripted::new("smsmode", Err(refused)), twilio());
            let sent = send_sms(&primary, Some(&fallback), false, &req).await;
            assert_eq!(sent.expect("sent").provider, "twilio");
            assert_eq!((primary.calls(), fallback.calls()), (1, 1));
        }

        let accepted = Scripted::new("smsmode", Ok(Delivery::new("smsmode", None)));
        let blacklisted = Scripted::new(
            "smsmode",
            Err(ProviderError::permanent("smsmode", "BLACKLISTED")),
        );
        for primary in [accepted, blacklisted] {
            let fallback = twilio();
            let result = send_sms(&primary, Some(&fallback), false, &req).await;
            assert_eq!(result.is_ok(), primary.answer.is_ok());
            assert_eq!(fallback.calls(), 0);
        }

        // Without a fallback, the primary's own answer decides.
        let down = Scripted::new("smsmode", Err(ProviderError::transient("smsmode", "503")));
        let error = send_sms(&down, None, false, &req)
            .await
            .expect_err("refused");
        assert_eq!(error.kind, ProviderErrorKind::Transient);
    }

    /// smsmode accepted the message, then refused it in its report: asking it
    /// again would loop.
    #[tokio::test]
    async fn a_relayed_sms_is_never_offered_to_the_primary_again() {
        let req = SendRequest {
            recipient: "+33639980000".into(),
            subject: None,
            body: "hello".into(),
            body_html: None,
            from_email: None,
            from_name: None,
            metadata: serde_json::json!({}),
        };
        let accepting = || Scripted::new("smsmode", Ok(Delivery::new("smsmode", None)));
        let (primary, fallback) = (
            accepting(),
            Scripted::new("twilio", Ok(Delivery::new("twilio", Some("SM1".into())))),
        );
        let sent = send_sms(&primary, Some(&fallback), true, &req).await;
        assert_eq!(sent.expect("sent").provider, "twilio");
        assert_eq!((primary.calls(), fallback.calls()), (0, 1));

        // The fallback was removed meanwhile: the job fails, nothing leaves.
        let primary = accepting();
        let error = send_sms(&primary, None, true, &req)
            .await
            .expect_err("refused");
        assert_eq!(error.kind, ProviderErrorKind::Permanent);
        assert_eq!(primary.calls(), 0);
    }

    #[test]
    fn whole_batch_permanent_rejection_is_detected() {
        let perm = || Err(ProviderError::permanent("resend", "bad"));
        assert!(all_permanent(&[perm(), perm()]));
        assert!(!all_permanent(&[
            perm(),
            Err(ProviderError::transient("resend", "503"))
        ]));
        assert!(!all_permanent(&[perm(), Ok(Delivery::new("resend", None))]));
        assert!(!all_permanent(&[]));
    }

    #[test]
    fn jitter_stays_within_bounds() {
        for _ in 0..50 {
            let j = jitter_fraction();
            assert!((-0.2..=0.2).contains(&j), "jitter {j}");
        }
    }
}
