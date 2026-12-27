//! Upstream request construction and credential selection.

use crate::config::{Config, Tier};
use crate::httpx;
use crate::identity;
use crate::protocol::Protocol;
use anyhow::{anyhow, Result};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use bytes::Bytes;
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use std::sync::atomic::{AtomicU64, Ordering};
use url::Url;

#[derive(Clone, Debug)]
pub struct Target {
    pub model: String,
    pub public_model: String,
    pub protocol: Protocol,
    pub tier: Tier,
    pub base_url: String,
    pub key: String,
    pub anonymous: bool,
    pub channel: String,
    pub oauth_model_id: String,
}

static KEY_CURSOR: AtomicU64 = AtomicU64::new(0);

pub fn select_key(cfg: &Config, tier: Tier) -> (String, String) {
    let keys = match tier {
        Tier::Zen => &cfg.zen_keys,
        Tier::Go => &cfg.go_keys,
    };
    if !keys.is_empty() {
        let index = (KEY_CURSOR.fetch_add(1, Ordering::Relaxed) as usize) % keys.len();
        return (keys[index].clone(), "key".to_string());
    }
    match tier {
        Tier::Zen => {
            if let Some(connection) = cfg.zen_oauth.as_ref() {
                return (
                    connection.credential.access_token.clone(),
                    "oauth".to_string(),
                );
            }
        }
        Tier::Go => {
            if let Some(connection) = cfg.go_oauth.as_ref() {
                return (
                    connection.credential.access_token.clone(),
                    "oauth".to_string(),
                );
            }
        }
    }
    (String::new(), "none".to_string())
}

pub fn oauth_route(cfg: &Config, model: &str) -> Option<(Tier, Protocol, String, String)> {
    if let Some(connection) = cfg.go_oauth.as_ref() {
        if let Some(route) = connection.routes.get(model) {
            return Some((
                Tier::Go,
                route.protocol,
                route.base_url.clone(),
                route.model_id.clone(),
            ));
        }
    }
    if let Some(connection) = cfg.zen_oauth.as_ref() {
        if let Some(route) = connection.routes.get(model) {
            return Some((
                Tier::Zen,
                route.protocol,
                route.base_url.clone(),
                route.model_id.clone(),
            ));
        }
    }
    None
}

pub fn target_for(
    cfg: &Config,
    model: &str,
    protocol: Protocol,
    tier: Tier,
    anonymous: bool,
) -> Target {
    let (key, channel) = if anonymous {
        ("public".to_string(), "anonymous".to_string())
    } else {
        select_key(cfg, tier)
    };
    let base_url = if anonymous {
        cfg.upstream.anonymous.clone()
    } else {
        match tier {
            Tier::Zen => cfg.upstream.zen.clone(),
            Tier::Go => cfg.upstream.go.clone(),
        }
    };
    Target {
        model: model.to_string(),
        public_model: model.to_string(),
        protocol,
        tier,
        base_url,
        key,
        anonymous,
        channel,
        oauth_model_id: String::new(),
    }
}

pub fn is_v1_upstream(base: &str) -> bool {
    base.trim()
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/zen")
}

pub fn endpoint_path(base: &str, protocol: Protocol) -> String {
    if is_v1_upstream(base) {
        return protocol.path().to_string();
    }
    let path = base.trim_end_matches('/');
    if path.ends_with("/inference") {
        let family = if protocol == Protocol::Anthropic {
            "anthropic"
        } else {
            "openai"
        };
        return format!("/{family}{}", protocol.path());
    }
    protocol.path().to_string()
}

pub fn models_endpoint(base: &str) -> Result<String> {
    let base = base.trim_end_matches('/');
    if is_v1_upstream(base) {
        Ok(format!("{base}/v1/models"))
    } else if base.ends_with("/inference") {
        Ok(format!("{base}/openai/v1/models"))
    } else {
        Ok(format!("{base}/v1/models"))
    }
}

pub fn build_request(
    client: &Client,
    target: &Target,
    body: &[u8],
    headers: &HeaderMap,
    payload: &crate::jsonutil::JMap,
) -> Result<reqwest::RequestBuilder> {
    let ids = identity::derive_request_ids(headers, payload, "gateway");
    let prepared = prepare(target, &ids, Bytes::copy_from_slice(body))?;
    Ok(client
        .post(prepared.url)
        .headers(prepared.headers)
        .body(prepared.body))
}

#[derive(Clone, Debug)]
pub struct PreparedHttpRequest {
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Bytes,
}

