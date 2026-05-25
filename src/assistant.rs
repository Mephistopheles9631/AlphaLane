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
    time::Duration,
};
use tempfile::Builder;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::{
    config::{AppConfig, AssistantConfig, CaptureConfig},
    ocr::{run_tesseract, tesseract_probe},
};

const DEFAULT_CLAUDE_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_MAX_TOKENS: u32 = 700;

pub async fn run_desktop_assistant(cfg: &AppConfig) -> Result<()> {
    info!("starting desktop assistant runtime");

    let capture_cfg = cfg
        .capture
        .clone()
        .context("assistant mode requires [capture] config")?;
    let assistant_cfg = cfg.assistant.clone().unwrap_or(AssistantConfig {
        poll_interval_secs: Some(30),
        interests: None,
    });

    let (tx, rx) = mpsc::channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));
    let worker_running = Arc::clone(&running);
    let display_index = capture_cfg.display_index;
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

    let worker_target = Arc::clone(&capture_target);
    tokio::spawn(async move {
        if let Err(err) = assistant_worker_loop(capture_cfg, assistant_cfg, tx, worker_running, worker_target).await {
            error!(error = %err, "assistant worker stopped with error");
        }
    });

    let app_running = Arc::clone(&running);
    let ui_target = Arc::clone(&capture_target);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("AlphaLane Assistant")
            .with_inner_size([420.0, 320.0])
            .with_resizable(true)
            .with_always_on_top(),
        ..Default::default()
    };

    eframe::run_native(
        "AlphaLane Assistant",
        options,
        Box::new(|_cc| Ok(Box::new(AssistantUi::new(rx, app_running, ui_target)))),
    )
    .map_err(|err| anyhow!("assistant UI failed: {err}"))?;

    running.store(false, Ordering::Relaxed);
    Ok(())
}

