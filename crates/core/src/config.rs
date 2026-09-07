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

/// Default staleness cutoff for a nudge restored at boot: 15 minutes.
///
/// The number is a judgement about *usefulness*, not about storage. A nudge is
/// worth sending while the conversation it is about is still live — the author
/// can still edit the message, and the people waiting on it are still waiting.
/// Once that moment has passed the same nudge is a correction about ancient
/// history, which is exactly the "annoying bot" this product exists not to be.
///
/// 15 minutes is six times the default `nudge_delay_secs` (150s) and comfortably
/// longer than any ordinary restart — a rolling deploy is seconds, a node drain
/// or an image pull a couple of minutes — so a normal restart delivers
/// everything it was holding. It is far shorter than an outage, a weekend, or a
/// pod that sat unschedulable overnight, so the first boot after one of those
/// cannot dump hours of backlog into a channel at once.
fn default_max_overdue_secs() -> u64 {
    900
}

/// `[nudges]` — how a nudge that came due while the process was down is treated
/// when the schedule is restored at boot.
///
/// Everything else about a nudge is per-conversation policy ([`ChannelPolicy`]).
/// This is deliberately not: it is a property of *this process's restart*, and
/// it is applied once at startup, before any conversation is known.
#[derive(Debug, Clone, Deserialize)]
pub struct NudgeConfig {
    /// How far past its due time a restored nudge may be and still be
    /// delivered. Anything more overdue than this is dropped at boot — the row
    /// is consumed through the same claim a delivery takes, so it goes exactly
    /// once fleet-wide and `ever_async_nudges_stale_dropped_total` moves once.
    ///
    /// `0` delivers nothing that came due while the process was down; a very
    /// large value restores the old behaviour of firing every overdue nudge
    /// immediately on boot.
    #[serde(default = "default_max_overdue_secs")]
    pub max_overdue_secs: u64,
}

impl Default for NudgeConfig {
    fn default() -> Self {
        Self {
            max_overdue_secs: default_max_overdue_secs(),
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
    /// Optional environment variable holding `id:role:secret` static tokens
    /// for Bearer GET/HEAD `/metrics` only. Requires authenticated mode and
    /// never grants tenant API access. Roles in this list do not expand access.
    #[serde(default)]
    pub metrics_tokens_env: Option<String>,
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
    /// `[nudges]` — restore-on-boot behaviour for nudges that fell due while
    /// this process was not running.
    #[serde(default)]
    pub nudges: NudgeConfig,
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

    /// A config with no `[nudges]` block — every config written before this key
    /// existed — gets the staleness guard anyway. Defaulting it to "off" would
    /// mean the guard only protects operators who read the changelog.
    #[test]
    fn the_staleness_cutoff_defaults_without_a_nudges_section() {
        let cfg = AppConfig::from_toml("").unwrap();
        assert_eq!(cfg.nudges.max_overdue_secs, 900);

        let cfg = AppConfig::from_toml(
            r#"
            [nudges]
            max_overdue_secs = 60
            "#,
        )
        .unwrap();
        assert_eq!(cfg.nudges.max_overdue_secs, 60);

        // A present-but-empty section is still a complete configuration.
        let cfg = AppConfig::from_toml("[nudges]\n").unwrap();
        assert_eq!(cfg.nudges.max_overdue_secs, 900);
    }

    #[test]
    fn section_map_reads_nested_tables() {
        let section: PluginSection = toml::from_str("[user_map]\nU1 = \"octo\"\n").unwrap();
        let map = section_map(&section, "user_map");
        assert_eq!(map.get("U1").map(String::as_str), Some("octo"));
    }
}
