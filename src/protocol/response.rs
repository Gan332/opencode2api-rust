//! Complete (non-streaming) response conversion.

use crate::identity;
use crate::jsonutil::{self, JMap};
use crate::protocol::bridge::{
    as_prefix, bridge_blocks_text, int_at, slice_at, string_at, string_of, BridgeBlock,
    BridgeResponse, Usage,
};
use crate::protocol::content::{
    bridge_arguments_json, bridge_reasoning_signature, bridge_reasoning_text,
    custom_tool_call_arguments, decode_anthropic_blocks_checked, decode_chat_reasoning,
    decode_openai_blocks_checked, decode_responses_reasoning, encode_anthropic_blocks,
    encode_responses_reasoning,
};
use crate::protocol::tools::ToolRenames;
use crate::protocol::Protocol;
use anyhow::{bail, Result};
use serde_json::Value;

#[derive(Debug)]
pub struct StreamFailure {
    pub message: String,
    pub kind: String,
}

impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for StreamFailure {}

/// Converts a serialized response body from one protocol to another.
pub fn convert_response(
    from: Protocol,
    to: Protocol,
    body: &[u8],
    renames: &ToolRenames,
) -> Result<Vec<u8>> {
    if from == to {
        return Ok(body.to_vec());
    }
    let input: JMap = serde_json::from_slice(body)?;
    let response = decode_bridge_response(from, &input)?;
    if !response.error.is_empty() || response.stop == "error" {
        return Err(anyhow::Error::new(StreamFailure {
            message: response.error,
            kind: "upstream_error".into(),
        }));
    }
    Ok(serde_json::to_vec(&encode_bridge_response(
        to, &response, renames,
    ))?)
}