fn with_anthropic_beta(url: &mut Url) {
    let has_beta = url
        .query_pairs()
        .any(|(key, value)| key == "beta" && value == "true");
    if has_beta {
        return;
    }
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "beta")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    pairs.push(("beta".to_string(), "true".to_string()));
    let mut query = url.query_pairs_mut();
    query.clear();
    for (key, value) in pairs {
        query.append_pair(&key, &value);
    }
}

pub fn request_url(target: &Target) -> Result<Url> {
    let base = target.base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}{}", endpoint_path(base, target.protocol)))?;
    if target.protocol == Protocol::Anthropic && !is_v1_upstream(base) {
        with_anthropic_beta(&mut url);
    }
    Ok(url)
}

pub fn request_headers(target: &Target, ids: &identity::RequestIDs, body: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    set_header(&mut headers, "Content-Type", "application/json");
    if is_v1_upstream(&target.base_url) {
        v1_headers(&mut headers, target.protocol, ids, body);
    } else {
        v2_headers(&mut headers, target.protocol, ids);
    }
    if target.protocol == Protocol::Anthropic {
        set_header(&mut headers, "x-api-key", &target.key);
        set_header(&mut headers, "anthropic-version", "2023-06-01");
    } else {
        set_header(
            &mut headers,
            "Authorization",
            &format!("Bearer {}", target.key),
        );
    }
    headers
}

pub fn prepare(
    target: &Target,
    ids: &identity::RequestIDs,
    body: impl Into<Bytes>,
) -> Result<PreparedHttpRequest> {
    let body = body.into();
    Ok(PreparedHttpRequest {
        url: request_url(target)?,
        headers: request_headers(target, ids, &body),
        body,
    })
}

fn set_header(headers: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(name, value);
    }
}

fn v1_headers(
    headers: &mut HeaderMap,
    protocol: Protocol,
    ids: &identity::RequestIDs,
    body: &[u8],
) {
    let provider_utils = match protocol {
        Protocol::Responses => httpx::V1_RESPONSES_SDK,
        Protocol::Anthropic => httpx::V1_ANTHROPIC_SDK,
        _ => httpx::V1_CHAT_SDK,
    };
    set_header(headers, "Accept", "*/*");
    set_header(
        headers,
        "User-Agent",
        &httpx::v1_model_user_agent(provider_utils),
    );
    set_header(headers, "x-opencode-client", "cli");
    set_header(headers, "x-opencode-session", &ids.session);
    set_header(headers, "x-opencode-session-id", &ids.session);
    let message = if ids.message.is_empty() {
        identity::ascending_id("msg", time::OffsetDateTime::now_utc())
    } else {
        ids.message.clone()
    };
    set_header(headers, "x-opencode-request", &message);
    set_header(
        headers,
        "x-opencode-project",
        &identity::project_id(&ids.project),
    );
    if !ids.parent_session.is_empty() {
        let parent = identity::canonical_session_id(&ids.parent_session);
        set_header(headers, "x-opencode-parent-session-id", &parent);
        set_header(headers, "x-parent-session-id", &parent);
    }
    if protocol == Protocol::Anthropic {
        let betas = v1_anthropic_betas(body);
        if !betas.is_empty() {
            set_header(headers, "anthropic-beta", &betas);
        }
    }
}

fn v2_headers(headers: &mut HeaderMap, protocol: Protocol, ids: &identity::RequestIDs) {
    let mut root = ids.session.clone();
    if !ids.parent_session.is_empty() {
        root = identity::canonical_session_id(&ids.parent_session);
    }
    let child = if ids.child_session.is_empty() {
        ids.session.clone()
    } else {
        ids.child_session.clone()
    };
    set_header(headers, "x-opencode-client", "cli");
    set_header(headers, "x-session-affinity", &root);
    set_header(headers, "X-Session-Id", &root);
    set_header(headers, "x-opencode-session", &root);
    set_header(headers, "x-opencode-session-id", &child);
    set_header(headers, "User-Agent", &httpx::v2_user_agent());
    set_header(
        headers,
        "x-opencode-project",
        &identity::project_id(&ids.project),
    );
    if !ids.parent_session.is_empty() {
        set_header(headers, "x-opencode-parent-session-id", &root);
        set_header(headers, "x-parent-session-id", &root);
    }
    if protocol == Protocol::Anthropic {
        set_header(headers, "anthropic-beta", "interleaved-thinking-2025-05-14");
    }
}

static CLAUDE3_OR_OLDER: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"claude-(?:instant(?:-|$)|v?2(?:$|[-.:])|3(?:$|[-.]))").unwrap());

