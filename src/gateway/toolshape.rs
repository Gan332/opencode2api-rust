//! Free-tier request shaping: complete and rename client tools into an
//! official-looking CLI tool set, then register the argument adapters that map
//! official calls back onto the client's own tools.

use crate::protocol::tools::{client_tool_wire_name, fold_tool_name, ToolRenames};
use crate::protocol::Protocol;
use once_cell::sync::Lazy;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const V2_JSON: &[u8] = include_bytes!("assets/opencode_tools.json");
const V1_JSON: &[u8] = include_bytes!("assets/opencode_tools_v1.json");

const V2_ORDER: [&str; 13] = [
    "edit",
    "execute",
    "glob",
    "grep",
    "question",
    "read",
    "shell",
    "skill",
    "subagent",
    "webfetch",
    "websearch",
    "write",
    "patch",
];

#[derive(Clone, Debug, Default)]
pub struct OfficialDefinition {
    pub description: String,
    pub parameters: Value,
}

#[derive(Default)]
struct OfficialTools {
    v2: BTreeMap<String, OfficialDefinition>,
    v1: BTreeMap<String, OfficialDefinition>,
    v1_order: Vec<String>,
}

static OFFICIAL: Lazy<OfficialTools> = Lazy::new(load_official_tools);

fn load_official_tools() -> OfficialTools {
    let mut tools = OfficialTools::default();
    if let Ok(Value::Object(entries)) = serde_json::from_slice::<Value>(V2_JSON) {
        for (name, entry) in entries {
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let parameters = entry
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            tools.v2.insert(
                name,
                OfficialDefinition {
                    description,
                    parameters,
                },
            );
        }
    }
    if let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(V1_JSON) {
        for entry in entries {
            let Some(function) = entry.get("function") else {
                continue;
            };
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let parameters = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            tools.v1.insert(
                name.to_string(),
                OfficialDefinition {
                    description,
                    parameters,
                },
            );
            tools.v1_order.push(name.to_string());
        }
    }
    tools
}

pub fn official_tool_names(v1: bool) -> Vec<String> {
    if v1 {
        return OFFICIAL.v1_order.clone();
    }
    V2_ORDER.iter().map(|name| (*name).to_string()).collect()
}

fn official_tool_definition(name: &str, v1: bool) -> Option<&'static OfficialDefinition> {
    if v1 {
        OFFICIAL.v1.get(name)
    } else {
        OFFICIAL.v2.get(name)
    }
}

pub fn official_tool_name_set(v1: bool) -> BTreeSet<String> {
    official_tool_names(v1).into_iter().collect()
}

pub fn official_tool_candidates(official: &str) -> Vec<String> {
    match official.to_ascii_lowercase().as_str() {
        "bash" | "shell" => vec!["Bash".to_string()],
        "edit" => vec!["Edit".to_string()],
        "glob" => vec!["Glob".to_string()],
        "grep" => vec!["Grep".to_string()],
        "question" => vec!["AskUserQuestion".to_string()],
        "read" => vec!["Read".to_string()],
        "skill" => vec!["Skill".to_string()],
        "subagent" | "task" => vec![
            "Agent".to_string(),
            "Task".to_string(),
            "Subagent".to_string(),
        ],
        "todowrite" => vec!["TodoWrite".to_string()],
        "webfetch" => vec!["WebFetch".to_string()],
        "websearch" => vec!["WebSearch".to_string()],
        "write" => vec!["Write".to_string()],
        "patch" => vec![
            "Patch".to_string(),
            "ApplyPatch".to_string(),
            "apply_patch".to_string(),
        ],
        _ => Vec::new(),
    }
}

fn v2_shell_description(base: &str, platform: &str) -> String {
    match platform {
        "win32" | "windows" => base.replace("on Linux using bash", "on Windows using powershell"),
        "darwin" => base.replace("on Linux using bash", "on macOS using bash"),
        "linux" => base.to_string(),
        _ => base.replace("on Linux using bash", "in the client's shell environment"),
    }
}

