use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Minimal OpenAI-compatible chat-completions client, good for Zhipu GLM,
/// Moonshot Kimi, DeepSeek and any other provider exposing the same shape.
///
/// Only what the notes summarizer needs: one system + one user message, a
/// small token budget, and the first choice's text back.

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    error: Option<ChatErrorBody>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    #[serde(default)]
    message: Option<ChatMessage>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatErrorBody {
    message: Option<String>,
}

/// Normalize a user-supplied base URL into the full chat-completions endpoint.
/// Accepts the bare API root (`https://open.bigmodel.cn/api/paas/v4`) or a
/// URL that already ends in `/chat/completions`.
pub fn completions_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

/// Detect whether `base_url` points to a local or mainland-China LLM host
/// that should connect direct rather than going through an overseas proxy.
pub fn should_bypass_proxy(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };

    if host.is_empty() {
        return false;
    }
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") || host.ends_with(".cn") {
        return true;
    }
    matches!(
        host.as_str(),
        "api.deepseek.com"
            | "dashscope.aliyuncs.com"
            | "qianfan.baidubce.com"
            | "api.baichuan-ai.com"
            | "api.minimax.chat"
            | "api.lingyiwanwu.com"
    )
}

/// Build an HTTP client for the configured LLM endpoint. Mainland-China and
/// local endpoints bypass any proxy; overseas endpoints honor `proxy_url`.
pub fn build_client(
    base_url: &str,
    proxy_url: Option<&str>,
    timeout_secs: u64,
) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent("skills-manager")
        .timeout(std::time::Duration::from_secs(timeout_secs));
    if should_bypass_proxy(base_url) {
        builder = builder.no_proxy();
    } else if let Some(proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(p) = reqwest::Proxy::all(proxy) {
            builder = builder.proxy(p);
        }
    }
    builder.build().context("Failed to build HTTP client")
}

/// Send a single chat-completion request using an existing HTTP client.
pub fn chat_completion_with_client(
    client: &reqwest::blocking::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_text: &str,
    max_tokens: u32,
) -> Result<String> {
    let endpoint = completions_endpoint(base_url);

    let body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_text }
        ],
        "max_tokens": max_tokens,
        "temperature": 0.3
    });

    let http_resp = client
        .post(&endpoint)
        .bearer_auth(api_key.trim())
        .json(&body)
        .send()
        .context("Failed to reach the LLM API")?;
    let status = http_resp.status();
    if !status.is_success() {
        let body_text = http_resp.text().unwrap_or_default();
        let snippet: String = body_text.trim().chars().take(200).collect();
        bail!("LLM API HTTP {}: {}", status.as_u16(), snippet);
    }

    let response: ChatCompletionResponse = http_resp
        .json()
        .context("Failed to parse the LLM API response")?;

    if let Some(err) = response.error {
        bail!("LLM API error: {}", err.message.unwrap_or_default());
    }

    let content = response
        .choices
        .first()
        .and_then(|choice| choice.message.as_ref())
        .and_then(|message| message.content.clone())
        .map(|content| content.trim().to_string())
        .filter(|content| !content.is_empty());

    match content {
        Some(text) => Ok(text),
        None => bail!("LLM API returned an empty answer"),
    }
}

/// Ask the model to compress `text` into a short Chinese phrase, guided by
/// `system_prompt`. Returns the trimmed content of the first choice.
pub fn chat_completion(
    base_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_text: &str,
    max_tokens: u32,
) -> Result<String> {
    let client = build_client(base_url, None, 30)?;
    chat_completion_with_client(
        &client,
        base_url,
        api_key,
        model,
        system_prompt,
        user_text,
        max_tokens,
    )
}

#[cfg(test)]
mod tests {
    use super::{completions_endpoint, should_bypass_proxy};

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            completions_endpoint("https://open.bigmodel.cn/api/paas/v4"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            completions_endpoint("https://api.deepseek.com/chat/completions/"),
            "https://api.deepseek.com/chat/completions"
        );
    }

    #[test]
    fn proxy_bypass_detection() {
        assert!(should_bypass_proxy("https://open.bigmodel.cn/api/paas/v4"));
        assert!(should_bypass_proxy("HTTPS://open.bigmodel.cn/api/paas/v4"));
        assert!(should_bypass_proxy("https://api.deepseek.com/v1"));
        assert!(should_bypass_proxy("http://localhost:11434/v1"));
        assert!(should_bypass_proxy("http://localhost:11434?x=1"));
        assert!(!should_bypass_proxy("https://api.openai.com/v1"));
    }
}
