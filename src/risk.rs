use anyhow::{bail, Result};
use std::{collections::{HashMap, HashSet}, time::{Duration, Instant}};

use crate::{config::RiskConfig, signal::TradeSignal};

pub struct RiskEngine {
    dry_run: bool,
    allowlist: HashSet<String>,
    min_confidence: f64,
    max_price: f64,
    cooldown: Duration,
    last_seen: HashMap<String, Instant>,
}

impl RiskEngine {
    pub fn new(config: &RiskConfig) -> Self {
        let allowlist = config
            .allowlist_tokens
            .iter()
            .map(|token| token.to_uppercase())
            .collect();

        Self {
            dry_run: config.dry_run,
            allowlist,
            min_confidence: config.min_confidence,
            max_price: config.max_price,
            cooldown: Duration::from_secs(config.cooldown_secs),
            last_seen: HashMap::new(),
        }
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn validate(&mut self, signal: &TradeSignal) -> Result<()> {
        if signal.confidence < self.min_confidence {
            bail!("signal confidence too low")
        }
        if !self.allowlist.contains(&signal.token) {
            bail!("token {} is not in allowlist", signal.token)
        }
        if signal.price <= 0.0 || signal.price > self.max_price {
            bail!("price is out of allowed bounds")
        }

        let key = format!("{}:{:?}", signal.token, signal.side);
        if let Some(last_time) = self.last_seen.get(&key)
            && last_time.elapsed() < self.cooldown
        {
            bail!("signal is inside cooldown window")
        }
        self.last_seen.insert(key, Instant::now());

        Ok(())
    }
}
