//! An installation can change APNs addresses and hands. Test both against
//! the production router and the real subscriber foreign key, without Apple.

use crate::{api::router, connectors::apns::tests::TEST_KEY, AppState};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const PATH: &str = "/v1/push/ios";

struct Fixture {
    pool: PgPool,
    projects: Vec<String>,
    app: Router,
    state: Arc<AppState>,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL required for iOS isolation");
        assert!(url.split('?').next().unwrap().ends_with("_test"));
        let pool = PgPool::connect(&url).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let projects = (0..3)
            .map(|_| Uuid::new_v4().to_string())
            .collect::<Vec<_>>();
        let mut settings = String::from(
            "[server]\nport = 0\njwt_secret = ''\n[database]\nurl = ''\n[worker]\n[connectors]\n",
        );
        for (index, id) in projects.iter().enumerate() {
            sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $1)")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            let channels = if index == 2 { "in_app" } else { "push" };
            settings.push_str(&format!(
                r#"
                [projects."{id}"]
                api_key = "{id}"
                channels = ["{channels}"]
                [[connectors.apns_projects."{id}"]]
                key_id = "TEST"
                team_id = "TEST"
                topic = "test.app{index}"
                sandbox = false
                private_key_pem = '''{TEST_KEY}'''
            "#
            ));
        }
        let config: crate::config::Config = toml::from_str(&settings).unwrap();
        let state = Arc::new(AppState {
            pool: pool.clone(),
            broadcaster: crate::sse::SseBroadcaster::new(pool.clone()),
            rate_limiter: crate::middleware::RateLimiter::new(),
            started_at: std::time::Instant::now(),
            pacer: Arc::new(crate::pacing::Pacer::new(config.worker.pacing.clone())),
            email_breaker: Arc::new(crate::failover::Breaker::new()),
            resend_webhook_secret: None,
            config,
        });
        Self {
            pool,
            projects,
            app: router(state.clone()),
            state,
        }
    }

    async fn call(
        &self,
        project: usize,
        method: &str,
        path: &str,
        payload: &Value,
    ) -> (StatusCode, Value) {
        let result = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("x-api-key", &self.projects[project])
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = result.status();
        let bytes = to_bytes(result.into_body(), 8192).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn devices(&self, project: usize) -> Vec<(String, Uuid, String)> {
        sqlx::query_as("SELECT subscriber_id, installation_id, token FROM apns_installations WHERE project_id=$1")
            .bind(&self.projects[project]).fetch_all(&self.pool).await.unwrap()
    }

    async fn cleanup(self) {
        sqlx::query("DELETE FROM jobs WHERE project_id=ANY($1)")
            .bind(&self.projects)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM projects WHERE id=ANY($1)")
            .bind(self.projects)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn registration(id: Uuid, user: &str, project: usize) -> Value {
    json!({
        "installation_id": id, "subscriber_id": user, "token": "AB".repeat(32),
        "topic": format!("test.app{project}"), "environment": "production",
    })
}

#[tokio::test]
async fn ios_rejects_another_bundle_environment_invalid_token_and_a_disallowed_channel() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4();
    let mut payload = registration(id, "a", 0);
    assert_eq!(
        f.call(1, "POST", PATH, &payload).await.0,
        StatusCode::CONFLICT
    );
    payload["environment"] = json!("sandbox");
    assert_eq!(
        f.call(0, "POST", PATH, &payload).await.0,
        StatusCode::CONFLICT
    );
    payload["environment"] = json!("production");
    payload["token"] = json!("not/an/apple/device");
    assert_eq!(
        f.call(0, "POST", PATH, &payload).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        f.call(2, "POST", PATH, &registration(id, "a", 2)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.call(
            0,
            "POST",
            "/v1/push-tokens",
            &json!({
                "platform":"apns", "subscriber_id":"a", "token":"cd".repeat(32)
            })
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    for project in 0..3 {
        assert!(f.devices(project).await.is_empty());
    }
    f.cleanup().await;
}

#[tokio::test]
async fn ios_rotation_transfer_and_late_logout_are_scoped_to_the_owner_and_project() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4();
    let mut payload = registration(id, "a", 0);
    let (status, reply) = f.call(0, "POST", PATH, &payload).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply, json!({"success":true}));
    assert_eq!(
        f.call(1, "POST", PATH, &registration(id, "a", 1)).await.0,
        StatusCode::OK
    );
    payload["token"] = json!("cd".repeat(48));
    assert_eq!(f.call(0, "POST", PATH, &payload).await.0, StatusCode::OK);
    assert_eq!(f.devices(0).await, vec![("a".into(), id, "cd".repeat(48))]);
    payload["subscriber_id"] = json!("b");
    assert_eq!(f.call(0, "POST", PATH, &payload).await.0, StatusCode::OK);
    let mut revoke = json!({"installation_id":id, "subscriber_id":"a"});
    assert_eq!(f.call(0, "DELETE", PATH, &revoke).await.0, StatusCode::OK);
    assert_eq!(f.devices(0).await, vec![("b".into(), id, "cd".repeat(48))]);
    assert_eq!(
        f.call(
            0,
            "POST",
            "/v1/push/ios/active",
            &json!({"subscriber_ids":["a","b","c"]})
        )
        .await
        .1,
        json!({"subscriber_ids":["b"]})
    );
    revoke["subscriber_id"] = json!("b");
    assert_eq!(f.call(0, "DELETE", PATH, &revoke).await.0, StatusCode::OK);
    assert!(f.devices(0).await.is_empty());
    assert_eq!(f.devices(1).await, vec![("a".into(), id, "ab".repeat(32))]);
    f.cleanup().await;
}

#[tokio::test]
async fn ios_concurrent_claims_leave_only_one_recipient_per_token() {
    let f = Fixture::new().await;
    let left = registration(Uuid::new_v4(), "a", 0);
    let right = registration(Uuid::new_v4(), "b", 0);
    let (a, b) = tokio::join!(
        f.call(0, "POST", PATH, &left),
        f.call(0, "POST", PATH, &right)
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    assert_eq!(f.devices(0).await.len(), 1);
    f.cleanup().await;
}

// Keep the initial subscription uncommitted until the opt-out arrives.
// Using the actual wait chain avoids relying on the machine's timing.
async fn blocked_by(pool: &PgPool, pid: i32) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(pid)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(waiting) = waiting {
                return waiting;
            }
        }
    })
    .await
    .expect("registration did not reach the database barrier")
}

