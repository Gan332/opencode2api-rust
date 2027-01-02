//! Relay liveness checks for the WebUI.

use super::*;
use crate::config;
use crate::httpx;
use anyhow::Context;
use serde::Serialize;
use url::Url;

const PROXY_CHECK_TIMEOUT: Duration = Duration::from_secs(20);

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
        if self.state.gateway().is_none() {
            result.reason = "runtime_unavailable".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        }
        if !config::valid_proxy_entry(value) {
            result.reason = "invalid_proxy".into();
            result.latency_ms = started.elapsed().as_millis() as i64;
            return result;
        }
        match tokio::time::timeout(PROXY_CHECK_TIMEOUT, check_proxy_request(&cfg, value)).await {
            Ok(checked) => result = checked,
            Err(_) => {
                result.reason = "check_timeout".into();
            }
        }
        result.latency_ms = started.elapsed().as_millis() as i64;
        result
    }
}

async fn check_proxy_request(cfg: &Config, value: &str) -> ProxyCheckResult {
    let mut result = ProxyCheckResult {
        state: "inconclusive".into(),
        reason: "transport_error".into(),
        ..Default::default()
    };
    let Ok(endpoint) = upstream::models_endpoint(&cfg.upstream.zen) else {
        result.reason = "runtime_unavailable".into();
        return result;
    };
    let Ok(mut target) = Url::parse(&endpoint) else {
        result.reason = "runtime_unavailable".into();
        return result;
    };
    if target.host_str().is_none() {
        result.reason = "runtime_unavailable".into();
        return result;
    }
    target.set_username("").ok();
    target.set_password(None).ok();
    target.set_query(None);
    target.set_fragment(None);

    let (clean, pool) = config::parse_proxy_entry(value);
    let connect_timeout =
        Duration::from_secs(cfg.performance.connect_timeout_seconds.clamp(1, 10) as u64);
    let network = config::direct_network(&clean);
    let proxy = if network.is_empty() {
        match Url::parse(&clean) {
            Ok(url) => Some(url),
            Err(_) => {
                result.reason = "invalid_proxy".into();
                return result;
            }
        }
    } else {
        None
    };
    let dialer: Option<Arc<dyn httpx::Dialer>> = match network {
        "tcp4" => Some(Arc::new(FamilyDialer {
            ipv6: false,
            timeout: connect_timeout,
        })),
        "tcp6" => Some(Arc::new(FamilyDialer {
            ipv6: true,
            timeout: connect_timeout,
        })),
        _ => None,
    };
    let transport = match httpx::Transport::new(httpx::TransportOptions {
        proxy,
        dialer,
        connect_timeout,
        response_header_timeout: PROXY_CHECK_TIMEOUT,
        idle_timeout: Duration::from_secs(cfg.performance.idle_conn_timeout_seconds.max(1) as u64),
        max_idle_per_host: 1,
        keep_alive: !pool,
        bun: true,
    }) {
        Ok(transport) => transport,
        Err(_) => return result,
    };
    let user_agent = if upstream::is_v1_upstream(&cfg.upstream.zen) {
        httpx::v1_user_agent()
    } else {
        httpx::v2_user_agent()
    };
    let request = httpx::Request::get(target)
        .header("Accept", "application/json")
        .header("User-Agent", &user_agent)
        .header("x-opencode-client", "cli");
    let outcome = transport.execute(request).await;
    transport.close_idle();
    match outcome {
        Ok(response) => proxy_check_status(response.status.as_u16()),
        Err(error) => proxy_check_error(&error),
    }
}

struct FamilyDialer {
    ipv6: bool,
    timeout: Duration,
}

