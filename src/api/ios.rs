//! APNs for apps whose alerts must not disclose message content. All calls
//! are from the authenticated application server, using its own project key.
use super::send::{extract_project, Project};
use crate::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

type Error = (StatusCode, Json<Value>);
type Reply = Result<Json<Value>, Error>;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Environment {
    Production,
    Sandbox,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    subscriber_id: String,
    installation_id: Uuid,
    topic: String,
    environment: Environment,
    token: String,
    #[serde(default = "default_sound")]
    sound: bool,
}

fn default_sound() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    subscriber_id: String,
    installation_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscribers {
    subscriber_ids: Vec<String>,
}

fn error(status: StatusCode, message: &'static str) -> Error {
    (status, Json(json!({"error":message})))
}

fn db_error(err: sqlx::Error) -> Error {
    // Duplicate-key details can include the raw device address.
    let code = err.as_database_error().and_then(|db| db.code());
    tracing::error!(?code, "iOS registration store unavailable");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Device store unavailable",
    )
}

fn valid_subscriber(id: &str) -> bool {
    !id.is_empty() && id.len() <= 255 && id.trim() == id && !id.chars().any(char::is_control)
}

async fn enabled_project(state: &AppState, headers: &HeaderMap) -> Result<Project, Error> {
    let project = extract_project(state, headers).await?;
    if !project.channels.iter().any(|channel| channel == "push") {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Push is not enabled for this project",
        ));
    }
    Ok(project)
}

/// POST /v1/push/ios
pub async fn register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut req): Json<Registration>,
) -> Reply {
    let project = enabled_project(&state, &headers).await?;
    if !valid_subscriber(&req.subscriber_id)
        || req.installation_id.is_nil()
        || req.token.is_empty()
        || req.token.len() > 4096
        || req.token.len() % 2 != 0
        || !req.token.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid iOS registration",
        ));
    }
    let sandbox = matches!(req.environment, Environment::Sandbox);
    if state
        .config
        .connectors
        .apns_projects
        .connector(&project.id, &req.topic, sandbox)
        .is_none()
    {
        return Err(error(
            StatusCode::CONFLICT,
            "APNs application or environment not configured",
        ));
    }
    req.token.make_ascii_lowercase();
    bind(&state.pool, &project.id, &req, sandbox)
        .await
        .map_err(db_error)?;
    Ok(Json(json!({"success":true})))
}

// Both writes take the same short lock. A sign-out must also wait for an
// uncommitted registration that the DELETE snapshot cannot see yet.
async fn registration_transaction(
    pool: &sqlx::PgPool,
    project: &str,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 25))")
        .bind(project)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn bind(
    pool: &sqlx::PgPool,
    project: &str,
    req: &Registration,
    sandbox: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = registration_transaction(pool, project).await?;
    sqlx::query("INSERT INTO subscribers (project_id,id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
        .bind(project)
        .bind(&req.subscriber_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM apns_installations WHERE project_id=$1
         AND (installation_id=$2 OR token=$3)
         AND (subscriber_id<>$4 OR installation_id<>$2 OR token<>$3 OR topic<>$5 OR sandbox<>$6)",
    )
    .bind(project)
    .bind(req.installation_id)
    .bind(&req.token)
    .bind(&req.subscriber_id)
    .bind(&req.topic)
    .bind(sandbox)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO apns_installations(project_id,subscriber_id,installation_id,token,topic,sandbox,sound)
         VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT (project_id,installation_id) DO UPDATE SET refreshed_at=now(),sound=EXCLUDED.sound"
    ).bind(project).bind(&req.subscriber_id).bind(req.installation_id).bind(&req.token)
        .bind(&req.topic).bind(sandbox).bind(req.sound).execute(&mut *tx).await?;
    tx.commit().await
}

/// DELETE /v1/push/ios. An opt-out remains possible after push is disabled.
pub async fn revoke(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Subscription>,
) -> Reply {
    let project = extract_project(&state, &headers).await?;
    let mut tx = registration_transaction(&state.pool, &project.id)
        .await
        .map_err(db_error)?;
    sqlx::query(
        "DELETE FROM apns_installations WHERE project_id=$1 AND subscriber_id=$2 AND installation_id=$3"
    ).bind(&project.id).bind(&req.subscriber_id).bind(req.installation_id)
        .execute(&mut *tx).await.map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    Ok(Json(json!({"success":true})))
}

/// POST /v1/push/ios/active. The result is a subset of the submitted IDs,
/// never an address, enrollment identifier or another project's directory.
pub async fn active(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Subscribers>,
) -> Reply {
    let project = enabled_project(&state, &headers).await?;
    if req.subscriber_ids.len() > 500 || !req.subscriber_ids.iter().all(|id| valid_subscriber(id)) {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid subscriber list",
        ));
    }
    let apps = &state.config.connectors.apns_projects;
    let mut active = std::collections::BTreeSet::new();
    if apps.has(&project.id) {
        let rows: Vec<(String,String,bool)> = sqlx::query_as(
            "SELECT DISTINCT subscriber_id,topic,sandbox FROM apns_installations
             WHERE project_id=$1 AND subscriber_id=ANY($2) AND refreshed_at > now() - interval '30 days'"
        ).bind(&project.id).bind(&req.subscriber_ids).fetch_all(&state.pool).await.map_err(db_error)?;
        for (subscriber, topic, sandbox) in rows {
            if apps.connector(&project.id, &topic, sandbox).is_some() {
                active.insert(subscriber);
            }
        }
    }
    Ok(Json(json!({"subscriber_ids":active})))
}
