//! How large a request may be. An email carries its files in the request,
//! so `POST /v1/send` and `/v1/schedule` read up to `EMAIL_BODY_MAX` — for a
//! known key only: nobody else makes the server hold that much. Every other
//! request stays under `BODY_MAX`.

use super::send::{extract_api_key, find_project};
use crate::AppState;
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header::CONTENT_LENGTH, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::sync::Arc;

/// Any request.
pub const BODY_MAX: usize = 5 * 1_048_576;
/// An email: 20 MiB of files are 26.7 MiB in base64, the rest is its text.
pub const EMAIL_BODY_MAX: usize = 30 * 1_048_576;

/// A request that announces more than `BODY_MAX` shows its key before a byte
/// of it is read. Without a declared length it stays under `BODY_MAX`.
pub async fn email_body(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let length = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length <= BODY_MAX {
        return next.run(request).await;
    }
    if length > EMAIL_BODY_MAX {
        let error = json!({
            "error": "payload_too_large",
            "message": "An email holds 20 MB of attachments at most",
        });
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(error)).into_response();
    }
    if let Err(refusal) = find_project(&state, extract_api_key(request.headers())).await {
        return refusal.into_response();
    }
    DefaultBodyLimit::max(EMAIL_BODY_MAX).apply(&mut request);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, Router};
    use tower::ServiceExt;

    async fn app() -> Router {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL required for the body limit");
        assert!(url.split('?').next().unwrap().ends_with("_test"));
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let config: crate::config::Config = toml::from_str(
            "[server]\nport = 0\njwt_secret = ''\n[database]\nurl = ''\n[worker]\n[connectors]\n\
             [projects.mail]\napi_key = 'known'\nchannels = ['email']\n",
        )
        .unwrap();
        crate::api::router(Arc::new(AppState {
            pool: pool.clone(),
            broadcaster: crate::sse::SseBroadcaster::new(pool),
            rate_limiter: crate::middleware::RateLimiter::new(),
            started_at: std::time::Instant::now(),
            pacer: Arc::new(crate::pacing::Pacer::new(config.worker.pacing.clone())),
            email_breaker: Arc::new(crate::failover::Breaker::new()),
            resend_webhook_secret: None,
            config,
        }))
        .layer(DefaultBodyLimit::max(BODY_MAX))
    }

    /// A request without a recipient: read whole, it is refused with 422 and
    /// nothing is queued.
    async fn status(app: &Router, path: &str, key: &str, mib: usize, declared: bool) -> StatusCode {
        let body = json!({
            "channel": "email",
            "attachments": [{ "filename": "a.pdf", "content": "A".repeat(mib * 1_048_576) }],
        })
        .to_string();
        let mut request = Request::post(path)
            .header("content-type", "application/json")
            .header("x-api-key", key);
        if declared {
            request = request.header(CONTENT_LENGTH, body.len());
        }
        let request = request.body(Body::from(body)).unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    /// How a heavy request can go wrong: an email of 20 MB refused, the
    /// memory of the server offered to a stranger, or the same size let in
    /// on a route that carries no file.
    #[tokio::test]
    async fn only_a_known_key_sends_twenty_megabytes_and_only_by_email() {
        let app = app().await;
        for path in ["/v1/send", "/v1/schedule"] {
            for mib in [1, 27] {
                let read = status(&app, path, "known", mib, true).await;
                assert_eq!(read, StatusCode::UNPROCESSABLE_ENTITY, "{path} {mib} MiB");
            }
            for (key, mib, declared, expected) in [
                ("known", 31, true, StatusCode::PAYLOAD_TOO_LARGE),
                ("known", 6, false, StatusCode::PAYLOAD_TOO_LARGE),
                ("stranger", 27, true, StatusCode::UNAUTHORIZED),
                ("", 27, true, StatusCode::UNAUTHORIZED),
            ] {
                let refused = status(&app, path, key, mib, declared).await;
                assert_eq!(refused, expected, "{path} {key:?} {mib} MiB");
            }
        }
        for path in ["/v1/batch", "/v1/subscribers", "/v1/templates"] {
            let refused = status(&app, path, "known", 6, true).await;
            assert_eq!(refused, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }
    }
}
