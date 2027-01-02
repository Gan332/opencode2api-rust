//! One userspace WARP exit: registration, handshake probe and lifecycle.

use super::endpoint::{
    block_rounds, endpoint_block_dead, endpoint_socket, forget_block, host_has_ipv6,
    order_endpoints_by_memory, prefer_ipv6_endpoints, remember_endpoint, resolve_endpoints,
    socket_routable, with_remembered_endpoints, PROBE_ATTEMPTS_PER_BLOCK,
};
use super::registrar::{parse_v4, parse_v6, uapi_key, Registration};
use super::tunnel::{probe_trace, Tunnel};
use super::Stack;
use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const TRACE_V4: (&str, &str) = ("1.1.1.1", "1.1.1.1");
const TRACE_V6: (&str, &str) = ("[2606:4700:4700::1111]", "2606:4700:4700::1111");

pub struct Exit {
    pub id: String,
    pub egress: IpAddr,
    pub stack: Stack,
    pub endpoints: Vec<String>,
    registration: Registration,
    tunnel: Arc<Tunnel>,
    refs: Mutex<i64>,
    retired: AtomicBool,
    closed: AtomicBool,
    penalized: AtomicBool,
    close_once: Once,
}

impl Exit {
    pub async fn create(
        registration: Registration,
        stack: Stack,
        source: Option<Ipv6Addr>,
    ) -> Result<Arc<Self>> {
        let local_v6 = parse_v6(&registration.address_v6);
        let local_v4 = parse_v4(&registration.address_v4);
        let (local_v4, local_v6) = match stack {
            Stack::Ipv4 => {
                let address = local_v4.ok_or_else(|| {
                    anyhow!("invalid WARP IPv4 address {:?}", registration.address_v4)
                })?;
                (Some(address), None)
            }
            Stack::Ipv6 => {
                let address = local_v6.ok_or_else(|| {
                    anyhow!("invalid WARP IPv6 address {:?}", registration.address_v6)
                })?;
                (None, Some(address))
            }
            Stack::Dual => {
                if local_v4.is_none() && local_v6.is_none() {
                    bail!(
                        "WARP registration has no usable address: v4={:?} v6={:?}",
                        registration.address_v4,
                        registration.address_v6
                    );
                }
                (local_v4, local_v6)
            }
        };
        let private = uapi_key(&registration.private_key)
            .map_err(|error| anyhow!("decode WARP private key: {error}"))?;
        let peer = uapi_key(&registration.peer_public_key)
            .map_err(|error| anyhow!("decode WARP peer key: {error}"))?;
        let mut endpoints =
            resolve_endpoints(&registration.endpoints, &registration.endpoint).await?;
        if source.is_some() || host_has_ipv6() {
            endpoints = prefer_ipv6_endpoints(endpoints);
        }
        endpoints = order_endpoints_by_memory(with_remembered_endpoints(endpoints));
        let initial = endpoints
            .first()
            .and_then(|endpoint| endpoint_socket(endpoint))
            .ok_or_else(|| anyhow!("WARP endpoint list is empty"))?;
        let tunnel = Tunnel::spawn(private, peer, local_v4, local_v6, source, initial).await?;
        let egress = match probe_endpoints(&tunnel, stack, &endpoints).await {
            Ok(egress) => egress,
            Err(error) => {
                tunnel.close();
                return Err(error);
            }
        };
        Ok(Arc::new(Self {
            id: registration.id.clone(),
            egress,
            stack,
            endpoints,
            registration,
            tunnel,
            refs: Mutex::new(0),
            retired: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            penalized: AtomicBool::new(false),
            close_once: Once::new(),
        }))
    }

    pub fn socks_url(&self) -> String {
        self.tunnel.socks_url()
    }

    pub fn socks_addr(&self) -> SocketAddr {
        self.tunnel.socks_addr()
    }

    pub fn set_endpoint(&self, address: SocketAddr) {
        self.tunnel.set_endpoint(address);
    }

