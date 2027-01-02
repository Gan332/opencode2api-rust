//! Client tool renaming and restoration for shaped free-tier requests.

use crate::protocol::bridge::{slice_at, string_at, string_of};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const CLIENT_TOOL_PREFIX: &str = "fn_";
const CLIENT_TOOL_DIGEST_LENGTH: usize = 12;
const TOOL_WIRE_NAME_LIMIT: usize = 64;
const TOOL_NAME_SEPARATORS: &str = "_.- \t\r\n";

pub type ArgumentTransform = Arc<dyn Fn(&str) -> anyhow::Result<String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ToolRenames {
    to_wire: BTreeMap<String, String>,
    to_client: BTreeMap<String, String>,
    official: BTreeMap<String, String>,
    custom: BTreeSet<String>,
    by_case: BTreeMap<String, String>,
    by_shape: BTreeMap<String, String>,
    native: BTreeMap<String, String>,
    blocked_official: BTreeSet<String>,
    transforms: BTreeMap<String, ArgumentTransform>,
}

impl std::fmt::Debug for ToolRenames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRenames")
            .field("count", &self.to_wire.len())
            .field("custom", &self.custom.len())
            .finish()
    }
}

impl ToolRenames {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn empty(&self) -> bool {
        self.to_wire.is_empty()
    }

    pub fn noop(&self) -> bool {
        self.to_wire.is_empty()
            && self.custom.is_empty()
            && self.native.is_empty()
            && self.blocked_official.is_empty()
    }

    pub fn mark_blocked_official(&mut self, name: &str) {
        if !name.is_empty() {
            self.blocked_official.insert(name.to_string());
        }
    }

    pub fn is_blocked_official(&self, name: &str) -> bool {
        if name.is_empty() || self.blocked_official.is_empty() {
            return false;
        }
        if self.blocked_official.contains(name) {
            return true;
        }
        self.blocked_official
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    }

    pub fn count(&self) -> usize {
        self.to_wire.len()
    }

    pub fn wire(&self, client: &str) -> Option<String> {
        if client.is_empty() {
            return None;
        }
        self.to_wire.get(client).cloned()
    }

    pub fn client(&self, wire: &str) -> Option<String> {
        if wire.is_empty() {
            return None;
        }
        self.to_client.get(wire).cloned()
    }

    pub fn mark_custom(&mut self, client: &str) {
        if !client.is_empty() {
            self.custom.insert(client.to_string());
        }
    }

    pub fn has_custom(&self) -> bool {
        !self.custom.is_empty()
    }

    pub fn is_custom(&self, name: &str) -> bool {
        if name.is_empty() || self.custom.is_empty() {
            return false;
        }
        if self.custom.contains(name) {
            return true;
        }
        let client = self.resolve(name).0;
        self.custom.contains(&client)
    }

    pub fn bind_official(&mut self, official: &str, client: &str) {
        if official.is_empty() || client.is_empty() {
            return;
        }
        self.official
            .entry(official.to_string())
            .or_insert_with(|| client.to_string());
    }

    pub fn official(&self, official: &str) -> Option<String> {
        if official.is_empty() {
            return None;
        }
        self.official.get(official).cloned()
    }

    pub fn officials(&self) -> Vec<String> {
        self.official.keys().cloned().collect()
    }

    pub fn set_argument_transform(&mut self, official: &str, transform: ArgumentTransform) {
        if official.is_empty() {
            return;
        }
        self.transforms.insert(official.to_string(), transform);
    }

    pub fn argument_transform(&self, name: &str) -> Option<ArgumentTransform> {
        if name.is_empty() {
            return None;
        }
        self.transforms.get(name).cloned()
    }

    pub fn custom(&self, client: &str) -> bool {
        self.custom.contains(client)
    }

    pub fn declare_namespace(&mut self, client: &str, namespace: &str) {
        if client.is_empty() || namespace.is_empty() {
            return;
        }
        self.native
            .entry(client.to_string())
            .or_insert_with(|| namespace.to_string());
    }

    pub fn declared(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        self.to_wire.contains_key(name) || self.native.contains_key(name)
    }

    pub fn namespace(&self, name: &str) -> Option<String> {
        if name.is_empty() || self.native.is_empty() {
            return None;
        }
        if let Some(namespace) = self.native.get(name) {
            return Some(namespace.clone());
        }
        let (client, _) = self.resolve(name);
        self.native.get(&client).cloned()
    }

    pub fn add(&mut self, client: &str, wire: &str) {
        if client.is_empty() || wire.is_empty() || client == wire {
            return;
        }
        if let Some(existing) = self.to_wire.get(client) {
            if existing != wire {
                return;
            }
        }
        if self.to_client.contains_key(wire) {
            return;
        }
        self.to_wire.insert(client.to_string(), wire.to_string());
        self.to_client.insert(wire.to_string(), client.to_string());
        self.bind_folded(true, client.to_ascii_lowercase(), client);
        self.bind_folded(false, fold_tool_name(client), client);
    }

    fn bind_folded(&mut self, by_case: bool, key: String, client: &str) {
        if key.is_empty() {
            return;
        }
        let map = if by_case {
            &mut self.by_case
        } else {
            &mut self.by_shape
        };
        match map.get(&key) {
            Some(existing) if existing != client => {
                map.insert(key, String::new());
            }
            Some(_) => {}
            None => {
                map.insert(key, client.to_string());
            }
        }
    }

