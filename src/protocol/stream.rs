//! SSE stream parsing, transcoding and collapsing between protocols.

use crate::identity;
use crate::jsonutil::{self, JMap};
use crate::protocol::bridge::{
    as_prefix, merge_usage, string_at, string_of, BridgeBlock, BridgeResponse, Usage,
};
use crate::protocol::response::{
    anthropic_stop, anthropic_usage, canonical_responses_incomplete, chat_stop,
    decode_anthropic_usage, decode_openai_usage, encode_bridge_response, is_tool_stop,
    openai_usage,
};
use crate::protocol::tools::ToolRenames;
use crate::protocol::Protocol;
use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub const MAX_SSE_FRAME_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, Default)]
pub struct BridgeStreamEvent {
    pub kind: &'static str,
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
    pub fn kind(kind: &'static str) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }
}

#[derive(Deserialize)]
struct FastChatChunk<'a> {
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    error: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    usage: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    choices: Option<Vec<FastChatChoice<'a>>>,
}

#[derive(Deserialize)]
struct FastChatChoice<'a> {
    #[serde(default)]
    delta: Option<FastChatDelta<'a>>,
    #[serde(default, borrow)]
    finish_reason: Option<Cow<'a, str>>,
    #[serde(default)]
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize, Default)]
struct FastChatDelta<'a> {
    #[serde(default, borrow)]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    content: Option<Cow<'a, str>>,
    #[serde(default)]
    tool_calls: Option<serde::de::IgnoredAny>,
}

fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct FastAnthropicDeltaEvent<'a> {
    #[serde(rename = "type", default, borrow)]
    event_type: Option<Cow<'a, str>>,
    #[serde(default)]
    delta: Option<FastAnthropicDelta<'a>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    index: Option<Value>,
}

