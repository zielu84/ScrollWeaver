use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use super::error::TranslatorError;
use super::Translator;

const SYSTEM_PROMPT: &str = "You translate document text segments. \
Return ONLY a JSON array of translated strings — exactly one string per input segment, \
same length and order. Never merge, skip, or omit segments. No markdown fences or commentary.";

pub struct OpenAiCompatTranslator {
    client: Client,
    chat_url: String,
    model: String,
    api_key_env: String,
}

impl OpenAiCompatTranslator {
    pub fn new(
        base_url: String,
        model: String,
        api_key_env: String,
        timeout_secs: u64,
    ) -> Result<Self> {
        if let Ok(api_key) = std::env::var(&api_key_env) {
            validate_openai_compat_api_key(&api_key, &base_url)?;
        }

        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_secs.max(1)))
            .build()
            .context("build HTTP client")?;

        let chat_url = format!(
            "{}/chat/completions",
            base_url.trim_end_matches('/')
        );

        Ok(Self {
            client,
            chat_url,
            model,
            api_key_env,
        })
    }
}

/// Rejects common misconfiguration before calling the HTTP API.
pub fn validate_openai_compat_api_key(api_key: &str, base_url: &str) -> Result<()> {
    let key = api_key.trim();
    if key.is_empty() {
        return Ok(());
    }

    let host = base_url.to_ascii_lowercase();
    if key.starts_with("crsr_") && host.contains("openai.com") {
        bail!(
            "CURSOR dashboard keys (crsr_…) cannot call OpenAI at {base_url}. \
            Use OPENAI_API_KEY with provider openai/codex, or run `make translate-cursor` \
            (starts cursor-openai-api proxy; see config/translator.example.toml)."
        );
    }

    Ok(())
}

impl Translator for OpenAiCompatTranslator {
    fn translate_batch(&self, texts: &[String], target_lang: &str) -> Result<Vec<String>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let request = ChatRequest {
            model: self.model.clone(),
            temperature: 0.2,
            messages: vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: SYSTEM_PROMPT.to_string(),
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: build_user_prompt(texts, target_lang),
                },
            ],
        };

        let mut builder = self
            .client
            .post(&self.chat_url)
            .header("Content-Type", "application/json")
            .json(&request);

        if let Some(api_key) = read_api_key(&self.api_key_env)? {
            validate_openai_compat_api_key(&api_key, chat_url_base(&self.chat_url))?;
            builder = builder.header("Authorization", format!("Bearer {api_key}"));
        }

        let response = builder
            .send()
            .map_err(|err| TranslatorError::Transient {
                message: err.to_string(),
                retry_after: None,
            })?;

        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        let body = response
            .text()
            .map_err(|err| TranslatorError::Transient {
                message: err.to_string(),
                retry_after: None,
            })?;

        if status.is_success() {
            return parse_success_response(&body, texts.len());
        }

        Err(map_http_error(status, &body, retry_after).into())
    }
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    temperature: f32,
    messages: Vec<ChatMessage>,
}

#[derive(Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Deserialize)]
struct ApiErrorResponse {
    error: Option<ApiErrorBody>,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    message: Option<String>,
    code: Option<String>,
}

fn chat_url_base(chat_url: &str) -> &str {
    chat_url
        .trim_end_matches("/chat/completions")
        .trim_end_matches('/')
}

fn read_api_key(api_key_env: &str) -> Result<Option<String>> {
    match std::env::var(api_key_env) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(_) => Ok(None),
    }
}

fn build_user_prompt(texts: &[String], target_lang: &str) -> String {
    let payload = TranslationRequestPayload {
        target_lang,
        count: texts.len(),
        texts,
    };
    serde_json::to_string(&payload).expect("serialize translation request")
}

#[derive(Serialize)]
struct TranslationRequestPayload<'a> {
    target_lang: &'a str,
    count: usize,
    texts: &'a [String],
}

fn parse_success_response(body: &str, expected_len: usize) -> Result<Vec<String>> {
    let parsed: ChatResponse = serde_json::from_str(body).context("parse chat completion JSON")?;
    let content = parsed
        .choices
        .first()
        .map(|choice| choice.message.content.as_str())
        .context("chat completion returned no choices")?;

    parse_translation_array(content, expected_len).map_err(|err| {
        let message = err.to_string();
        if message.contains("translation count mismatch") || message.contains("parse translation") {
            TranslatorError::Transient {
                message,
                retry_after: None,
            }
            .into()
        } else {
            err
        }
    })
}

