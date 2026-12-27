//! `everasync` — the single entry point of Ever Async. The same program is also
//! built as `ever-async` and `async`; help shows the name it was started by.
//!
//! Four subcommands:
//! - `serve`  — assemble plugins from config + features, run the HTTP server.
//! - `init`   — write a fully commented `everasync.toml` starter config.
//! - `doctor` — assemble everything, then health-check channels + connectors,
//!   report the storage backend and the LLM routing chain, and say whether
//!   auth is on.
//! - `auth`   — mint the credentials `[auth]` consumes (tokens, password
//!   hashes). Offline: it never touches a server.

mod assemble;
mod auth;
mod connections;
mod init;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ever_async_core::{AppConfig, PluginKind, PluginRegistry};

#[derive(Parser)]
#[command(
    name = "everasync",
    version,
    about = "Ever Async — turns low-context pings into context-rich async messages"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP server (webhook ingress + dashboard API).
    Serve {
        /// Path to the configuration file.
        #[arg(long, default_value = "everasync.toml")]
        config: String,
    },
    /// Write a commented `everasync.toml` template into the current directory.
    Init {
        /// Overwrite an existing `everasync.toml`.
        #[arg(long)]
        force: bool,
    },
    /// Load the config, assemble every plugin, and health-check channels and
    /// connectors. Exits non-zero when any check fails.
    Doctor {
        /// Path to the configuration file.
        #[arg(long, default_value = "everasync.toml")]
        config: String,
    },
    /// Mint credentials for `[auth]`: API tokens and password hashes.
    Auth {
        #[command(subcommand)]
        command: auth::AuthCommand,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Serve { config } => serve(&config).await,
        Command::Init { force } => init::run(force),
        Command::Doctor { config } => doctor(&config).await,
        Command::Auth { command } => auth::run(command),
    }
}

async fn serve(config_path: &str) -> anyhow::Result<()> {
    // RUST_LOG wins when set; otherwise keep our own crates chatty and the
    // ecosystem at info.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,ever_async=debug"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let config =
        AppConfig::load(config_path).with_context(|| format!("loading `{config_path}`"))?;
    let assembled = assemble::assemble(&config).await?;

    let plugins: Vec<String> = assembled
        .registry
        .inventory()
        .into_iter()
        .map(|p| p.id)
        .collect();
    tracing::info!(bind = %config.server.bind, ?plugins, "starting everasync");

    // `run_with_sso` is what mounts the browser-login routes; the concrete
    // provider has to travel with the config, because the plugin registry only
    // holds the type-erased trait object and the router cannot recover it.
    //
    // Both arms restore the pending nudges and start the digest loop, because
    // both reach the same `run_with_sso`: `run` is a delegation, not a second
    // implementation. Wiring it at either call site here instead would mean a
    // build with `auth-oauth` off (or on) quietly dropping the queue.
    #[cfg(feature = "auth-oauth")]
    let result = ever_async_server::run_with_sso(
        &config.server.bind,
        assembled.pipeline,
        config.digest.clone(),
        config.auth.clone(),
        assembled.sso,
        config.nudges.clone(),
    )
    .await;

    #[cfg(not(feature = "auth-oauth"))]
    let result = ever_async_server::run(
        &config.server.bind,
        assembled.pipeline,
        config.digest.clone(),
        config.auth.clone(),
        config.nudges.clone(),
    )
    .await;

    result.context("server exited with an error")
}

/// One line of the `doctor` table.
struct Row {
    kind: &'static str,
    id: String,
    /// Shown after the id on a passing or informational row (an LLM
    /// provider's model, what an auth provider does).
    detail: String,
    verdict: Verdict,
}

/// What `doctor` has to say about one row.
enum Verdict {
    /// Probed and healthy.
    Pass,
    /// Probed and broken. Any of these makes the command exit non-zero.
    Fail(String),
    /// Not broken, but the operator needs to see it. Exactly one thing raises
    /// this today: auth disabled while the server is published beyond
    /// loopback, which is the shape of a real incident, not a style opinion.
    Warn(String),
    /// Reported, never probed — the LLM chain, because probing costs tokens.
    Info,
}

impl Row {
    /// Build a probed row from a `health()` result.
    fn probed(kind: &'static str, id: String, outcome: Result<(), String>) -> Self {
        Self {
            kind,
            id,
            detail: String::new(),
            verdict: match outcome {
                Ok(()) => Verdict::Pass,
                Err(err) => Verdict::Fail(err),
            },
        }
    }
}