async fn assistant_worker_loop(
    capture_cfg: CaptureConfig,
    assistant_cfg: AssistantConfig,
    tx: Sender<UiEvent>,
    running: Arc<AtomicBool>,
    capture_target: Arc<Mutex<CaptureTarget>>,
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
    let mut ocr_available = tesseract_probe().is_ok();

    if !ocr_available {
        warn!("tesseract not available; assistant will continue with image-only analysis");
        let _ = tx.send(UiEvent::Health(HealthUpdate {
            name: "Tesseract OCR".to_string(),
            ok: false,
            detail: "tesseract not available; running in image-only fallback mode".to_string(),
        }));
    }

    let _ = tx.send(UiEvent::Status(format!(
        "Assistant started. Capturing every 30 seconds (configured: {}s).",
        configured_poll_interval
    )));

    while running.load(Ordering::Relaxed) {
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

        let preprocessed = if capture_cfg.preprocess_enabled() {
            preprocess_for_ocr(
                image,
                capture_cfg.preprocess_threshold(),
                capture_cfg.preprocess_invert(),
            )
        } else {
            image
        };

        let temp = Builder::new()
            .prefix("assistant-frame-")
            .suffix(".png")
            .tempfile()
            .context("failed to allocate temp image")?;

        preprocessed
            .save(temp.path())
            .context("failed to save frame to temp file")?;

        let normalized = if ocr_available {
            match run_tesseract(temp.path(), &capture_cfg.ocr_lang) {
                Ok(ocr_text) => {
                    let _ = tx.send(UiEvent::Health(HealthUpdate {
                        name: "Tesseract OCR".to_string(),
                        ok: true,
                        detail: format!("OCR command succeeded with language '{}'", capture_cfg.ocr_lang),
                    }));
                    normalize_text(&ocr_text)
                }
                Err(err) => {
                    warn!(error = %err, "tesseract failed; switching assistant to image-only fallback");
                    ocr_available = false;
                    let _ = tx.send(UiEvent::Health(HealthUpdate {
                        name: "Tesseract OCR".to_string(),
                        ok: false,
                        detail: format!("OCR failed; using image-only fallback: {err}"),
                    }));
                    String::new()
                }
            }
        } else {
            String::new()
        };

        let current_hash = if normalized.is_empty() {
            bytes_hash(preprocessed.as_raw())
        } else {
            text_hash(&normalized)
        };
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

        let analysis_input = if normalized.is_empty() {
            "[OCR unavailable or no readable text in frame]"
        } else {
            &normalized
        };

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

fn normalize_text(input: &str) -> String {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_hash(value: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn bytes_hash(value: &[u8]) -> u64 {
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
        let normalized =
            ((u16::from(luma.saturating_sub(min_luma)) * 255) / u16::from(range)) as u8;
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

struct AssistantUi {
    rx: Receiver<UiEvent>,
    running: Arc<AtomicBool>,
    capture_target: Arc<Mutex<CaptureTarget>>,
    status: String,
    summary: String,
    context_response: String,
    help_question: String,
    signals: Vec<String>,
    suggestions: Vec<String>,
    health: Vec<HealthUpdate>,
    picker_open: bool,
    picker_texture: Option<egui::TextureHandle>,
    picker_image_size: [usize; 2],
    drag_anchor: Option<egui::Pos2>,
    drag_current: Option<egui::Pos2>,
    fullscreen_snip_mode: bool,
}

impl AssistantUi {
    fn new(
        rx: Receiver<UiEvent>,
        running: Arc<AtomicBool>,
        capture_target: Arc<Mutex<CaptureTarget>>,
    ) -> Self {
        Self {
            rx,
            running,
            capture_target,
            status: "Initializing assistant...".to_string(),
            summary: String::new(),
            context_response: String::new(),
            help_question: String::new(),
            signals: Vec::new(),
            suggestions: Vec::new(),
            health: Vec::new(),
            picker_open: false,
            picker_texture: None,
            picker_image_size: [0, 0],
            drag_anchor: None,
            drag_current: None,
            fullscreen_snip_mode: false,
        }
    }

    fn upsert_health(&mut self, update: HealthUpdate) {
        if let Some(existing) = self.health.iter_mut().find(|item| item.name == update.name) {
            *existing = update;
        } else {
            self.health.push(update);
        }
    }

    fn start_snip_picker(&mut self, ctx: &egui::Context, fullscreen: bool) {
        let target = read_capture_target(&self.capture_target);
        match capture_display_snapshot(target.display_index) {
            Ok((image, size)) => {
                self.picker_texture = Some(ctx.load_texture(
                    "capture-region-picker",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
                self.picker_image_size = size;
                self.drag_anchor = None;
                self.drag_current = None;
                self.picker_open = !fullscreen;
                self.fullscreen_snip_mode = fullscreen;
                if fullscreen {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                    self.status = "Snip mode active. Drag to select, Enter to apply, Esc to cancel.".to_string();
                }
            }
            Err(err) => {
                self.status = format!("Failed to open capture selector: {err}");
            }
        }
    }

    fn stop_fullscreen_snip(&mut self, ctx: &egui::Context, canceled: bool) {
        self.fullscreen_snip_mode = false;
        self.drag_anchor = None;
        self.drag_current = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        if canceled {
            self.status = "Capture selection canceled.".to_string();
        }
    }

    fn apply_selection_rect(&mut self, image_rect: egui::Rect, selection_rect: egui::Rect) {
        let target_preview = map_selection_rect_to_capture_region(
            image_rect,
            selection_rect,
            self.picker_image_size,
            read_capture_target(&self.capture_target),
        );
        write_capture_target(&self.capture_target, target_preview);
        self.status = format!(
            "Capture area updated: display={} x={} y={} w={} h={}",
            target_preview.display_index,
            target_preview.x,
            target_preview.y,
            target_preview.width,
            target_preview.height
        );
    }

    fn render_fullscreen_snip(&mut self, ctx: &egui::Context) {
        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);

        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.stop_fullscreen_snip(ctx, true);
            return;
        }

        let mut cancel_clicked = false;
        let mut apply_clicked = false;

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let Some(texture) = self.picker_texture.as_ref() else {
                    ui.label("No preview available.");
                    return;
                };

                let panel_rect = ui.max_rect();
                let image_size = texture.size_vec2();
                let scale = (panel_rect.width() / image_size.x)
                    .min(panel_rect.height() / image_size.y)
                    .max(0.1);
                let draw_size = egui::vec2(image_size.x * scale, image_size.y * scale);
                let image_rect = egui::Rect::from_center_size(panel_rect.center(), draw_size);

                let response = ui.put(
                    image_rect,
                    egui::Image::new(texture)
                        .fit_to_exact_size(draw_size)
                        .sense(egui::Sense::click_and_drag()),
                );

                if response.drag_started() {
                    self.drag_anchor = response.interact_pointer_pos();
                    self.drag_current = self.drag_anchor;
                }

                if response.dragged() {
                    self.drag_current = response.interact_pointer_pos();
                }

                let painter = ui.painter();
                painter.rect_filled(panel_rect, 0.0, egui::Color32::from_black_alpha(120));

                painter.text(
                    egui::pos2(panel_rect.min.x + 20.0, panel_rect.min.y + 20.0),
                    egui::Align2::LEFT_TOP,
                    "Snip mode: drag to select, Enter to apply, Esc to cancel",
                    egui::TextStyle::Heading.resolve(ui.style()),
                    egui::Color32::WHITE,
                );

                if let Some(selection_rect) = current_drag_rect(self.drag_anchor, self.drag_current, image_rect) {
                    let dim = egui::Color32::from_black_alpha(160);

                    painter.rect_filled(
                        egui::Rect::from_min_max(image_rect.min, egui::pos2(image_rect.max.x, selection_rect.min.y)),
                        0.0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(image_rect.min.x, selection_rect.max.y), image_rect.max),
                        0.0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(image_rect.min.x, selection_rect.min.y), egui::pos2(selection_rect.min.x, selection_rect.max.y)),
                        0.0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(selection_rect.max.x, selection_rect.min.y), egui::pos2(image_rect.max.x, selection_rect.max.y)),
                        0.0,
                        dim,
                    );

                    painter.rect_stroke(
                        selection_rect,
                        0.0,
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(56, 189, 248)),
                        egui::StrokeKind::Inside,
                    );

                    let target_preview = map_selection_rect_to_capture_region(
                        image_rect,
                        selection_rect,
                        self.picker_image_size,
                        read_capture_target(&self.capture_target),
                    );

                    painter.text(
                        egui::pos2(selection_rect.min.x + 8.0, selection_rect.min.y - 8.0),
                        egui::Align2::LEFT_BOTTOM,
                        format!(
                            "x={} y={} w={} h={}",
                            target_preview.x,
                            target_preview.y,
                            target_preview.width,
                            target_preview.height
                        ),
                        egui::TextStyle::Body.resolve(ui.style()),
                        egui::Color32::WHITE,
                    );

                    apply_clicked = ctx.input(|input| input.key_pressed(egui::Key::Enter));
                    if apply_clicked {
                        self.apply_selection_rect(image_rect, selection_rect);
                    }
                }

                let cancel_rect = egui::Rect::from_min_size(
                    egui::pos2(panel_rect.max.x - 130.0, panel_rect.min.y + 16.0),
                    egui::vec2(110.0, 32.0),
                );
                cancel_clicked = ui
                    .put(cancel_rect, egui::Button::new("Cancel (Esc)"))
                    .clicked();
            });

        if apply_clicked {
            self.stop_fullscreen_snip(ctx, false);
            return;
        }

        if cancel_clicked {
            self.stop_fullscreen_snip(ctx, true);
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
                UiEvent::Status(message) => {
                    self.status = message;
                }
                UiEvent::Insight(insight) => {
                    self.status = format!(
                        "Screen changed. {}",
                        insight.help_question
                    );
                    self.summary = insight.summary;
                    self.context_response = insight.context_response;
                    self.help_question = insight.help_question;
                    self.signals = insight.trading_signals;
                    self.suggestions = insight.suggestions;
                }
                UiEvent::Health(update) => {
                    self.upsert_health(update);
                }
            }
        }

        if self.fullscreen_snip_mode {
            self.render_fullscreen_snip(ctx);
            ctx.request_repaint();
            return;
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("AlphaLane Assistant");
            ui.label(format!("Status: {}", self.status));

            let current_target = read_capture_target(&self.capture_target);
            ui.label(format!(
                "Active capture region: display={} x={} y={} w={} h={}",
                current_target.display_index,
                current_target.x,
                current_target.y,
                current_target.width,
                current_target.height
            ));

            ui.horizontal(|ui| {
                ui.label("Display:");
                let mut display = current_target.display_index as i64;
                if ui.add(egui::DragValue::new(&mut display).range(0..=16)).changed() {
                    let next = CaptureTarget {
                        display_index: display.max(0) as usize,
                        ..current_target
                    };
                    write_capture_target(&self.capture_target, next);
                    self.status = format!("Switched selector to display {}", next.display_index);
                }
            });

            if ui.button("Select Capture Area").clicked() {
                self.start_snip_picker(ctx, false);
            }

            if ui.button("Full-Screen Snip Mode").clicked() {
                self.start_snip_picker(ctx, true);
            }

            if !self.health.is_empty() {
                ui.separator();
                ui.label("Startup health:");

                for section in ["API", "OCR", "Capture", "Config"] {
                    let section_items = self
                        .health
                        .iter()
                        .filter(|check| health_section_for(&check.name) == section)
                        .collect::<Vec<_>>();

                    if section_items.is_empty() {
                        continue;
                    }

                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(section).strong());

                    for check in section_items {
                        ui.horizontal(|ui| {
                            render_health_badge(ui, check.ok);
                            ui.label(egui::RichText::new(&check.name).strong());
                        });
                        ui.label(egui::RichText::new(&check.detail).small());
                    }
                }
            }

            ui.separator();

            if !self.summary.is_empty() {
                ui.label(format!("Summary: {}", self.summary));
            }

            if !self.context_response.is_empty() {
                ui.label(format!("Claude response: {}", self.context_response));
            }

            if !self.signals.is_empty() {
                ui.separator();
                ui.label("Trading signals:");
                for signal in &self.signals {
                    ui.label(format!("- {}", signal));
                }
            }

            if !self.help_question.is_empty() {
                ui.separator();
                ui.label(format!("Need help prompt: {}", self.help_question));
            }

            if !self.suggestions.is_empty() {
                ui.separator();
                ui.label("Suggestions:");
                for suggestion in &self.suggestions {
                    ui.label(format!("- {}", suggestion));
                }
            }
        });

        if self.picker_open {
            if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                self.picker_open = false;
                self.drag_anchor = None;
                self.drag_current = None;
                self.status = "Capture selection canceled.".to_string();
            }

            let mut keep_open = true;
            egui::Window::new("Snipping Mode")
                .open(&mut keep_open)
                .resizable(true)
                .default_size(egui::vec2(1200.0, 760.0))
                .show(ctx, |ui| {
                    ui.label("Drag to draw a capture box. Press Enter to apply, Esc to cancel.");

                    let Some(texture) = self.picker_texture.as_ref() else {
                        ui.label("No preview available.");
                        return;
                    };

                    let avail = ui.available_size_before_wrap();
                    let image_size = texture.size_vec2();
                    let scale = (avail.x / image_size.x)
                        .min(avail.y / image_size.y)
                        .max(0.1);
                    let draw_size = egui::vec2(image_size.x * scale, image_size.y * scale);

                    let response = ui.add(
                        egui::Image::new(texture)
                            .fit_to_exact_size(draw_size)
                            .sense(egui::Sense::click_and_drag()),
                    );

                    if response.drag_started() {
                        self.drag_anchor = response.interact_pointer_pos();
                        self.drag_current = self.drag_anchor;
                    }

                    if response.dragged() {
                        self.drag_current = response.interact_pointer_pos();
                    }

                    if let Some(selection_rect) = current_drag_rect(self.drag_anchor, self.drag_current, response.rect) {
                        let painter = ui.painter();
                        let dim = egui::Color32::from_black_alpha(140);

                        painter.rect_filled(
                            egui::Rect::from_min_max(response.rect.min, egui::pos2(response.rect.max.x, selection_rect.min.y)),
                            0.0,
                            dim,
                        );
                        painter.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(response.rect.min.x, selection_rect.max.y), response.rect.max),
                            0.0,
                            dim,
                        );
                        painter.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(response.rect.min.x, selection_rect.min.y), egui::pos2(selection_rect.min.x, selection_rect.max.y)),
                            0.0,
                            dim,
                        );
                        painter.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(selection_rect.max.x, selection_rect.min.y), egui::pos2(response.rect.max.x, selection_rect.max.y)),
                            0.0,
                            dim,
                        );

                        painter.rect_stroke(
                            selection_rect,
                            0.0,
                            egui::Stroke::new(2.0, egui::Color32::from_rgb(56, 189, 248)),
                            egui::StrokeKind::Inside,
                        );

                        let target_preview = map_selection_rect_to_capture_region(
                            response.rect,
                            selection_rect,
                            self.picker_image_size,
                            read_capture_target(&self.capture_target),
                        );
                        ui.label(format!(
                            "Selection: x={} y={} w={} h={} (display {})",
                            target_preview.x,
                            target_preview.y,
                            target_preview.width,
                            target_preview.height,
                            target_preview.display_index
                        ));

                        let apply_clicked = ui.button("Apply Selection").clicked();
                        let enter_pressed = ui.input(|input| input.key_pressed(egui::Key::Enter));
                        if apply_clicked || enter_pressed {
                            self.apply_selection_rect(response.rect, selection_rect);
                            self.picker_open = false;
                            self.drag_anchor = None;
                            self.drag_current = None;
                        }
                    }

                    if ui.button("Cancel").clicked() {
                        self.picker_open = false;
                        self.drag_anchor = None;
                        self.drag_current = None;
                        self.status = "Capture selection canceled.".to_string();
                    }
                });
            self.picker_open = keep_open;
        }

        ctx.request_repaint_after(Duration::from_millis(250));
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

