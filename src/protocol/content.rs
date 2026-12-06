//! Content-block decoding and encoding for the bridge model.

use crate::identity;
use crate::jsonutil::{self, JMap};
use crate::protocol::bridge::{
    as_slice, map_at, string_at, string_of, BridgeBlock, BridgeToolChoice,
};
pub use crate::protocol::bridge::{
    bridge_blocks_text, chat_response_format, responses_text_format,
};
use anyhow::{bail, Result};
use serde_json::Value;

/// Decodes Chat or Responses content into bridge blocks.
pub fn decode_openai_blocks_checked(value: &Value) -> Result<Vec<BridgeBlock>> {
    match value {
        Value::String(text) => {
            if text.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![BridgeBlock::text(text.clone())])
            }
        }
        Value::Object(_) => decode_openai_blocks_checked(&Value::Array(vec![value.clone()])),
        Value::Array(items) => {
            let mut blocks = Vec::with_capacity(items.len());
            for raw in items {
                let Some(part) = raw.as_object() else {
                    bail!("OpenAI content block must be an object");
                };
                match string_of(raw, "type").as_str() {
                    "text" | "input_text" | "output_text" => {
                        blocks.push(BridgeBlock::text(string_of(raw, "text")));
                    }
                    "image_url" => {
                        let url = jsonutil::first_string(&[
                            string_at(raw, &["image_url", "url"]),
                            string_of(raw, "image_url"),
                        ]);
                        blocks.push(BridgeBlock {
                            kind: "image".into(),
                            url,
                            ..Default::default()
                        });
                    }
                    "input_image" => {
                        blocks.push(BridgeBlock {
                            kind: "image".into(),
                            url: string_of(raw, "image_url"),
                            ..Default::default()
                        });
                    }
                    "file" | "input_file" => {
                        let file = part.get("file").and_then(Value::as_object);
                        let file_id = jsonutil::first_string(&[
                            string_of(raw, "file_id"),
                            file.map(|map| {
                                map.get("file_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default()
                            .to_string(),
                        ]);
                        let filename = jsonutil::first_string(&[
                            string_of(raw, "filename"),
                            file.map(|map| {
                                map.get("filename")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default()
                            .to_string(),
                        ]);
                        let media_type = jsonutil::first_string(&[
                            string_of(raw, "media_type"),
                            file.map(|map| {
                                map.get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default()
                            .to_string(),
                        ]);
                        let data = jsonutil::first_string(&[
                            string_of(raw, "file_data"),
                            file.map(|map| {
                                map.get("file_data")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default()
                            .to_string(),
                        ]);
                        blocks.push(BridgeBlock {
                            kind: "file".into(),
                            file_id,
                            filename,
                            media_type,
                            data,
                            ..Default::default()
                        });
                    }
                    other => bail!("unsupported OpenAI content block type {other:?}"),
                }
            }
            Ok(blocks)
        }
        Value::Null => Ok(Vec::new()),
        _ => bail!("unsupported OpenAI content value"),
    }
}

/// Decodes Anthropic content into bridge blocks.
pub fn decode_anthropic_blocks_checked(value: &Value) -> Result<Vec<BridgeBlock>> {
    if let Some(text) = value.as_str() {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![BridgeBlock::text(text)]);
    }
    let mut blocks = Vec::new();
    for raw in as_slice(value) {
        let Some(_part) = raw.as_object() else {
            bail!("Anthropic content block must be an object");
        };
        match string_of(&raw, "type").as_str() {
            "thinking" => blocks.push(BridgeBlock {
                kind: "reasoning".into(),
                text: string_of(&raw, "thinking"),
                signature: string_of(&raw, "signature"),
                ..Default::default()
            }),
            "redacted_thinking" => blocks.push(BridgeBlock {
                kind: "reasoning".into(),
                encrypted: string_of(&raw, "data"),
                ..Default::default()
            }),
            "text" => blocks.push(BridgeBlock::text(string_of(&raw, "text"))),
            "image" => {
                let source = map_at(&raw, &["source"]).cloned().unwrap_or_default();
                if source.get("type").and_then(Value::as_str) == Some("url") {
                    blocks.push(BridgeBlock {
                        kind: "image".into(),
                        url: source
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        ..Default::default()
                    });
                } else {
                    blocks.push(BridgeBlock {
                        kind: "image".into(),
                        media_type: source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        data: source
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        ..Default::default()
                    });
                }
            }
            "document" => {
                let source = map_at(&raw, &["source"]).cloned().unwrap_or_default();
                if source.get("type").and_then(Value::as_str) == Some("text") {
                    let text = jsonutil::first_string(&[
                        source
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        source
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    ]);
                    blocks.push(BridgeBlock::text(text));
                    continue;
                }
                blocks.push(BridgeBlock {
                    kind: "file".into(),
                    url: source
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    media_type: source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    data: jsonutil::first_string(&[
                        source
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        source
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    ]),
                    filename: string_of(&raw, "title"),
                    ..Default::default()
                });
            }
            "tool_use" => blocks.push(BridgeBlock {
                kind: "tool_call".into(),
                id: string_of(&raw, "id"),
                name: string_of(&raw, "name"),
                arguments: raw.as_object().and_then(|map| map.get("input")).cloned(),
                ..Default::default()
            }),
            "tool_result" => blocks.push(BridgeBlock {
                kind: "tool_result".into(),
                call_id: string_of(&raw, "tool_use_id"),
                result: crate::protocol::bridge::ToolResult::Raw(
                    raw.as_object()
                        .and_then(|map| map.get("content"))
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                is_error: raw
                    .as_object()
                    .and_then(|map| map.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ..Default::default()
            }),
            other => bail!("unsupported Anthropic content block type {other:?}"),
        }
    }
    Ok(blocks)
}

/// Reads a Chat message's reasoning into one block.
pub fn decode_chat_reasoning(message: &Value) -> Vec<BridgeBlock> {
    let Some(object) = message.as_object() else {
        return Vec::new();
    };
    let value = object
        .get("reasoning_content")
        .or_else(|| object.get("reasoning"));
    let Some(text) = value.and_then(Value::as_str) else {
        return Vec::new();
    };
    vec![BridgeBlock {
        kind: "reasoning".into(),
        text: text.to_string(),
        signature: string_of(message, "reasoning_signature"),
        ..Default::default()
    }]
}

/// Folds a Responses reasoning item into one block.
pub fn decode_responses_reasoning(item: &Value) -> Vec<BridgeBlock> {
    let mut text = String::new();
    for raw in as_slice(
        item.as_object()
            .and_then(|map| map.get("summary"))
            .unwrap_or(&Value::Null),
    ) {
        text.push_str(&string_of(&raw, "text"));
    }
    if let Some(content) = item.as_object().and_then(|map| map.get("content")) {
        for raw in as_slice(content) {
            text.push_str(&string_of(&raw, "text"));
        }
    }
    let encrypted = string_of(item, "encrypted_content");
    if text.is_empty() && encrypted.is_empty() {
        return Vec::new();
    }
    vec![BridgeBlock {
        kind: "reasoning".into(),
        id: string_of(item, "id"),
        text,
        encrypted,
        ..Default::default()
    }]
}

/// Renders a reasoning block for a Responses request body.
pub fn encode_responses_reasoning_input(block: &BridgeBlock) -> Option<Value> {
    if block.id.is_empty() && block.encrypted.is_empty() {
        return None;
    }
    Some(encode_responses_reasoning(block, false))
}

/// Renders a reasoning block as a Responses reasoning item.
pub fn encode_responses_reasoning(block: &BridgeBlock, completed: bool) -> Value {
    let id = if block.id.is_empty() {
        identity::random_id("rs", 12)
    } else {
        block.id.clone()
    };
    let summary = if block.text.is_empty() {
        Vec::new()
    } else {
        vec![jsonutil::parse_json_or_string(&format!(
            "{{\"type\":\"summary_text\",\"text\":{}}}",
            serde_json::to_string(&block.text).unwrap_or_else(|_| "\"\"".into())
        ))]
    };
    let mut item = JMap::new();
    item.insert("id".into(), Value::String(id));
    item.insert("type".into(), Value::String("reasoning".into()));
    item.insert("summary".into(), Value::Array(summary));
    if !block.encrypted.is_empty() {
        item.insert(
            "encrypted_content".into(),
            Value::String(block.encrypted.clone()),
        );
    }
    if completed {
        item.insert("status".into(), Value::String("completed".into()));
    }
    Value::Object(item)
}

/// Joins reasoning blocks into Chat's single reasoning_content text.
pub fn bridge_reasoning_text(blocks: &[BridgeBlock]) -> Option<String> {
    if blocks.is_empty() {
        return None;
    }
    let mut text = String::new();
    for block in blocks {
        if !block.text.is_empty() {
            text.push_str(&block.text);
        } else if !block.encrypted.is_empty() {
            text.push_str(crate::protocol::bridge::ANTHROPIC_REDACTED_THINKING_PLACEHOLDER);
        }
    }
    Some(text)
}

/// Returns the signature of the last signed reasoning block.
pub fn bridge_reasoning_signature(blocks: &[BridgeBlock]) -> String {
    for block in blocks.iter().rev() {
        if !block.signature.is_empty() {
            return block.signature.clone();
        }
    }
    String::new()
}

/// Renders blocks as Chat message content.
pub fn encode_chat_blocks(blocks: &[BridgeBlock]) -> Value {
    if blocks.len() == 1 && blocks[0].kind == "text" {
        return Value::String(blocks[0].text.clone());
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.kind.as_str() {
            "text" => parts.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"text\",\"text\":{}}}",
                serde_json::to_string(&block.text).unwrap_or_else(|_| "\"\"".into())
            ))),
            "image" => {
                let mut url = block.url.clone();
                if url.is_empty() && !block.data.is_empty() {
                    url = format!("data:{};base64,{}", block.media_type, block.data);
                }
                parts.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"image_url\",\"image_url\":{{\"url\":{}}}}}",
                    serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".into())
                )));
            }
            "file" => {
                let mut file = JMap::new();
                jsonutil::put(&mut file, "file_id", Value::String(block.file_id.clone()));
                jsonutil::put(&mut file, "file_data", Value::String(block.data.clone()));
                jsonutil::put(&mut file, "filename", Value::String(block.filename.clone()));
                parts.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"file\",\"file\":{}}}",
                    serde_json::to_string(&file).unwrap_or_else(|_| "{}".into())
                )));
            }
            _ => {}
        }
    }
    Value::Array(parts)
}

