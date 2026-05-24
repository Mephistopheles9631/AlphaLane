use anyhow::{Context, Result};
use std::{fs::File, io::{self, BufRead, BufReader}, path::Path};
use tracing::{info, warn};

use crate::{
    config::AppConfig,
    executor::DexExecutor,
    parser::SignalParser,
    risk::RiskEngine,
};

pub struct MonitorEngine {
    parser: SignalParser,
    risk: RiskEngine,
    executor: DexExecutor,
}

impl MonitorEngine {
    pub fn new(config: &AppConfig) -> Result<Self> {
        Ok(Self {
            parser: SignalParser::new(&config.parser)?,
            risk: RiskEngine::new(&config.risk),
            executor: DexExecutor::new(&config.execution),
        })
    }

    pub async fn process_feed_file(&mut self, path: &Path, once: bool) -> Result<()> {
        let file = File::open(path)
            .with_context(|| format!("failed to open feed file {}", path.display()))?;
        let reader = BufReader::new(file);

        for line in reader.lines() {
            let line = line.context("failed to read line from feed")?;
            self.process_text_line(&line).await;
            if once {
                break;
            }
        }

        Ok(())
    }

    pub async fn process_stdin(&mut self) -> Result<()> {
        let stdin = io::stdin();
        let locked = stdin.lock();

        for line in locked.lines() {
            let line = line.context("failed to read line from stdin")?;
            self.process_text_line(&line).await;
        }

        Ok(())
    }

    pub async fn process_text_line(&mut self, line: &str) {
        if let Some(signal) = self.parser.parse_message(line) {
            match self.risk.validate(&signal) {
                Ok(()) => {
                    info!(
                        token = %signal.token,
                        side = ?signal.side,
                        price = signal.price,
                        "valid signal detected"
                    );
                    if let Err(err) = self.executor.submit(&signal, self.risk.dry_run()).await {
                        warn!(error = %err, "dex submission failed");
                    }
                }
                Err(err) => {
                    warn!(error = %err, "signal rejected by risk engine");
                }
            }
        }
    }
}
