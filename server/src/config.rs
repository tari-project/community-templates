use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
#[clap(rename_all = "lower")]
pub enum Network {
    #[default]
    Esmeralda,
    #[serde(alias = "local-net")]
    LocalNet,
}

impl Network {
    pub fn default_indexer_url(self) -> &'static str {
        match self {
            Network::Esmeralda => "https://ootle-indexer-a.tari.com/",
            Network::LocalNet => "http://localhost:12500",
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "ootle-community-templates",
    about = "Ootle Community Templates Server"
)]
pub struct Cli {
    /// Path to the TOML configuration file
    #[arg(short, long, default_value = "config.toml")]
    pub config: PathBuf,

    /// Create a default config file at the config path if it doesn't exist, then exit
    #[arg(long)]
    pub create_config: bool,

    /// Override the server port
    #[arg(long)]
    pub port: Option<u16>,

    /// Override the database URL
    #[arg(long)]
    pub database_url: Option<String>,

    /// Override the indexer URL
    #[arg(long)]
    pub indexer_url: Option<String>,

    /// Network to use for default indexer URL
    #[arg(long, value_enum)]
    pub network: Option<Network>,

    /// URL base path for all routes, e.g. /ootle/community-templates (overrides BASE_PATH env var and config)
    #[arg(long)]
    pub base_path: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub network: Network,
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub indexer: IndexerConfig,
    #[serde(default)]
    pub admin: AdminConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// JWT secret for admin auth. If not set, a random secret is generated on each startup
    /// (all existing JWTs are invalidated on restart).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwt_secret: Option<String>,
    /// URL base path prefix for all routes and static assets, e.g. `/ootle/community-templates`.
    /// Defaults to `/` (no prefix). Can be overridden by the BASE_PATH env var or --base-path flag.
    #[serde(
        default = "default_base_path",
        skip_serializing_if = "is_default_base_path"
    )]
    pub base_path: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DatabaseConfig {
    #[serde(default = "default_database_url")]
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct IndexerConfig {
    /// Indexer REST API URL. If not set, uses the default for the configured network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default = "default_sync_interval")]
    pub sync_interval_secs: u64,
}

const MIN_JWT_SECRET_BYTES: usize = 32;
const MIN_JWT_SECRET_UNIQUE_BYTES: usize = 8;
const MIN_ADMIN_PASSWORD_LEN: usize = 8;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AdminConfig {
    #[serde(default = "default_admin_username")]
    pub initial_username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_password: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_address: default_bind_address(),
            port: default_port(),
            jwt_secret: None,
            base_path: default_base_path(),
        }
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: default_database_url(),
        }
    }
}

impl Default for IndexerConfig {
    fn default() -> Self {
        Self {
            url: None,
            sync_interval_secs: default_sync_interval(),
        }
    }
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            initial_username: default_admin_username(),
            initial_password: None,
        }
    }
}

impl Config {
    pub fn load(cli: &Cli) -> Result<Self, ConfigError> {
        let mut config: Config = if cli.config.exists() {
            let contents =
                std::fs::read_to_string(&cli.config).map_err(|e| ConfigError::ReadFile {
                    path: cli.config.clone(),
                    source: e,
                })?;
            toml::from_str(&contents).map_err(ConfigError::Parse)?
        } else {
            tracing::info!(
                "No config file found at {}, using defaults",
                cli.config.display()
            );
            Config::default()
        };

        // Apply CLI overrides
        if let Some(network) = cli.network {
            config.network = network;
        }
        if let Some(port) = cli.port {
            config.server.port = port;
        }
        if let Some(ref url) = cli.database_url {
            config.database.url = url.clone();
        }
        if let Some(ref url) = cli.indexer_url {
            config.indexer.url = Some(url.clone());
        }

        // Base path: CLI flag > BASE_PATH env var > config file > default "/"
        if let Some(ref path) = cli.base_path {
            config.server.base_path = normalize_base_path(path);
        } else if is_default_base_path(&config.server.base_path) {
            if let Ok(path) = std::env::var("BASE_PATH") {
                config.server.base_path = normalize_base_path(&path);
            }
        }

        config.validate()?;

        Ok(config)
    }

