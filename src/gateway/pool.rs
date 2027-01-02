//! Proxy transports and the anonymous free-tier exit pool.

use crate::config::{self, Config};
use crate::httpx;
use anyhow::Result;
use once_cell::sync::Lazy;
use reqwest::Client;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static CLOCK: Lazy<Instant> = Lazy::new(Instant::now);

fn now_nanos() -> u64 {
    CLOCK.elapsed().as_nanos() as u64
}

pub struct ProxyTransport {
    pub index: usize,
    pub name: String,
    pub pool: bool,
    pub keys_only: bool,
    pub client: Client,
    pub bun: Option<Arc<httpx::Transport>>,
    healthy: AtomicBool,
    blocked_until: AtomicU64,
}

impl ProxyTransport {
    pub fn blocked(&self, now: u64) -> bool {
        self.blocked_until.load(Ordering::Relaxed) > now
    }

    pub fn mark_blocked(&self, wait: Duration) {
        let until = now_nanos().saturating_add(wait.as_nanos() as u64);
        self.blocked_until.store(until, Ordering::Relaxed);
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }
}

pub struct ProxyTransports {
    pub items: Vec<Arc<ProxyTransport>>,
}

pub fn build_bun_transport(cfg: &Config, proxy: Option<url::Url>) -> Result<httpx::Transport> {
    build_bun_transport_with_dialer(cfg, proxy, None)
}

pub fn build_bun_transport_with_dialer(
    cfg: &Config,
    proxy: Option<url::Url>,
    dialer: Option<Arc<dyn httpx::Dialer>>,
) -> Result<httpx::Transport> {
    httpx::Transport::new(httpx::TransportOptions {
        proxy,
        dialer,
        connect_timeout: Duration::from_secs(cfg.performance.connect_timeout_seconds.max(1) as u64),
        response_header_timeout: cfg
            .performance
            .attempt_timeout(Duration::from_secs(cfg.retry.timeout_seconds.max(1) as u64)),
        idle_timeout: Duration::from_secs(cfg.performance.idle_conn_timeout_seconds.max(1) as u64),
        max_idle_per_host: cfg.performance.max_idle_conns_per_host.max(1) as usize,
        keep_alive: true,
        bun: true,
        ..Default::default()
    })
}

impl ProxyTransports {
    pub fn from_config(cfg: &Config) -> Arc<Self> {
        let connect = Duration::from_secs(cfg.performance.connect_timeout_seconds.max(1) as u64);
        let timeout = cfg
            .performance
            .attempt_timeout(Duration::from_secs(cfg.retry.timeout_seconds.max(1) as u64));
        let idle = cfg.performance.max_idle_conns_per_host.max(1) as usize;
        let mut items = Vec::new();
        for (index, raw) in cfg.runtime_proxies().into_iter().enumerate() {
            let (clean, pool) = config::parse_proxy_entry(&raw);
            let direct = !config::direct_network(&clean).is_empty();
            let mut builder = Client::builder()
                .connect_timeout(connect)
                .timeout(timeout)
                .pool_max_idle_per_host(idle)
                .pool_idle_timeout(Duration::from_secs(
                    cfg.performance.idle_conn_timeout_seconds.max(1) as u64,
                ));
            if !direct && !clean.is_empty() {
                if let Ok(proxy) = reqwest::Proxy::all(&clean) {
                    builder = builder.proxy(proxy);
                }
            }
            let client = builder.build().unwrap_or_else(|_| Client::new());
            let proxy_url = if !direct && !clean.is_empty() {
                url::Url::parse(&clean).ok()
            } else {
                None
            };
            let bun = build_bun_transport(cfg, proxy_url).ok().map(Arc::new);
            items.push(Arc::new(ProxyTransport {
                index,
                name: clean,
                pool,
                keys_only: false,
                client,
                bun,
                healthy: AtomicBool::new(true),
                blocked_until: AtomicU64::new(0),
            }));
        }
        Arc::new(Self { items })
    }

    pub fn has_healthy(&self) -> bool {
        self.items.iter().any(|item| item.healthy())
    }

