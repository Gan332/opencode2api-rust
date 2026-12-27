//! SSE stream parsing, transcoding and collapsing between protocols.

use crate::identity;
use crate::jsonutil::{self, JMap};
use crate::protocol::bridge::{
    as_prefix, merge_usage, slice_at, string_at, string_of, BridgeBlock, BridgeResponse, Usage,
};
use crate::protocol::content::custom_tool_call_arguments;
use crate::protocol::response::{
    anthropic_stop, anthropic_usage, canonical_responses_incomplete, chat_stop,
    decode_anthropic_usage, decode_openai_usage, encode_bridge_response, freeform_tool_input,
    is_tool_stop, openai_usage,
};
use crate::protocol::tools::ToolRenames;
use crate::protocol::Protocol;
use anyhow::{bail, Result};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;

pub const MAX_SSE_FRAME_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, Default)]
pub struct BridgeStreamEvent {
    pub kind: String,
    pub response_id: String,
    pub model: String,
    pub text: String,
    pub signature: String,
    pub tool_key: String,
    pub tool_id: String,
    pub tool_name: String,
    pub stop: String,
    pub error: String,
    pub error_type: String,
    pub encrypted: String,
    pub usage: Option<Usage>,
}

impl BridgeStreamEvent {
    pub fn kind(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub struct BridgeStreamParser {
    pub protocol: Protocol,
    started: bool,
    tools: BTreeMap<String, bool>,
    tool_ids: BTreeMap<String, String>,
    tool_names: BTreeMap<String, String>,
    tool_order: Vec<String>,
    response_args: BTreeMap<String, bool>,
    response_reasoning: BTreeMap<String, bool>,
}

impl BridgeStreamParser {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            ..Default::default()
        }
    }

    pub fn parse(&mut self, event_name: &str, data: &str) -> Result<Vec<BridgeStreamEvent>> {
        if data == "[DONE]" {
            if self.protocol != Protocol::Chat {
                bail!(
                    "unexpected [DONE] terminator for {} stream",
                    self.protocol.as_str()
                );
            }
            return Ok(vec![BridgeStreamEvent::kind("done")]);
        }
        let value: JMap = serde_json::from_str(data)
            .map_err(|error| anyhow::anyhow!("invalid upstream SSE JSON: {error}"))?;
        let value = Value::Object(value);
        match self.protocol {
            Protocol::Chat => Ok(self.parse_chat_event(event_name, &value)),
            Protocol::Anthropic => self.parse_anthropic_event(event_name, &value),
            Protocol::Responses => Ok(self.parse_responses(event_name, &value)),
            Protocol::SystemOne => bail!("unsupported stream protocol systemone"),
        }
    }

