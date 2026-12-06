//! Cloudflare WARP device registration.

use base64::Engine;
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_API_BASE: &str = "https://api.cloudflareclient.com/v0i1909051800";
pub const DEFAULT_PEER: &str = "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=";
pub const DEFAULT_RATE_LIMIT_PAUSE: Duration = Duration::from_secs(12);
pub const MAX_RATE_LIMIT_PAUSE: Duration = Duration::from_secs(5 * 60);
pub const REGISTRATION_WINDOW: Duration = MAX_RATE_LIMIT_PAUSE;

const FALLBACK_ENDPOINTS: &[&str] = &[
    "162.159.192.1:2408",
    "[2606:4700:d0::a29f:c001]:2408",
    "162.159.193.1:2408",
    "engage.cloudflareclient.com:2408",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Registration {
    pub id: String,
    pub token: String,
    pub private_key: String,
    pub public_key: String,
    pub address_v4: String,
    pub address_v6: String,
    pub peer_public_key: String,
    pub endpoint: String,
    pub endpoints: Vec<String>,
}

#[derive(Debug)]
pub struct RegistrationPaused {
    pub retry_after: Duration,
    pub reason: String,
}

impl std::fmt::Display for RegistrationPaused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Cloudflare registration paused for {:?}: {}",
            self.retry_after, self.reason
        )
    }
}

impl std::error::Error for RegistrationPaused {}

pub fn registration_pause(error: &anyhow::Error) -> Option<Duration> {
    error
        .downcast_ref::<RegistrationPaused>()
        .map(|paused| paused.retry_after)
}

#[derive(Deserialize, Default)]
struct DeviceEnvelope {
    #[serde(default)]
    result: DeviceResult,
}

#[derive(Deserialize, Default)]
struct DeviceResult {
    #[serde(default)]
    id: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    warp_enabled: bool,
    #[serde(default)]
    config: DeviceConfig,
}

#[derive(Deserialize, Default)]
struct DeviceConfig {
    #[serde(default)]
    interface: DeviceInterface,
    #[serde(default)]
    peers: Vec<DevicePeer>,
}

#[derive(Deserialize, Default)]
struct DeviceInterface {
    #[serde(default)]
    addresses: DeviceAddresses,
}

#[derive(Deserialize, Default)]
struct DeviceAddresses {
    #[serde(default)]
    v4: String,
    #[serde(default)]
    v6: String,
}

#[derive(Deserialize, Default)]
struct DevicePeer {
    #[serde(default)]
    public_key: String,
    #[serde(default)]
    endpoint: DeviceEndpoint,
}

#[derive(Deserialize, Default)]
struct DeviceEndpoint {
    #[serde(default)]
    v4: String,
    #[serde(default)]
    v6: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    ports: Vec<i64>,
}

pub struct Registrar {
    base: String,
    client: Client,
    blocked_till: Mutex<Option<Instant>>,
}