fn v1_bash_description(base: &str, platform: &str) -> String {
    match platform {
        "win32" | "windows" => base
            .replace(
                "Executes a given bash command",
                "Executes a given shell command",
            )
            .replace("OS: linux, Shell: bash", "OS: windows, Shell: powershell"),
        "darwin" => base.replace("OS: linux, Shell: bash", "OS: darwin, Shell: bash"),
        "linux" => base.to_string(),
        _ => base
            .replace(
                "Executes a given bash command",
                "Executes a given shell command",
            )
            .replace("OS: linux, Shell: bash", "OS: unknown, Shell: unknown"),
    }
}

pub fn official_tool(protocol: Protocol, name: &str, v1: bool, platform: &str) -> Value {
    let mut description = format!("Agent tool {name}");
    let mut parameters = json!({"type": "object", "properties": {}});
    if let Some(definition) = official_tool_definition(name, v1) {
        description = definition.description.clone();
        parameters = definition.parameters.clone();
    }
    if v1 {
        if name == "bash" {
            description = v1_bash_description(&description, platform);
        }
    } else if name == "shell" {
        description = v2_shell_description(&description, platform);
    }
    match protocol {
        Protocol::Chat => {
            let mut function = Map::new();
            function.insert("name".into(), Value::String(name.to_string()));
            function.insert("description".into(), Value::String(description));
            function.insert("parameters".into(), parameters);
            if !v1 {
                function.insert("strict".into(), Value::Bool(false));
            }
            json!({"type": "function", "function": Value::Object(function)})
        }
        Protocol::Anthropic => json!({
            "name": name,
            "description": description,
            "input_schema": parameters,
        }),
        _ => json!({
            "type": "function",
            "name": name,
            "description": description,
            "parameters": parameters,
        }),
    }
}

pub fn official_toolset(protocol: Protocol, v1: bool, platform: &str) -> Vec<Value> {
    official_tool_names(v1)
        .into_iter()
        .map(|name| official_tool(protocol, &name, v1, platform))
        .collect()
}