fn capture_display_snapshot(display_index: usize) -> Result<(egui::ColorImage, [usize; 2])> {
    let screens = Screen::all().context("failed to enumerate displays for region picker")?;
    let screen = screens
        .get(display_index)
        .with_context(|| format!("display index {} is out of range", display_index))?;
    let image = screen
        .capture()
        .context("failed to capture full display for region picker")?;

    let size = [image.width() as usize, image.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    Ok((color, size))
}

fn map_selection_rect_to_capture_region(
    image_rect: egui::Rect,
    selection_rect: egui::Rect,
    image_size: [usize; 2],
    current_target: CaptureTarget,
) -> CaptureTarget {
    let selection_rect = selection_rect.intersect(image_rect);
    let (ax, ay) = map_point_to_image(selection_rect.min, image_rect, image_size);
    let (bx, by) = map_point_to_image(selection_rect.max, image_rect, image_size);

    let min_x = ax.min(bx);
    let max_x = ax.max(bx);
    let min_y = ay.min(by);
    let max_y = ay.max(by);

    CaptureTarget {
        display_index: current_target.display_index,
        x: min_x as i32,
        y: min_y as i32,
        width: (max_x.saturating_sub(min_x)).max(1),
        height: (max_y.saturating_sub(min_y)).max(1),
    }
}

fn current_drag_rect(
    anchor: Option<egui::Pos2>,
    current: Option<egui::Pos2>,
    bounds: egui::Rect,
) -> Option<egui::Rect> {
    let (Some(anchor), Some(current)) = (anchor, current) else {
        return None;
    };

    Some(egui::Rect::from_two_pos(anchor, current).intersect(bounds))
}

fn map_point_to_image(point: egui::Pos2, image_rect: egui::Rect, image_size: [usize; 2]) -> (u32, u32) {
    let nx = ((point.x - image_rect.min.x) / image_rect.width()).clamp(0.0, 1.0);
    let ny = ((point.y - image_rect.min.y) / image_rect.height()).clamp(0.0, 1.0);

    let w = image_size[0].saturating_sub(1) as f32;
    let h = image_size[1].saturating_sub(1) as f32;
    ((nx * w).round() as u32, (ny * h).round() as u32)
}

enum UiEvent {
    Status(String),
    Insight(AssistantInsight),
    Health(HealthUpdate),
}

#[derive(Debug, Clone)]
struct HealthUpdate {
    name: String,
    ok: bool,
    detail: String,
}

fn health_section_for(name: &str) -> &'static str {
    if name.contains("Claude") || name.contains("API") {
        "API"
    } else if name.contains("Tesseract") || name.contains("OCR") {
        "OCR"
    } else if name.contains("Screen") || name.contains("Capture") {
        "Capture"
    } else {
        "Config"
    }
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

    let tesseract_ready = tesseract_probe();
    checks.push(HealthUpdate {
        name: "Tesseract OCR".to_string(),
        ok: tesseract_ready.is_ok(),
        detail: match tesseract_ready {
            Ok((path, source)) => format!("tesseract ready via {} ({})", source, path.display()),
            Err(err) => err.to_string(),
        },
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
