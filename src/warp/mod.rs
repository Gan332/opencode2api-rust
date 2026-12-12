//! Cloudflare WARP registration, userspace datapath and rotating egress pool.
//!
//! Each exit is a userspace WireGuard device (boringtun) whose decapsulated IP
//! packets feed a smoltcp TCP stack. The stack terminates TCP inside the
//! process and exposes a loopback SOCKS5 proxy, so an ordinary HTTP client can
//! leave through the tunnel without a TUN device, root privileges or system
//! routes.

pub mod endpoint;
pub mod exit;
pub mod pool;
pub mod registrar;
pub mod tunnel;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub use exit::Exit;
pub use pool::{Lease, Pool};
pub use registrar::Registration;
pub use tunnel::Tunnel;

pub const DEFAULT_POOL_SIZE: usize = 2;
pub const REGISTRATION_WINDOW: std::time::Duration = registrar::REGISTRATION_WINDOW;
pub const EGRESS_COOLDOWN: std::time::Duration = pool::EGRESS_COOLDOWN;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stack {
    Ipv4,
    #[default]
    Ipv6,
    Dual,
}

impl Stack {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::Dual => "dual",
        }
    }
}

pub fn parse_stack(value: &str) -> Result<Stack> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "ipv6" | "v6" => Ok(Stack::Ipv6),
        "ipv4" | "v4" => Ok(Stack::Ipv4),
        "dual" | "both" => Ok(Stack::Dual),
        other => bail!("unsupported WARP stack {other:?}; use ipv6, ipv4 or dual"),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Options {
    pub pool_size: usize,
    pub stack: String,
    pub source_ipv6: String,
    pub state_file: String,
    #[serde(default)]
    pub device_file: String,
    pub proxy_fallback: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            pool_size: DEFAULT_POOL_SIZE,
            stack: "ipv6".to_string(),
            source_ipv6: String::new(),
            state_file: String::new(),
            device_file: String::new(),
            proxy_fallback: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExitStatus {
    pub egress: String,
    pub endpoints: Vec<String>,
    pub penalized: bool,
    pub retired: bool,
    pub refs: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub stack: String,
    pub size: usize,
    pub preload: usize,
    pub active: usize,
    pub standby: usize,
    pub cooling: usize,
    pub egress: Vec<String>,
    pub closed: bool,
}

pub fn state_path(config_path: &str) -> String {
    if config_path.is_empty() {
        return String::new();
    }
    format!("{config_path}.warp-peers.json")
}

pub fn device_path(config_path: &str) -> String {
    if config_path.is_empty() {
        return String::new();
    }
    format!("{config_path}.warp-devices.json")
}

pub fn random_hex(size: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0u8; size];
    rand::thread_rng().fill_bytes(&mut buffer);
    hex::encode(buffer)
}

pub fn hash_egress(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

pub fn socket_addr(value: &str) -> Option<std::net::SocketAddr> {
    value.parse().ok()
}

pub fn random_source(prefix: &str) -> Result<std::net::Ipv6Addr> {
    endpoint::random_source(prefix)
}
