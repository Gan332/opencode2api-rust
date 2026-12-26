//! Request conversion between the three message protocols.

use crate::jsonutil::{self, JMap};
use crate::protocol::bridge::{
    anthropic_thinking, as_slice, budget_for_effort, first_non_null, reasoning_budget,
    reasoning_disabled, reasoning_effort, string_at, string_of, with_reasoning_budget, BridgeBlock,
    BridgeMessage, BridgeRequest, BridgeTool, ToolResult, TOOL_REASONING_PLACEHOLDER,
};
use crate::protocol::content::{
    append_bridge_block, bridge_arguments_json, bridge_blocks_text, chat_response_format,
    custom_tool_call_arguments, decode_anthropic_blocks_checked, decode_anthropic_tool_choice,
    decode_chat_reasoning, decode_chat_tool_choice, decode_openai_blocks_checked,
    decode_responses_reasoning, decode_responses_tool_choice, encode_anthropic_blocks,
    encode_anthropic_tool_choice, encode_chat_blocks, encode_chat_tool_choice,
    encode_responses_reasoning_input, encode_responses_tool_choice, responses_text_format,
};
use crate::protocol::Protocol;
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MIN_RESPONSES_MAX_OUTPUT_TOKENS: i64 = 16;

/// Prepares a client body for an upstream request.
pub fn prepare_request(
    from: Protocol,
    to: Protocol,
    input: &JMap,
    upstream_url: &str,
) -> Result<JMap> {
    let mut output = convert_request(from, to, input)?;
    if to == Protocol::Responses {
        let floored = floor_responses_max_tokens(
            output
                .get("max_output_tokens")
                .cloned()
                .unwrap_or(Value::Null),
        );
        jsonutil::put(&mut output, "max_output_tokens", floored);
    }
    if to == Protocol::Chat {
        normalize_chat_empty_content(&mut output);
    }
    let model = jsonutil::get_str(&output, "model");
    normalize_tool_reasoning_history(to, &model, upstream_url, &mut output);
    Ok(output)
}

/// Converts one decoded request body between protocols.
pub fn convert_request(from: Protocol, to: Protocol, input: &JMap) -> Result<JMap> {
    if from == to {
        return Ok(input.clone());
    }
    let request = decode_bridge_request(from, input)?;
    encode_bridge_request(to, &request)
}