impl Registrar {
    pub fn new() -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(4)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            base: DEFAULT_API_BASE.to_string(),
            client,
            blocked_till: Mutex::new(None),
        }
    }

    pub fn blocked(&self) -> Duration {
        let guard = self.blocked_till.lock();
        match *guard {
            Some(until) => until.saturating_duration_since(Instant::now()),
            None => Duration::ZERO,
        }
    }

    fn pause(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let mut guard = self.blocked_till.lock();
        let until = Instant::now() + wait;
        if guard.map(|current| until > current).unwrap_or(true) {
            *guard = Some(until);
        }
    }

    pub async fn register(&self) -> anyhow::Result<Registration> {
        let wait = self.blocked();
        if !wait.is_zero() {
            return Err(anyhow::Error::new(RegistrationPaused {
                retry_after: wait,
                reason: "Cloudflare rate limit".into(),
            }));
        }
        let (private_key, public_key) = wireguard_keypair()?;
        let request = serde_json::json!({
            "key": public_key,
            "install_id": "",
            "fcm_token": "",
            "tos": "2021-09-14T17:00:00.000+00:00",
            "model": "PC",
            "serial_number": "",
            "locale": "en_US",
        });
        let body = serde_json::to_vec(&request)?;
        let mut created: DeviceEnvelope = self
            .do_json("POST", "/reg", Some(&body), "")
            .await
            .map_err(|error| anyhow::anyhow!("create WARP device: {error}"))?;
        if created.result.id.is_empty() || created.result.token.is_empty() {
            return Err(anyhow::anyhow!(
                "create WARP device: response omitted id or token"
            ));
        }
        if !created.result.warp_enabled || !has_device_config(&created.result) {
            let enabled = serde_json::to_vec(&serde_json::json!({"warp_enabled": true}))?;
            let patched: DeviceEnvelope = self
                .do_json(
                    "PATCH",
                    &format!("/reg/{}", created.result.id),
                    Some(&enabled),
                    &created.result.token,
                )
                .await
                .map_err(|error| anyhow::anyhow!("enable WARP device: {error}"))?;
            created = patched;
            if !created.result.warp_enabled || !has_device_config(&created.result) {
                created = self
                    .do_json(
                        "GET",
                        &format!("/reg/{}", created.result.id),
                        None,
                        &created.result.token,
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!("read WARP device: {error}"))?;
            }
        }
        if !created.result.warp_enabled {
            return Err(anyhow::anyhow!("read WARP device: WARP is not enabled"));
        }
        let addresses = &created.result.config.interface.addresses;
        let mut peer_public_key = String::new();
        let mut endpoints = Vec::new();
        if let Some(peer) = created.result.config.peers.first() {
            peer_public_key = peer.public_key.clone();
            let bases = [&peer.endpoint.v4, &peer.endpoint.v6, &peer.endpoint.host];
            let mut ports = vec![2408i64];
            for port in &peer.endpoint.ports {
                if *port <= 0 || *port > 65535 {
                    continue;
                }
                if *port != 2408 {
                    ports.push(*port);
                }
            }
            for port in &ports {
                for base in bases {
                    if base.is_empty() {
                        continue;
                    }
                    endpoints.push(replace_endpoint_port(base, *port as u16));
                }
            }
            for base in bases {
                if !base.is_empty() {
                    endpoints.push(base.to_string());
                }
            }
        }
        for fallback in FALLBACK_ENDPOINTS {
            endpoints.push((*fallback).to_string());
        }
        let endpoints = unique_endpoints(endpoints);
        if peer_public_key.is_empty() {
            peer_public_key = DEFAULT_PEER.to_string();
        }
        if addresses.v4.is_empty() && addresses.v6.is_empty() {
            return Err(anyhow::anyhow!(
                "read WARP device: config omitted both IP addresses"
            ));
        }
        Ok(Registration {
            id: created.result.id,
            token: created.result.token,
            private_key,
            public_key,
            address_v4: addresses.v4.clone(),
            address_v6: addresses.v6.clone(),
            peer_public_key,
            endpoint: endpoints.first().cloned().unwrap_or_default(),
            endpoints,
        })
    }

    async fn do_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        token: &str,
    ) -> anyhow::Result<T> {
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..4u64 {
            if attempt > 0 {
                let wait = Duration::from_secs(2u64 << (attempt - 1));
                tokio::time::sleep(wait).await;
            }
            let url = format!("{}{}", self.base.trim_end_matches('/'), path);
            let mut request = match method {
                "POST" => self.client.post(&url),
                "PATCH" => self.client.patch(&url),
                _ => self.client.get(&url),
            }
            .header("Content-Type", "application/json")
            .header("CF-Client-Version", "a-6.10-2158")
            .header("User-Agent", "okhttp/3.12.1");
            if !token.is_empty() {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            if let Some(body) = body {
                request = request.body(body.to_vec());
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(anyhow::anyhow!("{error}"));
                    continue;
                }
            };
            let status = response.status();
            let retry_after = response
                .headers()
                .get("Retry-After")
                .and_then(|value| value.to_str().ok())
                .map(parse_retry_after)
                .unwrap_or(Duration::ZERO);
            let data = match response.bytes().await {
                Ok(data) => data,
                Err(error) => {
                    last_error = Some(anyhow::anyhow!("{error}"));
                    continue;
                }
            };
            if !status.is_success() {
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    let mut pause = retry_after;
                    if pause.is_zero() {
                        pause = DEFAULT_RATE_LIMIT_PAUSE;
                    }
                    if pause > MAX_RATE_LIMIT_PAUSE {
                        pause = MAX_RATE_LIMIT_PAUSE;
                    }
                    self.pause(pause);
                    return Err(anyhow::Error::new(RegistrationPaused {
                        retry_after: pause,
                        reason: "Cloudflare rate limit".into(),
                    }));
                }
                last_error = Some(anyhow::anyhow!("Cloudflare API HTTP {}", status.as_u16()));
                if status.as_u16() < 500 {
                    return Err(last_error.unwrap());
                }
                continue;
            }
            let limit = data.len().min(1 << 20);
            return serde_json::from_slice(&data[..limit])
                .map_err(|error| anyhow::anyhow!("decode Cloudflare API response: {error}"));
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Cloudflare API request failed")))
    }
}

