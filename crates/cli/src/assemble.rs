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
//! credential to whoever asked for one. `[storage]` is not optional at all —
//! see [`assemble_storage`].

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
    /// Which storage backend the pipeline above is actually talking to.
    pub storage: StorageReport,
    /// The browser-SSO provider, kept CONCRETE rather than as
    /// `Arc<dyn AuthProvider>`.
    ///
    /// The registry only ever sees the type-erased trait object, but the server
    /// mounts `/auth/oauth/{provider}/start`, its callback and
    /// `/auth/switch-tenant` **only when it is handed this concrete handle**.
    /// Registering the provider without also passing it through here compiles,
    /// starts, reports `provider = "oauth"` — and then 404s every login route.
    #[cfg(feature = "auth-oauth")]
    pub sso: Option<Arc<ever_async_auth_oauth::OAuthProvider>>,
}

/// What `doctor` says on the storage row.
///
/// The pipeline hides the backend behind `dyn Storage` on purpose, so by the
/// time anything can ask, the answer is gone. Assembly is the only place that
/// knows, so it records it here.
pub struct StorageReport {
    /// The driver in use, after defaulting — never the operator's spelling of
    /// it, always the one that was built.
    pub driver: &'static str,
    /// Where the data lives. Never a credential: for Postgres this is the
    /// *name* of the environment variable, not the connection string.
    pub detail: String,
}

/// Build storage from `config.storage`, register every compiled-in plugin
/// that has a config section, and wire the pipeline.
pub async fn assemble(config: &AppConfig) -> anyhow::Result<Assembled> {
    let (storage, storage_report) = assemble_storage(config).await?;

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
    // middleware, `doctor` — reads the live provider from. The browser-SSO
    // handle comes back out of the same call so the server is handed the very
    // provider the middleware will verify against.
    let auth = assemble_auth(config, &registry)?;

    let chain = build_llm_chain(config)?;
    let llm_chain: Vec<PluginInfo> = chain.iter().map(|p| p.info()).collect();

    let connections = match std::env::var("EVERASYNC_CONNECTION_ENCRYPTION_KEY") {
        Ok(key) => {
            if !config.auth.mode.requires_authentication() || registry.auth().is_none() {
                return Err(anyhow!(
                    "tenant connections require authenticated dashboard access"
                ));
            }
            let cipher = ever_async_core::ConnectionCipher::from_base64(&key)?;
            let factory =
                Arc::new(crate::connections::TenantConnectionFactory::from_environment()?);
            Some(ever_async_core::ConnectionRuntime::new(
                Arc::clone(&storage),
                cipher,
                factory,
            ))
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            return Err(anyhow!(
                "invalid connection encryption key environment value"
            ))
        }
    };
    let pipeline = Pipeline::with_connections(
        Arc::clone(&registry),
        storage,
        config.policy.clone(),
        config.charter.clone(),
        connections,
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
        storage: storage_report,
        #[cfg(feature = "auth-oauth")]
        sso: auth.sso,
    })
}