pub fn decode_bridge_request(protocol: Protocol, input: &JMap) -> Result<BridgeRequest> {
    let value = Value::Object(input.clone());
    let mut request = BridgeRequest {
        model: jsonutil::get_str(input, "model"),
        stream: jsonutil::get_bool(input, "stream"),
        temperature: input.get("temperature").cloned().unwrap_or(Value::Null),
        top_p: input.get("top_p").cloned().unwrap_or(Value::Null),
        metadata: input.get("metadata").cloned().unwrap_or(Value::Null),
        ..Default::default()
    };
    match protocol {
        Protocol::Chat => {
            request.max_tokens = first_non_null(vec![
                input
                    .get("max_completion_tokens")
                    .cloned()
                    .unwrap_or(Value::Null),
                input.get("max_tokens").cloned().unwrap_or(Value::Null),
            ]);
            request.stop = input.get("stop").cloned().unwrap_or(Value::Null);
            request.reasoning = first_non_null(vec![
                input
                    .get("reasoning_effort")
                    .cloned()
                    .unwrap_or(Value::Null),
                input.get("reasoning").cloned().unwrap_or(Value::Null),
            ]);
            if reasoning_disabled(input.get("thinking").unwrap_or(&Value::Null)) {
                request.reasoning = Value::String("none".into());
            }
            for (i, raw) in jsonutil::slice_at(input, &["messages"]).iter().enumerate() {
                let Some(message) = raw.as_object() else {
                    bail!("messages[{i}] must be an object");
                };
                let role = jsonutil::get_str(message, "role");
                let mut blocks =
                    decode_openai_blocks_checked(message.get("content").unwrap_or(&Value::Null))
                        .map_err(|error| anyhow::anyhow!("messages[{i}]: {error}"))?;
                if role == "assistant" {
                    let reasoning = decode_chat_reasoning(raw);
                    let mut combined = reasoning;
                    combined.append(&mut blocks);
                    blocks = combined;
                    let budget = jsonutil::get_int(message, "reasoning_budget_tokens");
                    if budget > 0 {
                        request.reasoning =
                            with_reasoning_budget(request.reasoning.clone(), budget);
                    }
                }
                for (j, raw_call) in jsonutil::slice_at(message, &["tool_calls"])
                    .iter()
                    .enumerate()
                {
                    let Some(call) = raw_call.as_object() else {
                        bail!("messages[{i}].tool_calls[{j}] must be an object");
                    };
                    let function = call
                        .get("function")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    blocks.push(BridgeBlock {
                        kind: "tool_call".into(),
                        id: jsonutil::get_str(call, "id"),
                        name: function
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments_json: function
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        ..Default::default()
                    });
                }
                match role.as_str() {
                    "system" => request.system.extend(blocks),
                    "developer" => request.developer.extend(blocks),
                    "tool" => request.messages.push(BridgeMessage {
                        role: "user".into(),
                        blocks: vec![BridgeBlock {
                            kind: "tool_result".into(),
                            call_id: jsonutil::get_str(message, "tool_call_id"),
                            result: ToolResult::Raw(
                                message.get("content").cloned().unwrap_or(Value::Null),
                            ),
                            ..Default::default()
                        }],
                    }),
                    "user" | "assistant" => request.messages.push(BridgeMessage { role, blocks }),
                    other => bail!("messages[{i}] has unsupported role {other:?}"),
                }
            }
            for (i, raw) in jsonutil::slice_at(input, &["tools"]).iter().enumerate() {
                let Some(tool) = raw.as_object() else {
                    bail!("tools[{i}] must be a function tool");
                };
                if jsonutil::get_str(tool, "type") != "function" {
                    bail!("tools[{i}] must be a function tool");
                }
                let function = tool
                    .get("function")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                request.tools.push(BridgeTool {
                    name: function
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    description: function
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    schema: function.get("parameters").cloned().unwrap_or(Value::Null),
                    strict: function
                        .get("strict")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
            request.tool_choice =
                decode_chat_tool_choice(input.get("tool_choice").unwrap_or(&Value::Null));
            request.response_format = input.get("response_format").cloned().unwrap_or(Value::Null);
            request.parallel_tool_calls = input
                .get("parallel_tool_calls")
                .cloned()
                .unwrap_or(Value::Null);
            request.frequency_penalty = input
                .get("frequency_penalty")
                .cloned()
                .unwrap_or(Value::Null);
            request.presence_penalty = input
                .get("presence_penalty")
                .cloned()
                .unwrap_or(Value::Null);
            request.seed = input.get("seed").cloned().unwrap_or(Value::Null);
            request.prompt_cache_key = input
                .get("prompt_cache_key")
                .cloned()
                .unwrap_or(Value::Null);
            request.safety_identifier = input
                .get("safety_identifier")
                .cloned()
                .unwrap_or(Value::Null);
            request.service_tier = input.get("service_tier").cloned().unwrap_or(Value::Null);
            request.store = input.get("store").cloned().unwrap_or(Value::Null);
        }
        Protocol::Responses => {
            request.max_tokens = input
                .get("max_output_tokens")
                .cloned()
                .unwrap_or(Value::Null);
            request.stop = input.get("stop").cloned().unwrap_or(Value::Null);
            request.reasoning = first_non_null(vec![
                input.get("reasoning").cloned().unwrap_or(Value::Null),
                input
                    .get("reasoning_effort")
                    .cloned()
                    .unwrap_or(Value::Null),
            ]);
            request.system.extend(
                decode_openai_blocks_checked(input.get("instructions").unwrap_or(&Value::Null))
                    .map_err(|error| anyhow::anyhow!("instructions: {error}"))?,
            );
            match input.get("input") {
                Some(Value::String(text)) => request.messages.push(BridgeMessage {
                    role: "user".into(),
                    blocks: vec![BridgeBlock::text(text.clone())],
                }),
                Some(Value::Array(items)) => {
                    for (i, raw) in items.iter().enumerate() {
                        let Some(item) = raw.as_object() else {
                            bail!("input[{i}] must be an object");
                        };
                        let item = Value::Object(item.clone());
                        match string_of(&item, "type").as_str() {
                            "reasoning" => {
                                for block in decode_responses_reasoning(&item) {
                                    append_bridge_block(
                                        &mut request.messages,
                                        "assistant",
                                        vec![block],
                                    );
                                }
                            }
                            "function_call" => append_bridge_block(
                                &mut request.messages,
                                "assistant",
                                vec![BridgeBlock {
                                    kind: "tool_call".into(),
                                    id: jsonutil::first_string(&[
                                        string_of(&item, "call_id"),
                                        string_of(&item, "id"),
                                    ]),
                                    name: string_of(&item, "name"),
                                    arguments_json: string_of(&item, "arguments"),
                                    ..Default::default()
                                }],
                            ),
                            "function_call_output" => append_bridge_block(
                                &mut request.messages,
                                "user",
                                vec![BridgeBlock {
                                    kind: "tool_result".into(),
                                    call_id: string_of(&item, "call_id"),
                                    result: ToolResult::Raw(
                                        item.as_object()
                                            .and_then(|map| map.get("output"))
                                            .cloned()
                                            .unwrap_or(Value::Null),
                                    ),
                                    ..Default::default()
                                }],
                            ),
                            "custom_tool_call" => append_bridge_block(
                                &mut request.messages,
                                "assistant",
                                vec![BridgeBlock {
                                    kind: "tool_call".into(),
                                    id: jsonutil::first_string(&[
                                        string_of(&item, "call_id"),
                                        string_of(&item, "id"),
                                    ]),
                                    name: string_of(&item, "name"),
                                    arguments_json: custom_tool_call_arguments(
                                        item.as_object()
                                            .and_then(|map| map.get("input"))
                                            .unwrap_or(&Value::Null),
                                    ),
                                    ..Default::default()
                                }],
                            ),
                            "custom_tool_call_output" => append_bridge_block(
                                &mut request.messages,
                                "user",
                                vec![BridgeBlock {
                                    kind: "tool_result".into(),
                                    call_id: string_of(&item, "call_id"),
                                    result: ToolResult::Raw(
                                        item.as_object()
                                            .and_then(|map| map.get("output"))
                                            .cloned()
                                            .unwrap_or(Value::Null),
                                    ),
                                    ..Default::default()
                                }],
                            ),
                            "message" | "" => {
                                let role = string_of(&item, "role");
                                let blocks = decode_openai_blocks_checked(
                                    item.as_object()
                                        .and_then(|map| map.get("content"))
                                        .unwrap_or(&Value::Null),
                                )
                                .map_err(|error| anyhow::anyhow!("input[{i}]: {error}"))?;
                                if role == "system" {
                                    request.system.extend(blocks);
                                } else if role == "developer" {
                                    request.developer.extend(blocks);
                                } else if role == "assistant" {
                                    append_bridge_block(&mut request.messages, &role, blocks);
                                } else if role == "user" {
                                    request.messages.push(BridgeMessage { role, blocks });
                                }
                            }
                            other => {
                                bail!("input[{i}] has unsupported Responses item type {other:?}")
                            }
                        }
                    }
                }
                _ => bail!("input must be a string or array"),
            }
            for (i, raw) in jsonutil::slice_at(input, &["tools"]).iter().enumerate() {
                let Some(tool) = raw.as_object() else {
                    bail!("tools[{i}] must be an object");
                };
                append_responses_tool(&Value::Object(tool.clone()), &mut request);
            }
            request.tool_choice =
                decode_responses_tool_choice(input.get("tool_choice").unwrap_or(&Value::Null));
            request.response_format = input
                .get("text")
                .and_then(Value::as_object)
                .and_then(|text| text.get("format"))
                .cloned()
                .unwrap_or(Value::Null);
            request.parallel_tool_calls = input
                .get("parallel_tool_calls")
                .cloned()
                .unwrap_or(Value::Null);
            request.prompt_cache_key = input
                .get("prompt_cache_key")
                .cloned()
                .unwrap_or(Value::Null);
            request.safety_identifier = input
                .get("safety_identifier")
                .cloned()
                .unwrap_or(Value::Null);
            request.service_tier = input.get("service_tier").cloned().unwrap_or(Value::Null);
            request.store = input.get("store").cloned().unwrap_or(Value::Null);
        }
        Protocol::Anthropic => {
            request.max_tokens = input.get("max_tokens").cloned().unwrap_or(Value::Null);
            request.stop = input.get("stop_sequences").cloned().unwrap_or(Value::Null);
            request.reasoning = anthropic_reasoning(&value);
            request.system =
                decode_anthropic_blocks_checked(input.get("system").unwrap_or(&Value::Null))
                    .map_err(|error| anyhow::anyhow!("system: {error}"))?;
            for (i, raw) in jsonutil::slice_at(input, &["messages"]).iter().enumerate() {
                let Some(message) = raw.as_object() else {
                    bail!("messages[{i}] must be an object");
                };
                let role = jsonutil::get_str(message, "role");
                if role == "system" {
                    request.system.extend(
                        decode_anthropic_blocks_checked(
                            message.get("content").unwrap_or(&Value::Null),
                        )
                        .map_err(|error| anyhow::anyhow!("messages[{i}]: {error}"))?,
                    );
                    continue;
                }
                if role == "developer" {
                    request.developer.extend(
                        decode_anthropic_blocks_checked(
                            message.get("content").unwrap_or(&Value::Null),
                        )
                        .map_err(|error| anyhow::anyhow!("messages[{i}]: {error}"))?,
                    );
                    continue;
                }
                if role != "user" && role != "assistant" {
                    bail!("messages[{i}] has unsupported role {role:?}");
                }
                let blocks =
                    decode_anthropic_blocks_checked(message.get("content").unwrap_or(&Value::Null))
                        .map_err(|error| anyhow::anyhow!("messages[{i}]: {error}"))?;
                request.messages.push(BridgeMessage { role, blocks });
            }
            for (i, raw) in jsonutil::slice_at(input, &["tools"]).iter().enumerate() {
                let Some(tool) = raw.as_object() else {
                    bail!("tools[{i}] must be an object");
                };
                request.tools.push(BridgeTool {
                    name: jsonutil::get_str(tool, "name"),
                    description: jsonutil::get_str(tool, "description"),
                    schema: tool.get("input_schema").cloned().unwrap_or(Value::Null),
                    strict: false,
                });
            }
            request.tool_choice =
                decode_anthropic_tool_choice(input.get("tool_choice").unwrap_or(&Value::Null));
        }
        Protocol::SystemOne => bail!("systemone requests cannot be bridged"),
    }
    if reasoning_disabled(&request.reasoning) {
        request.reasoning = Value::String("none".into());
    }
    for (i, message) in request.messages.iter_mut().enumerate() {
        for (j, block) in message.blocks.iter_mut().enumerate() {
            if block.kind != "tool_result" || protocol == Protocol::Chat {
                continue;
            }
            let result = decode_tool_images(protocol, &block.result.raw())
                .map_err(|error| anyhow::anyhow!("messages[{i}].tool_result[{j}]: {error}"))?;
            if result.blocks().is_some() && block.call_id.is_empty() {
                bail!("messages[{i}]: tool image result requires a call ID");
            }
            block.result = result;
        }
    }
    Ok(request)
}

fn append_responses_tool(tool: &Value, request: &mut BridgeRequest) {
    match string_of(tool, "type").as_str() {
        "function" => {
            request.tools.push(BridgeTool {
                name: string_of(tool, "name"),
                description: string_of(tool, "description"),
                schema: tool
                    .as_object()
                    .and_then(|map| map.get("parameters"))
                    .cloned()
                    .unwrap_or(Value::Null),
                strict: tool
                    .as_object()
                    .and_then(|map| map.get("strict"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        "custom" => {
            let name = string_of(tool, "name");
            request.tools.push(BridgeTool {
                name: name.clone(),
                description: string_of(tool, "description"),
                schema: custom_tool_schema(&name),
                strict: false,
            });
        }
        _ => {}
    }
}

fn custom_tool_schema(name: &str) -> Value {
    let description = format!("The complete freeform input for {name}.");
    jsonutil::parse_json_or_string(&format!(
        "{{\"type\":\"object\",\"properties\":{{\"input\":{{\"type\":\"string\",\"description\":{}}}}},\"required\":[\"input\"],\"additionalProperties\":false}}",
        serde_json::to_string(&description).unwrap_or_else(|_| "\"\"".into())
    ))
}

fn anthropic_reasoning(input: &Value) -> Value {
    if reasoning_disabled(input.get("thinking").unwrap_or(&Value::Null)) {
        return Value::String("none".into());
    }
    let stated = first_non_null(vec![
        string_at(input, &["output_config", "effort"]).into(),
        input.get("effort").cloned().unwrap_or(Value::Null),
    ]);
    if !stated.is_null()
        && stated
            .as_str()
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
    {
        if reasoning_disabled(&stated) {
            return Value::String("none".into());
        }
        if let Some(thinking) = input.get("thinking").and_then(Value::as_object) {
            let mut merged = thinking.clone();
            merged.insert("effort".into(), stated);
            return Value::Object(merged);
        }
        return stated;
    }
    input.get("thinking").cloned().unwrap_or(Value::Null)
}

pub fn encode_bridge_request(protocol: Protocol, request: &BridgeRequest) -> Result<JMap> {
    validate_bridge_request(protocol, request)?;
    match protocol {
        Protocol::Chat => encode_chat_request(request),
        Protocol::Responses => Ok(encode_responses_request(request)),
        Protocol::Anthropic => Ok(encode_anthropic_request(request)),
        Protocol::SystemOne => bail!("unsupported output protocol systemone"),
    }
}

fn validate_bridge_request(protocol: Protocol, request: &BridgeRequest) -> Result<()> {
    if protocol == Protocol::Responses {
        for block in &request.system {
            if block.kind == "file" {
                bail!("file content is not valid inside Responses instructions; send it as a message input item");
            }
        }
    }
    let mut blocks: Vec<&BridgeBlock> = Vec::new();
    blocks.extend(request.system.iter());
    blocks.extend(request.developer.iter());
    for message in &request.messages {
        blocks.extend(message.blocks.iter());
    }
    for block in blocks {
        if block.kind == "file"
            && protocol == Protocol::Anthropic
            && !block.file_id.is_empty()
            && block.data.is_empty()
            && block.url.is_empty()
        {
            bail!(
                "file {:?} cannot be represented by Anthropic Messages without file data or a URL",
                block.file_id
            );
        }
    }
    Ok(())
}

fn encode_chat_request(request: &BridgeRequest) -> Result<JMap> {
    let mut output = JMap::new();
    output.insert("model".into(), Value::String(request.model.clone()));
    output.insert("stream".into(), Value::Bool(request.stream));
    jsonutil::put(&mut output, "temperature", request.temperature.clone());
    jsonutil::put(&mut output, "top_p", request.top_p.clone());
    jsonutil::put(&mut output, "max_tokens", request.max_tokens.clone());
    jsonutil::put(&mut output, "stop", request.stop.clone());
    let effort = reasoning_effort(&request.reasoning);
    if !effort.is_null() {
        output.insert(
            "reasoning_effort".into(),
            if effort == Value::String("none".into()) {
                Value::String("none".into())
            } else {
                effort
            },
        );
    }
    jsonutil::put(
        &mut output,
        "response_format",
        chat_response_format(&request.response_format),
    );
    jsonutil::put(
        &mut output,
        "parallel_tool_calls",
        request.parallel_tool_calls.clone(),
    );
    jsonutil::put(
        &mut output,
        "frequency_penalty",
        request.frequency_penalty.clone(),
    );
    jsonutil::put(
        &mut output,
        "presence_penalty",
        request.presence_penalty.clone(),
    );
    jsonutil::put(&mut output, "seed", request.seed.clone());
    jsonutil::put(
        &mut output,
        "prompt_cache_key",
        request.prompt_cache_key.clone(),
    );
    jsonutil::put(
        &mut output,
        "safety_identifier",
        request.safety_identifier.clone(),
    );
    jsonutil::put(&mut output, "service_tier", request.service_tier.clone());
    jsonutil::put(&mut output, "store", request.store.clone());
    if request.stream {
        output.insert(
            "stream_options".into(),
            jsonutil::parse_json_or_string(r#"{"include_usage":true}"#),
        );
    }

    let mut messages: Vec<Value> = Vec::new();
    if !request.system.is_empty() {
        messages.push(jsonutil::parse_json_or_string(&format!(
            "{{\"role\":\"system\",\"content\":{}}}",
            serde_json::to_string(&encode_chat_blocks(&request.system))
                .unwrap_or_else(|_| "\"\"".into())
        )));
    }
    if !request.developer.is_empty() {
        messages.push(jsonutil::parse_json_or_string(&format!(
            "{{\"role\":\"developer\",\"content\":{}}}",
            serde_json::to_string(&encode_chat_blocks(&request.developer))
                .unwrap_or_else(|_| "\"\"".into())
        )));
    }

    let mut pending: BTreeMap<String, bool> = BTreeMap::new();
    let mut pending_results: BTreeMap<String, BridgeBlock> = BTreeMap::new();
    let mut pending_order: Vec<String> = Vec::new();
    let mut deferred: Vec<Vec<BridgeBlock>> = Vec::new();
    let mut budget_carried = false;

    for (i, message) in request.messages.iter().enumerate() {
        let mut content: Vec<BridgeBlock> = Vec::new();
        let mut reasoning: Vec<BridgeBlock> = Vec::new();
        let mut calls: Vec<BridgeBlock> = Vec::new();
        let mut results: Vec<BridgeBlock> = Vec::new();
        for block in &message.blocks {
            match block.kind.as_str() {
                "reasoning" => reasoning.push(block.clone()),
                "tool_call" => calls.push(block.clone()),
                "tool_result" => results.push(block.clone()),
                _ => content.push(block.clone()),
            }
        }
        if message.role == "assistant" {
            if !pending.is_empty() {
                bail!(
                    "messages[{i}]: assistant message appears before tool results for {}",
                    missing_tool_ids(&pending_order, &pending).join(", ")
                );
            }
            if !results.is_empty() {
                bail!("messages[{i}]: assistant message contains tool results");
            }
            let mut encoded = JMap::new();
            encoded.insert("role".into(), Value::String("assistant".into()));
            encoded.insert("content".into(), Value::String(String::new()));
            carry_budget(request, &mut encoded, &mut budget_carried);
            if let Some(text) = crate::protocol::content::bridge_reasoning_text(&reasoning) {
                encoded.insert("reasoning_content".into(), Value::String(text));
            }
            if !content.is_empty() {
                encoded.insert("content".into(), encode_chat_blocks(&content));
            }
            if !calls.is_empty() {
                let mut tool_calls = Vec::with_capacity(calls.len());
                for call in &calls {
                    if call.id.is_empty() || call.name.is_empty() {
                        bail!("messages[{i}]: tool call must contain id and name");
                    }
                    if pending.contains_key(&call.id) {
                        bail!("messages[{i}]: duplicate tool call id {:?}", call.id);
                    }
                    pending.insert(call.id.clone(), true);
                    pending_order.push(call.id.clone());
                    tool_calls.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"id\":{},\"type\":\"function\",\"function\":{{\"name\":{},\"arguments\":{}}}}}",
                        serde_json::to_string(&call.id).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&call.name).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&bridge_arguments_json(call)).unwrap_or_else(|_| "\"\"".into())
                    )));
                }
                encoded.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            if !content.is_empty() || !reasoning.is_empty() || !calls.is_empty() {
                messages.push(Value::Object(encoded));
                budget_carried = true;
            }
            continue;
        }

        if !calls.is_empty() {
            bail!("messages[{i}]: user message contains tool calls");
        }
        for result in &results {
            if pending_results.contains_key(&result.call_id) {
                bail!("messages[{i}]: duplicate tool result {:?}", result.call_id);
            }
            if !pending.contains_key(&result.call_id) {
                bail!(
                    "messages[{i}]: tool result {:?} has no pending tool call",
                    result.call_id
                );
            }
            pending_results.insert(result.call_id.clone(), result.clone());
            pending.remove(&result.call_id);
        }
        if !content.is_empty() {
            if !pending_order.is_empty() || !deferred.is_empty() {
                deferred.push(content);
            } else {
                messages.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"role\":\"user\",\"content\":{}}}",
                    serde_json::to_string(&encode_chat_blocks(&content))
                        .unwrap_or_else(|_| "\"\"".into())
                )));
            }
        }
        if pending.is_empty() && !pending_order.is_empty() {
            let mut attachments: Vec<Value> = Vec::new();
            for id in &pending_order {
                let result = pending_results.get(id).cloned().unwrap_or_default();
                let (text, images) = chat_tool_images(&result);
                if !images.is_empty() {
                    attachments.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"role\":\"user\",\"content\":{}}}",
                        serde_json::to_string(&encode_chat_blocks(&images))
                            .unwrap_or_else(|_| "\"\"".into())
                    )));
                }
                messages.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"role\":\"tool\",\"tool_call_id\":{},\"content\":{}}}",
                    serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())
                )));
            }
            messages.extend(attachments);
            for blocks in deferred.drain(..) {
                if !blocks.is_empty() {
                    messages.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"role\":\"user\",\"content\":{}}}",
                        serde_json::to_string(&encode_chat_blocks(&blocks))
                            .unwrap_or_else(|_| "\"\"".into())
                    )));
                }
            }
            pending_order.clear();
            pending_results.clear();
        }
    }
    if !pending.is_empty() {
        bail!(
            "tool calls are missing results for {}",
            missing_tool_ids(&pending_order, &pending).join(", ")
        );
    }
    for blocks in deferred.drain(..) {
        if !blocks.is_empty() {
            messages.push(jsonutil::parse_json_or_string(&format!(
                "{{\"role\":\"user\",\"content\":{}}}",
                serde_json::to_string(&encode_chat_blocks(&blocks))
                    .unwrap_or_else(|_| "\"\"".into())
            )));
        }
    }
    if !budget_carried {
        if let Some(budget) = {
            let budget = reasoning_budget(&request.reasoning);
            (budget > 0).then_some(budget)
        } {
            let mut encoded = JMap::new();
            encoded.insert("role".into(), Value::String("assistant".into()));
            encoded.insert("content".into(), Value::String(String::new()));
            encoded.insert("reasoning_budget_tokens".into(), Value::from(budget));
            messages.push(Value::Object(encoded));
        }
    }
    output.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let mut tools = Vec::with_capacity(request.tools.len());
        for tool in &request.tools {
            let mut function = JMap::new();
            function.insert("name".into(), Value::String(tool.name.clone()));
            function.insert(
                "description".into(),
                Value::String(tool.description.clone()),
            );
            function.insert(
                "parameters".into(),
                crate::protocol::bridge::schema_or_default(&tool.schema),
            );
            if tool.strict {
                function.insert("strict".into(), Value::Bool(true));
            }
            tools.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"function\",\"function\":{}}}",
                serde_json::to_string(&function).unwrap_or_else(|_| "{}".into())
            )));
        }
        output.insert("tools".into(), Value::Array(tools));
        let choice = encode_chat_tool_choice(&request.tool_choice);
        if !choice.is_null() {
            output.insert("tool_choice".into(), choice);
        }
    }
    Ok(output)
}

