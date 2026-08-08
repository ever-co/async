//! Configuration. One TOML file, env-var indirection for every secret
//! (`*_env` keys name the variable; values never live in the file), and
//! per-plugin sections passed through as raw tables so the core stays
//! ignorant of plugin specifics.

use serde::Deserialize;
use std::collections::HashMap;

use crate::charter::Charter;
use crate::error::{AsyncError, Result};
use crate::policy::ChannelPolicy;

/// Raw per-plugin config section; each plugin deserializes its own shape.
pub type PluginSection = toml::Table;

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    /// Public base URL of the API host (`https://api.async.ever.co`), used
    /// when a message needs to link back to Ever Async itself. Optional.
    #[serde(default)]
    pub public_url: Option<String>,
}

fn default_bind() -> String {
    "0.0.0.0:8100".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            public_url: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    /// One of four: "sqlite" (default), "memory", "postgres", or "orm" — the
    /// SeaORM backend, which serves SQLite, Postgres and MySQL from a single
    /// implementation with versioned migrations. An id the binary does not
    /// recognize is a startup error, not a silent fallback; so is one whose
    /// cargo feature was compiled out, with a different message.
    #[serde(default = "default_driver")]
    pub driver: String,
    /// Database file, for `driver = "sqlite"` — and for `driver = "orm"` when
    /// no `url_env` is given, which is what lets an existing install switch
    /// backends by changing one word.
    #[serde(default = "default_db_path")]
    pub path: String,
    /// Name of the environment variable holding the connection string.
    /// **Required** for `driver = "postgres"`; optional for `driver = "orm"`,
    /// where the URL scheme (`sqlite:` / `postgres:` / `mysql:`) picks the
    /// database. A libpq URL carries a password, so — like every other
    /// credential here — the value lives only in the environment and the file
    /// names the variable.
    #[serde(default)]
    pub url_env: Option<String>,
    /// Connections in the pool, for the `postgres` and `orm` drivers. Absent
    /// leaves the backend's own default in place.
    #[serde(default)]
    pub pool_size: Option<i64>,
}

fn default_driver() -> String {
    "sqlite".to_string()
}

fn default_db_path() -> String {
    "everasync.db".to_string()
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            driver: default_driver(),
            path: default_db_path(),
            url_env: None,
            pool_size: None,
        }
    }
}

/// LLM wiring: which provider answers, and who covers for it.
///
/// ```toml
/// [llm]
/// provider = "openrouter"       # primary
/// fallback = ["ollama"]         # tried in order when the primary errors
///
/// [llm.providers.openrouter]
/// api_key_env = "OPENROUTER_API_KEY"
/// model = "anthropic/claude-sonnet-5"
///
/// [llm.providers.ollama]
/// model = "llama3.1:8b"
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LlmConfig {
    /// Registry id of the primary provider. `None` disables the LLM layer
    /// entirely — heuristics still run, so the product still works.
    #[serde(default)]
    pub provider: Option<String>,
    /// Providers tried, in order, when the primary returns an error.
    #[serde(default)]
    pub fallback: Vec<String>,
    /// `[llm.providers.<id>]` sections, one per configured provider.
    #[serde(default)]
    pub providers: HashMap<String, PluginSection>,
}

impl LlmConfig {
    /// Primary first, then fallbacks — the order the router tries them in.
    pub fn chain(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(p) = &self.provider {
            out.push(p.clone());
        }
        for f in &self.fallback {
            if !out.contains(f) {
                out.push(f.clone());
            }
        }
        out
    }
}

fn default_digest_interval_hours() -> u64 {
    168
}

fn default_digest_days() -> i64 {
    7
}

/// Scheduled digest delivery — the loop that proves the product's value to
/// whoever pays for it.
#[derive(Debug, Clone, Deserialize)]
pub struct DigestConfig {
    #[serde(default)]
    pub enabled: bool,
    /// How often to send (default weekly).
    #[serde(default = "default_digest_interval_hours")]
    pub interval_hours: u64,
    /// Reporting window in days.
    #[serde(default = "default_digest_days")]
    pub days: i64,
    /// Channel plugin used for direct messages ("slack").
    #[serde(default)]
    pub channel: Option<String>,
    /// Platform user ids that receive the digest as a DM.
    #[serde(default)]
    pub recipients: Vec<String>,
    /// Also hand the digest to every configured notify provider (Novu, ...).
    #[serde(default)]
    pub notify: bool,
}

impl Default for DigestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_hours: default_digest_interval_hours(),
            days: default_digest_days(),
            channel: None,
            recipients: Vec::new(),
            notify: false,
        }
    }
}

