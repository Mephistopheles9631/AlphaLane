#![cfg(feature = "desktop-assistant")]

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use eframe::egui;
use screenshots::Screen;
use serde::{Deserialize, Serialize};
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Mutex,
    },
    time::{Duration, Instant},
};
use tempfile::Builder;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::{
    config::{AppConfig, AssistantConfig, CaptureConfig},
};

const DEFAULT_CLAUDE_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_MAX_TOKENS: u32 = 700;
const CAROUSEL_AUTOPLAY_INTERVAL: Duration = Duration::from_secs(5);

/// Raw RGBA image bytes captured by the native snipping tool / clipboard.
struct SnipData {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

/// Compute bar window geometry: returns (x, y, width, height) in logical pixels.
fn bar_geometry(display_index: usize, position: &str, expanded: bool) -> (f32, f32, f32, f32) {
    let (sw, sh, sx, sy) = Screen::all()
        .ok()
        .and_then(|screens| screens.into_iter().nth(display_index))
        .map(|screen| {
            let di = screen.display_info;
            let sf = di.scale_factor.max(0.25);
            (
                di.width as f32 / sf,
                di.height as f32 / sf,
                di.x as f32 / sf,
                di.y as f32 / sf,
            )
        })
        .unwrap_or((1920.0, 1080.0, 0.0, 0.0));

    const BAR_THIN: f32 = 46.0;
    const BAR_THIN_EXPANDED: f32 = 210.0;
    const BAR_SIDE: f32 = 220.0;
    const BAR_SIDE_EXPANDED: f32 = 320.0;
    match position {
        "bottom" => {
            let h = if expanded { BAR_THIN_EXPANDED } else { BAR_THIN }
                .min((sh - 4.0).max(BAR_THIN));
            (sx, sy + sh - h, sw, h)
        }
        "left" => {
            let w = if expanded { BAR_SIDE_EXPANDED } else { BAR_SIDE }
                .min((sw - 4.0).max(BAR_THIN));
            (sx, sy, w, sh)
        }
        "right" => {
            let w = if expanded { BAR_SIDE_EXPANDED } else { BAR_SIDE }
                .min((sw - 4.0).max(BAR_THIN));
            (sx + sw - w, sy, w, sh)
        }
        _ => {
            let h = if expanded { BAR_THIN_EXPANDED } else { BAR_THIN }
                .min((sh - 4.0).max(BAR_THIN));
            (sx, sy, sw, h)
        } // "top" default
    }
}

/// Clip a string to at most `max_chars` bytes (UTF-8-safe).
fn truncate_str(s: &str, max_chars: usize) -> &str {
    if s.len() <= max_chars {
        return s;
    }
    let mut end = max_chars.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn prettify_response_text(raw: &str) -> String {
    let mut trimmed = raw.trim().to_string();
    if trimmed.starts_with("```") {
        trimmed = strip_markdown_fences(&trimmed);
    }
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(obj) = value.as_object()
    {
        let mut parts = Vec::new();
        for (k, v) in obj {
            match v {
                serde_json::Value::String(s) if !s.trim().is_empty() => {
                    if matches!(k.as_str(), "summary" | "context_response" | "reason") {
                        parts.push(s.trim().to_string());
                    }
                }
                serde_json::Value::Array(arr) if !arr.is_empty() => {
                    let joined = arr
                        .iter()
                        .filter_map(|item| item.as_str().map(str::trim))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if !joined.is_empty() {
                        parts.push(joined);
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            return parts.join("    •    ");
        }
    }

    trimmed
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("    •    ")
}

pub async fn run_desktop_assistant(cfg: &AppConfig) -> Result<()> {
    info!("starting desktop assistant runtime");

    let capture_cfg = cfg
        .capture
        .clone()
        .context("assistant mode requires [capture] config")?;
    let assistant_cfg = cfg.assistant.clone().unwrap_or(AssistantConfig {
        poll_interval_secs: Some(30),
        interests: None,
        bar_position: None,
    });

    let (tx, rx) = mpsc::channel::<UiEvent>();
    // On-demand snip channel: UI → worker
    let (snip_tx, snip_rx) = tokio_mpsc::channel::<SnipData>(4);
    let running = Arc::new(AtomicBool::new(true));
    let monitor_enabled = Arc::new(AtomicBool::new(false));
    let display_selected = Arc::new(AtomicBool::new(false));
    let worker_running = Arc::clone(&running);
    let worker_monitor_enabled = Arc::clone(&monitor_enabled);
    let worker_display_selected = Arc::clone(&display_selected);
    let display_index = capture_cfg.display_index;
    let bar_position = assistant_cfg.bar_position().to_string();
    let capture_target = Arc::new(Mutex::new(CaptureTarget {
        display_index,
        x: capture_cfg.x,
        y: capture_cfg.y,
        width: capture_cfg.width,
        height: capture_cfg.height,
    }));

    let startup_health = collect_startup_health(&capture_cfg);
    for check in startup_health {
        let _ = tx.send(UiEvent::Health(check));
    }

    // Clone before moving tx into worker
    let ui_event_tx = tx.clone();
    start_hotkey_listener(tx.clone());

    let worker_target = Arc::clone(&capture_target);
    tokio::spawn(async move {
        if let Err(err) = assistant_worker_loop(
            capture_cfg,
            assistant_cfg,
            tx,
            worker_running,
            worker_target,
            snip_rx,
            worker_monitor_enabled,
            worker_display_selected,
        )
        .await
        {
            error!(error = %err, "assistant worker stopped with error");
        }
    });

    let app_running = Arc::clone(&running);
    let ui_target = Arc::clone(&capture_target);
    let (bar_x, bar_y, bar_w, bar_h) = bar_geometry(display_index, &bar_position, false);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("AlphaLane")
            .with_inner_size([bar_w, bar_h])
            .with_position(egui::pos2(bar_x, bar_y))
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false),
        ..Default::default()
    };

    eframe::run_native(
        "AlphaLane",
        options,
        Box::new(|_cc| {
            Ok(Box::new(AssistantUi::new(
                rx,
                app_running,
                ui_target,
                ui_event_tx,
                snip_tx,
                bar_position,
                monitor_enabled,
                display_selected,
            )))
        }),
    )
    .map_err(|err| anyhow!("assistant UI failed: {err}"))?;

    running.store(false, Ordering::Relaxed);
    Ok(())
}

fn start_hotkey_listener(tx: Sender<UiEvent>) {
    #[cfg(target_os = "windows")]
    std::thread::spawn(move || {
        use std::collections::HashSet;

        use rdev::{listen, Event, EventType, Key};

        let mut pressed: HashSet<Key> = HashSet::new();
        let mut snip_armed = true;

        let callback = move |event: Event| {
            match event.event_type {
                EventType::KeyPress(key) => {
                    pressed.insert(key);
                    let ctrl_down = pressed.contains(&Key::ControlLeft) || pressed.contains(&Key::ControlRight);
                    let shift_down = pressed.contains(&Key::ShiftLeft) || pressed.contains(&Key::ShiftRight);
                    if snip_armed && ctrl_down && shift_down && key == Key::KeyS {
                        snip_armed = false;
                        let _ = tx.send(UiEvent::OpenFullscreenSnip);
                    }
                }
                EventType::KeyRelease(key) => {
                    pressed.remove(&key);
                    if !pressed.contains(&Key::ControlLeft)
                        && !pressed.contains(&Key::ControlRight)
                        && !pressed.contains(&Key::ShiftLeft)
                        && !pressed.contains(&Key::ShiftRight)
                    {
                        snip_armed = true;
                    }
                }
                _ => {}
            }
        };

        if let Err(err) = listen(callback) {
            error!(error = ?err, "global hotkey listener stopped");
        }
    });

    #[cfg(not(target_os = "windows"))]
    {
        let _ = tx;
        info!("global hotkey listener disabled on non-Windows targets");
    }
}

async fn assistant_worker_loop(
    capture_cfg: CaptureConfig,
    assistant_cfg: AssistantConfig,
    tx: Sender<UiEvent>,
    running: Arc<AtomicBool>,
    capture_target: Arc<Mutex<CaptureTarget>>,
    mut snip_rx: tokio_mpsc::Receiver<SnipData>,
    monitor_enabled: Arc<AtomicBool>,
    display_selected: Arc<AtomicBool>,
) -> Result<()> {
    let screens = Screen::all().context("failed to enumerate displays")?;
    info!(screen_count = screens.len(), "enumerated displays for assistant capture");
    let _ = tx.send(UiEvent::Health(health_from_screens(
        &capture_cfg,
        Some(screens.len()),
    )));

    let claude = ClaudeDesktopAnalyzer::from_capture_config(&capture_cfg)?;
    let configured_poll_interval = assistant_cfg.poll_interval_secs();
    let poll_interval = Duration::from_secs(30);
    let interests = assistant_cfg.interests();
    let mut last_hash: Option<u64> = None;

    let _ = tx.send(UiEvent::Status(format!(
        "Assistant started. Auto-monitor is OFF (configured interval: {}s). Select display + enable monitor in Settings.",
        configured_poll_interval
    )));

    let idle_sleep = Duration::from_millis(350);
    let mut monitor_hint_sent = false;
    let mut display_hint_sent = false;

    while running.load(Ordering::Relaxed) {
        if !monitor_enabled.load(Ordering::Relaxed) {
            if !monitor_hint_sent {
                let _ = tx.send(UiEvent::Status(
                    "Auto-monitor paused. Enable it in Settings to check every 30 seconds.".to_string(),
                ));
                monitor_hint_sent = true;
            }

            tokio::select! {
                biased;

                Some(snip) = snip_rx.recv() => {
                    if let Err(err) = process_snip_capture(
                        &snip, &claude, &interests, &tx,
                    ).await {
                        let _ = tx.send(UiEvent::Status(format!("Snip analysis failed: {err}")));
                    }
                }

                _ = sleep(idle_sleep) => {}
            }
            continue;
        }
        monitor_hint_sent = false;

        if !display_selected.load(Ordering::Relaxed) {
            if !display_hint_sent {
                let _ = tx.send(UiEvent::Status(
                    "Select a display in Settings before auto-monitor can call Claude.".to_string(),
                ));
                display_hint_sent = true;
            }

            tokio::select! {
                biased;

                Some(snip) = snip_rx.recv() => {
                    if let Err(err) = process_snip_capture(
                        &snip, &claude, &interests, &tx,
                    ).await {
                        let _ = tx.send(UiEvent::Status(format!("Snip analysis failed: {err}")));
                    }
                }

                _ = sleep(idle_sleep) => {}
            }
            continue;
        }
        display_hint_sent = false;

        // On-demand snip takes priority over the polling timer.
        tokio::select! {
            biased;

            Some(snip) = snip_rx.recv() => {
                if let Err(err) = process_snip_capture(
                    &snip, &claude, &interests, &tx,
                ).await {
                    let _ = tx.send(UiEvent::Status(format!("Snip analysis failed: {err}")));
                }
                continue;
            }

            _ = sleep(poll_interval) => {}
        }

        debug!("capturing assistant frame");

        let target = read_capture_target(&capture_target);
        let Some(screen) = screens.get(target.display_index) else {
            let _ = tx.send(UiEvent::Status(format!(
                "Display {} is out of range (detected displays: {}).",
                target.display_index,
                screens.len()
            )));
            sleep(poll_interval).await;
            continue;
        };

        let image = screen
            .capture_area(target.x, target.y, target.width, target.height)
            .context("screen capture failed")?;

        let temp = Builder::new()
            .prefix("assistant-frame-")
            .suffix(".png")
            .tempfile()
            .context("failed to allocate temp image")?;

        image
            .save(temp.path())
            .context("failed to save frame to temp file")?;

        let current_hash = bytes_hash(image.as_raw());
        if last_hash.is_none() {
            last_hash = Some(current_hash);
            info!("assistant baseline frame captured");
            let _ = tx.send(UiEvent::Status(
                "Baseline captured. Waiting for screen changes...".to_string(),
            ));
            sleep(poll_interval).await;
            continue;
        }

        if Some(current_hash) == last_hash {
            debug!("no significant screen text changes detected");
            let _ = tx.send(UiEvent::Status("No significant screen text changes detected".to_string()));
            sleep(poll_interval).await;
            continue;
        }

        last_hash = Some(current_hash);
        info!("screen text change detected, requesting Claude analysis");
        let _ = tx.send(UiEvent::Status("Change detected. Asking Claude for insights...".to_string()));

        let analysis_input = "[Image-only analysis mode: OCR disabled]";

        match claude.analyze(temp.path(), analysis_input, &interests).await {
            Ok(analysis) => {
                info!("received Claude analysis response");
                let _ = tx.send(UiEvent::Insight(analysis));
            }
            Err(err) => {
                warn!(error = %err, "Claude analysis failed");
                let _ = tx.send(UiEvent::Status(format!("Claude analysis failed: {err}")));
            }
        }

        sleep(poll_interval).await;
    }

    info!("assistant worker loop exited");

    Ok(())
}

fn bytes_hash(value: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

struct AssistantUi {
    rx: Receiver<UiEvent>,
    running: Arc<AtomicBool>,
    capture_target: Arc<Mutex<CaptureTarget>>,
    /// Sends on-demand snip images to the worker for analysis.
    #[cfg(target_os = "windows")]
    snip_tx: tokio_mpsc::Sender<SnipData>,
    /// Allows background threads to post UiEvents back (e.g. SnipDone).
    #[cfg(target_os = "windows")]
    ui_event_tx: Sender<UiEvent>,
    monitor_enabled: Arc<AtomicBool>,
    display_selected: Arc<AtomicBool>,
    bar_position: String,
    details_expanded: bool,
    snip_in_progress: bool,
    status: String,
    summary: String,
    context_response: String,
    help_question: String,
    signals: Vec<String>,
    suggestions: Vec<String>,
    carousel_index: usize,
    carousel_auto_play: bool,
    response_cycle_complete: bool,
    ticker_offset: f32,
    ticker_last_tick: Instant,
    last_carousel_advance: Instant,
    health: Vec<HealthUpdate>,
}

impl AssistantUi {
    fn new(
        rx: Receiver<UiEvent>,
        running: Arc<AtomicBool>,
        capture_target: Arc<Mutex<CaptureTarget>>,
        ui_event_tx: Sender<UiEvent>,
        snip_tx: tokio_mpsc::Sender<SnipData>,
        bar_position: String,
        monitor_enabled: Arc<AtomicBool>,
        display_selected: Arc<AtomicBool>,
    ) -> Self {
        #[cfg(not(target_os = "windows"))]
        let _ = (&ui_event_tx, &snip_tx);

        Self {
            rx,
            running,
            capture_target,
            #[cfg(target_os = "windows")]
            snip_tx,
            #[cfg(target_os = "windows")]
            ui_event_tx,
            monitor_enabled,
            display_selected,
            bar_position,
            details_expanded: false,
            snip_in_progress: false,
            status: "Initializing...".to_string(),
            summary: String::new(),
            context_response: String::new(),
            help_question: String::new(),
            signals: Vec::new(),
            suggestions: Vec::new(),
            carousel_index: 0,
            carousel_auto_play: true,
            response_cycle_complete: false,
            ticker_offset: 0.0,
            ticker_last_tick: Instant::now(),
            last_carousel_advance: Instant::now(),
            health: Vec::new(),
        }
    }

    fn upsert_health(&mut self, update: HealthUpdate) {
        if let Some(existing) = self.health.iter_mut().find(|item| item.name == update.name) {
            *existing = update;
        } else {
            self.health.push(update);
        }
    }

    fn is_vertical_bar(&self) -> bool {
        matches!(self.bar_position.as_str(), "left" | "right")
    }

    fn apply_bar_viewport(&self, ctx: &egui::Context) {
        let di = read_capture_target(&self.capture_target).display_index;
        let (x, y, w, h) = bar_geometry(di, &self.bar_position, self.details_expanded);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
    }

    /// Spawn the native-snip background thread and mark capture in-progress.
    #[cfg(target_os = "windows")]
    fn trigger_snip(&mut self) {
        if self.snip_in_progress {
            return;
        }
        self.snip_in_progress = true;
        self.status = "Use the snipping tool to select a region...".to_string();
        let snip_tx = self.snip_tx.clone();
        let ui_tx = self.ui_event_tx.clone();
        std::thread::spawn(move || native_snip_and_capture(snip_tx, ui_tx));
    }

    // ── bar renders ──────────────────────────────────────────────────────────

    fn render_horizontal_bar(&mut self, ctx: &egui::Context) {
        let title_color = egui::Color32::from_rgb(34, 211, 238);
        let panel_fill = egui::Color32::from_rgb(11, 18, 32);
        let panel_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(30, 41, 59));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(panel_fill)
                    .stroke(panel_stroke)
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let actions_width = 220.0;
                        ui.allocate_ui_with_layout(
                            egui::vec2(actions_width, 24.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let close_btn = egui::Button::new(
                                    egui::RichText::new("✕").small().color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(185, 28, 28));
                                if ui
                                    .add(close_btn)
                                    .on_hover_text("Close AlphaLane")
                                    .clicked()
                                {
                                    self.running.store(false, Ordering::Relaxed);
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }

                                let panel_label = if self.details_expanded { "▾" } else { "▸" };
                                if ui
                                    .small_button(panel_label)
                                    .on_hover_text("Show/hide inline controls and response section")
                                    .clicked()
                                {
                                    self.details_expanded = !self.details_expanded;
                                    self.apply_bar_viewport(ctx);
                                }

                                #[cfg(target_os = "windows")]
                                {
                                    let label = if self.snip_in_progress { "⏳ Waiting…" } else { "✂ Snip" };
                                    let color = if self.snip_in_progress {
                                        egui::Color32::from_rgb(100, 116, 139)
                                    } else {
                                        egui::Color32::from_rgb(37, 99, 235)
                                    };
                                    let btn = egui::Button::new(egui::RichText::new(label).small()).fill(color);
                                    if ui
                                        .add(btn)
                                        .on_hover_text("Open Windows snipping tool (Ctrl+Shift+S)")
                                        .clicked()
                                        && !self.snip_in_progress
                                    {
                                        self.trigger_snip();
                                    }
                                }

                                #[cfg(not(target_os = "windows"))]
                                if ui.small_button("✂ Select").clicked() {
                                    self.status = "Native snip is Windows-only; region selection not available here.".to_string();
                                }
                            },
                        );

                        ui.separator();
                        ui.label(
                            egui::RichText::new("⚡ AlphaLane")
                                .color(title_color)
                                .strong(),
                        );
                        ui.separator();

                        let (indicator, indicator_color) = if self.snip_in_progress {
                            ("⏳", egui::Color32::YELLOW)
                        } else if self.status.to_lowercase().contains("fail")
                            || self.status.to_lowercase().contains("error")
                        {
                            ("●", egui::Color32::from_rgb(239, 68, 68))
                        } else {
                            ("●", egui::Color32::from_rgb(34, 197, 94))
                        };
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(15, 23, 42))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(51, 65, 85)))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.colored_label(indicator_color, indicator);
                                    ui.label(egui::RichText::new(truncate_str(&self.status, 110)).small());
                                });
                            });
                    });

                    if self.details_expanded {
                        ui.add_space(6.0);
                        self.render_inline_panel(ui, false);
                    }
                });
            });
    }

    fn render_vertical_bar(&mut self, ctx: &egui::Context) {
        let title_color = egui::Color32::from_rgb(34, 211, 238);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(11, 18, 32))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(30, 41, 59)))
                    .inner_margin(egui::Margin::symmetric(6, 8)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("⚡")
                            .color(title_color)
                            .heading(),
                    );
                    ui.label(
                        egui::RichText::new("AlphaLane")
                            .color(title_color)
                            .small()
                            .strong(),
                    );
                    ui.separator();

                    let (indicator, color) = if self.snip_in_progress {
                        ("⏳", egui::Color32::YELLOW)
                    } else {
                        ("●", egui::Color32::from_rgb(34, 197, 94))
                    };
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(15, 23, 42))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(51, 65, 85)))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.colored_label(color, indicator);
                                ui.label(egui::RichText::new(truncate_str(&self.status, 30)).small());
                            });
                        });

                    if !self.summary.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new(truncate_str(&self.summary, 80)).small());
                    }

                    ui.add_space(8.0);

                    #[cfg(target_os = "windows")]
                    {
                        let label = if self.snip_in_progress { "⏳" } else { "✂ Snip" };
                        if ui
                            .button(label)
                            .on_hover_text("Open Windows snipping tool (Ctrl+Shift+S)")
                            .clicked()
                            && !self.snip_in_progress
                        {
                            self.trigger_snip();
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    if ui.button("✂ Select").clicked() {
                        self.status = "Native snip is Windows-only.".to_string();
                    }

                    ui.add_space(4.0);
                    let close_btn = egui::Button::new(
                        egui::RichText::new("✕").small().color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(185, 28, 28));
                    if ui
                        .add(close_btn)
                        .on_hover_text("Close AlphaLane")
                        .clicked()
                    {
                        self.running.store(false, Ordering::Relaxed);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }

                    ui.add_space(4.0);
                    let panel_label = if self.details_expanded { "▾ Panel" } else { "▸ Panel" };
                    if ui
                        .button(panel_label)
                        .on_hover_text("Show/hide inline controls and response section")
                        .clicked()
                    {
                        self.details_expanded = !self.details_expanded;
                        self.apply_bar_viewport(ctx);
                    }

                    if self.details_expanded {
                        ui.separator();
                        self.render_inline_panel(ui, true);
                    }
                });
            });
    }

    fn carousel_cards(&self) -> Vec<String> {
        let mut cards = Vec::new();
        if !self.summary.trim().is_empty() {
            cards.push(self.summary.clone());
        }
        if !self.context_response.trim().is_empty() {
            cards.push(self.context_response.clone());
        }
        if !self.signals.is_empty() {
            cards.push(self.signals.join(" • "));
        }
        if !self.suggestions.is_empty() {
            cards.push(self.suggestions.join(" • "));
        }
        cards
    }

    fn render_inline_panel(&mut self, ui: &mut egui::Ui, compact: bool) {
        let mut monitor = self.monitor_enabled.load(Ordering::Relaxed);
        let mut display_ready = self.display_selected.load(Ordering::Relaxed);
        let target = read_capture_target(&self.capture_target);
        let mut display = target.display_index as i64;

        let mut settings_row = |ui: &mut egui::Ui| {
            ui.label(egui::RichText::new("Bar").small().strong());
            for pos in ["top", "bottom", "left", "right"] {
                if ui
                    .selectable_label(self.bar_position == pos, pos)
                    .clicked()
                    && self.bar_position != pos
                {
                    self.bar_position = pos.to_string();
                    self.apply_bar_viewport(ui.ctx());
                }
            }

            ui.separator();
            ui.label(egui::RichText::new("Display").small().strong());
            if ui
                .add(egui::DragValue::new(&mut display).range(0..=16))
                .on_hover_text("Monitor index")
                .changed()
            {
                write_capture_target(
                    &self.capture_target,
                    CaptureTarget {
                        display_index: display.max(0) as usize,
                        ..target
                    },
                );
                self.display_selected.store(false, Ordering::Relaxed);
                display_ready = false;
                self.status = "Display changed; arm it before polling.".to_string();
            }

            if ui
                .toggle_value(&mut display_ready, "Display Armed")
                .on_hover_text("Required before auto-monitor calls Claude")
                .changed()
            {
                self.display_selected.store(display_ready, Ordering::Relaxed);
            }

            if ui.toggle_value(&mut monitor, "Auto Monitor").changed() {
                self.monitor_enabled.store(monitor, Ordering::Relaxed);
                self.status = if monitor {
                    "Auto-monitor enabled (30s interval).".to_string()
                } else {
                    "Auto-monitor disabled.".to_string()
                };
            }

            if ui.toggle_value(&mut self.carousel_auto_play, "Play Response").changed() {
                if self.carousel_auto_play {
                    self.response_cycle_complete = false;
                    self.last_carousel_advance = Instant::now();
                }
            }

            if ui
                .small_button("↺")
                .on_hover_text("Replay response from card 1")
                .clicked()
            {
                self.carousel_index = 0;
                self.carousel_auto_play = true;
                self.response_cycle_complete = false;
                self.ticker_offset = 0.0;
                self.ticker_last_tick = Instant::now();
                self.last_carousel_advance = Instant::now();
            }
        };

        if compact {
            ui.horizontal_wrapped(|ui| settings_row(ui));
        } else {
            egui::ScrollArea::horizontal()
                .max_height(28.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| settings_row(ui));
                });
        }

        if !self.health.is_empty() {
            ui.add_space(4.0);
            ui.collapsing("Health", |ui| {
                for check in &self.health {
                    ui.horizontal(|ui| {
                        render_health_badge(ui, check.ok);
                        ui.label(egui::RichText::new(&check.name).small().strong());
                    });
                    ui.label(egui::RichText::new(&check.detail).small());
                }
            });
        }

        let cards = self.carousel_cards();
        if cards.is_empty() {
            ui.add_space(6.0);
            ui.label(egui::RichText::new("No Claude response yet.").small());
            return;
        }
        if self.carousel_index >= cards.len() {
            self.carousel_index = 0;
        }

        let mut interacted = false;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let prev = ui.button("◀").on_hover_text("Previous card").clicked();
            ui.label(
                egui::RichText::new(format!(
                    "Card {}/{}",
                    self.carousel_index + 1,
                    cards.len()
                ))
                .small()
                .strong(),
            );
            let next = ui.button("▶").on_hover_text("Next card").clicked();

            if prev {
                interacted = true;
                if self.carousel_index == 0 {
                    self.carousel_index = cards.len().saturating_sub(1);
                } else {
                    self.carousel_index -= 1;
                }
            }
            if next {
                interacted = true;
                self.carousel_index = (self.carousel_index + 1) % cards.len();
            }
        });

        let active_text = if self.response_cycle_complete {
            if self.help_question.trim().is_empty() {
                "Can I assist with this now?".to_string()
            } else {
                self.help_question.clone()
            }
        } else {
            cards[self.carousel_index].clone()
        };
        let marquee_text = prettify_response_text(&active_text);
        let card_frame = egui::Frame::new()
            .fill(egui::Color32::from_rgb(15, 23, 42))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(51, 65, 85)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                let ticker_h = if compact { 30.0 } else { 24.0 };
                let available_w = ui.available_width();
                let (rect, _response) =
                    ui.allocate_exact_size(egui::vec2(available_w, ticker_h), egui::Sense::hover());

                let now = Instant::now();
                let dt = now.duration_since(self.ticker_last_tick).as_secs_f32();
                self.ticker_last_tick = now;

                let speed = if compact { 84.0 } else { 72.0 };
                self.ticker_offset += speed * dt;

                let font_id = egui::FontId::proportional(if compact { 14.0 } else { 13.0 });
                let color = if self.response_cycle_complete {
                    egui::Color32::from_rgb(196, 181, 253)
                } else {
                    egui::Color32::from_rgb(191, 219, 254)
                };
                let galley = ui
                    .painter()
                    .layout_no_wrap(marquee_text.clone(), font_id, color);
                let text_w = galley.size().x;

                let mut x = rect.right() - self.ticker_offset;
                if x + text_w < rect.left() {
                    self.ticker_offset = 0.0;
                    x = rect.right();
                }

                let y = rect.center().y - galley.size().y * 0.5;
                let painter = ui.painter().with_clip_rect(rect);
                painter.galley(egui::pos2(x, y), galley, color);
            });
        let hovered = card_frame.response.hovered();

        ui.add_space(4.0);
        if !self.response_cycle_complete {
            ui.label(
                egui::RichText::new("Assistant question appears when response playback completes.")
                    .small()
                    .color(egui::Color32::from_rgb(148, 163, 184)),
            );
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for idx in 0..cards.len() {
                let dot = if idx == self.carousel_index { "●" } else { "○" };
                if ui.button(dot).clicked() {
                    interacted = true;
                    self.carousel_index = idx;
                }
            }
        });

        if interacted {
            self.last_carousel_advance = Instant::now();
            self.ticker_offset = 0.0;
            self.ticker_last_tick = Instant::now();
            self.response_cycle_complete = false;
        }

        if self.carousel_auto_play
            && cards.len() > 1
            && !hovered
            && self.last_carousel_advance.elapsed() >= CAROUSEL_AUTOPLAY_INTERVAL
        {
            if self.carousel_index + 1 < cards.len() {
                self.carousel_index += 1;
            } else {
                self.carousel_auto_play = false;
                self.response_cycle_complete = true;
            }
            self.last_carousel_advance = Instant::now();
            self.ticker_offset = 0.0;
            self.ticker_last_tick = Instant::now();
        }
    }
}