fn carry_budget(request: &BridgeRequest, encoded: &mut JMap, budget_carried: &mut bool) {
    if *budget_carried {
        return;
    }
    let budget = reasoning_budget(&request.reasoning);
    if budget > 0 {
        encoded.insert("reasoning_budget_tokens".into(), Value::from(budget));
        *budget_carried = true;
    }
}

fn missing_tool_ids(order: &[String], pending: &BTreeMap<String, bool>) -> Vec<String> {
    let mut missing: Vec<String> = order
        .iter()
        .filter(|id| pending.get(*id).copied().unwrap_or(false))
        .cloned()
        .collect();
    if missing.len() != pending.len() {
        for id in pending.keys() {
            if !missing.contains(id) {
                missing.push(id.clone());
            }
        }
    }
    missing.sort();
    missing
}

fn encode_responses_request(request: &BridgeRequest) -> JMap {
    let mut output = JMap::new();
    output.insert("model".into(), Value::String(request.model.clone()));
    output.insert("stream".into(), Value::Bool(request.stream));
    jsonutil::put(&mut output, "temperature", request.temperature.clone());
    jsonutil::put(&mut output, "top_p", request.top_p.clone());
    jsonutil::put(
        &mut output,
        "max_output_tokens",
        floor_responses_max_tokens(request.max_tokens.clone()),
    );
    jsonutil::put(&mut output, "stop", request.stop.clone());
    jsonutil::put(&mut output, "metadata", request.metadata.clone());
    if !request.system.is_empty() {
        output.insert(
            "instructions".into(),
            Value::String(bridge_blocks_text(&request.system)),
        );
    }
    if !request.reasoning.is_null() {
        let reasoning = responses_reasoning(&request.reasoning);
        if !reasoning.is_null() {
            output.insert("reasoning".into(), reasoning);
        }
    }
    let format = responses_text_format(&request.response_format);
    if !format.is_null() {
        output.insert(
            "text".into(),
            jsonutil::parse_json_or_string(&format!(
                "{{\"format\":{}}}",
                serde_json::to_string(&format).unwrap_or_else(|_| "null".into())
            )),
        );
    }
    jsonutil::put(
        &mut output,
        "parallel_tool_calls",
        request.parallel_tool_calls.clone(),
    );
    jsonutil::put(
        &mut output,
        "prompt_cache_key",
        request.prompt_cache_key.clone(),
    );
    jsonutil::put(
        &mut output,
        "safety_identifier",
        request.safety_identifier.clone(),
    );
    jsonutil::put(&mut output, "service_tier", request.service_tier.clone());
    jsonutil::put(&mut output, "store", request.store.clone());

    let mut items: Vec<Value> = Vec::new();
    if !request.developer.is_empty() {
        items.push(jsonutil::parse_json_or_string(&format!(
            "{{\"type\":\"message\",\"role\":\"developer\",\"content\":[{{\"type\":\"input_text\",\"text\":{}}}]}}",
            serde_json::to_string(&bridge_blocks_text(&request.developer)).unwrap_or_else(|_| "\"\"".into())
        )));
    }
    for message in &request.messages {
        let mut content: Vec<Value> = Vec::new();
        let role = if message.role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        for block in &message.blocks {
            match block.kind.as_str() {
                "reasoning" => {
                    if !content.is_empty() {
                        items.push(jsonutil::parse_json_or_string(&format!(
                            "{{\"type\":\"message\",\"role\":{},\"content\":{}}}",
                            serde_json::to_string(role).unwrap_or_else(|_| "\"user\"".into()),
                            serde_json::to_string(&Value::Array(std::mem::take(&mut content)))
                                .unwrap_or_else(|_| "[]".into())
                        )));
                    }
                    if let Some(item) = encode_responses_reasoning_input(block) {
                        items.push(item);
                    }
                }
                "text" => {
                    let kind = if role == "assistant" {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    content.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":{},\"text\":{}}}",
                        serde_json::to_string(kind).unwrap_or_else(|_| "\"input_text\"".into()),
                        serde_json::to_string(&block.text).unwrap_or_else(|_| "\"\"".into())
                    )));
                }
                "image" => {
                    let mut url = block.url.clone();
                    if url.is_empty() && !block.data.is_empty() {
                        url = format!("data:{};base64,{}", block.media_type, block.data);
                    }
                    content.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"input_image\",\"image_url\":{}}}",
                        serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".into())
                    )));
                }
                "file" => {
                    let mut item = JMap::new();
                    item.insert("type".into(), Value::String("input_file".into()));
                    jsonutil::put(&mut item, "file_id", Value::String(block.file_id.clone()));
                    jsonutil::put(&mut item, "file_data", Value::String(block.data.clone()));
                    jsonutil::put(&mut item, "filename", Value::String(block.filename.clone()));
                    content.push(Value::Object(item));
                }
                "tool_call" => {
                    if !content.is_empty() {
                        items.push(jsonutil::parse_json_or_string(&format!(
                            "{{\"type\":\"message\",\"role\":{},\"content\":{}}}",
                            serde_json::to_string(role).unwrap_or_else(|_| "\"user\"".into()),
                            serde_json::to_string(&Value::Array(std::mem::take(&mut content)))
                                .unwrap_or_else(|_| "[]".into())
                        )));
                    }
                    items.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"function_call\",\"call_id\":{},\"name\":{},\"arguments\":{}}}",
                        serde_json::to_string(&block.id).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&block.name).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&bridge_arguments_json(block)).unwrap_or_else(|_| "\"{}\"".into())
                    )));
                }
                "tool_result" => {
                    if !content.is_empty() {
                        items.push(jsonutil::parse_json_or_string(&format!(
                            "{{\"type\":\"message\",\"role\":{},\"content\":{}}}",
                            serde_json::to_string(role).unwrap_or_else(|_| "\"user\"".into()),
                            serde_json::to_string(&Value::Array(std::mem::take(&mut content)))
                                .unwrap_or_else(|_| "[]".into())
                        )));
                    }
                    items.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"function_call_output\",\"call_id\":{},\"output\":{}}}",
                        serde_json::to_string(&block.call_id).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&responses_tool_content(&block.result))
                            .unwrap_or_else(|_| "\"\"".into())
                    )));
                }
                _ => {}
            }
        }
        if !content.is_empty() {
            items.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"message\",\"role\":{},\"content\":{}}}",
                serde_json::to_string(role).unwrap_or_else(|_| "\"user\"".into()),
                serde_json::to_string(&Value::Array(content)).unwrap_or_else(|_| "[]".into())
            )));
        }
    }
    output.insert("input".into(), Value::Array(items));
    if !request.tools.is_empty() {
        let mut tools = Vec::with_capacity(request.tools.len());
        for tool in &request.tools {
            tools.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"function\",\"name\":{},\"description\":{},\"parameters\":{},\"strict\":{}}}",
                serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&tool.description).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&crate::protocol::bridge::schema_or_default(&tool.schema)).unwrap_or_else(|_| "null".into()),
                if tool.strict { "true" } else { "false" }
            )));
        }
        output.insert("tools".into(), Value::Array(tools));
        let choice = encode_responses_tool_choice(&request.tool_choice);
        if !choice.is_null() {
            output.insert("tool_choice".into(), choice);
        }
    }
    output
}