async fn doctor(config_path: &str) -> anyhow::Result<()> {
    let config =
        AppConfig::load(config_path).with_context(|| format!("loading `{config_path}`"))?;
    let assembled = assemble::assemble(&config).await?;
    // A partial move: `assembled.storage` and `assembled.llm_chain` are still
    // read below.
    let registry = assembled.registry;

    // Health-check every channel and connector concurrently; errors are
    // collected as strings so one bad plugin never aborts the sweep.
    let mut checks = tokio::task::JoinSet::new();
    for info in registry.inventory() {
        if info.kind == PluginKind::Channel {
            if let Some(channel) = registry.channel(&info.id) {
                checks.spawn(async move {
                    (
                        "channel",
                        info.id,
                        channel.health().await.map_err(|e| e.to_string()),
                    )
                });
            }
        }
    }
    for connector in registry.connectors() {
        let id = connector.info().id;
        checks.spawn(async move {
            (
                "connector",
                id,
                connector.health().await.map_err(|e| e.to_string()),
            )
        });
    }

    let mut rows: Vec<Row> = Vec::new();
    while let Some(joined) = checks.join_next().await {
        let (kind, id, outcome) = match joined {
            Ok(row) => row,
            Err(e) => ("task", "<panicked>".to_string(), Err(e.to_string())),
        };
        rows.push(Row::probed(kind, id, outcome));
    }
    rows.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));

    // The backend everything above persists into. Assembly already opened the
    // file or connected the pool — a broken one never reaches this line — so
    // this reports rather than probes, and never prints a connection string.
    rows.push(Row {
        kind: "storage",
        id: assembled.storage.driver.to_string(),
        detail: assembled.storage.detail.clone(),
        verdict: Verdict::Info,
    });

    // The LLM chain in routing order: primary first, then each fallback.
    // `LlmProvider` has no health check — probing one would spend tokens on
    // every `doctor` run — so these rows are informational, not verdicts.
    for info in &assembled.llm_chain {
        rows.push(Row {
            kind: "llm",
            id: info.id.clone(),
            detail: info.model.clone().unwrap_or_else(|| "—".to_string()),
            verdict: Verdict::Info,
        });
    }

    // Auth last, so the answer to "is this thing exposed?" is the line the
    // operator's eye lands on when the command finishes.
    rows.push(auth_row(&config, &registry).await);

    if rows
        .iter()
        .all(|row| row.kind == "auth" || row.kind == "storage")
    {
        // Not a failure — a fresh install has nothing wired yet. The auth and
        // storage rows still matter, so this prints and then falls through to
        // the table.
        println!("no channels, connectors, or llm providers configured");
    }

    let width = rows.iter().map(|row| row.id.len()).max().unwrap_or(0);
    let mut checked = 0usize;
    let mut failed = 0usize;
    for row in &rows {
        let (mark, note) = match &row.verdict {
            Verdict::Pass => {
                checked += 1;
                ("✓", row.detail.as_str())
            }
            Verdict::Fail(err) => {
                checked += 1;
                failed += 1;
                ("✗", err.as_str())
            }
            Verdict::Warn(text) => ("!", text.as_str()),
            Verdict::Info => ("·", row.detail.as_str()),
        };
        let kind = row.kind;
        let id = &row.id;
        // Padding is for the note column; without a note it would be trailing
        // whitespace on the line.
        println!(
            "{}",
            format!("{mark} {kind:<9} {id:<width$}  {note}").trim_end()
        );
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {checked} health checks failed");
    }
    Ok(())
}

/// The `auth` row: which provider is enforcing credentials, or — when none is
/// — whether that is a quiet local default or an open door.
async fn auth_row(config: &AppConfig, registry: &PluginRegistry) -> Row {
    let Some(provider) = registry.auth() else {
        // `local_trusted`. Fine on a private network, which is exactly why it
        // is the default; a published port is a different sentence entirely.
        let bind = &config.server.bind;
        let verdict = if assemble::bind_is_loopback(bind) {
            Verdict::Info
        } else {
            Verdict::Warn(format!(
                "WARNING: no credential is required and the server is bound to {bind} — \
                 anyone who can reach this port can disable the bot in any channel and \
                 rewrite the charter. Set [auth] mode = \"authenticated\" with a provider, \
                 or bind to 127.0.0.1 behind something that authenticates."
            ))
        };
        return Row {
            kind: "auth",
            id: "disabled".to_string(),
            detail: "mode=local_trusted — every caller is treated as a board principal".to_string(),
            verdict,
        };
    };

    let info = provider.info();
    let detail = if provider.supports_login() {
        "issues sessions — the dashboard shows a login form"
    } else if info.id == "oauth" {
        // Also session-based, but there is no form to render: the credential
        // is issued by Slack, Discord, GitHub or Google after a redirect.
        "browser SSO — the dashboard shows one sign-in button per identity provider"
    } else {
        "verifies credentials only — the dashboard asks for an API token"
    };
    let mut row = Row::probed(
        "auth",
        info.id,
        provider.health().await.map_err(|e| e.to_string()),
    );
    row.detail = detail.to_string();
    row
}