fn str_at(map: &Map<String, Value>, path: &[&str]) -> String {
    let mut current: Option<&Value> = None;
    for (index, key) in path.iter().enumerate() {
        let next = if index == 0 {
            map.get(*key)
        } else {
            current
                .and_then(Value::as_object)
                .and_then(|node| node.get(*key))
        };
        match next {
            Some(value) => current = Some(value),
            None => return String::new(),
        }
    }
    current
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn array_at(map: &Map<String, Value>, key: &str) -> Vec<Value> {
    match map.get(key) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn renamable_tool_name(protocol: Protocol, entry: &Map<String, Value>) -> Option<String> {
    match protocol {
        Protocol::Chat => {
            let name = str_at(entry, &["function", "name"]);
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
        Protocol::Responses => {
            let kind = str_at(entry, &["type"]);
            if !kind.is_empty() && kind != "function" && kind != "custom" {
                return None;
            }
            let name = str_at(entry, &["name"]);
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
        _ => {
            let kind = str_at(entry, &["type"]);
            if !kind.is_empty() && kind != "custom" {
                return None;
            }
            let name = str_at(entry, &["name"]);
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
    }
}

fn set_tool_name(protocol: Protocol, entry: &mut Map<String, Value>, name: &str) {
    if protocol == Protocol::Chat {
        if let Some(function) = entry.get_mut("function").and_then(Value::as_object_mut) {
            function.insert("name".into(), Value::String(name.to_string()));
        }
        return;
    }
    entry.insert("name".into(), Value::String(name.to_string()));
}

fn client_wire_name(
    renames: &mut ToolRenames,
    used: &mut BTreeSet<String>,
    client: &str,
) -> String {
    if let Some(wire) = renames.wire(client) {
        return wire;
    }
    let wire = client_tool_wire_name(client, used);
    renames.add(client, &wire);
    wire
}

fn bind_official_tool_aliases(
    renames: &mut ToolRenames,
    declared_names: &[String],
    official_names: &[String],
) {
    for official in official_names {
        let candidates = official_tool_candidates(official);
        for declared in declared_names {
            if renames.wire(declared).is_none() {
                continue;
            }
            for candidate in &candidates {
                if renames.resolve(candidate).0 == *declared {
                    renames.bind_official(official, declared);
                    break;
                }
            }
            if renames.official(official).is_some() {
                break;
            }
        }
    }
}

fn convert_legacy_functions(entries: &[Value], protocol: Protocol) -> Vec<Value> {
    let mut converted = Vec::new();
    for raw in entries {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        let name = str_at(entry, &["name"]);
        if name.is_empty() {
            continue;
        }
        let description = str_at(entry, &["description"]);
        let parameters = entry
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        match protocol {
            Protocol::Chat => {
                let mut function = Map::new();
                function.insert("name".into(), Value::String(name));
                function.insert("description".into(), Value::String(description));
                function.insert("parameters".into(), parameters);
                if let Some(strict) = entry.get("strict") {
                    function.insert("strict".into(), strict.clone());
                }
                converted.push(json!({"type": "function", "function": Value::Object(function)}));
            }
            Protocol::Responses => {
                let mut tool = Map::new();
                tool.insert("type".into(), Value::String("function".into()));
                tool.insert("name".into(), Value::String(name));
                tool.insert("description".into(), Value::String(description));
                tool.insert("parameters".into(), parameters);
                if let Some(strict) = entry.get("strict") {
                    tool.insert("strict".into(), strict.clone());
                }
                converted.push(Value::Object(tool));
            }
            _ => {}
        }
    }
    converted
}

fn history_tool_wire_name(
    name: &str,
    declared: &BTreeMap<String, String>,
    renames: &ToolRenames,
    lane_official: &BTreeSet<String>,
) -> Option<String> {
    if let Some(wire) = declared.get(name) {
        return Some(wire.clone());
    }
    if renames.client(name).is_some() {
        return Some(name.to_string());
    }
    if lane_official.contains(name) {
        let client = renames
            .official(name)
            .unwrap_or_else(|| renames.resolve(name).0);
        if let Some(wire) = declared.get(&client) {
            return Some(wire.clone());
        }
        return renames.wire(&client);
    }
    let client = renames.resolve(name).0;
    if let Some(wire) = declared.get(&client) {
        return Some(wire.clone());
    }
    None
}

fn chat_message_has_content(message: &Map<String, Value>) -> bool {
    for key in ["content", "reasoning_content", "reasoning"] {
        match message.get(key) {
            Some(Value::String(text)) => {
                if !text.is_empty() {
                    return true;
                }
            }
            Some(Value::Array(items)) => {
                if !items.is_empty() {
                    return true;
                }
            }
            Some(Value::Object(object)) => {
                if !object.is_empty() {
                    return true;
                }
            }
            Some(Value::Null) | None => {}
            Some(_) => return true,
        }
    }
    false
}

fn sanitize_tool_choice(
    payload: &mut Map<String, Value>,
    protocol: Protocol,
    declared: &BTreeMap<String, String>,
    renames: &ToolRenames,
    lane_official: &BTreeSet<String>,
) {
    enum Outcome {
        Skip,
        Unknown,
        Wire(String),
    }
    let outcome = {
        let Some(choice) = payload
            .get_mut("tool_choice")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let kind = choice
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if kind != "tool" && kind != "function" && kind != "custom" {
            Outcome::Skip
        } else {
            let name = if protocol == Protocol::Chat {
                choice
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|function| function.get("name"))
                    .or_else(|| choice.get("name"))
            } else {
                choice.get("name")
            }
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
            if name.is_empty() {
                Outcome::Skip
            } else {
                match history_tool_wire_name(&name, declared, renames, lane_official) {
                    Some(wire) => Outcome::Wire(wire),
                    None => Outcome::Unknown,
                }
            }
        }
    };
    match outcome {
        Outcome::Skip => {}
        Outcome::Unknown => {
            payload.remove("tool_choice");
        }
        Outcome::Wire(wire) => {
            let Some(choice) = payload
                .get_mut("tool_choice")
                .and_then(Value::as_object_mut)
            else {
                return;
            };
            let function = if protocol == Protocol::Chat {
                choice.get_mut("function").and_then(Value::as_object_mut)
            } else {
                None
            };
            match function {
                Some(function) => {
                    function.insert("name".into(), Value::String(wire));
                }
                None => {
                    choice.insert("name".into(), Value::String(wire));
                }
            }
        }
    }
}
fn sanitize_tool_history(
    payload: &mut Map<String, Value>,
    protocol: Protocol,
    declared: &BTreeMap<String, String>,
    renames: &ToolRenames,
    lane_official: &BTreeSet<String>,
) {
    let mut dropped: BTreeSet<String> = BTreeSet::new();
    match protocol {
        Protocol::Anthropic => {
            let mut messages = array_at(payload, "messages");
            for raw_message in messages.iter_mut() {
                let Some(message) = raw_message.as_object_mut() else {
                    continue;
                };
                let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
                    continue;
                };
                for raw_block in content.iter_mut() {
                    let Some(block) = raw_block.as_object_mut() else {
                        continue;
                    };
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(wire) =
                        history_tool_wire_name(&name, declared, renames, lane_official)
                    {
                        block.insert("name".into(), Value::String(wire));
                    } else if let Some(id) = block.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            dropped.insert(id.to_string());
                        }
                    }
                }
            }
            let mut kept_messages = Vec::new();
            for raw_message in messages {
                let Some(message) = raw_message.as_object() else {
                    kept_messages.push(raw_message);
                    continue;
                };
                let Some(content) = message.get("content").and_then(Value::as_array) else {
                    kept_messages.push(raw_message);
                    continue;
                };
                let mut kept_content = Vec::new();
                for raw_block in content {
                    let Some(block) = raw_block.as_object() else {
                        kept_content.push(raw_block.clone());
                        continue;
                    };
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if history_tool_wire_name(name, declared, renames, lane_official)
                                .is_none()
                            {
                                continue;
                            }
                        }
                        Some("tool_result") => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if dropped.contains(id) {
                                continue;
                            }
                        }
                        _ => {}
                    }
                    kept_content.push(raw_block.clone());
                }
                if kept_content.is_empty() {
                    continue;
                }
                let mut message = message.clone();
                message.insert("content".into(), Value::Array(kept_content));
                kept_messages.push(Value::Object(message));
            }
            payload.insert("messages".into(), Value::Array(kept_messages));
        }
        Protocol::Chat => {
            let messages = array_at(payload, "messages");
            let mut drop_empty: BTreeMap<usize, bool> = BTreeMap::new();
            let mut updated: Vec<Value> = Vec::with_capacity(messages.len());
            for (index, raw_message) in messages.iter().enumerate() {
                let Some(message) = raw_message.as_object() else {
                    updated.push(raw_message.clone());
                    continue;
                };
                let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
                    updated.push(raw_message.clone());
                    continue;
                };
                let mut kept_calls = Vec::new();
                for raw_call in calls {
                    let Some(call) = raw_call.as_object() else {
                        continue;
                    };
                    let function = call.get("function").and_then(Value::as_object);
                    let name = function
                        .and_then(|map| map.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(wire) =
                        history_tool_wire_name(name, declared, renames, lane_official)
                    {
                        let mut call = call.clone();
                        if let Some(function) =
                            call.get_mut("function").and_then(Value::as_object_mut)
                        {
                            function.insert("name".into(), Value::String(wire));
                        }
                        kept_calls.push(Value::Object(call));
                    } else if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            dropped.insert(id.to_string());
                        }
                    }
                }
                let mut message = message.clone();
                if kept_calls.is_empty() {
                    message.remove("tool_calls");
                    drop_empty.insert(index, !calls.is_empty());
                } else {
                    message.insert("tool_calls".into(), Value::Array(kept_calls));
                }
                updated.push(Value::Object(message));
            }
            let mut kept_messages = Vec::new();
            for (index, raw_message) in updated.into_iter().enumerate() {
                let Some(message) = raw_message.as_object() else {
                    kept_messages.push(raw_message);
                    continue;
                };
                if message.get("role").and_then(Value::as_str) == Some("tool") {
                    let id = message
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if dropped.contains(id) {
                        continue;
                    }
                }
                if drop_empty.get(&index).copied().unwrap_or(false)
                    && !chat_message_has_content(message)
                {
                    continue;
                }
                kept_messages.push(raw_message);
            }
            payload.insert("messages".into(), Value::Array(kept_messages));
        }
        Protocol::Responses => {
            let mut items = array_at(payload, "input");
            for raw_item in items.iter_mut() {
                let Some(item) = raw_item.as_object_mut() else {
                    continue;
                };
                let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if kind != "function_call" && kind != "custom_tool_call" {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(wire) = history_tool_wire_name(&name, declared, renames, lane_official)
                {
                    item.insert("name".into(), Value::String(wire));
                } else {
                    let id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("id").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string();
                    if !id.is_empty() {
                        dropped.insert(id);
                    }
                }
            }
            let mut kept_items = Vec::new();
            for raw_item in items {
                let Some(item) = raw_item.as_object() else {
                    kept_items.push(raw_item);
                    continue;
                };
                let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if kind == "function_call_output"
                    && dropped.contains(
                        item.get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                {
                    continue;
                }
                if kind == "function_call" || kind == "custom_tool_call" {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    if history_tool_wire_name(name, declared, renames, lane_official).is_none() {
                        continue;
                    }
                }
                kept_items.push(raw_item);
            }
            payload.insert("input".into(), Value::Array(kept_items));
        }
        _ => {}
    }
    sanitize_tool_choice(payload, protocol, declared, renames, lane_official);
}