/// Renders blocks as Anthropic content blocks.
pub fn encode_anthropic_blocks(blocks: &[BridgeBlock]) -> Vec<Value> {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.kind.as_str() {
            "text" => parts.push(jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"text\",\"text\":{}}}",
                serde_json::to_string(&block.text).unwrap_or_else(|_| "\"\"".into())
            ))),
            "image" => {
                if !block.url.is_empty() {
                    parts.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"image\",\"source\":{{\"type\":\"url\",\"url\":{}}}}}",
                        serde_json::to_string(&block.url).unwrap_or_else(|_| "\"\"".into())
                    )));
                } else {
                    parts.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"image\",\"source\":{{\"type\":\"base64\",\"media_type\":{},\"data\":{}}}}}",
                        serde_json::to_string(&block.media_type).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&block.data).unwrap_or_else(|_| "\"\"".into())
                    )));
                }
            }
            "file" => {
                let source = if !block.url.is_empty() {
                    Some(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"url\",\"url\":{}}}",
                        serde_json::to_string(&block.url).unwrap_or_else(|_| "\"\"".into())
                    )))
                } else if !block.data.is_empty() {
                    let media = jsonutil::first_string(&[
                        block.media_type.clone(),
                        "application/octet-stream".into(),
                    ]);
                    Some(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"base64\",\"media_type\":{},\"data\":{}}}",
                        serde_json::to_string(&media).unwrap_or_else(|_| "\"\"".into()),
                        serde_json::to_string(&block.data).unwrap_or_else(|_| "\"\"".into())
                    )))
                } else {
                    None
                };
                if let Some(source) = source {
                    let mut part = JMap::new();
                    part.insert("type".into(), Value::String("document".into()));
                    part.insert("source".into(), source);
                    jsonutil::put(&mut part, "title", Value::String(block.filename.clone()));
                    parts.push(Value::Object(part));
                }
            }
            "tool_call" => {
                let input = block
                    .arguments
                    .clone()
                    .or_else(|| {
                        if block.arguments_json.is_empty() {
                            None
                        } else {
                            Some(jsonutil::parse_json_or_string(&block.arguments_json))
                        }
                    })
                    .unwrap_or(Value::Null);
                parts.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"tool_use\",\"id\":{},\"name\":{},\"input\":{}}}",
                    serde_json::to_string(&block.id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&block.name).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&input).unwrap_or_else(|_| "null".into())
                )));
            }
            "tool_result" => {
                let content = match &block.result {
                    crate::protocol::bridge::ToolResult::Blocks(blocks) => {
                        Value::Array(encode_anthropic_blocks(blocks))
                    }
                    crate::protocol::bridge::ToolResult::Raw(value) => value.clone(),
                };
                parts.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"tool_result\",\"tool_use_id\":{},\"content\":{},\"is_error\":{}}}",
                    serde_json::to_string(&block.call_id).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&content).unwrap_or_else(|_| "null".into()),
                    if block.is_error { "true" } else { "false" }
                )));
            }
            "reasoning" => {
                if !block.encrypted.is_empty() {
                    parts.push(jsonutil::parse_json_or_string(&format!(
                        "{{\"type\":\"redacted_thinking\",\"data\":{}}}",
                        serde_json::to_string(&block.encrypted).unwrap_or_else(|_| "\"\"".into())
                    )));
                    continue;
                }
                parts.push(jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"thinking\",\"thinking\":{},\"signature\":{}}}",
                    serde_json::to_string(&block.text).unwrap_or_else(|_| "\"\"".into()),
                    serde_json::to_string(&block.signature).unwrap_or_else(|_| "\"\"".into())
                )));
            }
            _ => {}
        }
    }
    parts
}

