use crate::Message;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTier {
    Fast,
    Heavy,
}

impl ModelTier {
    pub fn name(&self) -> &'static str {
        match self {
            ModelTier::Fast => "Fast-Tier (Low Latency / Discovery)",
            ModelTier::Heavy => "Heavy-Tier (Reasoning / Implementation)",
        }
    }
}

/// Returns true if `needle` appears in `haystack` bounded by non-word Unicode characters
/// (preventing substring false positives like "prefix" -> "fix" or "caféfix" -> "fix").
fn contains_word_or_phrase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let left_ok = haystack[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

/// Classifies a user prompt into Fast-Tier or Heavy-Tier based on task intent and complexity.
pub fn classify_prompt_tier(prompt: &str) -> ModelTier {
    let trimmed = prompt.trim();
    // Consistent character-count cutoff (> 600 chars -> Heavy) checked in O(1) before allocation.
    if trimmed.chars().nth(600).is_some() {
        return ModelTier::Heavy;
    }
    let lower = trimmed.to_lowercase();

    // Fast-tier trigger patterns: exploration, search, status, documentation queries
    let fast_keywords = [
        "zoek",
        "vind",
        "waar staat",
        "toon",
        "wat doet",
        "leg uit",
        "welke bestanden",
        "status",
        "list",
        "show",
        "search",
        "find",
        "where is",
        "explain",
        "outline",
        "check",
        "git log",
        "git blame",
        "git diff",
        "inspect",
        "summarize",
        "what is",
    ];

    // Heavy-tier trigger patterns: active coding, architectural changes, refactoring, fixing
    let heavy_keywords = [
        "implement",
        "implements",
        "implemented",
        "implementing",
        "implementeer",
        "implementeert",
        "implementeren",
        "schrijf",
        "schrijft",
        "schrijven",
        "refactor",
        "refactors",
        "refactoring",
        "refactored",
        "fix",
        "fixes",
        "fixing",
        "fixed",
        "los op",
        "bouw",
        "bouwt",
        "herschrijf",
        "herschrijft",
        "herschrijven",
        "patch",
        "patches",
        "patching",
        "patched",
        "modify",
        "modifies",
        "modifying",
        "modified",
        "create file",
        "create files",
        "write",
        "writes",
        "writing",
        "code",
        "coding",
        "test toevoegen",
        "add test",
        "add tests",
        "compile",
        "compiles",
        "compiling",
        "compiled",
        "debug",
        "debugs",
        "debugging",
        "debugged",
    ];

    let has_heavy = heavy_keywords
        .iter()
        .any(|k| contains_word_or_phrase(&lower, k));
    let has_fast = fast_keywords
        .iter()
        .any(|k| contains_word_or_phrase(&lower, k));

    if has_heavy {
        ModelTier::Heavy
    } else if has_fast {
        ModelTier::Fast
    } else {
        // Default short queries to Fast if cascading
        ModelTier::Fast
    }
}

/// Returns true if the target OpenRouter model supports Anthropic-style `cache_control` blocks.
pub fn supports_anthropic_cache_control(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower.starts_with("anthropic/") || lower.contains("claude")
}

/// Constructs OpenRouter messages array with optional Anthropic prompt caching headers.
pub fn build_cached_messages(
    system_prompt: &str,
    history: &[Message],
    enable_cache: bool,
) -> Vec<Value> {
    build_cached_messages_with_context(system_prompt, None, history, enable_cache)
}

/// Constructs OpenRouter messages array keeping the static `system_prompt` in the cached
/// prefix while placing per-turn `dynamic_context` (working memory / insights) in a separate
/// uncached system message so prompt caches remain valid across turns.
pub fn build_cached_messages_with_context(
    static_system_prompt: &str,
    dynamic_context: Option<&str>,
    history: &[Message],
    enable_cache: bool,
) -> Vec<Value> {
    let mut req_messages = Vec::new();

    let dyn_trimmed = dynamic_context.map(str::trim).filter(|s| !s.is_empty());

    if enable_cache {
        // Inject ephemeral cache_control ONLY for the static system prompt prefix
        req_messages.push(serde_json::json!({
            "role": "system",
            "content": [
                {
                    "type": "text",
                    "text": static_system_prompt,
                    "cache_control": {
                        "type": "ephemeral"
                    }
                }
            ]
        }));
        if let Some(dyn_ctx) = dyn_trimmed {
            req_messages.push(serde_json::json!({
                "role": "system",
                "content": dyn_ctx
            }));
        }
    } else if let Some(dyn_ctx) = dyn_trimmed {
        // Non-Anthropic / uncached path: keep a single leading system message
        req_messages.push(serde_json::json!({
            "role": "system",
            "content": format!("{}\n\n{}", static_system_prompt, dyn_ctx)
        }));
    } else {
        req_messages.push(serde_json::json!({
            "role": "system",
            "content": static_system_prompt
        }));
    }

    let history_len = history.len();
    for (idx, m) in history.iter().enumerate() {
        // Cache large reference documents or lengthy user prompts (> 1500 chars) in the latest turns
        if enable_cache && m.role == "user" && m.content.len() > 1500 && idx + 2 >= history_len {
            req_messages.push(serde_json::json!({
                "role": &m.role,
                "content": [
                    {
                        "type": "text",
                        "text": &m.content,
                        "cache_control": {
                            "type": "ephemeral"
                        }
                    }
                ]
            }));
        } else {
            req_messages.push(serde_json::json!({
                "role": &m.role,
                "content": &m.content
            }));
        }
    }

    req_messages
}

/// Determines the candidate failover models in priority order.
pub fn get_failover_candidates(
    primary_model: &str,
    configured_fallbacks: &[String],
) -> Vec<String> {
    let primary = primary_model.trim().to_string();
    // Explicit `:free` models (e.g., after budget-cap failover) must not silently escalate
    // to paid fallback models.
    if primary.to_ascii_lowercase().ends_with(":free") {
        return vec![primary];
    }

    let mut candidates = vec![primary];

    for fb in configured_fallbacks {
        let trimmed = fb.trim().to_string();
        if !trimmed.is_empty() && !candidates.contains(&trimmed) {
            candidates.push(trimmed);
        }
    }

    candidates
}

/// Checks if an HTTP status code represents a transient error eligible for automatic failover.
pub fn is_retryable_status(status_code: u16) -> bool {
    matches!(
        status_code,
        429 | 500 | 502 | 503 | 504 | 520 | 521 | 522 | 524
    )
}

/// Reads at most `max_read_bytes` from an HTTP error response body (bounded by a 10s total
/// deadline), redacts secrets first, and truncates the redacted output to `max_display_bytes`
/// on a UTF-8 char boundary.
pub async fn read_bounded_redacted_error(
    resp: reqwest::Response,
    redactor: &crate::security::SecretRedactor,
    max_read_bytes: usize,
    max_display_bytes: usize,
) -> String {
    use futures_util::StreamExt;

    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(chunk_res) = stream.next().await {
            let Ok(chunk) = chunk_res else { break };
            let rem = max_read_bytes.saturating_sub(buf.len());
            if rem == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..chunk.len().min(rem)]);
        }
    })
    .await;
    let raw = if buf.is_empty() {
        "Unknown error".to_string()
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    let redacted = redactor.redact(&raw);
    crate::security::truncate_utf8(&redacted, max_display_bytes).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_prompt_tier_fast() {
        assert_eq!(
            classify_prompt_tier("zoek de main functie in src"),
            ModelTier::Fast
        );
        assert_eq!(
            classify_prompt_tier("where is AgentState defined?"),
            ModelTier::Fast
        );
        assert_eq!(
            classify_prompt_tier("leg uit wat de status van de repo is"),
            ModelTier::Fast
        );
    }

    #[test]
    fn test_classify_prompt_tier_heavy() {
        assert_eq!(
            classify_prompt_tier("implementeer prompt caching in routing.rs"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("refactor de agent state en fix bug"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("schrijf een complete test suite voor search index"),
            ModelTier::Heavy
        );
    }

    #[test]
    fn test_build_cached_messages_with_and_without_cache() {
        let history = vec![
            Message {
                role: "user".to_string(),
                content: "hello orbit".to_string(),
            },
            Message {
                role: "assistant".to_string(),
                content: "hi there".to_string(),
            },
        ];

        let uncached = build_cached_messages("system instructions", &history, false);
        assert_eq!(uncached.len(), 3);
        assert_eq!(uncached[0]["content"], "system instructions");

        let cached = build_cached_messages("system instructions", &history, true);
        assert_eq!(cached.len(), 3);
        assert!(cached[0]["content"].is_array());
        assert_eq!(
            cached[0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn test_failover_candidates_order_and_dedup() {
        let primary = "anthropic/claude-sonnet-4.5";
        let fallbacks = vec![
            "openai/gpt-4o".to_string(),
            "anthropic/claude-sonnet-4.5".to_string(),
            "deepseek/deepseek-r1".to_string(),
        ];

        let candidates = get_failover_candidates(primary, &fallbacks);
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0], "anthropic/claude-sonnet-4.5");
        assert_eq!(candidates[1], "openai/gpt-4o");
        assert_eq!(candidates[2], "deepseek/deepseek-r1");
    }

    #[test]
    fn test_retryable_status() {
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(503));
        assert!(is_retryable_status(502));
        assert!(is_retryable_status(500));
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(401));
        assert!(!is_retryable_status(404));
    }

    #[test]
    fn test_classify_prompt_tier_word_boundaries_prevent_false_heavy() {
        // Substrings "fix", "patch", "code" inside benign words (incl. Unicode) must NOT trigger Heavy-Tier
        assert_eq!(
            classify_prompt_tier("explain prefix handling in router"),
            ModelTier::Fast
        );
        assert_eq!(classify_prompt_tier("show dispatch table"), ModelTier::Fast);
        assert_eq!(
            classify_prompt_tier("what does decode do here?"),
            ModelTier::Fast
        );
        assert_eq!(
            classify_prompt_tier("explain caféfix identifier"),
            ModelTier::Fast
        );
        // Real word-bounded heavy intents & inflections still route to Heavy-Tier
        assert_eq!(classify_prompt_tier("fix the prefix bug"), ModelTier::Heavy);
        assert_eq!(classify_prompt_tier("patch the parser"), ModelTier::Heavy);
        assert_eq!(
            classify_prompt_tier("debugging the login flow"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("refactoring state module"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("this PR fixes the race"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("add tests for the routing classifier"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("implement feature flag support"),
            ModelTier::Heavy
        );
        assert_eq!(
            classify_prompt_tier("writes config safely and compiles cleanly"),
            ModelTier::Heavy
        );
    }

    #[test]
    fn test_provider_specific_cache_control_and_dynamic_context_separation() {
        assert!(supports_anthropic_cache_control(
            "anthropic/claude-sonnet-4.5"
        ));
        assert!(!supports_anthropic_cache_control("openai/gpt-4o"));
        assert!(!supports_anthropic_cache_control("deepseek/deepseek-r1"));
        assert!(!supports_anthropic_cache_control("google/gemini-2.5-pro"));

        let history = vec![Message {
            role: "user".to_string(),
            content: "hello".to_string(),
        }];
        let cached = build_cached_messages_with_context(
            "static rules",
            Some("dynamic scratchpad"),
            &history,
            true,
        );
        assert_eq!(cached.len(), 3);
        assert_eq!(cached[0]["content"][0]["text"], "static rules");
        assert_eq!(
            cached[0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(cached[1]["role"], "system");
        assert_eq!(cached[1]["content"], "dynamic scratchpad");

        // Non-Anthropic path: single leading system message, no cache_control blocks
        let uncached = build_cached_messages_with_context(
            "static rules",
            Some("dynamic scratchpad"),
            &history,
            false,
        );
        assert_eq!(uncached.len(), 2);
        assert_eq!(uncached[0]["role"], "system");
        assert_eq!(uncached[0]["content"], "static rules\n\ndynamic scratchpad");
        assert!(uncached[0].get("cache_control").is_none());
        assert_eq!(uncached[1]["role"], "user");
    }

    #[test]
    fn test_get_failover_candidates_suppresses_paid_fallbacks_for_free_model() {
        let fallbacks = vec![
            "anthropic/claude-sonnet-4.5".to_string(),
            "openai/gpt-4o".to_string(),
        ];
        let free_candidates = get_failover_candidates("meta-llama/llama-3.3-70b:free", &fallbacks);
        assert_eq!(free_candidates, vec!["meta-llama/llama-3.3-70b:free"]);

        let paid_candidates = get_failover_candidates("google/gemini-2.5-flash", &fallbacks);
        assert_eq!(
            paid_candidates,
            vec![
                "google/gemini-2.5-flash",
                "anthropic/claude-sonnet-4.5",
                "openai/gpt-4o"
            ]
        );
    }

    #[tokio::test]
    async fn test_read_bounded_redacted_error_bounds_and_redacts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = socket.read(&mut req_buf).await;
            let body = format!(
                "upstream failed with Bearer sk-secret_token_1234567890abcdef {}",
                "x".repeat(4096)
            );
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{}/", addr))
            .send()
            .await
            .unwrap();
        let redactor = crate::security::SecretRedactor::default();
        let err = read_bounded_redacted_error(resp, &redactor, 1024, 128).await;

        server.await.unwrap();
        assert!(err.len() <= 128);
        assert!(!err.contains("sk-secret_token_1234567890abcdef"));
        assert!(err.contains("[REDACTED_SECRET]"));
    }
}