pub fn decode_bridge_response(protocol: Protocol, input: &JMap) -> Result<BridgeResponse> {
    let value = Value::Object(input.clone());
    let mut response = BridgeResponse {
        id: jsonutil::get_str(input, "id"),
        model: jsonutil::get_str(input, "model"),
        created: jsonutil::get_int(input, "created"),
        ..Default::default()
    };
    if response.created == 0 {
        response.created = jsonutil::get_int(input, "created_at");
    }
    if response.created == 0 {
        response.created = time::OffsetDateTime::now_utc().unix_timestamp();
    }
    match protocol {
        Protocol::Chat => {
            response.error = string_at(&value, &["error", "message"]);
            if !response.error.is_empty() {
                return Ok(response);
            }
            let choices = slice_at(&value, &["choices"]);
            if choices.is_empty() {
                bail!("chat response contains no choices");
            }
            let choice = &choices[0];
            let message = choice
                .as_object()
                .and_then(|map| map.get("message"))
                .cloned()
                .unwrap_or(Value::Null);
            response.reasoning = decode_chat_reasoning(&message);
            let blocks = decode_openai_blocks_checked(
                message
                    .as_object()
                    .and_then(|map| map.get("content"))
                    .unwrap_or(&Value::Null),
            )
            .map_err(|error| anyhow::anyhow!("chat response content: {error}"))?;
            response.text = response_text_blocks(&blocks, "Chat")?;
            for raw in slice_at(&message, &["tool_calls"]) {
                let function = raw
                    .as_object()
                    .and_then(|map| map.get("function"))
                    .cloned()
                    .unwrap_or(Value::Null);
                response.tools.push(BridgeBlock {
                    kind: "tool_call".into(),
                    id: string_of(&raw, "id"),
                    name: string_of(&function, "name"),
                    arguments_json: string_of(&function, "arguments"),
                    ..Default::default()
                });
            }
            response.stop = canonical_chat_stop(&string_of(choice, "finish_reason"));
            response.usage = decode_openai_usage(input.get("usage").and_then(Value::as_object));
        }
        Protocol::Responses => {
            for raw in slice_at(&value, &["output"]) {
                match string_of(&raw, "type").as_str() {
                    "reasoning" => response.reasoning.extend(decode_responses_reasoning(&raw)),
                    "message" => {
                        let blocks = decode_openai_blocks_checked(
                            raw.as_object()
                                .and_then(|map| map.get("content"))
                                .unwrap_or(&Value::Null),
                        )
                        .map_err(|error| anyhow::anyhow!("Responses response content: {error}"))?;
                        response
                            .text
                            .push_str(&response_text_blocks(&blocks, "Responses")?);
                    }
                    "function_call" => response.tools.push(BridgeBlock {
                        kind: "tool_call".into(),
                        id: jsonutil::first_string(&[
                            string_of(&raw, "call_id"),
                            string_of(&raw, "id"),
                        ]),
                        name: string_of(&raw, "name"),
                        arguments_json: string_of(&raw, "arguments"),
                        ..Default::default()
                    }),
                    "custom_tool_call" => {
                        let input = raw.get("input").cloned().unwrap_or(Value::Null);
                        response.tools.push(BridgeBlock {
                            kind: "tool_call".into(),
                            id: jsonutil::first_string(&[
                                string_of(&raw, "call_id"),
                                string_of(&raw, "id"),
                            ]),
                            name: string_of(&raw, "name"),
                            arguments_json: custom_tool_call_arguments(&input),
                            ..Default::default()
                        });
                    }
                    other => bail!("Responses response has unsupported output item type {other:?}"),
                }
            }
            response.stop = if response.tools.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            };
            if string_of(&value, "status") == "incomplete" {
                response.stop = canonical_responses_incomplete(&string_at(
                    &value,
                    &["incomplete_details", "reason"],
                ));
            } else if string_of(&value, "status") == "failed" {
                response.stop = "error".into();
                response.error = jsonutil::first_string(&[
                    string_at(&value, &["error", "message"]),
                    "upstream Responses request failed".into(),
                ]);
            }
            response.usage = decode_openai_usage(input.get("usage").and_then(Value::as_object));
        }
        Protocol::Anthropic => {
            if string_of(&value, "type") == "error" {
                response.error = jsonutil::first_string(&[
                    string_at(&value, &["error", "message"]),
                    "upstream Anthropic request failed".into(),
                ]);
            }
            let blocks =
                decode_anthropic_blocks_checked(input.get("content").unwrap_or(&Value::Null))
                    .map_err(|error| anyhow::anyhow!("Anthropic response content: {error}"))?;
            for block in blocks {
                match block.kind.as_str() {
                    "reasoning" => response.reasoning.push(block),
                    "text" => response.text.push_str(&block.text),
                    "tool_call" => response.tools.push(block),
                    other => bail!("Anthropic response contains unsupported {other} content block"),
                }
            }
            response.stop = canonical_anthropic_stop(&jsonutil::get_str(input, "stop_reason"));
            response.usage = decode_anthropic_usage(input.get("usage").and_then(Value::as_object));
        }
        Protocol::SystemOne => bail!("unsupported response protocol systemone"),
    }
    Ok(response)
}