impl Drop for AssistantUi {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}
impl eframe::App for AssistantUi {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Status(msg) => self.status = msg,
                UiEvent::Insight(insight) => {
                    self.snip_in_progress = false;
                    self.status = "Analysis ready.".to_string();
                    self.summary = insight.summary;
                    self.context_response = insight.context_response;
                    self.help_question = insight.help_question;
                    self.signals = insight.trading_signals;
                    self.suggestions = insight.suggestions;
                    self.carousel_index = 0;
                    self.ticker_offset = 0.0;
                    self.ticker_last_tick = Instant::now();
                    self.last_carousel_advance = Instant::now();
                    if !self.details_expanded {
                        self.details_expanded = true;
                        self.apply_bar_viewport(ctx);
                    }
                }
                UiEvent::Health(update) => self.upsert_health(update),
                #[cfg(target_os = "windows")]
                UiEvent::SnipDone { success } => {
                    self.snip_in_progress = false;
                    self.status = if success {
                        "Snip captured — analyzing...".to_string()
                    } else {
                        "Snip canceled or timed out.".to_string()
                    };
                }
                #[cfg(target_os = "windows")]
                UiEvent::OpenFullscreenSnip => {
                    if !self.snip_in_progress {
                        self.trigger_snip();
                    }
                }
            }
        }

        if self.is_vertical_bar() {
            self.render_vertical_bar(ctx);
        } else {
            self.render_horizontal_bar(ctx);
        }
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}


