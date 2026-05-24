use anyhow::{Context, Result};
use regex::Regex;

use crate::{config::ParserConfig, signal::{Side, TradeSignal}};

struct CompiledRule {
    name: String,
    regex: Regex,
    min_confidence: f64,
}

pub struct SignalParser {
    rules: Vec<CompiledRule>,
}

impl SignalParser {
    pub fn new(config: &ParserConfig) -> Result<Self> {
        let mut rules = Vec::with_capacity(config.rules.len());
        for rule in &config.rules {
            let regex = Regex::new(&rule.pattern)
                .with_context(|| format!("invalid regex in rule {}", rule.name))?;
            rules.push(CompiledRule {
                name: rule.name.clone(),
                regex,
                min_confidence: rule.min_confidence,
            });
        }

        Ok(Self { rules })
    }

    pub fn parse_message(&self, message: &str) -> Option<TradeSignal> {
        for rule in &self.rules {
            let Some(captures) = rule.regex.captures(message) else {
                continue;
            };

            let token = captures.name("token")?.as_str().to_uppercase();
            let side_raw = captures.name("side")?.as_str().to_ascii_lowercase();
            let side = match side_raw.as_str() {
                "buy" | "long" => Side::Buy,
                "sell" | "short" => Side::Sell,
                _ => return None,
            };

            let price_raw = captures.name("price")?.as_str();
            let price = price_raw.parse::<f64>().ok()?;

            return Some(TradeSignal {
                rule_name: rule.name.clone(),
                token,
                side,
                price,
                confidence: rule.min_confidence,
                raw_message: message.to_string(),
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ParserConfig, RuleConfig};

    #[test]
    fn parses_expected_signal() {
        let parser = SignalParser::new(&ParserConfig {
            rules: vec![RuleConfig {
                name: "basic".to_string(),
                pattern: r"SIGNAL:\s*(?<side>BUY|SELL)\s+(?<token>[A-Za-z0-9_]+)\s*@\s*(?<price>[0-9]+(?:\.[0-9]+)?)"
                    .to_string(),
                min_confidence: 0.9,
            }],
        })
        .expect("parser creation should succeed");

        let signal = parser
            .parse_message("SIGNAL: BUY SOL @ 150.50")
            .expect("signal should parse");

        assert_eq!(signal.token, "SOL");
        assert_eq!(signal.price, 150.50);
    }
}
