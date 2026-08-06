//! `everasync` — the single entry point of Ever Async.
//!
//! Three subcommands:
//! - `serve`  — assemble plugins from config + features, run the HTTP server.
//! - `init`   — write a fully commented `everasync.toml` starter config.
//! - `doctor` — assemble everything, then health-check channels + connectors.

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
    let (pipeline, registry) = assemble::assemble(&config)?;

    let plugins: Vec<String> = registry.inventory().into_iter().map(|p| p.id).collect();
    tracing::info!(bind = %config.server.bind, ?plugins, "starting everasync");

    ever_async_server::run(&config.server.bind, pipeline)
        .await
        .context("server exited with an error")
}

async fn doctor(config_path: &str) -> anyhow::Result<()> {
    let config =
        AppConfig::load(config_path).with_context(|| format!("loading `{config_path}`"))?;
    let (_pipeline, registry) = assemble::assemble(&config)?;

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

    let mut rows: Vec<(&str, String, Result<(), String>)> = Vec::new();
    while let Some(joined) = checks.join_next().await {
        match joined {
            Ok(row) => rows.push(row),
            Err(e) => rows.push(("task", "<panicked>".to_string(), Err(e.to_string()))),
        }
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    if rows.is_empty() {
        println!("no channels or connectors configured — nothing to check");
        return Ok(());
    }

    let width = rows.iter().map(|(_, id, _)| id.len()).max().unwrap_or(0);
    let mut failed = 0usize;
    for (kind, id, outcome) in &rows {
        match outcome {
            Ok(()) => println!("✓ {kind:<9} {id}"),
            Err(err) => {
                failed += 1;
                println!("✗ {kind:<9} {id:<width$}  {err}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {} health checks failed", rows.len());
    }
    Ok(())
}