#[derive(Debug, Clone, Copy)]
struct CaptureTarget {
    display_index: usize,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn read_capture_target(target: &Arc<Mutex<CaptureTarget>>) -> CaptureTarget {
    match target.lock() {
        Ok(guard) => *guard,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

fn write_capture_target(target: &Arc<Mutex<CaptureTarget>>, next: CaptureTarget) {
    match target.lock() {
        Ok(mut guard) => *guard = next,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = next;
        }
    }
}

enum UiEvent {
    Status(String),
    Insight(AssistantInsight),
    Health(HealthUpdate),
    /// Sent by the native-snip background thread when the capture is done (or timed out).
    #[cfg(target_os = "windows")]
    SnipDone { success: bool },
    #[cfg(target_os = "windows")]
    OpenFullscreenSnip,
}

#[derive(Debug, Clone)]
struct HealthUpdate {
    name: String,
    ok: bool,
    detail: String,
}

fn render_health_badge(ui: &mut egui::Ui, ok: bool) {
    let (text, fill) = if ok {
        ("PASS", egui::Color32::from_rgb(22, 163, 74))
    } else {
        ("FAIL", egui::Color32::from_rgb(220, 38, 38))
    };

    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).strong().color(egui::Color32::WHITE));
        });
}

fn collect_startup_health(capture_cfg: &CaptureConfig) -> Vec<HealthUpdate> {
    let mut checks = Vec::new();

    let claude = ClaudeDesktopAnalyzer::from_capture_config(capture_cfg);
    match claude {
        Ok(engine) => {
            let has_key = resolve_api_key(engine.api_key.as_deref(), &engine.api_key_env).is_ok();
            checks.push(HealthUpdate {
                name: "Claude API key".to_string(),
                ok: has_key,
                detail: if has_key {
                    if engine.api_key.as_ref().is_some_and(|k| !k.trim().is_empty()) {
                        "using key from capture.analysis.claude.api_key".to_string()
                    } else if engine.api_key_env.starts_with("sk-ant-") {
                        "using key literal from capture.analysis.claude.api_key_env".to_string()
                    } else if has_embedded_api_key() {
                        "using key embedded in executable".to_string()
                    } else {
                        format!("found in env var '{}'", engine.api_key_env)
                    }
                } else {
                    format!(
                        "missing Claude key in capture.analysis.claude.api_key and env var '{}'",
                        engine.api_key_env
                    )
                },
            });
        }
        Err(err) => {
            checks.push(HealthUpdate {
                name: "Claude analyzer config".to_string(),
                ok: false,
                detail: err.to_string(),
            });
        }
    }

    checks.push(HealthUpdate {
        name: "OCR".to_string(),
        ok: true,
        detail: "disabled intentionally; assistant uses image-only Claude analysis".to_string(),
    });

    checks.push(HealthUpdate {
        name: "Capture region".to_string(),
        ok: capture_cfg.width > 0 && capture_cfg.height > 0,
        detail: format!(
            "display={} x={} y={} w={} h={}",
            capture_cfg.display_index, capture_cfg.x, capture_cfg.y, capture_cfg.width, capture_cfg.height
        ),
    });

    checks
}

