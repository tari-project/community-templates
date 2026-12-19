use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, State},
    routing::post,
    Json, Router,
};
use blake2::{Blake2b512, Digest};
use serde::{Deserialize, Serialize};
use tari_crypto::{
    ristretto::{RistrettoPublicKey, RistrettoSchnorr},
    tari_utilities::ByteArray,
};
use tari_engine_types::published_template::PublishedTemplateAddress;
use tari_ootle_template_metadata::{MetadataHash, TemplateMetadata};

use super::AppState;
use crate::{
    db::{
        self,
        metadata::{FunctionDocRow, OnChainMetadataUpsertError, SignedMetadataUpsertError},
    },
    error::{parse_template_addr, AppError},
};

/// Domain separation label for author-signed metadata updates (v2 binds monotonic `sequence`).
const SIGNED_METADATA_DOMAIN: &[u8] = b"com.tari.ootle.community.SignedMetadataUpdate.v2";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/templates/{addr}/metadata", post(submit_metadata))
        .route(
            "/templates/{addr}/metadata/signed",
            post(submit_signed_metadata),
        )
}

#[derive(Debug, Serialize)]
pub struct SubmitMetadataResponse {
    pub template_address: String,
    pub verified: bool,
    pub metadata: MetadataJson,
}

#[derive(Debug, Serialize)]
pub struct MetadataJson {
    pub name: String,
    pub version: String,
    pub description: String,
    pub tags: Vec<String>,
    pub category: Option<String>,
    pub repository: Option<String>,
    pub documentation: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub logo_url: Option<String>,
    pub commit_hash: Option<String>,
    pub supersedes: Option<String>,
    pub functions: Vec<FunctionDocRow>,
}

/// Submit metadata verified against the on-chain metadata hash.
/// Body: raw CBOR-encoded TemplateMetadata.
async fn submit_metadata(
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
    body: Bytes,
) -> Result<Json<SubmitMetadataResponse>, AppError> {
    let addr = parse_template_addr(&addr)?;

    let template = db::templates::get_template(&state.pool, &addr)
        .await?
        .ok_or_else(|| AppError::not_found("Template not found"))?;

    if template.is_blacklisted {
        return Err(AppError::not_found("Template not found"));
    }

    let expected_hash_hex = template
        .metadata_hash
        .ok_or_else(|| AppError::bad_request("Template has no metadata hash on-chain"))?;

    let expected_hash = MetadataHash::from_hex(&expected_hash_hex)
        .map_err(|e| AppError::internal(format!("Invalid stored metadata hash: {e}")))?;

    let metadata = TemplateMetadata::from_cbor(&body)
        .map_err(|e| AppError::bad_request(format!("Invalid CBOR metadata: {e}")))?;

    let computed_hash = metadata
        .hash()
        .map_err(|e| AppError::internal(format!("Failed to hash metadata: {e}")))?;

    if computed_hash != expected_hash {
        return Err(AppError::forbidden(
            "Metadata hash does not match on-chain hash",
        ));
    }

    let resp = store_on_chain_metadata(&state, &addr, &metadata, &body).await?;
    Ok(Json(resp))
}

/// Signed metadata request: monotonic sequence + CBOR-encoded metadata + hex-encoded Schnorr signature.
#[derive(Debug, Deserialize)]
struct SignedMetadataRequest {
    /// Monotonically increasing sequence number (> last accepted sequence for this template)
    sequence: u64,
    /// CBOR-encoded TemplateMetadata (hex)
    metadata_cbor: String,
    /// Schnorr public nonce R (hex, 32 bytes)
    public_nonce: String,
    /// Schnorr signature scalar s (hex, 32 bytes)
    signature: String,
}

