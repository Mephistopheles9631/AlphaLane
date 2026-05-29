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
use std::{fs::OpenOptions, io::Write, path::PathBuf};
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
async fn main() {
    if let Err(err) = run_app().await {
        report_fatal_startup_error(&err);
        std::process::exit(1);
    }
}

async fn run_app() -> Result<()> {
    load_dotenv();
    let _log_guard = init_tracing();

    let cli = Cli::parse();
    if cli.config != PathBuf::from("config/app.toml") {
        warn!(
            "--config is ignored in this build; using embedded default config instead"
        );
    }
    let cfg = AppConfig::load_embedded_default()
        .context("failed to load embedded default config")?;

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

fn report_fatal_startup_error(err: &anyhow::Error) {
    let rendered = format!("AlphaLane failed to start.\n\nError:\n{err:#}");
    eprintln!("{rendered}");

    if let Ok(path) = write_bootstrap_error_log(&rendered) {
        eprintln!("wrote startup error log to {}", path.display());
    }

    #[cfg(target_os = "windows")]
    {
        show_windows_error_dialog(&rendered);
    }
}

fn write_bootstrap_error_log(message: &str) -> Result<PathBuf> {
    let log_path = startup_error_log_path();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open startup log at {}", log_path.display()))?;
    writeln!(file, "\n=== {} ===", chrono_like_timestamp())
        .context("failed to write startup log header")?;
    writeln!(file, "{message}")
        .context("failed to write startup log body")?;
    Ok(log_path)
}

fn startup_error_log_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return dir.join("alphalane-startup.log");
    }
    PathBuf::from("alphalane-startup.log")
}

fn chrono_like_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => format!("unix:{}", dur.as_secs()),
        Err(_) => "unix:0".to_string(),
    }
}

#[cfg(target_os = "windows")]
fn show_windows_error_dialog(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SYSTEMMODAL, MessageBoxW};

    let title_utf16: Vec<u16> = "AlphaLane Startup Error"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let msg_utf16: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: pointers are valid for the duration of the call and are null-terminated UTF-16.
    unsafe {
        let _ = MessageBoxW(
            std::ptr::null_mut(),
            msg_utf16.as_ptr(),
            title_utf16.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SYSTEMMODAL,
        );
    }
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