fn health_from_screens(capture_cfg: &CaptureConfig, screen_count: Option<usize>) -> HealthUpdate {
    match screen_count {
        Some(count) => HealthUpdate {
            name: "Screen capture display".to_string(),
            ok: capture_cfg.display_index < count,
            detail: format!(
                "configured display index {} with {} detected display(s)",
                capture_cfg.display_index, count
            ),
        },
        None => HealthUpdate {
            name: "Screen capture display".to_string(),
            ok: false,
            detail: "failed to enumerate displays".to_string(),
        },
    }
}

// ── native snip (Windows: Win+Shift+S + clipboard) ──────────────────────────

/// On Windows: fires Win+Shift+S to open the native snipping tool, then polls
/// the clipboard for a new image. Sends `SnipDone` back to the UI thread and,
/// on success, sends `SnipData` to the worker via `snip_tx`.
///
#[cfg(target_os = "windows")]
fn native_snip_and_capture(snip_tx: tokio_mpsc::Sender<SnipData>, ui_tx: Sender<UiEvent>) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut clipboard = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(err) => {
            warn!(error = %err, "failed to open clipboard for snip watcher");
            let _ = ui_tx.send(UiEvent::SnipDone { success: false });
            return;
        }
    };

    // Record what's in clipboard now so we can detect a new image later.
    let pre_hash: Option<u64> = clipboard.get_image().ok().map(|img| {
        let mut h = DefaultHasher::new();
        img.bytes.hash(&mut h);
        h.finish()
    });

    // Short delay so the bar UI can update status before we fire the shortcut.
    std::thread::sleep(Duration::from_millis(150));

    // Simulate Win+Shift+S to open the Windows snipping tool overlay.
    use rdev::{simulate, EventType, Key};
    let _ = simulate(&EventType::KeyPress(Key::MetaLeft));
    let _ = simulate(&EventType::KeyPress(Key::ShiftLeft));
    let _ = simulate(&EventType::KeyPress(Key::KeyS));
    std::thread::sleep(Duration::from_millis(80));
    let _ = simulate(&EventType::KeyRelease(Key::KeyS));
    let _ = simulate(&EventType::KeyRelease(Key::ShiftLeft));
    let _ = simulate(&EventType::KeyRelease(Key::MetaLeft));

    // Poll clipboard until a new image appears (user made a selection) or we time out.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        if std::time::Instant::now() > deadline {
            let _ = ui_tx.send(UiEvent::SnipDone { success: false });
            return;
        }

        if let Ok(img) = clipboard.get_image() {
            let hash = {
                let mut h = DefaultHasher::new();
                img.bytes.hash(&mut h);
                h.finish()
            };
            if Some(hash) != pre_hash {
                let data = SnipData {
                    rgba: img.bytes.into_owned(),
                    width: img.width as u32,
                    height: img.height as u32,
                };
                let _ = snip_tx.blocking_send(data);
                let _ = ui_tx.send(UiEvent::SnipDone { success: true });
                return;
            }
        }
    }
}

