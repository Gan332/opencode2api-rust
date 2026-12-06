//! The protocol-neutral bridge model shared by every request, response and
//! stream conversion, plus the reasoning-effort projections each protocol
//! needs.

use crate::jsonutil::{self, JMap};
pub use crate::protocol::Usage;
use serde_json::Value;

pub const TOOL_REASONING_PLACEHOLDER: &str = "tool call";
pub const ANTHROPIC_REDACTED_THINKING_PLACEHOLDER: &str = "[redacted thinking]";

pub const REASONING_VENDOR_HINTS: [&str; 5] =
    ["moonshot", "kimi", "deepseek", "mimo", "xiaomimimo"];

pub fn obj(value: &Value) -> Option<&JMap> {
    value.as_object()
}

pub fn obj_mut(value: &mut Value) -> Option<&mut JMap> {
    value.as_object_mut()
}

pub fn string_of(value: &Value, key: &str) -> String {
    value
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub fn int_of(value: &Value, key: &str) -> i64 {
    match value.as_object().and_then(|map| map.get(key)) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

pub fn bool_of(value: &Value, key: &str) -> bool {
    value
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn value_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for key in path {
        current = current.as_object()?.get(*key)?;
    }
    Some(current)
}

pub fn string_at(value: &Value, path: &[&str]) -> String {
    value_at(value, path)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub fn int_at(value: &Value, path: &[&str]) -> i64 {
    match value_at(value, path) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

pub fn bool_at(value: &Value, path: &[&str]) -> bool {
    value_at(value, path)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn map_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a JMap> {
    value_at(value, path).and_then(Value::as_object)
}

pub fn slice_at(value: &Value, path: &[&str]) -> Vec<Value> {
    match value_at(value, path) {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![other.clone()],
    }
}

pub fn as_slice(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

pub fn first_non_null(values: Vec<Value>) -> Value {
    values
        .into_iter()
        .find(|value| !value.is_null())
        .unwrap_or(Value::Null)
}

pub fn first_non_zero(values: &[i64]) -> i64 {
    values
        .iter()
        .copied()
        .find(|value| *value != 0)
        .unwrap_or(0)
}

/// One content block of the protocol-neutral bridge model.
#[derive(Clone, Debug, Default)]
pub struct BridgeBlock {
    pub kind: String,
    pub text: String,
    pub signature: String,
    pub encrypted: String,
    pub url: String,
    pub media_type: String,
    pub data: String,
    pub file_id: String,
    pub filename: String,
    pub id: String,
    pub name: String,
    pub arguments: Option<Value>,
    pub arguments_json: String,
    pub call_id: String,
    pub result: ToolResult,
    pub is_error: bool,
}

/// A tool result is either the client's raw content or blocks parsed out of an
/// image-bearing result by `decode_tool_images`.
#[derive(Clone, Debug)]
pub enum ToolResult {
    Raw(Value),
    Blocks(Vec<BridgeBlock>),
}

impl Default for ToolResult {
    fn default() -> Self {
        Self::Raw(Value::Null)
    }
}

impl ToolResult {
    pub fn raw(&self) -> Value {
        match self {
            Self::Raw(value) => value.clone(),
            Self::Blocks(_) => Value::Null,
        }
    }

    pub fn blocks(&self) -> Option<&Vec<BridgeBlock>> {
        match self {
            Self::Blocks(blocks) => Some(blocks),
            Self::Raw(_) => None,
        }
    }
}

fn block(kind: &str) -> BridgeBlock {
    BridgeBlock {
        kind: kind.to_string(),
        ..Default::default()
    }
}

impl BridgeBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..block("text")
        }
    }

    pub fn reasoning() -> Self {
        block("reasoning")
    }

    pub fn tool_call() -> Self {
        block("tool_call")
    }

    pub fn tool_result() -> Self {
        block("tool_result")
    }
}

#[derive(Clone, Debug, Default)]
pub struct BridgeMessage {
    pub role: String,
    pub blocks: Vec<BridgeBlock>,
}

#[derive(Clone, Debug, Default)]
pub struct BridgeTool {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub strict: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BridgeToolChoice {
    pub mode: String,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub struct BridgeRequest {
    pub model: String,
    pub system: Vec<BridgeBlock>,
    pub developer: Vec<BridgeBlock>,
    pub messages: Vec<BridgeMessage>,
    pub tools: Vec<BridgeTool>,
    pub tool_choice: BridgeToolChoice,
    pub stream: bool,
    pub temperature: Value,
    pub top_p: Value,
    pub max_tokens: Value,
    pub stop: Value,
    pub reasoning: Value,
    pub metadata: Value,
    pub response_format: Value,
    pub parallel_tool_calls: Value,
    pub frequency_penalty: Value,
    pub presence_penalty: Value,
    pub seed: Value,
    pub prompt_cache_key: Value,
    pub safety_identifier: Value,
    pub service_tier: Value,
    pub store: Value,
}

#[derive(Clone, Debug, Default)]
pub struct BridgeResponse {
    pub id: String,
    pub model: String,
    pub text: String,
    pub reasoning: Vec<BridgeBlock>,
    pub tools: Vec<BridgeBlock>,
    pub stop: String,
    pub error: String,
    pub usage: Usage,
    pub created: i64,
}

/// Projects a bridge-level reasoning value onto Chat's `reasoning_effort`.
/// `Value::Null` means the field is omitted.
pub fn reasoning_effort(value: &Value) -> Value {
    if let Some(object) = value.as_object() {
        if string_of(value, "type") == "disabled" {
            return Value::String("none".into());
        }
        if let Some((effort, _)) = explicit_effort(object) {
            return effort;
        }
        match string_of(value, "type").as_str() {
            "enabled" | "adaptive" => {
                return Value::String(
                    effort_for_thinking_budget(int_of(value, "budget_tokens")).into(),
                )
            }
            _ => {
                if let Some((effort, _)) =
                    normalize_effort_value(object.get("type").cloned().unwrap_or(Value::Null))
                {
                    return effort;
                }
                return object.get("type").cloned().unwrap_or(Value::Null);
            }
        }
    }
    if let Some((effort, _)) = normalize_effort_value(value.clone()) {
        return effort;
    }
    value.clone()
}

pub fn reasoning_disabled(value: &Value) -> bool {
    matches!(reasoning_effort(value), Value::String(ref text) if text == "none")
}

fn explicit_effort(object: &JMap) -> Option<(Value, bool)> {
    for key in ["effort", "reasoning_effort"] {
        if let Some(value) = object.get(key) {
            if let Some((effort, true)) = normalize_effort_value(value.clone()) {
                return Some((effort, true));
            }
        }
    }
    None
}

fn normalize_effort_value(value: Value) -> Option<(Value, bool)> {
    let text = value.as_str()?;
    match text.trim().to_ascii_lowercase().as_str() {
        "none" | "disabled" => Some((Value::String("none".into()), true)),
        "" => Some((Value::Null, false)),
        _ => Some((Value::String(text.to_string()), true)),
    }
}

/// Maps a bridge-level reasoning value onto Anthropic's `thinking` block and
/// `output_config`.
pub fn anthropic_thinking(value: &Value) -> (Value, Value) {
    if value.is_null() {
        return (Value::Null, Value::Null);
    }
    if reasoning_disabled(value) {
        return (
            jsonutil::parse_json_or_string(r#"{"type":"disabled"}"#),
            Value::Null,
        );
    }
    let mut budget = 0i64;
    if let Some(object) = value.as_object() {
        let kind = string_of(value, "type");
        budget = int_of(value, "budget_tokens");
        if let Some((effort, stated)) = explicit_effort(object) {
            if !stated || effort.is_null() {
                return (Value::Null, Value::Null);
            }
            if effort == Value::String("none".into()) {
                return (Value::Null, Value::Null);
            }
            return (
                thinking_for(&effort, budget),
                jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
                )),
            );
        }
        if kind == "disabled" {
            return (Value::Null, Value::Null);
        }
        if kind == "enabled" || kind == "adaptive" {
            let effort = Value::String(effort_for_thinking_budget(budget).into());
            return (
                thinking_for(&effort, budget),
                jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
                )),
            );
        }
        if let Some((effort, stated)) =
            normalize_effort_value(object.get("type").cloned().unwrap_or(Value::Null))
        {
            if !stated || effort.is_null() || effort == Value::String("none".into()) {
                return (Value::Null, Value::Null);
            }
            return (
                thinking_for(&effort, budget),
                jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
                )),
            );
        }
        if budget > 0 {
            let effort = Value::String(effort_for_thinking_budget(budget).into());
            return (
                thinking_for(&effort, budget),
                jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
                )),
            );
        }
        let carried = object.get("type").cloned().unwrap_or(Value::Null);
        return anthropic_thinking(&carried);
    }
    let Some((effort, stated)) = normalize_effort_value(value.clone()) else {
        if let Some(number) = numeric_value(value) {
            if number <= 0 {
                return (Value::Null, Value::Null);
            }
            let level = Value::String(effort_for_thinking_budget(number).into());
            return (
                thinking_for(&level, number),
                jsonutil::parse_json_or_string(&format!(
                    "{{\"effort\":{}}}",
                    serde_json::to_string(&level).unwrap_or_else(|_| "\"\"".into())
                )),
            );
        }
        return (Value::Null, Value::Null);
    };
    if !stated || effort.is_null() || effort == Value::String("none".into()) {
        return (Value::Null, Value::Null);
    }
    (
        thinking_for(&effort, budget),
        jsonutil::parse_json_or_string(&format!(
            "{{\"effort\":{}}}",
            serde_json::to_string(&effort).unwrap_or_else(|_| "\"\"".into())
        )),
    )
}

