//! `everasync` — the single entry point of Ever Async.
//!
//! Three subcommands:
//! - `serve`  — assemble plugins from config + features, run the HTTP server.
//! - `init`   — write a fully commented `everasync.toml` starter config.
//! - `doctor` — assemble everything, then health-check channels + connectors
//!   and report the LLM routing chain.

mod assemble;
mod init;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ever_async_core::{AppConfig, PluginKind};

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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Serve { config } => serve(&config).await,
        Command::Init { force } => init::run(force),
        Command::Doctor { config } => doctor(&config).await,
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
    let assembled = assemble::assemble(&config)?;

    let plugins: Vec<String> = assembled
        .registry
        .inventory()
        .into_iter()
        .map(|p| p.id)
        .collect();
    tracing::info!(bind = %config.server.bind, ?plugins, "starting everasync");

    ever_async_server::run(
        &config.server.bind,
        assembled.pipeline,
        config.digest.clone(),
    )
    .await
    .context("server exited with an error")
}

/// One line of the `doctor` table.
struct Row {
    kind: &'static str,
    id: String,
    /// Shown after the id on a passing row (an LLM provider's model).
    detail: String,
    /// `None` for informational rows that were never probed.
    outcome: Option<Result<(), String>>,
}

async fn doctor(config_path: &str) -> anyhow::Result<()> {
    let config =
        AppConfig::load(config_path).with_context(|| format!("loading `{config_path}`"))?;
    let assembled = assemble::assemble(&config)?;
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
        rows.push(Row {
            kind,
            id,
            detail: String::new(),
            outcome: Some(outcome),
        });
    }
    rows.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));

    // The LLM chain in routing order: primary first, then each fallback.
    // `LlmProvider` has no health check — probing one would spend tokens on
    // every `doctor` run — so these rows are informational, not verdicts.
    for info in &assembled.llm_chain {
        rows.push(Row {
            kind: "llm",
            id: info.id.clone(),
            detail: info.model.clone().unwrap_or_else(|| "—".to_string()),
            outcome: None,
        });
    }

    if rows.is_empty() {
        println!("no channels, connectors, or llm providers configured — nothing to check");
        return Ok(());
    }

    let width = rows.iter().map(|row| row.id.len()).max().unwrap_or(0);
    let mut checked = 0usize;
    let mut failed = 0usize;
    for row in &rows {
        let (mark, note) = match &row.outcome {
            Some(Ok(())) => {
                checked += 1;
                ("✓", row.detail.as_str())
            }
            Some(Err(err)) => {
                checked += 1;
                failed += 1;
                ("✗", err.as_str())
            }
            None => ("·", row.detail.as_str()),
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