    fn parse_chat_event(&mut self, event_name: &str, value: &Value) -> Vec<BridgeStreamEvent> {
        let mut events = Vec::with_capacity(4);
        if event_name == "error" {
            return vec![BridgeStreamEvent {
                kind: "error".into(),
                error: stream_error_message(value, "upstream Chat stream error"),
                error_type: stream_error_type(value),
                ..Default::default()
            }];
        }
        if let Some(raw_error) = value.as_object().and_then(|map| map.get("error")) {
            if !raw_error.is_null() {
                return vec![BridgeStreamEvent {
                    kind: "error".into(),
                    error: stream_error_message(value, "upstream Chat stream error"),
                    error_type: stream_error_type(value),
                    ..Default::default()
                }];
            }
        }
        if !self.started {
            let id = string_of(value, "id");
            if !id.is_empty() {
                self.started = true;
                events.push(BridgeStreamEvent {
                    kind: "start".into(),
                    response_id: id,
                    model: string_of(value, "model"),
                    ..Default::default()
                });
            }
        }
        if let Some(usage_map) = value
            .as_object()
            .and_then(|map| map.get("usage"))
            .and_then(Value::as_object)
        {
            if !usage_map.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "usage".into(),
                    usage: Some(decode_openai_usage(Some(usage_map))),
                    ..Default::default()
                });
            }
        }
        for raw in slice_at(value, &["choices"]) {
            let delta = raw
                .as_object()
                .and_then(|map| map.get("delta"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut reasoning = string_of(&delta, "reasoning_content");
            if reasoning.is_empty() {
                reasoning = string_of(&delta, "reasoning");
            }
            if !reasoning.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "reasoning".into(),
                    text: reasoning,
                    ..Default::default()
                });
            }
            let text = string_of(&delta, "content");
            if !text.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "text".into(),
                    text,
                    ..Default::default()
                });
            }
            for raw_call in slice_at(&delta, &["tool_calls"]) {
                let key = raw_call
                    .as_object()
                    .and_then(|map| map.get("index"))
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| string_of(&raw_call, "id"));
                let function = raw_call
                    .as_object()
                    .and_then(|map| map.get("function"))
                    .cloned()
                    .unwrap_or(Value::Null);
                if !self.tools.contains_key(&key) {
                    self.tools.insert(key.clone(), false);
                    self.tool_order.push(key.clone());
                }
                let id = string_of(&raw_call, "id");
                if !id.is_empty() {
                    self.tool_ids.insert(key.clone(), id);
                }
                let name = string_of(&function, "name");
                if !name.is_empty() {
                    let merged = merge_tool_name(
                        self.tool_names
                            .get(&key)
                            .map(String::as_str)
                            .unwrap_or_default(),
                        &name,
                    );
                    self.tool_names.insert(key.clone(), merged);
                }
                let arguments = string_of(&function, "arguments");
                if !arguments.is_empty() {
                    if !self.tools.get(&key).copied().unwrap_or(false)
                        && !self
                            .tool_names
                            .get(&key)
                            .cloned()
                            .unwrap_or_default()
                            .is_empty()
                    {
                        self.tools.insert(key.clone(), true);
                        events.push(BridgeStreamEvent {
                            kind: "tool_start".into(),
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                    events.push(BridgeStreamEvent {
                        kind: "tool_delta".into(),
                        tool_key: key.clone(),
                        tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                        tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                        text: arguments,
                        ..Default::default()
                    });
                }
            }
            let stop = string_of(&raw, "finish_reason");
            if !stop.is_empty() {
                if is_stream_error_finish(&stop) {
                    events.push(BridgeStreamEvent {
                        kind: "error".into(),
                        error: jsonutil::first_string(&[
                            string_at(&raw, &["error", "message"]),
                            "upstream Chat stream failed".into(),
                        ]),
                        error_type: "upstream_error".into(),
                        ..Default::default()
                    });
                    continue;
                }
                for key in self.tool_order.clone() {
                    if !self.tools.get(&key).copied().unwrap_or(false)
                        && !self
                            .tool_names
                            .get(&key)
                            .cloned()
                            .unwrap_or_default()
                            .is_empty()
                    {
                        self.tools.insert(key.clone(), true);
                        events.push(BridgeStreamEvent {
                            kind: "tool_start".into(),
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                }
                events.push(BridgeStreamEvent {
                    kind: "finish".into(),
                    stop,
                    ..Default::default()
                });
            }
        }
        events
    }

    fn parse_anthropic_event(
        &mut self,
        event_name: &str,
        value: &Value,
    ) -> Result<Vec<BridgeStreamEvent>> {
        let mut type_name = string_of(value, "type");
        if type_name.is_empty() {
            type_name = event_name.to_string();
        }
        match type_name.as_str() {
            "message_start" => {
                let message = value
                    .as_object()
                    .and_then(|map| map.get("message"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut events = vec![BridgeStreamEvent {
                    kind: "start".into(),
                    response_id: string_of(&message, "id"),
                    model: string_of(&message, "model"),
                    ..Default::default()
                }];
                if let Some(usage_map) = message
                    .as_object()
                    .and_then(|map| map.get("usage"))
                    .and_then(Value::as_object)
                {
                    if !usage_map.is_empty() {
                        events.push(BridgeStreamEvent {
                            kind: "usage".into(),
                            usage: Some(decode_anthropic_usage(Some(usage_map))),
                            ..Default::default()
                        });
                    }
                }
                Ok(events)
            }
            "content_block_start" => {
                let block = value
                    .as_object()
                    .and_then(|map| map.get("content_block"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let key = value
                    .as_object()
                    .and_then(|map| map.get("index"))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                match string_of(&block, "type").as_str() {
                    "thinking" => {
                        let mut events = Vec::new();
                        let thinking = string_of(&block, "thinking");
                        if !thinking.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "reasoning".into(),
                                text: thinking,
                                ..Default::default()
                            });
                        }
                        let signature = string_of(&block, "signature");
                        if !signature.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "reasoning_signature".into(),
                                signature,
                                ..Default::default()
                            });
                        }
                        Ok(events)
                    }
                    "redacted_thinking" => Ok(vec![BridgeStreamEvent {
                        kind: "reasoning".into(),
                        encrypted: string_of(&block, "data"),
                        ..Default::default()
                    }]),
                    "tool_use" => {
                        self.tools.insert(key.clone(), true);
                        Ok(vec![BridgeStreamEvent {
                            kind: "tool_start".into(),
                            tool_key: key,
                            tool_id: string_of(&block, "id"),
                            tool_name: string_of(&block, "name"),
                            ..Default::default()
                        }])
                    }
                    "text" => {
                        let text = string_of(&block, "text");
                        if !text.is_empty() {
                            Ok(vec![BridgeStreamEvent {
                                kind: "text".into(),
                                text,
                                ..Default::default()
                            }])
                        } else {
                            Ok(Vec::new())
                        }
                    }
                    _ => Ok(Vec::new()),
                }
            }
            "content_block_delta" => {
                let delta = value
                    .as_object()
                    .and_then(|map| map.get("delta"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let key = value
                    .as_object()
                    .and_then(|map| map.get("index"))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                Ok(match string_of(&delta, "type").as_str() {
                    "thinking_delta" => vec![BridgeStreamEvent {
                        kind: "reasoning".into(),
                        text: string_of(&delta, "thinking"),
                        ..Default::default()
                    }],
                    "signature_delta" => vec![BridgeStreamEvent {
                        kind: "reasoning_signature".into(),
                        signature: string_of(&delta, "signature"),
                        ..Default::default()
                    }],
                    "text_delta" => vec![BridgeStreamEvent {
                        kind: "text".into(),
                        text: string_of(&delta, "text"),
                        ..Default::default()
                    }],
                    "input_json_delta" => vec![BridgeStreamEvent {
                        kind: "tool_delta".into(),
                        tool_key: key,
                        text: string_of(&delta, "partial_json"),
                        ..Default::default()
                    }],
                    _ => Vec::new(),
                })
            }
            "message_delta" => {
                let mut events = Vec::new();
                if let Some(usage_map) = value
                    .as_object()
                    .and_then(|map| map.get("usage"))
                    .and_then(Value::as_object)
                {
                    if !usage_map.is_empty() {
                        events.push(BridgeStreamEvent {
                            kind: "usage".into(),
                            usage: Some(decode_anthropic_usage(Some(usage_map))),
                            ..Default::default()
                        });
                    }
                }
                let stop = string_at(value, &["delta", "stop_reason"]);
                if !stop.is_empty() {
                    if is_stream_error_finish(&stop) {
                        events.push(BridgeStreamEvent {
                            kind: "error".into(),
                            error: "upstream Anthropic stream failed".into(),
                            error_type: "upstream_error".into(),
                            ..Default::default()
                        });
                        return Ok(events);
                    }
                    events.push(BridgeStreamEvent {
                        kind: "finish".into(),
                        stop,
                        ..Default::default()
                    });
                }
                Ok(events)
            }
            "message_stop" => Ok(vec![BridgeStreamEvent::kind("done")]),
            "error" => Ok(vec![BridgeStreamEvent {
                kind: "error".into(),
                error: jsonutil::first_string(&[
                    string_at(value, &["error", "message"]),
                    "upstream Anthropic stream error".into(),
                ]),
                error_type: jsonutil::first_string(&[
                    string_at(value, &["error", "type"]),
                    "upstream_error".into(),
                ]),
                ..Default::default()
            }]),
            _ => Ok(Vec::new()),
        }
    }

    fn parse_responses(&mut self, event_name: &str, value: &Value) -> Vec<BridgeStreamEvent> {
        let mut type_name = string_of(value, "type");
        if type_name.is_empty() {
            type_name = event_name.to_string();
        }
        match type_name.as_str() {
            "error" => vec![BridgeStreamEvent {
                kind: "error".into(),
                error: stream_error_message(value, "upstream Responses stream error"),
                error_type: stream_error_type(value),
                ..Default::default()
            }],
            "response.created" => {
                let response = value
                    .as_object()
                    .and_then(|map| map.get("response"))
                    .cloned()
                    .unwrap_or(Value::Null);
                vec![BridgeStreamEvent {
                    kind: "start".into(),
                    response_id: string_of(&response, "id"),
                    model: string_of(&response, "model"),
                    ..Default::default()
                }]
            }
            "response.output_text.delta" => vec![BridgeStreamEvent {
                kind: "text".into(),
                text: string_of(value, "delta"),
                ..Default::default()
            }],
            "response.reasoning_summary_text.delta" => {
                let key = response_tool_key(value, None);
                self.response_reasoning.insert(key, true);
                vec![BridgeStreamEvent {
                    kind: "reasoning".into(),
                    text: string_of(value, "delta"),
                    ..Default::default()
                }]
            }
            "response.output_item.added" => {
                let item = value
                    .as_object()
                    .and_then(|map| map.get("item"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let kind = string_of(&item, "type");
                if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
                    let key = response_tool_key(value, Some(&item));
                    self.remember_tool(
                        &key,
                        &string_of(&item, "call_id"),
                        &string_of(&item, "name"),
                    );
                    if !self
                        .tool_names
                        .get(&key)
                        .cloned()
                        .unwrap_or_default()
                        .is_empty()
                    {
                        self.tools.insert(key.clone(), true);
                        return vec![BridgeStreamEvent {
                            kind: "tool_start".into(),
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        }];
                    }
                }
                Vec::new()
            }
            "response.function_call_arguments.delta" => {
                let key = response_tool_key(value, None);
                self.response_args.insert(key.clone(), true);
                vec![BridgeStreamEvent {
                    kind: "tool_delta".into(),
                    tool_key: key.clone(),
                    tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                    tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                    text: string_of(value, "delta"),
                    ..Default::default()
                }]
            }
            "response.function_call_arguments.done" => {
                let key = response_tool_key(value, None);
                if !self.response_args.get(&key).copied().unwrap_or(false) {
                    self.response_args.insert(key.clone(), true);
                    return vec![BridgeStreamEvent {
                        kind: "tool_delta".into(),
                        tool_key: key.clone(),
                        tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                        tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                        text: string_of(value, "arguments"),
                        ..Default::default()
                    }];
                }
                Vec::new()
            }
            "response.custom_tool_call_input.delta" => Vec::new(),
            "response.custom_tool_call_input.done" => {
                let key = response_tool_key(value, None);
                if self.response_args.get(&key).copied().unwrap_or(false) {
                    return Vec::new();
                }
                self.response_args.insert(key.clone(), true);
                let input = value.get("input").cloned().unwrap_or(Value::Null);
                let text = custom_tool_call_arguments(&input);
                vec![BridgeStreamEvent {
                    kind: "tool_delta".into(),
                    tool_key: key.clone(),
                    tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                    tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                    text,
                    ..Default::default()
                }]
            }
            "response.output_item.done" => {
                let item = value
                    .as_object()
                    .and_then(|map| map.get("item"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let kind = string_of(&item, "type");
                if kind == "reasoning" {
                    let key = response_tool_key(value, Some(&item));
                    if self.response_reasoning.get(&key).copied().unwrap_or(false) {
                        return Vec::new();
                    }
                    let blocks = crate::protocol::content::decode_responses_reasoning(&item);
                    if let Some(block) = blocks.first() {
                        return vec![BridgeStreamEvent {
                            kind: "reasoning".into(),
                            text: block.text.clone(),
                            encrypted: block.encrypted.clone(),
                            ..Default::default()
                        }];
                    }
                    return Vec::new();
                }
                if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
                    let key = response_tool_key(value, Some(&item));
                    self.remember_tool(
                        &key,
                        &string_of(&item, "call_id"),
                        &string_of(&item, "name"),
                    );
                    let mut events = Vec::new();
                    if !self.tools.get(&key).copied().unwrap_or(false) {
                        self.tools.insert(key.clone(), true);
                        events.push(BridgeStreamEvent {
                            kind: "tool_start".into(),
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                    if !self.response_args.get(&key).copied().unwrap_or(false) {
                        let arguments = if kind == "custom_tool_call" {
                            let input = item.get("input").cloned().unwrap_or(Value::Null);
                            if input.is_null() {
                                String::new()
                            } else {
                                self.response_args.insert(key.clone(), true);
                                custom_tool_call_arguments(&input)
                            }
                        } else {
                            string_of(&item, "arguments")
                        };
                        if !arguments.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "tool_delta".into(),
                                tool_key: key,
                                text: arguments,
                                ..Default::default()
                            });
                        }
                    }
                    return events;
                }
                Vec::new()
            }
            "response.completed" | "response.incomplete" | "response.failed" | "response.done" => {
                let response = value
                    .as_object()
                    .and_then(|map| map.get("response"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let usage_map = response
                    .as_object()
                    .and_then(|map| map.get("usage"))
                    .and_then(Value::as_object);
                if type_name == "response.failed" || string_of(&response, "status") == "failed" {
                    let message = jsonutil::first_string(&[
                        string_at(&response, &["error", "message"]),
                        string_at(value, &["error", "message"]),
                        "upstream Responses request failed".into(),
                    ]);
                    let mut events = Vec::new();
                    if let Some(usage) = usage_map {
                        if !usage.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "usage".into(),
                                usage: Some(decode_openai_usage(Some(usage))),
                                ..Default::default()
                            });
                        }
                    }
                    events.push(BridgeStreamEvent {
                        kind: "error".into(),
                        error: message,
                        error_type: jsonutil::first_string(&[
                            string_at(&response, &["error", "code"]),
                            "upstream_error".into(),
                        ]),
                        ..Default::default()
                    });
                    return events;
                }
                let stop = if type_name == "response.incomplete" {
                    canonical_responses_incomplete(&string_at(
                        &response,
                        &["incomplete_details", "reason"],
                    ))
                } else {
                    self.responses_completed_stop(&response)
                };
                let mut events = Vec::new();
                if let Some(usage) = usage_map {
                    if !usage.is_empty() {
                        events.push(BridgeStreamEvent {
                            kind: "usage".into(),
                            usage: Some(decode_openai_usage(Some(usage))),
                            ..Default::default()
                        });
                    }
                }
                events.push(BridgeStreamEvent {
                    kind: "finish".into(),
                    stop,
                    ..Default::default()
                });
                events.push(BridgeStreamEvent::kind("done"));
                events
            }
            _ => Vec::new(),
        }
    }

    fn responses_completed_stop(&self, response: &Value) -> String {
        for raw in slice_at(response, &["output"]) {
            let kind = string_of(&raw, "type");
            if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
                return "tool_calls".into();
            }
        }
        if !self.tool_order.is_empty() {
            return "tool_calls".into();
        }
        "stop".into()
    }

    fn remember_tool(&mut self, key: &str, id: &str, name: &str) {
        if !self.tools.contains_key(key) {
            self.tools.insert(key.to_string(), false);
            self.tool_order.push(key.to_string());
        }
        if !id.is_empty() {
            self.tool_ids.insert(key.to_string(), id.to_string());
        }
        if !name.is_empty() {
            self.tool_names.insert(key.to_string(), name.to_string());
        }
    }
}

fn merge_tool_name(current: &str, fragment: &str) -> String {
    if current.is_empty() || fragment == current {
        return fragment.to_string();
    }
    if fragment.starts_with(current) {
        return fragment.to_string();
    }
    format!("{current}{fragment}")
}

fn response_tool_key(event: &Value, item: Option<&Value>) -> String {
    if let Some(item) = item {
        let id = string_of(item, "id");
        if !id.is_empty() {
            return id;
        }
    }
    let id = string_of(event, "item_id");
    if !id.is_empty() {
        return id;
    }
    event
        .as_object()
        .and_then(|map| map.get("output_index"))
        .map(|value| value.to_string())
        .unwrap_or_default()
}

fn stream_error_message(value: &Value, fallback: &str) -> String {
    let message = string_at(value, &["error", "message"]);
    if !message.is_empty() {
        return message;
    }
    let message = string_of(value, "message");
    if !message.is_empty() {
        return message;
    }
    if let Some(error) = value
        .as_object()
        .and_then(|map| map.get("error"))
        .and_then(Value::as_str)
    {
        if !error.is_empty() {
            return error.to_string();
        }
    }
    fallback.to_string()
}

fn stream_error_type(value: &Value) -> String {
    jsonutil::first_string(&[
        string_at(value, &["error", "type"]),
        string_at(value, &["error", "code"]),
        "upstream_error".into(),
    ])
}

fn is_stream_error_finish(stop: &str) -> bool {
    matches!(
        stop.trim().to_ascii_lowercase().as_str(),
        "error" | "network_error" | "server_error"
    )
}

#[derive(Clone, Debug, Default)]
pub struct BridgeStreamTool {
    pub key: String,
    pub id: String,
    pub item_id: String,
    pub name: String,
    pub arguments: String,
    pub index: usize,
    pub anthropic_index: usize,
    pub started: bool,
    pub emitted_arguments: usize,
}

pub struct BridgeStreamEncoder {
    pub target: Protocol,
    pub model: String,
    pub id: String,
    pub created: i64,
    pub started: bool,
    pub done: bool,
    pub stop: String,
    pub usage: Usage,
    pub usage_reported: bool,
    pub reasoning_encrypted: String,
    pub text: String,
    pub reasoning: String,
    pub reasoning_signature: String,
    pub tools: BTreeMap<String, BridgeStreamTool>,
    pub order: Vec<String>,
    pub renames: ToolRenames,
    pub out: String,
    sequence: i64,
    next_output: usize,
    text_open: bool,
    reasoning_open: bool,
    reasoning_closed: bool,
    reasoning_item_id: String,
    reasoning_output: usize,
    reasoning_index: usize,
    text_index: usize,
    next_anthropic: usize,
    text_item_id: String,
    text_output: usize,
}

impl Default for BridgeStreamEncoder {
    fn default() -> Self {
        Self {
            target: Protocol::Chat,
            model: String::new(),
            id: String::new(),
            created: 0,
            started: false,
            done: false,
            stop: String::new(),
            usage: Usage::default(),
            usage_reported: false,
            reasoning_encrypted: String::new(),
            text: String::new(),
            reasoning: String::new(),
            reasoning_signature: String::new(),
            tools: BTreeMap::new(),
            order: Vec::new(),
            renames: ToolRenames::default(),
            out: String::new(),
            sequence: 0,
            next_output: 0,
            text_open: false,
            reasoning_open: false,
            reasoning_closed: false,
            reasoning_item_id: String::new(),
            reasoning_output: 0,
            reasoning_index: 0,
            text_index: 0,
            next_anthropic: 0,
            text_item_id: String::new(),
            text_output: 0,
        }
    }
}

impl BridgeStreamEncoder {
    pub fn new(target: Protocol, model: &str, renames: &ToolRenames) -> Self {
        Self {
            target,
            model: model.to_string(),
            created: time::OffsetDateTime::now_utc().unix_timestamp(),
            renames: renames.clone(),
            ..Default::default()
        }
    }

    pub fn take_output(&mut self) -> String {
        std::mem::take(&mut self.out)
    }

    pub fn emit(&mut self, event: &BridgeStreamEvent) -> Result<()> {
        if !event.response_id.is_empty() && self.id.is_empty() {
            self.id = event.response_id.clone();
        }
        if !event.model.is_empty() {
            self.model = event.model.clone();
        }
        if !self.started
            && matches!(
                event.kind.as_str(),
                "start"
                    | "reasoning"
                    | "reasoning_signature"
                    | "text"
                    | "tool_start"
                    | "tool_delta"
            )
        {
            self.start()?;
        }
        match event.kind.as_str() {
            "reasoning" => {
                let mut text = event.text.clone();
                if !event.encrypted.is_empty() {
                    self.reasoning_encrypted = event.encrypted.clone();
                    if self.target != Protocol::Responses && text.is_empty() {
                        text =
                            crate::protocol::bridge::ANTHROPIC_REDACTED_THINKING_PLACEHOLDER.into();
                    }
                    if self.target == Protocol::Responses && text.is_empty() {
                        return self.start_reasoning();
                    }
                }
                if text.is_empty() {
                    return Ok(());
                }
                self.reasoning.push_str(&text);
                self.emit_reasoning(&text)
            }
            "reasoning_signature" => {
                if event.signature.is_empty() {
                    return Ok(());
                }
                self.reasoning_signature.push_str(&event.signature);
                self.emit_reasoning_signature(&event.signature)
            }
            "text" => {
                if event.text.is_empty() {
                    return Ok(());
                }
                self.text.push_str(&event.text);
                self.emit_text(&event.text)
            }
            "tool_start" => {
                let key = self.tool_key(&event.tool_key);
                let resolved = self.resolved_tool_name(&event.tool_name);
                if let Some(tool) = self.tools.get_mut(&key) {
                    if !event.tool_id.is_empty() {
                        tool.id = event.tool_id.clone();
                    }
                    if !event.tool_name.is_empty() {
                        tool.name = resolved.clone();
                    }
                }
                self.ensure_tool(&key);
                if let Some(tool) = self.tools.get_mut(&key) {
                    if !event.tool_id.is_empty() {
                        tool.id = event.tool_id.clone();
                    }
                    if !event.tool_name.is_empty() {
                        tool.name = resolved;
                    }
                }
                self.start_tool(&key)?;
                self.emit_pending_tool_arguments(&key)
            }
            "tool_delta" => {
                let key = self.tool_key(&event.tool_key);
                let resolved = self.resolved_tool_name(&event.tool_name);
                self.ensure_tool(&key);
                if let Some(tool) = self.tools.get_mut(&key) {
                    if !event.tool_id.is_empty() {
                        tool.id = event.tool_id.clone();
                    }
                    if !event.tool_name.is_empty() {
                        tool.name = resolved;
                    }
                    tool.arguments.push_str(&event.text);
                }
                self.start_tool(&key)?;
                self.emit_pending_tool_arguments(&key)
            }
            "usage" => {
                if let Some(usage) = &event.usage {
                    self.usage_reported = true;
                    merge_usage(&mut self.usage, usage);
                }
                Ok(())
            }
            "finish" => {
                self.stop = event.stop.clone();
                Ok(())
            }
            "error" => {
                self.done = true;
                self.emit_error(
                    if event.error.is_empty() {
                        "upstream stream failed"
                    } else {
                        &event.error
                    },
                    if event.error_type.is_empty() {
                        "upstream_error"
                    } else {
                        &event.error_type
                    },
                )?;
                Err(anyhow::anyhow!("upstream stream failure delivered"))
            }
            "done" => self.finish(),
            _ => Ok(()),
        }
    }

    fn tool_key(&self, key: &str) -> String {
        if key.is_empty() {
            format!("tool-{}", self.order.len())
        } else {
            key.to_string()
        }
    }

    fn resolved_tool_name(&self, name: &str) -> String {
        if name.is_empty() {
            String::new()
        } else {
            self.renames.resolve(name).0
        }
    }

    fn ensure_tool(&mut self, key: &str) {
        if self.tools.contains_key(key) {
            return;
        }
        let index = self.order.len();
        self.order.push(key.to_string());
        self.tools.insert(
            key.to_string(),
            BridgeStreamTool {
                key: key.to_string(),
                id: identity::random_id("call", 12),
                item_id: identity::random_id("fc", 12),
                index,
                ..Default::default()
            },
        );
    }

    fn any_tool_started(&self) -> bool {
        self.order.iter().any(|key| {
            self.tools
                .get(key)
                .map(|tool| tool.started)
                .unwrap_or(false)
        })
    }

    fn start(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        if self.id.is_empty() {
            self.id = identity::random_id("resp", 12);
        }
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"object\":\"chat.completion.chunk\",\"created\":{},\"model\":{},\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"\"}},\"finish_reason\":null}}]}}",
                    serde_json::to_string(&as_prefix(&self.id, "chatcmpl")).unwrap_or_else(|_| "\"\"".into()),
                    self.created,
                    serde_json::to_string(&self.model).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("", &data.to_string());
            }
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"message_start\",\"message\":{{\"id\":{},\"type\":\"message\",\"role\":\"assistant\",\"model\":{},\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{}}}}}",
                    serde_json::to_string(&as_prefix(&self.id, "msg")).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&self.model).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&anthropic_usage(&Usage::default())).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("message_start", &data.to_string());
            }
            Protocol::Responses => {
                let response = self.responses_base("in_progress", Vec::new());
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.created\",\"response\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&response).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.created", &data.to_string());
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.in_progress\",\"response\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&response).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.in_progress", &data.to_string());
            }
            Protocol::SystemOne => bail!("unsupported stream target systemone"),
        }
        Ok(())
    }

    fn emit_text(&mut self, delta: &str) -> Result<()> {
        if self.target == Protocol::Anthropic || self.target == Protocol::Responses {
            self.finish_reasoning()?;
        }
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"content\":{}}}",
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.chat_chunk(&data, Value::Null);
            }
            Protocol::Anthropic => {
                if !self.text_open {
                    self.text_open = true;
                    self.text_index = self.next_anthropic;
                    self.next_anthropic += 1;
                    let data = jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}",
                        self.text_index
                    ));
                    self.sse("content_block_start", &data.to_string());
                }
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}",
                    self.text_index,
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("content_block_delta", &data.to_string());
            }
            Protocol::Responses => {
                if !self.text_open {
                    self.text_open = true;
                    self.text_item_id = identity::random_id("msg", 12);
                    self.text_output = self.next_output;
                    self.next_output += 1;
                    let item = jsonutil::parse_json_or_string(&format!(
                        "{{\"id\":{},\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}",
                        serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into())
                    ));
                    let seq = self.next_sequence();
                    let data = jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"response.output_item.added\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                        self.text_output,
                        serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
                    ));
                    self.sse("response.output_item.added", &data.to_string());
                    let part = jsonutil::parse_json_or_string(
                        r#"{"type":"output_text","text":"","annotations":[]}"#,
                    );
                    let seq = self.next_sequence();
                    let data = jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"response.content_part.added\",\"item_id\":{},\"output_index\":{},\"content_index\":0,\"part\":{},\"sequence_number\":{seq}}}",
                        serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into()),
                        self.text_output,
                        serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
                    ));
                    self.sse("response.content_part.added", &data.to_string());
                }
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.output_text.delta\",\"delta\":{},\"item_id\":{},\"output_index\":{},\"content_index\":0,\"sequence_number\":{seq}}}",
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into()),
                    self.text_output
                ));
                self.sse("response.output_text.delta", &data.to_string());
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn emit_reasoning(&mut self, delta: &str) -> Result<()> {
        self.start_reasoning()?;
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"reasoning_content\":{}}}",
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.chat_chunk(&data, Value::Null);
            }
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":{}}}}}",
                    self.reasoning_index,
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("content_block_delta", &data.to_string());
            }
            Protocol::Responses => {
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":{},\"item_id\":{},\"output_index\":{},\"summary_index\":0,\"sequence_number\":{seq}}}",
                    serde_json::to_string(delta).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into()),
                    self.reasoning_output
                ));
                self.sse("response.reasoning_summary_text.delta", &data.to_string());
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn emit_reasoning_signature(&mut self, signature: &str) -> Result<()> {
        self.start_reasoning()?;
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"reasoning_signature\":{}}}",
                    serde_json::to_string(signature).unwrap_or_else(|_| "\"\"".into())
                ));
                self.chat_chunk(&data, Value::Null);
            }
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"signature_delta\",\"signature\":{}}}}}",
                    self.reasoning_index,
                    serde_json::to_string(signature).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("content_block_delta", &data.to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn start_reasoning(&mut self) -> Result<()> {
        if self.reasoning_open || self.reasoning_closed {
            return Ok(());
        }
        self.reasoning_open = true;
        match self.target {
            Protocol::Anthropic => {
                self.reasoning_index = self.next_anthropic;
                self.next_anthropic += 1;
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_start\",\"index\":{},\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}",
                    self.reasoning_index
                ));
                self.sse("content_block_start", &data.to_string());
            }
            Protocol::Responses => {
                self.reasoning_item_id = identity::random_id("rs", 12);
                self.reasoning_output = self.next_output;
                self.next_output += 1;
                let item = jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"type\":\"reasoning\",\"status\":\"in_progress\",\"summary\":[]}}",
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into())
                ));
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.output_item.added\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                    self.reasoning_output,
                    serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.output_item.added", &data.to_string());
                let part = jsonutil::parse_json_or_string(r#"{"type":"summary_text","text":""}"#);
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.reasoning_summary_part.added\",\"item_id\":{},\"output_index\":{},\"summary_index\":0,\"part\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into()),
                    self.reasoning_output,
                    serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.reasoning_summary_part.added", &data.to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish_reasoning(&mut self) -> Result<()> {
        if !self.reasoning_open || self.reasoning_closed {
            return Ok(());
        }
        self.reasoning_closed = true;
        let text = self.reasoning.clone();
        match self.target {
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_stop\",\"index\":{}}}",
                    self.reasoning_index
                ));
                self.sse("content_block_stop", &data.to_string());
            }
            Protocol::Responses => {
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.reasoning_summary_text.done\",\"text\":{},\"item_id\":{},\"output_index\":{},\"summary_index\":0,\"sequence_number\":{seq}}}",
                    serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into()),
                    self.reasoning_output
                ));
                self.sse("response.reasoning_summary_text.done", &data.to_string());
                let part = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"summary_text\",\"text\":{}}}",
                    serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())
                ));
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.reasoning_summary_part.done\",\"item_id\":{},\"output_index\":{},\"summary_index\":0,\"part\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into()),
                    self.reasoning_output,
                    serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.reasoning_summary_part.done", &data.to_string());
                let mut item = jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[{}]}}",
                    serde_json::to_string(&self.reasoning_item_id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
                ));
                if !self.reasoning_encrypted.is_empty() {
                    if let Some(object) = item.as_object_mut() {
                        object.insert(
                            "encrypted_content".into(),
                            Value::String(self.reasoning_encrypted.clone()),
                        );
                    }
                }
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.output_item.done\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                    self.reasoning_output,
                    serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.output_item.done", &data.to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn start_tool(&mut self, key: &str) -> Result<()> {
        let Some(tool) = self.tools.get(key).cloned() else {
            return Ok(());
        };
        if tool.started || tool.name.is_empty() {
            return Ok(());
        }
        if self.target == Protocol::Responses || self.target == Protocol::Anthropic {
            self.finish_reasoning()?;
        }
        if self.target == Protocol::Anthropic && self.text_open {
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"content_block_stop\",\"index\":{}}}",
                self.text_index
            ));
            self.sse("content_block_stop", &data.to_string());
            self.text_open = false;
        }
        if let Some(stored) = self.tools.get_mut(key) {
            stored.started = true;
        }
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"tool_calls\":[{{\"index\":{},\"id\":{},\"type\":\"function\",\"function\":{{\"name\":{},\"arguments\":\"\"}}}}]}}",
                    tool.index,
                    serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".into())
                ));
                self.chat_chunk(&data, Value::Null);
            }
            Protocol::Responses => {
                let output = self.next_output;
                self.next_output += 1;
                if let Some(stored) = self.tools.get_mut(key) {
                    stored.index = output;
                }
                let mut item = JMap::new();
                item.insert("id".into(), Value::String(tool.item_id.clone()));
                if self.renames.is_custom(&tool.name) {
                    item.insert("type".into(), Value::String("custom_tool_call".into()));
                    item.insert("status".into(), Value::String("in_progress".into()));
                    item.insert("input".into(), Value::String(String::new()));
                } else {
                    item.insert("type".into(), Value::String("function_call".into()));
                    item.insert("status".into(), Value::String("in_progress".into()));
                    item.insert("arguments".into(), Value::String(String::new()));
                }
                item.insert("call_id".into(), Value::String(tool.id.clone()));
                item.insert("name".into(), Value::String(tool.name.clone()));
                let item = Value::Object(item);
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.output_item.added\",\"output_index\":{output},\"item\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.output_item.added", &data.to_string());
            }
            Protocol::Anthropic => {
                let anthropic_index = self.next_anthropic;
                self.next_anthropic += 1;
                if let Some(stored) = self.tools.get_mut(key) {
                    stored.anthropic_index = anthropic_index;
                }
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_start\",\"index\":{anthropic_index},\"content_block\":{{\"type\":\"tool_use\",\"id\":{},\"name\":{},\"input\":{{}}}}}}",
                    serde_json::to_string(&tool.id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&tool.name).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("content_block_start", &data.to_string());
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn emit_pending_tool_arguments(&mut self, key: &str) -> Result<()> {
        let Some(tool) = self.tools.get(key).cloned() else {
            return Ok(());
        };
        if !tool.started || tool.emitted_arguments >= tool.arguments.len() {
            return Ok(());
        }
        let delta = tool.arguments[tool.emitted_arguments..].to_string();
        if let Some(stored) = self.tools.get_mut(key) {
            stored.emitted_arguments = tool.arguments.len();
        }
        if delta.is_empty() {
            return Ok(());
        }
        match self.target {
            Protocol::Chat => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"tool_calls\":[{{\"index\":{},\"function\":{{\"arguments\":{}}}}}]}}",
                    tool.index,
                    serde_json::to_string(&delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.chat_chunk(&data, Value::Null);
            }
            Protocol::Responses => {
                if self.renames.is_custom(&tool.name) {
                    return Ok(());
                }
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.function_call_arguments.delta\",\"delta\":{},\"item_id\":{},\"output_index\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&delta).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&tool.item_id).unwrap_or_else(|_| "\"\"".into()),
                    tool.index
                ));
                self.sse("response.function_call_arguments.delta", &data.to_string());
            }
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"content_block_delta\",\"index\":{},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}",
                    tool.anthropic_index,
                    serde_json::to_string(&delta).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("content_block_delta", &data.to_string());
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.done = true;
        if !self.started {
            self.start()?;
        }
        if self.stop.is_empty() {
            self.stop = if self.order.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            };
        }
        if is_tool_stop(&self.stop) && !self.any_tool_started() {
            self.stop = "stop".into();
        }
        self.finish_reasoning()?;
        match self.target {
            Protocol::Chat => {
                self.chat_chunk(
                    &jsonutil::parse_json_or_string("{}"),
                    Value::String(chat_stop(&self.stop)),
                );
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"id\":{},\"object\":\"chat.completion.chunk\",\"created\":{},\"model\":{},\"choices\":[],\"usage\":{}}}",
                    serde_json::to_string(&as_prefix(&self.id, "chatcmpl")).unwrap_or_else(|_| "\"\"".into()),
                    self.created,
                    serde_json::to_string(&self.model).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&openai_usage(&self.usage)).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("", &data.to_string());
                self.raw_sse("", "[DONE]");
            }
            Protocol::Anthropic => {
                if self.text_open {
                    let data = jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"content_block_stop\",\"index\":{}}}",
                        self.text_index
                    ));
                    self.sse("content_block_stop", &data.to_string());
                }
                for key in self.order.clone() {
                    self.start_tool(&key)?;
                    self.emit_pending_tool_arguments(&key)?;
                    if let Some(tool) = self.tools.get(&key).cloned() {
                        if tool.started {
                            let data = jsonutil::parse_json_or_string(&format!(
                                "{{\"type\":\"content_block_stop\",\"index\":{}}}",
                                tool.anthropic_index
                            ));
                            self.sse("content_block_stop", &data.to_string());
                        }
                    }
                }
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":{},\"stop_sequence\":null}},\"usage\":{}}}",
                    serde_json::to_string(&anthropic_stop(&self.stop)).unwrap_or_else(|_| "\"end_turn\"".into()),
                    serde_json::to_string(&anthropic_usage(&self.usage)).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("message_delta", &data.to_string());
                self.sse("message_stop", r#"{"type":"message_stop"}"#);
            }
            Protocol::Responses => {
                self.finish_responses_items()?;
                let mut response = BridgeResponse {
                    id: self.id.clone(),
                    model: self.model.clone(),
                    text: self.text.clone(),
                    stop: self.stop.clone(),
                    usage: self.usage,
                    created: self.created,
                    ..Default::default()
                };
                if !self.reasoning.is_empty() || !self.reasoning_signature.is_empty() {
                    response.reasoning.push(BridgeBlock {
                        kind: "reasoning".into(),
                        id: self.reasoning_item_id.clone(),
                        text: self.reasoning.clone(),
                        signature: self.reasoning_signature.clone(),
                        ..Default::default()
                    });
                }
                for key in &self.order {
                    if let Some(tool) = self.tools.get(key) {
                        response.tools.push(BridgeBlock {
                            kind: "tool_call".into(),
                            id: tool.id.clone(),
                            name: tool.name.clone(),
                            arguments_json: tool.arguments.clone(),
                            ..Default::default()
                        });
                    }
                }
                let completed =
                    encode_bridge_response(Protocol::Responses, &response, &self.renames);
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.completed\",\"response\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&completed).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.completed", &data.to_string());
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn finish_responses_items(&mut self) -> Result<()> {
        if self.text_open {
            let text = self.text.clone();
            let seq = self.next_sequence();
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"response.output_text.done\",\"text\":{},\"item_id\":{},\"output_index\":{},\"content_index\":0,\"sequence_number\":{seq}}}",
                serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into()),
                self.text_output
            ));
            self.sse("response.output_text.done", &data.to_string());
            let part = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"output_text\",\"text\":{},\"annotations\":[]}}",
                serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())
            ));
            let seq = self.next_sequence();
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"response.content_part.done\",\"item_id\":{},\"output_index\":{},\"content_index\":0,\"part\":{},\"sequence_number\":{seq}}}",
                serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into()),
                self.text_output,
                serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
            ));
            self.sse("response.content_part.done", &data.to_string());
            let item = jsonutil::parse_json_or_string(&format!(
                "{{\"id\":{},\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{}]}}",
                serde_json::to_string(&self.text_item_id).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(&part).unwrap_or_else(|_| "{}".into())
            ));
            let seq = self.next_sequence();
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"response.output_item.done\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                self.text_output,
                serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
            ));
            self.sse("response.output_item.done", &data.to_string());
        }
        for key in self.order.clone() {
            self.start_tool(&key)?;
            self.emit_pending_tool_arguments(&key)?;
            let Some(tool) = self.tools.get(&key).cloned() else {
                continue;
            };
            let mut arguments = tool.arguments.clone();
            if arguments.is_empty() {
                arguments = "{}".into();
            }
            if self.renames.is_custom(&tool.name) {
                let input = freeform_tool_input(&Value::String(arguments));
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.custom_tool_call_input.done\",\"input\":{},\"item_id\":{},\"output_index\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&input).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&tool.item_id).unwrap_or_else(|_| "\"\"".into()),
                    tool.index
                ));
                self.sse("response.custom_tool_call_input.done", &data.to_string());
                let mut item = JMap::new();
                item.insert("id".into(), Value::String(tool.item_id.clone()));
                item.insert("type".into(), Value::String("custom_tool_call".into()));
                item.insert("status".into(), Value::String("completed".into()));
                item.insert("input".into(), Value::String(input));
                item.insert("call_id".into(), Value::String(tool.id.clone()));
                item.insert("name".into(), Value::String(tool.name.clone()));
                let item = Value::Object(item);
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.output_item.done\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                    tool.index,
                    serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.output_item.done", &data.to_string());
                continue;
            }
            let seq = self.next_sequence();
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"response.function_call_arguments.done\",\"arguments\":{},\"item_id\":{},\"output_index\":{},\"sequence_number\":{seq}}}",
                serde_json::to_string(&arguments).unwrap_or_else(|_| "\"{}\"".into()),
                serde_json::to_string(&tool.item_id).unwrap_or_else(|_| "\"\"".into()),
                tool.index
            ));
            self.sse("response.function_call_arguments.done", &data.to_string());
            let mut item = JMap::new();
            item.insert("id".into(), Value::String(tool.item_id.clone()));
            item.insert("type".into(), Value::String("function_call".into()));
            item.insert("status".into(), Value::String("completed".into()));
            item.insert("arguments".into(), Value::String(arguments));
            item.insert("call_id".into(), Value::String(tool.id.clone()));
            item.insert("name".into(), Value::String(tool.name.clone()));
            let item = Value::Object(item);
            let seq = self.next_sequence();
            let data = jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"response.output_item.done\",\"output_index\":{},\"item\":{},\"sequence_number\":{seq}}}",
                tool.index,
                serde_json::to_string(&item).unwrap_or_else(|_| "{}".into())
            ));
            self.sse("response.output_item.done", &data.to_string());
        }
        Ok(())
    }

    fn emit_error(&mut self, message: &str, error_type: &str) -> Result<()> {
        match self.target {
            Protocol::Anthropic => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"error\",\"error\":{{\"type\":{},\"message\":{}}}}}",
                    serde_json::to_string(error_type)
                        .unwrap_or_else(|_| "\"upstream_error\"".into()),
                    serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into())
                ));
                self.sse("error", &data.to_string());
            }
            Protocol::Responses => {
                let mut response = self.responses_base("failed", Vec::new());
                if let Some(object) = response.as_object_mut() {
                    object.insert(
                        "error".into(),
                        jsonutil::parse_json_or_string(&format!(
                            "{{\"code\":{},\"message\":{}}}",
                            serde_json::to_string(error_type)
                                .unwrap_or_else(|_| "\"upstream_error\"".into()),
                            serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into())
                        )),
                    );
                }
                let seq = self.next_sequence();
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"response.failed\",\"response\":{},\"sequence_number\":{seq}}}",
                    serde_json::to_string(&response).unwrap_or_else(|_| "{}".into())
                ));
                self.sse("response.failed", &data.to_string());
            }
            _ => {
                let data = jsonutil::parse_json_or_string(&format!(
                    "{{\"error\":{{\"message\":{},\"type\":{},\"param\":null,\"code\":null}}}}",
                    serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(error_type)
                        .unwrap_or_else(|_| "\"upstream_error\"".into())
                ));
                self.sse("", &data.to_string());
                self.raw_sse("", "[DONE]");
            }
        }
        Ok(())
    }

    fn chat_chunk(&mut self, delta: &Value, finish: Value) {
        let data = jsonutil::parse_json_or_string(&format!(
            "{{\"id\":{},\"object\":\"chat.completion.chunk\",\"created\":{},\"model\":{},\"choices\":[{{\"index\":0,\"delta\":{},\"finish_reason\":{}}}]}}",
            serde_json::to_string(&as_prefix(&self.id, "chatcmpl")).unwrap_or_else(|_| "\"\"".into()),
            self.created,
            serde_json::to_string(&self.model).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(delta).unwrap_or_else(|_| "{}".into()),
            serde_json::to_string(&finish).unwrap_or_else(|_| "null".into())
        ));
        self.sse("", &data.to_string());
    }

    fn responses_base(&self, status: &str, output: Vec<Value>) -> Value {
        jsonutil::parse_json_or_string(&format!(
            "{{\"id\":{},\"object\":\"response\",\"created_at\":{},\"status\":{},\"model\":{},\"output\":{},\"error\":null}}",
            serde_json::to_string(&as_prefix(&self.id, "resp")).unwrap_or_else(|_| "\"\"".into()),
            self.created,
            serde_json::to_string(status).unwrap_or_else(|_| "\"in_progress\"".into()),
            serde_json::to_string(&self.model).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(&Value::Array(output)).unwrap_or_else(|_| "[]".into())
        ))
    }

    fn next_sequence(&mut self) -> i64 {
        let sequence = self.sequence;
        self.sequence += 1;
        sequence
    }

    fn sse(&mut self, event_name: &str, data: &str) {
        if !event_name.is_empty() {
            self.out.push_str("event: ");
            self.out.push_str(event_name);
            self.out.push('\n');
        }
        self.raw_sse("", data);
    }

    fn raw_sse(&mut self, event_name: &str, data: &str) {
        if !event_name.is_empty() {
            self.out.push_str("event: ");
            self.out.push_str(event_name);
            self.out.push('\n');
        }
        self.out.push_str("data: ");
        self.out.push_str(data);
        self.out.push_str("\n\n");
    }
}