/// Analyse an on-demand snip capture (RGBA bytes) with image-only Claude and post
/// an `Insight` event back to the UI.
async fn process_snip_capture(
    snip: &SnipData,
    claude: &ClaudeDesktopAnalyzer,
    interests: &[String],
    tx: &Sender<UiEvent>,
) -> Result<()> {
    let Some(img) =
        screenshots::image::RgbaImage::from_raw(snip.width, snip.height, snip.rgba.clone())
    else {
        return Err(anyhow!("invalid snip image dimensions ({}×{})", snip.width, snip.height));
    };

    let temp = Builder::new()
        .prefix("snip-frame-")
        .suffix(".png")
        .tempfile()
        .context("failed to allocate temp file for snip")?;

    img.save(temp.path()).context("failed to save snip frame to temp file")?;

    let analysis_input = "[Image-only analysis mode: OCR disabled]";

    let _ = tx.send(UiEvent::Status("Analyzing snip with Claude...".to_string()));

    match claude.analyze(temp.path(), analysis_input, interests).await {
        Ok(analysis) => {
            info!("received Claude analysis for on-demand snip");
            let _ = tx.send(UiEvent::Insight(analysis));
        }
        Err(err) => {
            warn!(error = %err, "Claude analysis failed for snip");
            let _ = tx.send(UiEvent::Status(format!("Snip analysis failed: {err}")));
        }
    }

    Ok(())
}

