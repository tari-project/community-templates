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

pub async fn upsert_metadata(pool: &SqlitePool, m: &NewMetadata) -> Result<(), sqlx::Error> {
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
    .execute(pool)
    .await?;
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
/// Excludes templates marked as blacklisted in `template_curation`.
pub async fn get_categories(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT m.category, COUNT(*) AS cnt
        FROM template_metadata m
        LEFT JOIN template_curation c ON m.template_address = c.template_address
        WHERE m.category IS NOT NULL AND m.category != ''
          AND COALESCE(c.is_blacklisted, 0) = 0
        GROUP BY m.category
        ORDER BY cnt DESC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Returns the most popular tags across all non-blacklisted templates, ordered by frequency.
pub async fn get_popular_tags(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT j.value AS tag, COUNT(*) AS cnt
        FROM template_metadata m
        LEFT JOIN template_curation c ON m.template_address = c.template_address
        CROSS JOIN json_each(m.tags) AS j
        WHERE COALESCE(c.is_blacklisted, 0) = 0
        GROUP BY j.value
        ORDER BY cnt DESC
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::templates::{set_blacklisted, upsert_template, NewTemplate};
    use sqlx::sqlite::SqlitePoolOptions;

    fn sample_addr(byte: u8) -> PublishedTemplateAddress {
        PublishedTemplateAddress::from_hash([byte; 32].into())
    }

    async fn setup_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("../migrations")
            .run(&pool)
            .await
            .expect("migrations");
        pool
    }

    #[tokio::test]
    async fn blacklisted_templates_are_excluded_from_tags_and_categories() {
        let pool = setup_pool().await;
        let visible_addr = sample_addr(0x11);
        let blocked_addr = sample_addr(0x22);

        for (addr, name) in [(visible_addr, "SwapPool"), (blocked_addr, "PhishPool")] {
            upsert_template(
                &pool,
                &NewTemplate {
                    template_address: addr,
                    template_name: name.to_string(),
                    author_public_key: "00".repeat(32),
                    binary_hash: "ab".repeat(32),
                    at_epoch: 1,
                    metadata_hash: None,
                },
            )
            .await
            .expect("upsert template");
        }

        upsert_metadata(
            &pool,
            &NewMetadata {
                template_address: visible_addr,
                name: "SwapPool".to_string(),
                version: "0.1.0".to_string(),
                description: "Constant product AMM".to_string(),
                tags: vec!["defi".to_string(), "amm".to_string()],
                category: Some("DeFi".to_string()),
                repository: None,
                documentation: None,
                homepage: None,
                license: Some("BSD-3-Clause".to_string()),
                logo_url: None,
                commit_hash: None,
                supersedes: None,
                extra: serde_json::json!({}),
                schema_version: 1,
                cbor_bytes: vec![0xa0],
                functions: vec![],
            },
        )
        .await
        .expect("upsert visible metadata");

        upsert_metadata(
            &pool,
            &NewMetadata {
                template_address: blocked_addr,
                name: "PhishPool".to_string(),
                version: "0.1.0".to_string(),
                description: "Spam metadata".to_string(),
                tags: vec!["defi".to_string(), "spam-tag".to_string()],
                category: Some("SpamCategory".to_string()),
                repository: None,
                documentation: None,
                homepage: None,
                license: None,
                logo_url: None,
                commit_hash: None,
                supersedes: None,
                extra: serde_json::json!({}),
                schema_version: 1,
                cbor_bytes: vec![0xa0],
                functions: vec![],
            },
        )
        .await
        .expect("upsert blocked metadata");

        assert!(set_blacklisted(&pool, &blocked_addr, true)
            .await
            .expect("blacklist template"));

        let categories = get_categories(&pool).await.expect("get_categories");
        assert_eq!(categories, vec![("DeFi".to_string(), 1)]);

        let tags = get_popular_tags(&pool, 10).await.expect("get_popular_tags");
        assert!(
            !tags.iter().any(|(t, _)| t == "spam-tag"),
            "blacklisted tag still served: {tags:?}"
        );
        assert_eq!(
            tags.iter().find(|(t, _)| t == "defi").map(|(_, c)| *c),
            Some(1),
            "blacklisted template inflated shared tag count: {tags:?}"
        );
    }
}
