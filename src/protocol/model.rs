//! Renames the model reported by a response or an SSE stream.

use crate::jsonutil::JMap;
use serde_json::Value;

pub fn rename_response_model(body: &[u8], from_model: &str, to_model: &str) -> Vec<u8> {
    if from_model.is_empty() || to_model.is_empty() || from_model == to_model {
        return body.to_vec();
    }
    let Ok(mut payload) = serde_json::from_slice::<JMap>(body) else {
        return body.to_vec();
    };
    let mut changed = rename_in(&mut payload, to_model);
    let event_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if event_type.starts_with("response.") {
        if let Some(Value::Object(response)) = payload.get_mut("response") {
            changed = rename_in(response, to_model) || changed;
        }
    }
    if event_type == "message_start" {
        if let Some(Value::Object(message)) = payload.get_mut("message") {
            changed = rename_in(message, to_model) || changed;
        }
    }
    if !changed {
        return body.to_vec();
    }
    serde_json::to_vec(&payload).unwrap_or_else(|_| body.to_vec())
}

fn rename_in(container: &mut JMap, to_model: &str) -> bool {
    match container.get("model").and_then(Value::as_str) {
        Some(model) if !model.is_empty() && model != to_model => {
            container.insert("model".into(), Value::String(to_model.to_string()));
            true
        }
        _ => false,
    }
}

pub fn rename_stream_model(data: &[u8], from_model: &str, to_model: &str) -> Vec<u8> {
    if from_model.is_empty() || to_model.is_empty() || from_model == to_model {
        return data.to_vec();
    }
    let text = String::from_utf8_lossy(data);
    let mut output = String::with_capacity(text.len());
    let mut frame = String::new();
    for line in text.split_inclusive('\n') {
        frame.push_str(line);
        let payload = line.trim_end_matches(['\n', '\r']);
        if payload.is_empty() {
            output.push_str(&rewrite_frame(&frame, from_model, to_model));
            frame.clear();
        }
    }
    if !frame.is_empty() {
        output.push_str(&frame);
    }
    output.into_bytes()
}

fn rewrite_frame(frame: &str, from_model: &str, to_model: &str) -> String {
    let mut payload = String::new();
    let mut data_lines = 0usize;
    for line in frame.split_inclusive('\n') {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        if data_lines > 0 {
            payload.push('\n');
        }
        data_lines += 1;
        payload.push_str(rest.trim());
    }
    if data_lines == 0 {
        return frame.to_string();
    }
    let rewritten = rename_response_model(payload.as_bytes(), from_model, to_model);
    if rewritten == payload.as_bytes() {
        return frame.to_string();
    }
    let mut output = String::new();
    let mut written = false;
    for line in frame.split_inclusive('\n') {
        if !line.starts_with("data:") {
            output.push_str(line);
            continue;
        }
        if written {
            continue;
        }
        written = true;
        let crlf = line.ends_with("\r\n");
        output.push_str("data: ");
        output.push_str(&String::from_utf8_lossy(&rewritten));
        output.push_str(if crlf { "\r\n" } else { "\n" });
    }
    output
}