/// Returns a tool call's arguments as JSON text.
pub fn bridge_arguments_json(block: &BridgeBlock) -> String {
    if !block.arguments_json.is_empty() {
        return block.arguments_json.clone();
    }
    let Some(arguments) = &block.arguments else {
        return "{}".into();
    };
    serde_json::to_string(arguments).unwrap_or_else(|_| "{}".into())
}

/// Flattens a tool result into a string.
pub fn bridge_tool_result_content(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    if let Value::Array(parts) = value {
        let mut text = String::new();
        let mut all_text = true;
        for raw in parts {
            if raw.as_object().is_none() || string_of(raw, "type") != "text" {
                all_text = false;
                break;
            }
            text.push_str(&string_of(raw, "text"));
        }
        if all_text {
            return text;
        }
    }
    serde_json::to_string(value).unwrap_or_default()
}

pub fn decode_chat_tool_choice(value: &Value) -> BridgeToolChoice {
    if let Some(mode) = value.as_str() {
        return BridgeToolChoice {
            mode: mode.to_string(),
            ..Default::default()
        };
    }
    let Some(_object) = value.as_object() else {
        return BridgeToolChoice::default();
    };
    if string_of(value, "type") == "function" {
        return BridgeToolChoice {
            mode: "named".into(),
            name: string_at(value, &["function", "name"]),
        };
    }
    BridgeToolChoice::default()
}