/// Submit metadata verified by the author's Schnorr signature.
///
/// The signature signs:
/// `Blake2b-512(domain_v2 || nonce || public_key || template_address_bytes || sequence_le_u64 || metadata_cbor)`.
/// Every accepted update must carry a strictly larger `sequence` than any previously accepted
/// signed update for that template, preventing replay/rollback with captured payloads.
async fn submit_signed_metadata(
    State(state): State<Arc<AppState>>,
    Path(addr): Path<String>,
    Json(req): Json<SignedMetadataRequest>,
) -> Result<Json<SubmitMetadataResponse>, AppError> {
    let addr = parse_template_addr(&addr)?;

    if req.sequence == 0 || req.sequence > i64::MAX as u64 {
        return Err(AppError::bad_request(
            "Field 'sequence' must be between 1 and 9223372036854775807",
        ));
    }
    let sequence = req.sequence as i64;

    let template = db::templates::get_template(&state.pool, &addr)
        .await?
        .ok_or_else(|| AppError::not_found("Template not found"))?;

    if template.is_blacklisted {
        return Err(AppError::not_found("Template not found"));
    }

    // Decode the metadata CBOR
    let cbor_bytes = hex::decode(&req.metadata_cbor)
        .map_err(|_| AppError::bad_request("Invalid hex in metadata_cbor"))?;
    let metadata = TemplateMetadata::from_cbor(&cbor_bytes)
        .map_err(|e| AppError::bad_request(format!("Invalid CBOR metadata: {e}")))?;

    // Validate immutable fields haven't changed (if existing metadata is present)
    if let Some(existing) = db::metadata::get_metadata(&state.pool, &addr).await? {
        if metadata.name != existing.name {
            return Err(AppError::bad_request(format!(
                "Field 'name' is immutable (was '{}', got '{}')",
                existing.name, metadata.name
            )));
        }
    }

    // Reconstruct and verify the signature before acquiring a DB write transaction
    let author_pk_bytes = hex::decode(&template.author_public_key)
        .map_err(|_| AppError::internal("Invalid stored author public key"))?;
    let author_pk = RistrettoPublicKey::from_canonical_bytes(&author_pk_bytes)
        .map_err(|_| AppError::internal("Invalid stored author public key bytes"))?;

    let nonce_bytes = hex::decode(&req.public_nonce)
        .map_err(|_| AppError::bad_request("Invalid hex in public_nonce"))?;
    let sig_bytes = hex::decode(&req.signature)
        .map_err(|_| AppError::bad_request("Invalid hex in signature"))?;

    let nonce = RistrettoPublicKey::from_canonical_bytes(&nonce_bytes)
        .map_err(|_| AppError::bad_request("Invalid public nonce"))?;
    let sig_scalar = tari_crypto::ristretto::RistrettoSecretKey::from_canonical_bytes(&sig_bytes)
        .map_err(|_| AppError::bad_request("Invalid signature scalar"))?;

    let schnorr = RistrettoSchnorr::new(nonce, sig_scalar);

    // Challenge = Blake2b-512(domain_v2 || nonce || public_key || template_address_bytes || sequence_le_u64 || cbor)
    let addr_bytes = addr.as_ref();
    let challenge = Blake2b512::new()
        .chain_update(SIGNED_METADATA_DOMAIN)
        .chain_update(&nonce_bytes)
        .chain_update(&author_pk_bytes)
        .chain_update(addr_bytes)
        .chain_update(req.sequence.to_le_bytes())
        .chain_update(&cbor_bytes)
        .finalize();

    if !schnorr.verify_raw_uniform(&author_pk, &challenge) {
        return Err(AppError::forbidden("Invalid signature"));
    }

    let resp = store_signed_metadata(&state, &addr, &metadata, &cbor_bytes, sequence).await?;
    Ok(Json(resp))
}