/// Splits a complete SSE payload into `(event, data)` frames.
pub fn split_sse_frames(input: &str) -> Vec<(String, String)> {
    let mut frames = Vec::new();
    for block in input.replace("\r\n", "\n").split("\n\n") {
        let mut event = String::new();
        let mut data_lines: Vec<String> = Vec::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }
        if !data_lines.is_empty() {
            frames.push((event, data_lines.join("\n")));
        }
    }
    frames
}

/// Splits a complete SSE payload into event and data pairs without copying
/// frames that use LF line endings.
pub fn split_sse_frames_borrowed(input: &str) -> Vec<(Cow<'_, str>, Cow<'_, str>)> {
    if input.contains("\r\n") {
        return split_sse_frames(input)
            .into_iter()
            .map(|(event, data)| (Cow::Owned(event), Cow::Owned(data)))
            .collect();
    }
    let mut frames = Vec::new();
    for block in input.split("\n\n") {
        let mut event = "";
        let mut data_lines: Vec<&str> = Vec::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event = rest.trim();
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start());
            }
        }
        if !data_lines.is_empty() {
            let data = if data_lines.len() == 1 {
                Cow::Borrowed(data_lines[0])
            } else {
                Cow::Owned(data_lines.join("\n"))
            };
            frames.push((Cow::Borrowed(event), data));
        }
    }
    frames
}

