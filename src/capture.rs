#![cfg(feature = "screen-capture")]

use anyhow::{Context, Result};
use screenshots::Screen;
use std::{collections::hash_map::DefaultHasher, hash::{Hash, Hasher}, time::{Duration, Instant}};
use tempfile::Builder;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::{analysis::AnalysisEngine, config::CaptureConfig, engine::MonitorEngine, ocr::run_tesseract};

pub async fn run_capture_loop(
    cfg: &CaptureConfig,
    engine: &mut MonitorEngine,
    once: bool,
    duration_secs: Option<u64>,
) -> Result<()> {
    let screens = Screen::all().context("failed to enumerate displays")?;
    let screen = screens
        .get(cfg.display_index)
        .with_context(|| format!("display index {} is out of range", cfg.display_index))?;

    let started = Instant::now();
    let mut last_hash: Option<u64> = None;
    let analysis_engine = AnalysisEngine::from_config(cfg)?;

    loop {
        if let Some(limit) = duration_secs
            && started.elapsed() > Duration::from_secs(limit)
        {
            info!("capture duration reached; stopping");
            break;
        }

        let image = screen
            .capture_area(cfg.x, cfg.y, cfg.width, cfg.height)
            .context("screen capture failed")?;
        let preprocessed = if cfg.preprocess_enabled() {
            preprocess_for_ocr(image, cfg.preprocess_threshold(), cfg.preprocess_invert())
        } else {
            image
        };

        let temp = Builder::new()
            .prefix("signalforge-")
            .suffix(".png")
            .tempfile()
            .context("failed to allocate temporary image file")?;

        preprocessed
            .save(temp.path())
            .context("failed to save preprocessed frame")?;

        let text = run_tesseract(temp.path(), &cfg.ocr_lang)?;
        let normalized = normalize_text(&text);

        if normalized.is_empty() {
            sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
            if once {
                break;
            }
            continue;
        }

        let current_hash = text_hash(&normalized);
        if Some(current_hash) == last_hash {
            sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
            if once {
                break;
            }
            continue;
        }
        last_hash = Some(current_hash);

        let analysis = analysis_engine.analyze(cfg, &normalized, temp.path()).await?;
        if analysis.matched {
            info!(reason = %analysis.reason, "analysis matched captured region");
            for line in analysis.lines {
                let line = line.trim();
                if !line.is_empty() {
                    engine.process_text_line(line).await;
                }
            }
        } else {
            warn!(reason = %analysis.reason, "captured text changed but no signal detected");
        }

        sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        if once {
            break;
        }
    }

    Ok(())
}

fn normalize_text(input: &str) -> String {
    let joined = input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    joined
}

fn text_hash(value: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn preprocess_for_ocr(
    mut rgba: screenshots::image::RgbaImage,
    threshold: u8,
    invert: bool,
) -> screenshots::image::RgbaImage {
    let mut min_luma = u8::MAX;
    let mut max_luma = u8::MIN;

    for pixel in rgba.pixels() {
        let luma = rgb_to_luma(pixel.0[0], pixel.0[1], pixel.0[2]);
        min_luma = min_luma.min(luma);
        max_luma = max_luma.max(luma);
    }

    let range = max_luma.saturating_sub(min_luma).max(1);
    for pixel in rgba.pixels_mut() {
        let luma = rgb_to_luma(pixel.0[0], pixel.0[1], pixel.0[2]);
        let normalized = ((u16::from(luma.saturating_sub(min_luma)) * 255) / u16::from(range)) as u8;
        let mut bw = if normalized >= threshold { 255 } else { 0 };
        if invert {
            bw = 255 - bw;
        }
        pixel.0 = [bw, bw, bw, 255];
    }

    rgba
}

fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    ((u16::from(r) * 77 + u16::from(g) * 150 + u16::from(b) * 29) >> 8) as u8
}