fn responses_reasoning(value: &Value) -> Value {
    if let Some(_object) = value.as_object() {
        if reasoning_disabled(value) {
            return jsonutil::parse_json_or_string(r#"{"effort":"none"}"#);
        }
        let effort = reasoning_effort(value);
        if !effort.is_null() {
            return match effort {
                Value::String(text) => jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())
                )),
                other => other,
            };
        }
        return value.clone();
    }
    match value {
        Value::String(text) => jsonutil::parse_json_or_string(&format!(
            "{{\"effort\":{}}}",
            serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
        )),
        _ => value.clone(),
    }
}

fn encode_anthropic_request(request: &BridgeRequest) -> JMap {
    let mut output = JMap::new();
    output.insert("model".into(), Value::String(request.model.clone()));
    output.insert("stream".into(), Value::Bool(request.stream));
    jsonutil::put(&mut output, "temperature", request.temperature.clone());
    jsonutil::put(&mut output, "top_p", request.top_p.clone());
    jsonutil::put(&mut output, "stop_sequences", request.stop.clone());
    if request.max_tokens.is_null() {
        output.insert("max_tokens".into(), Value::from(4096));
    } else {
        output.insert("max_tokens".into(), request.max_tokens.clone());
    }
    let (thinking, output_config) = anthropic_thinking(&request.reasoning);
    if !thinking.is_null() {
        output.insert("thinking".into(), thinking);
        if !output_config.is_null() {
            output.insert("output_config".into(), output_config);
        }
    }
    if !request.system.is_empty() || !request.developer.is_empty() {
        let mut instructions = request.system.clone();
        instructions.extend(request.developer.clone());
        output.insert(
            "system".into(),
            Value::Array(encode_anthropic_blocks(&instructions)),
        );
    }
    let mut messages: Vec<Value> = Vec::new();
    for message in &request.messages {
        let content = encode_anthropic_blocks(&message.blocks);
        if content.is_empty() {
            continue;
        }
        let role = if message.role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if let Some(last) = messages.last_mut() {
            if last
                .as_object()
                .and_then(|map| map.get("role"))
                .and_then(Value::as_str)
                == Some(role)
            {
                if let Some(object) = last.as_object_mut() {
                    let existing = object
                        .get("content")
                        .cloned()
                        .map(|value| as_slice(&value))
                        .unwrap_or_default();
                    let mut merged = existing;
                    merged.extend(content);
                    object.insert("content".into(), Value::Array(merged));
                }
                continue;
            }
        }
        messages.push(jsonutil::parse_json_or_string(&format!(
            "{{\"role\":{},\"content\":{}}}",
            serde_json::to_string(role).unwrap_or_else(|_| "\"user\"".into()),
            serde_json::to_string(&Value::Array(content)).unwrap_or_else(|_| "[]".into())
        )));
    }
    output.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() && request.tool_choice.mode != "none" {
        let mut tools = Vec::with_capacity(request.tools.len());
        for tool in &request.tools {
            tools.push(jsonutil::parse_json_or_string(&format!(
                "{{\"name\":{},\"description\":{},\"input_schema\":{}}}",
                serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&tool.description).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&crate::protocol::bridge::schema_or_default(&tool.schema))
                    .unwrap_or_else(|_| "null".into())
            )));
        }
        output.insert("tools".into(), Value::Array(tools));
        let choice = encode_anthropic_tool_choice(&request.tool_choice);
        if !choice.is_null() {
            output.insert("tool_choice".into(), choice);
        }
    }
    output
}

