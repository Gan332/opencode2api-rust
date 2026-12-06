//! Client environment declarations embedded in prompts.

use crate::config::PromptEnvironmentConfig;
use crate::jsonutil::{self, JMap};
use crate::protocol::Protocol;
use anyhow::{anyhow, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

pub const MAX_VALUE_LENGTH: usize = 4096;

pub fn copy_prompt_environment(
    source: Option<&PromptEnvironmentConfig>,
) -> PromptEnvironmentConfig {
    match source {
        Some(value) => value.clone(),
        None => PromptEnvironmentConfig::default(),
    }
}

pub fn decode_client_environment(raw: &Value) -> Result<PromptEnvironmentConfig> {
    let object = raw
        .as_object()
        .ok_or_else(|| anyhow!("client_environment must be an object"))?;
    let mut environment = PromptEnvironmentConfig::default();
    for (name, value) in object {
        match name.as_str() {
            "working_directory" | "workspace_root" | "platform" => {
                let text = value
                    .as_str()
                    .ok_or_else(|| anyhow!("client_environment.{name} must be a string"))?;
                match name.as_str() {
                    "working_directory" => environment.working_directory = text.to_string(),
                    "workspace_root" => environment.workspace_root = text.to_string(),
                    _ => environment.platform = text.to_string(),
                }
            }
            "is_git_repo" => {
                let value = value
                    .as_bool()
                    .ok_or_else(|| anyhow!("client_environment.is_git_repo must be a boolean"))?;
                environment.is_git_repo = Some(value);
            }
            _ => return Err(anyhow!("client_environment contains an unsupported field")),
        }
    }
    normalize_client_environment(&mut environment)?;
    Ok(environment)
}

pub fn normalize_client_environment(environment: &mut PromptEnvironmentConfig) -> Result<()> {
    for (name, value) in [
        ("working_directory", environment.working_directory.as_str()),
        ("workspace_root", environment.workspace_root.as_str()),
        ("platform", environment.platform.as_str()),
    ] {
        if value.len() > MAX_VALUE_LENGTH {
            return Err(anyhow!(
                "client_environment.{name} must not exceed 4096 bytes"
            ));
        }
        if value.chars().any(|character| {
            character.is_control()
                || character == '\u{2028}'
                || character == '\u{2029}'
                || character == '<'
                || character == '>'
        }) {
            return Err(anyhow!(
                "client_environment.{name} must not contain control characters, line separators, or angle brackets"
            ));
        }
    }
    environment.normalize().map_err(|error| {
        anyhow!(error
            .to_string()
            .replace("upstream.prompt_environment.", "client_environment."))
    })
}

pub fn extract_client_environment(
    payload: &mut JMap,
    protocol: Protocol,
    fallback: Option<&PromptEnvironmentConfig>,
) -> Result<(PromptEnvironmentConfig, bool)> {
    if let Some(raw) = payload.get("client_environment").cloned() {
        let environment = decode_client_environment(&raw)?;
        payload.remove("client_environment");
        return Ok((environment, true));
    }
    let (environment, found) = native_client_environment(payload, protocol);
    if found {
        return Ok((environment, false));
    }
    Ok((copy_prompt_environment(fallback), false))
}

pub fn native_client_environment(
    payload: &JMap,
    protocol: Protocol,
) -> (PromptEnvironmentConfig, bool) {
    let mut environment = PromptEnvironmentConfig::default();
    let mut found = false;
    let mut valid = true;
    let mut latest = PromptEnvironmentConfig::default();
    let mut updated = false;
    let field = match protocol {
        Protocol::Chat => "messages",
        Protocol::Anthropic => {
            if let Some(system) = payload.get("system") {
                apply_instructions(system, &mut environment, &mut found, &mut valid);
            }
            "messages"
        }
        Protocol::Responses => {
            if let Some(instructions) = payload.get("instructions") {
                apply_instructions(instructions, &mut environment, &mut found, &mut valid);
            }
            if let Some(input) = payload.get("input") {
                if let Some(text) = input.as_str() {
                    apply_user(
                        &Value::String(text.to_string()),
                        &mut latest,
                        &mut updated,
                        &mut valid,
                    );
                }
            }
            "input"
        }
        Protocol::SystemOne => return (environment, false),
    };
    let items = jsonutil::slice_at(payload, &[field]);
    if !items.is_empty() {
        for raw in items {
            let Some(message) = raw.as_object() else {
                continue;
            };
            let kind = jsonutil::string_at(message, &["type"]);
            if !kind.is_empty() && kind != "message" {
                continue;
            }
            let role = jsonutil::string_at(message, &["role"]);
            match role.as_str() {
                "system" | "developer" => {
                    if let Some(content) = message.get("content") {
                        apply_instructions(content, &mut environment, &mut found, &mut valid);
                    }
                }
                "user" => {
                    if let Some(content) = message.get("content") {
                        apply_user(content, &mut latest, &mut updated, &mut valid);
                    }
                }
                _ => {}
            }
        }
    }
    if updated {
        return (latest, true);
    }
    if !valid {
        return (PromptEnvironmentConfig::default(), true);
    }
    (environment, found)
}

fn apply_instructions(
    content: &Value,
    environment: &mut PromptEnvironmentConfig,
    found: &mut bool,
    valid: &mut bool,
) {
    for text in client_environment_texts(content) {
        let (candidate, present, well_formed) = parse_environment_blocks(&text);
        if !present {
            continue;
        }
        *found = true;
        if !well_formed || !merge_client_environment(environment, &candidate) {
            *valid = false;
        }
    }
}

fn apply_user(
    content: &Value,
    latest: &mut PromptEnvironmentConfig,
    updated: &mut bool,
    valid: &mut bool,
) {
    let texts = client_environment_texts(content);
    if let Some(blocks) = content.as_array() {
        if blocks.len() != texts.len() {
            return;
        }
    }
    let (update, present, well_formed) = parse_codex_environment(&texts.join("\n"));
    if present {
        *latest = PromptEnvironmentConfig::default();
        *updated = true;
        if well_formed {
            *latest = update;
        } else {
            *valid = false;
        }
    }
}

fn client_environment_texts(content: &Value) -> Vec<String> {
    if let Some(text) = content.as_str() {
        return vec![text.to_string()];
    }
    let mut texts = Vec::new();
    if let Some(blocks) = content.as_array() {
        for block in blocks {
            let Some(object) = block.as_object() else {
                continue;
            };
            let kind = jsonutil::string_at(object, &["type"]);
            if kind != "text" && kind != "input_text" {
                continue;
            }
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                texts.push(text.to_string());
            }
        }
    }
    texts
}

