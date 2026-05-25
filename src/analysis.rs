#![cfg(feature = "screen-capture")]

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{env, fs, path::Path};

use crate::{
    config::{CaptureConfig, ClaudeConfig},
    keyword::text_contains_keywords,
};

const DEFAULT_CLAUDE_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_CLAUDE_MAX_TOKENS: u32 = 512;

pub struct AnalysisResult {
    pub matched: bool,
    pub lines: Vec<String>,
    pub reason: String,
}

pub enum AnalysisEngine {
    Local,
    Claude(ClaudeVisionEngine),
}

impl AnalysisEngine {
    pub fn from_config(cfg: &CaptureConfig) -> Result<Self> {
        match cfg.analysis_provider().to_ascii_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "claude" => {
                let claude_cfg = cfg
                    .analysis
                    .as_ref()
                    .and_then(|a| a.claude.clone())
                    .ok_or_else(|| anyhow!("analysis.provider=claude requires [capture.analysis.claude] settings"))?;
                Ok(Self::Claude(ClaudeVisionEngine::new(claude_cfg)))
            }
            other => Err(anyhow!("unsupported analysis provider: {other}")),
        }
    }

    pub async fn analyze(
        &self,
        cfg: &CaptureConfig,
        ocr_text: &str,
        image_path: &Path,
    ) -> Result<AnalysisResult> {
        match self {
            Self::Local => analyze_local(cfg, ocr_text),
            Self::Claude(engine) => engine.analyze(cfg, ocr_text, image_path).await,
        }
    }
}

fn analyze_local(cfg: &CaptureConfig, ocr_text: &str) -> Result<AnalysisResult> {
    if !text_contains_keywords(ocr_text, &cfg.keywords) {
        return Ok(AnalysisResult {
            matched: false,
            lines: Vec::new(),
            reason: "no keyword matched".to_string(),
        });
    }

    let lines = ocr_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();

    Ok(AnalysisResult {
        matched: !lines.is_empty(),
        lines,
        reason: "local keyword analysis matched".to_string(),
    })
}

pub struct ClaudeVisionEngine {
    client: reqwest::Client,
    api_key: Option<String>,
    api_key_env: String,
    endpoint: String,
    model: String,
    max_tokens: u32,
}

impl ClaudeVisionEngine {
    pub fn new(cfg: ClaudeConfig) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_key: cfg.api_key,
            api_key_env: cfg.api_key_env.unwrap_or_else(|| "ANTHROPIC_API_KEY".to_string()),
            endpoint: cfg.endpoint.unwrap_or_else(|| DEFAULT_CLAUDE_ENDPOINT.to_string()),
            model: cfg.model.unwrap_or_else(|| DEFAULT_CLAUDE_MODEL.to_string()),
            max_tokens: cfg.max_tokens.unwrap_or(DEFAULT_CLAUDE_MAX_TOKENS),
        }
    }

    async fn analyze(
        &self,
        cfg: &CaptureConfig,
        ocr_text: &str,
        image_path: &Path,
    ) -> Result<AnalysisResult> {
        let api_key = resolve_api_key(self.api_key.as_deref(), &self.api_key_env)
            .with_context(|| format!("missing Claude API key (checked api_key and env var {})", self.api_key_env))?;
        let image = fs::read(image_path)
            .with_context(|| format!("failed to read image {}", image_path.display()))?;
        let image_base64 = STANDARD.encode(image);

        let prompt = cfg
            .analysis
            .as_ref()
            .and_then(|a| a.prompt.clone())
            .unwrap_or_else(default_prompt);

        let request_body = ClaudeRequest {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            messages: vec![ClaudeMessage {
                role: "user".to_string(),
                content: vec![
                    ClaudeContent::Text {
                        text: format!(
                            "{}\n\nKeywords: {}\n\nOCR text:\n{}",
                            prompt,
                            cfg.keywords.join(", "),
                            ocr_text
                        ),
                    },
                    ClaudeContent::Image {
                        source: ClaudeImageSource {
                            source_type: "base64".to_string(),
                            media_type: "image/png".to_string(),
                            data: image_base64,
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
            .json(&request_body)
            .send()
            .await
            .context("failed to call Claude API")?
            .error_for_status()
            .context("Claude API returned non-success status")?;

        let payload = response
            .json::<ClaudeResponse>()
            .await
            .context("failed to parse Claude API response")?;

        let text_blob = payload
            .content
            .iter()
            .filter_map(|block| block.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        let decision = serde_json::from_str::<ClaudeDecision>(&text_blob)
            .context("Claude response was not valid JSON decision output")?;

        Ok(AnalysisResult {
            matched: decision.matched,
            lines: decision.lines,
            reason: decision.reason,
        })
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

    env::var(api_key_env).with_context(|| {
        format!(
            "missing Claude API key (checked api_key, embedded key, and env var {})",
            api_key_env
        )
    })
}

fn default_prompt() -> String {
    "Analyze the screenshot + OCR text and decide if this likely contains a trade signal. Return ONLY strict JSON with shape: {\"matched\": boolean, \"lines\": string[], \"reason\": string}. If uncertain, set matched=false.".to_string()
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
struct ClaudeDecision {
    matched: bool,
    #[serde(default)]
    lines: Vec<String>,
    #[serde(default)]
    reason: String,
}