pub fn floor_responses_max_tokens(value: Value) -> Value {
    if let Some(number) = value.as_f64() {
        if number > 0.0 && number < MIN_RESPONSES_MAX_OUTPUT_TOKENS as f64 {
            return Value::from(MIN_RESPONSES_MAX_OUTPUT_TOKENS);
        }
    }
    value
}

/// Decodes a Responses or Anthropic tool result that carries images into
/// bridge blocks.
pub fn decode_tool_images(from: Protocol, value: &Value) -> Result<ToolResult> {
    let Value::Array(parts) = value else {
        return Ok(ToolResult::Raw(value.clone()));
    };
    let (image_type, text_type) = if from == Protocol::Anthropic {
        ("image", "text")
    } else {
        ("input_image", "input_text")
    };
    let has_image = parts.iter().any(|raw| string_of(raw, "type") == image_type);
    if !has_image {
        return Ok(ToolResult::Raw(value.clone()));
    }
    for (index, raw) in parts.iter().enumerate() {
        let Some(_part) = raw.as_object() else {
            bail!("content[{index}] must be an object");
        };
        match string_of(raw, "type").as_str() {
            kind if kind == text_type => {
                if raw
                    .as_object()
                    .and_then(|map| map.get("text"))
                    .and_then(Value::as_str)
                    .is_none()
                {
                    bail!("content[{index}] requires text");
                }
            }
            kind if kind == image_type => {
                if from == Protocol::Anthropic {
                    let source = raw
                        .as_object()
                        .and_then(|map| map.get("source"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let valid = match string_of(&source, "type").as_str() {
                        "url" => {
                            !string_of(&source, "url").is_empty()
                                && source.as_object().and_then(|map| map.get("data")).is_none()
                                && source
                                    .as_object()
                                    .and_then(|map| map.get("file_id"))
                                    .is_none()
                        }
                        "base64" => {
                            !string_of(&source, "data").is_empty()
                                && string_of(&source, "media_type").starts_with("image/")
                                && source.as_object().and_then(|map| map.get("url")).is_none()
                                && source
                                    .as_object()
                                    .and_then(|map| map.get("file_id"))
                                    .is_none()
                        }
                        _ => false,
                    };
                    if !valid {
                        bail!("content[{index}] has an unsupported or conflicting image source");
                    }
                } else if string_of(raw, "image_url").is_empty()
                    || raw.as_object().and_then(|map| map.get("file_id")).is_some()
                {
                    bail!("content[{index}] requires an image URL without a file reference");
                }
            }
            _ => bail!("content[{index}] contains an unsupported block alongside tool images"),
        }
    }
    if from == Protocol::Anthropic {
        return Ok(ToolResult::Blocks(decode_anthropic_blocks_checked(value)?));
    }
    let mut blocks = decode_openai_blocks_checked(value)?;
    for (index, block) in blocks.iter_mut().enumerate() {
        if block.kind != "image" || !block.url.starts_with("data:") {
            continue;
        }
        let payload = block.url.trim_start_matches("data:").to_string();
        let Some((header, data)) = payload.split_once(',') else {
            bail!("content[{index}] has an invalid image data URI");
        };
        let Some(media) = header.strip_suffix(";base64") else {
            bail!("content[{index}] has an invalid image data URI");
        };
        if !media.starts_with("image/") || data.is_empty() {
            bail!("content[{index}] has an invalid image data URI");
        }
        block.url.clear();
        block.media_type = media.to_string();
        block.data = data.to_string();
    }
    Ok(ToolResult::Blocks(blocks))
}

/// Splits a parsed tool result into Chat tool-message text and image parts.
pub fn chat_tool_images(result: &BridgeBlock) -> (String, Vec<BridgeBlock>) {
    let Some(parts) = result.result.blocks() else {
        return (
            crate::protocol::content::bridge_tool_result_content(&result.result.raw()),
            Vec::new(),
        );
    };
    let mut text = String::new();
    let mut images = Vec::new();
    let mut n = 0;
    for part in parts {
        if part.kind == "text" {
            text.push_str(&part.text);
            continue;
        }
        n += 1;
        let marker = format!(
            "[tool_image call_id={} index={n}]",
            serde_json::to_string(&result.call_id).unwrap_or_else(|_| "\"\"".into())
        );
        text.push('\n');
        text.push_str(&marker);
        text.push('\n');
        images.push(BridgeBlock::text(marker));
        images.push(part.clone());
    }
    (text, images)
}

/// Renders a parsed tool result as Responses output content.
pub fn responses_tool_content(result: &ToolResult) -> Value {
    let Some(parts) = result.blocks() else {
        return Value::String(crate::protocol::content::bridge_tool_result_content(
            &result.raw(),
        ));
    };
    let mut content = Vec::with_capacity(parts.len());
    for part in parts {
        if part.kind == "text" {
            content.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"input_text\",\"text\":{}}}",
                serde_json::to_string(&part.text).unwrap_or_else(|_| "\"\"".into())
            )));
        } else {
            let mut url = part.url.clone();
            if url.is_empty() {
                url = format!("data:{};base64,{}", part.media_type, part.data);
            }
            content.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"input_image\",\"image_url\":{}}}",
                serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".into())
            )));
        }
    }
    Value::Array(content)
}