pub fn decode_responses_tool_choice(value: &Value) -> BridgeToolChoice {
    if let Some(mode) = value.as_str() {
        return BridgeToolChoice {
            mode: mode.to_string(),
            ..Default::default()
        };
    }
    match string_of(value, "type").as_str() {
        "function" | "custom" => BridgeToolChoice {
            mode: "named".into(),
            name: string_of(value, "name"),
        },
        _ => BridgeToolChoice::default(),
    }
}

pub fn decode_anthropic_tool_choice(value: &Value) -> BridgeToolChoice {
    if let Some(mode) = value.as_str() {
        let mut mode = mode.to_string();
        if mode == "required" {
            mode = "any".into();
        }
        return decode_anthropic_tool_choice(&jsonutil::parse_json_or_string(&format!(
            "{{\"type\":{}}}",
            serde_json::to_string(&mode).unwrap_or_else(|_| "\"\"".into())
        )));
    }
    match string_of(value, "type").as_str() {
        "auto" => BridgeToolChoice {
            mode: "auto".into(),
            ..Default::default()
        },
        "none" => BridgeToolChoice {
            mode: "none".into(),
            ..Default::default()
        },
        "any" => BridgeToolChoice {
            mode: "required".into(),
            ..Default::default()
        },
        "tool" => BridgeToolChoice {
            mode: "named".into(),
            name: string_of(value, "name"),
        },
        _ => BridgeToolChoice::default(),
    }
}

