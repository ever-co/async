//! Config → live plugin set. The one place plugins meet the core; shared by
//! `serve` and `doctor`.
//!
//! Rules: a section that is absent silently disables its plugin (the feature
//! may be compiled in but stays unregistered); a section that is present but
//! rejected by `from_config` is a hard startup error. The LLM layer is the
//! exception in one direction only — naming a provider in `[llm]` without
//! giving it a `[llm.providers.<id>]` section is an error, because the
//! operator asked for something the binary cannot deliver.

use anyhow::{anyhow, Context};
use std::sync::Arc;

use ever_async_core::{
    AppConfig, LlmProvider, LlmRouter, MemoryStorage, Pipeline, PluginInfo, PluginRegistry,
    PluginSection, SqliteStorage, Storage,
};

/// The result of one assembly pass.
pub struct Assembled {
    pub pipeline: Arc<Pipeline>,
    pub registry: Arc<PluginRegistry>,
    /// One entry per provider in the LLM chain, in routing order. The router
    /// presents the chain as a single provider, so its `info()` reports only
    /// the primary — `doctor` reads the individual members here.
    pub llm_chain: Vec<PluginInfo>,
}

/// Build storage from `config.storage`, register every compiled-in plugin
/// that has a config section, and wire the pipeline.
pub fn assemble(config: &AppConfig) -> anyhow::Result<Assembled> {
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

    #[cfg(feature = "novu")]
    if let Some(section) = config.notify.get("novu") {
        let notifier =
            ever_async_notify_novu::NovuProvider::from_config(section).context("[notify.novu]")?;
        registry.register_notifier(Arc::new(notifier));
    }

    let chain = build_llm_chain(config)?;
    let llm_chain: Vec<PluginInfo> = chain.iter().map(|p| p.info()).collect();

    let pipeline = Pipeline::new(
        Arc::clone(&registry),
        storage,
        config.policy.clone(),
        config.charter.clone(),
    );

    // The router counts per-provider outcomes into the pipeline's metrics, but
    // the pipeline creates those metrics itself — so the router cannot exist
    // before it. `PluginRegistry::set_llm` takes `&self`, which makes wiring
    // the LLM in afterwards legal; the pipeline holds an `Arc` to this same
    // registry, so it observes the provider immediately.
    if !chain.is_empty() {
        let router = LlmRouter::new(chain)?.with_metrics(Arc::clone(pipeline.metrics()));
        registry.set_llm(Arc::new(router));
    }

    Ok(Assembled {
        pipeline,
        registry,
        llm_chain,
    })
}

/// Providers in routing order: `[llm] provider` first, then each `fallback`.
/// An empty chain means the LLM layer is off — heuristics still run, so the
/// product still works.
fn build_llm_chain(config: &AppConfig) -> anyhow::Result<Vec<Arc<dyn LlmProvider>>> {
    config
        .llm
        .chain()
        .into_iter()
        .map(|id| {
            let section = config.llm.providers.get(&id).ok_or_else(|| {
                anyhow!("[llm] names provider `{id}` but there is no [llm.providers.{id}] section")
            })?;
            build_llm_provider(&id, section)
        })
        .collect()
}

/// Construct the provider registered under `id`. An id this binary does not
/// recognize — misspelled, or a feature that was compiled out — is a hard
/// startup error rather than a silently missing provider.
fn build_llm_provider(id: &str, section: &PluginSection) -> anyhow::Result<Arc<dyn LlmProvider>> {
    // Read only by the feature-gated arms below; a binary built with no LLM
    // feature still needs the parameter to keep this signature stable.
    let _ = section;
    // Every arm is the match's own tail expression: with all LLM features
    // compiled out only the diverging `other` arm survives, and a trailing
    // `Ok(provider)` after the match would then be unreachable.
    match id {
        #[cfg(feature = "anthropic")]
        "anthropic" => Ok(Arc::new(
            ever_async_llm_anthropic::AnthropicProvider::from_config(section)
                .context("[llm.providers.anthropic]")?,
        )),
        #[cfg(feature = "openai")]
        "openai" => Ok(Arc::new(
            ever_async_llm_openai::OpenAiProvider::from_config(section)
                .context("[llm.providers.openai]")?,
        )),
        #[cfg(feature = "openrouter")]
        "openrouter" => Ok(Arc::new(
            ever_async_llm_openrouter::OpenRouterProvider::from_config(section)
                .context("[llm.providers.openrouter]")?,
        )),
        #[cfg(feature = "gemini")]
        "gemini" => Ok(Arc::new(
            ever_async_llm_gemini::GeminiProvider::from_config(section)
                .context("[llm.providers.gemini]")?,
        )),
        #[cfg(feature = "grok")]
        "grok" => Ok(Arc::new(
            ever_async_llm_grok::GrokProvider::from_config(section)
                .context("[llm.providers.grok]")?,
        )),
        #[cfg(feature = "ollama")]
        "ollama" => Ok(Arc::new(
            ever_async_llm_ollama::OllamaProvider::from_config(section)
                .context("[llm.providers.ollama]")?,
        )),
        #[cfg(feature = "compat")]
        "compat" => Ok(Arc::new(
            ever_async_llm_compat::CompatProvider::from_config(section)
                .context("[llm.providers.compat]")?,
        )),
        other => Err(anyhow!(
            "unknown llm provider `{other}` — this binary supports: {}. \
             For any other OpenAI-compatible endpoint use `compat` with an \
             `api_base` (its `id` key renames it; the section key stays `compat`).",
            supported_llm_providers()
        )),
    }
}

/// LLM provider ids compiled into this binary, for the unknown-id error.
fn supported_llm_providers() -> String {
    #[allow(unused_mut)] // Stays empty when every LLM feature is compiled out.
    let mut ids: Vec<&'static str> = Vec::new();
    #[cfg(feature = "anthropic")]
    ids.push("anthropic");
    #[cfg(feature = "openai")]
    ids.push("openai");
    #[cfg(feature = "openrouter")]
    ids.push("openrouter");
    #[cfg(feature = "gemini")]
    ids.push("gemini");
    #[cfg(feature = "grok")]
    ids.push("grok");
    #[cfg(feature = "ollama")]
    ids.push("ollama");
    #[cfg(feature = "compat")]
    ids.push("compat");

    if ids.is_empty() {
        "none — this binary was built with no llm feature enabled".to_string()
    } else {
        ids.join(", ")
    }
}