pub fn normalize_chat_empty_content(input: &mut JMap) -> bool {
    let Some(Value::Array(messages)) = input.get_mut("messages") else {
        return false;
    };
    let mut changed = false;
    for raw in messages {
        let Some(message) = raw.as_object_mut() else {
            continue;
        };
        match message.get("content") {
            Some(Value::Null) | None => {
                message.insert("content".into(), Value::String(String::new()));
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

pub fn normalize_tool_reasoning_history(
    protocol: Protocol,
    model: &str,
    upstream_url: &str,
    input: &mut JMap,
) -> bool {
    let vendor =
        is_reasoning_vendor_identifier(model) || is_reasoning_vendor_identifier(upstream_url);
    let widened = vendor || request_enables_reasoning(input);
    match protocol {
        Protocol::Chat => {
            if !widened {
                return false;
            }
            normalize_chat_tool_reasoning_history(input)
        }
        Protocol::Anthropic => {
            if !vendor {
                return false;
            }
            normalize_anthropic_tool_thinking_history(input)
        }
        _ => false,
    }
}

pub fn is_reasoning_vendor_identifier(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    crate::protocol::bridge::REASONING_VENDOR_HINTS
        .iter()
        .any(|hint| value.contains(hint))
}

pub fn request_enables_reasoning(input: &JMap) -> bool {
    for key in ["reasoning_effort", "reasoning", "thinking", "effort"] {
        let Some(value) = input.get(key) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        match value {
            Value::String(text) => {
                let mode = text.trim().to_ascii_lowercase();
                if !mode.is_empty() && mode != "none" && mode != "disabled" {
                    return true;
                }
            }
            Value::Bool(flag) => {
                if *flag {
                    return true;
                }
            }
            Value::Object(_) => {
                let mode =
                    jsonutil::first_string(&[string_of(value, "type"), string_of(value, "effort")])
                        .trim()
                        .to_ascii_lowercase();
                if mode == "none" || mode == "disabled" {
                    continue;
                }
                return true;
            }
            _ => return true,
        }
    }
    false
}

fn normalize_chat_tool_reasoning_history(input: &mut JMap) -> bool {
    let Some(Value::Array(messages)) = input.get_mut("messages") else {
        return false;
    };
    let mut changed = false;
    for raw in messages {
        let Some(message) = raw.as_object_mut() else {
            continue;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant")
            || !message
                .get("tool_calls")
                .map(|value| !as_slice(value).is_empty())
                .unwrap_or(false)
        {
            continue;
        }
        let has_reasoning = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false);
        if has_reasoning {
            continue;
        }
        let mut reasoning = message
            .get("reasoning")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if reasoning.trim().is_empty() {
            reasoning = TOOL_REASONING_PLACEHOLDER.to_string();
        }
        message.insert("reasoning_content".into(), Value::String(reasoning));
        changed = true;
    }
    changed
}

fn normalize_anthropic_tool_thinking_history(input: &mut JMap) -> bool {
    let Some(Value::Array(messages)) = input.get_mut("messages") else {
        return false;
    };
    let mut changed = false;
    for raw in messages {
        let Some(message) = raw.as_object_mut() else {
            continue;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(Value::Array(content)) = message.get_mut("content") else {
            continue;
        };
        if !anthropic_content_has_type(content, "tool_use") {
            continue;
        }
        let mut has_thinking = false;
        for raw_block in content.iter_mut() {
            let Some(block) = raw_block.as_object_mut() else {
                continue;
            };
            match block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "thinking" => {
                    has_thinking = true;
                    if block.remove("signature").is_some() {
                        changed = true;
                    }
                    if block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map(|text| text.trim().is_empty())
                        .unwrap_or(true)
                    {
                        block.insert(
                            "thinking".into(),
                            Value::String(TOOL_REASONING_PLACEHOLDER.into()),
                        );
                        changed = true;
                    }
                }
                "redacted_thinking" => {
                    has_thinking = true;
                    *raw_block = jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"thinking\",\"thinking\":{}}}",
                        serde_json::to_string(
                            crate::protocol::bridge::ANTHROPIC_REDACTED_THINKING_PLACEHOLDER
                        )
                        .unwrap_or_else(|_| "\"\"".into())
                    ));
                    changed = true;
                }
                _ => {}
            }
        }
        if !has_thinking {
            content.insert(
                0,
                jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"thinking\",\"thinking\":{}}}",
                    serde_json::to_string(TOOL_REASONING_PLACEHOLDER)
                        .unwrap_or_else(|_| "\"\"".into())
                )),
            );
            changed = true;
        }
    }
    changed
}

