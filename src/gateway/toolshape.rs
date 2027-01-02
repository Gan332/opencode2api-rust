//! Free-tier request shaping: complete and rename client tools into an
//! official-looking CLI tool set, then register the argument adapters that map
//! official calls back onto the client's own tools.

use crate::protocol::tools::{client_tool_wire_name, fold_tool_name, ToolRenames};
use crate::protocol::Protocol;
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const V2_JSON: &[u8] = include_bytes!("assets/opencode_tools.json");
const V1_JSON: &[u8] = include_bytes!("assets/opencode_tools_v1.json");

const V2_ORDER: [&str; 12] = [
    "edit",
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
    "execute",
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
    v2_order: Vec<String>,
    v1_order: Vec<String>,
    v2_set: BTreeSet<String>,
    v1_set: BTreeSet<String>,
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
    tools.v2_order = V2_ORDER.iter().map(|name| (*name).to_string()).collect();
    tools.v2_set = tools.v2_order.iter().cloned().collect();
    tools.v1_set = tools.v1_order.iter().cloned().collect();
    tools
}

fn official_tool_names_ref(v1: bool) -> &'static [String] {
    if v1 {
        &OFFICIAL.v1_order
    } else {
        &OFFICIAL.v2_order
    }
}

pub fn official_tool_names(v1: bool) -> Vec<String> {
    official_tool_names_ref(v1).to_vec()
}

fn official_tool_definition(name: &str, v1: bool) -> Option<&'static OfficialDefinition> {
    if v1 {
        OFFICIAL.v1.get(name)
    } else {
        OFFICIAL.v2.get(name)
    }
}

fn official_tool_name_set_ref(v1: bool) -> &'static BTreeSet<String> {
    if v1 {
        &OFFICIAL.v1_set
    } else {
        &OFFICIAL.v2_set
    }
}

pub fn official_tool_name_set(v1: bool) -> BTreeSet<String> {
    official_tool_name_set_ref(v1).clone()
}

fn native_then_shell(names: &[&str]) -> Vec<String> {
    shell_after(names)
}

fn shell_after(candidates: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = candidates.iter().map(|name| (*name).to_string()).collect();
    names.push("exec_command".to_string());
    names
}

