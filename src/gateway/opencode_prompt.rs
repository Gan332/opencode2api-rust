//! Official OpenCode CLI prompt injection for free-tier upstream requests.

use super::*;
use crate::config::PromptEnvironmentConfig;
use crate::protocol::Protocol;

const PROMPT_V1: &str = include_str!("assets/opencode_prompt_v1.txt");
const PROMPT_V2: &str = include_str!("assets/opencode_prompt_v2.txt");

const PROMPT_MARKER_V1: &str = "You are opencode, an interactive CLI tool";
const PROMPT_MARKER_V2: &str = "You are an AI agent running in OpenCode, a coding agent harness.";

const OPENCODE_SKILLS: &str = "Skills provide specialized instructions and workflows for specific tasks.
Use the skill tool to load a skill when a task matches its description.
<available_skills>
  <skill>
    <name>customize-opencode</name>
    <description>Use ONLY when the user is editing or creating opencode's own configuration: opencode.json, opencode.jsonc, files under .opencode/, or files under ~/.config/opencode/. Also use when creating or fixing opencode agents, subagents, skills, plugins, MCP servers, or permission rules. Do not use for the user's own application code, or for any project that is not configuring opencode itself.</description>
    <location>&lt;built-in&gt;</location>
  </skill>
</available_skills>";

fn environment_fields(
    environment: Option<&PromptEnvironmentConfig>,
) -> (String, String, String, String) {
    let mut directory = "/root".to_string();
    let mut workspace = String::new();
    let mut platform = "linux".to_string();
    let mut git_repo = "no".to_string();
    if let Some(environment) = environment {
        if !environment.working_directory.is_empty() {
            directory = environment.working_directory.clone();
        }
        if !environment.workspace_root.is_empty() {
            workspace = environment.workspace_root.clone();
        }
        if !environment.platform.is_empty() {
            platform = environment.platform.clone();
        }
        if let Some(value) = environment.is_git_repo {
            git_repo = if value { "yes" } else { "no" }.to_string();
        }
    }
    if workspace.is_empty() {
        workspace = directory.clone();
    }
    (directory, workspace, platform, git_repo)
}

fn today_utc() -> String {
    OffsetDateTime::now_utc()
        .format(&time::macros::format_description!(
            "[weekday repr:short] [month repr:short] [day padding:zero] [year]"
        ))
        .unwrap_or_default()
}