fn anthropic_content_has_type(content: &[Value], kind: &str) -> bool {
    content.iter().any(|block| string_of(block, "type") == kind)
}

/// Applies an operator-forced reasoning level to a prepared upstream body.
pub fn forced_effort(protocol: Protocol, body: &mut JMap, effort: &str) {
    let effort = effort.trim().to_ascii_lowercase();
    if request_disables_reasoning(protocol, body) || !valid_forced_effort(&effort) {
        return;
    }
    let disable = effort == "none";
    match protocol {
        Protocol::Chat => {
            if client_effort_explicit(protocol, body) {
                return;
            }
            if disable {
                body.remove("reasoning_effort");
                return;
            }
            body.insert("reasoning_effort".into(), Value::String(effort));
        }
        Protocol::Anthropic => {
            if client_effort_explicit(protocol, body) {
                return;
            }
            if disable {
                body.remove("thinking");
                body.remove("output_config");
                return;
            }
            if let Some(output) = body.get_mut("output_config").and_then(Value::as_object_mut) {
                output.insert("effort".into(), Value::String(effort.clone()));
            } else {
                body.insert(
                    "output_config".into(),
                    jsonutil::parse_json_or_string(&format!(
                        "{{\"effort\":{}}}",
                        serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
                    )),
                );
            }
            let budget = budget_for_effort(&Value::String(effort.clone()));
            let thinking = body
                .entry("thinking".to_string())
                .or_insert_with(|| Value::Object(JMap::new()));
            if let Some(object) = thinking.as_object_mut() {
                object.insert("type".into(), Value::String("enabled".into()));
                object.insert("budget_tokens".into(), Value::from(budget));
            }
            let current = jsonutil::get_int(body, "max_tokens");
            if current > 0 && current <= budget {
                body.insert("max_tokens".into(), Value::from(budget + 4096));
            }
        }
        Protocol::Responses => {
            if client_effort_explicit(protocol, body) {
                return;
            }
            if disable {
                body.remove("reasoning");
                return;
            }
            let reasoning = body
                .entry("reasoning".to_string())
                .or_insert_with(|| Value::Object(JMap::new()));
            if let Some(object) = reasoning.as_object_mut() {
                object.insert("effort".into(), Value::String(effort));
            }
        }
        Protocol::SystemOne => {}
    }
}

