//! Client tool renaming and restoration for shaped free-tier requests.

use crate::jsonutil::JMap;
use crate::protocol::Protocol;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const CLIENT_TOOL_PREFIX: &str = "mcp_";
const CLIENT_TOOL_DIGEST_LENGTH: usize = 12;
const TOOL_WIRE_NAME_LIMIT: usize = 64;
const TOOL_NAME_SEPARATORS: &str = "_.- \t\r\n";

#[derive(Clone, Default)]
pub struct ToolRenames {
    to_wire: BTreeMap<String, String>,
    to_client: BTreeMap<String, String>,
    official: BTreeMap<String, String>,
    custom: BTreeSet<String>,
    by_case: BTreeMap<String, String>,
    by_shape: BTreeMap<String, String>,
}

impl std::fmt::Debug for ToolRenames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRenames")
            .field("count", &self.to_wire.len())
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
        self.to_wire.is_empty() && self.custom.is_empty()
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

    pub fn mark_custom(&mut self, client: &str) {
        if client.is_empty() {
            return;
        }
        self.custom.insert(client.to_string());
    }

    pub fn is_custom(&self, name: &str) -> bool {
        if name.is_empty() || self.custom.is_empty() {
            return false;
        }
        if self.custom.contains(name) {
            return true;
        }
        let (client, _) = self.resolve(name);
        self.custom.contains(&client)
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

pub fn custom_tool_names(payload: &JMap, protocol: Protocol) -> Vec<String> {
    if protocol != Protocol::Responses {
        return Vec::new();
    }
    let mut names = Vec::new();
    let Some(tools) = payload.get("tools").and_then(Value::as_array) else {
        return names;
    };
    for raw in tools {
        let Some(tool) = raw.as_object() else {
            continue;
        };
        if tool.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    names
}

pub fn fold_tool_name(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .filter(|character| !TOOL_NAME_SEPARATORS.contains(*character))
        .collect()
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