fn thinking_for(effort: &Value, budget: i64) -> Value {
    let mut budget = budget;
    if budget <= 0 {
        budget = budget_for_effort(effort);
    }
    jsonutil::parse_json_or_string(&format!(
        "{{\"type\":\"enabled\",\"budget_tokens\":{budget}}}"
    ))
}

/// The thinking budget a bridge-level reasoning value names, or 0.
pub fn reasoning_budget(value: &Value) -> i64 {
    let Some(object) = value.as_object() else {
        return 0;
    };
    let budget = int_of(value, "budget_tokens");
    if budget > 0 {
        return budget;
    }
    if explicit_effort(object).is_none() {
        return 0;
    }
    numeric_value(
        object
            .get("reasoning_budget_tokens")
            .unwrap_or(&Value::Null),
    )
    .unwrap_or(0)
}

/// Attaches a budget to a reasoning value without dropping an existing effort.
pub fn with_reasoning_budget(value: Value, budget: i64) -> Value {
    if budget <= 0 {
        return value;
    }
    match value {
        Value::Object(mut map) => {
            map.insert("budget_tokens".into(), Value::from(budget));
            Value::Object(map)
        }
        other => jsonutil::parse_json_or_string(&format!(
            "{{\"budget_tokens\":{budget},\"effort\":{}}}",
            serde_json::to_string(&other).unwrap_or_else(|_| "null".into())
        )),
    }
}

