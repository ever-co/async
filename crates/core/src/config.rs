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
}

fn default_bind() -> String {
    "0.0.0.0:8100".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    /// "sqlite" (default) or "memory".
    #[serde(default = "default_driver")]
    pub driver: String,
    #[serde(default = "default_db_path")]
    pub path: String,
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
        }
    }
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
    /// Team communication charter; defaults to the built-in rules.
    #[serde(default)]
    pub charter: Charter,
    /// LLM provider section, e.g. `[llm]` with `provider = "anthropic"`.
    #[serde(default)]
    pub llm: Option<PluginSection>,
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

/// Resolve a secret: the section stores `<key>_env = "VAR_NAME"` and the
/// secret itself lives only in the environment. Never log the value.
pub fn section_secret(section: &PluginSection, key: &str) -> Result<String> {
    let env_key = format!("{key}_env");
    let var = section_str(section, &env_key)
        .ok_or_else(|| AsyncError::Config(format!("missing `{env_key}` in plugin section")))?;
    std::env::var(&var)
        .map_err(|_| AsyncError::Config(format!("environment variable `{var}` is not set")))
}