/// Transcodes a complete upstream SSE body into a downstream SSE body.
pub fn transcode_buffer(
    data: &[u8],
    from: Protocol,
    to: Protocol,
    model: &str,
    renames: &ToolRenames,
) -> Result<(String, Usage, bool)> {
    let text = String::from_utf8_lossy(data);
    let mut parser = BridgeStreamParser::new(from);
    let mut emitter = BridgeStreamEncoder::new(to, model, renames);
    let mut output = String::new();
    for (event_name, payload) in split_sse_frames_borrowed(&text) {
        let events = match parser.parse(&event_name, &payload) {
            Ok(events) => events,
            Err(error) => {
                let _ = emitter.emit(&BridgeStreamEvent {
                    kind: "error".into(),
                    error: "upstream SSE event could not be decoded".into(),
                    error_type: "upstream_error".into(),
                    ..Default::default()
                });
                output.push_str(&emitter.take_output());
                return Err(error);
            }
        };
        for event in events {
            let is_done = event.kind == "done";
            let is_error = event.kind == "error";
            let result = emitter.emit(&event);
            output.push_str(&emitter.take_output());
            if is_error {
                return Ok((output, emitter.usage, emitter.usage_reported));
            }
            result?;
            if is_done {
                return Ok((output, emitter.usage, emitter.usage_reported));
            }
        }
    }
    if !emitter.started || !emitter.done {
        let _ = emitter.emit(&BridgeStreamEvent {
            kind: "error".into(),
            error: "upstream SSE stream ended before a terminal event".into(),
            error_type: "upstream_error".into(),
            ..Default::default()
        });
        output.push_str(&emitter.take_output());
    }
    Ok((output, emitter.usage, emitter.usage_reported))
}

