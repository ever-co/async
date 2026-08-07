//! Config → live plugin set. The one place plugins meet the core; shared by
//! `serve` and `doctor`.
//!
//! Rules: a section that is absent silently disables its plugin (the feature
//! may be compiled in but stays unregistered); a section that is present but
//! rejected by `from_config` is a hard startup error. Two layers are the
//! exception in one direction only — naming a provider in `[llm]` or `[auth]`
//! without giving it a matching `providers.<id>` section is an error, because
//! the operator asked for something the binary cannot deliver. For `[auth]` that
//! is not merely tidy: booting anyway would serve a writable API with no
//! credential to whoever asked for one.

use anyhow::{anyhow, Context};
use std::net::SocketAddr;
use std::sync::Arc;

use ever_async_core::{
    AppConfig, AuthProvider, LlmProvider, LlmRouter, MemoryStorage, Pipeline, PluginInfo,
    PluginRegistry, PluginSection, SqliteStorage, Storage,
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

    // Registers into `registry`, which is where everything else — the server's
    // middleware, `doctor` — reads the live provider from.
    assemble_auth(config, &registry)?;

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

/// Wire `[auth]`, or deliberately wire nothing.
///
/// In `local_trusted` mode — the default — no provider is registered, because
/// a self-hosted deployment on a private network should not have to log in.
/// The one thing that mode gets is a warning when the server is *not* bound to
/// loopback, which is exactly the shape of the incident this feature exists to
/// prevent: a writable API published to the internet with no credential.
///
/// In `authenticated` mode every step is fatal on failure. A missing provider
/// id, a missing section, a provider this binary was not built with, a section
/// the provider rejects — all refuse to boot. Serving unauthenticated because
/// the auth config was wrong is the one outcome that must be impossible.
fn assemble_auth(config: &AppConfig, registry: &Arc<PluginRegistry>) -> anyhow::Result<()> {
    if !config.auth.mode.requires_authentication() {
        if !bind_is_loopback(&config.server.bind) {
            tracing::warn!(
                bind = %config.server.bind,
                "auth is disabled (mode=local_trusted) and the server is bound to a \
                 non-loopback address — anyone who can reach this port has full control, \
                 including disabling the bot and rewriting the charter. Set [auth] mode = \
                 \"authenticated\" and name a provider, or bind to 127.0.0.1 and front it \
                 with something that authenticates."
            );
        }
        return Ok(());
    }

    let id = config.auth.provider.as_deref().ok_or_else(|| {
        anyhow!(
            "[auth] mode = \"authenticated\" but no `provider` is named — refusing to start, \
             because starting would serve a writable API with no credential. Set \
             `[auth] provider` to one of: {}.",
            supported_auth_providers()
        )
    })?;

    let section = config.auth.providers.get(id).ok_or_else(|| {
        anyhow!("[auth] names provider `{id}` but there is no [auth.providers.{id}] section")
    })?;

    let provider = build_auth_provider(id, section)?;
    tracing::info!(provider = %provider.info().id, "authentication is enforced");
    registry.set_auth(provider);
    Ok(())
}

/// Construct the auth provider registered under `id`.
fn build_auth_provider(id: &str, section: &PluginSection) -> anyhow::Result<Arc<dyn AuthProvider>> {
    // Read only by the feature-gated arms below; the parameter keeps this
    // signature stable in a binary built with no auth feature at all.
    let _ = section;
    match id {
        #[cfg(feature = "auth-token")]
        "token" => Ok(Arc::new(
            ever_async_auth_token::TokenAuthProvider::from_config(section)
                .context("[auth.providers.token]")?,
        )),
        #[cfg(feature = "auth-local")]
        "local" => Ok(Arc::new(
            ever_async_auth_local::LocalAuthProvider::from_config(section)
                .context("[auth.providers.local]")?,
        )),
        other => Err(anyhow!(
            "unknown auth provider `{other}` — this binary supports: {}",
            supported_auth_providers()
        )),
    }
}

/// Auth provider ids compiled into this binary, for the unknown-id error.
fn supported_auth_providers() -> String {
    #[allow(unused_mut)] // Stays empty when every auth feature is compiled out.
    let mut ids: Vec<&'static str> = Vec::new();
    #[cfg(feature = "auth-token")]
    ids.push("token");
    #[cfg(feature = "auth-local")]
    ids.push("local");

    if ids.is_empty() {
        "none — this binary was built with no auth feature enabled".to_string()
    } else {
        ids.join(", ")
    }
}

/// Whether `bind` only accepts connections from this host.
///
/// `0.0.0.0` and `[::]` are *not* loopback: they are the wildcard, which is
/// what the default config uses and what a container publishes. Anything this
/// cannot parse is treated as reachable — the safe direction for a check whose
/// only output is a warning.
pub fn bind_is_loopback(bind: &str) -> bool {
    if let Ok(addr) = bind.parse::<SocketAddr>() {
        return addr.ip().is_loopback();
    }
    // Not a literal socket address: the only other spelling worth honouring is
    // a `localhost:<port>` host name, which never resolves off-box.
    let host = match bind.rsplit_once(':') {
        Some((host, _port)) => host,
        None => bind,
    };
    host.eq_ignore_ascii_case("localhost")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_binds_are_recognized() {
        for bind in [
            "127.0.0.1:8100",
            "127.5.6.7:8100",
            "[::1]:8100",
            "localhost:8100",
            "LOCALHOST:8100",
        ] {
            assert!(bind_is_loopback(bind), "{bind} should be loopback");
        }
    }

    #[test]
    fn the_wildcard_and_real_addresses_are_not_loopback() {
        // 0.0.0.0 is the DEFAULT bind, and the whole reason the warning exists.
        for bind in [
            "0.0.0.0:8100",
            "[::]:8100",
            "192.168.1.20:8100",
            "async.example.com:8100",
            "nonsense",
        ] {
            assert!(!bind_is_loopback(bind), "{bind} should not be loopback");
        }
    }

    /// Every id the unknown-provider error advertises must actually build, or
    /// the message sends operators after a provider this binary cannot make.
    #[test]
    fn advertised_auth_providers_are_the_ones_that_build() {
        let advertised = supported_auth_providers();
        for id in ["token", "local"] {
            let recognized = !matches!(
                build_auth_provider(id, &PluginSection::new()),
                Err(ref e) if e.to_string().starts_with("unknown auth provider")
            );
            assert_eq!(
                advertised.contains(id),
                recognized,
                "`{id}` is advertised as `{advertised}` but that is not what it does"
            );
        }
    }
}
