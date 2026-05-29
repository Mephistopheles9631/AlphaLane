use anyhow::{Context, Result};
use serde::Deserialize;

const EMBEDDED_APP_TOML: &str = include_str!("../config/app.toml");

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub parser: ParserConfig,
    pub risk: RiskConfig,
    pub execution: ExecutionConfig,
    #[cfg(feature = "desktop-assistant")]
    pub assistant: Option<AssistantConfig>,
    #[cfg(feature = "screen-capture")]
    pub capture: Option<CaptureConfig>,
}

#[cfg(feature = "desktop-assistant")]
#[derive(Debug, Clone, Deserialize)]
pub struct AssistantConfig {
    pub poll_interval_secs: Option<u64>,
    pub interests: Option<Vec<String>>,
    pub bar_position: Option<String>,
}

#[cfg(feature = "desktop-assistant")]
impl AssistantConfig {
    pub fn poll_interval_secs(&self) -> u64 {
        self.poll_interval_secs.unwrap_or(30)
    }

    pub fn interests(&self) -> Vec<String> {
        self.interests.clone().unwrap_or_default()
    }

    /// One of: "top" | "bottom" | "left" | "right"  (default "top")
    pub fn bar_position(&self) -> &str {
        self.bar_position.as_deref().unwrap_or("top")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ParserConfig {
    pub rules: Vec<RuleConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuleConfig {
    pub name: String,
    pub pattern: String,
    pub min_confidence: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RiskConfig {
    pub dry_run: bool,
    pub allowlist_tokens: Vec<String>,
    pub min_confidence: f64,
    pub max_price: f64,
    pub cooldown_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecutionConfig {
    pub dex_api_url: String,
    pub api_key: Option<String>,
}

#[cfg(feature = "screen-capture")]
#[derive(Debug, Clone, Deserialize)]
pub struct CaptureConfig {
    pub display_index: usize,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub poll_interval_ms: u64,
    pub ocr_lang: String,
    pub keywords: Vec<String>,
    pub preprocessing: Option<PreprocessConfig>,
    pub analysis: Option<AnalysisConfig>,
}

#[cfg(feature = "screen-capture")]
#[derive(Debug, Clone, Deserialize)]
pub struct PreprocessConfig {
    pub enabled: Option<bool>,
    pub threshold: Option<u8>,
    pub invert: Option<bool>,
}

#[cfg(feature = "screen-capture")]
#[derive(Debug, Clone, Deserialize)]
pub struct AnalysisConfig {
    pub provider: Option<String>,
    pub prompt: Option<String>,
    pub claude: Option<ClaudeConfig>,
}

#[cfg(feature = "screen-capture")]
#[derive(Debug, Clone, Deserialize)]
pub struct ClaudeConfig {
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
}

#[cfg(feature = "screen-capture")]
impl CaptureConfig {
    pub fn preprocess_enabled(&self) -> bool {
        self.preprocessing
            .as_ref()
            .and_then(|p| p.enabled)
            .unwrap_or(true)
    }

    pub fn preprocess_threshold(&self) -> u8 {
        self.preprocessing
            .as_ref()
            .and_then(|p| p.threshold)
            .unwrap_or(160)
    }

    pub fn preprocess_invert(&self) -> bool {
        self.preprocessing
            .as_ref()
            .and_then(|p| p.invert)
            .unwrap_or(false)
    }

    pub fn analysis_provider(&self) -> &str {
        self.analysis
            .as_ref()
            .and_then(|a| a.provider.as_deref())
            .unwrap_or("local")
    }
}

impl AppConfig {
    pub fn load_embedded_default() -> Result<Self> {
        let parsed = toml::from_str::<Self>(EMBEDDED_APP_TOML)
            .context("invalid embedded default config (config/app.toml)")?;
        Ok(parsed)
    }
}
