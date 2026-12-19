use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tari_engine_types::published_template::PublishedTemplateAddress;

use super::templates::canonical_addr;

#[derive(Debug, sqlx::FromRow)]
pub struct MetadataRow {
    #[allow(dead_code)]
    pub template_address: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub tags: String,
    pub category: Option<String>,
    pub repository: Option<String>,
    pub documentation: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub logo_url: Option<String>,
    pub commit_hash: Option<String>,
    pub supersedes: Option<String>,
    #[allow(dead_code)]
    pub extra: serde_json::Value,
    #[allow(dead_code)]
    pub schema_version: i32,
    #[allow(dead_code)]
    pub cbor_bytes: Vec<u8>,
    pub functions_json: String,
    #[allow(dead_code)]
    pub created_at: DateTime<Utc>,
    #[allow(dead_code)]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct FunctionDocRow {
    pub name: String,
    pub doc: String,
}

impl MetadataRow {
    pub fn tags(&self) -> Vec<String> {
        serde_json::from_str(&self.tags).unwrap_or_default()
    }

    pub fn functions(&self) -> Vec<FunctionDocRow> {
        serde_json::from_str(&self.functions_json).unwrap_or_default()
    }
}

pub struct NewMetadata {
    pub template_address: PublishedTemplateAddress,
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
    pub extra: serde_json::Value,
    pub schema_version: i32,
    pub cbor_bytes: Vec<u8>,
    pub functions: Vec<FunctionDocRow>,
}

#[derive(Debug)]
pub enum SignedMetadataUpsertError {
    NameImmutable { existing: String, incoming: String },
    StaleSequence { incoming: i64, last_accepted: i64 },
    Database(sqlx::Error),
}

impl From<sqlx::Error> for SignedMetadataUpsertError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err)
    }
}

#[derive(Debug)]
pub enum OnChainMetadataUpsertError {
    SupersededBySignedUpdate { last_sequence: i64 },
    Database(sqlx::Error),
}

impl From<sqlx::Error> for OnChainMetadataUpsertError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err)
    }
}

async fn upsert_metadata_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    m: &NewMetadata,
) -> Result<(), sqlx::Error> {
    let tags_json = serde_json::to_string(&m.tags).unwrap_or_else(|_| "[]".to_string());
    let functions_json = serde_json::to_string(&m.functions).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        r#"
        INSERT INTO template_metadata (
            template_address, name, version, description, tags, category,
            repository, documentation, homepage, license, logo_url,
            commit_hash, supersedes, extra, schema_version, cbor_bytes,
            functions_json
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT (template_address) DO UPDATE SET
            name = EXCLUDED.name,
            version = EXCLUDED.version,
            description = EXCLUDED.description,
            tags = EXCLUDED.tags,
            category = EXCLUDED.category,
            repository = EXCLUDED.repository,
            documentation = EXCLUDED.documentation,
            homepage = EXCLUDED.homepage,
            license = EXCLUDED.license,
            logo_url = EXCLUDED.logo_url,
            commit_hash = EXCLUDED.commit_hash,
            supersedes = EXCLUDED.supersedes,
            extra = EXCLUDED.extra,
            schema_version = EXCLUDED.schema_version,
            cbor_bytes = EXCLUDED.cbor_bytes,
            functions_json = EXCLUDED.functions_json,
            updated_at = datetime('now')
        "#,
    )
    .bind(canonical_addr(&m.template_address))
    .bind(&m.name)
    .bind(&m.version)
    .bind(&m.description)
    .bind(&tags_json)
    .bind(&m.category)
    .bind(&m.repository)
    .bind(&m.documentation)
    .bind(&m.homepage)
    .bind(&m.license)
    .bind(&m.logo_url)
    .bind(&m.commit_hash)
    .bind(&m.supersedes)
    .bind(&m.extra)
    .bind(m.schema_version)
    .bind(&m.cbor_bytes)
    .bind(&functions_json)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Persist metadata verified against the immutable on-chain `metadata_hash`,
/// refusing to roll back a template whose metadata has already been updated via
/// an author-signed submission (`last_sequence > 0`).
pub async fn upsert_on_chain_metadata(
    pool: &SqlitePool,
    m: &NewMetadata,
) -> Result<(), OnChainMetadataUpsertError> {
    let addr = canonical_addr(&m.template_address);
    let mut tx = pool.begin().await?;
    let existing_seq: Option<(i64,)> = sqlx::query_as(
        "SELECT last_sequence FROM template_metadata_sequences WHERE template_address = ?",
    )
    .bind(&addr)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((last_sequence,)) = existing_seq {
        if last_sequence > 0 {
            return Err(OnChainMetadataUpsertError::SupersededBySignedUpdate { last_sequence });
        }
    }

    upsert_metadata_in_tx(&mut tx, m).await?;
    tx.commit().await?;
    Ok(())
}

/// Atomically enforce `name` immutability and strictly increasing `sequence`
/// before persisting an author-signed metadata update.
pub async fn upsert_signed_metadata(
    pool: &SqlitePool,
    m: &NewMetadata,
    sequence: i64,
) -> Result<(), SignedMetadataUpsertError> {
    let addr = canonical_addr(&m.template_address);
    let mut tx = pool.begin().await?;

    let existing_name: Option<(String,)> =
        sqlx::query_as("SELECT name FROM template_metadata WHERE template_address = ?")
            .bind(&addr)
            .fetch_optional(&mut *tx)
            .await?;

    if let Some((existing,)) = existing_name {
        if m.name != existing {
            return Err(SignedMetadataUpsertError::NameImmutable {
                existing,
                incoming: m.name.clone(),
            });
        }
    }

    let seq_update = sqlx::query(
        r#"
        INSERT INTO template_metadata_sequences (template_address, last_sequence, updated_at)
        VALUES (?, ?, datetime('now'))
        ON CONFLICT (template_address) DO UPDATE SET
            last_sequence = EXCLUDED.last_sequence,
            updated_at = datetime('now')
        WHERE EXCLUDED.last_sequence > template_metadata_sequences.last_sequence
        "#,
    )
    .bind(&addr)
    .bind(sequence)
    .execute(&mut *tx)
    .await?;

    if seq_update.rows_affected() == 0 {
        let current: (i64,) = sqlx::query_as(
            "SELECT last_sequence FROM template_metadata_sequences WHERE template_address = ?",
        )
        .bind(&addr)
        .fetch_one(&mut *tx)
        .await?;
        return Err(SignedMetadataUpsertError::StaleSequence {
            incoming: sequence,
            last_accepted: current.0,
        });
    }

    upsert_metadata_in_tx(&mut tx, m).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn get_metadata(
    pool: &SqlitePool,
    addr: &PublishedTemplateAddress,
) -> Result<Option<MetadataRow>, sqlx::Error> {
    sqlx::query_as::<_, MetadataRow>("SELECT * FROM template_metadata WHERE template_address = ?")
        .bind(canonical_addr(addr))
        .fetch_optional(pool)
        .await
}

/// Returns all categories with their template counts, ordered by frequency.
pub async fn get_categories(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT category, COUNT(*) AS cnt
        FROM template_metadata
        WHERE category IS NOT NULL AND category != ''
        GROUP BY category
        ORDER BY cnt DESC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Returns the most popular tags across all templates, ordered by frequency.
pub async fn get_popular_tags(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT json_each.value AS tag, COUNT(*) AS cnt
        FROM template_metadata, json_each(template_metadata.tags)
        GROUP BY json_each.value
        ORDER BY cnt DESC
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