fn request_disables_reasoning(protocol: Protocol, body: &JMap) -> bool {
    match protocol {
        Protocol::Chat => {
            reasoning_disabled(body.get("reasoning_effort").unwrap_or(&Value::Null))
                || reasoning_disabled(body.get("reasoning").unwrap_or(&Value::Null))
                || reasoning_disabled(body.get("thinking").unwrap_or(&Value::Null))
        }
        Protocol::Responses => {
            reasoning_disabled(
                &string_at(&Value::Object(body.clone()), &["reasoning", "effort"]).into(),
            ) || reasoning_disabled(body.get("reasoning_effort").unwrap_or(&Value::Null))
        }
        Protocol::Anthropic => {
            reasoning_disabled(body.get("thinking").unwrap_or(&Value::Null))
                || reasoning_disabled(
                    &string_at(&Value::Object(body.clone()), &["output_config", "effort"]).into(),
                )
                || reasoning_disabled(body.get("effort").unwrap_or(&Value::Null))
        }
        Protocol::SystemOne => false,
    }
}

fn client_effort_explicit(protocol: Protocol, body: &JMap) -> bool {
    match protocol {
        Protocol::Chat => body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
        Protocol::Anthropic => {
            body.get("output_config")
                .and_then(Value::as_object)
                .and_then(|output| output.get("effort"))
                .and_then(Value::as_str)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
                || body
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
        }
        Protocol::Responses => body
            .get("reasoning")
            .and_then(Value::as_object)
            .and_then(|reasoning| reasoning.get("effort"))
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
        Protocol::SystemOne => false,
    }
}

fn valid_forced_effort(effort: &str) -> bool {
    matches!(
        effort,
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "none"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prepare_request_bridges_custom_tool_as_string_function() {
        let input = json!({
            "model": "m",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hi"}]
            }],
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "patch",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: x"
                }
            }],
            "tool_choice": {"type": "custom", "name": "apply_patch"}
        });
        let request = input.as_object().expect("object");
        let result = prepare_request(
            Protocol::Responses,
            Protocol::Chat,
            request,
            "https://opencode.ai/zen",
        );
        let out = result.expect("prepare");
        let tools = out.get("tools").and_then(Value::as_array).expect("tools");
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.get("type").and_then(Value::as_str), Some("function"));
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .expect("function");
        assert_eq!(
            function.get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        let parameters = function
            .get("parameters")
            .and_then(Value::as_object)
            .expect("parameters");
        let properties = parameters
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties");
        let input_property = properties.get("input").expect("input property");
        assert_eq!(
            input_property.get("type").and_then(Value::as_str),
            Some("string")
        );
        let required = parameters
            .get("required")
            .and_then(Value::as_array)
            .expect("required");
        assert!(required.iter().any(|value| value.as_str() == Some("input")));
        let choice = out.get("tool_choice").expect("tool_choice");
        assert_eq!(choice.get("type").and_then(Value::as_str), Some("function"));
        let choice_function = choice
            .get("function")
            .and_then(Value::as_object)
            .expect("choice function");
        assert_eq!(
            choice_function.get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
    }
}
