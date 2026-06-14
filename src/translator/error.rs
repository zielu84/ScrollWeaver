use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TranslatorError {
    #[error("translation rate limited")]
    RateLimited {
        retry_after: Option<Duration>,
    },

    #[error("translation quota exhausted")]
    QuotaExhausted,

    #[error("transient translation error: {message}")]
    Transient {
        message: String,
        retry_after: Option<Duration>,
    },
}

impl TranslatorError {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => *retry_after,
            Self::Transient { retry_after, .. } => *retry_after,
            Self::QuotaExhausted => None,
        }
    }
}
