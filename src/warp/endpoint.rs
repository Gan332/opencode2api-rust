//! Cloudflare peer endpoint memory and ordering.

use anyhow::{anyhow, Result};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const ENDPOINT_DEAD_TTL: Duration = Duration::from_secs(10 * 60);
pub const MAX_DEAD_ENDPOINT_BLOCKS: usize = 64;
pub const MAX_GOOD_ENDPOINTS: usize = 4;
pub const PROBE_CANDIDATES: usize = 10;
pub const PROBE_ATTEMPTS_PER_BLOCK: usize = 2;
pub const DNS_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
pub const HOST_IPV6_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Default, Serialize, Deserialize)]
struct EndpointState {
    #[serde(default)]
    good: Vec<String>,
    #[serde(default)]
    dead: BTreeMap<String, String>,
}

#[derive(Default)]
struct Memory {
    loaded: bool,
    last_good: String,
    good: Vec<String>,
    dead: HashMap<String, Instant>,
}

static MEMORY: Lazy<Mutex<Memory>> = Lazy::new(|| Mutex::new(Memory::default()));
static STATE_FILE: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
#[allow(clippy::type_complexity)]
static DNS_CACHE: Lazy<Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static HOST_IPV6: Lazy<Mutex<Option<(bool, Instant)>>> = Lazy::new(|| Mutex::new(None));
static PROBE_ROTATION: AtomicUsize = AtomicUsize::new(0);

pub fn set_state_file(path: &str) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    *STATE_FILE.lock() = Some(path.to_string());
    let mut memory = MEMORY.lock();
    memory.loaded = false;
}

fn state_file() -> Option<String> {
    STATE_FILE.lock().clone()
}

fn load_once() {
    {
        let memory = MEMORY.lock();
        if memory.loaded {
            return;
        }
    }
    load_memory();
}

fn load_memory() {
    let mut memory = MEMORY.lock();
    memory.loaded = true;
    let Some(path) = state_file() else {
        return;
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(_) => return,
    };
    let state: EndpointState = match serde_json::from_slice(&data) {
        Ok(state) => state,
        Err(_) => return,
    };
    let now = Instant::now();
    for endpoint in state.good {
        if endpoint.is_empty() || memory.good.len() >= MAX_GOOD_ENDPOINTS {
            break;
        }
        memory.good.push(endpoint);
    }
    for (block, until) in state.dead {
        if memory.dead.len() >= MAX_DEAD_ENDPOINT_BLOCKS {
            break;
        }
        if let Ok(when) =
            time::OffsetDateTime::parse(&until, &time::format_description::well_known::Rfc3339)
        {
            let now_time = time::OffsetDateTime::now_utc();
            if when > now_time {
                let left = (when - now_time).unsigned_abs();
                memory.dead.insert(block, now + left);
            }
        }
    }
    if let Some(first) = memory.good.first() {
        memory.last_good = endpoint_block(first);
    }
}

fn persist_locked(memory: &Memory) {
    let Some(path) = state_file() else {
        return;
    };
    let mut state = EndpointState {
        good: memory.good.clone(),
        dead: BTreeMap::new(),
    };
    let now = Instant::now();
    for (block, until) in &memory.dead {
        if *until > now {
            let left = until.saturating_duration_since(now);
            let when = time::OffsetDateTime::now_utc() + left;
            if let Ok(formatted) = when.format(&time::format_description::well_known::Rfc3339) {
                state.dead.insert(block.clone(), formatted);
            }
        }
    }
    let Ok(data) = serde_json::to_vec(&state) else {
        return;
    };
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, data);
}

pub fn endpoint_block(endpoint: &str) -> String {
    let Some(host) = endpoint_host(endpoint) else {
        return endpoint.to_string();
    };
    let Ok(address) = host.parse::<IpAddr>() else {
        return endpoint.to_string();
    };
    match address {
        IpAddr::V4(address) => {
            let octets = address.octets();
            format!("{}.{}.{}.0/24", octets[0], octets[1], octets[2])
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            format!(
                "{:x}:{:x}:{:x}:{:x}::/64",
                segments[0], segments[1], segments[2], segments[3]
            )
        }
    }
}

