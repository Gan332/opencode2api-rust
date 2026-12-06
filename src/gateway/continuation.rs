//! Anonymous Chat stream continuation.
//!
//! When an anonymous free-tier Chat stream dies after text has already been
//! delivered, the gateway asks the upstream for the remainder of the answer and
//! splices it into the downstream stream without repeating text.

use crate::gateway::upstream::{self, Target};
use crate::jsonutil::JMap;
use crate::protocol::stream_resume::StreamResumer;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use axum::http::HeaderMap;
use serde_json::{json, Value};
use std::time::Duration;

pub const MAX_CONTINUATION_PARTIAL_BYTES: usize = 512 << 10;

pub const CONTINUATION_INSTRUCTION: &str =
    "Continue exactly where you stopped. Do not repeat anything already written.";

pub const REASONING_CONTINUATION_INSTRUCTION: &str =
    "The previous response was interrupted after the following reasoning. Continue the task without repeating this reasoning and provide the final answer:\n\n";

pub fn build_continuation_body(original: &[u8], partial: &str, reasoning: &str) -> Result<Vec<u8>> {
    if partial.is_empty() && reasoning.is_empty() {
        return Err(anyhow!("stream continuation requires delivered output"));
    }
    if partial.len() > MAX_CONTINUATION_PARTIAL_BYTES
        || reasoning.len() > MAX_CONTINUATION_PARTIAL_BYTES
    {
        return Err(anyhow!("stream continuation output exceeds its limit"));
    }
    let value: Value = serde_json::from_slice(original)
        .map_err(|_| anyhow!("stream continuation base is not a Chat request"))?;
    let mut payload = value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("stream continuation base is not a Chat request"))?;
    if let Some(count) = payload.get("n") {
        if count.as_f64() != Some(1.0) {
            return Err(anyhow!("stream continuation requires a single Chat choice"));
        }
    }
    if payload.contains_key("input") {
        return Err(anyhow!(
            "stream continuation cannot replay a non-Chat request"
        ));
    }
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return Err(anyhow!("stream continuation base has no Chat messages"));
    }
    let mut messages = messages;
    if !partial.is_empty() {
        messages.push(json!({"role": "assistant", "content": partial}));
        messages.push(json!({"role": "user", "content": CONTINUATION_INSTRUCTION}));
    } else {
        messages.push(json!({
            "role": "user",
            "content": format!("{REASONING_CONTINUATION_INSTRUCTION}{reasoning}")
        }));
    }
    payload.insert("messages".into(), Value::Array(messages));
    payload.insert("stream".into(), Value::Bool(true));
    Ok(serde_json::to_vec(&Value::Object(payload))?)
}

/// Builds continuation requests for one interrupted anonymous Chat stream.
pub struct GatewayStreamResumer {
    client: reqwest::Client,
    target: Target,
    headers: HeaderMap,
    base_body: Vec<u8>,
    base_payload: JMap,
    continuation_timeout: Duration,
}

impl GatewayStreamResumer {
    pub fn new(
        client: reqwest::Client,
        target: Target,
        headers: HeaderMap,
        base_body: Vec<u8>,
        continuation_timeout: Duration,
    ) -> Self {
        let base_payload = serde_json::from_slice(&base_body)
            .ok()
            .and_then(|value: Value| value.as_object().cloned())
            .unwrap_or_default();
        Self {
            client,
            target,
            headers,
            base_body,
            base_payload,
            continuation_timeout,
        }
    }
}

#[async_trait]
impl StreamResumer for GatewayStreamResumer {
    async fn resume_segment(&self, partial: &str, reasoning: &str) -> Result<Option<Vec<u8>>> {
        if self.target.protocol != crate::protocol::Protocol::Chat {
            return Ok(None);
        }
        if self.continuation_timeout.is_zero() {
            return Ok(None);
        }
        let body = build_continuation_body(&self.base_body, partial, reasoning)?;
        let request = upstream::build_request(
            &self.client,
            &self.target,
            &body,
            &self.headers,
            &self.base_payload,
        )?;
        let response = match tokio::time::timeout(self.continuation_timeout, request.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(anyhow::Error::new(error)),
            Err(_) => return Ok(None),
        };
        if !response.status().is_success() {
            return Ok(None);
        }
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.contains("text/event-stream") {
            return Ok(None);
        }
        let collected =
            match tokio::time::timeout(self.continuation_timeout, response.bytes()).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(error)) => return Err(anyhow::Error::new(error)),
                Err(_) => return Ok(None),
            };
        if collected.is_empty() {
            return Ok(None);
        }
        Ok(Some(collected.to_vec()))
    }
}

pub fn continuation_request_hint(payload: &Value) -> bool {
    payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages.iter().any(|message| {
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .map(|content| content == CONTINUATION_INSTRUCTION)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

pub fn resolve_continuation_timeout(seconds: i64) -> Duration {
    if seconds <= 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(seconds as u64)
    }
}

pub fn parse_continuation_body(original: &[u8]) -> Result<JMap> {
    let value: Value = serde_json::from_slice(original).context("continuation body")?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("continuation body is not an object"))
}