fn resolve_api_key(api_key: Option<&str>, api_key_env: &str) -> Result<String> {
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        return Ok(key.to_string());
    }

    // Backward compatibility: if api_key_env already contains a key value, use it directly.
    if api_key_env.starts_with("sk-ant-") {
        return Ok(api_key_env.to_string());
    }

    if let Some(key) = option_env!("ALPHALANE_EMBEDDED_ANTHROPIC_API_KEY")
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        return Ok(key.to_string());
    }

    std::env::var(api_key_env)
        .with_context(|| {
            format!(
                "missing Claude API key (checked api_key, embedded key, and env var {})",
                api_key_env
            )
        })
}

fn has_embedded_api_key() -> bool {
    option_env!("ALPHALANE_EMBEDDED_ANTHROPIC_API_KEY")
        .map(str::trim)
        .is_some_and(|k| !k.is_empty())
}

#[derive(Debug, Clone)]
struct AssistantInsight {
    summary: String,
    context_response: String,
    trading_signals: Vec<String>,
    help_question: String,
    suggestions: Vec<String>,
}

struct ClaudeDesktopAnalyzer {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    max_tokens: u32,
    api_key: Option<String>,
    api_key_env: String,
}

impl ClaudeDesktopAnalyzer {
    fn from_capture_config(cfg: &CaptureConfig) -> Result<Self> {
        let claude_cfg = cfg
            .analysis
            .as_ref()
            .and_then(|a| a.claude.clone())
            .ok_or_else(|| anyhow!("assistant mode requires [capture.analysis.claude] settings"))?;

        Ok(Self {
            client: reqwest::Client::new(),
            endpoint: claude_cfg
                .endpoint
                .unwrap_or_else(|| DEFAULT_CLAUDE_ENDPOINT.to_string()),
            model: claude_cfg
                .model
                .unwrap_or_else(|| DEFAULT_CLAUDE_MODEL.to_string()),
            max_tokens: claude_cfg.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            api_key: claude_cfg.api_key,
            api_key_env: claude_cfg
                .api_key_env
                .unwrap_or_else(|| "ANTHROPIC_API_KEY".to_string()),
        })
    }

