//! Config → live plugin set. The one place plugins meet the core; shared by
//! `serve` and `doctor`.
//!
//! Rules: a section that is absent silently disables its plugin (the feature
//! may be compiled in but stays unregistered); a section that is present but
//! rejected by `from_config` is a hard startup error.

use anyhow::Context;
use std::sync::Arc;

use ever_async_core::{AppConfig, MemoryStorage, Pipeline, PluginRegistry, SqliteStorage, Storage};

/// Build storage from `config.storage`, register every compiled-in plugin
/// that has a config section, and wire the pipeline.
pub fn assemble(config: &AppConfig) -> anyhow::Result<(Arc<Pipeline>, Arc<PluginRegistry>)> {
    let storage: Arc<dyn Storage> = match config.storage.driver.as_str() {
        "memory" => Arc::new(MemoryStorage::new()),
        _ => Arc::new(
            SqliteStorage::open(&config.storage.path)
                .with_context(|| format!("opening sqlite database `{}`", config.storage.path))?,
        ),
    };

    let registry = Arc::new(PluginRegistry::new());

    #[cfg(feature = "slack")]
    if let Some(section) = config.channels.get("slack") {
        let channel = ever_async_channel_slack::SlackChannel::from_config(section)
            .context("[channels.slack]")?;
        registry.register_channel(Arc::new(channel));
    }

    #[cfg(feature = "discord")]
    if let Some(section) = config.channels.get("discord") {
        let channel = ever_async_channel_discord::DiscordChannel::from_config(section)
            .context("[channels.discord]")?;
        registry.register_channel(Arc::new(channel));
    }

    #[cfg(feature = "github")]
    if let Some(section) = config.connectors.get("github") {
        let connector = ever_async_connector_github::GithubConnector::from_config(section)
            .context("[connectors.github]")?;
        registry.register_connector(Arc::new(connector));
    }

    #[cfg(feature = "jira")]
    if let Some(section) = config.connectors.get("jira") {
        let connector = ever_async_connector_jira::JiraConnector::from_config(section)
            .context("[connectors.jira]")?;
        registry.register_connector(Arc::new(connector));
    }

    #[cfg(feature = "gauzy")]
    if let Some(section) = config.connectors.get("gauzy") {
        let connector = ever_async_connector_gauzy::GauzyConnector::from_config(section)
            .context("[connectors.gauzy]")?;
        registry.register_connector(Arc::new(connector));
    }

    #[cfg(feature = "anthropic")]
    if let Some(section) = &config.llm {
        if ever_async_core::section_str(section, "provider").as_deref() == Some("anthropic") {
            let llm = ever_async_llm_anthropic::AnthropicProvider::from_config(section)
                .context("[llm] (provider = \"anthropic\")")?;
            registry.set_llm(Arc::new(llm));
        }
    }

    #[cfg(feature = "novu")]
    if let Some(section) = config.notify.get("novu") {
        let notifier =
            ever_async_notify_novu::NovuProvider::from_config(section).context("[notify.novu]")?;
        registry.register_notifier(Arc::new(notifier));
    }

    let pipeline = Pipeline::new(
        Arc::clone(&registry),
        storage,
        config.policy.clone(),
        config.charter.clone(),
    );

    Ok((pipeline, registry))
}
