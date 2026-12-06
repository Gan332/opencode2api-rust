//! Upstream request construction and credential selection.

use crate::config::{Config, Tier};
use crate::httpx;
use crate::identity;
use crate::protocol::Protocol;
use anyhow::{anyhow, Result};
use axum::http::HeaderMap;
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
    base.trim_end_matches('/').ends_with("/zen")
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
    let base = target.base_url.trim_end_matches('/');
    let mut endpoint = format!("{base}{}", endpoint_path(base, target.protocol));
    if target.protocol == Protocol::Anthropic && !is_v1_upstream(base) {
        let mut parsed = Url::parse(&endpoint)?;
        parsed.query_pairs_mut().append_pair("beta", "true");
        endpoint = parsed.to_string();
    }
    let body_value: serde_json::Value = serde_json::from_slice(body)?;
    let ids = identity::derive_request_ids(headers, payload, "gateway");
    let mut request = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .body(body.to_vec());
    request = if is_v1_upstream(base) {
        v1_headers(request, target.protocol, &ids)
    } else {
        v2_headers(request, target.protocol, &ids)
    };
    if target.protocol == Protocol::Anthropic {
        request = request
            .header("x-api-key", &target.key)
            .header("anthropic-version", "2023-06-01");
        if !is_v1_upstream(base) {
            request = request.header("anthropic-beta", "interleaved-thinking-2025-05-14");
        }
    } else {
        request = request.header("Authorization", format!("Bearer {}", target.key));
    }
    let _ = body_value;
    Ok(request)
}

fn v1_headers(
    request: reqwest::RequestBuilder,
    protocol: Protocol,
    ids: &identity::RequestIDs,
) -> reqwest::RequestBuilder {
    let provider_utils = match protocol {
        Protocol::Responses => httpx::V1_RESPONSES_SDK,
        Protocol::Anthropic => httpx::V1_ANTHROPIC_SDK,
        _ => httpx::V1_CHAT_SDK,
    };
    let mut request = request
        .header("Accept", "*/*")
        .header("User-Agent", httpx::v1_model_user_agent(provider_utils))
        .header("x-opencode-client", "cli")
        .header("x-opencode-session", &ids.session)
        .header("x-opencode-session-id", &ids.session)
        .header("x-opencode-request", &ids.message)
        .header("x-opencode-project", &ids.project);
    if !ids.parent_session.is_empty() {
        let parent = identity::canonical_session_id(&ids.parent_session);
        request = request
            .header("x-opencode-parent-session-id", &parent)
            .header("x-parent-session-id", &parent);
    }
    request
}

fn v2_headers(
    request: reqwest::RequestBuilder,
    protocol: Protocol,
    ids: &identity::RequestIDs,
) -> reqwest::RequestBuilder {
    let mut root = ids.session.clone();
    if !ids.parent_session.is_empty() {
        root = identity::canonical_session_id(&ids.parent_session);
    }
    let child = if ids.child_session.is_empty() {
        ids.session.clone()
    } else {
        ids.child_session.clone()
    };
    let mut request = request
        .header("x-opencode-client", "cli")
        .header("x-session-affinity", &root)
        .header("X-Session-Id", &root)
        .header("x-opencode-session", &root)
        .header("x-opencode-session-id", &child)
        .header("User-Agent", httpx::v2_user_agent())
        .header("x-opencode-project", &ids.project);
    if !ids.parent_session.is_empty() {
        request = request
            .header("x-opencode-parent-session-id", &root)
            .header("x-parent-session-id", &root);
    }
    if protocol == Protocol::Anthropic {
        request = request.header("anthropic-beta", "interleaved-thinking-2025-05-14");
    }
    request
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
        .header("User-Agent", httpx::v2_user_agent());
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
