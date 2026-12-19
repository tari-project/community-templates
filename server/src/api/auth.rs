use std::sync::Arc;

use argon2::{password_hash::SaltString, Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{
    body::Body, extract::State, http::Request, middleware::Next, response::Response, routing::post,
    Json, Router,
};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::{db, error::AppError};

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub uid: i32,
    pub token_version: i64,
    pub exp: usize,
}

pub fn login_routes() -> Router<Arc<AppState>> {
    Router::new().route("/auth/login", post(login))
}

async fn login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, AppError> {
    let admin = db::admins::get_by_username(&state.pool, &req.username)
        .await?
        .ok_or_else(|| AppError::unauthorized("Invalid credentials"))?;

    let parsed_hash = PasswordHash::new(&admin.password_hash)
        .map_err(|_| AppError::internal("Invalid stored password hash"))?;

    Argon2::default()
        .verify_password(req.password.as_bytes(), &parsed_hash)
        .map_err(|_| AppError::unauthorized("Invalid credentials"))?;

    let exp = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::hours(24))
        .expect("valid timestamp")
        .timestamp() as usize;

    let claims = Claims {
        sub: admin.username,
        uid: admin.id,
        token_version: admin.token_version,
        exp,
    };

    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(&state.jwt_secret),
    )
    .map_err(|e| AppError::internal(format!("Failed to create token: {e}")))?;

    Ok(Json(LoginResponse { token }))
}

pub async fn jwt_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, AppError> {
    let auth_header = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::unauthorized("Missing Authorization header"))?;

    let token = auth_header
        .strip_prefix("Bearer ")
        .ok_or_else(|| AppError::unauthorized("Invalid Authorization header format"))?;

    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(&state.jwt_secret),
        &Validation::default(),
    )
    .map_err(|_| AppError::unauthorized("Invalid or expired token"))?;

    let admin = db::admins::get_by_username(&state.pool, &token_data.claims.sub)
        .await?
        .ok_or_else(|| AppError::unauthorized("Invalid or expired token"))?;

    if admin.id != token_data.claims.uid || admin.token_version != token_data.claims.token_version {
        return Err(AppError::unauthorized("Invalid or expired token"));
    }

    req.extensions_mut().insert(token_data.claims);
    Ok(next.run(req).await)
}

