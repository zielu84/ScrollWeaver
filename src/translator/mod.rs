mod dummy;
mod error;
mod openai_compat;

use anyhow::Result;

use crate::config::{ProviderConfig, TranslatorConfig};

pub use dummy::DummyTranslator;
pub use error::TranslatorError;
pub use openai_compat::{validate_openai_compat_api_key, OpenAiCompatTranslator};

pub trait Translator: Send + Sync {
    fn translate_batch(&self, texts: &[String], target_lang: &str) -> Result<Vec<String>>;
}

pub fn build_translator(
    provider: &str,
    config: &TranslatorConfig,
) -> Result<Box<dyn Translator>> {
    let provider_config = config
        .providers
        .get(provider)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {provider}"))?;

    match provider_config {
        ProviderConfig::Dummy { prefix } => Ok(Box::new(DummyTranslator::new(prefix.clone()))),
        ProviderConfig::OpenaiCompat {
            base_url,
            model,
            api_key_env,
            timeout_secs,
        } => Ok(Box::new(OpenAiCompatTranslator::new(
            base_url.clone(),
            model.clone(),
            api_key_env.clone(),
            *timeout_secs,
        )?)),
    }
}
