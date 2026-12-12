//! Classification of upstream rejections that retries cannot fix.

use axum::http::StatusCode;

pub const FREE_TIER_BLOCK_TTL_SECONDS: i64 = 15 * 60;

pub const FREE_TIER_BLOCKED_MESSAGE: &str = "OpenCode is blocking free-model traffic from the IP this gateway leaves from, so retrying now cannot succeed. Route the request through another exit or wait for the block to expire.";

pub const ANONYMOUS_LANE_PAUSED_MESSAGE: &str = "The anonymous free tier is paused after repeated upstream failures. Configure an authenticated key, wait for the pause to expire, or restart the gateway after confirming the upstream block has lifted.";

pub fn is_network_abuse_block(status: StatusCode, body: &[u8]) -> bool {
    if status != StatusCode::FORBIDDEN {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    if text.contains("abusive traffic")
        || text.contains("abuse traffic")
        || text.contains("abuse of traffic")
    {
        return true;
    }
    text.contains("free models aren't available") && text.contains("from your current network")
}

pub fn is_usage_limit_reached(status: StatusCode, body: &[u8]) -> bool {
    if status != StatusCode::TOO_MANY_REQUESTS {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("free usage limit")
        || text.contains("usage limit reached")
        || text.contains("usage limit exceeded")
        || text.contains("quota exceeded")
}

pub fn is_deterministic_client_response(status: StatusCode, body: &[u8]) -> bool {
    if status != StatusCode::BAD_REQUEST && status != StatusCode::UNPROCESSABLE_ENTITY {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "invalid_request_error",
        "invalid_request",
        "context_length_exceeded",
        "maximum context length",
        "string_above_max_length",
        "prompt is too long",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

pub fn should_retry(status: StatusCode, body: &[u8]) -> bool {
    if is_deterministic_client_response(status, body) {
        return false;
    }
    matches!(
        status.as_u16(),
        401 | 403 | 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_limit_429_is_retried() {
        let body = br#"{"error":{"message":"Free usage limit reached. Free models work in OpenCode; subscribe to OpenCode Go."}}"#;
        assert!(is_usage_limit_reached(StatusCode::TOO_MANY_REQUESTS, body));
        assert!(should_retry(StatusCode::TOO_MANY_REQUESTS, body));
    }

    #[test]
    fn abuse_block_403_is_retried() {
        let body = br#"{"error":{"message":"Your account is blocked due to abusive traffic"}}"#;
        assert!(is_network_abuse_block(StatusCode::FORBIDDEN, body));
        assert!(should_retry(StatusCode::FORBIDDEN, body));
    }

    #[test]
    fn generic_429_still_retries() {
        let body = br#"{"error":{"message":"rate limited, slow down"}}"#;
        assert!(!is_usage_limit_reached(StatusCode::TOO_MANY_REQUESTS, body));
        assert!(should_retry(StatusCode::TOO_MANY_REQUESTS, body));
    }
}