pub fn hash_password(password: &str) -> Result<String, AppError> {
    // password-hash's transitive rand_core 0.6 OsRng is feature-gated behind getrandom,
    // which isn't activated in our resolved graph. Source entropy from rand 0.9 directly.
    let mut salt_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut salt_bytes);
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| AppError::internal(format!("Failed to encode salt: {e}")))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| AppError::internal(format!("Failed to hash password: {e}")))?;
    Ok(hash.to_string())
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;
    use tokio::{
        net::TcpListener,
        sync::{Mutex, Notify},
    };

    use super::*;

    async fn spawn_test_server() -> (String, Vec<u8>, i32) {
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite pool");

        sqlx::migrate!("../migrations")
            .run(&pool)
            .await
            .expect("run migrations");

        let hash = hash_password("alice-initial-pw").expect("hash password");
        let alice = db::admins::create_admin(&pool, "alice", &hash)
            .await
            .expect("seed alice");

        let jwt_secret = b"test-jwt-secret-key-for-revocation-checks".to_vec();
        let state = Arc::new(AppState {
            pool,
            jwt_secret: jwt_secret.clone(),
            sync_lock: Arc::new(Mutex::new(())),
            reindex_notify: Arc::new(Notify::new()),
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        let app = crate::api::router(state, "/");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (format!("http://{addr}"), jwt_secret, alice.id)
    }

    async fn login_token(
        client: &reqwest::Client,
        base_url: &str,
        username: &str,
        password: &str,
    ) -> String {
        let resp = client
            .post(format!("{base_url}/api/auth/login"))
            .json(&json!({ "username": username, "password": password }))
            .send()
            .await
            .expect("login request");
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.expect("login json");
        body["token"].as_str().expect("token string").to_string()
    }

    #[tokio::test]
    async fn deleted_admin_jwt_is_rejected_immediately() {
        let (base_url, _, _) = spawn_test_server().await;
        let client = reqwest::Client::new();
        let alice_token = login_token(&client, &base_url, "alice", "alice-initial-pw").await;

        let create_resp = client
            .post(format!("{base_url}/api/admin/admins"))
            .bearer_auth(&alice_token)
            .json(&json!({ "username": "bob", "password": "bob-password-1" }))
            .send()
            .await
            .expect("create bob");
        assert_eq!(create_resp.status(), StatusCode::OK);
        let bob_body: serde_json::Value = create_resp.json().await.expect("bob json");
        let bob_id = bob_body["id"].as_i64().expect("bob id");

        let bob_token = login_token(&client, &base_url, "bob", "bob-password-1").await;

        let before_delete = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .expect("stats before delete");
        assert_eq!(before_delete.status(), StatusCode::OK);

        let del_resp = client
            .delete(format!("{base_url}/api/admin/admins/{bob_id}"))
            .bearer_auth(&alice_token)
            .send()
            .await
            .expect("delete bob");
        assert_eq!(del_resp.status(), StatusCode::OK);

        let after_delete = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .expect("stats after delete");
        assert_eq!(after_delete.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn recreated_admin_with_same_username_does_not_accept_deleted_admin_jwt() {
        let (base_url, _, _) = spawn_test_server().await;
        let client = reqwest::Client::new();
        let alice_token = login_token(&client, &base_url, "alice", "alice-initial-pw").await;

        let create_first = client
            .post(format!("{base_url}/api/admin/admins"))
            .bearer_auth(&alice_token)
            .json(&json!({ "username": "bob", "password": "bob-password-1" }))
            .send()
            .await
            .expect("create first bob");
        let first_id = create_first.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .unwrap();
        let old_bob_token = login_token(&client, &base_url, "bob", "bob-password-1").await;

        let del_resp = client
            .delete(format!("{base_url}/api/admin/admins/{first_id}"))
            .bearer_auth(&alice_token)
            .send()
            .await
            .expect("delete first bob");
        assert_eq!(del_resp.status(), StatusCode::OK);

        let create_second = client
            .post(format!("{base_url}/api/admin/admins"))
            .bearer_auth(&alice_token)
            .json(&json!({ "username": "bob", "password": "bob-password-2" }))
            .send()
            .await
            .expect("recreate bob");
        assert_eq!(create_second.status(), StatusCode::OK);

        // Deleted bob's JWT must remain invalid even though a new account named "bob" exists.
        let stale_resp = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&old_bob_token)
            .send()
            .await
            .expect("stale bob request");
        assert_eq!(stale_resp.status(), StatusCode::UNAUTHORIZED);

        let new_bob_token = login_token(&client, &base_url, "bob", "bob-password-2").await;
        let fresh_resp = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&new_bob_token)
            .send()
            .await
            .expect("fresh bob request");
        assert_eq!(fresh_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn password_reset_invalidates_outstanding_jwts_and_allows_new_login() {
        let (base_url, _, alice_id) = spawn_test_server().await;
        let client = reqwest::Client::new();
        let old_token = login_token(&client, &base_url, "alice", "alice-initial-pw").await;

        let before_reset = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&old_token)
            .send()
            .await
            .expect("stats before reset");
        assert_eq!(before_reset.status(), StatusCode::OK);

        let reset_resp = client
            .put(format!("{base_url}/api/admin/admins/{alice_id}/password"))
            .bearer_auth(&old_token)
            .json(&json!({ "new_password": "alice-new-password" }))
            .send()
            .await
            .expect("change password");
        assert_eq!(reset_resp.status(), StatusCode::OK);

        let after_reset = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&old_token)
            .send()
            .await
            .expect("stats with old token after password reset");
        assert_eq!(after_reset.status(), StatusCode::UNAUTHORIZED);

        let new_token = login_token(&client, &base_url, "alice", "alice-new-password").await;
        let with_new_token = client
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&new_token)
            .send()
            .await
            .expect("stats with new token");
        assert_eq!(with_new_token.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn legacy_jwt_without_uid_or_token_version_is_rejected() {
        let (base_url, jwt_secret, _) = spawn_test_server().await;
        let exp = chrono::Utc::now()
            .checked_add_signed(chrono::Duration::hours(24))
            .unwrap()
            .timestamp() as usize;
        let legacy_claims = json!({
            "sub": "alice",
            "exp": exp,
        });
        let legacy_token = encode(
            &Header::default(),
            &legacy_claims,
            &EncodingKey::from_secret(&jwt_secret),
        )
        .expect("sign legacy token");

        let resp = reqwest::Client::new()
            .get(format!("{base_url}/api/admin/stats"))
            .bearer_auth(&legacy_token)
            .send()
            .await
            .expect("legacy token request");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}
