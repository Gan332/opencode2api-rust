//! Upstream request construction and credential selection.

use crate::config::{Config, Tier};
use crate::httpx;
use crate::identity;
use crate::protocol::Protocol;
use anyhow::{anyhow, Result};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use rand::RngCore;
use reqwest::Client;
use sha2::{Digest, Sha256};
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
    let ids = identity::derive_request_ids(headers, payload, "gateway");
    let prepared = prepare(target, &ids, body)?;
    Ok(client
        .post(prepared.url)
        .headers(prepared.headers)
        .body(prepared.body))
}

#[derive(Clone, Debug)]
pub struct PreparedHttpRequest {
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

pub fn request_url(target: &Target) -> Result<Url> {
    let base = target.base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}{}", endpoint_path(base, target.protocol)))?;
    if target.protocol == Protocol::Anthropic && !is_v1_upstream(base) {
        url.query_pairs_mut().append_pair("beta", "true");
    }
    Ok(url)
}

pub fn request_headers(target: &Target, ids: &identity::RequestIDs, _body: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    set_header(&mut headers, "Content-Type", "application/json");
    if is_v1_upstream(&target.base_url) {
        v1_headers(&mut headers, target.protocol, ids);
    } else {
        v2_headers(&mut headers, target.protocol, ids);
    }
    if target.protocol == Protocol::Anthropic {
        set_header(&mut headers, "x-api-key", &target.key);
        set_header(&mut headers, "anthropic-version", "2023-06-01");
        if !is_v1_upstream(&target.base_url) {
            set_header(
                &mut headers,
                "anthropic-beta",
                "interleaved-thinking-2025-05-14",
            );
        }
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
    body: &[u8],
) -> Result<PreparedHttpRequest> {
    Ok(PreparedHttpRequest {
        url: request_url(target)?,
        headers: request_headers(target, ids, body),
        body: body.to_vec(),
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

fn v1_headers(headers: &mut HeaderMap, protocol: Protocol, ids: &identity::RequestIDs) {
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
}

fn trace_headers(ids: &identity::RequestIDs) -> (String, String) {
    let mut hasher = Sha256::new();
    hasher.update(b"opencode-trace\0");
    hasher.update(ids.session.as_bytes());
    let digest = hasher.finalize();
    let trace = hex::encode(&digest[..16]);
    let mut span = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut span);
    let mut parent = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut parent);
    let span = hex::encode(span);
    let parent = hex::encode(parent);
    (
        format!("{trace}-{span}-1-{parent}"),
        format!("00-{trace}-{span}-01"),
    )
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
    let (b3, traceparent) = trace_headers(ids);
    set_header(headers, "b3", &b3);
    set_header(headers, "traceparent", &traceparent);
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