fn anthropic_supports_structured_output(model: &str) -> bool {
    const SUPPORTED: [&str; 11] = [
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-fable-5",
        "claude-sonnet-5",
        "claude-sonnet-4-6",
        "claude-opus-4-6",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
    ];
    if SUPPORTED.iter().any(|supported| model.contains(supported)) {
        return true;
    }
    if model.contains("claude-sonnet-4-")
        || model.contains("claude-opus-4-")
        || model.contains("claude-3-haiku")
        || CLAUDE3_OR_OLDER.is_match(model)
    {
        return false;
    }
    model.contains("claude-")
}

fn v1_anthropic_tool_beta(kind: &str) -> Option<&'static str> {
    match kind {
        "code_execution_20250522" => Some("code-execution-2025-05-22"),
        "code_execution_20250825" => Some("code-execution-2025-08-25"),
        "computer_20241022" => Some("computer-use-2024-10-22"),
        "computer_20250124" => Some("computer-use-2025-01-24"),
        "computer_20251124" => Some("computer-use-2025-11-24"),
        "text_editor_20241022" => Some("computer-use-2024-10-22"),
        "text_editor_20250124" => Some("computer-use-2025-01-24"),
        "text_editor_20250429" => Some("computer-use-2025-01-24"),
        "bash_20241022" => Some("computer-use-2024-10-22"),
        "bash_20250124" => Some("computer-use-2025-01-24"),
        "memory_20250818" => Some("context-management-2025-06-27"),
        "web_fetch_20250910" => Some("web-fetch-2025-09-10"),
        "web_fetch_20260209" => Some("code-execution-web-tools-2026-02-09"),
        "web_search_20260209" => Some("code-execution-web-tools-2026-02-09"),
        "advisor_20260301" => Some("advisor-tool-2026-03-01"),
        _ => None,
    }
}

fn json_present(value: Option<&serde_json::Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

fn v1_anthropic_betas(body: &[u8]) -> String {
    let Ok(serde_json::Value::Object(payload)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        return String::new();
    };
    let mut betas: Vec<&'static str> = Vec::new();
    let mut add = |beta: &'static str| {
        if !betas.contains(&beta) {
            betas.push(beta);
        }
    };
    let has_mcp_servers = payload
        .get("mcp_servers")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|servers| !servers.is_empty());
    if has_mcp_servers {
        add("mcp-client-2025-04-04");
    }
    if let Some(management) = payload
        .get("context_management")
        .and_then(serde_json::Value::as_object)
    {
        add("context-management-2025-06-27");
        let has_compact = management
            .get("edits")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|edits| {
                edits.iter().any(|edit| {
                    edit.get("type").and_then(serde_json::Value::as_str) == Some("compact_20260112")
                })
            });
        if has_compact {
            add("compact-2026-01-12");
        }
    }
    let has_skills = payload
        .get("container")
        .and_then(serde_json::Value::as_object)
        .and_then(|container| container.get("skills"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|skills| !skills.is_empty());
    if has_skills {
        add("code-execution-2025-08-25");
        add("skills-2025-10-02");
        add("files-api-2025-04-14");
    }
    if payload
        .get("output_config")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|config| json_present(config.get("task_budget")))
    {
        add("task-budgets-2026-03-13");
    }
    if payload.get("speed").and_then(serde_json::Value::as_str) == Some("fast") {
        add("fast-mode-2026-02-01");
    }
    match payload.get("fallbacks") {
        Some(serde_json::Value::String(value)) if value.as_str() == "default" => {
            add("server-side-fallback-2026-07-01");
        }
        Some(serde_json::Value::Array(items)) if !items.is_empty() => {
            add("server-side-fallback-2026-06-01");
        }
        _ => {}
    }
    if payload
        .get("thinking")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|thinking| json_present(thinking.get("block_binding")))
    {
        add("thinking-binding-controls-2026-08-01");
    }
    let model = payload
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if let Some(tools) = payload.get("tools").and_then(serde_json::Value::as_array) {
        for tool in tools {
            let Some(tool) = tool.as_object() else {
                continue;
            };
            let kind = tool
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if kind.is_empty() || kind == "custom" {
                if anthropic_supports_structured_output(model) {
                    add("structured-outputs-2025-11-13");
                }
                if json_present(tool.get("input_examples"))
                    || json_present(tool.get("allowed_callers"))
                {
                    add("advanced-tool-use-2025-11-20");
                }
                continue;
            }
            if let Some(beta) = v1_anthropic_tool_beta(kind) {
                add(beta);
            }
        }
    }
    betas.join(",")
}