fn rewrite_tool_references(
    payload: &mut Map<String, Value>,
    protocol: Protocol,
    renames: &ToolRenames,
) {
    if renames.empty() {
        return;
    }
    fn rename_container(container: &mut Map<String, Value>, renames: &ToolRenames) {
        let name = container
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(wire) = renames.wire(name) {
            container.insert("name".into(), Value::String(wire));
        }
    }
    match protocol {
        Protocol::Chat => {
            if let Some(choice) = payload
                .get_mut("tool_choice")
                .and_then(Value::as_object_mut)
            {
                if let Some(function) = choice.get_mut("function").and_then(Value::as_object_mut) {
                    rename_container(function, renames);
                } else {
                    rename_container(choice, renames);
                }
            }
            if let Some(call) = payload
                .get_mut("function_call")
                .and_then(Value::as_object_mut)
            {
                rename_container(call, renames);
            }
            let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
                return;
            };
            for raw_message in messages.iter_mut() {
                let Some(message) = raw_message.as_object_mut() else {
                    continue;
                };
                if let Some(call) = message
                    .get_mut("function_call")
                    .and_then(Value::as_object_mut)
                {
                    rename_container(call, renames);
                }
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for raw_call in calls.iter_mut() {
                        if let Some(function) =
                            raw_call.get_mut("function").and_then(Value::as_object_mut)
                        {
                            rename_container(function, renames);
                        }
                    }
                }
            }
        }
        Protocol::Responses => {
            if let Some(choice) = payload
                .get_mut("tool_choice")
                .and_then(Value::as_object_mut)
            {
                rename_container(choice, renames);
                if let Some(allowed) = choice
                    .get_mut("allowed_tools")
                    .and_then(Value::as_array_mut)
                {
                    for raw_entry in allowed.iter_mut() {
                        if let Some(entry) = raw_entry.as_object_mut() {
                            rename_container(entry, renames);
                        }
                    }
                }
            }
            let Some(items) = payload.get_mut("input").and_then(Value::as_array_mut) else {
                return;
            };
            for raw_item in items.iter_mut() {
                let Some(item) = raw_item.as_object_mut() else {
                    continue;
                };
                let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if kind == "function_call" || kind == "custom_tool_call" {
                    rename_container(item, renames);
                }
            }
        }
        Protocol::Anthropic => {
            if let Some(choice) = payload
                .get_mut("tool_choice")
                .and_then(Value::as_object_mut)
            {
                rename_container(choice, renames);
            }
            let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
                return;
            };
            for raw_message in messages.iter_mut() {
                let Some(message) = raw_message.as_object_mut() else {
                    continue;
                };
                let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
                    continue;
                };
                for raw_block in content.iter_mut() {
                    let Some(block) = raw_block.as_object_mut() else {
                        continue;
                    };
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        rename_container(block, renames);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Turns a request's tool list into an official CLI session and returns the
/// renames needed to restore the client names in the response.
pub fn rename_and_complete_tools(
    payload: &mut Map<String, Value>,
    protocol: Protocol,
    v1: bool,
    platform: &str,
) -> Option<ToolRenames> {
    match protocol {
        Protocol::Chat | Protocol::Responses | Protocol::Anthropic => {}
        _ => return None,
    }
    let mut renames = ToolRenames::new();
    let mut used = BTreeSet::new();
    let mut items = array_at(payload, "tools");
    let mut declared_names: Vec<String> = Vec::new();
    for item in &items {
        if let Some(entry) = item.as_object() {
            if let Some(name) = renamable_tool_name(protocol, entry) {
                declared_names.push(name);
            }
        }
    }
    if protocol == Protocol::Chat || protocol == Protocol::Responses {
        if let Some(legacy) = payload.get("functions").and_then(Value::as_array) {
            let legacy = legacy.clone();
            for raw in &legacy {
                if let Some(entry) = raw.as_object() {
                    let name = str_at(entry, &["name"]);
                    if !name.is_empty() {
                        declared_names.push(name);
                    }
                }
            }
            items.extend(convert_legacy_functions(&legacy, protocol));
            payload.remove("functions");
        }
    }
    let codex_client = declared_names
        .iter()
        .any(|name| fold_tool_name(name) == "execcommand");
    let mut shaped = Vec::with_capacity(items.len() + official_tool_names(v1).len());
    for item in items {
        let Some(mut entry) = item.as_object().cloned() else {
            shaped.push(item);
            continue;
        };
        let Some(name) = renamable_tool_name(protocol, &entry) else {
            shaped.push(Value::Object(entry));
            continue;
        };
        let wire = client_wire_name(&mut renames, &mut used, &name);
        if wire != name {
            set_tool_name(protocol, &mut entry, &wire);
        }
        if protocol == Protocol::Responses && str_at(&entry, &["type"]) == "custom" {
            renames.mark_custom(&name);
        }
        if protocol == Protocol::Chat {
            if let Some(function) = entry.get_mut("function").and_then(Value::as_object_mut) {
                if let Some(Value::String(description)) = function.get_mut("description") {
                    *description = description.replace(' ', "\u{00a0}");
                }
            }
        } else if let Some(Value::String(description)) = entry.get_mut("description") {
            *description = description.replace(' ', "\u{00a0}");
        }
        shaped.push(Value::Object(entry));
    }
    if !codex_client {
        shaped.extend(official_toolset(protocol, v1, platform));
    }
    payload.insert("tools".into(), Value::Array(shaped));
    if !codex_client {
        let official_names = official_tool_names(v1);
        bind_official_tool_aliases(&mut renames, &declared_names, &official_names);
    }
    let mut declared = BTreeMap::new();
    for name in &declared_names {
        if let Some(wire) = renames.wire(name) {
            declared.insert(name.clone(), wire);
        }
    }
    let lane_official = official_tool_name_set(v1);
    sanitize_tool_history(payload, protocol, &declared, &renames, &lane_official);
    rewrite_tool_references(payload, protocol, &renames);
    Some(renames)
}

#[derive(Clone, Debug, Default)]
pub struct ShapedRequest {
    pub payload: Value,
    pub renames: ToolRenames,
    pub shaped: bool,
}

pub fn shape_request(
    input: &Value,
    protocol: Protocol,
    v1: bool,
    free_tier: bool,
    platform: &str,
) -> ShapedRequest {
    let mut payload = input.clone();
    let mut renames = ToolRenames::new();
    if !free_tier {
        return ShapedRequest {
            payload,
            renames,
            shaped: false,
        };
    }
    let Some(object) = payload.as_object_mut() else {
        return ShapedRequest {
            payload,
            renames,
            shaped: false,
        };
    };
    object.insert("stream".into(), Value::Bool(true));
    let reshaped = rename_and_complete_tools(object, protocol, v1, platform);
    if let Some(reshaped) = reshaped {
        renames = reshaped;
    }
    ShapedRequest {
        payload,
        renames,
        shaped: true,
    }
}

pub fn needs_shaping(protocol: Protocol, payload: &Value, free_tier: bool) -> bool {
    if !free_tier {
        return false;
    }
    let stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !stream {
        return true;
    }
    if protocol == Protocol::Chat {
        return payload
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::is_empty)
            .unwrap_or(true);
    }
    false
}