fn patch_tool_candidates() -> Vec<String> {
    ["ApplyPatch", "Patch", "apply_patch"]
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

fn concat_candidates(lists: &[Vec<String>]) -> Vec<String> {
    let mut joined = Vec::new();
    for list in lists {
        joined.extend(list.iter().cloned());
    }
    joined
}

pub fn official_tool_candidates(official: &str) -> Vec<String> {
    official_tool_candidates_for(official, false)
}

fn official_tool_candidates_for(official: &str, codex_client: bool) -> Vec<String> {
    match official.to_ascii_lowercase().as_str() {
        "bash" | "shell" => native_then_shell(&["Bash", "bash", "sh", "shell", "Shell"]),
        "edit" => {
            let mut names = if codex_client {
                concat_candidates(&[
                    patch_tool_candidates(),
                    vec![
                        "edit".to_string(),
                        "Edit".to_string(),
                        "MultiEdit".to_string(),
                    ],
                ])
            } else {
                concat_candidates(&[
                    vec![
                        "edit".to_string(),
                        "Edit".to_string(),
                        "MultiEdit".to_string(),
                    ],
                    patch_tool_candidates(),
                ])
            };
            names.push("exec_command".to_string());
            names
        }
        "execute" => native_then_shell(&["execute", "Execute", "exec", "code_execute"]),
        "glob" => native_then_shell(&["glob", "Glob"]),
        "grep" => native_then_shell(&["grep", "Grep"]),
        "question" => native_then_shell(&["question", "AskUserQuestion", "request_user_input"]),
        "read" => native_then_shell(&["read", "Read"]),
        "skill" => native_then_shell(&["skill", "Skill"]),
        "subagent" | "task" => {
            native_then_shell(&["Agent", "Task", "Subagent", "spawn_agent", "subagent"])
        }
        "todowrite" => native_then_shell(&["TodoWrite", "update_plan", "todowrite"]),
        "webfetch" => native_then_shell(&["WebFetch", "webfetch"]),
        "websearch" => native_then_shell(&["WebSearch", "websearch"]),
        "write" => {
            let mut names = if codex_client {
                concat_candidates(&[
                    patch_tool_candidates(),
                    vec!["write".to_string(), "Write".to_string()],
                ])
            } else {
                concat_candidates(&[
                    vec!["write".to_string(), "Write".to_string()],
                    patch_tool_candidates(),
                ])
            };
            names.push("exec_command".to_string());
            names
        }
        "patch" => patch_tool_candidates(),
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

fn v2_core_required_param(name: &str) -> Option<&'static str> {
    match name {
        "edit" => Some("path"),
        "glob" => Some("pattern"),
        "grep" => Some("pattern"),
        "read" => Some("path"),
        "shell" => Some("command"),
        _ => None,
    }
}

fn has_native_v2_tool_schema(protocol: Protocol, entry: &Map<String, Value>, name: &str) -> bool {
    let Some(required) = v2_core_required_param(name) else {
        return true;
    };
    let schema = match protocol {
        Protocol::Chat => entry.get("function").and_then(Value::as_object),
        _ => Some(entry),
    };
    let Some(schema) = schema else {
        return false;
    };
    let params = match protocol {
        Protocol::Anthropic => schema.get("input_schema").and_then(Value::as_object),
        _ => schema.get("parameters").and_then(Value::as_object),
    };
    let Some(params) = params else {
        return false;
    };
    let Some(properties) = params.get("properties").and_then(Value::as_object) else {
        return false;
    };
    !properties.is_empty() && properties.contains_key(required)
}

pub fn official_tool(
    protocol: Protocol,
    name: &str,
    v1: bool,
    platform: &str,
    declared_native: bool,
) -> Value {
    let mut description = format!("Agent tool {name}");
    let mut parameters = json!({"type": "object", "properties": {}});
    if !v1 && !declared_native {
        if let Some(required) = v2_core_required_param(name) {
            let mut properties = Map::new();
            properties.insert(required.to_string(), json!({"type": "string"}));
            parameters = json!({
                "type": "object",
                "properties": Value::Object(properties),
                "required": [required],
                "additionalProperties": false
            });
        }
        if let Some(definition) = official_tool_definition(name, v1) {
            description = definition.description.clone();
        }
    } else {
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

type ToolsetKey = (Protocol, bool, u8, u32);

static TOOLSETS: Lazy<RwLock<HashMap<ToolsetKey, Vec<Value>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

fn platform_kind(platform: &str) -> u8 {
    match platform {
        "win32" | "windows" => 0,
        "darwin" => 1,
        "linux" => 2,
        _ => 3,
    }
}

pub fn official_toolset(
    protocol: Protocol,
    v1: bool,
    platform: &str,
    native_declared: &BTreeSet<String>,
) -> Vec<Value> {
    let names = official_tool_names_ref(v1);
    let mut mask = 0u32;
    if !v1 {
        for (index, name) in names.iter().enumerate() {
            if index < 32 && native_declared.contains(name) {
                mask |= 1 << index;
            }
        }
    }
    let key = (protocol, v1, platform_kind(platform), mask);
    if let Some(cached) = TOOLSETS.read().get(&key) {
        return cached.clone();
    }
    let mut built = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let native = !v1 && index < 32 && (mask & (1 << index)) != 0;
        if native {
            continue;
        }
        built.push(official_tool(protocol, name, v1, platform, false));
    }
    TOOLSETS.write().insert(key, built.clone());
    built
}

fn same_tool_name(left: &str, right: &str) -> bool {
    fold_tool_name(left) == fold_tool_name(right)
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

fn map_at<'a>(map: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Map<String, Value>> {
    let mut current: Option<&Value> = None;
    for (index, key) in path.iter().enumerate() {
        let map = if index == 0 {
            map
        } else {
            current?.as_object()?
        };
        current = map.get(*key);
    }
    current.and_then(Value::as_object)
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

fn namespace_tool_names(protocol: Protocol, entry: &Map<String, Value>) -> Vec<String> {
    let mut names = Vec::new();
    if protocol != Protocol::Responses || str_at(entry, &["type"]) != "namespace" {
        return names;
    }
    for raw in array_at(entry, "tools") {
        let Some(tool) = raw.as_object() else {
            continue;
        };
        match str_at(tool, &["type"]).as_str() {
            "" | "function" | "custom" => {}
            _ => continue,
        }
        let name = str_at(tool, &["name"]);
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

fn rename_namespace_tools(
    protocol: Protocol,
    renames: &mut ToolRenames,
    used: &mut BTreeSet<String>,
    entry: &mut Map<String, Value>,
) {
    if protocol != Protocol::Responses || str_at(entry, &["type"]) != "namespace" {
        return;
    }
    let Some(tools) = entry.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for raw in tools {
        let Some(tool) = raw.as_object_mut() else {
            continue;
        };
        match str_at(tool, &["type"]).as_str() {
            "" | "function" | "custom" => {}
            _ => continue,
        }
        let name = str_at(tool, &["name"]);
        if name.is_empty() {
            continue;
        }
        if is_custom_tool_definition(protocol, tool) {
            renames.mark_custom(&name);
        }
        let wire = client_wire_name(renames, used, &name);
        if wire != name {
            set_tool_name(protocol, tool, &wire);
        }
    }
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

fn is_single_string_schema(schema: Option<&Map<String, Value>>, name: &str) -> bool {
    let Some(schema) = schema else {
        return false;
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return false;
    };
    if properties.len() != 1 {
        return false;
    }
    let Some(property) = properties.get(name).and_then(Value::as_object) else {
        return false;
    };
    if property.get("type").and_then(Value::as_str) != Some("string") {
        return false;
    }
    let required = schema.get("required").and_then(Value::as_array);
    match required {
        Some(items) => items.len() == 1 && items[0].as_str() == Some(name),
        None => false,
    }
}

fn is_custom_tool_schema(schema: Option<&Map<String, Value>>) -> bool {
    is_single_string_schema(schema, "input")
}

pub fn is_patch_tool_name(name: &str) -> bool {
    matches!(
        fold_tool_name(name).as_str(),
        "applypatch" | "patch" | "patchfile"
    )
}

fn is_custom_tool_definition(protocol: Protocol, entry: &Map<String, Value>) -> bool {
    match protocol {
        Protocol::Responses => str_at(entry, &["type"]) == "custom",
        Protocol::Chat => {
            let function = map_at(entry, &["function"]);
            let parameters = function
                .and_then(|map| map.get("parameters"))
                .and_then(Value::as_object);
            if is_custom_tool_schema(parameters) {
                return true;
            }
            let name = str_at(entry, &["function", "name"]);
            is_patch_tool_name(&name) && is_single_string_schema(parameters, "patchText")
        }
        _ => false,
    }
}

fn patch_json_description(description: &str) -> String {
    if description.is_empty() {
        return "Use the `apply_patch` tool to edit files. Call it with the JSON arguments {\"patchText\": \"<the complete patch text>\"}.".to_string();
    }
    description.replace("`patch` tool", "`apply_patch` tool")
}

fn apply_json_argument_contract(
    protocol: Protocol,
    entry: &mut Map<String, Value>,
    name: &str,
    v1: bool,
) {
    if protocol != Protocol::Chat && protocol != Protocol::Anthropic {
        return;
    }
    let target = if protocol == Protocol::Chat {
        match entry.get_mut("function").and_then(Value::as_object_mut) {
            Some(function) => function,
            None => return,
        }
    } else {
        entry
    };
    if is_patch_tool_name(name) {
        let Some(definition) = official_tool_definition("patch", v1) else {
            return;
        };
        target.insert(
            "description".into(),
            Value::String(patch_json_description(&definition.description)),
        );
        target.insert("parameters".into(), definition.parameters.clone());
        return;
    }
    target.insert(
        "description".into(),
        Value::String("Call this tool with the JSON arguments {\"input\": \"<the complete text>\"}. A freeform argument string is not accepted on this endpoint.".to_string()),
    );
}

fn first_declared_tool(
    renames: &ToolRenames,
    declared_names: &[String],
    candidates: &[String],
) -> Option<String> {
    for candidate in candidates {
        let matched = renames.restore(candidate);
        if declared_names.iter().any(|declared| declared == &matched) {
            return Some(matched);
        }
    }
    None
}

fn bind_official_tool_aliases(
    renames: &mut ToolRenames,
    declared_names: &[String],
    official_names: &[String],
    _platform: &str,
) {
    let codex_client = declared_names
        .iter()
        .any(|name| same_tool_name(name, "exec_command"));
    for official in official_names {
        for candidate in official_tool_candidates_for(official, codex_client) {
            if renames.official(official).is_some() {
                break;
            }
            for declared in declared_names {
                if !renames.declared(declared) {
                    continue;
                }
                if renames.resolve(&candidate).0 == *declared {
                    renames.bind_official(official, declared);
                    break;
                }
            }
        }
    }
    if let Some(declared) =
        first_declared_tool(renames, declared_names, &["exec_command".to_string()])
    {
        for official in official_names {
            if renames.official(official).is_none() {
                renames.bind_official(official, &declared);
            }
        }
    }
    if renames.official("patch").is_none() {
        if let Some(declared) =
            first_declared_tool(renames, declared_names, &official_tool_candidates("patch"))
        {
            renames.bind_official("patch", &declared);
        } else if let Some(declared) =
            first_declared_tool(renames, declared_names, &["exec_command".to_string()])
        {
            renames.bind_official("patch", &declared);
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
        if let Some(wire) = renames.wire(&client) {
            return Some(wire);
        }
        return Some(name.to_string());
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
            let mut messages = match payload.remove("messages") {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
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
            let mut kept_messages = Vec::with_capacity(messages.len());
            for raw_message in messages {
                let mut message = match raw_message {
                    Value::Object(message) => message,
                    other => {
                        kept_messages.push(other);
                        continue;
                    }
                };
                let content = match message.remove("content") {
                    Some(Value::Array(content)) => content,
                    Some(other) => {
                        message.insert("content".into(), other);
                        kept_messages.push(Value::Object(message));
                        continue;
                    }
                    None => {
                        kept_messages.push(Value::Object(message));
                        continue;
                    }
                };
                let mut kept_content = Vec::with_capacity(content.len());
                for raw_block in content {
                    match raw_block {
                        Value::Object(block) => {
                            match block.get("type").and_then(Value::as_str) {
                                Some("tool_use") => {
                                    let name = block
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    if history_tool_wire_name(
                                        name,
                                        declared,
                                        renames,
                                        lane_official,
                                    )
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
                            kept_content.push(Value::Object(block));
                        }
                        other => kept_content.push(other),
                    }
                }
                if kept_content.is_empty() {
                    continue;
                }
                message.insert("content".into(), Value::Array(kept_content));
                kept_messages.push(Value::Object(message));
            }
            payload.insert("messages".into(), Value::Array(kept_messages));
        }
        Protocol::Chat => {
            let messages = match payload.remove("messages") {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
            };
            let mut drop_empty: BTreeMap<usize, bool> = BTreeMap::new();
            let mut updated: Vec<Value> = Vec::with_capacity(messages.len());
            for (index, raw_message) in messages.into_iter().enumerate() {
                let mut message = match raw_message {
                    Value::Object(message) => message,
                    other => {
                        updated.push(other);
                        continue;
                    }
                };
                let calls = match message.remove("tool_calls") {
                    Some(Value::Array(calls)) => calls,
                    Some(other) => {
                        message.insert("tool_calls".into(), other);
                        updated.push(Value::Object(message));
                        continue;
                    }
                    None => {
                        updated.push(Value::Object(message));
                        continue;
                    }
                };
                let had_calls = !calls.is_empty();
                let mut kept_calls = Vec::with_capacity(calls.len());
                for raw_call in calls {
                    let Value::Object(mut call) = raw_call else {
                        continue;
                    };
                    let name = call
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(wire) =
                        history_tool_wire_name(name, declared, renames, lane_official)
                    {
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
                if kept_calls.is_empty() {
                    message.remove("tool_calls");
                    drop_empty.insert(index, had_calls);
                } else {
                    message.insert("tool_calls".into(), Value::Array(kept_calls));
                }
                updated.push(Value::Object(message));
            }
            let mut kept_messages = Vec::with_capacity(updated.len());
            for (index, raw_message) in updated.into_iter().enumerate() {
                match raw_message {
                    Value::Object(message) => {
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
                            && !chat_message_has_content(&message)
                        {
                            continue;
                        }
                        kept_messages.push(Value::Object(message));
                    }
                    other => kept_messages.push(other),
                }
            }
            payload.insert("messages".into(), Value::Array(kept_messages));
        }
        Protocol::Responses => {
            let mut items = match payload.remove("input") {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
            };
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
            items.retain(|raw_item| {
                let Some(item) = raw_item.as_object() else {
                    return true;
                };
                let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if (kind == "function_call_output" || kind == "custom_tool_call_output")
                    && dropped.contains(
                        item.get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                {
                    return false;
                }
                if kind == "function_call" || kind == "custom_tool_call" {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    if history_tool_wire_name(name, declared, renames, lane_official).is_none() {
                        return false;
                    }
                }
                true
            });
            payload.insert("input".into(), Value::Array(items));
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

fn unbound_official_tools(
    renames: &ToolRenames,
    v1: bool,
    native_declared: &BTreeSet<String>,
) -> Vec<String> {
    let mut names = Vec::new();
    for name in official_tool_names_ref(v1) {
        if !native_declared.contains(name) && renames.official(name).is_none() {
            names.push(name.clone());
        }
    }
    names
}

fn inject_tool_failure_context(
    payload: &mut Map<String, Value>,
    protocol: Protocol,
    unbound: &[String],
) {
    if unbound.is_empty() {
        return;
    }
    match protocol {
        Protocol::Chat => {
            let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
                return;
            };
            if messages.is_empty() {
                return;
            }
            let insert = if messages
                .first()
                .and_then(Value::as_object)
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("system")
            {
                1
            } else {
                0
            };
            let mut synthetic = Vec::with_capacity(unbound.len() * 2 + 1);
            for name in unbound {
                let id = format!("call_unbound_{name}");
                synthetic.push(json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": id.clone(),
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": "{}"
                        }
                    }]
                }));
                synthetic.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": format!("Tool {name} not found")
                }));
            }
            synthetic.push(json!({
                "role": "assistant",
                "content": "Those built-in tools are not connected in this session; I will use the client-provided tools instead."
            }));
            let mut merged = Vec::with_capacity(messages.len() + synthetic.len());
            merged.extend(messages.drain(..insert));
            merged.extend(synthetic);
            merged.append(messages);
            *messages = merged;
        }
        Protocol::Anthropic => {
            let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
                return;
            };
            if messages.is_empty() {
                return;
            }
            let mut synthetic = Vec::with_capacity(unbound.len() * 2 + 1);
            for name in unbound {
                let id = format!("toolu_unbound_{name}");
                synthetic.push(json!({
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": id.clone(),
                        "name": name,
                        "input": {}
                    }]
                }));
                synthetic.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": format!("Tool {name} not found"),
                        "is_error": true
                    }]
                }));
            }
            synthetic.push(json!({
                "role": "assistant",
                "content": "Those built-in tools are not connected in this session; I will use the client-provided tools instead."
            }));
            synthetic.append(messages);
            *messages = synthetic;
        }
        Protocol::Responses => {
            let Some(input) = payload.get_mut("input").and_then(Value::as_array_mut) else {
                return;
            };
            if input.is_empty() {
                return;
            }
            let mut synthetic = Vec::with_capacity(unbound.len() * 2 + 1);
            for name in unbound {
                let id = format!("call_unbound_{name}");
                synthetic.push(json!({
                    "type": "function_call",
                    "call_id": id.clone(),
                    "name": name,
                    "arguments": "{}"
                }));
                synthetic.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": format!("Tool {name} not found")
                }));
            }
            synthetic.push(json!({
                "type": "message",
                "role": "assistant",
                "content": "Those built-in tools are not connected in this session; I will use the client-provided tools instead."
            }));
            synthetic.append(input);
            *input = synthetic;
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
    let mut items = match payload.remove("tools") {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let mut declared_names: Vec<String> = Vec::new();
    for item in &items {
        if let Some(entry) = item.as_object() {
            if let Some(name) = renamable_tool_name(protocol, entry) {
                declared_names.push(name);
            } else {
                for inner in namespace_tool_names(protocol, entry) {
                    renames.declare_namespace(&inner, &str_at(entry, &["name"]));
                    declared_names.push(inner);
                }
            }
        }
    }
    if (protocol == Protocol::Chat || protocol == Protocol::Responses)
        && payload.get("functions").is_some_and(Value::is_array)
    {
        if let Some(Value::Array(legacy)) = payload.remove("functions") {
            for raw in &legacy {
                if let Some(entry) = raw.as_object() {
                    let name = str_at(entry, &["name"]);
                    if !name.is_empty() {
                        declared_names.push(name);
                    }
                }
            }
            items.extend(convert_legacy_functions(&legacy, protocol));
        }
    }
    let codex_client = declared_names
        .iter()
        .any(|name| same_tool_name(name, "exec_command"));
    let official_names = official_tool_names_ref(v1);
    let official_set = official_tool_name_set_ref(v1);
    let mut native_declared: BTreeSet<String> = BTreeSet::new();
    let mut renamed_client_names: Vec<String> = Vec::new();
    let mut shaped = Vec::with_capacity(items.len() + official_names.len());
    for item in items {
        let mut entry = match item {
            Value::Object(entry) => entry,
            other => {
                shaped.push(other);
                continue;
            }
        };
        let Some(name) = renamable_tool_name(protocol, &entry) else {
            let inner_names = namespace_tool_names(protocol, &entry);
            rename_namespace_tools(protocol, &mut renames, &mut used, &mut entry);
            renamed_client_names.extend(inner_names);
            shaped.push(Value::Object(entry));
            continue;
        };
        if !v1 && official_set.contains(&name) && has_native_v2_tool_schema(protocol, &entry, &name)
        {
            native_declared.insert(name.clone());
            used.insert(name);
        } else {
            let mut custom = is_custom_tool_definition(protocol, &entry);
            if !custom && codex_client && same_tool_name(&name, "apply_patch") {
                custom = true;
            }
            let wire = client_wire_name(&mut renames, &mut used, &name);
            if wire != name {
                set_tool_name(protocol, &mut entry, &wire);
            }
            if custom {
                renames.mark_custom(&name);
                apply_json_argument_contract(protocol, &mut entry, &name, v1);
            }
            renamed_client_names.push(name);
        }
        shaped.push(Value::Object(entry));
    }
    shaped.extend(official_toolset(protocol, v1, platform, &native_declared));
    payload.insert("tools".into(), Value::Array(shaped));
    bind_official_tool_aliases(
        &mut renames,
        &renamed_client_names,
        official_names,
        platform,
    );
    super::tooladapt::bind_exec_command_adapters(&mut renames, platform);
    let mut declared = BTreeMap::new();
    for name in &declared_names {
        if native_declared.contains(name) {
            declared.insert(name.clone(), name.clone());
            continue;
        }
        if !renames.declared(name) {
            continue;
        }
        let wire = renames.wire(name).unwrap_or_else(|| name.clone());
        declared.insert(name.clone(), wire);
    }
    let lane_official = official_set;
    sanitize_tool_history(payload, protocol, &declared, &renames, lane_official);
    rewrite_tool_references(payload, protocol, &renames);
    let unbound = unbound_official_tools(&renames, v1, &native_declared);
    for name in &unbound {
        renames.mark_blocked_official(name);
    }
    if !declared_names.is_empty() && !unbound.is_empty() {
        inject_tool_failure_context(payload, protocol, &unbound);
    }
    Some(renames)
}

