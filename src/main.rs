#[cfg(feature = "screen-capture")]
mod analysis;
#[cfg(feature = "desktop-assistant")]
mod assistant;
#[cfg(feature = "screen-capture")]
mod capture;
mod config;
mod engine;
mod executor;
#[cfg(feature = "screen-capture")]
mod keyword;
#[cfg(feature = "screen-capture")]
mod ocr;
mod parser;
mod risk;
mod signal;

use anyhow::{Context, Result};
use clap::Parser as ClapParser;
use config::AppConfig;
use engine::MonitorEngine;
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use tracing_subscriber::prelude::*;

#[derive(ClapParser, Debug)]
#[command(name = "signalforge", version, about = "Modular desktop signal automation engine")]
struct Cli {
    #[arg(long, default_value = "config/app.toml")]
    config: PathBuf,

    #[arg(long)]
    feed_file: Option<PathBuf>,

    #[arg(long, default_value_t = false)]
    once: bool,

    #[arg(long, default_value_t = false)]
    capture: bool,

    #[arg(long)]
    duration_secs: Option<u64>,

    #[arg(long, default_value_t = false)]
    assistant: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    load_dotenv();
    let _log_guard = init_tracing();

    let cli = Cli::parse();
    let resolved_config = resolve_config_path(&cli.config);
    let cfg = AppConfig::load(&resolved_config).with_context(|| {
        format!(
            "failed to load config from {} (requested: {})",
            resolved_config.display(),
            cli.config.display()
        )
    })?;

    let should_default_assistant = cli.feed_file.is_none() && !cli.capture;

    if cli.assistant || should_default_assistant {
        #[cfg(not(feature = "desktop-assistant"))]
        {
            anyhow::bail!(
                "assistant mode is disabled in this build; recompile with --features desktop-assistant"
            );
        }

        #[cfg(feature = "desktop-assistant")]
        {
            if should_default_assistant && !cli.assistant {
                info!("no mode flag provided; defaulting to desktop assistant mode");
            }
            info!("running in desktop assistant mode");
            assistant::run_desktop_assistant(&cfg).await?;
            return Ok(());
        }
    }

    let mut engine = MonitorEngine::new(&cfg)?;

    if cli.capture {
        #[cfg(not(feature = "screen-capture"))]
        {
            anyhow::bail!(
                "capture mode is disabled in this build; recompile with --features screen-capture"
            );
        }

        #[cfg(feature = "screen-capture")]
        {
        let capture_cfg = cfg
            .capture
            .clone()
            .context("capture mode requested but [capture] config is missing")?;
        info!("running in capture mode");
        capture::run_capture_loop(&capture_cfg, &mut engine, cli.once, cli.duration_secs).await?;
        return Ok(());
        }
    }

    match cli.feed_file {
        Some(path) => {
            info!("processing feed file {}", path.display());
            engine.process_feed_file(&path, cli.once).await?;
        }
        None => {
            warn!("no feed file provided; reading lines from stdin");
            engine.process_stdin().await?;
        }
    }

    Ok(())
}

fn load_dotenv() {
    // Try .env in current working directory first.
    if dotenvy::dotenv().is_ok() {
        return;
    }

    // For packaged exe runs, try .env next to the executable.
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        let env_path = exe_dir.join(".env");
        let _ = dotenvy::from_path(env_path);
    }
}

fn init_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_ansi(true);

    if let Err(err) = std::fs::create_dir_all("logs") {
        eprintln!("failed to create logs directory: {err}");
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .init();
        return None;
    }

    let file_appender = tracing_appender::rolling::daily("logs", "alphalane.log");
    let (file_writer, guard) = tracing_appender::non_blocking(file_appender);
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(file_writer);

    tracing_subscriber::registry()
        .with(filter)
        .with(stdout_layer)
        .with(file_layer)
        .init();

    Some(guard)
}

fn resolve_config_path(requested: &Path) -> PathBuf {
    if requested.exists() {
        return requested.to_path_buf();
    }

    if requested.is_relative() {
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                let beside_exe = exe_dir.join(requested);
                if beside_exe.exists() {
                    return beside_exe;
                }

                // Packaged builds may ship app.toml next to the exe.
                if requested == Path::new("config/app.toml") {
                    let direct = exe_dir.join("app.toml");
                    if direct.exists() {
                        return direct;
                    }
                }
            }
        }
    }

    requested.to_path_buf()
}