pub fn encode_bridge_response(
    protocol: Protocol,
    response: &BridgeResponse,
    renames: &ToolRenames,
) -> Value {
    let mut response = response.clone();
    if response.id.is_empty() {
        response.id = identity::random_id("resp", 12);
    }
    if is_tool_stop(&response.stop) {
        response.tools = usable_tool_blocks(&response.tools);
        if response.tools.is_empty() {
            response.stop = "stop".into();
        }
    }
    match protocol {
        Protocol::Chat => {
            let mut message = JMap::new();
            message.insert("role".into(), Value::String("assistant".into()));
            message.insert("content".into(), Value::String(response.text.clone()));
            if let Some(text) = bridge_reasoning_text(&response.reasoning) {
                message.insert("reasoning_content".into(), Value::String(text));
            }
            let signature = bridge_reasoning_signature(&response.reasoning);
            if !signature.is_empty() {
                message.insert("reasoning_signature".into(), Value::String(signature));
            }
            if !response.tools.is_empty() {
                let mut calls = Vec::with_capacity(response.tools.len());
                for tool in &response.tools {
                    let (name, arguments) = resolve_tool_call(renames, tool);
                    calls.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"id\":{},\"type\":\"function\",\"function\":{{\"name\":{},\"arguments\":{}}}}}",
                        serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&arguments).unwrap_or_else(|_| "\"{}\"".into())
                    )));
                }
                message.insert("tool_calls".into(), Value::Array(calls));
            }
            jsonutil::parse_json_or_string(&format!(
                "{{\"id\":{},\"object\":\"chat.completion\",\"created\":{},\"model\":{},\"choices\":[{{\"index\":0,\"message\":{},\"finish_reason\":{}}}],\"usage\":{}}}",
                serde_json::to_string(&as_prefix(&response.id, "chatcmpl")).unwrap_or_else(|_| "\"\"".into()),
                response.created,
                serde_json::to_string(&response.model).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&message).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&chat_stop(&response.stop)).unwrap_or_else(|_| "\"stop\"".into()),
                serde_json::to_string(&openai_usage(&response.usage)).unwrap_or_else(|_| "{}".into())
            ))
        }
        Protocol::Responses => {
            let mut output: Vec<Value> = Vec::new();
            for reasoning in &response.reasoning {
                output.push(encode_responses_reasoning(reasoning, true));
            }
            if !response.text.is_empty() {
                output.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":{},\"annotations\":[]}}]}}",
                    serde_json::to_string(&identity::random_id("msg", 12)).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&response.text).unwrap_or_else(|_| "\"\"".into())
                )));
            }
            for tool in &response.tools {
                let (name, arguments) = resolve_tool_call(renames, tool);
                if renames.is_custom(&tool.name) {
                    let input = freeform_tool_input(&Value::String(arguments));
                    output.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"id\":{},\"type\":\"custom_tool_call\",\"status\":\"completed\",\"call_id\":{},\"name\":{},\"input\":{}}}",
                        serde_json::to_string(&identity::random_id("ctc", 12)).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&input).unwrap_or_else(|_| "\"\"".into())
                    )));
                    continue;
                }
                output.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":{},\"name\":{},\"arguments\":{}}}",
                    serde_json::to_string(&identity::random_id("fc", 12)).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&arguments).unwrap_or_else(|_| "\"{}\"".into())
                )));
            }
            let (status, incomplete) =
                if response.stop == "length" || response.stop == "content_filter" {
                    (
                        "incomplete",
                        jsonutil::parse_json_or_string(&format!(
                            "{{\"reason\":{}}}",
                            serde_json::to_string(&responses_incomplete_reason(&response.stop))
                                .unwrap_or_else(|_| "\"max_output_tokens\"".into())
                        )),
                    )
                } else if response.stop == "error" {
                    ("failed", Value::Null)
                } else {
                    ("completed", Value::Null)
                };
            jsonutil::parse_json_or_string(&format!(
                "{{\"id\":{},\"object\":\"response\",\"created_at\":{},\"status\":{},\"model\":{},\"output\":{},\"error\":null,\"incomplete_details\":{},\"usage\":{{\"input_tokens\":{},\"output_tokens\":{},\"total_tokens\":{},\"input_tokens_details\":{{\"cached_tokens\":{}}},\"output_tokens_details\":{{\"reasoning_tokens\":{}}}}}}}",
                serde_json::to_string(&as_prefix(&response.id, "resp")).unwrap_or_else(|_| "\"\"".into()),
                response.created,
                serde_json::to_string(status).unwrap_or_else(|_| "\"completed\"".into()),
                serde_json::to_string(&response.model).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&Value::Array(output)).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&incomplete).unwrap_or_else(|_| "null".into()),
                response.usage.input,
                response.usage.output,
                response.usage.total,
                response.usage.cached,
                response.usage.reasoning
            ))
        }
        Protocol::Anthropic => {
            let mut content: Vec<Value> = encode_anthropic_blocks(&response.reasoning);
            if !response.text.is_empty() {
                content.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"text\",\"text\":{}}}",
                    serde_json::to_string(&response.text).unwrap_or_else(|_| "\"\"".into())
                )));
            }
            for tool in &response.tools {
                let (name, arguments) = resolve_tool_call(renames, tool);
                content.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"tool_use\",\"id\":{},\"name\":{},\"input\":{}}}",
                    serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&jsonutil::parse_json_or_string(&arguments))
                        .unwrap_or_else(|_| "null".into())
                )));
            }
            jsonutil::parse_json_or_string(&format!(
                "{{\"id\":{},\"type\":\"message\",\"role\":\"assistant\",\"model\":{},\"content\":{},\"stop_reason\":{},\"stop_sequence\":null,\"usage\":{}}}",
                serde_json::to_string(&as_prefix(&response.id, "msg")).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&response.model).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&Value::Array(content)).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&anthropic_stop(&response.stop)).unwrap_or_else(|_| "\"end_turn\"".into()),
                serde_json::to_string(&anthropic_usage(&response.usage)).unwrap_or_else(|_| "{}".into())
            ))
        }
        Protocol::SystemOne => Value::Object(JMap::new()),
    }
}