fn parse_environment_blocks(text: &str) -> (PromptEnvironmentConfig, bool, bool) {
    let mut environment = PromptEnvironmentConfig::default();
    let mut found = false;
    let mut inside = false;
    let mut valid = true;
    let mut fence: Option<(char, usize)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if !inside && line.len() >= 3 && (line.starts_with('`') || line.starts_with('~')) {
            let first = line.chars().next().unwrap_or('`');
            let length = line
                .chars()
                .take_while(|character| *character == first)
                .count();
            if fence.is_none() && length >= 3 {
                fence = Some((first, length));
                continue;
            }
            if let Some((character, opening)) = fence {
                if first == character && length >= opening && line[length..].trim().is_empty() {
                    fence = None;
                    continue;
                }
            }
        }
        if fence.is_some() {
            continue;
        }
        match line {
            "<env>" => {
                if inside {
                    valid = false;
                }
                found = true;
                inside = true;
            }
            "</env>" => {
                if !inside {
                    valid = false;
                }
                found = true;
                inside = false;
            }
            _ => {
                if !inside {
                    continue;
                }
                let Some((label, value)) = line.split_once(':') else {
                    continue;
                };
                let field = match label.trim() {
                    "Working directory" => "working_directory",
                    "Workspace root folder" => "workspace_root",
                    "Is directory a git repo" => "is_git_repo",
                    "Platform" => "platform",
                    _ => continue,
                };
                if !add_native_value(&mut environment, field, value.trim()) {
                    valid = false;
                }
            }
        }
    }
    (environment, found, valid && !inside)
}