/// Open the backend named by `[storage] driver`.
///
/// Unlike a plugin section, this one has no "absent means off" reading: the
/// pipeline cannot run without storage, so every branch either returns a live
/// backend or refuses to start. A driver id this binary does not recognize is
/// an error rather than a fallback to SQLite — silently writing a company's
/// data to the wrong backend is worse than not booting.
async fn assemble_storage(config: &AppConfig) -> anyhow::Result<(Arc<dyn Storage>, StorageReport)> {
    let driver = config.storage.driver.trim();
    match driver {
        "memory" => Ok((
            Arc::new(MemoryStorage::new()),
            StorageReport {
                driver: "memory",
                detail: "in-process — every conversation, policy and charter edit is lost on \
                         restart"
                    .to_string(),
            },
        )),

        "sqlite" => {
            let storage = SqliteStorage::open(&config.storage.path)
                .with_context(|| format!("opening sqlite database `{}`", config.storage.path))?;
            Ok((
                Arc::new(storage),
                StorageReport {
                    driver: "sqlite",
                    detail: format!("{} — one writer, so one replica", config.storage.path),
                },
            ))
        }

        #[cfg(feature = "postgres")]
        "postgres" => {
            let var = config.storage.url_env.as_deref().ok_or_else(|| {
                anyhow!(
                    "[storage] driver = \"postgres\" needs `url_env` — the name of the \
                     environment variable holding the connection string. A libpq URL carries a \
                     password, so it never lives in the config file."
                )
            })?;

            // Hand the backend its own section shape and let it resolve the
            // variable: the connection string is a secret, so it is read once,
            // inside the driver, and never passes through a log line, an error
            // or a `Debug` here.
            let mut section = PluginSection::new();
            section.insert(
                "url_env".to_string(),
                ever_async_core::toml::Value::String(var.to_string()),
            );
            if let Some(size) = config.storage.pool_size {
                section.insert(
                    "pool_size".to_string(),
                    ever_async_core::toml::Value::Integer(size),
                );
            }

            let storage = ever_async_storage_postgres::PostgresStorage::from_config(&section)
                .await
                .context("[storage] driver = \"postgres\"")?;
            Ok((
                Arc::new(storage),
                StorageReport {
                    driver: "postgres",
                    detail: format!("connection string from ${var}"),
                },
            ))
        }

        // One driver id, three databases. The URL scheme picks which — and with
        // no `url_env` at all it opens `path` as SQLite, which is what lets an
        // existing self-hosted install switch to it by changing one word. The
        // hand-written backends above stay exactly where they are: this runs
        // beside them so the swap can be tried and undone.
        #[cfg(feature = "orm")]
        "orm" => {
            let mut section = PluginSection::new();
            let detail = match config.storage.url_env.as_deref() {
                Some(var) => {
                    // The connection string is a secret, so it is read once,
                    // inside the backend, and never passes through a log line,
                    // an error or a `Debug` here.
                    section.insert(
                        "url_env".to_string(),
                        ever_async_core::toml::Value::String(var.to_string()),
                    );
                    format!("connection string from ${var} (sea-orm)")
                }
                None => {
                    section.insert(
                        "path".to_string(),
                        ever_async_core::toml::Value::String(config.storage.path.clone()),
                    );
                    format!("{} — sqlite via sea-orm", config.storage.path)
                }
            };
            if let Some(size) = config.storage.pool_size {
                section.insert(
                    "pool_size".to_string(),
                    ever_async_core::toml::Value::Integer(size),
                );
            }

            let storage = ever_async_storage_orm::OrmStorage::from_config(&section)
                .await
                .context("[storage] driver = \"orm\"")?;
            Ok((
                Arc::new(storage),
                StorageReport {
                    driver: "orm",
                    detail,
                },
            ))
        }

        // Naming a driver that was compiled out deserves a different sentence
        // from naming one that does not exist: the config is right and the
        // binary is wrong, which is fixed by a rebuild, not an edit.
        #[cfg(not(feature = "orm"))]
        "orm" => Err(anyhow!(
            "[storage] driver = \"orm\" but this binary was built without the `orm` feature — \
             rebuild it with `--features orm` (it is in the default set), or choose one of: {}.",
            supported_storage_drivers()
        )),

        #[cfg(not(feature = "postgres"))]
        "postgres" => Err(anyhow!(
            "[storage] driver = \"postgres\" but this binary was built without the `postgres` \
             feature — rebuild it with `--features postgres` (it is in the default set), or \
             choose one of: {}.",
            supported_storage_drivers()
        )),

        other => Err(anyhow!(
            "unknown [storage] driver `{other}` — this binary supports: {}.",
            supported_storage_drivers()
        )),
    }
}

