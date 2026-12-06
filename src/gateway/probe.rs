//! Free-model availability probes.

use super::*;
use crate::models::EffortProbe;
use anyhow::anyhow;

#[derive(Clone, Debug, Default)]
pub struct ProbeResult {
    pub success: bool,
    pub attempted: bool,
    pub effort_rejected: bool,
    pub reason: String,
    pub channel: String,
    pub effort: EffortProbe,
}

struct Lane {
    key: String,
    name: &'static str,
    base_url: String,
    anonymous: bool,
}

pub async fn probe_free_model(gateway: &Gateway, model: &str) -> ProbeResult {
    if !gateway.catalog.is_free_model(model) {
        return ProbeResult {
            reason: "not_free".into(),
            ..Default::default()
        };
    }
    let cfg = &gateway.cfg;
    let has_zen = !cfg.zen_keys.is_empty() || cfg.zen_oauth.is_some();
    let has_go = !cfg.go_keys.is_empty() || cfg.go_oauth.is_some();
    let diagnostic =
        gateway
            .catalog
            .diagnostic(model, Some(Protocol::Chat), has_zen, has_go, cfg.anonymous);
    let protocol = diagnostic
        .native_protocols
        .get(&Tier::Zen)
        .copied()
        .unwrap_or(diagnostic.native_protocol);
    if !diagnostic.available_zen || !gateway.catalog.supported(model) {
        return ProbeResult {
            reason: "unsupported_probe".into(),
            ..Default::default()
        };
    }
    let mut lanes: Vec<Lane> = Vec::new();
    if cfg.anonymous {
        lanes.push(Lane {
            key: "public".into(),
            name: "anonymous",
            base_url: cfg.upstream.anonymous.clone(),
            anonymous: true,
        });
    }
    let (key, channel) = upstream::select_key(cfg, Tier::Zen);
    if !key.is_empty() && channel != "none" {
        lanes.push(Lane {
            key,
            name: "zen",
            base_url: cfg.upstream.zen.clone(),
            anonymous: false,
        });
    }
    if lanes.is_empty() {
        return ProbeResult {
            reason: "no_probe_channel".into(),
            ..Default::default()
        };
    }
    let mut result = ProbeResult::default();
    let mut inconclusive = String::new();
    for lane in lanes {
        if !cfg.models.active_probes {
            return ProbeResult {
                reason: "active_probes_disabled".into(),
                ..Default::default()
            };
        }
        let mut outcome = probe_attempt(
            gateway,
            &lane.base_url,
            &lane.key,
            model,
            protocol,
            lane.anonymous,
            "",
        )
        .await;
        outcome.channel = lane.name.to_string();
        if outcome.success {
            if cfg.forced_effort(model) == "auto" && protocol != Protocol::SystemOne {
                outcome.effort = probe_effort_ceiling(gateway, model, protocol, &lane).await;
            }
            return outcome;
        }
        if outcome.reason != "model_unavailable" {
            inconclusive = outcome.reason.clone();
        }
        result = outcome;
    }
    if !inconclusive.is_empty() {
        result.reason = inconclusive;
    }
    result
}

async fn probe_effort_ceiling(
    gateway: &Gateway,
    model: &str,
    protocol: Protocol,
    lane: &Lane,
) -> EffortProbe {
    let metadata = gateway.catalog.metadata_for_tier(model, Tier::Zen);
    if !metadata.reasoning {
        return EffortProbe {
            effort: "none".into(),
            protocol: protocol.as_str().into(),
            reset: false,
        };
    }
    for effort in ["max", "xhigh", "high", "medium", "low", "minimal"] {
        let outcome = probe_attempt(
            gateway,
            &lane.base_url,
            &lane.key,
            model,
            protocol,
            lane.anonymous,
            effort,
        )
        .await;
        if outcome.success {
            return EffortProbe {
                effort: effort.to_string(),
                protocol: protocol.as_str().into(),
                reset: false,
            };
        }
        if !outcome.effort_rejected {
            break;
        }
    }
    EffortProbe {
        effort: "none".into(),
        protocol: protocol.as_str().into(),
        reset: false,
    }
}

fn probe_payload(model: &str, protocol: Protocol, effort: &str, base_url: &str) -> Result<Vec<u8>> {
    if protocol == Protocol::SystemOne {
        let payload = json!({
            "model": model,
            "state": "1 + 1 = 2",
            "questions": {
                "arithmetic": {
                    "type": "noul",
                    "instructions": "Is 1 + 1 equal to 2?",
                },
            },
        });
        return Ok(serde_json::to_vec(&payload)?);
    }
    let mut payload = JMap::new();
    payload.insert("model".into(), Value::String(model.to_string()));
    payload.insert("stream".into(), Value::Bool(true));
    payload.insert("max_tokens".into(), json!(64));
    payload.insert(
        "messages".into(),
        json!([{"role": "user", "content": "Reply with OK."}]),
    );
    let mut converted = prepare_request(Protocol::Chat, protocol, &payload, base_url)?;
    if !effort.is_empty() {
        forced_effort(protocol, &mut converted, effort);
    }
    Ok(serde_json::to_vec(&converted)?)
}