    /// Validate security-sensitive configuration values before startup.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.admin.initial_username.trim().is_empty() {
            return Err(ConfigError::InvalidAdminConfig(
                "admin.initial_username must not be empty".to_string(),
            ));
        }

        if let Some(ref pw) = self.admin.initial_password {
            validate_admin_password_value(pw)?;
        }

        let _ = self.resolve_jwt_secret()?;
        Ok(())
    }

    /// Resolve the initial admin password for first-boot seeding.
    /// Returns `(password, generated_randomly)`.
    pub fn resolve_initial_admin_password(&self) -> Result<(String, bool), ConfigError> {
        match &self.admin.initial_password {
            Some(pw) => {
                validate_admin_password_value(pw)?;
                Ok((pw.clone(), false))
            }
            None => Ok((generate_random_password(), true)),
        }
    }

    /// Returns the effective indexer URL, falling back to the network default.
    pub fn indexer_url(&self) -> &str {
        self.indexer
            .url
            .as_deref()
            .unwrap_or_else(|| self.network.default_indexer_url())
    }

    /// Validates and resolves the effective JWT secret bytes.
    /// Hex-encoded secrets are decoded into raw key bytes; if omitted, 32 CSPRNG bytes are generated.
    pub fn resolve_jwt_secret(&self) -> Result<Vec<u8>, ConfigError> {
        match &self.server.jwt_secret {
            Some(s) => decode_and_validate_jwt_secret(s),
            None => Ok(generate_random_secret()),
        }
    }

    /// Write the default config to the given path. Returns an error if the file already exists.
    pub fn write_default(path: &std::path::Path) -> Result<(), ConfigError> {
        if path.exists() {
            return Err(ConfigError::AlreadyExists(path.to_path_buf()));
        }

        let config = Config::default();
        let contents = toml::to_string_pretty(&config).map_err(ConfigError::Serialize)?;

        // Prepend a comment header
        let output = format!(
            "# Ootle Community Templates Server Configuration\n\
             # Generated with --create-config\n\n\
             # Network determines the default indexer URL.\n\
             # Options: \"esmeralda\" (testnet, default), \"localnet\"\n\n\
             {contents}\n\
             # [server]\n\
             # Generate a 32-byte secret with: openssl rand -hex 32\n\
             # jwt_secret = \"<64-char-hex-from-openssl-rand-hex-32>\"\n\n\
             # [admin]\n\
             # initial_password = \"replace-with-a-strong-unique-password\"  # omit to generate random on first boot\n\n\
             # [indexer]\n\
             # url = \"https://custom-indexer.example.com/\"  # omit to use the network default\n"
        );

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ConfigError::WriteFile {
                path: path.to_path_buf(),
                source: e,
            })?;
        }

        std::fs::write(path, output).map_err(|e| ConfigError::WriteFile {
            path: path.to_path_buf(),
            source: e,
        })?;

        Ok(())
    }
}

fn generate_random_secret() -> Vec<u8> {
    use rand::Rng;
    let mut bytes = vec![0u8; 32];
    rand::rng().fill(&mut bytes[..]);
    bytes
}

fn generate_random_password() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes[..]);
    hex::encode(bytes)
}