/// Storage driver ids this binary can actually open, for the errors above.
fn supported_storage_drivers() -> String {
    // SQLite and memory live in the core and are always present; only Postgres
    // is feature-gated.
    #[allow(unused_mut)] // Never pushed to when both plugins are compiled out.
    let mut ids: Vec<&'static str> = vec!["memory", "sqlite"];
    #[cfg(feature = "orm")]
    ids.push("orm");
    #[cfg(feature = "postgres")]
    ids.push("postgres");
    ids.join(", ")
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
fn assemble_auth(config: &AppConfig, registry: &Arc<PluginRegistry>) -> anyhow::Result<AuthWiring> {
    let mut wiring = AuthWiring::default();
    assemble_auth_inner(config, registry, &mut wiring)?;
    Ok(wiring)
}

/// What `[auth]` wiring produced besides the registration itself.
///
/// Only browser SSO needs anything here, and it needs it for one reason: the
/// login routes and the auth middleware **must be the same object**. Sessions
/// live in a `DashMap` field on `OAuthProvider`, so a second instance built for
/// the server would mint tokens into a map the middleware never reads — a
/// sign-in that completes and then 401s every request it was supposed to
/// authorize.
#[derive(Default)]
struct AuthWiring {
    /// The concrete provider, kept alongside the type-erased registration.
    /// `Arc<OAuthProvider>` → `Arc<dyn AuthProvider>` is an unsizing coercion,
    /// so both handles address one allocation and one session store.
    #[cfg(feature = "auth-oauth")]
    sso: Option<Arc<ever_async_auth_oauth::OAuthProvider>>,
}

fn assemble_auth_inner(
    config: &AppConfig,
    registry: &Arc<PluginRegistry>,
    wiring: &mut AuthWiring,
) -> anyhow::Result<()> {
    if !config.auth.mode.requires_authentication() {
        if config.auth.metrics_tokens_env.is_some() {
            return Err(anyhow!(
                "[auth] metrics_tokens_env requires authenticated mode"
            ));
        }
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

    let provider = build_auth_provider(id, section, wiring)?;
    if let Some(name) = config.auth.metrics_tokens_env.as_deref() {
        registry.set_metrics_auth(build_metrics_auth(name)?);
    }
    tracing::info!(provider = %provider.info().id, "authentication is enforced");
    registry.set_auth(provider);
    Ok(())
}

fn build_metrics_auth(name: &str) -> anyhow::Result<Arc<dyn AuthProvider>> {
    // Reject accidental inline secrets without including their value in errors.
    if name.is_empty()
        || !name
            .bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
    {
        return Err(anyhow!(
            "[auth] metrics_tokens_env must name an environment variable"
        ));
    }
    #[cfg(feature = "auth-token")]
    {
        let raw = std::env::var(name)
            .map_err(|_| anyhow!("[auth] metrics_tokens_env variable is missing or not Unicode"))?;
        Ok(Arc::new(
            ever_async_auth_token::TokenAuthProvider::from_token_list(&raw)
                .context("[auth] metrics_tokens_env")?,
        ))
    }
    #[cfg(not(feature = "auth-token"))]
    Err(anyhow!(
        "[auth] metrics_tokens_env requires the auth-token feature"
    ))
}

/// Construct the auth provider registered under `id`, recording anything the
/// server needs a concrete handle to in `wiring`.
fn build_auth_provider(
    id: &str,
    section: &PluginSection,
    wiring: &mut AuthWiring,
) -> anyhow::Result<Arc<dyn AuthProvider>> {
    // Read only by the feature-gated arms below; the parameters keep this
    // signature stable in a binary built with no auth feature at all.
    let _ = (section, &mut *wiring);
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
        // Browser SSO. The section carries one sub-table per identity provider
        // and refuses to build if none of them is usable, so a deployment that
        // asked for SSO can never come up with no way to sign in.
        //
        // Built exactly ONCE. The same `Arc` is handed to the server as
        // `Assembled::sso` (which mounts the login routes and mints sessions)
        // and registered here type-erased (which is what the auth middleware
        // verifies against). Two instances would be two session stores.
        #[cfg(feature = "auth-oauth")]
        "oauth" => {
            let provider = Arc::new(
                ever_async_auth_oauth::OAuthProvider::from_config(section)
                    .context("[auth.providers.oauth]")?,
            );
            wiring.sso = Some(Arc::clone(&provider));
            Ok(provider)
        }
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
    #[cfg(feature = "auth-oauth")]
    ids.push("oauth");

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
    #[cfg(feature = "auth-oauth")]
    use ever_async_core::{Credential, Principal, Role};

    #[cfg(feature = "auth-token")]
    #[test]
    fn configured_metrics_tokens_fail_startup_when_the_secret_is_missing() {
        std::env::set_var(
            "EVERASYNC_TEST_METRICS_PRIMARY",
            "primary:viewer:primary-secret",
        );
        std::env::remove_var("EVERASYNC_TEST_METRICS_MISSING");
        let config: AppConfig = ever_async_core::toml::from_str(
            r#"
            [auth]
            mode = "authenticated"
            provider = "token"
            metrics_tokens_env = "EVERASYNC_TEST_METRICS_MISSING"
            [auth.providers.token]
            tokens_env = "EVERASYNC_TEST_METRICS_PRIMARY"
            "#,
        )
        .expect("valid config");
        let registry = Arc::new(PluginRegistry::new());
        assert!(
            assemble_auth(&config, &registry).is_err(),
            "an explicitly configured metrics credential must not be silently ignored"
        );
    }

    #[test]
    fn metrics_tokens_cannot_be_configured_in_local_trusted_mode() {
        let config: AppConfig = ever_async_core::toml::from_str(
            r#"
            [auth]
            mode = "local_trusted"
            metrics_tokens_env = "EVERASYNC_TEST_UNUSED_METRICS"
            "#,
        )
        .expect("valid config");
        assert!(
            assemble_auth(&config, &Arc::new(PluginRegistry::new())).is_err(),
            "a metrics credential must not imply protection in trusted mode"
        );
    }

    #[cfg(feature = "auth-token")]
    #[test]
    fn metrics_token_configuration_errors_do_not_disclose_secret_values() {
        const VAR: &str = "EVERASYNC_TEST_METRICS_MALFORMED";
        for raw in [
            "",
            "bare-secret-do-not-disclose",
            "scraper:invalid-role-secret:secret",
        ] {
            std::env::set_var(VAR, raw);
            let err = build_metrics_auth(VAR)
                .err()
                .expect("malformed list must fail");
            let detail = format!("{err:#}");
            if !raw.is_empty() {
                assert!(!detail.contains(raw));
            }
            assert!(!detail.contains("invalid-role-secret"));
        }
        let err = build_metrics_auth("scraper:viewer:inline-secret")
            .err()
            .expect("inline secret is not an environment variable");
        assert!(!format!("{err:#}").contains("inline-secret"));
        std::env::remove_var(VAR);
    }

    #[cfg(all(feature = "auth-token", feature = "auth-oauth"))]
    #[tokio::test]
    async fn metrics_tokens_are_explicitly_separate_from_oauth_and_reload_revokes() {
        const VAR: &str = "EVERASYNC_TEST_CLI_METRICS_OAUTH";
        const SECRET: &str = "EVERASYNC_TEST_CLI_METRICS_OAUTH_CLIENT";
        std::env::set_var(VAR, "scraper:viewer:old-metrics-secret");
        std::env::set_var(SECRET, "fake-client-secret");
        let config = config(&format!(
            r#"
            [auth]
            mode = "authenticated"
            provider = "oauth"
            metrics_tokens_env = "{VAR}"
            [auth.providers.oauth]
            base_url = "https://async.example.test"
            [auth.providers.oauth.google]
            client_id = "fake-client"
            client_secret_env = "{SECRET}"
        "#
        ));
        let registry = Arc::new(PluginRegistry::new());
        let wiring =
            assemble_auth(&config, &registry).expect("OAuth and metrics configure together");
        let credential = Credential::Bearer("old-metrics-secret".into());
        assert!(registry
            .auth()
            .unwrap()
            .authenticate(&credential)
            .await
            .is_err());
        assert!(registry
            .metrics_auth()
            .unwrap()
            .authenticate(&credential)
            .await
            .is_ok());
        let session = wiring.sso.unwrap().mint_session(Principal::in_tenant(
            "alice",
            "acme",
            vec![Role::Viewer],
        ));
        assert!(registry
            .auth()
            .unwrap()
            .authenticate(&Credential::Bearer(session.token))
            .await
            .is_ok());
        std::env::set_var(VAR, "scraper:viewer:new-metrics-secret");
        let restarted = Arc::new(PluginRegistry::new());
        assemble_auth(&config, &restarted).expect("rotated config reloads");
        let metrics = restarted.metrics_auth().unwrap();
        assert!(metrics.authenticate(&credential).await.is_err());
        assert!(metrics
            .authenticate(&Credential::Bearer("new-metrics-secret".into()))
            .await
            .is_ok());
        let mut no_opt_in = config;
        no_opt_in.auth.metrics_tokens_env = None;
        let without_metrics = Arc::new(PluginRegistry::new());
        assemble_auth(&no_opt_in, &without_metrics).unwrap();
        assert!(without_metrics.metrics_auth().is_none());
        std::env::remove_var(VAR);
        std::env::remove_var(SECRET);
    }

    #[cfg(not(feature = "auth-token"))]
    #[test]
    fn metrics_tokens_require_the_compiled_verifier() {
        assert!(build_metrics_auth("EVERASYNC_TEST_UNUSED_METRICS").is_err());
    }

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

    /// Parse a config, or fail the test — every literal below is written here.
    fn config(raw: &str) -> AppConfig {
        AppConfig::from_toml(raw).expect("config should parse")
    }

    /// The message from an assembly that must not succeed.
    ///
    /// `expect_err` is unavailable: the `Ok` side carries a `dyn Storage`,
    /// which has no `Debug` — deliberately, since a backend holds credentials.
    async fn storage_error(raw: &str) -> String {
        match assemble_storage(&config(raw)).await {
            Ok(_) => panic!("this config should not have produced a backend:\n{raw}"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[tokio::test]
    async fn the_memory_driver_needs_nothing_and_says_what_it_costs() {
        let (_, report) = assemble_storage(&config("[storage]\ndriver = \"memory\"\n"))
            .await
            .expect("memory storage should build");
        assert_eq!(report.driver, "memory");
        assert!(
            report.detail.contains("lost on restart"),
            "{}",
            report.detail
        );
    }

    /// The old behaviour was to treat anything that was not `memory` as
    /// SQLite, which turned `driver = "postgress"` into a silent local file.
    #[tokio::test]
    async fn an_unknown_driver_refuses_to_start_and_lists_the_real_ones() {
        for driver in ["postgress", "mysql", "", "SQLITE"] {
            let message = storage_error(&format!("[storage]\ndriver = \"{driver}\"\n")).await;
            assert!(message.contains("memory, sqlite"), "{message}");
        }
    }

    /// Postgres keeps its connection string in the environment, so a config
    /// that names no variable cannot connect — say so before touching a
    /// network.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn postgres_without_url_env_fails_before_it_dials_anything() {
        let message = storage_error("[storage]\ndriver = \"postgres\"\n").await;
        assert!(message.contains("url_env"), "{message}");
    }

    /// With the feature compiled out the config is right and the binary is
    /// wrong; the error has to say which.
    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn a_compiled_out_driver_names_the_missing_feature() {
        let message = storage_error("[storage]\ndriver = \"postgres\"\n").await;
        assert!(message.contains("`postgres` feature"), "{message}");
    }

    /// **The switch has to be one word.** An existing self-hosted install sets
    /// `driver = "orm"` and keeps its `path`; nothing else in the file changes,
    /// and the same `everasync.db` is opened and migrated in place.
    #[cfg(feature = "orm")]
    #[tokio::test]
    async fn the_orm_driver_opens_the_same_sqlite_path_with_no_other_config() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ever-async-cli-orm-{}.db",
            std::process::id() as u64 * 7 + 1
        ));
        let path = path.to_string_lossy().replace('\\', "/");

        let (_storage, report) = assemble_storage(&config(&format!(
            "[storage]\ndriver = \"orm\"\npath = \"{path}\"\n"
        )))
        .await
        .expect("the orm driver should open a sqlite file from `path` alone");
        assert_eq!(report.driver, "orm");
        assert!(report.detail.contains("sqlite"), "{}", report.detail);

        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{path}{suffix}"));
        }
    }

    /// A Postgres or MySQL URL is a secret, so `doctor` reports the *name* of
    /// the variable holding it and never the string itself.
    #[cfg(feature = "orm")]
    #[tokio::test]
    async fn the_orm_driver_never_reports_the_connection_string() {
        const VAR: &str = "EVERASYNC_TEST_ORM_URL";
        std::env::set_var(VAR, "postgresql://everasync:hunter2@127.0.0.1:1/everasync");

        // Nothing is listening, so this cannot succeed — what matters is that
        // the failure names the variable and not its value.
        let message = storage_error(&format!(
            "[storage]\ndriver = \"orm\"\nurl_env = \"{VAR}\"\n"
        ))
        .await;
        assert!(
            !message.contains("hunter2"),
            "the password leaked: {message}"
        );

        std::env::remove_var(VAR);
    }

    /// Every id the unknown-driver error advertises must be one this binary can
    /// actually open.
    #[tokio::test]
    async fn the_orm_driver_is_advertised_only_when_it_was_built_in() {
        let advertised = supported_storage_drivers();
        assert_eq!(advertised.contains("orm"), cfg!(feature = "orm"));
        assert!(advertised.contains("memory"));
        assert!(advertised.contains("sqlite"));
    }

    /// `[auth] provider = "oauth"` has to reach the crate, not 404 at startup
    /// — this is the wiring the dashboard's sign-in buttons depend on.
    #[cfg(feature = "auth-oauth")]
    #[test]
    fn the_oauth_provider_is_built_from_its_section() {
        const VAR: &str = "EVERASYNC_TEST_CLI_OAUTH_SECRET";
        std::env::set_var(VAR, "test-secret");

        let registry = Arc::new(PluginRegistry::new());
        assemble_auth(
            &config(&format!(
                r#"
                [auth]
                mode = "authenticated"
                provider = "oauth"

                [auth.providers.oauth]
                base_url = "https://async.example.com"
                allowed_domains = ["example.com"]

                [auth.providers.oauth.slack]
                client_id = "1234.5678"
                client_secret_env = "{VAR}"
                "#
            )),
            &registry,
        )
        .expect("the oauth provider should assemble");

        let provider = registry.auth().expect("oauth should be registered");
        assert_eq!(provider.info().id, "oauth");
        // Signing in is a redirect, so there is no password form to render.
        assert!(!provider.supports_login());

        std::env::remove_var(VAR);
    }

    /// The whole browser-SSO flow in one assertion: the session the **login
    /// routes** mint has to be a session the **auth middleware** accepts.
    ///
    /// The server mints from `Assembled::sso` and the middleware verifies
    /// through `registry.auth()`. Sessions live in a `DashMap` field on
    /// `OAuthProvider`, so if assembly builds one provider for each of those
    /// two paths, every sign-in completes, hands the browser a token, and then
    /// 401s every request made with it — with nothing in the log to say why.
    /// Assembly must therefore yield one provider, not two.
    #[cfg(feature = "auth-oauth")]
    #[tokio::test]
    async fn a_session_minted_by_the_sso_routes_is_accepted_by_the_middleware() {
        const VAR: &str = "EVERASYNC_TEST_CLI_SSO_ONE_INSTANCE";
        std::env::set_var(VAR, "test-secret");

        let assembled = assemble(&config(&format!(
            r#"
            [storage]
            driver = "memory"

            [auth]
            mode = "authenticated"
            provider = "oauth"

            [auth.providers.oauth]
            base_url = "https://async.example.com"
            allowed_domains = ["example.com"]

            [auth.providers.oauth.slack]
            client_id = "1234.5678"
            client_secret_env = "{VAR}"
            "#
        )))
        .await
        .expect("assembly should succeed");
        std::env::remove_var(VAR);

        let sso = assembled
            .sso
            .as_ref()
            .expect("`provider = \"oauth\"` must hand the server an SSO handle");

        // What the OAuth callback does once an identity provider has vouched
        // for someone.
        let issued = sso.mint_session(Principal {
            user_id: "alice@example.com".to_string(),
            tenant: "acme".to_string(),
            roles: vec![Role::Board],
            memberships: Vec::new(),
            workspaces: Vec::new(),
        });

        // What the auth middleware does on the browser's very next request.
        let principal = assembled
            .registry
            .auth()
            .expect("oauth should be registered")
            .authenticate(&Credential::Bearer(issued.token))
            .await
            .expect("the middleware must recognise a session the login routes just issued");

        assert_eq!(principal.user_id, "alice@example.com");
        assert_eq!(principal.tenant, "acme");
    }

    /// Every id the unknown-provider error advertises must actually build, or
    /// the message sends operators after a provider this binary cannot make.
    #[test]
    fn advertised_auth_providers_are_the_ones_that_build() {
        let advertised = supported_auth_providers();
        for id in ["token", "local", "oauth"] {
            let recognized = !matches!(
                build_auth_provider(id, &PluginSection::new(), &mut AuthWiring::default()),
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
