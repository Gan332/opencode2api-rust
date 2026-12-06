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
        HeaderValue::from_static("application/json; charset=utf-8"),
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
