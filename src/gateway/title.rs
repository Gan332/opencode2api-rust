//! Local fallbacks for OpenCode session-title requests.

use super::*;

const TITLE_PROMPT_V1: &str = "generate a title for this conversation";

const TITLE_PROMPTS_V2: [&str; 5] = [
    "you name conversations so the user can find them later in a list of past sessions",
    "you generate a descriptive title for this conversation",
    "you decide whether the session title still matches the conversation",
    "reply with a title and nothing else",
    "reply with a title for it and nothing else",
];

const DEFAULT_TITLE: &str = "New Session";
const TITLE_MAX_WORDS: usize = 6;
const TITLE_MAX_RUNES: usize = 40;
const TITLE_MAX_MESSAGES: usize = 3;

pub fn is_title_generation_body(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let Ok(payload) = serde_json::from_slice::<JMap>(body) else {
        return false;
    };
    is_title_generation_request(&payload)
}

pub fn is_title_generation_request(payload: &JMap) -> bool {
    if payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| !tools.is_empty())
        .unwrap_or(false)
    {
        return false;
    }
    if payload
        .get("functions")
        .and_then(Value::as_array)
        .map(|functions| !functions.is_empty())
        .unwrap_or(false)
    {
        return false;
    }
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if messages.is_empty() || messages.len() > TITLE_MAX_MESSAGES {
        return false;
    }
    let mut matched = false;
    for raw in messages {
        let Some(message) = raw.as_object() else {
            continue;
        };
        let role = crate::jsonutil::string_at(message, &["role"])
            .trim()
            .to_ascii_lowercase();
        if role == "assistant" || role == "tool" || role == "function" {
            return false;
        }
        let text = text_fragments(message.get("content").unwrap_or(&Value::Null))
            .join(" ")
            .trim()
            .to_ascii_lowercase();
        if text.is_empty() {
            continue;
        }
        match role.as_str() {
            "system" | "developer" => {
                for prompt in TITLE_PROMPTS_V2 {
                    if text.contains(prompt) {
                        matched = true;
                        break;
                    }
                }
            }
            "user" => {
                if text.starts_with(TITLE_PROMPT_V1) {
                    matched = true;
                }
            }
            _ => {}
        }
    }
    matched
}

pub fn synthesize_title(payload: &JMap) -> String {
    let mut user_text = String::new();
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return DEFAULT_TITLE.to_string();
    };
    for raw in messages {
        let Some(message) = raw.as_object() else {
            continue;
        };
        if crate::jsonutil::string_at(message, &["role"])
            .trim()
            .to_ascii_lowercase()
            != "user"
        {
            continue;
        }
        let text = text_fragments(message.get("content").unwrap_or(&Value::Null))
            .join(" ")
            .trim()
            .to_string();
        if !text.is_empty() {
            user_text = text;
            break;
        }
    }
    if user_text.to_ascii_lowercase().starts_with(TITLE_PROMPT_V1) {
        if let Some(index) = user_text.find('\n') {
            user_text = user_text[index + 1..].trim().to_string();
        }
    }
    let first_line = user_text.lines().next().unwrap_or_default();
    let mut words: Vec<&str> = first_line.split_whitespace().collect();
    if words.len() > TITLE_MAX_WORDS {
        words.truncate(TITLE_MAX_WORDS);
    }
    let mut title: String = words.join(" ");
    if title.chars().count() > TITLE_MAX_RUNES {
        title = title.chars().take(TITLE_MAX_RUNES).collect();
    }
    let title = title
        .trim_matches(|character| {
            matches!(
                character,
                '"' | '\'' | ' ' | '\t' | '\r' | '\n' | '.'
            )
        })
        .to_string();
    if title.is_empty() {
        return DEFAULT_TITLE.to_string();
    }
    title
}

pub fn synthesize_title_response(model: &str, title: &str, stream: bool) -> Vec<u8> {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let id = format!("chatcmpl-title-{created:x}");
    if !stream {
        let completion_tokens = title.chars().count() as i64;
        let payload = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": title},
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": 0,
                "completion_tokens": completion_tokens,
                "total_tokens": completion_tokens,
            },
        });
        return serde_json::to_vec(&payload).unwrap_or_default();
    }
    let mut body = String::new();
    for (delta, finish_reason) in [
        (json!({"role": "assistant", "content": title}), Value::Null),
        (json!({}), Value::String("stop".to_string())),
    ] {
        let chunk = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        });
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(&chunk).unwrap_or_default());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body.into_bytes()
}

fn text_fragments(value: &Value) -> Vec<String> {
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
                parts.extend(text_fragments(item));
            }
            parts
        }
        Value::Object(object) => {
            if let Some(text) = object.get("text") {
                return text_fragments(text);
            }
            if let Some(content) = object.get("content") {
                return text_fragments(content);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}