/// Collapses a complete upstream SSE stream into a non-streaming response.
pub fn collapse_stream(data: &[u8], protocol: Protocol, model: &str) -> Result<Vec<u8>> {
    let text = String::from_utf8_lossy(data);
    let mut parser = BridgeStreamParser::new(protocol);
    let mut response = BridgeResponse {
        created: time::OffsetDateTime::now_utc().unix_timestamp(),
        model: model.to_string(),
        ..Default::default()
    };
    let mut tools: BTreeMap<String, usize> = BTreeMap::new();
    let mut reasoning_index: Option<usize> = None;
    let mut terminated = false;
    let mut error: Option<String> = None;
    for (event_name, payload) in split_sse_frames_borrowed(&text) {
        let events = parser.parse(&event_name, &payload)?;
        for event in events {
            match event.kind.as_str() {
                "done" => terminated = true,
                "error" => {
                    error = Some(event.error);
                    terminated = true;
                }
                "start" => {
                    if !event.response_id.is_empty() {
                        response.id = event.response_id;
                    }
                    if !event.model.is_empty() {
                        response.model = event.model;
                    }
                }
                "text" => response.text.push_str(&event.text),
                "reasoning" => {
                    if event.text.is_empty()
                        && event.encrypted.is_empty()
                        && event.signature.is_empty()
                    {
                        continue;
                    }
                    let index = match reasoning_index {
                        Some(index) => index,
                        None => {
                            response.reasoning.push(BridgeBlock::reasoning());
                            let index = response.reasoning.len() - 1;
                            reasoning_index = Some(index);
                            index
                        }
                    };
                    response.reasoning[index].text.push_str(&event.text);
                    if !event.encrypted.is_empty() {
                        reasoning_index = None;
                        response.reasoning.push(BridgeBlock {
                            kind: "reasoning".into(),
                            encrypted: event.encrypted.clone(),
                            ..Default::default()
                        });
                    }
                }
                "reasoning_signature" => {
                    if reasoning_index.is_none() {
                        response.reasoning.push(BridgeBlock::reasoning());
                        reasoning_index = Some(response.reasoning.len() - 1);
                    }
                    if let Some(index) = reasoning_index {
                        response.reasoning[index]
                            .signature
                            .push_str(&event.signature);
                    }
                }
                "tool_start" | "tool_delta" => {
                    let index = match tools.get(&event.tool_key) {
                        Some(index) => *index,
                        None => {
                            response.tools.push(BridgeBlock::tool_call());
                            let index = response.tools.len() - 1;
                            tools.insert(event.tool_key.clone(), index);
                            index
                        }
                    };
                    let block = &mut response.tools[index];
                    if block.id.is_empty() && !event.tool_id.is_empty() {
                        block.id = event.tool_id.clone();
                    }
                    if block.name.is_empty() && !event.tool_name.is_empty() {
                        block.name = event.tool_name.clone();
                    }
                    if event.kind == "tool_delta" {
                        block.arguments_json.push_str(&event.text);
                    }
                }
                "usage" => {
                    if let Some(usage) = &event.usage {
                        merge_usage(&mut response.usage, usage);
                    }
                }
                "finish" => response.stop = event.stop.clone(),
                _ => {}
            }
            if terminated {
                break;
            }
        }
        if terminated {
            break;
        }
    }
    if let Some(error) = error {
        return Err(anyhow::Error::new(
            crate::protocol::response::StreamFailure {
                message: error,
                kind: "upstream_error".into(),
            },
        ));
    }
    if !terminated {
        bail!("unexpected end of SSE stream");
    }
    Ok(serde_json::to_vec(&encode_bridge_response(
        protocol,
        &response,
        &ToolRenames::default(),
    ))?)
}