#[tokio::test]
async fn ios_sign_out_wins_over_an_inflight_registration() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4();
    let payload = registration(id, "a", 0);
    let mut tx = f.pool.begin().await.unwrap();
    let writer: i32 = sqlx::query_scalar(
        "INSERT INTO subscribers(project_id,id) VALUES ($1,'a') RETURNING pg_backend_pid()",
    )
    .bind(&f.projects[0])
    .fetch_one(&mut *tx)
    .await
    .unwrap();

    let (registered, revoked) = tokio::join!(f.call(0, "POST", PATH, &payload), async {
        let registration = blocked_by(&f.pool, writer).await;
        let revoke = json!({"installation_id":id, "subscriber_id":"a"});
        let request = f.call(0, "DELETE", PATH, &revoke);
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => {
                tx.commit().await.unwrap();
                result
            }
            _ = blocked_by(&f.pool, registration) => {
                tx.commit().await.unwrap();
                request.await
            }
        }
    });
    let devices = f.devices(0).await;
    f.cleanup().await;
    assert_eq!((registered.0, revoked.0), (StatusCode::OK, StatusCode::OK));
    assert!(devices.is_empty(), "registration survived sign-out");
}

#[tokio::test]
async fn ios_dispatch_never_exposes_message_or_action_and_drops_only_the_dead_address() {
    use crate::{connectors::SendRequest, db::Job, worker::dispatch_push};
    use axum::{http::HeaderMap, routing::post, Json};
    let f = Fixture::new().await;
    let payload = registration(Uuid::new_v4(), "a", 0);
    assert_eq!(f.call(0, "POST", PATH, &payload).await.0, StatusCode::OK);
    assert_eq!(
        f.call(1, "POST", PATH, &registration(Uuid::new_v4(), "a", 1))
            .await
            .0,
        StatusCode::OK
    );
    let (sender, mut received) = tokio::sync::mpsc::channel(4);
    let server = Router::new().route(
        "/3/device/{token}",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let sender = sender.clone();
            async move {
                sender.send((headers, body)).await.unwrap();
                (StatusCode::GONE, Json(json!({"reason":"Unregistered"})))
            }
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, server).await.unwrap() });
    let mut state = (*f.state).clone();
    state
        .config
        .connectors
        .apns_projects
        .use_test_server(&f.projects[0], format!("http://{addr}"));
    let state = Arc::new(state);
    let mut job: Job = sqlx::query_as(
        "INSERT INTO jobs(project_id,subscriber_id,channel,recipient) VALUES ($1,'a','push','a') RETURNING *"
    ).bind(&f.projects[0]).fetch_one(&f.pool).await.unwrap();
    let private = "secret-that-must-not-leave";
    let req = SendRequest {
        recipient: "a".into(),
        subject: Some(private.into()),
        body: private.into(),
        body_html: None,
        from_email: None,
        from_name: None,
        metadata: json!({"url": private, "push":{"data":{"link":private}, "thread_id":private, "sound":private}}),
    };
    let created = job.created_at.take();
    job.created_at = Some(chrono::Utc::now() - chrono::Duration::days(1));
    assert_eq!(
        dispatch_push(&state, &job, req.clone())
            .await
            .unwrap()
            .provider,
        "skipped"
    );
    assert!(received.try_recv().is_err());
    job.created_at = created;
    assert!(
        dispatch_push(&state, &job, req)
            .await
            .unwrap_err()
            .dead_recipient
    );
    let (headers, body) = received.try_recv().unwrap();
    assert_eq!(headers["apns-topic"], "test.app0");
    assert_eq!(headers["apns-expiration"], "0");
    assert!(!body.to_string().contains(private));
    assert!(body["aps"]["alert"]["body"].is_string());
    assert!(body.get("url").is_none());
    assert!(f.devices(0).await.is_empty());
    assert_eq!(f.devices(1).await.len(), 1);
    server.abort();
    f.cleanup().await;
}