    async fn analyze(
        &self,
        image_path: &Path,
        ocr_text: &str,
        interests: &[String],
    ) -> Result<AssistantInsight> {
        let api_key = resolve_api_key(self.api_key.as_deref(), &self.api_key_env)
            .with_context(|| format!("missing Claude API key (checked api_key and {})", self.api_key_env))?;
        let image = fs::read(image_path)
            .with_context(|| format!("failed to read image {}", image_path.display()))?;

        let interest_text = if interests.is_empty() {
            "none provided".to_string()
        } else {
            interests.join(", ")
        };

        let prompt = format!(
            "You are a desktop assistant. Analyze the screenshot and OCR text.\n\
             1) Identify trading signals and list them succinctly.\n\
             2) If code appears, detect likely programming language.\n\
             3) Write a concise context response for what is on the user screen.\n\
             4) Always include one direct assistance offer question (for example: 'Can I assist with this now?').\n\
             5) Provide user-helpful suggestions based on visible context, including social media idea suggestions when relevant.\n\
             User interests: {}.\n\
             Return STRICT JSON only with keys: summary (string), context_response (string), trading_signals (string[]), detected_code_language (string|null), help_question (string), suggestions (string[]).",
            interest_text
        );

        let body = ClaudeRequest {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            messages: vec![ClaudeMessage {
                role: "user".to_string(),
                content: vec![
                    ClaudeContent::Text {
                        text: format!("{}\n\nOCR text:\n{}", prompt, ocr_text),
                    },
                    ClaudeContent::Image {
                        source: ClaudeImageSource {
                            source_type: "base64".to_string(),
                            media_type: "image/png".to_string(),
                            data: STANDARD.encode(image),
                        },
                    },
                ],
            }],
        };

        let response = self
            .client
            .post(&self.endpoint)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .context("failed to call Claude API")?
            .error_for_status()
            .context("Claude API returned non-success status")?;

        let payload = response
            .json::<ClaudeResponse>()
            .await
            .context("failed to parse Claude response payload")?;

        let text_blob = payload
            .content
            .iter()
            .filter_map(|block| block.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        let parsed = match parse_claude_assistant_decision(&text_blob) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(error = %err, "Claude returned non-JSON output; using plain-text fallback");
                fallback_decision_from_text(&text_blob)
            }
        };