/// Forwards valid same-protocol frames to `sink`, tracking usage.
pub fn forward_buffer(
    data: &[u8],
    protocol: Protocol,
    sink: &mut dyn FnMut(&str) -> bool,
) -> (Usage, bool, Option<anyhow::Error>) {
    let text = String::from_utf8_lossy(data);
    let mut parser = BridgeStreamParser::new(protocol);
    let mut usage = Usage::default();
    let mut reported = false;
    for (event_name, payload) in split_sse_frames_borrowed(&text) {
        match parser.parse(&event_name, &payload) {
            Ok(events) => {
                for event in events {
                    if let Some(report) = &event.usage {
                        reported = true;
                        merge_usage(&mut usage, report);
                    }
                    if event.kind == "error" {
                        let generic = jsonutil::parse_json_or_string(
                            r#"{"error":{"message":"upstream stream failed","type":"upstream_error","param":null,"code":null}}"#,
                        );
                        let mut frame = String::new();
                        frame.push_str("data: ");
                        frame.push_str(&serde_json::to_string(&generic).unwrap_or_default());
                        frame.push_str("\n\n");
                        if !sink(&frame) {
                            return (usage, reported, None);
                        }
                        return (
                            usage,
                            reported,
                            Some(anyhow::anyhow!("upstream stream failure delivered")),
                        );
                    }
                    let mut frame = String::new();
                    if !event_name.is_empty() {
                        frame.push_str("event: ");
                        frame.push_str(&event_name);
                        frame.push('\n');
                    }
                    frame.push_str("data: ");
                    frame.push_str(&payload);
                    frame.push_str("\n\n");
                    if !sink(&frame) {
                        return (usage, reported, None);
                    }
                    if event.kind == "done" {
                        return (usage, reported, None);
                    }
                }
            }
            Err(error) => return (usage, reported, Some(error)),
        }
    }
    (
        usage,
        reported,
        Some(anyhow::anyhow!("unexpected end of SSE stream")),
    )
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

    fn sse_stream(frames: &[Value]) -> String {
        let mut out = String::new();
        for frame in frames {
            out.push_str("data: ");
            out.push_str(&frame.to_string());
            out.push_str("\n\n");
        }
        out
    }

    #[test]
    fn native_custom_tool_stream_stays_custom() {
        let frames = vec![
            json!({
                "type": "response.created",
                "response": {"id": "resp_1", "model": "m"}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "ctc_1",
                    "type": "custom_tool_call",
                    "status": "in_progress",
                    "call_id": "call_1",
                    "name": "apply_patch",
                    "input": ""
                }
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "item_id": "ctc_1",
                "delta": "*** Begin"
            }),
            json!({
                "type": "response.custom_tool_call_input.done",
                "item_id": "ctc_1",
                "input": "*** Begin Patch\n*** End Patch\n"
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "ctc_1",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_1",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch\n"
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "model": "m",
                    "status": "completed",
                    "output": [],
                    "usage": {
                        "input_tokens": 1,
                        "output_tokens": 2,
                        "total_tokens": 3
                    }
                }
            }),
        ];
        let stream = sse_stream(&frames);
        let renames = custom_renames();
        let (output, usage, reported) = transcode_buffer(
            stream.as_bytes(),
            Protocol::Responses,
            Protocol::Responses,
            "m",
            &renames,
        )
        .expect("transcode");
        assert!(reported);
        assert_eq!(usage.total, 3);
        assert!(!output.contains("function_call"));
        assert!(!output.contains("function_call_arguments"));
        assert!(output.contains("custom_tool_call"));
        assert!(output.contains("response.custom_tool_call_input.done"));
        let expected = serde_json::to_string("*** Begin Patch\n*** End Patch\n").expect("encode");
        assert!(output.contains(&format!("\"input\":{expected}")));
    }

    #[test]
    fn chat_tool_call_stream_encodes_custom_tool_input() {
        let frames = vec![
            json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "m",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "patch",
                                "arguments": "{\"patchText\":\"*** Begin Patch\\n*** End Patch\\n\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "m",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            }),
            json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "created": 1,
                "model": "m",
                "choices": [],
                "usage": {
                    "prompt_tokens": 1,
                    "completion_tokens": 2,
                    "total_tokens": 3
                }
            }),
        ];
        let mut stream = sse_stream(&frames);
        stream.push_str("data: [DONE]\n\n");
        let renames = custom_renames();
        let wire = renames.wire("apply_patch").expect("wire");
        let (output, usage, reported) = transcode_buffer(
            stream.as_bytes(),
            Protocol::Chat,
            Protocol::Responses,
            "m",
            &renames,
        )
        .expect("transcode");
        assert!(reported);
        assert_eq!(usage.total, 3);
        assert!(!output.contains("function_call"));
        assert!(!output.contains("function_call_arguments"));
        assert!(!output.contains("patchText"));
        assert!(!output.contains(&wire));
        assert!(output.contains("custom_tool_call"));
        assert!(output.contains("response.custom_tool_call_input.done"));
        let expected = serde_json::to_string("*** Begin Patch\n*** End Patch\n").expect("encode");
        assert!(output.contains(&format!("\"input\":{expected}")));
    }

    #[test]
    fn responses_function_call_stream_rewrites_custom_tool() {
        let renames = custom_renames();
        let wire = renames.wire("apply_patch").expect("wire");
        let arguments = "{\"patchText\":\"*** Begin Patch\\n*** End Patch\\n\"}";
        let frames = vec![
            json!({
                "type": "response.created",
                "response": {"id": "resp_2", "model": "m"}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "fc_1",
                    "type": "function_call",
                    "status": "in_progress",
                    "arguments": "",
                    "call_id": "call_1",
                    "name": wire.clone()
                }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_1",
                "output_index": 0,
                "delta": arguments
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": "fc_1",
                "output_index": 0,
                "arguments": arguments
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "fc_1",
                    "type": "function_call",
                    "status": "completed",
                    "arguments": arguments,
                    "call_id": "call_1",
                    "name": wire.clone()
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_2",
                    "model": "m",
                    "status": "completed",
                    "output": [],
                    "usage": {
                        "input_tokens": 1,
                        "output_tokens": 2,
                        "total_tokens": 3
                    }
                }
            }),
        ];
        let stream = sse_stream(&frames);
        let (output, usage, reported) = transcode_buffer(
            stream.as_bytes(),
            Protocol::Responses,
            Protocol::Responses,
            "m",
            &renames,
        )
        .expect("transcode");
        assert!(reported);
        assert_eq!(usage.total, 3);
        assert!(!output.contains("function_call"));
        assert!(!output.contains("function_call_arguments"));
        assert!(!output.contains(&wire));
        assert!(output.contains("custom_tool_call"));
        assert!(output.contains("response.custom_tool_call_input.done"));
        let expected = serde_json::to_string("*** Begin Patch\n*** End Patch\n").expect("encode");
        assert!(output.contains(&format!("\"input\":{expected}")));
    }
}