pub fn parse_translation_array(content: &str, expected_len: usize) -> Result<Vec<String>> {
    let json = extract_json_array(content);
    let translations: Vec<String> =
        serde_json::from_str(json).context("parse translation JSON array")?;

    if translations.len() != expected_len {
        bail!(
            "translation count mismatch: expected {expected_len}, got {}",
            translations.len()
        );
    }

    Ok(translations)
}

fn extract_json_array(content: &str) -> &str {
    let trimmed = content.trim();
    let unfenced = strip_markdown_fence(trimmed);

    if let Some(slice) = find_json_array_slice(unfenced) {
        return slice;
    }

    unfenced
}

fn strip_markdown_fence(content: &str) -> &str {
    if !content.starts_with("```") {
        return content;
    }

    content
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim()
}

fn find_json_array_slice(content: &str) -> Option<&str> {
    let start = content.find('[')?;
    let end = find_matching_array_end(&content[start..])?;
    Some(&content[start..start + end + 1])
}

fn find_matching_array_end(content: &str) -> Option<usize> {
    let mut depth = 0_u32;
    let mut in_string = false;
    let mut escape = false;

    for (idx, ch) in content.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }

    None
}

pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let seconds = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
}

fn map_http_error(
    status: StatusCode,
    body: &str,
    retry_after: Option<Duration>,
) -> TranslatorError {
    let mut message = parse_api_error_message(body).unwrap_or_else(|| body.to_string());
    let code = parse_api_error_code(body);

    if code.as_deref() == Some("agent_run_error") || message.contains("Agent run failed") {
        message = format!(
            "{message}. Restart Cursor proxy: docker compose --profile cursor restart cursor-openai-api (or re-run make translate-cursor)"
        );
    }

    match status {
        StatusCode::TOO_MANY_REQUESTS => TranslatorError::RateLimited { retry_after },
        StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN if is_quota_error(&message) => {
            TranslatorError::QuotaExhausted
        }
        StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::BAD_GATEWAY
        | StatusCode::GATEWAY_TIMEOUT
        | StatusCode::REQUEST_TIMEOUT => TranslatorError::Transient {
            message,
            retry_after,
        },
        _ if is_quota_error(&message) => TranslatorError::QuotaExhausted,
        _ if status.as_u16() == 429 => TranslatorError::RateLimited { retry_after },
        _ => TranslatorError::Transient {
            message: format!("HTTP {}: {message}", status.as_u16()),
            retry_after,
        },
    }
}

fn parse_api_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<ApiErrorResponse>(body)
        .ok()
        .and_then(|parsed| parsed.error)
        .and_then(|error| error.code)
}

fn parse_api_error_message(body: &str) -> Option<String> {
    serde_json::from_str::<ApiErrorResponse>(body)
        .ok()
        .and_then(|parsed| parsed.error)
        .and_then(|error| error.message)
}

fn is_quota_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("quota")
        || lower.contains("insufficient")
        || lower.contains("billing")
        || lower.contains("exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderMap;

    #[test]
    fn parses_json_array_from_markdown_fence() {
        let out = parse_translation_array("```json\n[\"a\",\"b\"]\n```", 2).expect("parse");
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn rejects_wrong_number_of_translations() {
        let err = parse_translation_array("[\"only-one\"]", 2).unwrap_err();
        assert!(err.to_string().contains("translation count mismatch"));
    }

    #[test]
    fn extracts_json_array_from_prose_wrapper() {
        let out = parse_translation_array(
            "Here are the translations:\n[\"a\",\"b\"]\nDone.",
            2,
        )
        .expect("parse");
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn parses_retry_after_header_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "42".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(42)));
    }

    #[test]
    fn maps_429_with_retry_after() {
        let err = map_http_error(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"Rate limit reached"}}"#,
            Some(Duration::from_secs(30)),
        );
        assert!(matches!(
            err,
            TranslatorError::RateLimited {
                retry_after: Some(delay)
            } if delay.as_secs() == 30
        ));
    }

    #[test]
    fn rejects_cursor_key_against_openai_host() {
        let err = validate_openai_compat_api_key(
            "crsr_test_key",
            "https://api.openai.com/v1",
        )
        .unwrap_err();
        assert!(err.to_string().contains("crsr_"));
        assert!(err.to_string().contains("OPENAI_API_KEY"));
    }

    #[test]
    fn allows_cursor_key_against_custom_proxy() {
        validate_openai_compat_api_key(
            "crsr_test_key",
            "http://127.0.0.1:8765/v1",
        )
        .expect("custom proxy should be allowed");
    }

    #[test]
    fn maps_quota_message_to_quota_exhausted() {
        let err = map_http_error(
            StatusCode::FORBIDDEN,
            r#"{"error":{"message":"You exceeded your current quota"}}"#,
            None,
        );
        assert!(matches!(err, TranslatorError::QuotaExhausted));
    }
}