    pub fn tunnel(&self) -> &Arc<Tunnel> {
        &self.tunnel
    }

    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    pub fn add_ref(&self) -> bool {
        if self.retired.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
            return false;
        }
        *self.refs.lock() += 1;
        true
    }

    pub fn release(&self) {
        let mut refs = self.refs.lock();
        if *refs > 0 {
            *refs -= 1;
        }
        let close_now = *refs == 0 && self.retired.load(Ordering::Relaxed);
        drop(refs);
        if close_now {
            self.close();
        }
    }

    pub fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
        if *self.refs.lock() == 0 {
            self.close();
        }
    }

    pub fn close(&self) {
        self.close_once.call_once(|| {
            self.closed.store(true, Ordering::Relaxed);
            self.tunnel.close();
        });
    }

    pub fn observe(&self, status: u16, body: &[u8]) -> (bool, String) {
        if self.penalized.load(Ordering::Relaxed) {
            return (false, String::new());
        }
        if status == 403 {
            let mut reason = "HTTP 403".to_string();
            if network_anomaly(body) {
                reason.push_str(" network anomaly");
            }
            return (true, reason);
        }
        if status == 429 {
            return (true, "HTTP 429".to_string());
        }
        (false, String::new())
    }

    pub fn is_penalized(&self) -> bool {
        self.penalized.load(Ordering::Relaxed)
    }

    pub fn mark_penalized(&self) -> bool {
        !self.penalized.swap(true, Ordering::Relaxed)
    }

    pub fn clear_penalty(&self) {
        self.penalized.store(false, Ordering::Relaxed);
    }

    pub fn dial_network(&self) -> &'static str {
        match self.stack {
            Stack::Ipv4 => "tcp4",
            Stack::Dual => {
                if self.egress.is_ipv4() {
                    "tcp4"
                } else {
                    "tcp6"
                }
            }
            Stack::Ipv6 => "tcp6",
        }
    }

    pub fn egress_key(&self) -> String {
        match self.egress {
            IpAddr::V4(address) => format!("{address}/32"),
            IpAddr::V6(address) => {
                let segments = address.segments();
                format!(
                    "{:x}:{:x}:{:x}:{:x}::/64",
                    segments[0], segments[1], segments[2], segments[3]
                )
            }
        }
    }

    pub fn refs(&self) -> i64 {
        *self.refs.lock()
    }

    pub fn idle(&self) -> bool {
        *self.refs.lock() == 0
            && !self.retired.load(Ordering::Relaxed)
            && !self.closed.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> super::ExitStatus {
        super::ExitStatus {
            egress: self.egress.to_string(),
            endpoints: self.endpoints.clone(),
            penalized: self.is_penalized(),
            retired: self.retired.load(Ordering::Relaxed),
            refs: self.refs(),
        }
    }
}

impl Drop for Exit {
    fn drop(&mut self) {
        self.close();
    }
}

async fn probe_endpoints(tunnel: &Tunnel, stack: Stack, endpoints: &[String]) -> Result<IpAddr> {
    let first = probe_pass(tunnel, stack, endpoints, true).await;
    if let Ok(address) = first {
        return Ok(address);
    }
    if let Err(ProbeError::NoAttempt { .. }) = &first {
        if let Ok(address) = probe_pass(tunnel, stack, endpoints, false).await {
            return Ok(address);
        }
    }
    let reason = match first {
        Err(ProbeError::Failed(message)) => message,
        Err(ProbeError::NoAttempt { last }) => last,
        Ok(_) => String::new(),
    };
    Err(anyhow!("verify WARP {} egress: {reason}", stack.as_str()))
}

enum ProbeError {
    NoAttempt { last: String },
    Failed(String),
}

