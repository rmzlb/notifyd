mod addresses;
mod api;
mod cli;
mod cloudflare_events;
mod config;
mod connectors;
mod crypto;
mod db;
mod deliverability;
mod digest_notify;
mod failover;
mod mcp;
mod metrics;
mod middleware;
mod ops;
mod pacing;
mod pii;
mod redaction;
mod segments;
mod send_window;
mod sms_relay;
mod sms_status;
mod smsmode_status;
mod sse;
mod templates;
mod topics;
mod tracking;
mod twilio_status;
mod unsubscribe;
mod webhooks;
mod worker;
mod workflow_engine;

use axum::{
    http::{HeaderValue, Request},
    middleware::Next,
    response::Response,
};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    pub pool: sqlx::PgPool,
    pub config: config::Config,
    pub broadcaster: sse::SseBroadcaster,
    pub rate_limiter: middleware::RateLimiter,
    /// Svix signing secret of the Resend webhook endpoint. None = ingestion
    /// disabled: /webhooks/resend answers 503 instead of trusting anyone.
    pub resend_webhook_secret: Option<String>,
    pub started_at: Instant,
    /// Outbound pacing and 429 lane pauses, shared by the worker.
    pub pacer: Arc<pacing::Pacer>,
    /// Circuit breaker in front of the primary email provider.
    pub email_breaker: Arc<failover::Breaker>,
}

// Implement manually since Instant doesn't impl Debug
impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish()
    }
}

/// Feature #12: Request ID middleware
async fn request_id_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // Make available for tracing
    let span = tracing::Span::current();
    span.record("request_id", &request_id.as_str());

    req.extensions_mut().insert(request_id.clone());

    let mut response = next.run(req).await;

    if let Ok(val) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", val);
    }

    response
}

type MakeRequestSpan = fn(&Request<axum::body::Body>) -> tracing::Span;

/// The request span records the path, never the query string: a stream
/// ticket, or a credential a client wrongly put in a URL, stays out of the
/// logs whatever `RUST_LOG` says. `tower-http`'s default span logs the whole
/// URI.
fn request_span(request: &Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        path = %request.uri().path(),
        version = ?request.version(),
    )
}

fn trace_layer() -> tower_http::trace::TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    MakeRequestSpan,
> {
    tower_http::trace::TraceLayer::new_for_http().make_span_with(request_span as MakeRequestSpan)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `notifyd digest`, `notifyd jobs`…: operator commands against a running
    // instance. Without a subcommand the process is the server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        return match cli::run(&args).await {
            Ok(_) => Ok(()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG")
                .unwrap_or_else(|_| "notifyd=info,tower_http=warn".to_string())
                .as_str(),
        )
        .init();

    let config = config::Config::from_env()?;

    let pool = PgPoolOptions::new()
        .max_connections(config.database.max_connections)
        .connect(&config.database.url)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;
    info!("Migrations applied");

    let broadcaster = sse::SseBroadcaster::new(pool.clone());
    let rate_limiter = middleware::RateLimiter::new();

    let resend_webhook_secret = std::env::var("RESEND_WEBHOOK_SECRET")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if resend_webhook_secret.is_none() {
        info!("RESEND_WEBHOOK_SECRET not set — deliverability ingestion disabled");
    }

    let state = Arc::new(AppState {
        pool: pool.clone(),
        config: config.clone(),
        broadcaster: broadcaster.clone(),
        rate_limiter: rate_limiter.clone(),
        resend_webhook_secret,
        started_at: Instant::now(),
        pacer: Arc::new(pacing::Pacer::new(config.worker.pacing.clone())),
        email_breaker: Arc::new(failover::Breaker::new()),
    });

    // Feature #13: Graceful shutdown signal
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // SSE fan-out listener (one per replica)
    let listener_broadcaster = broadcaster.clone();
    let listener_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        listener_broadcaster.run_listener(listener_shutdown).await;
    });

    // Worker
    let worker_state = state.clone();
    let worker_shutdown = shutdown_rx.clone();
    let worker_handle = tokio::spawn(async move {
        worker::run(worker_state, worker_shutdown).await;
    });

    // Digest to a chat (DIGEST_NOTIFY), when configured. A bad value is a
    // start-up error, not a silent no-op.
    digest_notify::spawn_scheduler(state.clone())?;

    // Cloudflare Email Sending delivery events (bounces, complaints), when
    // CLOUDFLARE_EMAIL_EVENTS_QUEUE_ID is set.
    cloudflare_events::spawn(state.clone())?;

    // SSE cleanup
    let cleanup_broadcaster = broadcaster.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            cleanup_broadcaster.cleanup().await;
        }
    });

    // Rate limiter cleanup
    let rl = rate_limiter.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(120));
        loop {
            interval.tick().await;
            rl.cleanup().await;
        }
    });

    let cors = {
        let origins_str = std::env::var("CORS_ORIGINS")
            .unwrap_or_else(|_| "http://localhost:3000,http://localhost:5173".to_string());
        let origins: Vec<_> = origins_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<axum::http::HeaderValue>().ok())
            .collect();
        if origins.is_empty() {
            tracing::warn!(
                "CORS_ORIGINS is empty — browsers from any origin may open the inbox stream"
            );
            CorsLayer::new().allow_origin(Any)
        } else {
            CorsLayer::new().allow_origin(origins)
        }
    }
    .allow_methods(Any)
    .allow_headers(Any);

    let app = api::router(state)
        .layer(axum::middleware::from_fn(request_id_middleware))
        // 5 Mo : un e-mail transactionnel avec une facture PDF en pièce jointe
        // (base64) doit passer ; Resend accepte 40 Mo par message.
        .layer(axum::extract::DefaultBodyLimit::max(5 * 1_048_576))
        .layer(cors)
        .layer(trace_layer());

    let port = config.server.port;
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", port)).await?;
    info!("notifyd listening on port {}", port);

    // Feature #13: Graceful shutdown
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("failed to install SIGTERM handler");

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("SIGINT received, shutting down gracefully...");
                }
                _ = sigterm.recv() => {
                    info!("SIGTERM received, shutting down gracefully...");
                }
            }

            // Signal worker to stop
            let _ = shutdown_tx.send(true);

            // Wait for worker with timeout
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker_handle).await;

            // Close DB pool
            pool.close().await;

            info!("Shutdown complete");
        })
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::StatusCode, routing::get, Router};
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The most verbose level an operator could set, on a request that ends
    /// in a server error (logged by `tower-http` at `ERROR`).
    #[tokio::test]
    async fn request_logs_never_carry_the_query_string() {
        let logs = CapturedLogs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let app = Router::new()
            .route(
                "/v1/inbox/{subscriber_id}/stream",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .layer(trace_layer());
        let request = Request::get("/v1/inbox/user-1/stream?ticket=secret-ticket-value")
            .body(Body::empty())
            .unwrap();
        app.oneshot(request).await.unwrap();

        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("/v1/inbox/user-1/stream"), "{logs}");
        assert!(!logs.contains("secret-ticket-value"), "{logs}");
    }
}
