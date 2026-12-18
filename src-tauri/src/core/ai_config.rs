//! Internal AI provider, model, and proxy configuration for flyLauncher.
//!
//! All provider, endpoint, and per-role model choices are internal compile-time constants
//! in this single module so they can be updated in one place. No user-facing settings or
//! release environment-variable overrides are exposed, and no raw provider API key is ever
//! embedded in the launcher source or binary.

use crate::core::config::get_launcher_data_dir;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

/// Public backend proxy endpoint that holds the upstream AI provider API key as a server secret.
/// Deploy `proxy/cloudflare-worker.js` and update this constant to your deployed Worker URL.
pub const AI_PROXY_URL: &str = "https://flylauncher-ai-proxy.workers.dev/v1/chat";

/// Internal provider identifier forwarded to the proxy (`"gemini"` | `"openai"` | `"openrouter"`).
pub const AI_PROVIDER: &str = "gemini";

/// Per-role internal model constants — edit these here to change models across the launcher.
pub const MODEL_AGENT1_ENHANCER: &str = "gemini-2.5-flash";
pub const MODEL_AGENT2_ARCHITECT: &str = "gemini-2.5-flash";
pub const MODEL_AGENT3_AUDITOR: &str = "gemini-2.5-flash";
pub const MODEL_QUESTS: &str = "gemini-2.5-flash";

/// Per-role output token caps enforced on both client and proxy.
pub const MAX_TOKENS_AGENT1: u32 = 1400;
pub const MAX_TOKENS_AGENT2: u32 = 4096;
pub const MAX_TOKENS_AGENT3: u32 = 2048;
pub const MAX_TOKENS_QUESTS: u32 = 3072;

/// Network reliability constants (timeout, retry attempts, exponential backoff base).
pub const AI_REQUEST_TIMEOUT_SECS: u64 = 35;
pub const AI_MAX_RETRIES: u32 = 3;
pub const AI_BACKOFF_BASE_MS: u64 = 1200;

/// Uniform user-facing error returned whenever the AI proxy is unreachable or errors out.
pub const AI_UNAVAILABLE_USER_MSG: &str = "AI service is unavailable, try again later";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiRole {
    Enhancer,
    Architect,
    Auditor,
    Quests,
}

impl AiRole {
    pub fn as_str(self) -> &'static str {
        match self {
            AiRole::Enhancer => "enhancer",
            AiRole::Architect => "architect",
            AiRole::Auditor => "auditor",
            AiRole::Quests => "quests",
        }
    }

    pub fn model(self) -> &'static str {
        match self {
            AiRole::Enhancer => MODEL_AGENT1_ENHANCER,
            AiRole::Architect => MODEL_AGENT2_ARCHITECT,
            AiRole::Auditor => MODEL_AGENT3_AUDITOR,
            AiRole::Quests => MODEL_QUESTS,
        }
    }

    pub fn max_output_tokens(self) -> u32 {
        match self {
            AiRole::Enhancer => MAX_TOKENS_AGENT1,
            AiRole::Architect => MAX_TOKENS_AGENT2,
            AiRole::Auditor => MAX_TOKENS_AGENT3,
            AiRole::Quests => MAX_TOKENS_QUESTS,
        }
    }
}

fn install_token_path() -> PathBuf {
    get_launcher_data_dir().join("ai_install_token")
}

/// Return a stable per-installation random token (64 hex chars) used to identify this launcher
/// installation to the AI proxy for per-token rate limiting. Generated once and persisted locally.
pub fn get_or_create_install_token() -> String {
    let path = install_token_path();
    if let Ok(existing) = fs::read_to_string(&path) {
        let clean = existing.trim();
        if clean.len() >= 32 && clean.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return clean.to_string();
        }
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let _ = fs::write(&path, &token);
    token
}

fn extract_json_object_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim();
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    let start = stripped.find('{')?;
    let end = stripped.rfind('}')?;
    if end > start {
        Some(stripped[start..=end].to_string())
    } else {
        None
    }
}