async fn probe_attempt(
    gateway: &Gateway,
    base_url: &str,
    key: &str,
    model: &str,
    protocol: Protocol,
    anonymous: bool,
    effort: &str,
) -> ProbeResult {
    let body = match probe_payload(model, protocol, effort, base_url) {
        Ok(body) => body,
        Err(_) => {
            return ProbeResult {
                reason: "request_conversion_error".into(),
                ..Default::default()
            }
        }
    };
    let target = upstream::Target {
        model: model.to_string(),
        public_model: model.to_string(),
        protocol,
        tier: Tier::Zen,
        base_url: base_url.to_string(),
        key: key.to_string(),
        anonymous,
        channel: if anonymous {
            "anonymous".into()
        } else {
            "zen".into()
        },
        oauth_model_id: String::new(),
    };
    let empty = JMap::new();
    let request =
        match upstream::build_request(&gateway.client, &target, &body, &HeaderMap::new(), &empty) {
            Ok(request) => request.timeout(Duration::from_secs(60)),
            Err(_) => {
                return ProbeResult {
                    reason: "request_creation_error".into(),
                    ..Default::default()
                }
            }
        };
    let response = match tokio::time::timeout(Duration::from_secs(65), request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => {
            return ProbeResult {
                attempted: true,
                reason: "transport_error".into(),
                ..Default::default()
            }
        }
        Err(_) => {
            return ProbeResult {
                attempted: true,
                reason: "probe_timeout".into(),
                ..Default::default()
            }
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let body = response.bytes().await.unwrap_or_default().to_vec();
        let text = String::from_utf8_lossy(&body);
        if abuse::is_network_abuse_block(status, &body) {
            return ProbeResult {
                attempted: true,
                reason: "network_abuse_blocked".into(),
                ..Default::default()
            };
        }
        let mut result = ProbeResult {
            attempted: true,
            reason: format!("http_{}", status.as_u16()),
            ..Default::default()
        };
        result.effort_rejected = is_effort_rejection(status.as_u16(), &text);
        if crate::models::availability::is_model_unavailable_reason(status.as_u16(), &text) {
            result.reason = "model_unavailable".into();
        }
        return result;
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => {
            return ProbeResult {
                attempted: true,
                reason: "invalid_or_incomplete_response".into(),
                ..Default::default()
            }
        }
    };
    let mut outcome = ProbeResult {
        attempted: true,
        ..Default::default()
    };
    let result: Result<()> =
        if content_type.contains("text/event-stream") && protocol != Protocol::SystemOne {
            crate::protocol::stream::collapse_stream(&bytes[..], protocol, model).map(|_| ())
        } else {
            validate_document(&bytes, protocol)
        };
    match result {
        Ok(()) => {
            outcome.success = true;
            outcome.reason = "probe_succeeded".into();
        }
        Err(error) => {
            outcome.reason = "invalid_or_incomplete_response".into();
            let message = error.to_string();
            let text = message.to_ascii_lowercase();
            outcome.effort_rejected = is_effort_rejection(400, &text);
            if crate::models::availability::is_model_unavailable_reason(400, &text) {
                outcome.reason = "model_unavailable".into();
            }
        }
    }
    outcome
}

fn validate_document(bytes: &[u8], protocol: Protocol) -> Result<()> {
    let document: Value = serde_json::from_slice(bytes)?;
    if document.is_null()
        || document
            .get("error")
            .map(|value| !value.is_null())
            .unwrap_or(false)
    {
        return Err(anyhow!("upstream error envelope"));
    }
    match protocol {
        Protocol::SystemOne => {
            let answer = document
                .get("answers")
                .and_then(|value| value.get("arithmetic"))
                .ok_or_else(|| anyhow!("missing System One answer"))?;
            let probability = answer
                .get("noul")
                .and_then(Value::as_f64)
                .ok_or_else(|| anyhow!("invalid System One answer"))?;
            if !(0.0..=1.0).contains(&probability)
                || answer.get("type").and_then(Value::as_str) != Some("noul")
            {
                return Err(anyhow!("invalid System One answer"));
            }
        }
        Protocol::Anthropic => {
            if !document
                .get("content")
                .map(Value::is_array)
                .unwrap_or(false)
            {
                return Err(anyhow!("invalid response schema"));
            }
        }
        Protocol::Responses => {
            if !document.get("output").map(Value::is_array).unwrap_or(false) {
                return Err(anyhow!("invalid response schema"));
            }
        }
        Protocol::Chat => {
            if !document
                .get("choices")
                .map(Value::is_array)
                .unwrap_or(false)
            {
                return Err(anyhow!("invalid response schema"));
            }
        }
    }
    Ok(())
}

pub fn is_effort_rejection(status: u16, body: &str) -> bool {
    if status != 400 && status != 422 {
        return false;
    }
    let text = body.to_ascii_lowercase();
    if !text.contains("effort") && !text.contains("thinking") && !text.contains("reasoning") {
        return false;
    }
    [
        "invalid",
        "unsupported",
        "not support",
        "not allowed",
        "must be",
        "allowed values",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}
