//! Relay liveness checks for the WebUI.

use super::*;
use crate::config;
use serde::Serialize;
use url::Url;

#[derive(Clone, Debug, Default, Serialize)]
pub struct ProxyCheckResult {
    pub ok: bool,
    pub state: String,
    pub reason: String,
    pub latency_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl RuntimeController {
    pub async fn check_proxy(&self, value: &str) -> ProxyCheckResult {
        let started = Instant::now();
        let mut result = ProxyCheckResult {
            state: "inconclusive".into(),
            reason: "transport_error".into(),
            ..Default::default()
        };
        let cfg = self.cfg.read().clone();
        let Some(gateway) = self.state.gateway() else {
            result.reason = "runtime_unavailable".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        };
        let (clean, _) = config::parse_proxy_entry(value);
        if !validate_proxy_entry(&clean) {
            result.reason = "invalid_proxy".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none());
        if config::direct_network(&clean).is_empty() {
            match reqwest::Proxy::all(&clean) {
                Ok(proxy) => builder = builder.proxy(proxy),
                Err(_) => {
                    result.reason = "invalid_proxy".into();
                    result.latency_ms = started.elapsed().as_millis() as i64;
                    return result;
                }
            }
        }
        let client = match builder.build() {
            Ok(client) => client,
            Err(_) => {
                result.latency_ms = started.elapsed().as_millis() as i64;
                return result;
            }
        };
        let Ok(endpoint) = upstream::models_endpoint(&cfg.upstream.zen) else {
            result.reason = "runtime_unavailable".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        };
        let Ok(mut target) = Url::parse(&endpoint) else {
            result.reason = "runtime_unavailable".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        };
        if target.host_str().is_none() {
            result.reason = "runtime_unavailable".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        }
        target.set_username("").ok();
        target.set_password(None).ok();
        target.set_query(None);
        target.set_fragment(None);
        let user_agent = if upstream::is_v1_upstream(&cfg.upstream.zen) {
            "opencode/1.19.3".to_string()
        } else {
            crate::httpx::v2_user_agent()
        };
        let request = client
            .get(target)
            .header("Accept", "application/json")
            .header("User-Agent", user_agent)
            .header("x-opencode-client", "cli");
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let checked = proxy_check_status(status);
                result = checked;
            }
            Err(error) => {
                if error.is_timeout() {
                    result.reason = "check_timeout".into();
                }
            }
        }
        let _ = gateway;
        result.latency_ms = started.elapsed().as_millis() as i64;
        result
    }
}

fn validate_proxy_entry(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if !config::direct_network(value).is_empty() {
        return true;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(
        url.scheme(),
        "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a"
    ) && url.host_str().is_some()
}

fn proxy_check_status(status: u16) -> ProxyCheckResult {
    let mut result = ProxyCheckResult {
        state: "rejected".into(),
        reason: "upstream_responded".into(),
        status: Some(status),
        ..Default::default()
    };
    if status == 429 {
        result.state = "limited".into();
        result.reason = "rate_limited".into();
    } else if status == 401 {
        result.ok = true;
        result.state = "available".into();
        result.reason = "authentication_required".into();
    } else if (200..400).contains(&status) {
        result.ok = true;
        result.state = "available".into();
        result.reason = "ok".into();
    }
    result
}