impl Default for Registrar {
    fn default() -> Self {
        Self::new()
    }
}

fn has_device_config(result: &DeviceResult) -> bool {
    !result.config.interface.addresses.v4.is_empty()
        || !result.config.interface.addresses.v6.is_empty()
}

fn wireguard_keypair() -> anyhow::Result<(String, String)> {
    use rand::rngs::OsRng;
    let secret = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let public = x25519_dalek::PublicKey::from(&secret);
    let engine = base64::engine::general_purpose::STANDARD;
    Ok((
        engine.encode(secret.to_bytes()),
        engine.encode(public.as_bytes()),
    ))
}

pub fn parse_retry_after(value: &str) -> Duration {
    let value = value.trim();
    if value.is_empty() {
        return Duration::ZERO;
    }
    if let Ok(seconds) = value.parse::<u64>() {
        if seconds > 0 {
            return Duration::from_secs(seconds);
        }
    }
    if let Ok(when) =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822)
    {
        let now = time::OffsetDateTime::now_utc();
        if when > now {
            return (when - now).unsigned_abs();
        }
    }
    Duration::ZERO
}

fn replace_endpoint_port(endpoint: &str, port: u16) -> String {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return String::new();
    }
    if let Ok(addr) = endpoint.parse::<std::net::SocketAddr>() {
        return std::net::SocketAddr::new(addr.ip(), port).to_string();
    }
    if let Ok(ip) = endpoint.parse::<std::net::IpAddr>() {
        return std::net::SocketAddr::new(ip, port).to_string();
    }
    if endpoint.starts_with('[') {
        if let Some(end) = endpoint.find(']') {
            return format!("{}:{}", &endpoint[..=end], port);
        }
    }
    if let Some((host, _)) = endpoint.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            return format!("{host}:{port}");
        }
    }
    format!("{endpoint}:{port}")
}

pub fn unique_endpoints(endpoints: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for endpoint in endpoints {
        let endpoint = endpoint.trim().to_string();
        if endpoint.is_empty() || !seen.insert(endpoint.clone()) {
            continue;
        }
        result.push(endpoint);
    }
    result
}

pub fn parse_address(value: &str) -> anyhow::Result<std::net::IpAddr> {
    let value = value.trim();
    if let Ok(addr) = value.parse::<std::net::IpAddr>() {
        return Ok(addr);
    }
    if let Some((host, _)) = value.split_once('/') {
        if let Ok(addr) = host.parse::<std::net::IpAddr>() {
            return Ok(addr);
        }
    }
    Err(anyhow::anyhow!("invalid WARP address {value:?}"))
}

pub fn uapi_key(encoded: &str) -> anyhow::Result<[u8; 32]> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| anyhow::anyhow!("invalid WireGuard key"))?;
    if decoded.len() != 32 {
        return Err(anyhow::anyhow!("invalid WireGuard key"));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    Ok(key)
}

pub fn parse_v4(value: &str) -> Option<Ipv4Addr> {
    parse_address(value).ok().and_then(|address| match address {
        std::net::IpAddr::V4(address) => Some(address),
        _ => None,
    })
}

pub fn parse_v6(value: &str) -> Option<Ipv6Addr> {
    parse_address(value).ok().and_then(|address| match address {
        std::net::IpAddr::V6(address) => Some(address),
        _ => None,
    })
}

pub fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}