pub fn encode_chat_tool_choice(choice: &BridgeToolChoice) -> Value {
    match choice.mode.as_str() {
        "named" => jsonutil::parse_json_or_string(&format!(
            "{{\"type\":\"function\",\"function\":{{\"name\":{}}}}}",
            serde_json::to_string(&choice.name).unwrap_or_else(|_| "\"\"".into())
        )),
        "auto" | "none" | "required" => Value::String(choice.mode.clone()),
        _ => Value::Null,
    }
}

pub fn encode_responses_tool_choice(choice: &BridgeToolChoice) -> Value {
    match choice.mode.as_str() {
        "named" => jsonutil::parse_json_or_string(&format!(
            "{{\"type\":\"function\",\"name\":{}}}",
            serde_json::to_string(&choice.name).unwrap_or_else(|_| "\"\"".into())
        )),
        "auto" | "none" | "required" => Value::String(choice.mode.clone()),
        _ => Value::Null,
    }
}

pub fn encode_anthropic_tool_choice(choice: &BridgeToolChoice) -> Value {
    match choice.mode.as_str() {
        "named" => jsonutil::parse_json_or_string(&format!(
            "{{\"type\":\"tool\",\"name\":{}}}",
            serde_json::to_string(&choice.name).unwrap_or_else(|_| "\"\"".into())
        )),
        "required" => jsonutil::parse_json_or_string(r#"{"type":"any"}"#),
        "auto" => Value::String("auto".into()),
        _ => Value::Null,
    }
}

pub fn custom_tool_schema(name: &str) -> Value {
    jsonutil::parse_json_or_string(&format!(
        "{{\"type\":\"object\",\"properties\":{{\"input\":{{\"type\":\"string\",\"description\":{}}}}},\"required\":[\"input\"],\"additionalProperties\":false}}",
        serde_json::to_string(&format!("The complete freeform input for {name}."))
            .unwrap_or_else(|_| "\"\"".into())
    ))
}

pub fn custom_tool_call_arguments(input: &Value) -> String {
    if input.is_null() {
        return "{}".into();
    }
    serde_json::to_string(&jsonutil::parse_json_or_string(&format!(
        "{{\"input\":{}}}",
        serde_json::to_string(input).unwrap_or_else(|_| "null".into())
    )))
    .unwrap_or_else(|_| "{}".into())
}

pub fn append_bridge_block(
    messages: &mut Vec<crate::protocol::bridge::BridgeMessage>,
    role: &str,
    blocks: Vec<BridgeBlock>,
) {
    if let Some(last) = messages.last_mut() {
        if last.role == role && (role == "assistant" || bridge_blocks_only_tools(&last.blocks)) {
            last.blocks.extend(blocks);
            return;
        }
    }
    messages.push(crate::protocol::bridge::BridgeMessage {
        role: role.to_string(),
        blocks,
    });
}

pub fn bridge_blocks_only_tools(blocks: &[BridgeBlock]) -> bool {
    if blocks.is_empty() {
        return false;
    }
    blocks
        .iter()
        .all(|block| block.kind == "tool_call" || block.kind == "tool_result")
}