#[async_trait::async_trait]
impl httpx::Dialer for FamilyDialer {
    async fn dial(&self, address: &str) -> Result<httpx::BoxStream> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        let candidates = tokio::time::timeout_at(deadline, tokio::net::lookup_host(address))
            .await
            .map_err(|_| dial_timeout(address))?
            .with_context(|| format!("dial {address}"))?;
        let candidates: Vec<_> = candidates
            .filter(|candidate| candidate.is_ipv6() == self.ipv6)
            .collect();
        if candidates.is_empty() {
            return Err(anyhow!("dial {address}: no matching address"));
        }
        let mut last = None;
        for candidate in candidates {
            match tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(candidate)).await
            {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(Box::new(stream));
                }
                Ok(Err(error)) => {
                    last = Some(anyhow::Error::new(error).context(format!("dial {candidate}")));
                }
                Err(_) => {
                    last = Some(dial_timeout(address));
                    break;
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("dial {address}")))
    }
}

fn dial_timeout(address: &str) -> anyhow::Error {
    anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("dial {address}: timeout"),
    ))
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

fn proxy_check_error(error: &anyhow::Error) -> ProxyCheckResult {
    let mut result = ProxyCheckResult {
        state: "inconclusive".into(),
        reason: "transport_error".into(),
        ..Default::default()
    };
    if let Some(dial) = chain_find::<httpx::ProxyDialError>(error) {
        if dial.timed_out {
            result.reason = "check_timeout".into();
        } else if dial.refused || dial.name_not_found {
            result.state = "unavailable".into();
            result.reason = "proxy_unreachable".into();
        }
        return result;
    }
    if let Some(connect) = chain_find::<httpx::ProxyConnectError>(error) {
        let status = connect.status;
        if status == 407 {
            result.state = "unavailable".into();
            result.reason = "proxy_authentication_required".into();
            result.status = Some(status);
            return result;
        }
        if status == 429 {
            return proxy_check_status(status);
        }
        result.state = "rejected".into();
        result.reason = "proxy_tunnel_rejected".into();
        result.status = Some(status);
        return result;
    }
    if error_is_timeout(error) {
        result.reason = "check_timeout".into();
    }
    result
}

fn chain_find<T: std::error::Error + 'static>(error: &anyhow::Error) -> Option<&T> {
    error.chain().find_map(|cause| cause.downcast_ref::<T>())
}

fn error_is_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        {
            return true;
        }
        if cause
            .downcast_ref::<httpx::ProxyDialError>()
            .is_some_and(|dial| dial.timed_out)
        {
            return true;
        }
        cause.to_string().to_ascii_lowercase().contains("timeout")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_verdicts_match_the_webui_contract() {
        let ok = proxy_check_status(200);
        assert!(ok.ok);
        assert_eq!(ok.state, "available");
        assert_eq!(ok.reason, "ok");

        let unauthorized = proxy_check_status(401);
        assert!(unauthorized.ok);
        assert_eq!(unauthorized.state, "available");
        assert_eq!(unauthorized.reason, "authentication_required");

        let limited = proxy_check_status(429);
        assert!(!limited.ok);
        assert_eq!(limited.state, "limited");
        assert_eq!(limited.reason, "rate_limited");

        let rejected = proxy_check_status(403);
        assert!(!rejected.ok);
        assert_eq!(rejected.state, "rejected");
        assert_eq!(rejected.reason, "upstream_responded");
        assert_eq!(rejected.status, Some(403));
    }

    #[test]
    fn proxy_tunnel_errors_are_classified() {
        let error = anyhow::Error::new(httpx::ProxyConnectError { status: 407 });
        let result = proxy_check_error(&error);
        assert_eq!(result.state, "unavailable");
        assert_eq!(result.reason, "proxy_authentication_required");
        assert_eq!(result.status, Some(407));

        let error = anyhow::Error::new(httpx::ProxyConnectError { status: 502 });
        let result = proxy_check_error(&error);
        assert_eq!(result.state, "rejected");
        assert_eq!(result.reason, "proxy_tunnel_rejected");
        assert_eq!(result.status, Some(502));
    }
}