static ENVIRONMENT_CONTEXT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)<environment_context>\s*(.*)\s*</environment_context>").unwrap());
static FIELD_TAG: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"<([A-Za-z_][A-Za-z0-9_]*)>([^<]*)</([A-Za-z_][A-Za-z0-9_]*)>").unwrap()
});

fn parse_codex_environment(text: &str) -> (PromptEnvironmentConfig, bool, bool) {
    let mut environment = PromptEnvironmentConfig::default();
    let text = text.trim();
    if !text.starts_with("<environment_context>") {
        return (environment, false, true);
    }
    let Some(captures) = ENVIRONMENT_CONTEXT.captures(text) else {
        return (environment, true, false);
    };
    let inner = captures
        .get(1)
        .map(|value| value.as_str())
        .unwrap_or_default();
    let mut consumed = String::new();
    for capture in FIELD_TAG.captures_iter(inner) {
        let tag = capture
            .get(1)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let close = capture
            .get(3)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let value = capture
            .get(2)
            .map(|value| value.as_str())
            .unwrap_or_default();
        if tag != close {
            return (environment, true, false);
        }
        let field = if tag == "cwd" {
            "working_directory"
        } else if tag == "workspace_root" || tag == "platform" || tag == "is_git_repo" {
            tag
        } else {
            return (environment, true, false);
        };
        consumed.push_str(
            capture
                .get(0)
                .map(|value| value.as_str())
                .unwrap_or_default(),
        );
        if !add_native_value(&mut environment, field, value) {
            return (environment, true, false);
        }
    }
    let leftover = inner.replace(consumed.as_str(), "");
    if !leftover.trim().is_empty() {
        return (environment, true, false);
    }
    (environment, true, true)
}

fn add_native_value(environment: &mut PromptEnvironmentConfig, field: &str, value: &str) -> bool {
    if value.len() > MAX_VALUE_LENGTH {
        return false;
    }
    if value.chars().any(|character| {
        character.is_control()
            || character == '\u{2028}'
            || character == '\u{2029}'
            || character == '<'
            || character == '>'
    }) {
        return false;
    }
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("unknown") {
        return true;
    }
    let mut candidate = PromptEnvironmentConfig::default();
    match field {
        "working_directory" => candidate.working_directory = value.to_string(),
        "workspace_root" => candidate.workspace_root = value.to_string(),
        "platform" => candidate.platform = value.to_string(),
        "is_git_repo" => {
            let git_repo = match value.to_ascii_lowercase().as_str() {
                "yes" | "true" => true,
                "no" | "false" => false,
                _ => return false,
            };
            candidate.is_git_repo = Some(git_repo);
        }
        _ => return false,
    }
    normalize_client_environment(&mut candidate).is_ok()
        && merge_client_environment(environment, &candidate)
}

fn merge_client_environment(
    environment: &mut PromptEnvironmentConfig,
    candidate: &PromptEnvironmentConfig,
) -> bool {
    if !merge_environment_text(
        &mut environment.working_directory,
        &candidate.working_directory,
    ) {
        return false;
    }
    if !merge_environment_text(&mut environment.workspace_root, &candidate.workspace_root) {
        return false;
    }
    if !merge_environment_text(&mut environment.platform, &candidate.platform) {
        return false;
    }
    if let Some(git_repo) = candidate.is_git_repo {
        if environment
            .is_git_repo
            .map(|existing| existing != git_repo)
            .unwrap_or(false)
        {
            return false;
        }
        environment.is_git_repo = Some(git_repo);
    }
    true
}

fn merge_environment_text(target: &mut String, value: &str) -> bool {
    if !target.is_empty() && !value.is_empty() && target.as_str() != value {
        return false;
    }
    if !value.is_empty() {
        *target = value.to_string();
    }
    true
}