/// Send a single completion request to the flyLauncher AI backend proxy with:
/// - Per-install random token (`X-FlyLauncher-Token`)
/// - Strict timeout (`AI_REQUEST_TIMEOUT_SECS`)
/// - Exponential backoff retries on 429 / 5xx / transient network failures
/// - Clean offline/unavailable error normalization (`AI_UNAVAILABLE_USER_MSG`)
pub async fn call_proxy_raw(
    client: &Client,
    role: AiRole,
    system_prompt: &str,
    user_prompt: &str,
    temperature: f32,
) -> Result<(String, String), String> {
    let token = get_or_create_install_token();
    let model = role.model();
    let payload = json!({
        "provider": AI_PROVIDER,
        "role": role.as_str(),
        "model": model,
        "temperature": temperature,
        "max_output_tokens": role.max_output_tokens(),
        "response_format": "json",
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt }
        ]
    });

    for attempt in 0..AI_MAX_RETRIES {
        let resp = client
            .post(AI_PROXY_URL)
            .header("X-FlyLauncher-Token", &token)
            .header("X-FlyLauncher-Role", role.as_str())
            .timeout(Duration::from_secs(AI_REQUEST_TIMEOUT_SECS))
            .json(&payload)
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                let val: Value = r
                    .json()
                    .await
                    .map_err(|_| AI_UNAVAILABLE_USER_MSG.to_string())?;
                // Support both normalized proxy `{ "text": "..." }` and OpenAI/Gemini shapes
                let text = val
                    .get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| val.pointer("/choices/0/message/content").and_then(|v| v.as_str()))
                    .or_else(|| {
                        val.pointer("/candidates/0/content/parts/0/text")
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                if !text.trim().is_empty() {
                    return Ok((text, format!("flyAI ({model})")));
                }
                if attempt + 1 < AI_MAX_RETRIES {
                    let wait = AI_BACKOFF_BASE_MS.saturating_mul(1u64 << attempt);
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                return Err(AI_UNAVAILABLE_USER_MSG.to_string());
            }
            Ok(r) => {
                let code = r.status().as_u16();
                let retryable = code == 429 || (500..=599).contains(&code);
                if retryable && attempt + 1 < AI_MAX_RETRIES {
                    let wait = AI_BACKOFF_BASE_MS.saturating_mul(1u64 << attempt);
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                return Err(AI_UNAVAILABLE_USER_MSG.to_string());
            }
            Err(e) => {
                // Offline or DNS/connect failure: retry briefly with backoff, then surface uniform message
                if attempt + 1 < AI_MAX_RETRIES && (e.is_timeout() || e.is_connect() || e.is_request()) {
                    let wait = AI_BACKOFF_BASE_MS.saturating_mul(1u64 << attempt);
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                return Err(AI_UNAVAILABLE_USER_MSG.to_string());
            }
        }
    }

    Err(AI_UNAVAILABLE_USER_MSG.to_string())
}

/// Calls the AI proxy with strict JSON schema deserialization and ONE automatic
/// "fix your JSON" retry on parse errors.
pub async fn call_proxy_strict_json<T: DeserializeOwned>(
    client: &Client,
    role: AiRole,
    system_prompt: &str,
    user_prompt: &str,
    temperature: f32,
) -> Result<(T, String), String> {
    let (raw_text, engine) =
        call_proxy_raw(client, role, system_prompt, user_prompt, temperature).await?;

    let first_err = match extract_json_object_str(&raw_text) {
        Some(js) => match serde_json::from_str::<T>(&js) {
            Ok(parsed) => return Ok((parsed, engine)),
            Err(e) => format!("JSON schema error: {e}"),
        },
        None => "Response did not contain a JSON object.".to_string(),
    };

    let fix_prompt = format!(
        "Your previous output failed strict JSON parsing.\nError: {first_err}\nPrevious snippet:\n{}\n\nFix it now and return ONLY a single valid JSON object matching the exact schema.",
        raw_text.chars().take(1200).collect::<String>()
    );
    let (retry_text, retry_engine) =
        call_proxy_raw(client, role, system_prompt, &fix_prompt, 0.1).await?;

    let retry_js = extract_json_object_str(&retry_text)
        .ok_or_else(|| AI_UNAVAILABLE_USER_MSG.to_string())?;
    let parsed: T = serde_json::from_str(&retry_js)
        .map_err(|_| AI_UNAVAILABLE_USER_MSG.to_string())?;
    Ok((parsed, retry_engine))
}