fn resolve_tool_call(renames: &ToolRenames, tool: &BridgeBlock) -> (String, String) {
    (renames.resolve(&tool.name).0, bridge_arguments_json(tool))
}

pub fn decode_openai_usage(usage: Option<&JMap>) -> Usage {
    let usage = Value::Object(usage.cloned().unwrap_or_default());
    let input = jsonutil::first_non_zero(&[
        int_at(&usage, &["prompt_tokens"]),
        int_at(&usage, &["input_tokens"]),
    ]);
    let output = jsonutil::first_non_zero(&[
        int_at(&usage, &["completion_tokens"]),
        int_at(&usage, &["output_tokens"]),
    ]);
    let mut total = int_at(&usage, &["total_tokens"]);
    if total == 0 {
        total = input + output;
    }
    let cached = jsonutil::first_non_zero(&[
        int_at(&usage, &["prompt_tokens_details", "cached_tokens"]),
        int_at(&usage, &["input_tokens_details", "cached_tokens"]),
    ]);
    let cache_creation = jsonutil::first_non_zero(&[
        int_at(&usage, &["cache_creation_input_tokens"]),
        int_at(
            &usage,
            &["prompt_tokens_details", "cache_creation_input_tokens"],
        ),
        int_at(&usage, &["prompt_tokens_details", "cache_write_tokens"]),
        int_at(
            &usage,
            &["input_tokens_details", "cache_creation_input_tokens"],
        ),
    ]);
    let reasoning = jsonutil::first_non_zero(&[
        int_at(&usage, &["completion_tokens_details", "reasoning_tokens"]),
        int_at(&usage, &["output_tokens_details", "reasoning_tokens"]),
    ]);
    Usage {
        input,
        output,
        total,
        cached,
        cache_creation,
        reasoning,
    }
}

pub fn decode_anthropic_usage(usage: Option<&JMap>) -> Usage {
    let usage = Value::Object(usage.cloned().unwrap_or_default());
    let mut input = int_at(&usage, &["input_tokens"]);
    let cached = int_at(&usage, &["cache_read_input_tokens"]);
    let cache_creation = int_at(&usage, &["cache_creation_input_tokens"]);
    let output = int_at(&usage, &["output_tokens"]);
    input += cached + cache_creation;
    Usage {
        input,
        output,
        total: input + output,
        cached,
        cache_creation,
        reasoning: 0,
    }
}

pub fn openai_usage(usage: &Usage) -> Value {
    jsonutil::parse_json_or_string(&format!(
        "{{\"prompt_tokens\":{},\"completion_tokens\":{},\"total_tokens\":{},\"prompt_tokens_details\":{{\"cached_tokens\":{}}},\"completion_tokens_details\":{{\"reasoning_tokens\":{}}}}}",
        usage.input, usage.output, usage.total, usage.cached, usage.reasoning
    ))
}