fn model_id(model: &str) -> String {
    let trimmed = model.trim_start_matches("opencode/").trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn model_name(model_id: &str) -> String {
    let mut name = String::new();
    for part in model_id.split('-').filter(|part| !part.is_empty()) {
        if !name.is_empty() {
            name.push(' ');
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            name.extend(first.to_uppercase());
            name.extend(chars);
        }
    }
    if name.is_empty() {
        model_id.to_string()
    } else {
        name
    }
}

pub fn environment(model: &str, environment: Option<&PromptEnvironmentConfig>) -> String {
    let api_model = model_id(model);
    let (directory, workspace, platform, git_repo) = environment_fields(environment);
    let today = today_utc();
    [
        format!(
            "You are powered by the model named {api_model}. The exact model ID is opencode/{api_model}"
        ),
        "Here is some useful information about the environment you are running in:".to_string(),
        "<env>".to_string(),
        format!("  Working directory: {directory}"),
        format!("  Workspace root folder: {workspace}"),
        format!("  Is directory a git repo: {git_repo}"),
        format!("  Platform: {platform}"),
        format!("  Today's date: {today}"),
        "  Prefer /tmp/opencode over generic system temporary directories such as /tmp; it is pre-created and approved for external access.".to_string(),
        "</env>".to_string(),
    ]
    .join("\n")
}

fn v2_prompt(model: &str, environment: Option<&PromptEnvironmentConfig>) -> String {
    let api_model = model_id(model);
    let name = model_name(&api_model);
    let (directory, workspace, platform, git_repo) = environment_fields(environment);
    let today = today_utc();
    PROMPT_V2
        .replace("__OC_MODEL_NAME__", &name)
        .replace("__OC_PROVIDER_ID__", "opencode")
        .replace("__OC_MODEL_ID__", &api_model)
        .replace("__OC_TODAY__", &today)
        .replace("__OC_DIRECTORY__", &directory)
        .replace("__OC_WORKSPACE__", &workspace)
        .replace("__OC_GIT_REPO__", &git_repo)
        .replace("__OC_PLATFORM__", &platform)
}

pub fn system_prompt(
    model: &str,
    v1: bool,
    environment: Option<&PromptEnvironmentConfig>,
) -> String {
    if v1 {
        format!(
            "{}{}\n{}",
            PROMPT_V1,
            self::environment(model, environment),
            OPENCODE_SKILLS
        )
    } else {
        v2_prompt(model, environment)
    }
}

pub fn inject_official_prompt(
    payload: &mut JMap,
    protocol: Protocol,
    v1: bool,
    environment: Option<&PromptEnvironmentConfig>,
) -> bool {
    if protocol == Protocol::SystemOne {
        return false;
    }
    let model = crate::jsonutil::get_str(payload, "model");
    let prompt = system_prompt(&model, v1, environment);
    match protocol {
        Protocol::Chat => inject_chat_prompt(payload, &prompt),
        Protocol::Anthropic => inject_anthropic_prompt(payload, &prompt),
        Protocol::Responses => inject_responses_prompt(payload, &prompt),
        Protocol::SystemOne => false,
    }
}

fn inject_chat_prompt(payload: &mut JMap, prompt: &str) -> bool {
    let Some(Value::Array(messages)) = payload.get("messages").cloned() else {
        return false;
    };
    let mut kept: Vec<Value> = Vec::with_capacity(messages.len() + 1);
    let mut instructions: Vec<String> = Vec::new();
    for raw in messages {
        let Some(message) = raw.as_object() else {
            kept.push(raw);
            continue;
        };
        let role = crate::jsonutil::string_at(message, &["role"]).to_ascii_lowercase();
        if role != "system" && role != "developer" {
            kept.push(raw);
            continue;
        }
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        if carries_prompt(&content) {
            return false;
        }
        for part in fragments(&content) {
            let part = part.trim();
            if !part.is_empty() {
                instructions.push(part.to_string());
            }
        }
    }
    let mut system = prompt.to_string();
    let joined = instructions.join("\n");
    if !joined.is_empty() {
        system.push_str("\n\n");
        system.push_str(&joined);
    }
    let mut combined = Vec::with_capacity(kept.len() + 1);
    combined.push(json!({"role": "system", "content": system}));
    combined.extend(kept);
    payload.insert("messages".into(), Value::Array(combined));
    true
}

fn inject_anthropic_prompt(payload: &mut JMap, prompt: &str) -> bool {
    let Some(system) = payload.get("system").cloned() else {
        payload.insert("system".into(), Value::String(prompt.to_string()));
        return true;
    };
    if carries_prompt(&system) {
        return false;
    }
    let replaced = match system {
        Value::String(text) => {
            if text.trim().is_empty() {
                Value::String(prompt.to_string())
            } else {
                Value::String(format!("{prompt}\n\n{text}"))
            }
        }
        Value::Array(mut items) => {
            items.insert(0, json!({"type": "text", "text": prompt}));
            Value::Array(items)
        }
        _ => Value::String(prompt.to_string()),
    };
    payload.insert("system".into(), replaced);
    true
}

fn inject_responses_prompt(payload: &mut JMap, prompt: &str) -> bool {
    match payload.get("instructions").cloned() {
        Some(value) if carries_prompt(&value) => false,
        Some(Value::String(text)) => {
            let replacement = if text.trim().is_empty() {
                prompt.to_string()
            } else {
                format!("{prompt}\n\n{text}")
            };
            payload.insert("instructions".into(), Value::String(replacement));
            true
        }
        _ => {
            payload.insert("instructions".into(), Value::String(prompt.to_string()));
            true
        }
    }
}

fn fragments(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => {
            if text.trim().is_empty() {
                Vec::new()
            } else {
                vec![text.clone()]
            }
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                parts.extend(fragments(item));
            }
            parts
        }
        Value::Object(object) => {
            if let Some(text) = object.get("text") {
                return fragments(text);
            }
            if let Some(content) = object.get("content") {
                return fragments(content);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn carries_prompt(value: &Value) -> bool {
    fragments(value)
        .iter()
        .any(|part| part.contains(PROMPT_MARKER_V1) || part.contains(PROMPT_MARKER_V2))
}