async fn probe_pass(
    tunnel: &Tunnel,
    stack: Stack,
    endpoints: &[String],
    skip_dead: bool,
) -> std::result::Result<IpAddr, ProbeError> {
    use std::collections::HashMap;
    let mut stats: HashMap<String, (usize, usize)> = HashMap::new();
    let rounds = if skip_dead {
        PROBE_ATTEMPTS_PER_BLOCK
    } else {
        usize::MAX
    };
    let mut pending = block_rounds(endpoints, endpoint_block_dead, skip_dead, rounds);
    let mut last_error = String::new();
    let mut attempted = 0usize;
    for endpoint in endpoints {
        let block = super::endpoint::endpoint_block(endpoint);
        if skip_dead && endpoint_block_dead(&block) {
            continue;
        }
        if !pending.contains_key(&block) {
            continue;
        }
        let stat = stats.entry(block.clone()).or_insert((0, 0));
        let Some(address) = endpoint_socket(endpoint) else {
            stat.0 += 1;
            stat.1 += 1;
            if let Some(left) = pending.get_mut(&block) {
                *left = left.saturating_sub(1);
                if *left == 0 {
                    pending.remove(&block);
                }
            }
            if pending.is_empty() {
                break;
            }
            continue;
        };
        if !socket_routable(address) {
            last_error = format!("no route to WARP endpoint {endpoint}");
            stat.0 += 1;
            stat.1 += 1;
            if let Some(left) = pending.get_mut(&block) {
                *left = left.saturating_sub(1);
                if *left == 0 {
                    pending.remove(&block);
                }
            }
            if pending.is_empty() {
                break;
            }
            continue;
        }
        tunnel.set_endpoint(address);
        attempted += 1;
        stat.1 += 1;
        let mut egress = None;
        for (host, server_name, expect_v4) in probe_targets(stack) {
            let target = format!("{host}:443");
            let Ok(target) = target.parse::<SocketAddr>() else {
                continue;
            };
            match tokio::time::timeout(PROBE_TIMEOUT, probe_trace(tunnel, target, server_name))
                .await
            {
                Ok(Ok(address)) => {
                    if address.is_ipv4() != expect_v4 {
                        last_error =
                            format!("WARP trace reported the wrong address family: {address}");
                        continue;
                    }
                    egress = Some(address);
                    break;
                }
                Ok(Err(error)) => last_error = error.to_string(),
                Err(_) => last_error = "WARP probe timed out".to_string(),
            }
        }
        if let Some(address) = egress {
            remember_endpoint(endpoint);
            return Ok(address);
        }
        stat.0 += 1;
        if let Some(left) = pending.get_mut(&block) {
            *left = left.saturating_sub(1);
            if *left == 0 {
                pending.remove(&block);
            }
        }
        if pending.is_empty() {
            break;
        }
    }
    if attempted == 0 {
        return Err(ProbeError::NoAttempt { last: last_error });
    }
    for (block, (failed, total)) in &stats {
        if *total > 0 && failed == total {
            forget_block(block);
        }
    }
    if last_error.is_empty() {
        last_error = "no reachable WARP peer".to_string();
    }
    Err(ProbeError::Failed(last_error))
}

fn probe_targets(stack: Stack) -> Vec<(&'static str, &'static str, bool)> {
    match stack {
        Stack::Ipv4 => vec![(TRACE_V4.0, TRACE_V4.1, true)],
        Stack::Dual => vec![
            (TRACE_V4.0, TRACE_V4.1, true),
            (TRACE_V6.0, TRACE_V6.1, false),
        ],
        Stack::Ipv6 => vec![(TRACE_V6.0, TRACE_V6.1, false)],
    }
}

fn network_anomaly(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .to_ascii_lowercase()
        .contains("network")
}

pub fn default_dns(stack: Stack) -> Vec<IpAddr> {
    match stack {
        Stack::Ipv4 => vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))],
        Stack::Ipv6 => vec![IpAddr::V6("2606:4700:4700::1111".parse().unwrap())],
        Stack::Dual => vec![
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V6("2606:4700:4700::1111".parse().unwrap()),
        ],
    }
}