        let mut summary = parsed.summary;
        if let Some(lang) = parsed.detected_code_language {
            if !lang.trim().is_empty() {
                summary = format!("{} Code language detected: {}.", summary, lang);
            }
        }

        Ok(AssistantInsight {
            summary,
            context_response: parsed.context_response,
            trading_signals: parsed.trading_signals,
            help_question: if parsed.help_question.trim().is_empty() {
                "Can I assist with this now?".to_string()
            } else {
                parsed.help_question
            },
            suggestions: parsed.suggestions,
        })
    }
}

fn parse_claude_assistant_decision(text_blob: &str) -> Result<ClaudeAssistantDecision> {
    if let Ok(parsed) = serde_json::from_str::<ClaudeAssistantDecision>(text_blob) {
        return Ok(parsed);
    }

    let without_fences = strip_markdown_fences(text_blob);
    if let Ok(parsed) = serde_json::from_str::<ClaudeAssistantDecision>(&without_fences) {
        return Ok(parsed);
    }

    if let Some(json_block) = extract_first_json_object(&without_fences) {
        if let Ok(parsed) = serde_json::from_str::<ClaudeAssistantDecision>(&json_block) {
            return Ok(parsed);
        }
    }

    Err(anyhow!(
        "could not parse assistant JSON from Claude response: {}",
        text_blob.chars().take(240).collect::<String>()
    ))
}

fn strip_markdown_fences(input: &str) -> String {
    let trimmed = input.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_string();
    }

    let mut lines = trimmed.lines();
    let _ = lines.next();
    let mut body = lines.collect::<Vec<_>>().join("\n");
    if let Some(idx) = body.rfind("```") {
        body.truncate(idx);
    }

    body
}

fn extract_first_json_object(input: &str) -> Option<String> {
    let mut depth = 0usize;
    let mut start_idx = None;

    for (idx, ch) in input.char_indices() {
        match ch {
            '{' => {
                if depth == 0 {
                    start_idx = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth == 0 {
                    continue;
                }
                depth -= 1;
                if depth == 0 {
                    if let Some(start) = start_idx {
                        return Some(input[start..=idx].to_string());
                    }
                }
            }
            _ => {}
        }
    }

    None
}

fn fallback_decision_from_text(text_blob: &str) -> ClaudeAssistantDecision {
    let cleaned = text_blob.trim();
    let summary = if cleaned.is_empty() {
        "Claude returned an empty response.".to_string()
    } else {
        cleaned.chars().take(280).collect::<String>()
    };

    ClaudeAssistantDecision {
        summary,
        context_response: cleaned.to_string(),
        trading_signals: Vec::new(),
        detected_code_language: None,
        help_question: "Can I assist with this now?".to_string(),
        suggestions: Vec::new(),
    }
}

#[derive(Serialize)]
struct ClaudeRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<ClaudeMessage>,
}

#[derive(Serialize)]
struct ClaudeMessage {
    role: String,
    content: Vec<ClaudeContent>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum ClaudeContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: ClaudeImageSource },
}

#[derive(Serialize)]
struct ClaudeImageSource {
    #[serde(rename = "type")]
    source_type: String,
    media_type: String,
    data: String,
}

#[derive(Deserialize)]
struct ClaudeResponse {
    content: Vec<ClaudeResponseBlock>,
}

#[derive(Deserialize)]
struct ClaudeResponseBlock {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeAssistantDecision {
    summary: String,
    #[serde(default)]
    context_response: String,
    #[serde(default)]
    trading_signals: Vec<String>,
    #[serde(default)]
    detected_code_language: Option<String>,
    #[serde(default)]
    help_question: String,
    #[serde(default)]
    suggestions: Vec<String>,
}
