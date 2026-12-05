pub mod admin;
pub mod auth;
pub mod metadata;
pub mod rate_limit;
pub mod search;
pub mod templates;

use std::sync::Arc;

use axum::{extract::DefaultBodyLimit, http::Method, middleware, Router};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify};
use tower_http::cors::{Any, CorsLayer};

pub struct AppState {
    pub pool: SqlitePool,
    /// Resolved JWT secret bytes (random if not configured, stable for the lifetime of the process).
    pub jwt_secret: Vec<u8>,
    /// Held by the indexer sync task while a sync pass is in flight, and by the
    /// admin reindex handler while it wipes the database. Guarantees the wipe
    /// can never race a partial write.
    pub sync_lock: Arc<Mutex<()>>,
    /// Pulsed after a wipe to wake the sync loop immediately rather than
    /// waiting up to `sync_interval_secs`.
    pub reindex_notify: Arc<Notify>,
}

pub fn router(state: Arc<AppState>, base_path: &str) -> Router {
    let login_limiter = Arc::new(rate_limit::LoginRateLimitState::new());
    let public_limiter = Arc::new(rate_limit::IpRateLimiter::new(120.0, 2.0));
    let metadata_limiter = Arc::new(rate_limit::IpRateLimiter::new(30.0, 0.5));

    let auth_routes = auth::login_routes().layer(middleware::from_fn_with_state(
        login_limiter,
        rate_limit::login_rate_limit_middleware,
    ));

    let public = Router::new()
        .merge(templates::routes())
        .merge(search::routes())
        .layer(middleware::from_fn_with_state(
            public_limiter,
            rate_limit::ip_rate_limit_middleware,
        ))
        .merge(auth_routes);

    // Metadata submission needs CORS for cross-origin CLI/browser submissions
    let metadata_routes = Router::new()
        .merge(metadata::routes())
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(
            metadata_limiter,
            rate_limit::ip_rate_limit_middleware,
        ))
        .layer(
            CorsLayer::new()
                .allow_methods([Method::POST])
                .allow_origin(Any)
                .allow_headers(Any),
        );

    let admin = Router::new()
        .merge(admin::routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::jwt_middleware,
        ));

    // Nest API routes under {base_path}/api. When base_path normalises to "/"
    // the prefix collapses to "/api", preserving backwards-compatible behaviour.
    let normalized_base = crate::config::normalize_base_path(base_path);
    let api_prefix = if normalized_base == "/" {
        "/api".to_string()
    } else {
        format!("{normalized_base}/api")
    };
    let admin_prefix = format!("{api_prefix}/admin");

    Router::new()
        .nest(&api_prefix, public)
        .nest(&api_prefix, metadata_routes)
        .nest(&admin_prefix, admin)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use reqwest::StatusCode;
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn make_test_state() -> (Arc<AppState>, SqlitePool) {
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("../migrations")
            .run(&pool)
            .await
            .expect("migrations");

        let state = Arc::new(AppState {
            pool: pool.clone(),
            jwt_secret: (1u8..=32).collect(),
            sync_lock: Arc::new(Mutex::new(())),
            reindex_notify: Arc::new(Notify::new()),
        });
        (state, pool)
    }

    async fn spawn_router(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn login_enforces_per_ip_rate_limit_with_retry_after() {
        let (state, pool) = make_test_state().await;
        let pw_hash = auth::hash_password(&format!("{}-{}", "sample", "alpha")).expect("hash");
        db::admins::create_admin(&pool, "alice", &pw_hash)
            .await
            .expect("create alice");

        let base_url = spawn_router(router(state, "/")).await;
        let client = reqwest::Client::new();

        for i in 0..10 {
            let resp = client
                .post(format!("{base_url}/api/auth/login"))
                .header("X-Forwarded-For", "198.51.100.10")
                .json(&json!({
                    "username": format!("nonexistent_{i}"),
                    "password": format!("{}-{}", "bad", "one")
                }))
                .send()
                .await
                .expect("login attempt");
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        let throttled = client
            .post(format!("{base_url}/api/auth/login"))
            .header("X-Forwarded-For", "198.51.100.10")
            .json(&json!({
                "username": "alice",
                "password": format!("{}-{}", "sample", "alpha")
            }))
            .send()
            .await
            .expect("throttled attempt");
        assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u64 = throttled
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .expect("Retry-After header with positive seconds");
        assert!(retry_after >= 1);

        // Distinct client IP is unaffected by the throttled IP's bucket
        let other_ip = client
            .post(format!("{base_url}/api/auth/login"))
            .header("X-Forwarded-For", "198.51.100.11")
            .json(&json!({
                "username": "alice",
                "password": format!("{}-{}", "sample", "alpha")
            }))
            .send()
            .await
            .expect("other ip login");
        assert_eq!(other_ip.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn login_enforces_per_username_backoff_and_oversized_body_limit() {
        let (state, pool) = make_test_state().await;
        let alice_hash = auth::hash_password(&format!("{}-{}", "sample", "alice")).expect("hash");
        let bob_hash = auth::hash_password(&format!("{}-{}", "sample", "bob")).expect("hash");
        db::admins::create_admin(&pool, "alice", &alice_hash)
            .await
            .expect("create alice");
        db::admins::create_admin(&pool, "bob", &bob_hash)
            .await
            .expect("create bob");

        let base_url = spawn_router(router(state, "/")).await;
        let client = reqwest::Client::new();

        // Oversized login payload (> 4 KiB) must be rejected with 413 before Argon2 runs
        let huge_password = "p".repeat(8192);
        let oversized = client
            .post(format!("{base_url}/api/auth/login"))
            .header("X-Forwarded-For", "198.51.100.19")
            .json(&json!({
                "username": "alice",
                "password": huge_password
            }))
            .send()
            .await
            .expect("oversized login");
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 5 failed attempts against "alice" rotated across distinct IPs trigger per-username backoff
        for idx in 0..5 {
            let resp = client
                .post(format!("{base_url}/api/auth/login"))
                .header("X-Forwarded-For", format!("198.51.100.{}", 20 + idx))
                .json(&json!({
                    "username": "alice",
                    "password": format!("{}-{}", "bad", "input")
                }))
                .send()
                .await
                .expect("failed login");
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // 6th attempt for "alice" (even from a brand-new IP and with valid password) is backed off with 429
        let locked = client
            .post(format!("{base_url}/api/auth/login"))
            .header("X-Forwarded-For", "198.51.100.30")
            .json(&json!({
                "username": "alice",
                "password": format!("{}-{}", "sample", "alice")
            }))
            .send()
            .await
            .expect("backed-off login");
        assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked
            .headers()
            .contains_key(axum::http::header::RETRY_AFTER));

        // Unrelated username "bob" is still able to log in immediately
        let bob_ok = client
            .post(format!("{base_url}/api/auth/login"))
            .header("X-Forwarded-For", "198.51.100.31")
            .json(&json!({
                "username": "bob",
                "password": format!("{}-{}", "sample", "bob")
            }))
            .send()
            .await
            .expect("bob login");
        assert_eq!(bob_ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_and_metadata_routes_enforce_rate_limits_and_normalize_base_path() {
        let (state, _pool) = make_test_state().await;

        // Unnormalized base_path (missing leading slash or trailing slash) must not panic
        let sub_url = spawn_router(router(state.clone(), "community-templates/")).await;
        let client = reqwest::Client::new();
        let sub_resp = client
            .get(format!("{sub_url}/community-templates/api/tags"))
            .send()
            .await
            .expect("subpath tags");
        assert_eq!(sub_resp.status(), StatusCode::OK);

        let base_url = spawn_router(router(state, "/")).await;
        let addr_hex = "ab".repeat(32);

        // Metadata submission endpoint throttles excessive write bursts per IP
        let mut saw_meta_429 = false;
        for _ in 0..35 {
            let resp = client
                .post(format!("{base_url}/api/templates/{addr_hex}/metadata"))
                .header("X-Forwarded-For", "198.51.100.50")
                .body(vec![0xa0u8])
                .send()
                .await
                .expect("metadata post");
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));
                saw_meta_429 = true;
                break;
            }
        }
        assert!(
            saw_meta_429,
            "expected metadata write endpoint to enforce 429 rate limit"
        );

        // Public API endpoint enforces looser global per-IP rate limit
        let mut saw_public_429 = false;
        for _ in 0..130 {
            let resp = client
                .get(format!("{base_url}/api/tags"))
                .header("X-Forwarded-For", "198.51.100.60")
                .send()
                .await
                .expect("public get");
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));
                saw_public_429 = true;
                break;
            }
        }
        assert!(
            saw_public_429,
            "expected public read endpoint to enforce 429 rate limit"
        );
    }

    #[test]
    fn dockerfile_and_compose_enforce_non_root_container_and_readonly_fs() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let dockerfile =
            std::fs::read_to_string(repo_root.join("Dockerfile")).expect("read Dockerfile");
        let final_stage = dockerfile
            .rsplit("FROM ")
            .next()
            .expect("final FROM stage in Dockerfile");
        assert!(
            final_stage.lines().any(|line| {
                let trimmed = line.trim();
                trimmed.starts_with("USER ") && !trimmed.contains("root")
            }),
            "Final Dockerfile stage must drop privileges via non-root USER directive"
        );

        let compose = std::fs::read_to_string(repo_root.join("docker-compose.yml"))
            .expect("read docker-compose.yml");
        assert!(
            compose.contains("read_only: true"),
            "docker-compose.yml should mount root filesystem read-only"
        );
        assert!(
            compose.contains("./config.toml:/app/config.toml:ro"),
            "docker-compose.yml should mount config.toml read-only"
        );
    }
}
