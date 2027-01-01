pub mod admin_ops;
pub mod auth;
pub mod body_limit;
pub mod channels;
pub mod health;
pub mod inbox;
pub mod ios;
#[cfg(test)]
mod ios_tests;
pub mod jobs;
pub mod preferences;
pub mod projects;
pub mod push_tokens;
pub mod send;
pub mod subscribers;
pub mod telegram;
pub mod templates;
pub mod webhooks;
pub mod workflows;

use crate::AppState;
use axum::Router;
use std::sync::Arc;

pub fn router(state: Arc<AppState>) -> Router {
    // Provider callbacks live outside /v1: they are not part of the client
    // API and authenticate with the provider's signature (svix for Resend,
    // X-Twilio-Signature for Twilio, X-Smsmode-256 for smsmode), not an API
    // key.
    let provider = Router::new()
        .route(
            "/webhooks/resend",
            axum::routing::post(crate::deliverability::resend_webhook),
        )
        .route(
            crate::twilio_status::STATUS_PATH,
            axum::routing::post(crate::twilio_status::status_callback).layer(
                axum::extract::DefaultBodyLimit::max(crate::twilio_status::BODY_LIMIT),
            ),
        )
        .route(
            crate::smsmode_status::STATUS_PATH,
            axum::routing::post(crate::smsmode_status::status_callback).layer(
                axum::extract::DefaultBodyLimit::max(crate::smsmode_status::BODY_LIMIT),
            ),
        )
        .with_state(state.clone());

    // Commercial unsubscribe links (RFC 8058 one-click), signed tokens.
    let unsubscribe = Router::new()
        .route(
            "/u/{token}",
            axum::routing::get(crate::unsubscribe::get).post(crate::unsubscribe::post),
        )
        .with_state(state.clone());

    // Open pixel and click redirects (src/tracking.rs), signed tokens.
    let tracking = Router::new()
        .route("/t/o/{token}", axum::routing::get(crate::tracking::open))
        .route("/t/c/{token}", axum::routing::get(crate::tracking::click))
        .with_state(state.clone());

    // Model Context Protocol endpoint for agents (admin key).
    let mcp = Router::new()
        .route(
            "/mcp",
            axum::routing::post(crate::mcp::post).get(crate::mcp::get),
        )
        .with_state(state.clone());

    Router::new()
        .nest("/v1", api_routes(state))
        .merge(provider)
        .merge(unsubscribe)
        .merge(tracking)
        .merge(mcp)
}