pub fn restore_tool_renames(body: &[u8], protocol: Protocol, renames: &ToolRenames) -> Vec<u8> {
    crate::protocol::response::rename_response_tool(body, protocol, renames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(tools: Value, input: Value) -> (Value, ToolRenames) {
        let mut payload = json!({
            "model": "test-model",
            "stream": true,
            "tools": tools,
            "input": input
        });
        let renames = rename_and_complete_tools(
            payload.as_object_mut().expect("payload is an object"),
            Protocol::Responses,
            false,
            "linux",
        )
        .expect("tools are reshaped");
        (payload, renames)
    }

    #[test]
    fn binds_official_aliases_by_candidate() {
        let (payload, renames) = shape(
            json!([
                {"type": "function", "name": "Bash", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "Edit", "parameters": {"type": "object", "properties": {}}}
            ]),
            json!([]),
        );
        assert_eq!(renames.official("shell").as_deref(), Some("Bash"));
        assert_eq!(renames.official("edit").as_deref(), Some("Edit"));
        assert!(renames.official("read").is_none());
        let tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools");
        assert!(tools
            .iter()
            .any(|tool| tool.get("name").and_then(Value::as_str) == Some("shell")));
    }

    #[test]
    fn custom_tool_call_history_is_renamed_and_kept() {
        let (payload, renames) = shape(
            json!([{"type": "custom", "name": "apply_patch"}]),
            json!([
                {"type": "custom_tool_call", "call_id": "call-1", "name": "apply_patch", "input": "*** Begin Patch\n*** End Patch\n"},
                {"type": "custom_tool_call_output", "call_id": "call-1", "output": "ok"}
            ]),
        );
        let wire = renames.wire("apply_patch").expect("apply_patch is renamed");
        let items = payload
            .get("input")
            .and_then(Value::as_array)
            .expect("input");
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0].get("name").and_then(Value::as_str),
            Some(wire.as_str())
        );
        assert_eq!(
            items[1].get("type").and_then(Value::as_str),
            Some("custom_tool_call_output")
        );
    }

    #[test]
    fn codex_native_tools_pass_through_without_official_bindings() {
        let (payload, renames) = shape(
            json!([
                {"type": "function", "name": "exec_command", "parameters": {"type": "object", "properties": {}}},
                {"type": "custom", "name": "apply_patch"}
            ]),
            json!([]),
        );
        let shaped_tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools are an array");
        assert_eq!(shaped_tools.len(), 2);
        assert!(renames.official("shell").is_none());
        assert!(renames.official("write").is_none());
        assert!(renames.official("patch").is_none());
        assert!(renames.official("read").is_none());
        let exec_wire = renames
            .wire("exec_command")
            .expect("exec_command keeps a wire name");
        assert!(exec_wire.starts_with("mcp_"));
        assert_eq!(renames.restore(&exec_wire), "exec_command");
        let patch_wire = renames
            .wire("apply_patch")
            .expect("apply_patch keeps a wire name");
        assert!(patch_wire.starts_with("mcp_"));
        assert_eq!(renames.restore(&patch_wire), "apply_patch");
    }

    #[test]
    fn codex_client_does_not_bind_write_and_edit() {
        let (_payload, renames) = shape(
            json!([
                {"type": "function", "name": "exec_command", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "write", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "edit", "parameters": {"type": "object", "properties": {}}}
            ]),
            json!([]),
        );
        assert!(renames.official("write").is_none());
        assert!(renames.official("edit").is_none());
    }

    #[test]
    fn exec_only_client_passes_through_without_shell_transforms() {
        let (payload, renames) = shape(
            json!([
                {"type": "function", "name": "exec_command", "parameters": {"type": "object", "properties": {}}}
            ]),
            json!([]),
        );
        assert!(renames.official("shell").is_none());
        assert!(renames.official("read").is_none());
        assert!(renames.official("write").is_none());
        let shaped_tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools are an array");
        assert_eq!(shaped_tools.len(), 1);
    }

    #[test]
    fn custom_tool_is_marked_and_patch_binds_apply_patch() {
        let (payload, renames) = shape(
            json!([{"type": "custom", "name": "apply_patch"}]),
            json!([]),
        );
        let wire = renames.wire("apply_patch").expect("apply_patch is renamed");
        assert!(renames.is_custom("apply_patch"));
        assert!(renames.is_custom(&wire));
        assert_eq!(renames.official("patch").as_deref(), Some("apply_patch"));
        let tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools are an array");
        let mut found = false;
        for tool in tools {
            if tool.get("name").and_then(Value::as_str) == Some(wire.as_str()) {
                assert_eq!(tool.get("type").and_then(Value::as_str), Some("custom"));
                found = true;
            }
        }
        assert!(found);
    }
}