pub fn anthropic_usage(usage: &Usage) -> Value {
    jsonutil::parse_json_or_string(&format!(
        "{{\"input_tokens\":{},\"output_tokens\":{},\"cache_creation_input_tokens\":{},\"cache_read_input_tokens\":{}}}",
        (usage.input - usage.cached - usage.cache_creation).max(0),
        usage.output,
        usage.cache_creation,
        usage.cached
    ))
}

pub fn chat_stop(stop: &str) -> String {
    match stop {
        "tool_use" | "tool_calls" => "tool_calls",
        "max_tokens" | "length" => "length",
        "content_filter" => "content_filter",
        "error" => "error",
        _ => "stop",
    }
    .to_string()
}

pub fn anthropic_stop(stop: &str) -> String {
    match stop {
        "tool_use" | "tool_calls" => "tool_use",
        "max_tokens" | "length" => "max_tokens",
        "stop_sequence" | "pause_turn" | "refusal" => stop,
        _ => "end_turn",
    }
    .to_string()
}

pub fn canonical_chat_stop(stop: &str) -> String {
    match stop {
        "tool_calls" | "function_call" => "tool_calls",
        "length" => "length",
        "content_filter" => "content_filter",
        "error" | "network_error" | "server_error" => "error",
        _ => "stop",
    }
    .to_string()
}

pub fn canonical_anthropic_stop(stop: &str) -> String {
    match stop {
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        "stop_sequence" | "pause_turn" | "refusal" => stop,
        "error" | "network_error" | "server_error" => "error",
        _ => "stop",
    }
    .to_string()
}

pub fn is_tool_stop(stop: &str) -> bool {
    matches!(stop, "tool_calls" | "tool_use" | "function_call")
}

pub fn usable_tool_blocks(tools: &[BridgeBlock]) -> Vec<BridgeBlock> {
    tools
        .iter()
        .filter(|tool| !tool.name.trim().is_empty())
        .cloned()
        .collect()
}

pub fn canonical_responses_incomplete(reason: &str) -> String {
    if reason == "content_filter" {
        "content_filter".into()
    } else {
        "length".into()
    }
}

pub fn responses_incomplete_reason(stop: &str) -> String {
    if stop == "content_filter" {
        "content_filter".into()
    } else {
        "max_output_tokens".into()
    }
}

pub fn response_text_blocks(blocks: &[BridgeBlock], protocol: &str) -> Result<String> {
    for block in blocks {
        if block.kind != "text" {
            bail!(
                "{protocol} response contains unsupported {} content block",
                block.kind
            );
        }
    }
    Ok(bridge_blocks_text(blocks))
}

pub fn response_usage(protocol: Protocol, body: &[u8]) -> Option<Usage> {
    let payload: JMap = serde_json::from_slice(body).ok()?;
    let usage = payload.get("usage")?.as_object()?;
    if usage.is_empty() {
        return None;
    }
    if protocol == Protocol::Anthropic {
        Some(decode_anthropic_usage(Some(usage)))
    } else {
        Some(decode_openai_usage(Some(usage)))
    }
}

pub fn may_carry_tool_name(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains(crate::protocol::tools::CLIENT_TOOL_PREFIX)
        || text.contains("\"tool_calls\"")
        || text.contains("\"function_call\"")
        || text.contains("\"custom_tool_call\"")
        || text.contains("\"tool_use\"")
        || text.contains("\"server_tool_use\"")
}

pub fn freeform_tool_input(arguments: &Value) -> String {
    let raw = match arguments {
        Value::Null => return String::new(),
        Value::String(text) if !text.is_empty() => text.clone(),
        other => match serde_json::to_string(other) {
            Ok(encoded) => encoded,
            Err(_) => return String::new(),
        },
    };
    let Ok(fields) = serde_json::from_str::<JMap>(&raw) else {
        return raw;
    };
    if fields.len() != 1 {
        return raw;
    }
    for value in fields.values() {
        if let Value::String(text) = value {
            return text.clone();
        }
    }
    raw
}