fn api_routes(state: Arc<AppState>) -> Router {
    use axum::routing::{delete, get, patch, post};

    // An email carries its files: these two read a larger body.
    let email = || {
        post(send::send_notification).layer(axum::middleware::from_fn_with_state(
            state.clone(),
            body_limit::email_body,
        ))
    };

    Router::new()
        // Health + Metrics
        .route("/health", get(health::health))
        .route("/metrics", get(health::metrics))
        .route("/metrics/prometheus", get(health::metrics_prometheus))
        // Auth
        .route("/auth/subscriber-token", post(auth::subscriber_token))
        // Send
        .route("/send", email())
        .route("/schedule", email())
        .route("/batch", post(send::batch_notification))
        .route("/segments/preview", post(send::preview_segment))
        // What this project can send on this instance
        .route("/channels", get(channels::list_channels))
        // Jobs
        .route("/jobs/{id}", get(jobs::get_job).delete(jobs::cancel_job))
        // Subscribers (list + create)
        .route(
            "/subscribers",
            post(subscribers::upsert_subscriber).get(subscribers::list_subscribers),
        )
        .route(
            "/subscribers/{id}",
            get(subscribers::get_subscriber).delete(subscribers::delete_subscriber),
        )
        // Preferences
        .route(
            "/subscribers/{id}/preferences",
            get(preferences::get_preferences).put(preferences::set_preferences),
        )
        // Inbox
        .route("/inbox/{subscriber_id}", get(inbox::list_notifications))
        .route(
            "/inbox/{subscriber_id}/unread-count",
            get(inbox::unread_count),
        )
        .route("/inbox/{subscriber_id}/read-all", post(inbox::read_all))
        .route(
            "/inbox/{subscriber_id}/{msg_id}",
            patch(inbox::update_notification),
        )
        .route(
            "/inbox/{subscriber_id}/stream-ticket",
            post(inbox::stream_ticket),
        )
        .route("/inbox/{subscriber_id}/stream", get(inbox::sse_stream))
        // Workflows
        .route(
            "/workflows",
            post(workflows::create_workflow).get(workflows::list_workflows),
        )
        .route("/workflows/trigger", post(workflows::trigger_workflow))
        .route("/workflows/runs", get(workflows::list_runs))
        .route("/workflows/runs/{id}", delete(workflows::cancel_run))
        .route(
            "/workflows/{id}",
            get(workflows::get_workflow).delete(workflows::delete_workflow),
        )
        // Push tokens — BUG FIX #4: split list-by-subscriber and delete-by-uuid
        .route("/push/vapid-public-key", get(push_tokens::vapid_public_key))
        .route("/push/ios", post(ios::register).delete(ios::revoke))
        .route("/push/ios/active", post(ios::active))
        .route("/push-tokens", post(push_tokens::register_token))
        .route(
            "/push-tokens/subscriber/{subscriber_id}",
            get(push_tokens::list_tokens),
        )
        .route("/push-tokens/{id}", delete(push_tokens::delete_token))
        // Templates
        .route(
            "/templates",
            post(templates::upsert_template).get(templates::list_templates),
        )
        .route(
            "/templates/{id}",
            get(templates::get_template).delete(templates::delete_template),
        )
        // Deliverability (suppression list)
        .route(
            "/suppressions",
            get(crate::deliverability::list_suppressions).post(admin_ops::project_add_suppression),
        )
        .route(
            "/suppressions/{id}",
            delete(crate::deliverability::release_suppression),
        )
        // Admin
        .route(
            "/admin/projects",
            post(projects::create_project).get(projects::list_projects),
        )
        .route(
            "/admin/projects/{id}/rotate-key",
            post(projects::rotate_key),
        )
        .route(
            "/admin/projects/{id}/revoke-secondary",
            post(projects::revoke_secondary),
        )
        .route(
            "/admin/projects/{id}",
            delete(projects::delete_project).patch(admin_ops::patch_project),
        )
        .route("/admin/audit", get(projects::audit_log))
        // Operator surface (digest, jobs, suppressions, project patch)
        .route("/admin/digest", get(admin_ops::digest))
        .route("/admin/digest/notify", post(admin_ops::digest_notify))
        .route("/admin/metrics/templates", get(admin_ops::template_metrics))
        .route("/admin/jobs", get(admin_ops::list_jobs))
        .route("/admin/jobs/{id}", get(admin_ops::admin_get_job))
        .route("/admin/send-test", post(admin_ops::admin_send_test))
        .route("/admin/jobs/{id}/retry", post(admin_ops::admin_retry_job))
        .route("/admin/jobs/{id}/cancel", post(admin_ops::admin_cancel_job))
        .route(
            "/admin/suppressions",
            get(admin_ops::admin_list_suppressions).post(admin_ops::admin_add_suppression),
        )
        .route(
            "/admin/suppressions/{id}",
            delete(admin_ops::admin_release_suppression),
        )
        .route("/jobs/{id}/retry", post(admin_ops::project_retry_job))
        // Telegram per-user credentials, destinations, links, and webhook ingestion
        // Webhooks
        .route(
            "/admin/webhooks",
            post(webhooks::create_webhook).get(webhooks::list_webhooks),
        )
        .route("/admin/webhooks/{id}", delete(webhooks::delete_webhook))
        // Per-user Telegram (credentials, destinations, linking, lookup, webhooks)
        .route("/telegram/{owner}", axum::routing::get(telegram::get_owner).put(telegram::put_owner).delete(telegram::delete_owner))
        .route("/telegram/{owner}/destination", axum::routing::put(telegram::put_destination).delete(telegram::delete_destination))
        .route("/telegram/{owner}/link", axum::routing::post(telegram::post_link))
        .route("/telegram/lookup", axum::routing::post(telegram::lookup))
        .route("/telegram/webhooks/{id}", axum::routing::post(telegram::webhook_handler))
        .with_state(state)
}
