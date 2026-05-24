#[cfg(feature = "screen-capture")]
mod analysis;
#[cfg(feature = "screen-capture")]
mod capture;
mod config;
mod engine;
mod executor;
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
use std::path::PathBuf;
use tracing::{info, warn};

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
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    let cfg = AppConfig::load(&cli.config)
        .with_context(|| format!("failed to load config from {}", cli.config.display()))?;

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

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}