    pub fn health_counts(&self) -> (usize, usize) {
        let healthy = self.items.iter().filter(|item| item.healthy()).count();
        (self.items.len(), healthy)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AnonymousBackoff {
    pub threshold: i32,
    pub base: Duration,
    pub max: Duration,
}

impl Default for AnonymousBackoff {
    fn default() -> Self {
        Self {
            threshold: 0,
            base: Duration::from_secs(30),
            max: Duration::from_secs(8 * 60),
        }
    }
}

pub struct AnonymousNode {
    pub proxy: Arc<ProxyTransport>,
    failures: AtomicU32,
    cooldown_until: AtomicU64,
}

impl AnonymousNode {
    pub fn client(&self) -> Client {
        self.proxy.client.clone()
    }

    pub fn bun_transport(&self) -> Option<Arc<httpx::Transport>> {
        self.proxy.bun.clone()
    }

    pub fn name(&self) -> &str {
        &self.proxy.name
    }
}

pub struct AnonymousNodes {
    nodes: Vec<Arc<AnonymousNode>>,
    next: AtomicU64,
    cooldown: Duration,
    has_pool: bool,
    backoff: AnonymousBackoff,
    breaker_until: AtomicU64,
    breaker_strikes: AtomicI32,
    consecutive: AtomicI32,
    probing: AtomicBool,
}

pub struct AnonymousCursor {
    pool: Option<Arc<AnonymousNodes>>,
    start: i64,
    offset: usize,
    used: Vec<bool>,
    single: bool,
}

impl AnonymousNodes {
    pub fn new(
        enabled: bool,
        transports: &ProxyTransports,
        cooldown: Duration,
        backoff: AnonymousBackoff,
    ) -> Arc<Self> {
        let mut nodes = Vec::new();
        let mut has_pool = false;
        if enabled {
            for proxy in &transports.items {
                if proxy.keys_only {
                    continue;
                }
                if proxy.pool {
                    has_pool = true;
                }
                nodes.push(Arc::new(AnonymousNode {
                    proxy: proxy.clone(),
                    failures: AtomicU32::new(0),
                    cooldown_until: AtomicU64::new(0),
                }));
            }
        }
        Arc::new(Self {
            nodes,
            next: AtomicU64::new(0),
            cooldown,
            has_pool,
            backoff,
            breaker_until: AtomicU64::new(0),
            breaker_strikes: AtomicI32::new(0),
            consecutive: AtomicI32::new(0),
            probing: AtomicBool::new(false),
        })
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn has_pool(&self) -> bool {
        self.has_pool
    }

    pub fn blocked_exits(&self, now: u64) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        self.nodes.iter().all(|node| node.proxy.blocked(now))
    }

    pub fn cursor_for_proxy(self: &Arc<Self>, proxy: &Arc<ProxyTransport>) -> AnonymousCursor {
        let mut cursor = AnonymousCursor {
            pool: Some(self.clone()),
            start: -1,
            offset: self.nodes.len(),
            used: Vec::new(),
            single: true,
        };
        for (index, node) in self.nodes.iter().enumerate() {
            if Arc::ptr_eq(&node.proxy, proxy) {
                cursor.start = index as i64;
                return cursor;
            }
        }
        cursor
    }

    pub fn cursor_for(self: &Arc<Self>, affinity: &str) -> AnonymousCursor {
        if self.nodes.is_empty() {
            return AnonymousCursor {
                pool: Some(self.clone()),
                start: 0,
                offset: 0,
                used: Vec::new(),
                single: false,
            };
        }
        let start = if affinity.is_empty() {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            (index % self.nodes.len() as u64) as i64
        } else {
            let mut hasher = DefaultHasher::new();
            affinity.hash(&mut hasher);
            (hasher.finish() % self.nodes.len() as u64) as i64
        };
        AnonymousCursor {
            pool: Some(self.clone()),
            start,
            offset: 0,
            used: Vec::new(),
            single: false,
        }
    }

    pub fn cursor_for_offset(self: &Arc<Self>, affinity: &str, offset: usize) -> AnonymousCursor {
        let mut cursor = self.cursor_for(affinity);
        if !self.nodes.is_empty() && offset > 0 {
            cursor.start = (cursor.start + offset as i64) % self.nodes.len() as i64;
        }
        cursor
    }

    pub fn allow_attempt(&self) -> bool {
        if self.backoff.threshold < 1 {
            return true;
        }
        let until = self.breaker_until.load(Ordering::Relaxed);
        if until == 0 {
            return true;
        }
        if now_nanos() < until {
            return false;
        }
        self.probing
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    pub fn open(&self) -> bool {
        let until = self.breaker_until.load(Ordering::Relaxed);
        until != 0 && now_nanos() < until
    }

    pub fn release_probe(&self) {
        self.probing.store(false, Ordering::Relaxed);
    }

    pub fn note_success(&self) {
        self.consecutive.store(0, Ordering::Relaxed);
        self.breaker_strikes.store(0, Ordering::Relaxed);
        self.breaker_until.store(0, Ordering::Relaxed);
        self.probing.store(false, Ordering::Relaxed);
    }

    pub fn note_neutral(&self) {
        self.consecutive.store(0, Ordering::Relaxed);
        self.breaker_until.store(0, Ordering::Relaxed);
        self.probing.store(false, Ordering::Relaxed);
    }

    pub fn note_failure(&self) -> (Duration, bool) {
        if self.backoff.threshold < 1 {
            return (Duration::ZERO, false);
        }
        let now = now_nanos();
        let until = self.breaker_until.load(Ordering::Relaxed);
        if self.probing.load(Ordering::Relaxed) || (until != 0 && now >= until) {
            return self.trip();
        }
        if self.consecutive.fetch_add(1, Ordering::Relaxed) + 1 < self.backoff.threshold {
            return (Duration::ZERO, false);
        }
        self.trip()
    }

    pub fn force_open(&self) -> (Duration, bool) {
        if self.backoff.threshold < 1 {
            return (Duration::ZERO, false);
        }
        self.trip()
    }

    fn trip(&self) -> (Duration, bool) {
        self.consecutive.store(0, Ordering::Relaxed);
        let strike = self.breaker_strikes.fetch_add(1, Ordering::Relaxed) + 1;
        let shift = (strike - 1).clamp(0, 30) as u32;
        let mut pause = self.backoff.base.saturating_mul(1u32 << shift.min(20));
        if pause > self.backoff.max || pause.is_zero() {
            pause = self.backoff.max;
        }
        self.breaker_until.store(
            now_nanos().saturating_add(pause.as_nanos() as u64),
            Ordering::Relaxed,
        );
        self.probing.store(false, Ordering::Relaxed);
        (pause, true)
    }

    pub fn mark_success(&self, node: &AnonymousNode) {
        node.failures.store(0, Ordering::Relaxed);
        node.cooldown_until.store(0, Ordering::Relaxed);
    }

    pub fn restore_proxy(&self, proxy: &Arc<ProxyTransport>) -> usize {
        let mut cleared = 0;
        for node in &self.nodes {
            if !Arc::ptr_eq(&node.proxy, proxy) {
                continue;
            }
            if node.cooldown_until.load(Ordering::Relaxed) == 0
                && node.failures.load(Ordering::Relaxed) == 0
            {
                continue;
            }
            node.failures.store(0, Ordering::Relaxed);
            node.cooldown_until.store(0, Ordering::Relaxed);
            cleared += 1;
        }
        cleared
    }

    pub fn mark_failure(
        &self,
        node: &AnonymousNode,
        status: Option<u16>,
        error: bool,
        retry_after: Duration,
    ) {
        if node.proxy.pool {
            return;
        }
        if !error {
            if let Some(status) = status {
                if status != 401 && status != 403 && status != 429 && status < 500 {
                    return;
                }
            }
        }
        let failures = node.failures.fetch_add(1, Ordering::Relaxed) + 1;
        let shift = (failures - 1).min(3);
        let mut delay = self.cooldown.saturating_mul(1u32 << shift);
        if retry_after > delay {
            delay = retry_after.min(self.cooldown.saturating_mul(8));
        }
        node.cooldown_until.store(
            now_nanos().saturating_add(delay.as_nanos() as u64),
            Ordering::Relaxed,
        );
    }
}

impl AnonymousCursor {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Arc<AnonymousNode>> {
        let pool = self.pool.clone()?;
        if pool.nodes.is_empty() {
            return None;
        }
        let n = pool.nodes.len();
        if self.used.len() != n {
            self.used = vec![false; n];
        }
        if self.single {
            let index = self.start;
            self.start = -1;
            if index < 0 || index as usize >= n {
                return None;
            }
            return Some(pool.nodes[index as usize].clone());
        }
        let now = now_nanos();
        let blocked = |node: &AnonymousNode| node.proxy.blocked(now);
        while self.offset < n {
            let index = (self.start.max(0) as usize + self.offset) % n;
            self.offset += 1;
            let node = pool.nodes[index].clone();
            if blocked(&node) {
                self.used[index] = true;
                continue;
            }
            let cooled = node.cooldown_until.load(Ordering::Relaxed) <= now;
            if node.proxy.pool || (!self.used[index] && node.proxy.healthy() && cooled) {
                self.used[index] = true;
                return Some(node);
            }
        }
        if pool.has_pool {
            for _ in 0..n {
                let index = (self.start.max(0) as usize + self.offset) % n;
                self.offset += 1;
                let node = pool.nodes[index].clone();
                if node.proxy.pool && !blocked(&node) {
                    return Some(node);
                }
            }
        }
        let mut choice: Option<usize> = None;
        let mut earliest = u64::MAX;
        let mut choice_healthy = false;
        for step in 0..n {
            let index = (self.start.max(0) as usize + step) % n;
            if self.used[index] {
                continue;
            }
            let node = &pool.nodes[index];
            if blocked(node) {
                continue;
            }
            let healthy = node.proxy.healthy();
            let until = node.cooldown_until.load(Ordering::Relaxed);
            if choice.is_none()
                || (healthy && !choice_healthy)
                || (healthy == choice_healthy && until < earliest)
            {
                choice = Some(index);
                earliest = until;
                choice_healthy = healthy;
            }
        }
        if let Some(index) = choice {
            self.used[index] = true;
            return Some(pool.nodes[index].clone());
        }
        None
    }
}

pub fn mark_restored(nodes: &AnonymousNodes, transports: &ProxyTransports) {
    for proxy in &transports.items {
        nodes.restore_proxy(proxy);
    }
}
