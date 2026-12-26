//! Protocol-shaped error responses for the gateway.

use crate::protocol::errors::error_body;
use crate::protocol::Protocol;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::Value;

pub fn error_response(
    protocol: Protocol,
    status: StatusCode,
    message: &str,
    kind: &str,
    request_id: &str,
) -> Response {
    let body = error_body(protocol, message, kind);
    json_response(status, &body, request_id)
}

pub fn json_response(status: StatusCode, body: &Value, request_id: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(value) = HeaderValue::from_str(request_id) {
        if !request_id.is_empty() {
            headers.insert("x-request-id", value);
        }
    }
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

pub fn text_response(status: StatusCode, body: &str, request_id: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(request_id) {
        if !request_id.is_empty() {
            headers.insert("x-request-id", value);
        }
    }
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

pub fn copy_upstream_response(
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: Vec<u8>,
    request_id: &str,
) -> Response {
    let mut headers = HeaderMap::new();
    for (name, value) in upstream_headers {
        if matches!(
            name.as_str(),
            "content-type" | "content-length" | "cache-control" | "retry-after"
        ) {
            headers.insert(name.clone(), value.clone());
        }
    }
    if let Ok(value) = HeaderValue::from_str(request_id) {
        if !request_id.is_empty() {
            headers.insert("x-request-id", value);
        }
    }
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

pub fn copy_error_response(
    protocol: Protocol,
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    redact: &dyn Fn(&str) -> String,
) -> Response {
    let fallback = status.canonical_reason().unwrap_or_default();
    let message = first_json_message(body).unwrap_or_else(|| fallback.to_string());
    let message = redact(message.trim());
    let mut response = error_response(protocol, status, &message, "upstream_error", request_id);
    if let Some(retry_after) = upstream_headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        let retry_after = redact(retry_after);
        if let Ok(value) = HeaderValue::from_str(&retry_after) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

fn first_json_message(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let nested = object
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("message"));
    for candidate in [nested, object.get("message")] {
        if let Some(text) = candidate.and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}