/// `[auth]` — optional authentication for the dashboard and REST API.
///
/// Off by default: a self-hosted deployment on a private network should not
/// have to log in. Set `mode = "authenticated"` for anything reachable from
/// the internet, and name a provider.
///
/// ```toml
/// [auth]
/// mode = "authenticated"
/// provider = "token"
///
/// [auth.providers.token]
/// tokens_env = "EVERASYNC_API_TOKENS"   # "id:role:token" triples, comma-separated
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: crate::auth::AuthMode,
    /// Registry id of the auth provider plugin. Required when
    /// `mode = "authenticated"`.
    #[serde(default)]
    pub provider: Option<String>,
    /// `[auth.providers.<id>]` sections.
    #[serde(default)]
    pub providers: HashMap<String, PluginSection>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    /// Default policy applied when a conversation has no stored override.
    #[serde(default)]
    pub policy: ChannelPolicy,
    /// Team communication charter; defaults to the built-in rules. A charter
    /// saved through the dashboard overrides this at runtime.
    #[serde(default)]
    pub charter: Charter,
    /// `[llm]` — provider selection, fallback chain, per-provider sections.
    #[serde(default)]
    pub llm: LlmConfig,
    /// `[digest]` — scheduled delivery.
    #[serde(default)]
    pub digest: DigestConfig,
    /// `[auth]` — optional; defaults to `local_trusted` (no login required).
    #[serde(default)]
    pub auth: AuthConfig,
    /// `[channels.slack]`, `[channels.discord]`, ...
    #[serde(default)]
    pub channels: HashMap<String, PluginSection>,
    /// `[connectors.github]`, `[connectors.jira]`, `[connectors.gauzy]`, ...
    #[serde(default)]
    pub connectors: HashMap<String, PluginSection>,
    /// `[notify.novu]`, ...
    #[serde(default)]
    pub notify: HashMap<String, PluginSection>,
}

impl AppConfig {
    pub fn load(path: &str) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| AsyncError::Config(format!("read {path}: {e}")))?;
        Self::from_toml(&raw)
    }

    pub fn from_toml(raw: &str) -> Result<Self> {
        toml::from_str(raw).map_err(|e| AsyncError::Config(format!("parse: {e}")))
    }
}

/// Read a plain string key from a plugin section.
pub fn section_str(section: &PluginSection, key: &str) -> Option<String> {
    section
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Read a boolean key from a plugin section.
pub fn section_bool(section: &PluginSection, key: &str) -> Option<bool> {
    section.get(key).and_then(|v| v.as_bool())
}

/// Read an integer key from a plugin section.
pub fn section_int(section: &PluginSection, key: &str) -> Option<i64> {
    section.get(key).and_then(|v| v.as_integer())
}

/// Read a nested table (`[section.user_map]`) as string→string pairs.
pub fn section_map(section: &PluginSection, key: &str) -> HashMap<String, String> {
    section
        .get(key)
        .and_then(|v| v.as_table())
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve a secret: the section stores `<key>_env = "VAR_NAME"` and the
/// secret itself lives only in the environment. Never log the value.
pub fn section_secret(section: &PluginSection, key: &str) -> Result<String> {
    let env_key = format!("{key}_env");
    let var = section_str(section, &env_key)
        .ok_or_else(|| AsyncError::Config(format!("missing `{env_key}` in plugin section")))?;
    std::env::var(&var)
        .map_err(|_| AsyncError::Config(format!("environment variable `{var}` is not set")))
}

/// Like [`section_secret`] but tolerant: `Ok(None)` when the `<key>_env` key
/// is absent. Used by providers that can run without credentials (Ollama).
pub fn section_secret_opt(section: &PluginSection, key: &str) -> Result<Option<String>> {
    let env_key = format!("{key}_env");
    match section_str(section, &env_key) {
        None => Ok(None),
        Some(var) => std::env::var(&var)
            .map(Some)
            .map_err(|_| AsyncError::Config(format!("environment variable `{var}` is not set"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_chain_is_primary_then_fallbacks_deduped() {
        let cfg: AppConfig = toml::from_str(
            r#"
            [llm]
            provider = "openrouter"
            fallback = ["ollama", "openrouter", "openai"]

            [llm.providers.openrouter]
            model = "anthropic/claude-sonnet-5"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.llm.chain(), vec!["openrouter", "ollama", "openai"]);
        assert!(cfg.llm.providers.contains_key("openrouter"));
    }

    #[test]
    fn empty_config_is_all_defaults() {
        let cfg = AppConfig::from_toml("").unwrap();
        assert_eq!(cfg.server.bind, "0.0.0.0:8100");
        assert!(cfg.llm.chain().is_empty());
        assert!(!cfg.digest.enabled);
        assert!(cfg.policy.unfurl_links);
    }

    #[test]
    fn storage_defaults_to_sqlite_and_reads_the_postgres_keys() {
        let cfg = AppConfig::from_toml("").unwrap();
        assert_eq!(cfg.storage.driver, "sqlite");
        assert_eq!(cfg.storage.path, "everasync.db");
        assert!(cfg.storage.url_env.is_none());

        let cfg = AppConfig::from_toml(
            r#"
            [storage]
            driver = "postgres"
            url_env = "EVERASYNC_DATABASE_URL"
            pool_size = 32
            "#,
        )
        .unwrap();
        assert_eq!(cfg.storage.driver, "postgres");
        // The connection string itself is never a config value.
        assert_eq!(
            cfg.storage.url_env.as_deref(),
            Some("EVERASYNC_DATABASE_URL")
        );
        assert_eq!(cfg.storage.pool_size, Some(32));
    }

    #[test]
    fn section_map_reads_nested_tables() {
        let section: PluginSection = toml::from_str("[user_map]\nU1 = \"octo\"\n").unwrap();
        let map = section_map(&section, "user_map");
        assert_eq!(map.get("U1").map(String::as_str), Some("octo"));
    }
}