    pub fn has_prefix(&self, prefix: &str) -> bool {
        if prefix.is_empty() {
            return false;
        }
        self.to_client.keys().any(|wire| wire.starts_with(prefix))
    }

    pub fn has_longer_prefix(&self, prefix: &str) -> bool {
        if prefix.is_empty() {
            return false;
        }
        self.to_client
            .keys()
            .any(|wire| wire.len() > prefix.len() && wire.starts_with(prefix))
    }

    pub fn resolve(&self, wire: &str) -> (String, bool) {
        if wire.is_empty() {
            return (wire.to_string(), false);
        }
        if let Some(client) = self.to_client.get(wire) {
            return (client.clone(), client != wire);
        }
        if let Some(client) = self.official.get(wire) {
            return (client.clone(), client != wire);
        }
        let mut client = wire.to_string();
        if let Some(rest) = wire.strip_prefix(CLIENT_TOOL_PREFIX) {
            if !rest.is_empty() {
                client = rest.to_string();
            }
        }
        if self.to_wire.contains_key(&client) {
            return (client.clone(), client != wire);
        }
        let lower = client.to_ascii_lowercase();
        if let Some(matched) = self.by_case.get(&lower) {
            if !matched.is_empty() {
                return (matched.clone(), matched != wire);
            }
            return (client.clone(), client != wire);
        }
        if let Some(matched) = self.by_shape.get(&fold_tool_name(&client)) {
            if !matched.is_empty() {
                return (matched.clone(), matched != wire);
            }
        }
        (client.clone(), client != wire)
    }

    pub fn restore(&self, wire: &str) -> String {
        self.resolve(wire).0
    }
}

pub fn fold_tool_name(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .filter(|character| !TOOL_NAME_SEPARATORS.contains(*character))
        .collect()
}

/// Lists the Responses custom tools a request declared.
pub fn custom_tool_names(payload: &Value, protocol: crate::protocol::Protocol) -> Vec<String> {
    if protocol != crate::protocol::Protocol::Responses {
        return Vec::new();
    }
    let mut names = Vec::new();
    for raw in slice_at(payload, &["tools"]) {
        if string_of(&raw, "type") != "custom" {
            continue;
        }
        let name = string_at(&raw, &["name"]);
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

/// Lists the namespace each client tool was declared under in a Responses
/// request. Codex wraps its native tools in a `type: "namespace"` entry; a
/// cross-protocol bridge drops the wrapper, so the map lets responses carry
/// the namespace back on every call.
pub fn client_tool_namespaces(
    payload: &Value,
    protocol: crate::protocol::Protocol,
) -> BTreeMap<String, String> {
    let mut namespaces = BTreeMap::new();
    if protocol != crate::protocol::Protocol::Responses {
        return namespaces;
    }
    for raw in slice_at(payload, &["tools"]) {
        if string_of(&raw, "type") != "namespace" {
            continue;
        }
        let namespace = string_at(&raw, &["name"]);
        if namespace.is_empty() {
            continue;
        }
        for inner in slice_at(&raw, &["tools"]) {
            match string_of(&inner, "type").as_str() {
                "" | "function" | "custom" => {}
                _ => continue,
            }
            let name = string_at(&inner, &["name"]);
            if !name.is_empty() {
                namespaces.entry(name).or_insert_with(|| namespace.clone());
            }
        }
    }
    namespaces
}

/// Builds the opaque wire name for one client tool.
pub fn client_tool_wire_name(name: &str, used: &mut BTreeSet<String>) -> String {
    let digest = Sha256::digest(name.as_bytes());
    let mut clean: String = hex::encode(digest)
        .chars()
        .take(CLIENT_TOOL_DIGEST_LENGTH)
        .collect();
    let max = TOOL_WIRE_NAME_LIMIT.saturating_sub(CLIENT_TOOL_PREFIX.len());
    if clean.len() > max {
        clean.truncate(max);
    }
    let base = format!("{CLIENT_TOOL_PREFIX}{clean}");
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let tag = format!("_{suffix}");
        let mut cut = TOOL_WIRE_NAME_LIMIT.saturating_sub(tag.len());
        if cut > base.len() {
            cut = base.len();
        }
        let candidate = format!("{}{}", &base[..cut], tag);
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

pub fn shape_cache_key(model: &str, body: &Value) -> String {
    let encoded = serde_json::to_vec(body).unwrap_or_default();
    let digest = Sha256::digest(&encoded);
    format!("{model}:{}", hex::encode(&digest[..8]))
}

pub fn tool_payload_has_custom(payload: &Value) -> bool {
    for raw in slice_at(payload, &["tools"]) {
        if string_of(&raw, "type") == "custom" {
            return true;
        }
    }
    false
}

pub fn first_tool_name(payload: &Value) -> String {
    for raw in slice_at(payload, &["tools"]) {
        let name = string_of(&raw, "name");
        if !name.is_empty() {
            return name;
        }
    }
    String::new()
}

pub fn json_tool_argument(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".into())
}

pub fn is_json_object(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .map(|value| value.is_object())
        .unwrap_or(false)
}

pub fn normalize_argument_json(text: &str) -> String {
    if text.trim().is_empty() {
        return "{}".into();
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| text.to_string()),
        Err(_) => text.to_string(),
    }
}

pub fn tool_names(payload: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for raw in slice_at(payload, &["tools"]) {
        let name = string_of(&raw, "name");
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}