pub fn rename_response_tool(body: &[u8], protocol: Protocol, renames: &ToolRenames) -> Vec<u8> {
    if renames.noop() || body.is_empty() || !may_carry_tool_name(body) {
        return body.to_vec();
    }
    let Ok(mut payload) = serde_json::from_slice::<JMap>(body) else {
        return body.to_vec();
    };
    if !rename_tool_in_map(&mut payload, protocol, renames) {
        return body.to_vec();
    }
    serde_json::to_vec(&payload).unwrap_or_else(|_| body.to_vec())
}

pub fn rename_tool_in_map(payload: &mut JMap, protocol: Protocol, renames: &ToolRenames) -> bool {
    fn rename(container: &mut JMap, renames: &ToolRenames) -> bool {
        let Some(name) = container
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return false;
        };
        let (client, renamed) = renames.resolve(&name);
        if !renamed {
            return false;
        }
        container.insert("name".into(), Value::String(client));
        true
    }

    fn rename_item(item: &mut JMap, renames: &ToolRenames) -> bool {
        match item.get("type").and_then(Value::as_str).unwrap_or_default() {
            "function_call" => {
                let renamed = rename(item, renames);
                let is_custom = item
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| renames.is_custom(name));
                if is_custom {
                    let arguments = item.get("arguments").cloned().unwrap_or(Value::Null);
                    item.insert(
                        "input".into(),
                        Value::String(freeform_tool_input(&arguments)),
                    );
                    let _ = item.remove("arguments");
                    item.insert("type".into(), Value::String("custom_tool_call".into()));
                    return true;
                }
                renamed
            }
            "custom_tool_call" => rename(item, renames),
            _ => false,
        }
    }

    fn rename_call_list(container: &mut JMap, renames: &ToolRenames) -> bool {
        let mut changed = false;
        if let Some(Value::Array(calls)) = container.get_mut("tool_calls") {
            for raw in calls {
                if let Some(call) = raw.as_object_mut() {
                    if let Some(Value::Object(function)) = call.get_mut("function") {
                        if rename(function, renames) {
                            changed = true;
                        }
                    }
                }
            }
        }
        if let Some(Value::Object(function)) = container.get_mut("function_call") {
            if rename(function, renames) {
                changed = true;
            }
        }
        changed
    }

    let mut changed = false;
    match protocol {
        Protocol::Chat => {
            if let Some(Value::Array(choices)) = payload.get_mut("choices") {
                for raw in choices {
                    if let Some(choice) = raw.as_object_mut() {
                        for key in ["message", "delta"] {
                            if let Some(Value::Object(container)) = choice.get_mut(key) {
                                if rename_call_list(container, renames) {
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        Protocol::Responses => {
            if let Some(Value::Object(item)) = payload.get_mut("item") {
                if rename_item(item, renames) {
                    changed = true;
                }
            }
            if let Some(Value::Array(output)) = payload.get_mut("output") {
                for raw in output {
                    if let Some(item) = raw.as_object_mut() {
                        if rename_item(item, renames) {
                            changed = true;
                        }
                    }
                }
            }
            if let Some(Value::Object(response)) = payload.get_mut("response") {
                if let Some(Value::Array(output)) = response.get_mut("output") {
                    for raw in output {
                        if let Some(item) = raw.as_object_mut() {
                            if rename_item(item, renames) {
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        Protocol::Anthropic => {
            if let Some(Value::Object(block)) = payload.get_mut("content_block") {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && rename(block, renames)
                {
                    changed = true;
                }
            }
            if let Some(Value::Array(content)) = payload.get_mut("content") {
                for raw in content {
                    if let Some(block) = raw.as_object_mut() {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use")
                            && rename(block, renames)
                        {
                            changed = true;
                        }
                    }
                }
            }
        }
        Protocol::SystemOne => {}
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::tools::client_tool_wire_name;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn custom_renames() -> ToolRenames {
        let mut renames = ToolRenames::new();
        let mut used = BTreeSet::new();
        let wire = client_tool_wire_name("apply_patch", &mut used);
        renames.add("apply_patch", &wire);
        renames.mark_custom("apply_patch");
        renames.bind_official("patch", "apply_patch");
        renames
    }

    #[test]
    fn freeform_tool_input_unwraps_single_string_field() {
        assert_eq!(freeform_tool_input(&Value::Null), "");
        assert_eq!(freeform_tool_input(&json!("plain text")), "plain text");
        assert_eq!(
            freeform_tool_input(&json!({"patchText": "*** Begin Patch\n*** End Patch\n"})),
            "*** Begin Patch\n*** End Patch\n"
        );
        assert_eq!(freeform_tool_input(&json!({"input": ""})), "");
        assert_eq!(freeform_tool_input(&json!({"a": 1})), "{\"a\":1}");
        assert_eq!(
            freeform_tool_input(&json!({"a": "x", "b": "y"})),
            "{\"a\":\"x\",\"b\":\"y\"}"
        );
        assert_eq!(freeform_tool_input(&json!([1, 2])), "[1,2]");
        assert_eq!(freeform_tool_input(&json!("")), "\"\"");
        assert_eq!(freeform_tool_input(&json!("not json")), "not json");
    }

    #[test]
    fn convert_response_turns_custom_tool_call_into_custom_item() {
        let renames = custom_renames();
        let body_value = json!({
            "id": "chatcmpl-1",
            "model": "m",
            "created": 1,
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "patch",
                            "arguments": "{\"patchText\":\"*** Begin Patch\\n*** End Patch\\n\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 1,
                "completion_tokens": 2,
                "total_tokens": 3
            }
        });
        let body = serde_json::to_vec(&body_value).expect("encode");
        let result = convert_response(Protocol::Chat, Protocol::Responses, &body, &renames);
        let output = result.expect("convert");
        let value: Value = serde_json::from_slice(&output).expect("decode");
        let items = value["output"].as_array().expect("output");
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(
            item.get("type").and_then(Value::as_str),
            Some("custom_tool_call")
        );
        assert_eq!(
            item.get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        assert_eq!(
            item.get("input").and_then(Value::as_str),
            Some("*** Begin Patch\n*** End Patch\n")
        );
        assert!(item.get("arguments").is_none());
    }

    #[test]
    fn rename_response_tool_converts_custom_function_call() {
        let renames = custom_renames();
        let body_value = json!({
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "patch",
                "arguments": "{\"patchText\":\"hello\"}"
            }
        });
        let body = serde_json::to_vec(&body_value).expect("encode");
        let renamed = rename_response_tool(&body, Protocol::Responses, &renames);
        let value: Value = serde_json::from_slice(&renamed).expect("decode");
        let item = value["item"].as_object().expect("item");
        assert_eq!(
            item.get("type").and_then(Value::as_str),
            Some("custom_tool_call")
        );
        assert_eq!(
            item.get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        assert_eq!(
            item.get("input").and_then(Value::as_str),
            Some("hello")
        );
        assert!(item.get("arguments").is_none());
    }

    #[test]
    fn custom_mark_alone_triggers_rewrite() {
        let mut renames = ToolRenames::new();
        renames.mark_custom("apply_patch");
        assert!(!renames.noop());
        let body_value = json!({
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "apply_patch",
                "arguments": "{\"input\":\"patch\"}"
            }
        });
        let body = serde_json::to_vec(&body_value).expect("encode");
        let renamed = rename_response_tool(&body, Protocol::Responses, &renames);
        let value: Value = serde_json::from_slice(&renamed).expect("decode");
        let item = value["item"].as_object().expect("item");
        assert_eq!(
            item.get("type").and_then(Value::as_str),
            Some("custom_tool_call")
        );
        assert_eq!(
            item.get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        assert_eq!(
            item.get("input").and_then(Value::as_str),
            Some("patch")
        );
        assert!(item.get("arguments").is_none());
    }
}