pub fn numeric_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|n| n as i64)),
        _ => None,
    }
}

pub fn budget_for_effort(value: &Value) -> i64 {
    let text = value.as_str().unwrap_or("").trim().to_ascii_lowercase();
    match text.as_str() {
        "minimal" | "low" => 1024,
        "medium" => 4096,
        "high" => 8192,
        "xhigh" => 16384,
        "max" => 32768,
        _ => 4096,
    }
}

pub fn effort_for_thinking_budget(budget: i64) -> &'static str {
    if budget <= 0 {
        "high"
    } else if budget >= 32768 {
        "max"
    } else if budget >= 16384 {
        "xhigh"
    } else if budget >= 8192 {
        "high"
    } else if budget > 2048 {
        "medium"
    } else {
        "low"
    }
}

pub fn bridge_blocks_text(blocks: &[BridgeBlock]) -> String {
    let mut text = String::new();
    for block in blocks {
        if block.kind == "text" {
            text.push_str(&block.text);
        }
    }
    text
}

pub fn as_prefix(id: &str, prefix: &str) -> String {
    if id.starts_with(&format!("{prefix}_")) {
        return id.to_string();
    }
    let mut id = id.to_string();
    for current in ["chatcmpl_", "resp_", "msg_"] {
        if let Some(rest) = id.strip_prefix(current) {
            id = rest.to_string();
        }
    }
    format!("{prefix}_{id}")
}

pub fn schema_or_default(value: &Value) -> Value {
    if value.is_null() {
        jsonutil::parse_json_or_string(r#"{"type":"object","properties":{}}"#)
    } else {
        value.clone()
    }
}

pub fn chat_response_format(format: &Value) -> Value {
    let Some(object) = format.as_object() else {
        return Value::Null;
    };
    match string_of(format, "type").as_str() {
        "json_object" => jsonutil::parse_json_or_string(r#"{"type":"json_object"}"#),
        "json_schema" => {
            if let Some(nested) = object.get("json_schema").and_then(Value::as_object) {
                return jsonutil::parse_json_or_string(&format!(
                    "{{\"type\":\"json_schema\",\"json_schema\":{}}}",
                    serde_json::to_string(nested).unwrap_or_else(|_| "{}".into())
                ));
            }
            let mut nested = JMap::new();
            for key in ["name", "description", "schema", "strict"] {
                if let Some(value) = object.get(key) {
                    nested.insert(key.to_string(), value.clone());
                }
            }
            if nested.is_empty() {
                return Value::Null;
            }
            jsonutil::parse_json_or_string(&format!(
                "{{\"type\":\"json_schema\",\"json_schema\":{}}}",
                serde_json::to_string(&nested).unwrap_or_else(|_| "{}".into())
            ))
        }
        _ => Value::Null,
    }
}

pub fn responses_text_format(format: &Value) -> Value {
    let Some(object) = format.as_object() else {
        return Value::Null;
    };
    match string_of(format, "type").as_str() {
        "text" | "json_object" => format.clone(),
        "json_schema" => {
            if let Some(nested) = object.get("json_schema").and_then(Value::as_object) {
                let mut flattened = nested.clone();
                flattened.insert("type".into(), Value::String("json_schema".into()));
                return Value::Object(flattened);
            }
            format.clone()
        }
        _ => Value::Null,
    }
}

/// Folds a usage report into accumulated usage.
pub fn merge_usage(destination: &mut Usage, source: &Usage) {
    if source.input != 0 {
        destination.input = source.input;
    }
    if source.output != 0 {
        destination.output = source.output;
    }
    if source.total != 0 {
        destination.total = destination.total.max(source.total);
    }
    if source.cached != 0 {
        destination.cached = source.cached;
    }
    if source.cache_creation != 0 {
        destination.cache_creation = source.cache_creation;
    }
    if source.reasoning != 0 {
        destination.reasoning = source.reasoning;
    }
    destination.total = destination
        .total
        .max(destination.input + destination.output);
}