pub fn validate_admin_password_value(pw: &str) -> Result<(), ConfigError> {
    let trimmed = pw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidAdminConfig(
            "admin.initial_password must not be empty".to_string(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("change-me") {
        return Err(ConfigError::InvalidAdminConfig(
            "admin.initial_password must not use the insecure default 'change-me'".to_string(),
        ));
    }
    if pw.len() < MIN_ADMIN_PASSWORD_LEN {
        return Err(ConfigError::InvalidAdminConfig(format!(
            "admin.initial_password must be at least {MIN_ADMIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

fn decode_and_validate_jwt_secret(raw: &str) -> Result<Vec<u8>, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("set-for-persistent-sessions")
        || trimmed.eq_ignore_ascii_case("change-me")
    {
        return Err(ConfigError::WeakJwtSecret(
            "server.jwt_secret must not use an example placeholder".to_string(),
        ));
    }

    let key_bytes = if !trimmed.is_empty()
        && trimmed.len().is_multiple_of(2)
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        hex::decode(trimmed).expect("validated even-length hex")
    } else {
        trimmed.as_bytes().to_vec()
    };

    if key_bytes.len() < MIN_JWT_SECRET_BYTES {
        return Err(ConfigError::WeakJwtSecret(format!(
            "server.jwt_secret must decode to at least {MIN_JWT_SECRET_BYTES} bytes (got {} bytes; e.g. `openssl rand -hex 32`)",
            key_bytes.len()
        )));
    }

    let mut seen = [false; 256];
    let mut unique_bytes = 0usize;
    for &b in &key_bytes {
        let idx = usize::from(b);
        if !seen[idx] {
            seen[idx] = true;
            unique_bytes += 1;
        }
    }
    if unique_bytes < MIN_JWT_SECRET_UNIQUE_BYTES {
        return Err(ConfigError::WeakJwtSecret(format!(
            "server.jwt_secret has insufficient entropy (requires at least {MIN_JWT_SECRET_UNIQUE_BYTES} distinct byte values)"
        )));
    }

    Ok(key_bytes)
}

fn default_bind_address() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    3000
}

fn default_database_url() -> String {
    "sqlite://data/community_templates.db".to_string()
}

fn default_sync_interval() -> u64 {
    60
}

fn default_admin_username() -> String {
    "admin".to_string()
}

fn default_base_path() -> String {
    "/".to_string()
}

fn is_default_base_path(s: &str) -> bool {
    s == "/"
}

/// Normalise a base path: ensure it starts with `/` and has no trailing slash.
/// `""` and `"/"` both map to `"/"` (root, no prefix).
pub fn normalize_base_path(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() || s == "/" {
        return "/".to_string();
    }
    let s = if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{s}")
    };
    s.trim_end_matches('/').to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("Config file already exists: {0}")]
    AlreadyExists(PathBuf),
    #[error("Failed to write config file {path}: {source}")]
    WriteFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("Failed to parse config: {0}")]
    Parse(toml::de::Error),
    #[error("Failed to serialize config: {0}")]
    Serialize(toml::ser::Error),
    #[error("Invalid admin configuration: {0}")]
    InvalidAdminConfig(String),
    #[error("Insecure JWT secret: {0}")]
    WeakJwtSecret(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_does_not_ship_hardcoded_default_password() {
        let example = include_str!("../../config.example.toml");
        assert!(
            !example.lines().any(|line| {
                let trimmed = line.trim();
                !trimmed.starts_with('#') && trimmed.contains("change-me")
            }),
            "config.example.toml ships active default password 'change-me'"
        );

        let parsed: Config = toml::from_str(example).expect("example config must parse");
        assert!(parsed.admin.initial_password.is_none());
        parsed.validate().expect("example config must validate");
    }

    #[test]
    fn rejects_change_me_and_short_initial_passwords_and_generates_random_when_omitted() {
        let mut cfg = Config::default();
        let (generated_pw, was_generated) = cfg
            .resolve_initial_admin_password()
            .expect("omitted password generates random");
        assert!(was_generated);
        assert_eq!(generated_pw.len(), 32);

        cfg.admin.initial_password = Some("change-me".to_string());
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidAdminConfig(_))
        ));

        cfg.admin.initial_password = Some("short".to_string());
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidAdminConfig(_))
        ));

        cfg.admin.initial_password = Some("ValidUniquePass#2026".to_string());
        cfg.validate().expect("strong admin password accepted");
    }

    #[test]
    fn enforces_jwt_secret_minimum_length_hex_decoding_and_entropy() {
        let mut cfg = Config::default();
        assert_eq!(cfg.resolve_jwt_secret().expect("random secret").len(), 32);

        // Short string (< 32 bytes)
        cfg.server.jwt_secret = Some("too-short-secret".to_string());
        assert!(matches!(cfg.validate(), Err(ConfigError::WeakJwtSecret(_))));

        // Example placeholder
        cfg.server.jwt_secret = Some("set-for-persistent-sessions".to_string());
        assert!(matches!(cfg.validate(), Err(ConfigError::WeakJwtSecret(_))));

        // Short hex (< 32 decoded bytes even if >= 32 chars, e.g. 40 hex chars = 20 bytes)
        cfg.server.jwt_secret = Some(hex::encode((0u8..20).collect::<Vec<_>>()));
        assert!(matches!(cfg.validate(), Err(ConfigError::WeakJwtSecret(_))));

        // 32+ bytes but zero entropy (all identical bytes)
        cfg.server.jwt_secret = Some("00".repeat(32));
        assert!(matches!(cfg.validate(), Err(ConfigError::WeakJwtSecret(_))));
        cfg.server.jwt_secret = Some("a".repeat(40));
        assert!(matches!(cfg.validate(), Err(ConfigError::WeakJwtSecret(_))));

        // Valid 64-char hex (32 decoded distinct bytes)
        cfg.server.jwt_secret = Some(hex::encode((0u8..32).collect::<Vec<_>>()));
        let decoded = cfg.resolve_jwt_secret().expect("valid 32-byte hex secret");
        assert_eq!(decoded.len(), 32);
    }
}