/// Convert a Url to String, only allowing http/https schemes to prevent XSS via javascript: URIs.
fn safe_url_to_string(url: &url::Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

fn build_new_metadata_and_response(
    addr: &PublishedTemplateAddress,
    metadata: &TemplateMetadata,
    cbor_bytes: &[u8],
) -> Result<(db::metadata::NewMetadata, SubmitMetadataResponse), AppError> {
    let extra = serde_json::to_value(&metadata.extra)
        .map_err(|e| AppError::internal(format!("Failed to serialize extra metadata: {e}")))?;
    let functions: Vec<FunctionDocRow> = metadata
        .functions
        .iter()
        .map(|f| FunctionDocRow {
            name: f.name.clone(),
            doc: f.doc.clone(),
        })
        .collect();
    let new_metadata = db::metadata::NewMetadata {
        template_address: *addr,
        name: metadata.name.clone(),
        version: metadata.version.clone(),
        description: metadata.description.clone(),
        tags: metadata.tags.clone(),
        category: metadata.category.clone(),
        repository: metadata.repository.as_ref().and_then(safe_url_to_string),
        documentation: metadata.documentation.as_ref().and_then(safe_url_to_string),
        homepage: metadata.homepage.as_ref().and_then(safe_url_to_string),
        license: metadata.license.clone(),
        logo_url: metadata.logo_url.as_ref().and_then(safe_url_to_string),
        commit_hash: metadata.commit_hash.as_ref().map(|h| h.to_string()),
        supersedes: metadata.supersedes.as_ref().map(|a| a.to_string()),
        extra,
        schema_version: metadata.schema_version as i32,
        cbor_bytes: cbor_bytes.to_vec(),
        functions: functions.clone(),
    };

    let resp = SubmitMetadataResponse {
        template_address: addr.to_string(),
        verified: true,
        metadata: MetadataJson {
            name: metadata.name.clone(),
            version: metadata.version.clone(),
            description: metadata.description.clone(),
            tags: metadata.tags.clone(),
            category: metadata.category.clone(),
            repository: metadata.repository.as_ref().and_then(safe_url_to_string),
            documentation: metadata.documentation.as_ref().and_then(safe_url_to_string),
            homepage: metadata.homepage.as_ref().and_then(safe_url_to_string),
            license: metadata.license.clone(),
            logo_url: metadata.logo_url.as_ref().and_then(safe_url_to_string),
            commit_hash: metadata.commit_hash.as_ref().map(|h| h.to_string()),
            supersedes: metadata.supersedes.as_ref().map(|a| a.to_string()),
            functions,
        },
    };

    Ok((new_metadata, resp))
}

async fn store_on_chain_metadata(
    state: &AppState,
    addr: &PublishedTemplateAddress,
    metadata: &TemplateMetadata,
    cbor_bytes: &[u8],
) -> Result<SubmitMetadataResponse, AppError> {
    let (new_metadata, resp) = build_new_metadata_and_response(addr, metadata, cbor_bytes)?;
    db::metadata::upsert_on_chain_metadata(&state.pool, &new_metadata)
        .await
        .map_err(|err| match err {
            OnChainMetadataUpsertError::SupersededBySignedUpdate { last_sequence } => {
                AppError::conflict(format!(
                    "Template metadata was updated via signed sequence {last_sequence}; submit a newer signed update instead"
                ))
            }
            OnChainMetadataUpsertError::Database(e) => AppError::from(e),
        })?;
    Ok(resp)
}

async fn store_signed_metadata(
    state: &AppState,
    addr: &PublishedTemplateAddress,
    metadata: &TemplateMetadata,
    cbor_bytes: &[u8],
    sequence: i64,
) -> Result<SubmitMetadataResponse, AppError> {
    let (new_metadata, resp) = build_new_metadata_and_response(addr, metadata, cbor_bytes)?;
    db::metadata::upsert_signed_metadata(&state.pool, &new_metadata, sequence)
        .await
        .map_err(|err| match err {
            SignedMetadataUpsertError::NameImmutable { existing, incoming } => {
                AppError::bad_request(format!(
                    "Field 'name' is immutable (was '{existing}', got '{incoming}')"
                ))
            }
            SignedMetadataUpsertError::StaleSequence {
                incoming,
                last_accepted,
            } => AppError::conflict(format!(
                "Signed metadata sequence {incoming} must be greater than last accepted sequence {last_accepted}"
            )),
            SignedMetadataUpsertError::Database(e) => AppError::from(e),
        })?;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;
    use tari_crypto::{keys::PublicKey as _, ristretto::RistrettoSecretKey};
    use tokio::{
        net::TcpListener,
        sync::{Mutex, Notify},
    };

    use super::*;

    const TEST_ADDR_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    struct TestEnv {
        base_url: String,
        pool: sqlx::SqlitePool,
        author_sk: RistrettoSecretKey,
        author_pk: RistrettoPublicKey,
        addr: PublishedTemplateAddress,
        initial_cbor: Vec<u8>,
    }

    async fn spawn_test_env() -> TestEnv {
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

        let author_sk =
            RistrettoSecretKey::from_canonical_bytes(&[0x07; 32]).expect("canonical secret key");
        let author_pk = RistrettoPublicKey::from_secret_key(&author_sk);

        let mut initial_meta =
            TemplateMetadata::new("fungible_token".to_string(), "0.1.0".to_string());
        initial_meta.description = "Initial on-chain description".to_string();
        let initial_cbor = initial_meta.to_cbor().expect("encode initial cbor");
        let initial_hash = initial_meta.hash().expect("hash initial metadata");

        let addr = parse_template_addr(TEST_ADDR_HEX).expect("parse test template address");
        db::templates::upsert_template(
            &pool,
            &db::templates::NewTemplate {
                template_address: addr,
                template_name: "fungible_token".to_string(),
                author_public_key: hex::encode(author_pk.as_bytes()),
                binary_hash: "22".repeat(32),
                at_epoch: 1,
                metadata_hash: Some(initial_hash.to_string()),
            },
        )
        .await
        .expect("seed template");

        let state = Arc::new(AppState {
            pool: pool.clone(),
            jwt_secret: vec![0x5a; 32],
            sync_lock: Arc::new(Mutex::new(())),
            reindex_notify: Arc::new(Notify::new()),
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let local_addr = listener.local_addr().expect("local_addr");
        let app = crate::api::router(state, "/");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        TestEnv {
            base_url: format!("http://{local_addr}"),
            pool,
            author_sk,
            author_pk,
            addr,
            initial_cbor,
        }
    }

    fn sign_payload(
        env: &TestEnv,
        sequence: u64,
        description: &str,
        nonce_byte: u8,
    ) -> serde_json::Value {
        let mut meta = TemplateMetadata::new("fungible_token".to_string(), "0.1.0".to_string());
        meta.description = description.to_string();
        let cbor_bytes = meta.to_cbor().expect("encode cbor");

        let nonce_sk =
            RistrettoSecretKey::from_canonical_bytes(&[nonce_byte; 32]).expect("nonce sk");
        let nonce_pk = RistrettoPublicKey::from_secret_key(&nonce_sk);

        let challenge = Blake2b512::new()
            .chain_update(SIGNED_METADATA_DOMAIN)
            .chain_update(nonce_pk.as_bytes())
            .chain_update(env.author_pk.as_bytes())
            .chain_update(env.addr.as_ref())
            .chain_update(sequence.to_le_bytes())
            .chain_update(&cbor_bytes)
            .finalize();

        let sig = RistrettoSchnorr::sign_raw_uniform(&env.author_sk, nonce_sk, &challenge)
            .expect("sign metadata");

        json!({
            "sequence": sequence,
            "metadata_cbor": hex::encode(&cbor_bytes),
            "public_nonce": hex::encode(sig.get_public_nonce().as_bytes()),
            "signature": hex::encode(sig.get_signature().as_bytes()),
        })
    }

    #[tokio::test]
    async fn replaying_older_or_equal_signed_metadata_is_rejected_and_preserves_latest() {
        let env = spawn_test_env().await;
        let client = reqwest::Client::new();
        let url = format!(
            "{}/api/templates/{TEST_ADDR_HEX}/metadata/signed",
            env.base_url
        );

        let v1_payload = sign_payload(&env, 1, "Description v1", 0x02);
        let v2_payload = sign_payload(&env, 2, "Description v2", 0x03);

        let r1 = client.post(&url).json(&v1_payload).send().await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        let r2 = client.post(&url).json(&v2_payload).send().await.unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        // Replaying captured v1 (rollback attempt) or repeating v2 must be rejected.
        let replay_v1 = client.post(&url).json(&v1_payload).send().await.unwrap();
        assert_eq!(replay_v1.status(), StatusCode::CONFLICT);

        let replay_v2 = client.post(&url).json(&v2_payload).send().await.unwrap();
        assert_eq!(replay_v2.status(), StatusCode::CONFLICT);

        let fetched: serde_json::Value = client
            .get(format!("{}/api/templates/{TEST_ADDR_HEX}", env.base_url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(fetched["metadata"]["description"], "Description v2");
    }

    #[tokio::test]
    async fn tampering_sequence_or_replaying_v1_domain_signature_is_rejected() {
        let env = spawn_test_env().await;
        let client = reqwest::Client::new();
        let url = format!(
            "{}/api/templates/{TEST_ADDR_HEX}/metadata/signed",
            env.base_url
        );

        // Bumping `sequence` on a captured payload without re-signing must fail verification.
        let mut tampered = sign_payload(&env, 1, "Tampered sequence", 0x04);
        tampered["sequence"] = json!(5);
        let resp_tampered = client.post(&url).json(&tampered).send().await.unwrap();
        assert_eq!(resp_tampered.status(), StatusCode::FORBIDDEN);

        // A signature produced under the old v1 domain label must also be rejected.
        let mut meta = TemplateMetadata::new("fungible_token".to_string(), "0.1.0".to_string());
        meta.description = "Legacy v1 signed payload".to_string();
        let cbor_bytes = meta.to_cbor().unwrap();
        let nonce_sk = RistrettoSecretKey::from_canonical_bytes(&[0x05; 32]).unwrap();
        let nonce_pk = RistrettoPublicKey::from_secret_key(&nonce_sk);
        let v1_challenge = Blake2b512::new()
            .chain_update(b"com.tari.ootle.community.SignedMetadataUpdate")
            .chain_update(nonce_pk.as_bytes())
            .chain_update(env.author_pk.as_bytes())
            .chain_update(env.addr.as_ref())
            .chain_update(&cbor_bytes)
            .finalize();
        let v1_sig =
            RistrettoSchnorr::sign_raw_uniform(&env.author_sk, nonce_sk, &v1_challenge).unwrap();
        let v1_body = json!({
            "sequence": 1,
            "metadata_cbor": hex::encode(&cbor_bytes),
            "public_nonce": hex::encode(v1_sig.get_public_nonce().as_bytes()),
            "signature": hex::encode(v1_sig.get_signature().as_bytes()),
        });
        let resp_v1 = client.post(&url).json(&v1_body).send().await.unwrap();
        assert_eq!(resp_v1.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn zero_or_overflow_sequence_is_rejected_as_bad_request() {
        let env = spawn_test_env().await;
        let client = reqwest::Client::new();
        let url = format!(
            "{}/api/templates/{TEST_ADDR_HEX}/metadata/signed",
            env.base_url
        );

        for bad_seq in [0u64, (i64::MAX as u64) + 1] {
            let payload = sign_payload(&env, bad_seq, "Bad sequence", 0x06);
            let resp = client.post(&url).json(&payload).send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn sequence_watermark_survives_admin_reindex_wipe() {
        let env = spawn_test_env().await;
        let client = reqwest::Client::new();
        let signed_url = format!(
            "{}/api/templates/{TEST_ADDR_HEX}/metadata/signed",
            env.base_url
        );

        let v2_payload = sign_payload(&env, 2, "Pre-reindex v2", 0x08);
        assert_eq!(
            client
                .post(&signed_url)
                .json(&v2_payload)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        // Admin triggers `/api/admin/reindex`, wiping `templates` and `template_metadata`.
        let exp = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp() as usize;
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &crate::api::auth::Claims {
                sub: "operator".to_string(),
                exp,
            },
            &jsonwebtoken::EncodingKey::from_secret(&[0x5a; 32]),
        )
        .unwrap();

        let reindex_resp = client
            .post(format!("{}/api/admin/reindex", env.base_url))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(reindex_resp.status(), StatusCode::OK);

        // Indexer re-discovers the template row.
        db::templates::upsert_template(
            &env.pool,
            &db::templates::NewTemplate {
                template_address: env.addr,
                template_name: "fungible_token".to_string(),
                author_public_key: hex::encode(env.author_pk.as_bytes()),
                binary_hash: "22".repeat(32),
                at_epoch: 1,
                metadata_hash: None,
            },
        )
        .await
        .unwrap();

        // Replaying the captured pre-reindex payload (sequence = 2) must still fail.
        let replay = client
            .post(&signed_url)
            .json(&v2_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);

        // A newer sequence (3) succeeds cleanly.
        let v3_payload = sign_payload(&env, 3, "Post-reindex v3", 0x09);
        assert_eq!(
            client
                .post(&signed_url)
                .json(&v3_payload)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn on_chain_hash_submission_cannot_roll_back_signed_metadata_update() {
        let env = spawn_test_env().await;
        let client = reqwest::Client::new();
        let hash_url = format!("{}/api/templates/{TEST_ADDR_HEX}/metadata", env.base_url);
        let signed_url = format!(
            "{}/api/templates/{TEST_ADDR_HEX}/metadata/signed",
            env.base_url
        );

        // Initial submission matching on-chain hash succeeds.
        let r_init = client
            .post(&hash_url)
            .body(env.initial_cbor.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r_init.status(), StatusCode::OK);

        // Author updates metadata off-chain with signed sequence = 1.
        let signed_v1 = sign_payload(&env, 1, "Author signed update", 0x0a);
        assert_eq!(
            client
                .post(&signed_url)
                .json(&signed_v1)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        // Re-submitting the original on-chain CBOR must not roll the template back.
        let rollback_attempt = client
            .post(&hash_url)
            .body(env.initial_cbor.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(rollback_attempt.status(), StatusCode::CONFLICT);

        let fetched: serde_json::Value = client
            .get(format!("{}/api/templates/{TEST_ADDR_HEX}", env.base_url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(fetched["metadata"]["description"], "Author signed update");
    }
}
