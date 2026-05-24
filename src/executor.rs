use anyhow::Result;
use reqwest::Client;
use serde::Serialize;
use tracing::info;

use crate::{config::ExecutionConfig, signal::{Side, TradeSignal}};

#[derive(Debug, Serialize)]
struct DexOrder {
    token: String,
    side: String,
    trigger_price: f64,
    source_rule: String,
}

pub struct DexExecutor {
    client: Client,
    endpoint: String,
    api_key: Option<String>,
}

impl DexExecutor {
    pub fn new(config: &ExecutionConfig) -> Self {
        Self {
            client: Client::new(),
            endpoint: config.dex_api_url.clone(),
            api_key: config.api_key.clone(),
        }
    }

    pub async fn submit(&self, signal: &TradeSignal, dry_run: bool) -> Result<()> {
        if dry_run {
            info!(
                token = %signal.token,
                side = ?signal.side,
                price = signal.price,
                "dry-run enabled; skipping DEX API call"
            );
            return Ok(());
        }

        let side = match signal.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        };

        let payload = DexOrder {
            token: signal.token.clone(),
            side: side.to_string(),
            trigger_price: signal.price,
            source_rule: signal.rule_name.clone(),
        };

        let mut request = self.client.post(&self.endpoint).json(&payload);
        if let Some(key) = &self.api_key {
            request = request.header("Authorization", format!("Bearer {}", key));
        }

        let response = request.send().await?;
        response.error_for_status()?;

        info!("submitted signal to DEX API");
        Ok(())
    }
}
