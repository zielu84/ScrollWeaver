use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct TranslatorConfig {
    pub default_provider: String,
    #[serde(default)]
    pub translation: TranslationSettings,
    pub providers: HashMap<String, ProviderConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TranslationSettings {
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_max_retries")]
    pub max_retries_transient: u32,
    #[serde(default = "default_true")]
    pub checkpoint_every_batch: bool,
    #[serde(default = "default_max_parallel_batches")]
    pub max_parallel_batches: usize,
}

impl Default for TranslationSettings {
    fn default() -> Self {
        Self {
            batch_size: default_batch_size(),
            max_retries_transient: default_max_retries(),
            checkpoint_every_batch: true,
            max_parallel_batches: default_max_parallel_batches(),
        }
    }
}

impl TranslationSettings {
    pub fn with_cli_overrides(
        mut self,
        parallel_batches: Option<usize>,
        batch_size: Option<usize>,
    ) -> Self {
        if let Some(n) = parallel_batches {
            self.max_parallel_batches = n.max(1);
        }
        if let Some(n) = batch_size {
            self.batch_size = n.max(1);
        }
        self
    }

    pub fn with_parallel_batches_override(self, parallel_batches: Option<usize>) -> Self {
        self.with_cli_overrides(parallel_batches, None)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderConfig {
    Dummy {
        #[serde(default = "default_dummy_prefix")]
        prefix: String,
    },
    OpenaiCompat {
        base_url: String,
        model: String,
        api_key_env: String,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
}

fn default_batch_size() -> usize {
    150
}

fn default_max_retries() -> u32 {
    3
}

fn default_max_parallel_batches() -> usize {
    1
}

fn default_true() -> bool {
    true
}

fn default_dummy_prefix() -> String {
    "[{lang}]".to_string()
}

fn default_timeout_secs() -> u64 {
    120
}

pub fn load_translator_config(path: &Path) -> Result<TranslatorConfig> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("read translator config: {}", path.display()))?;
    let config: TranslatorConfig = toml::from_str(&contents)
        .with_context(|| format!("parse translator config: {}", path.display()))?;
    Ok(config)
}