fn endpoint_host(endpoint: &str) -> Option<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }
    if let Ok(addr) = endpoint.parse::<SocketAddr>() {
        return Some(addr.ip().to_string());
    }
    if let Some(rest) = endpoint.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return Some(rest[..end].to_string());
        }
    }
    endpoint.rsplit_once(':').map(|(host, _)| host.to_string())
}

pub fn remember_endpoint(endpoint: &str) {
    if endpoint.is_empty() {
        return;
    }
    let block = endpoint_block(endpoint);
    let mut memory = MEMORY.lock();
    let removed_dead = memory.dead.remove(&block).is_some();
    memory.last_good = block;
    if memory
        .good
        .first()
        .map(|known| known == endpoint)
        .unwrap_or(false)
    {
        if removed_dead {
            persist_locked(&memory);
        }
        return;
    }
    let mut good = Vec::with_capacity(MAX_GOOD_ENDPOINTS);
    good.push(endpoint.to_string());
    for known in &memory.good {
        if known == endpoint || good.len() >= MAX_GOOD_ENDPOINTS {
            continue;
        }
        good.push(known.clone());
    }
    memory.good = good;
    persist_locked(&memory);
}

pub fn forget_block(block: &str) {
    let mut memory = MEMORY.lock();
    if memory.dead.len() >= MAX_DEAD_ENDPOINT_BLOCKS {
        let now = Instant::now();
        memory.dead.retain(|_, until| *until > now);
    }
    if memory.last_good == block {
        memory.last_good.clear();
    }
    memory
        .good
        .retain(|endpoint| endpoint_block(endpoint) != block);
    memory
        .dead
        .insert(block.to_string(), Instant::now() + ENDPOINT_DEAD_TTL);
    persist_locked(&memory);
}

pub fn endpoint_block_dead(block: &str) -> bool {
    let memory = MEMORY.lock();
    memory
        .dead
        .get(block)
        .map(|until| *until > Instant::now())
        .unwrap_or(false)
}

pub fn with_remembered_endpoints(endpoints: Vec<String>) -> Vec<String> {
    load_once();
    let good = MEMORY.lock().good.clone();
    if good.is_empty() {
        return endpoints;
    }
    let mut seen: HashSet<String> = endpoints.iter().cloned().collect();
    let mut merged = endpoints;
    for endpoint in good {
        if endpoint.is_empty() || !seen.insert(endpoint.clone()) {
            continue;
        }
        merged.push(endpoint);
    }
    merged
}

pub fn order_endpoints_by_memory(endpoints: Vec<String>) -> Vec<String> {
    if endpoints.len() < 2 {
        return endpoints;
    }
    load_once();
    let (last_good, good, dead) = {
        let memory = MEMORY.lock();
        let now = Instant::now();
        let dead: HashSet<String> = memory
            .dead
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(block, _)| block.clone())
            .collect();
        (memory.last_good.clone(), memory.good.clone(), dead)
    };
    let present: HashSet<String> = endpoints.iter().cloned().collect();
    let mut known = Vec::new();
    let mut claimed = HashSet::new();
    for endpoint in &good {
        if !present.contains(endpoint) || !claimed.insert(endpoint.clone()) {
            continue;
        }
        known.push(endpoint.clone());
    }
    let mut preferred = Vec::new();
    let mut alive = Vec::new();
    let mut unreachable = Vec::new();
    for endpoint in &endpoints {
        if claimed.contains(endpoint) {
            continue;
        }
        let block = endpoint_block(endpoint);
        if !last_good.is_empty() && block == last_good {
            preferred.push(endpoint.clone());
        } else if dead.contains(&block) {
            unreachable.push(endpoint.clone());
        } else {
            alive.push(endpoint.clone());
        }
    }
    let rotation = PROBE_ROTATION.fetch_add(1, Ordering::Relaxed);
    let mut result = known;
    result.extend(preferred);
    result.extend(interleave_by_block(rotate_within_blocks(alive, rotation)));
    result.extend(interleave_by_block(rotate_within_blocks(
        unreachable,
        rotation,
    )));
    result
}

fn rotate_within_blocks(endpoints: Vec<String>, offset: usize) -> Vec<String> {
    if endpoints.len() < 2 || offset == 0 {
        return endpoints;
    }
    let mut order = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for endpoint in endpoints {
        let block = endpoint_block(&endpoint);
        if !groups.contains_key(&block) {
            order.push(block.clone());
        }
        groups.entry(block).or_default().push(endpoint);
    }
    for group in groups.values_mut() {
        if group.len() > 1 {
            let shift = offset % group.len();
            group.rotate_left(shift);
        }
    }
    let mut result = Vec::new();
    for block in order {
        if let Some(group) = groups.remove(&block) {
            result.extend(group);
        }
    }
    result
}

