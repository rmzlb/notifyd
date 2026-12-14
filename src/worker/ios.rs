use crate::{
    connectors::{Connector, ProviderError, SendRequest, SendResult},
    db::Job,
    metrics, AppState,
};
use serde_json::json;
use std::time::Instant;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Installation {
    id: Uuid,
    topic: String,
    sandbox: bool,
    sound: bool,
}

// Intentionally takes no message. The inbox resolves the destination and
// shows the real content only after the user has unlocked and authenticated.
fn alert(token: String, sound: bool, job: Uuid) -> SendRequest {
    SendRequest {
        recipient: token,
        subject: Some("Nouvelle notification".into()),
        body: "Ouvrez l’application pour la consulter.".into(),
        body_html: None,
        from_email: None,
        from_name: None,
        metadata: json!({"push": {
            "sound": if sound { "default" } else { "none" },
            "collapse_id": job.to_string(),
        }}),
    }
}

fn db_error(_: sqlx::Error) -> ProviderError {
    ProviderError::transient("database", "Cannot read iOS registrations")
}

async fn send_one(state: &AppState, job: &Job, device: &Installation) -> Option<SendResult> {
    let connector = state.config.connectors.apns_projects.connector(
        &job.project_id,
        &device.topic,
        device.sandbox,
    )?;
    state.pacer.acquire("push").await;
    // A logout, rotation or reassignment during pacing cancels delivery.
    // Replacements get a fresh id. A late 410 can only delete the old row.
    let token: Option<String> = match sqlx::query_scalar(
        "SELECT token FROM apns_installations WHERE id=$1 AND project_id=$2 AND subscriber_id=$3",
    )
    .bind(device.id)
    .bind(&job.project_id)
    .bind(&job.subscriber_id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(value) => value,
        Err(err) => return Some(Err(db_error(err))),
    };
    let started = Instant::now();
    let result = connector.send(&alert(token?, device.sound, job.id)).await;
    metrics::observe_latency(
        "push",
        connector.provider(),
        started.elapsed().as_secs_f64(),
    );
    if result.as_ref().is_err_and(|e| e.dead_recipient) {
        let deleted = sqlx::query(
            "DELETE FROM apns_installations WHERE id=$1 AND project_id=$2 AND subscriber_id=$3",
        )
        .bind(device.id)
        .bind(&job.project_id)
        .bind(&job.subscriber_id)
        .execute(&state.pool)
        .await;
        if deleted.is_err() {
            tracing::warn!("Could not retire a rejected APNs installation");
        }
    }
    Some(result)
}

pub(super) async fn deliver(state: &AppState, job: &Job) -> Option<SendResult> {
    if !state.config.connectors.apns_projects.has(&job.project_id) {
        return None;
    }
    let devices: Vec<Installation> = match sqlx::query_as(
        "SELECT id, topic, sandbox, sound FROM apns_installations
         WHERE project_id=$1 AND subscriber_id=$2 AND bound_at <= $3
           AND refreshed_at > now() - interval '30 days'",
    )
    .bind(&job.project_id)
    .bind(&job.subscriber_id)
    .bind(job.created_at)
    .fetch_all(&state.pool)
    .await
    {
        Ok(value) => value,
        Err(err) => return Some(Err(db_error(err))),
    };
    let mut result = None;
    for device in &devices {
        if let Some(sent) = send_one(state, job, device).await {
            if sent.is_ok() || !matches!(result, Some(Ok(_))) {
                result = Some(sent);
            }
        }
    }
    result
}