#[derive(Deserialize)]
struct FastAnthropicDelta<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    partial_json: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct FastResponsesDelta<'a> {
    #[serde(rename = "type", default, borrow)]
    event_type: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    delta: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    item_id: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    output_index: Option<Value>,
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
        match self.protocol {
            Protocol::Chat => {
                if let Some(events) = self.parse_chat_fast(event_name, data) {
                    return Ok(events);
                }
            }
            Protocol::Anthropic => {
                if let Some(events) = self.parse_anthropic_fast(event_name, data) {
                    return Ok(events);
                }
            }
            Protocol::Responses => {
                if let Some(events) = self.parse_responses_fast(event_name, data) {
                    return Ok(events);
                }
            }
            Protocol::SystemOne => {}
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

    fn parse_chat_fast(&mut self, event_name: &str, data: &str) -> Option<Vec<BridgeStreamEvent>> {
        if event_name == "error" {
            return None;
        }
        let chunk = serde_json::from_str::<FastChatChunk<'_>>(data).ok()?;
        if chunk.error.is_some() || chunk.usage.is_some() {
            return None;
        }
        if let Some(choices) = chunk.choices.as_ref() {
            for choice in choices {
                if choice.error.is_some() || choice.finish_reason.is_some() {
                    return None;
                }
                if choice
                    .delta
                    .as_ref()
                    .and_then(|delta| delta.tool_calls.as_ref())
                    .is_some()
                {
                    return None;
                }
            }
        }
        let mut events = Vec::with_capacity(4);
        if !self.started {
            if let Some(id) = chunk.id.as_deref().filter(|id| !id.is_empty()) {
                self.started = true;
                events.push(BridgeStreamEvent {
                    kind: "start",
                    response_id: id.to_string(),
                    model: chunk.model.as_deref().unwrap_or_default().to_string(),
                    ..Default::default()
                });
            }
        }
        if let Some(choices) = chunk.choices {
            for choice in choices {
                let Some(delta) = choice.delta else {
                    continue;
                };
                let reasoning = delta
                    .reasoning_content
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .or(delta.reasoning.as_deref())
                    .unwrap_or_default();
                if !reasoning.is_empty() {
                    events.push(BridgeStreamEvent {
                        kind: "reasoning",
                        text: reasoning.to_string(),
                        ..Default::default()
                    });
                }
                let text = delta.content.as_deref().unwrap_or_default();
                if !text.is_empty() {
                    events.push(BridgeStreamEvent {
                        kind: "text",
                        text: text.to_string(),
                        ..Default::default()
                    });
                }
            }
        }
        Some(events)
    }

    fn parse_anthropic_fast(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Option<Vec<BridgeStreamEvent>> {
        if event_name != "content_block_delta" {
            return None;
        }
        let event = serde_json::from_str::<FastAnthropicDeltaEvent<'_>>(data).ok()?;
        let type_name = event
            .event_type
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(event_name);
        if type_name != "content_block_delta" {
            return None;
        }
        let index = event.index;
        let Some(delta) = event.delta else {
            return Some(Vec::new());
        };
        let kind = delta.kind.as_deref().unwrap_or_default();
        match kind {
            "thinking_delta" => Some(vec![BridgeStreamEvent {
                kind: "reasoning",
                text: delta.thinking.as_deref().unwrap_or_default().to_string(),
                ..Default::default()
            }]),
            "signature_delta" => Some(vec![BridgeStreamEvent {
                kind: "reasoning_signature",
                signature: delta.signature.as_deref().unwrap_or_default().to_string(),
                ..Default::default()
            }]),
            "text_delta" => Some(vec![BridgeStreamEvent {
                kind: "text",
                text: delta.text.as_deref().unwrap_or_default().to_string(),
                ..Default::default()
            }]),
            "input_json_delta" => Some(vec![BridgeStreamEvent {
                kind: "tool_delta",
                tool_key: index
                    .as_ref()
                    .map(|index| index.to_string())
                    .unwrap_or_default(),
                text: delta
                    .partial_json
                    .as_deref()
                    .unwrap_or_default()
                    .to_string(),
                ..Default::default()
            }]),
            _ => None,
        }
    }

    fn parse_responses_fast(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Option<Vec<BridgeStreamEvent>> {
        if !matches!(
            event_name,
            "response.output_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.function_call_arguments.delta"
        ) {
            return None;
        }
        let event = serde_json::from_str::<FastResponsesDelta<'_>>(data).ok()?;
        let type_name = event
            .event_type
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(event_name);
        let delta = event.delta.as_deref().unwrap_or_default();
        match type_name {
            "response.output_text.delta" => Some(vec![BridgeStreamEvent {
                kind: "text",
                text: delta.to_string(),
                ..Default::default()
            }]),
            "response.reasoning_summary_text.delta" => {
                let key =
                    responses_fast_tool_key(event.item_id.as_deref(), event.output_index.as_ref());
                self.response_reasoning.insert(key, true);
                Some(vec![BridgeStreamEvent {
                    kind: "reasoning",
                    text: delta.to_string(),
                    ..Default::default()
                }])
            }
            "response.function_call_arguments.delta" => {
                let key =
                    responses_fast_tool_key(event.item_id.as_deref(), event.output_index.as_ref());
                self.response_args.insert(key.clone(), true);
                Some(vec![BridgeStreamEvent {
                    kind: "tool_delta",
                    tool_key: key.clone(),
                    tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                    tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                    text: delta.to_string(),
                    ..Default::default()
                }])
            }
            _ => None,
        }
    }

    fn parse_chat_event(&mut self, event_name: &str, value: &Value) -> Vec<BridgeStreamEvent> {
        let mut events = Vec::with_capacity(4);
        let object = value.as_object();
        if event_name == "error" {
            return vec![BridgeStreamEvent {
                kind: "error",
                error: stream_error_message(value, "upstream Chat stream error"),
                error_type: stream_error_type(value),
                ..Default::default()
            }];
        }
        if let Some(raw_error) = object.and_then(|map| map.get("error")) {
            if !raw_error.is_null() {
                return vec![BridgeStreamEvent {
                    kind: "error",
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
                    kind: "start",
                    response_id: id,
                    model: string_of(value, "model"),
                    ..Default::default()
                });
            }
        }
        if let Some(usage_map) = object
            .and_then(|map| map.get("usage"))
            .and_then(Value::as_object)
        {
            if !usage_map.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "usage",
                    usage: Some(decode_openai_usage(Some(usage_map))),
                    ..Default::default()
                });
            }
        }
        let Some(choices) = object
            .and_then(|map| map.get("choices"))
            .and_then(Value::as_array)
        else {
            return events;
        };
        for raw in choices {
            let delta = raw.as_object().and_then(|map| map.get("delta"));
            let delta_map = delta.and_then(Value::as_object);
            let reasoning = delta_map
                .and_then(|map| map.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .or_else(|| {
                    delta_map
                        .and_then(|map| map.get("reasoning"))
                        .and_then(Value::as_str)
                })
                .unwrap_or_default();
            if !reasoning.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "reasoning",
                    text: reasoning.to_string(),
                    ..Default::default()
                });
            }
            let text = delta_map
                .and_then(|map| map.get("content"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(BridgeStreamEvent {
                    kind: "text",
                    text: text.to_string(),
                    ..Default::default()
                });
            }
            if let Some(calls) = delta_map
                .and_then(|map| map.get("tool_calls"))
                .and_then(Value::as_array)
            {
                for raw_call in calls {
                    let key = raw_call
                        .as_object()
                        .and_then(|map| map.get("index"))
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| string_of(raw_call, "id"));
                    let function = raw_call.as_object().and_then(|map| map.get("function"));
                    if !self.tools.contains_key(&key) {
                        self.tools.insert(key.clone(), false);
                        self.tool_order.push(key.clone());
                    }
                    let id = str_of(raw_call, "id");
                    if !id.is_empty() {
                        self.tool_ids.insert(key.clone(), id.to_string());
                    }
                    let name = function
                        .map(|function| str_of(function, "name"))
                        .unwrap_or_default();
                    if !name.is_empty() {
                        let merged = merge_tool_name(
                            self.tool_names
                                .get(&key)
                                .map(String::as_str)
                                .unwrap_or_default(),
                            name,
                        );
                        self.tool_names.insert(key.clone(), merged);
                    }
                    let arguments = function
                        .map(|function| str_of(function, "arguments"))
                        .unwrap_or_default();
                    if !arguments.is_empty() {
                        let has_name = self
                            .tool_names
                            .get(&key)
                            .map(|name| !name.is_empty())
                            .unwrap_or(false);
                        if !self.tools.get(&key).copied().unwrap_or(false) && has_name {
                            self.tools.insert(key.clone(), true);
                            events.push(BridgeStreamEvent {
                                kind: "tool_start",
                                tool_key: key.clone(),
                                tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                                tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                                ..Default::default()
                            });
                        }
                        events.push(BridgeStreamEvent {
                            kind: "tool_delta",
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            text: arguments.to_string(),
                            ..Default::default()
                        });
                    }
                }
            }
            let stop = string_of(raw, "finish_reason");
            if !stop.is_empty() {
                if is_stream_error_finish(&stop) {
                    events.push(BridgeStreamEvent {
                        kind: "error",
                        error: jsonutil::first_string(&[
                            string_at(raw, &["error", "message"]),
                            "upstream Chat stream failed".into(),
                        ]),
                        error_type: "upstream_error".into(),
                        ..Default::default()
                    });
                    continue;
                }
                for key in self.tool_order.clone() {
                    let has_name = self
                        .tool_names
                        .get(&key)
                        .map(|name| !name.is_empty())
                        .unwrap_or(false);
                    if !self.tools.get(&key).copied().unwrap_or(false) && has_name {
                        self.tools.insert(key.clone(), true);
                        events.push(BridgeStreamEvent {
                            kind: "tool_start",
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                }
                events.push(BridgeStreamEvent {
                    kind: "finish",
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
        let mut type_name = str_of(value, "type");
        if type_name.is_empty() {
            type_name = event_name;
        }
        match type_name {
            "message_start" => {
                let null = Value::Null;
                let message = value
                    .as_object()
                    .and_then(|map| map.get("message"))
                    .unwrap_or(&null);
                let mut events = vec![BridgeStreamEvent {
                    kind: "start",
                    response_id: string_of(message, "id"),
                    model: string_of(message, "model"),
                    ..Default::default()
                }];
                if let Some(usage_map) = message
                    .as_object()
                    .and_then(|map| map.get("usage"))
                    .and_then(Value::as_object)
                {
                    if !usage_map.is_empty() {
                        events.push(BridgeStreamEvent {
                            kind: "usage",
                            usage: Some(decode_anthropic_usage(Some(usage_map))),
                            ..Default::default()
                        });
                    }
                }
                Ok(events)
            }
            "content_block_start" => {
                let null = Value::Null;
                let block = value
                    .as_object()
                    .and_then(|map| map.get("content_block"))
                    .unwrap_or(&null);
                let key = value
                    .as_object()
                    .and_then(|map| map.get("index"))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                match str_of(block, "type") {
                    "thinking" => {
                        let mut events = Vec::new();
                        let thinking = string_of(block, "thinking");
                        if !thinking.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "reasoning",
                                text: thinking,
                                ..Default::default()
                            });
                        }
                        let signature = string_of(block, "signature");
                        if !signature.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "reasoning_signature",
                                signature,
                                ..Default::default()
                            });
                        }
                        Ok(events)
                    }
                    "redacted_thinking" => Ok(vec![BridgeStreamEvent {
                        kind: "reasoning",
                        encrypted: string_of(block, "data"),
                        ..Default::default()
                    }]),
                    "tool_use" => {
                        self.tools.insert(key.clone(), true);
                        Ok(vec![BridgeStreamEvent {
                            kind: "tool_start",
                            tool_key: key,
                            tool_id: string_of(block, "id"),
                            tool_name: string_of(block, "name"),
                            ..Default::default()
                        }])
                    }
                    "text" => {
                        let text = string_of(block, "text");
                        if !text.is_empty() {
                            Ok(vec![BridgeStreamEvent {
                                kind: "text",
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
                let null = Value::Null;
                let delta = value
                    .as_object()
                    .and_then(|map| map.get("delta"))
                    .unwrap_or(&null);
                let key = value
                    .as_object()
                    .and_then(|map| map.get("index"))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                Ok(match str_of(delta, "type") {
                    "thinking_delta" => vec![BridgeStreamEvent {
                        kind: "reasoning",
                        text: string_of(delta, "thinking"),
                        ..Default::default()
                    }],
                    "signature_delta" => vec![BridgeStreamEvent {
                        kind: "reasoning_signature",
                        signature: string_of(delta, "signature"),
                        ..Default::default()
                    }],
                    "text_delta" => vec![BridgeStreamEvent {
                        kind: "text",
                        text: string_of(delta, "text"),
                        ..Default::default()
                    }],
                    "input_json_delta" => vec![BridgeStreamEvent {
                        kind: "tool_delta",
                        tool_key: key,
                        text: string_of(delta, "partial_json"),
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
                            kind: "usage",
                            usage: Some(decode_anthropic_usage(Some(usage_map))),
                            ..Default::default()
                        });
                    }
                }
                let stop = string_at(value, &["delta", "stop_reason"]);
                if !stop.is_empty() {
                    if is_stream_error_finish(&stop) {
                        events.push(BridgeStreamEvent {
                            kind: "error",
                            error: "upstream Anthropic stream failed".into(),
                            error_type: "upstream_error".into(),
                            ..Default::default()
                        });
                        return Ok(events);
                    }
                    events.push(BridgeStreamEvent {
                        kind: "finish",
                        stop,
                        ..Default::default()
                    });
                }
                Ok(events)
            }
            "message_stop" => Ok(vec![BridgeStreamEvent::kind("done")]),
            "error" => Ok(vec![BridgeStreamEvent {
                kind: "error",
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
        let mut type_name = str_of(value, "type");
        if type_name.is_empty() {
            type_name = event_name;
        }
        match type_name {
            "error" => vec![BridgeStreamEvent {
                kind: "error",
                error: stream_error_message(value, "upstream Responses stream error"),
                error_type: stream_error_type(value),
                ..Default::default()
            }],
            "response.created" => {
                let response = value.as_object().and_then(|map| map.get("response"));
                vec![BridgeStreamEvent {
                    kind: "start",
                    response_id: response
                        .map(|response| string_of(response, "id"))
                        .unwrap_or_default(),
                    model: response
                        .map(|response| string_of(response, "model"))
                        .unwrap_or_default(),
                    ..Default::default()
                }]
            }
            "response.output_text.delta" => vec![BridgeStreamEvent {
                kind: "text",
                text: string_of(value, "delta"),
                ..Default::default()
            }],
            "response.reasoning_summary_text.delta" => {
                let key = response_tool_key(value, None);
                self.response_reasoning.insert(key, true);
                vec![BridgeStreamEvent {
                    kind: "reasoning",
                    text: string_of(value, "delta"),
                    ..Default::default()
                }]
            }
            "response.output_item.added" => {
                let null = Value::Null;
                let item = value
                    .as_object()
                    .and_then(|map| map.get("item"))
                    .unwrap_or(&null);
                if str_of(item, "type") == "function_call" {
                    let key = response_tool_key(value, Some(item));
                    self.remember_tool(&key, str_of(item, "call_id"), str_of(item, "name"));
                    if !self
                        .tool_names
                        .get(&key)
                        .map(|name| !name.is_empty())
                        .unwrap_or(false)
                    {
                        self.tools.insert(key.clone(), true);
                        return vec![BridgeStreamEvent {
                            kind: "tool_start",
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
                    kind: "tool_delta",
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
                        kind: "tool_delta",
                        tool_key: key.clone(),
                        tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                        tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                        text: string_of(value, "arguments"),
                        ..Default::default()
                    }];
                }
                Vec::new()
            }
            "response.output_item.done" => {
                let null = Value::Null;
                let item = value
                    .as_object()
                    .and_then(|map| map.get("item"))
                    .unwrap_or(&null);
                if str_of(item, "type") == "reasoning" {
                    let key = response_tool_key(value, Some(item));
                    if self.response_reasoning.get(&key).copied().unwrap_or(false) {
                        return Vec::new();
                    }
                    let blocks = crate::protocol::content::decode_responses_reasoning(item);
                    if let Some(block) = blocks.first() {
                        return vec![BridgeStreamEvent {
                            kind: "reasoning",
                            text: block.text.clone(),
                            encrypted: block.encrypted.clone(),
                            ..Default::default()
                        }];
                    }
                    return Vec::new();
                }
                if str_of(item, "type") == "function_call" {
                    let key = response_tool_key(value, Some(item));
                    self.remember_tool(&key, str_of(item, "call_id"), str_of(item, "name"));
                    let mut events = Vec::new();
                    if !self.tools.get(&key).copied().unwrap_or(false) {
                        self.tools.insert(key.clone(), true);
                        events.push(BridgeStreamEvent {
                            kind: "tool_start",
                            tool_key: key.clone(),
                            tool_id: self.tool_ids.get(&key).cloned().unwrap_or_default(),
                            tool_name: self.tool_names.get(&key).cloned().unwrap_or_default(),
                            ..Default::default()
                        });
                    }
                    if !self.response_args.get(&key).copied().unwrap_or(false) {
                        let arguments = string_of(item, "arguments");
                        if !arguments.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "tool_delta",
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
                let null = Value::Null;
                let response = value
                    .as_object()
                    .and_then(|map| map.get("response"))
                    .unwrap_or(&null);
                let usage_map = response
                    .as_object()
                    .and_then(|map| map.get("usage"))
                    .and_then(Value::as_object);
                if type_name == "response.failed" || str_of(response, "status") == "failed" {
                    let message = jsonutil::first_string(&[
                        string_at(response, &["error", "message"]),
                        string_at(value, &["error", "message"]),
                        "upstream Responses request failed".into(),
                    ]);
                    let mut events = Vec::new();
                    if let Some(usage) = usage_map {
                        if !usage.is_empty() {
                            events.push(BridgeStreamEvent {
                                kind: "usage",
                                usage: Some(decode_openai_usage(Some(usage))),
                                ..Default::default()
                            });
                        }
                    }
                    events.push(BridgeStreamEvent {
                        kind: "error",
                        error: message,
                        error_type: jsonutil::first_string(&[
                            string_at(response, &["error", "code"]),
                            "upstream_error".into(),
                        ]),
                        ..Default::default()
                    });
                    return events;
                }
                let stop = if type_name == "response.incomplete" {
                    canonical_responses_incomplete(&string_at(
                        response,
                        &["incomplete_details", "reason"],
                    ))
                } else {
                    self.responses_completed_stop(response)
                };
                let mut events = Vec::new();
                if let Some(usage) = usage_map {
                    if !usage.is_empty() {
                        events.push(BridgeStreamEvent {
                            kind: "usage",
                            usage: Some(decode_openai_usage(Some(usage))),
                            ..Default::default()
                        });
                    }
                }
                events.push(BridgeStreamEvent {
                    kind: "finish",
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
        if let Some(items) = response
            .as_object()
            .and_then(|map| map.get("output"))
            .and_then(Value::as_array)
        {
            if items
                .iter()
                .any(|raw| str_of(raw, "type") == "function_call")
            {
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

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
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

fn responses_fast_tool_key(item_id: Option<&str>, output_index: Option<&Value>) -> String {
    if let Some(id) = item_id {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    output_index
        .map(|value| value.to_string())
        .unwrap_or_default()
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
    pub wire_name: String,
    pub arguments: String,
    pub index: usize,
    pub anthropic_index: usize,
    pub started: bool,
    pub emitted_arguments: usize,
    pub custom: bool,
    pub deferred: bool,
    pub blocked: bool,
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
                event.kind,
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
        match event.kind {
            "reasoning" => {
                if event.encrypted.is_empty() {
                    if event.text.is_empty() {
                        return Ok(());
                    }
                    self.reasoning.push_str(&event.text);
                    return self.emit_reasoning(&event.text);
                }
                let mut text = event.text.clone();
                self.reasoning_encrypted = event.encrypted.clone();
                if self.target != Protocol::Responses && text.is_empty() {
                    text = crate::protocol::bridge::ANTHROPIC_REDACTED_THINKING_PLACEHOLDER.into();
                }
                if self.target == Protocol::Responses && text.is_empty() {
                    return self.start_reasoning();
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
            "tool_start" | "tool_delta" => {
                let key = self.tool_key(&event.tool_key);
                self.ensure_tool(key.as_ref());
                let needs_resolve = !event.tool_name.is_empty()
                    && self
                        .tools
                        .get(key.as_ref())
                        .map(|tool| tool.wire_name != event.tool_name)
                        .unwrap_or(true);
                let resolved = if needs_resolve {
                    Some(self.renames.resolve(&event.tool_name).0)
                } else {
                    None
                };
                let blocked = {
                    let Some(tool) = self.tools.get_mut(key.as_ref()) else {
                        return Ok(());
                    };
                    if !event.tool_id.is_empty() && tool.id != event.tool_id {
                        tool.id = event.tool_id.clone();
                    }
                    if let Some(resolved) = resolved {
                        tool.wire_name = event.tool_name.clone();
                        tool.name = resolved;
                    }
                    if self.renames.is_blocked_official(&tool.wire_name)
                        || self.renames.is_blocked_official(&tool.name)
                    {
                        tool.blocked = true;
                    }
                    if event.kind == "tool_delta" && !tool.blocked {
                        tool.arguments.push_str(&event.text);
                    }
                    tool.blocked
                };
                if blocked {
                    return Ok(());
                }
                self.start_tool(key.as_ref())?;
                self.emit_pending_tool_arguments(key.as_ref())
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

    fn tool_key<'a>(&self, key: &'a str) -> Cow<'a, str> {
        if key.is_empty() {
            Cow::Owned(format!("tool-{}", self.order.len()))
        } else {
            Cow::Borrowed(key)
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
                .map(|tool| tool.started && !tool.blocked)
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
                push_sse_prefix(&mut self.out, "");
                self.out.push_str("{\"choices\":[{\"delta\":{\"content\":");
                write_json_string(&mut self.out, delta);
                self.out
                    .push_str("},\"finish_reason\":null,\"index\":0}],\"created\":");
                let created = self.created;
                write_i64(&mut self.out, created);
                self.out.push_str(",\"id\":");
                write_prefixed_json_string(&mut self.out, "chatcmpl", &self.id);
                self.out.push_str(",\"model\":");
                write_json_string(&mut self.out, &self.model);
                self.out
                    .push_str(",\"object\":\"chat.completion.chunk\"}\n\n");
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
                let index = self.text_index;
                push_sse_prefix(&mut self.out, "content_block_delta");
                self.out.push_str("{\"delta\":{\"text\":");
                write_json_string(&mut self.out, delta);
                self.out.push_str(",\"type\":\"text_delta\"},\"index\":");
                write_i64(&mut self.out, index as i64);
                self.out.push_str(",\"type\":\"content_block_delta\"}\n\n");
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
                let output_index = self.text_output;
                push_sse_prefix(&mut self.out, "response.output_text.delta");
                self.out.push_str("{\"content_index\":0,\"delta\":");
                write_json_string(&mut self.out, delta);
                self.out.push_str(",\"item_id\":");
                write_json_string(&mut self.out, &self.text_item_id);
                self.out.push_str(",\"output_index\":");
                write_i64(&mut self.out, output_index as i64);
                self.out.push_str(",\"sequence_number\":");
                write_i64(&mut self.out, seq);
                self.out
                    .push_str(",\"type\":\"response.output_text.delta\"}\n\n");
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn emit_reasoning(&mut self, delta: &str) -> Result<()> {
        self.start_reasoning()?;
        match self.target {
            Protocol::Chat => {
                push_sse_prefix(&mut self.out, "");
                self.out
                    .push_str("{\"choices\":[{\"delta\":{\"reasoning_content\":");
                write_json_string(&mut self.out, delta);
                self.out
                    .push_str("},\"finish_reason\":null,\"index\":0}],\"created\":");
                let created = self.created;
                write_i64(&mut self.out, created);
                self.out.push_str(",\"id\":");
                write_prefixed_json_string(&mut self.out, "chatcmpl", &self.id);
                self.out.push_str(",\"model\":");
                write_json_string(&mut self.out, &self.model);
                self.out
                    .push_str(",\"object\":\"chat.completion.chunk\"}\n\n");
            }
            Protocol::Anthropic => {
                let index = self.reasoning_index;
                push_sse_prefix(&mut self.out, "content_block_delta");
                self.out.push_str("{\"delta\":{\"thinking\":");
                write_json_string(&mut self.out, delta);
                self.out
                    .push_str(",\"type\":\"thinking_delta\"},\"index\":");
                write_i64(&mut self.out, index as i64);
                self.out.push_str(",\"type\":\"content_block_delta\"}\n\n");
            }
            Protocol::Responses => {
                let seq = self.next_sequence();
                let output_index = self.reasoning_output;
                push_sse_prefix(&mut self.out, "response.reasoning_summary_text.delta");
                self.out.push_str("{\"delta\":");
                write_json_string(&mut self.out, delta);
                self.out.push_str(",\"item_id\":");
                write_json_string(&mut self.out, &self.reasoning_item_id);
                self.out.push_str(",\"output_index\":");
                write_i64(&mut self.out, output_index as i64);
                self.out.push_str(",\"sequence_number\":");
                write_i64(&mut self.out, seq);
                self.out.push_str(
                    ",\"summary_index\":0,\"type\":\"response.reasoning_summary_text.delta\"}\n\n",
                );
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn emit_reasoning_signature(&mut self, signature: &str) -> Result<()> {
        self.start_reasoning()?;
        match self.target {
            Protocol::Chat => {
                push_sse_prefix(&mut self.out, "");
                self.out
                    .push_str("{\"choices\":[{\"delta\":{\"reasoning_signature\":");
                write_json_string(&mut self.out, signature);
                self.out
                    .push_str("},\"finish_reason\":null,\"index\":0}],\"created\":");
                let created = self.created;
                write_i64(&mut self.out, created);
                self.out.push_str(",\"id\":");
                write_prefixed_json_string(&mut self.out, "chatcmpl", &self.id);
                self.out.push_str(",\"model\":");
                write_json_string(&mut self.out, &self.model);
                self.out
                    .push_str(",\"object\":\"chat.completion.chunk\"}\n\n");
            }
            Protocol::Anthropic => {
                let index = self.reasoning_index;
                push_sse_prefix(&mut self.out, "content_block_delta");
                self.out.push_str("{\"delta\":{\"signature\":");
                write_json_string(&mut self.out, signature);
                self.out
                    .push_str(",\"type\":\"signature_delta\"},\"index\":");
                write_i64(&mut self.out, index as i64);
                self.out.push_str(",\"type\":\"content_block_delta\"}\n\n");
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
        let ready = self
            .tools
            .get(key)
            .map(|tool| !tool.blocked && !tool.started && !tool.name.is_empty())
            .unwrap_or(false);
        if !ready {
            return Ok(());
        }
        let Some(tool) = self.tools.get(key).cloned() else {
            return Ok(());
        };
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
        let custom = self.renames.is_custom(&tool.wire_name);
        let deferred = custom || self.renames.argument_transform(&tool.wire_name).is_some();
        let chat_index = self
            .tools
            .values()
            .filter(|entry| entry.started && !entry.blocked)
            .count();
        let mut tool = tool;
        if self.target == Protocol::Chat {
            tool.index = chat_index;
        }
        if let Some(stored) = self.tools.get_mut(key) {
            stored.started = true;
            stored.custom = custom;
            stored.deferred = deferred;
            if self.target == Protocol::Chat {
                stored.index = chat_index;
            }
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
                item.insert(
                    "type".into(),
                    Value::String(if custom {
                        "custom_tool_call".into()
                    } else {
                        "function_call".into()
                    }),
                );
                item.insert("status".into(), Value::String("in_progress".into()));
                item.insert("call_id".into(), Value::String(tool.id.clone()));
                item.insert("name".into(), Value::String(tool.name.clone()));
                if custom {
                    item.insert("input".into(), Value::String(String::new()));
                } else {
                    item.insert("arguments".into(), Value::String(String::new()));
                }
                if let Some(namespace) = self.renames.namespace(&tool.name) {
                    item.insert("namespace".into(), Value::String(namespace));
                }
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
        let (start, end, target, custom, index, item_id, anthropic_index) = {
            let Some(tool) = self.tools.get(key) else {
                return Ok(());
            };
            if !tool.started
                || tool.blocked
                || tool.deferred
                || tool.emitted_arguments >= tool.arguments.len()
            {
                return Ok(());
            }
            (
                tool.emitted_arguments,
                tool.arguments.len(),
                self.target,
                tool.custom,
                tool.index,
                tool.item_id.clone(),
                tool.anthropic_index,
            )
        };
        if let Some(stored) = self.tools.get_mut(key) {
            stored.emitted_arguments = end;
        }
        let seq = if target == Protocol::Responses && !custom {
            self.next_sequence()
        } else {
            0
        };
        let Some(tool) = self.tools.get(key) else {
            return Ok(());
        };
        let delta = &tool.arguments[start..end];
        if delta.is_empty() {
            return Ok(());
        }
        match target {
            Protocol::Chat => {
                push_sse_prefix(&mut self.out, "");
                self.out.push_str(
                    "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":",
                );
                write_json_string(&mut self.out, delta);
                self.out.push_str("},\"index\":");
                write_i64(&mut self.out, index as i64);
                self.out
                    .push_str("}]},\"finish_reason\":null,\"index\":0}],\"created\":");
                let created = self.created;
                write_i64(&mut self.out, created);
                self.out.push_str(",\"id\":");
                write_prefixed_json_string(&mut self.out, "chatcmpl", &self.id);
                self.out.push_str(",\"model\":");
                write_json_string(&mut self.out, &self.model);
                self.out
                    .push_str(",\"object\":\"chat.completion.chunk\"}\n\n");
            }
            Protocol::Responses => {
                if custom {
                    return Ok(());
                }
                push_sse_prefix(&mut self.out, "response.function_call_arguments.delta");
                self.out.push_str("{\"delta\":");
                write_json_string(&mut self.out, delta);
                self.out.push_str(",\"item_id\":");
                write_json_string(&mut self.out, &item_id);
                self.out.push_str(",\"output_index\":");
                write_i64(&mut self.out, index as i64);
                self.out.push_str(",\"sequence_number\":");
                write_i64(&mut self.out, seq);
                self.out
                    .push_str(",\"type\":\"response.function_call_arguments.delta\"}\n\n");
            }
            Protocol::Anthropic => {
                push_sse_prefix(&mut self.out, "content_block_delta");
                self.out.push_str("{\"delta\":{\"partial_json\":");
                write_json_string(&mut self.out, delta);
                self.out
                    .push_str(",\"type\":\"input_json_delta\"},\"index\":");
                write_i64(&mut self.out, anthropic_index as i64);
                self.out.push_str(",\"type\":\"content_block_delta\"}\n\n");
            }
            Protocol::SystemOne => {}
        }
        Ok(())
    }

    fn flush_deferred_arguments(&mut self, key: &str) -> Result<()> {
        let Some(tool) = self.tools.get(key).cloned() else {
            return Ok(());
        };
        if tool.blocked || !tool.started || !tool.deferred {
            return Ok(());
        }
        let mut arguments = tool.arguments.clone();
        if let Some(transform) = self.renames.argument_transform(&tool.wire_name) {
            if let Ok(rewritten) = transform(&arguments) {
                if !rewritten.is_empty() {
                    arguments = rewritten;
                }
            }
        }
        if let Some(stored) = self.tools.get_mut(key) {
            stored.arguments = arguments;
            stored.deferred = false;
            stored.emitted_arguments = 0;
        }
        self.emit_pending_tool_arguments(key)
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
        for key in self.order.clone() {
            self.flush_deferred_arguments(&key)?;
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
                        if tool.blocked {
                            continue;
                        }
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
            if self
                .tools
                .get(&key)
                .map(|tool| tool.blocked)
                .unwrap_or(true)
            {
                continue;
            }
            self.start_tool(&key)?;
            let Some(tool) = self.tools.get(&key).cloned() else {
                continue;
            };
            let mut arguments = tool.arguments.clone();
            if arguments.is_empty() {
                arguments = "{}".into();
            }
            if tool.custom {
                self.emit_pending_tool_arguments(&key)?;
                let input = crate::protocol::response::freeform_tool_input(&arguments);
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
                if let Some(namespace) = self.renames.namespace(&tool.name) {
                    item.insert("namespace".into(), Value::String(namespace));
                }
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
            if let Some(namespace) = self.renames.namespace(&tool.name) {
                item.insert("namespace".into(), Value::String(namespace));
            }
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

fn push_sse_prefix(out: &mut String, event_name: &str) {
    if !event_name.is_empty() {
        out.push_str("event: ");
        out.push_str(event_name);
        out.push('\n');
    }
    out.push_str("data: ");
}

fn write_json_escaped(out: &mut String, value: &str) {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        let escape = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0c => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            byte if byte < 0x20 => "",
            _ => continue,
        };
        if index > start {
            out.push_str(&value[start..index]);
        }
        if escape.is_empty() {
            let _ = write!(out, "\\u{:04x}", byte);
        } else {
            out.push_str(escape);
        }
        start = index + 1;
    }
    if start < bytes.len() {
        out.push_str(&value[start..]);
    }
}

fn write_json_string(out: &mut String, value: &str) {
    out.push('"');
    write_json_escaped(out, value);
    out.push('"');
}

fn write_i64(out: &mut String, value: i64) {
    if value == 0 {
        out.push('0');
        return;
    }
    let mut number = value.unsigned_abs();
    let mut buffer = [0u8; 20];
    let mut index = buffer.len();
    while number > 0 {
        index -= 1;
        buffer[index] = b'0' + (number % 10) as u8;
        number /= 10;
    }
    if value < 0 {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&buffer[index..]).unwrap_or_default());
}

fn stripped_id(id: &str) -> &str {
    let mut current = id;
    for prefix in ["chatcmpl_", "resp_", "msg_"] {
        if let Some(rest) = current.strip_prefix(prefix) {
            current = rest;
        }
    }
    current
}

fn write_prefixed_json_string(out: &mut String, prefix: &str, id: &str) {
    if id.starts_with(prefix) && id.as_bytes().get(prefix.len()) == Some(&b'_') {
        write_json_string(out, id);
        return;
    }
    out.push('"');
    out.push_str(prefix);
    out.push('_');
    write_json_escaped(out, stripped_id(id));
    out.push('"');
}

/// Visits complete SSE frames in `input` without allocating single-line payloads.
pub fn visit_sse_frames<'a>(input: &'a str, mut visit: impl FnMut(&'a str, Cow<'a, str>) -> bool) {
    let mut event = "";
    let mut data: Option<Cow<'a, str>> = None;
    for raw_line in input.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            if let Some(payload) = data.take() {
                if !visit(event, payload) {
                    return;
                }
            }
            event = "";
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.trim_start();
            data = match data.take() {
                Some(Cow::Borrowed(existing)) => {
                    let mut combined = String::with_capacity(existing.len() + 1 + rest.len());
                    combined.push_str(existing);
                    combined.push('\n');
                    combined.push_str(rest);
                    Some(Cow::Owned(combined))
                }
                Some(Cow::Owned(mut existing)) => {
                    existing.push('\n');
                    existing.push_str(rest);
                    Some(Cow::Owned(existing))
                }
                None => Some(Cow::Borrowed(rest)),
            };
        }
    }
    if let Some(payload) = data {
        let _ = visit(event, payload);
    }
}

/// Splits a complete SSE payload into `(event, data)` frames.
pub fn split_sse_frames(input: &str) -> Vec<(String, String)> {
    let mut frames = Vec::new();
    visit_sse_frames(input, |event, data| {
        frames.push((event.to_string(), data.into_owned()));
        true
    });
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
    for (event_name, payload) in split_sse_frames(&text) {
        let events = match parser.parse(&event_name, &payload) {
            Ok(events) => events,
            Err(error) => {
                let _ = emitter.emit(&BridgeStreamEvent {
                    kind: "error",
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
            kind: "error",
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
    for (event_name, payload) in split_sse_frames(&text) {
        let events = parser.parse(&event_name, &payload)?;
        for event in events {
            match event.kind {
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
    for (event_name, payload) in split_sse_frames(&text) {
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