pub fn prefer_ipv6_endpoints(endpoints: Vec<String>) -> Vec<String> {
    let mut ipv6 = Vec::new();
    let mut ipv4 = Vec::new();
    for endpoint in endpoints {
        let Some(host) = endpoint_host(&endpoint) else {
            continue;
        };
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(_)) => ipv6.push(endpoint),
            Ok(IpAddr::V4(_)) => ipv4.push(endpoint),
            Err(_) => continue,
        }
    }
    ipv6.extend(ipv4);
    ipv6
}

pub fn block_rounds(
    endpoints: &[String],
    is_dead: impl Fn(&str) -> bool,
    skip_dead: bool,
    rounds: usize,
) -> HashMap<String, usize> {
    let mut blocks = HashMap::new();
    for endpoint in endpoints {
        let block = endpoint_block(endpoint);
        if skip_dead && is_dead(&block) {
            continue;
        }
        blocks.entry(block).or_insert(rounds);
    }
    blocks
}

pub fn interleave_by_block(endpoints: Vec<String>) -> Vec<String> {
    if endpoints.len() < 2 {
        return endpoints;
    }
    let mut order = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for endpoint in endpoints {
        let block = endpoint_block(&endpoint);
        if !groups.contains_key(&block) {
            order.push(block.clone());
        }
        groups.entry(block).or_default().push(endpoint);
    }
    if order.len() < 2 {
        let mut flat = Vec::new();
        for block in order {
            if let Some(group) = groups.remove(&block) {
                flat.extend(group);
            }
        }
        return flat;
    }
    let mut interleaved = Vec::new();
    let mut round = 0usize;
    loop {
        let mut added = false;
        for block in &order {
            if let Some(group) = groups.get(block) {
                if round < group.len() {
                    interleaved.push(group[round].clone());
                    added = true;
                }
            }
        }
        if !added {
            return interleaved;
        }
        round += 1;
    }
}

pub fn normalize_endpoint(endpoint: &str) -> Result<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err(anyhow!("empty WARP endpoint"));
    }
    let with_port = if endpoint.contains(':') {
        if let Ok(ip) = endpoint.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(addr) => format!("{addr}:2408"),
                IpAddr::V6(addr) => format!("[{addr}]:2408"),
            }
        } else {
            endpoint.to_string()
        }
    } else {
        format!("{endpoint}:2408")
    };
    if let Ok(addr) = with_port.parse::<SocketAddr>() {
        let port = if addr.port() == 0 { 2408 } else { addr.port() };
        return Ok(SocketAddr::new(addr.ip(), port).to_string());
    }
    if let Some(rest) = with_port.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let port = rest[end + 1..].trim_start_matches(':');
            let port = if port.is_empty() || port == "0" {
                "2408"
            } else {
                port
            };
            return Ok(format!("[{host}]:{port}"));
        }
    }
    if let Some((host, port)) = with_port.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            let port = if port.is_empty() || port == "0" {
                "2408"
            } else {
                port
            };
            return Ok(format!("{host}:{port}"));
        }
    }
    Ok(format!("{with_port}:2408"))
}

pub async fn resolve_endpoints(candidates: &[String], fallback: &str) -> Result<Vec<String>> {
    let mut candidates = candidates.to_vec();
    if candidates.is_empty() && !fallback.is_empty() {
        candidates.push(fallback.to_string());
    }
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    for candidate in &candidates {
        let normalized = match normalize_endpoint(candidate) {
            Ok(normalized) => normalized,
            Err(_) => continue,
        };
        let host = endpoint_host(&normalized).unwrap_or_default();
        let port = normalized
            .rsplit_once(':')
            .map(|(_, port)| port)
            .unwrap_or("2408")
            .to_string();
        if host.parse::<IpAddr>().is_ok() {
            if seen.insert(normalized.clone()) {
                endpoints.push(normalized);
            }
        } else {
            let Ok(addrs) = lookup_host(&host).await else {
                continue;
            };
            for ip in addrs {
                let value = match ip {
                    IpAddr::V4(addr) => format!("{addr}:{port}"),
                    IpAddr::V6(addr) => format!("[{addr}]:{port}"),
                };
                if seen.insert(value.clone()) {
                    endpoints.push(value);
                }
            }
        }
        if endpoints.len() >= PROBE_CANDIDATES {
            break;
        }
    }
    if endpoints.is_empty() {
        return Err(anyhow!("resolve WARP endpoint candidates {candidates:?}"));
    }
    endpoints.truncate(PROBE_CANDIDATES);
    Ok(endpoints)
}