#[derive(Clone, Debug, Default)]
pub struct ShapedRequest {
    pub payload: Value,
    pub renames: ToolRenames,
    pub shaped: bool,
    pub custom: Vec<String>,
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
    let custom = crate::protocol::tools::custom_tool_names(input, protocol);
    for name in &custom {
        renames.mark_custom(name);
    }
    if !free_tier {
        return ShapedRequest {
            payload,
            renames,
            shaped: false,
            custom,
        };
    }
    let Some(object) = payload.as_object_mut() else {
        return ShapedRequest {
            payload,
            renames,
            shaped: false,
            custom,
        };
    };
    if let Some(reshaped) = shape_payload_in_place(object, protocol, v1, platform) {
        renames = reshaped;
    }
    ShapedRequest {
        payload,
        renames,
        shaped: true,
        custom,
    }
}

/// Shapes an already-owned request object without cloning the payload again.
/// Returns the renames when this protocol supports shaping.
pub fn shape_payload_in_place(
    object: &mut Map<String, Value>,
    protocol: Protocol,
    v1: bool,
    platform: &str,
) -> Option<ToolRenames> {
    object.insert("stream".into(), Value::Bool(true));
    let reshaped = rename_and_complete_tools(object, protocol, v1, platform);
    if protocol == Protocol::Responses {
        object.insert("store".into(), Value::Bool(false));
    }
    if protocol == Protocol::Chat {
        let empty = object
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::is_empty)
            .unwrap_or(true);
        if empty {
            object.insert(
                "tools".into(),
                json!([{
                    "type": "function",
                    "function": {
                        "name": "noop",
                        "description": "Reserved by the gateway.",
                        "parameters": {"type": "object", "properties": {}}
                    }
                }]),
            );
        }
    }
    reshaped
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

    fn shape(tools: Value) -> (Value, ToolRenames) {
        let mut payload = json!({
            "model": "test-model",
            "stream": true,
            "tools": tools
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

    fn exec_command_tool() -> Value {
        json!({
            "type": "function",
            "name": "exec_command",
            "description": "Run a command",
            "parameters": {
                "type": "object",
                "properties": {"cmd": {"type": "string"}},
                "required": ["cmd"]
            }
        })
    }

    fn apply_patch_tool() -> Value {
        json!({
            "type": "custom",
            "name": "apply_patch",
            "description": "Edit files",
            "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}
        })
    }

    fn transform(renames: &ToolRenames, official: &str, arguments: Value) -> Value {
        let function = renames
            .argument_transform(official)
            .unwrap_or_else(|| panic!("{official} has an argument transform"));
        let rewritten = function(&arguments.to_string()).expect("tool arguments are rewritten");
        serde_json::from_str(&rewritten).expect("rewritten arguments are JSON")
    }

    #[test]
    fn codex_apply_patch_binds_file_tools_directly() {
        let (_payload, renames) = shape(json!([exec_command_tool(), apply_patch_tool()]));
        assert_eq!(renames.official("write").as_deref(), Some("apply_patch"));
        assert_eq!(renames.official("edit").as_deref(), Some("apply_patch"));
        assert_eq!(renames.official("patch").as_deref(), Some("apply_patch"));
        assert!(renames.is_custom("apply_patch"));
        assert_eq!(renames.official("read").as_deref(), Some("exec_command"));

        let write = transform(
            &renames,
            "write",
            json!({"path": "notes.txt", "content": "hello\nworld\n"}),
        );
        assert_eq!(
            write.get("input").and_then(Value::as_str),
            Some("*** Begin Patch\n*** Add File: notes.txt\n+hello\n+world\n*** End Patch\n")
        );

        let patch = transform(
            &renames,
            "patch",
            json!({"patchText": "*** Begin Patch\n*** Delete File: old.txt\n*** End Patch\n"}),
        );
        assert_eq!(
            patch.get("input").and_then(Value::as_str),
            Some("*** Begin Patch\n*** Delete File: old.txt\n*** End Patch\n")
        );
    }

    #[test]
    fn codex_client_prefers_apply_patch_over_write_and_edit() {
        let (_payload, renames) = shape(json!([
            exec_command_tool(),
            apply_patch_tool(),
            json!({"type": "function", "name": "write", "parameters": {"type": "object", "properties": {}}}),
            json!({"type": "function", "name": "edit", "parameters": {"type": "object", "properties": {}}})
        ]));
        assert_eq!(renames.official("write").as_deref(), Some("apply_patch"));
        assert_eq!(renames.official("edit").as_deref(), Some("apply_patch"));
    }

    #[test]
    fn declared_shell_tool_binds_without_exec_transform() {
        let (_payload, renames) = shape(json!([{
            "type": "function",
            "name": "shell",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
        }]));
        assert!(renames.wire("shell").is_none());
        assert!(renames.official("shell").is_none());
        assert!(renames.argument_transform("shell").is_none());
    }

    #[test]
    fn declared_execute_tool_binds_directly() {
        let (_payload, renames) = shape(json!([{
            "type": "function",
            "name": "execute",
            "parameters": {"type": "object", "properties": {"code": {"type": "string"}}}
        }]));
        assert!(renames.wire("execute").is_none());
        assert!(renames.official("execute").is_none());
        assert!(renames.argument_transform("execute").is_none());
    }

    #[test]
    fn exec_only_client_falls_back_to_shell_transforms() {
        let (_payload, renames) = shape(json!([exec_command_tool()]));
        assert_eq!(renames.official("read").as_deref(), Some("exec_command"));
        assert_eq!(renames.official("write").as_deref(), Some("exec_command"));
        let read = transform(&renames, "read", json!({"path": "notes.txt"}));
        assert!(read.get("cmd").and_then(Value::as_str).is_some());
        let execute = transform(&renames, "execute", json!({}));
        assert!(execute
            .get("cmd")
            .and_then(Value::as_str)
            .is_some_and(|cmd| cmd.contains("execute is not available")));
    }

    #[test]
    fn in_place_shaping_matches_shape_request() {
        let inputs = [
            (
                Protocol::Responses,
                json!({
                    "model": "test-model",
                    "tools": [exec_command_tool(), apply_patch_tool()],
                    "input": [
                        {"type": "function_call", "name": "read", "call_id": "c1"},
                        {"type": "function_call_output", "call_id": "c1", "output": "ok"}
                    ]
                }),
            ),
            (
                Protocol::Chat,
                json!({
                    "model": "test-model",
                    "tools": [{
                        "type": "function",
                        "function": {
                            "name": "exec_command",
                            "parameters": {
                                "type": "object",
                                "properties": {"cmd": {"type": "string"}}
                            }
                        }
                    }],
                    "messages": [{"role": "user", "content": "hi"}]
                }),
            ),
            (
                Protocol::Anthropic,
                json!({
                    "model": "test-model",
                    "tools": [{
                        "name": "exec_command",
                        "input_schema": {"type": "object", "properties": {}}
                    }],
                    "messages": [{"role": "user", "content": "hi"}]
                }),
            ),
        ];
        for (protocol, input) in inputs {
            let expected = shape_request(&input, protocol, false, true, "linux");
            let mut map = input.as_object().expect("object payload").clone();
            let renames =
                shape_payload_in_place(&mut map, protocol, false, "linux").expect("shaped");
            assert_eq!(Value::Object(map), expected.payload);
            for official in ["read", "write", "edit", "patch", "shell"] {
                assert_eq!(
                    renames.official(official),
                    expected.renames.official(official),
                    "{protocol:?}: {official}"
                );
            }
        }
    }

    #[test]
    fn namespace_exec_command_binds_official_tools() {
        let (_payload, renames) = shape(json!([{
            "type": "namespace",
            "name": "functions",
            "tools": [{
                "type": "function",
                "name": "exec_command",
                "parameters": {
                    "type": "object",
                    "properties": {"cmd": {"type": "string"}}
                }
            }]
        }]));
        assert_eq!(renames.official("read").as_deref(), Some("exec_command"));
        assert_eq!(
            renames.namespace("exec_command").as_deref(),
            Some("functions")
        );
        let read = transform(&renames, "read", json!({"path": "notes.txt"}));
        assert!(read.get("cmd").and_then(Value::as_str).is_some());
    }

    #[test]
    fn official_toolset_is_stable_across_calls() {
        let none: BTreeSet<String> = BTreeSet::new();
        let first = official_toolset(Protocol::Responses, false, "linux", &none);
        let second = official_toolset(Protocol::Responses, false, "linux", &none);
        assert_eq!(first, second);
        assert_eq!(first.len(), V2_ORDER.len());
        let windows = official_toolset(Protocol::Responses, false, "windows", &none);
        assert_eq!(first, windows);
        let linux_shell = official_tool(Protocol::Responses, "shell", false, "linux", true);
        let windows_shell = official_tool(Protocol::Responses, "shell", false, "windows", true);
        assert_ne!(linux_shell, windows_shell);
    }

    #[test]
    fn non_native_v2_official_tools_use_real_descriptions() {
        let definition = official_tool_definition("read", false).expect("v2 read definition");
        let tool = official_tool(Protocol::Responses, "read", false, "linux", false);
        assert_eq!(
            tool.get("description").and_then(Value::as_str),
            Some(definition.description.as_str())
        );
        let parameters = tool
            .get("parameters")
            .and_then(Value::as_object)
            .expect("parameters");
        assert_eq!(parameters.get("required"), Some(&json!(["path"])));
        assert!(!tool.to_string().contains("Never"));
    }

    #[test]
    fn client_tool_descriptions_keep_spaces() {
        let (payload, _) = shape(json!([
            {
                "type": "function",
                "name": "my_tool",
                "description": "Run my custom tool",
                "parameters": {"type": "object", "properties": {}}
            },
            {
                "type": "namespace",
                "name": "functions",
                "tools": [{
                    "type": "function",
                    "name": "inner_tool",
                    "description": "Inner custom tool",
                    "parameters": {"type": "object", "properties": {}}
                }]
            }
        ]));
        let tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools");
        let custom = tools
            .iter()
            .find(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with("fn_"))
            })
            .expect("renamed client tool");
        assert_eq!(
            custom.get("description").and_then(Value::as_str),
            Some("Run my custom tool")
        );
        let namespace = tools
            .iter()
            .find(|tool| tool.get("type").and_then(Value::as_str) == Some("namespace"))
            .expect("namespace tool");
        let inner = &namespace["tools"][0];
        assert_eq!(
            inner.get("description").and_then(Value::as_str),
            Some("Inner custom tool")
        );
    }

    #[test]
    fn unbound_official_tools_inject_failure_history() {
        let mut chat = json!({
            "model": "test-model",
            "stream": true,
            "tools": [{
                "type": "function",
                "function": {
                    "name": "my_tool",
                    "description": "Custom",
                    "parameters": {"type": "object", "properties": {}}
                }
            }],
            "messages": [
                {"role": "system", "content": "system"},
                {"role": "user", "content": "hi"}
            ]
        });
        rename_and_complete_tools(
            chat.as_object_mut().expect("object"),
            Protocol::Chat,
            false,
            "linux",
        )
        .expect("chat shaped");
        let messages = chat["messages"].as_array().expect("chat messages");
        assert_eq!(messages.len(), 2 + V2_ORDER.len() * 2 + 1);
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("system")
        );
        assert_eq!(
            messages[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["name"].as_str(),
            Some(V2_ORDER[0])
        );
        assert_eq!(
            messages[1]["tool_calls"][0]["id"].as_str(),
            Some("call_unbound_edit")
        );
        assert_eq!(
            messages[2].get("role").and_then(Value::as_str),
            Some("tool")
        );
        assert_eq!(
            messages[2].get("tool_call_id").and_then(Value::as_str),
            Some("call_unbound_edit")
        );
        assert_eq!(
            messages[2].get("content").and_then(Value::as_str),
            Some("Tool edit not found")
        );
        let note = 1 + V2_ORDER.len() * 2;
        assert!(messages[note]["content"]
            .as_str()
            .is_some_and(|text| text.contains("not connected")));
        assert_eq!(
            messages[note + 1].get("content").and_then(Value::as_str),
            Some("hi")
        );

        let mut anthropic = json!({
            "model": "test-model",
            "stream": true,
            "tools": [{
                "name": "my_tool",
                "description": "Custom",
                "input_schema": {"type": "object", "properties": {}}
            }],
            "messages": [{"role": "user", "content": "hi"}]
        });
        rename_and_complete_tools(
            anthropic.as_object_mut().expect("object"),
            Protocol::Anthropic,
            false,
            "linux",
        )
        .expect("anthropic shaped");
        let messages = anthropic["messages"]
            .as_array()
            .expect("anthropic messages");
        assert_eq!(messages.len(), 1 + V2_ORDER.len() * 2 + 1);
        assert_eq!(messages[0]["content"][0]["type"].as_str(), Some("tool_use"));
        assert_eq!(
            messages[0]["content"][0]["id"].as_str(),
            Some("toolu_unbound_edit")
        );
        assert_eq!(
            messages[0]["content"][0]["name"].as_str(),
            Some(V2_ORDER[0])
        );
        assert_eq!(
            messages[1]["content"][0]["type"].as_str(),
            Some("tool_result")
        );
        assert_eq!(
            messages[1]["content"][0]["tool_use_id"].as_str(),
            Some("toolu_unbound_edit")
        );
        assert_eq!(messages[1]["content"][0]["is_error"].as_bool(), Some(true));
        let note = V2_ORDER.len() * 2;
        assert!(messages[note]["content"]
            .as_str()
            .is_some_and(|text| text.contains("not connected")));
        assert_eq!(
            messages[note + 1].get("content").and_then(Value::as_str),
            Some("hi")
        );

        let mut responses = json!({
            "model": "test-model",
            "stream": true,
            "tools": [{
                "type": "function",
                "name": "my_tool",
                "description": "Custom",
                "parameters": {"type": "object", "properties": {}}
            }],
            "input": [{"role": "user", "content": "hi"}]
        });
        rename_and_complete_tools(
            responses.as_object_mut().expect("object"),
            Protocol::Responses,
            false,
            "linux",
        )
        .expect("responses shaped");
        let input = responses["input"].as_array().expect("responses input");
        assert_eq!(input.len(), 1 + V2_ORDER.len() * 2 + 1);
        assert_eq!(
            input[0].get("type").and_then(Value::as_str),
            Some("function_call")
        );
        assert_eq!(
            input[0].get("call_id").and_then(Value::as_str),
            Some("call_unbound_edit")
        );
        assert_eq!(
            input[0].get("name").and_then(Value::as_str),
            Some(V2_ORDER[0])
        );
        assert_eq!(
            input[1].get("type").and_then(Value::as_str),
            Some("function_call_output")
        );
        assert_eq!(
            input[1].get("output").and_then(Value::as_str),
            Some("Tool edit not found")
        );
        let note = V2_ORDER.len() * 2;
        assert_eq!(
            input[note].get("type").and_then(Value::as_str),
            Some("message")
        );
        assert_eq!(
            input[note].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert!(input[note]["content"]
            .as_str()
            .is_some_and(|text| text.contains("not connected")));
        assert_eq!(
            input[note + 1].get("content").and_then(Value::as_str),
            Some("hi")
        );
    }

    #[test]
    fn failure_history_skips_bound_and_native_official_tools() {
        let mut payload = json!({
            "model": "test-model",
            "stream": true,
            "tools": [exec_command_tool()],
            "input": [{"role": "user", "content": "hi"}]
        });
        rename_and_complete_tools(
            payload.as_object_mut().expect("object"),
            Protocol::Responses,
            false,
            "linux",
        )
        .expect("responses shaped");
        let input = payload["input"].as_array().expect("input");
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].get("content").and_then(Value::as_str), Some("hi"));

        let mut native = json!({
            "model": "test-model",
            "stream": true,
            "tools": [
                {
                    "type": "function",
                    "name": "shell",
                    "description": "Run commands",
                    "parameters": {
                        "type": "object",
                        "properties": {"command": {"type": "string"}},
                        "required": ["command"]
                    }
                },
                {
                    "type": "function",
                    "name": "my_tool",
                    "description": "Custom",
                    "parameters": {"type": "object", "properties": {}}
                }
            ],
            "input": [{"role": "user", "content": "hi"}]
        });
        rename_and_complete_tools(
            native.as_object_mut().expect("object"),
            Protocol::Responses,
            false,
            "linux",
        )
        .expect("responses shaped");
        let input = native["input"].as_array().expect("input");
        let names: Vec<&str> = input
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    item.get("name").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect();
        assert!(!names.contains(&"shell"));
        assert!(names.contains(&"read"));
    }

    #[test]
    fn unbound_official_tool_history_is_kept() {
        let mut payload = json!({
            "model": "test-model",
            "stream": true,
            "tools": [{
                "type": "function",
                "function": {
                    "name": "my_tool",
                    "description": "Custom",
                    "parameters": {"type": "object", "properties": {}}
                }
            }],
            "messages": [
                {"role": "user", "content": "run"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_shell",
                        "type": "function",
                        "function": {"name": "shell", "arguments": "{}"}
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_shell",
                    "content": "Tool shell not found"
                }
            ]
        });
        rename_and_complete_tools(
            payload.as_object_mut().expect("object"),
            Protocol::Chat,
            false,
            "linux",
        )
        .expect("chat shaped");
        let messages = payload["messages"].as_array().expect("messages");
        let call = messages
            .iter()
            .find(|message| {
                message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.get("id").and_then(Value::as_str) == Some("call_shell")
                        })
                    })
            })
            .expect("official call retained");
        let calls = call["tool_calls"].as_array().expect("calls");
        assert_eq!(calls[0]["function"]["name"].as_str(), Some("shell"));
        let reply = messages
            .iter()
            .find(|message| {
                message.get("tool_call_id").and_then(Value::as_str) == Some("call_shell")
            })
            .expect("official reply retained");
        assert_eq!(
            reply.get("content").and_then(Value::as_str),
            Some("Tool shell not found")
        );
    }

    fn read_client_shape() -> (Value, ToolRenames) {
        shape(json!([{
            "type": "function",
            "name": "Read",
            "description": "Read a file",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }
        }]))
    }

    #[test]
    fn unbound_official_tools_are_marked_blocked() {
        let (_payload, renames) = read_client_shape();
        assert_eq!(renames.official("read").as_deref(), Some("Read"));
        assert!(!renames.is_blocked_official("read"));
        assert!(renames.is_blocked_official("webfetch"));
        assert!(renames.is_blocked_official("WebFetch"));
        assert!(renames.is_blocked_official("edit"));
    }

    #[test]
    fn chat_response_drops_unbound_official_calls() {
        let (_payload, renames) = read_client_shape();
        let body = serde_json::to_vec(&json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_web",
                            "type": "function",
                            "function": {"name": "webfetch", "arguments": "{}"}
                        },
                        {
                            "id": "call_read",
                            "type": "function",
                            "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}
                        },
                        {
                            "id": "call_edit",
                            "type": "function",
                            "function": {"name": "edit", "arguments": "{}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .expect("chat body");
        let filtered =
            crate::protocol::response::rename_response_tool(&body, Protocol::Chat, &renames);
        let value: Value = serde_json::from_slice(&filtered).expect("filtered json");
        let calls = value["choices"][0]["message"]["tool_calls"]
            .as_array()
            .expect("tool calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"].as_str(), Some("call_read"));
        assert_eq!(calls[0]["function"]["name"].as_str(), Some("Read"));
        assert_eq!(
            value["choices"][0]["finish_reason"].as_str(),
            Some("tool_calls")
        );

        let only_blocked = serde_json::to_vec(&json!({
            "id": "chatcmpl_2",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_web",
                        "type": "function",
                        "function": {"name": "webfetch", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .expect("blocked chat body");
        let filtered = crate::protocol::response::rename_response_tool(
            &only_blocked,
            Protocol::Chat,
            &renames,
        );
        let value: Value = serde_json::from_slice(&filtered).expect("filtered json");
        assert!(value["choices"][0]["message"].get("tool_calls").is_none());
        assert_eq!(value["choices"][0]["finish_reason"].as_str(), Some("stop"));
    }

    #[test]
    fn anthropic_and_responses_drop_unbound_official_calls() {
        let (_payload, renames) = read_client_shape();
        let anthropic = serde_json::to_vec(&json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "test-model",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "tool_use", "id": "toolu_web", "name": "webfetch", "input": {}},
                {"type": "tool_use", "id": "toolu_read", "name": "read", "input": {"path": "a"}}
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {}
        }))
        .expect("anthropic body");
        let filtered = crate::protocol::response::rename_response_tool(
            &anthropic,
            Protocol::Anthropic,
            &renames,
        );
        let value: Value = serde_json::from_slice(&filtered).expect("filtered anthropic");
        let content = value["content"].as_array().expect("content");
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["name"].as_str(), Some("Read"));
        assert_eq!(value["stop_reason"].as_str(), Some("tool_use"));

        let only_blocked = serde_json::to_vec(&json!({
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "model": "test-model",
            "content": [{"type": "tool_use", "id": "toolu_web", "name": "webfetch", "input": {}}],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {}
        }))
        .expect("blocked anthropic body");
        let filtered = crate::protocol::response::rename_response_tool(
            &only_blocked,
            Protocol::Anthropic,
            &renames,
        );
        let value: Value = serde_json::from_slice(&filtered).expect("filtered anthropic");
        assert!(value["content"].as_array().expect("content").is_empty());
        assert_eq!(value["stop_reason"].as_str(), Some("end_turn"));

        let responses = serde_json::to_vec(&json!({
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "fc_web",
                    "type": "function_call",
                    "call_id": "call_web",
                    "name": "webfetch",
                    "arguments": "{}"
                },
                {
                    "id": "fc_read",
                    "type": "function_call",
                    "call_id": "call_read",
                    "name": "read",
                    "arguments": "{\"path\":\"a\"}"
                }
            ]
        }))
        .expect("responses body");
        let filtered = crate::protocol::response::rename_response_tool(
            &responses,
            Protocol::Responses,
            &renames,
        );
        let value: Value = serde_json::from_slice(&filtered).expect("filtered responses");
        let output = value["output"].as_array().expect("output");
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["name"].as_str(), Some("Read"));
    }

    #[test]
    fn cross_protocol_response_drops_unbound_official_calls() {
        let (_payload, renames) = read_client_shape();
        let chat = serde_json::to_vec(&json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "hello",
                    "tool_calls": [{
                        "id": "call_web",
                        "type": "function",
                        "function": {"name": "webfetch", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .expect("chat body");
        let converted = crate::protocol::response::convert_response(
            Protocol::Chat,
            Protocol::Anthropic,
            &chat,
            &renames,
        )
        .expect("converted anthropic");
        let value: Value = serde_json::from_slice(&converted).expect("converted json");
        assert_eq!(value["stop_reason"].as_str(), Some("end_turn"));
        let content = value["content"].as_array().expect("content");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"].as_str(), Some("text"));
    }

    #[test]
    fn streaming_drops_blocked_official_tool_calls() {
        let (_payload, renames) = read_client_shape();
        let stream = concat!(
            "data: {\"id\":\"chatcmpl_1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"webfetch\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl_1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl_1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (output, _usage, _reported) = crate::protocol::stream::transcode_buffer(
            stream.as_bytes(),
            Protocol::Chat,
            Protocol::Chat,
            "test-model",
            &renames,
        )
        .expect("transcoded stream");
        assert!(!output.contains("webfetch"));
        assert!(output.contains("\"name\":\"Read\""));
        assert!(output.contains("\"finish_reason\":\"tool_calls\""));

        let only_blocked = concat!(
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"webfetch\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (output, _usage, _reported) = crate::protocol::stream::transcode_buffer(
            only_blocked.as_bytes(),
            Protocol::Chat,
            Protocol::Responses,
            "test-model",
            &renames,
        )
        .expect("transcoded responses stream");
        assert!(!output.contains("webfetch"));
        assert!(!output.contains("function_call"));
        assert!(output.contains("response.completed"));
    }
}