pub fn build_models_request(
    client: &Client,
    base: &str,
    key: &str,
) -> Result<reqwest::RequestBuilder> {
    let endpoint = models_endpoint(base)?;
    let mut request = client
        .get(endpoint)
        .header("Accept", "application/json")
        .header(
            "User-Agent",
            if is_v1_upstream(base) {
                httpx::v1_user_agent()
            } else {
                httpx::v2_user_agent()
            },
        )
        .header("x-opencode-client", "cli");
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    Ok(request)
}

pub fn parse_models(body: &[u8]) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_slice(body)?;
    let items = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| value.get("models").and_then(serde_json::Value::as_array))
        .ok_or_else(|| anyhow!("upstream model list is missing data"))?;
    let mut models = Vec::new();
    for item in items {
        if let Some(id) = item.as_str() {
            models.push(id.to_string());
            continue;
        }
        if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
            models.push(id.to_string());
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> identity::RequestIDs {
        identity::RequestIDs {
            session: "ses_0123456789abABCdefGHIjkl".into(),
            child_session: String::new(),
            request: "req_test".into(),
            message: "msg_0123456789abABCdefGHIjkl".into(),
            project: "global".into(),
            parent_session: String::new(),
        }
    }

    fn anthropic_target(base: &str) -> Target {
        Target {
            model: "claude-sonnet-4-5".into(),
            public_model: "claude-sonnet-4-5".into(),
            protocol: Protocol::Anthropic,
            tier: Tier::Go,
            base_url: base.into(),
            key: "public".into(),
            anonymous: true,
            channel: "anonymous".into(),
            oauth_model_id: String::new(),
        }
    }

    #[test]
    fn v1_lane_detection_is_normalized() {
        assert!(is_v1_upstream("https://opencode.ai/zen"));
        assert!(is_v1_upstream("https://opencode.ai/zen/"));
        assert!(is_v1_upstream("  HTTPS://OPENCODE.AI/ZEN/ "));
        assert!(!is_v1_upstream("https://opencode.ai/zen/go"));
        assert!(!is_v1_upstream("https://opencode.ai/inference"));
    }

    fn query_pairs(url: &Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    #[test]
    fn anthropic_beta_query_is_not_duplicated() {
        let target = anthropic_target("https://opencode.ai/zen/go");
        let url = request_url(&target).expect("url");
        assert_eq!(
            query_pairs(&url),
            vec![("beta".to_string(), "true".to_string())]
        );

        let mut url = Url::parse("https://example.test/zen/go/v1/messages?beta=true&x=1").unwrap();
        with_anthropic_beta(&mut url);
        assert_eq!(
            query_pairs(&url),
            vec![
                ("beta".to_string(), "true".to_string()),
                ("x".to_string(), "1".to_string())
            ]
        );

        let mut url = Url::parse("https://example.test/zen/go/v1/messages?x=1").unwrap();
        with_anthropic_beta(&mut url);
        assert_eq!(
            query_pairs(&url),
            vec![
                ("x".to_string(), "1".to_string()),
                ("beta".to_string(), "true".to_string())
            ]
        );

        let mut url = Url::parse("https://example.test/zen/go/v1/messages?beta=false").unwrap();
        with_anthropic_beta(&mut url);
        assert_eq!(
            query_pairs(&url),
            vec![("beta".to_string(), "true".to_string())]
        );
    }

    #[test]
    fn v1_anthropic_betas_follow_body_features_in_sdk_order() {
        let body = br#"{
            "model": "claude-sonnet-4-5",
            "mcp_servers": [{"type": "url"}],
            "context_management": {"edits": [{"type": "compact_20260112"}]},
            "container": {"skills": [{"type": "text"}]},
            "output_config": {"task_budget": {"type": "tokens", "total": 1000}},
            "speed": "fast",
            "fallbacks": "default",
            "thinking": {"block_binding": {"type": "x"}},
            "tools": [
                {"type": "custom", "input_examples": [{}], "allowed_callers": ["direct"]},
                {"type": "web_search_20260209"},
                {"type": "memory_20250818"}
            ]
        }"#;
        assert_eq!(
            v1_anthropic_betas(body),
            [
                "mcp-client-2025-04-04",
                "context-management-2025-06-27",
                "compact-2026-01-12",
                "code-execution-2025-08-25",
                "skills-2025-10-02",
                "files-api-2025-04-14",
                "task-budgets-2026-03-13",
                "fast-mode-2026-02-01",
                "server-side-fallback-2026-07-01",
                "thinking-binding-controls-2026-08-01",
                "structured-outputs-2025-11-13",
                "advanced-tool-use-2025-11-20",
                "code-execution-web-tools-2026-02-09"
            ]
            .join(",")
        );
    }

    #[test]
    fn anthropic_betas_mirror_sdk_model_and_tool_rules() {
        let structured = |model: &str| {
            let body = format!(r#"{{"model":"{model}","tools":[{{"type":"custom"}}]}}"#);
            v1_anthropic_betas(body.as_bytes())
        };
        assert_eq!(
            structured("claude-sonnet-4-5"),
            "structured-outputs-2025-11-13"
        );
        assert_eq!(
            structured("claude-opus-4-1"),
            "structured-outputs-2025-11-13"
        );
        assert_eq!(structured("claude-sonnet-4-20250514"), "");
        assert_eq!(structured("claude-3-5-sonnet"), "");
        assert_eq!(structured("claude-3-haiku-20240307"), "");
        assert_eq!(structured("claude-instant-1.2"), "");
        assert_eq!(structured("claude-2.1"), "");
        assert_eq!(structured("gpt-4o"), "");
        assert_eq!(
            v1_anthropic_betas(
                br#"{"model":"gpt-4o","tools":[{"type":"custom","input_examples":[{}]}]}"#
            ),
            "advanced-tool-use-2025-11-20"
        );
        assert_eq!(
            v1_anthropic_betas(br#"{"model":"claude-sonnet-4-5","fallbacks":[{"model":"x"}]}"#),
            "server-side-fallback-2026-06-01"
        );
        assert_eq!(
            v1_anthropic_betas(
                br#"{"model":"claude-sonnet-4-5","tools":[{"type":"code_execution_20250522"}]}"#
            ),
            "code-execution-2025-05-22"
        );
        assert_eq!(v1_anthropic_betas(b"not json"), "");
    }

    fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }

    #[test]
    fn v1_anthropic_uses_body_derived_betas_only() {
        let target = anthropic_target("https://opencode.ai/zen");
        let body = br#"{"model":"claude-sonnet-4-5","tools":[{"type":"custom"}]}"#;
        let headers = request_headers(&target, &ids(), body);
        assert_eq!(
            header_value(&headers, "anthropic-beta"),
            "structured-outputs-2025-11-13"
        );
        assert_eq!(header_value(&headers, "x-api-key"), "public");
        assert_eq!(header_value(&headers, "anthropic-version"), "2023-06-01");
        assert!(headers.get("x-opencode-request").is_some());
        assert!(headers.get("x-session-affinity").is_none());
        assert!(headers.get("x-session-id").is_none());
    }

    #[test]
    fn v1_anthropic_without_features_sends_no_beta_header() {
        let target = anthropic_target("https://opencode.ai/zen");
        let headers = request_headers(&target, &ids(), br#"{"model":"claude-3-5-sonnet"}"#);
        assert!(headers.get("anthropic-beta").is_none());
    }

    #[test]
    fn v2_anthropic_keeps_fixed_beta_and_omits_v1_headers() {
        let target = anthropic_target("https://opencode.ai/zen/go");
        let body =
            br#"{"model":"claude-sonnet-4-5","tools":[{"type":"custom","input_examples":[{}]}]}"#;
        let ids = ids();
        let headers = request_headers(&target, &ids, body);
        assert_eq!(
            header_value(&headers, "anthropic-beta"),
            "interleaved-thinking-2025-05-14"
        );
        assert!(headers.get("x-opencode-request").is_none());
        assert_eq!(
            header_value(&headers, "x-session-affinity"),
            ids.session.as_str()
        );
        assert_eq!(
            header_value(&headers, "x-opencode-session"),
            ids.session.as_str()
        );
        assert_eq!(
            header_value(&headers, "x-opencode-session-id"),
            ids.session.as_str()
        );
        assert_eq!(header_value(&headers, "x-api-key"), "public");
        assert_eq!(header_value(&headers, "anthropic-version"), "2023-06-01");
    }

    #[test]
    fn v2_non_anthropic_uses_bearer_public_and_no_request_header() {
        let mut target = anthropic_target("https://opencode.ai/inference");
        target.protocol = Protocol::Chat;
        let headers = request_headers(&target, &ids(), b"{}");
        assert_eq!(header_value(&headers, "Authorization"), "Bearer public");
        assert!(headers.get("x-opencode-request").is_none());
        assert!(headers.get("anthropic-beta").is_none());
        assert_eq!(
            header_value(&headers, "User-Agent"),
            httpx::v2_user_agent().as_str()
        );
    }
}