async fn lookup_host(host: &str) -> Result<Vec<IpAddr>> {
    {
        let cache = DNS_CACHE.lock();
        if let Some((addrs, expires)) = cache.get(host) {
            if *expires > Instant::now() {
                return Ok(addrs.clone());
            }
        }
    }
    let resolved = tokio::net::lookup_host((host, 0u16))
        .await
        .map_err(|error| anyhow!("resolve {host}: {error}"))?;
    let mut addrs = Vec::new();
    for addr in resolved {
        if !addrs.contains(&addr.ip()) {
            addrs.push(addr.ip());
        }
    }
    if addrs.is_empty() {
        return Err(anyhow!("resolve {host}: no addresses"));
    }
    DNS_CACHE.lock().insert(
        host.to_string(),
        (addrs.clone(), Instant::now() + DNS_CACHE_TTL),
    );
    Ok(addrs)
}

pub fn host_has_ipv6() -> bool {
    {
        let cache = HOST_IPV6.lock();
        if let Some((value, expires)) = *cache {
            if expires > Instant::now() {
                return value;
            }
        }
    }
    let detected = detect_host_ipv6();
    *HOST_IPV6.lock() = Some((detected, Instant::now() + HOST_IPV6_CACHE_TTL));
    detected
}

fn detect_host_ipv6() -> bool {
    let Ok(socket) = UdpSocket::bind("[::]:0") else {
        return false;
    };
    socket.connect("[2606:4700:d0::a29f:c001]:2408").is_ok()
}

pub fn socket_routable(address: SocketAddr) -> bool {
    let bind = if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let Ok(socket) = UdpSocket::bind(bind) else {
        return false;
    };
    socket.connect(address).is_ok()
}

pub fn random_source(prefix: &str) -> Result<Ipv6Addr> {
    use rand::RngCore;
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Ok(Ipv6Addr::UNSPECIFIED);
    }
    let (address, bits) = match prefix.split_once('/') {
        Some((address, bits)) => {
            let bits = bits
                .parse::<u8>()
                .map_err(|_| anyhow!("invalid source IPv6 prefix"))?;
            (address, bits.min(128))
        }
        None => (prefix, 64u8),
    };
    let base: Ipv6Addr = address
        .parse()
        .map_err(|_| anyhow!("invalid source IPv6 prefix"))?;
    let mut octets = base.octets();
    let mut noise = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut noise);
    for index in 0..16 {
        let keep = bits as i32 - (index as i32) * 8;
        if keep >= 8 {
            continue;
        }
        if keep <= 0 {
            octets[index] = noise[index];
        } else {
            let mask = 0xFFu8 << (8 - keep as u8);
            octets[index] = (octets[index] & mask) | (noise[index] & !mask);
        }
    }
    Ok(Ipv6Addr::from(octets))
}

pub fn split_endpoint(endpoint: &str) -> Option<(String, u16)> {
    let endpoint = normalize_endpoint(endpoint).ok()?;
    let host = endpoint_host(&endpoint)?;
    let port = endpoint
        .rsplit_once(':')
        .map(|(_, port)| port)
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or(2408);
    Some((host, port))
}

pub fn is_ipv4_endpoint(endpoint: &str) -> bool {
    endpoint_host(endpoint)
        .and_then(|host| host.parse::<IpAddr>().ok())
        .map(|address| address.is_ipv4())
        .unwrap_or(false)
}

pub fn endpoint_socket(endpoint: &str) -> Option<SocketAddr> {
    normalize_endpoint(endpoint).ok()?.parse().ok()
}

pub fn endpoint_v4(host: &str, port: u16) -> Option<SocketAddr> {
    host.parse::<Ipv4Addr>()
        .ok()
        .map(|address| SocketAddr::new(IpAddr::V4(address), port))
}
