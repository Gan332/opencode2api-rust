//! Gateway routing, upstream attempts, model aliases and runtime management.

pub mod abuse;
pub mod client_environment;
pub mod continuation;
pub mod errors;
pub mod first_event;
pub mod health;
pub mod oauth_refresh;
pub mod opencode_prompt;
pub mod pool;
pub mod probe;
pub mod proxy_check;
pub mod sse;
pub mod title;
pub mod tooladapt;
pub mod toolshape;
pub mod upstream;

use crate::config::{self, Config, PromptEnvironmentConfig, Tier};
use crate::gateway::first_event::ByteStream;
use crate::identity::RequestIDs;
use crate::jsonutil::JMap;
use crate::models::{AvailabilityRegistry, ModelCatalog, PricingRegistry, RouteDiagnostic};
use crate::protocol::model::rename_response_model;
use crate::protocol::request::{forced_effort, prepare_request};
use crate::protocol::response::{convert_response, rename_response_tool, response_usage};
use crate::protocol::tools::{client_tool_namespaces, custom_tool_names, ToolRenames};
use crate::protocol::{Protocol, Usage};
use crate::rotation::{Attempt, Manager};
use crate::telemetry::{
    ActiveRequestGuard, ActiveStreamGuard, LoggingHandle, Metrics, RequestMeta, UpstreamAttempt,
};
use anyhow::{anyhow, Result};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use futures_util::{Stream, StreamExt};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;

const MAX_REQUEST_BODY: usize = 32 << 20;
const MAX_RESPONSE_BODY: usize = 64 << 20;
const MAX_ERROR_BODY: usize = 4 << 20;
const WARP_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EffectiveListeners {
    pub api: String,
    pub webui: String,
    pub webui_enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApplyResult {
    pub applied: bool,
    pub restart_required: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeyStatus {
    pub id: String,
    pub tier: String,
    pub index: usize,
    pub proxy_index: i32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bound: bool,
    pub failures: u32,
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cooldown_until: Option<OffsetDateTime>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProxyStatus {
    pub index: usize,
    pub address: String,
    pub healthy: bool,
    pub checking: bool,
    pub anonymous: bool,
    pub zen_keys: usize,
    pub go_keys: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WarpStatus {
    pub enabled: bool,
    pub stack: String,
    pub size: usize,
    pub active: usize,
    pub standby: usize,
    pub cooling: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ResourceSnapshot {
    pub models: crate::models::CatalogSnapshot,
    pub keys: Vec<KeyStatus>,
    pub proxies: Vec<ProxyStatus>,
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warp: Option<WarpStatus>,
    pub metadata: crate::models::MetadataSnapshot,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DebugKeyView {
    pub id: String,
    pub tier: String,
    pub display: String,
}

pub struct Gateway {
    pub cfg: Config,
    pub catalog: Arc<ModelCatalog>,
    pub rotation: Arc<Manager>,
    pub monitor: Arc<Metrics>,
    pub client: reqwest::Client,
    pub bun_direct: Arc<crate::httpx::Transport>,
    pub proxy_clients: parking_lot::Mutex<HashMap<String, reqwest::Client>>,
    pub proxy_bun: parking_lot::Mutex<HashMap<String, Arc<crate::httpx::Transport>>>,
    pub warp: Option<Arc<crate::warp::Pool>>,
    pub transports: Arc<pool::ProxyTransports>,
    pub anonymous: Arc<pool::AnonymousNodes>,
    pub availability: Option<Arc<AvailabilityRegistry>>,
    pub started: OffsetDateTime,
}

impl Gateway {
    pub fn redact(&self, value: &str) -> String {
        let redactor = config::secret_redactor();
        redactor.replace(&self.cfg);
        redactor.redact(value)
    }

    fn observe(&self, model: &str, success: bool, status: StatusCode, body: &str) {
        let Some(availability) = &self.availability else {
            return;
        };
        if !self.catalog.is_free_model(model) {
            return;
        }
        let _ = availability.record_passive_observation(
            model,
            success,
            status.as_u16(),
            body,
            "gateway",
            OffsetDateTime::now_utc(),
        );
    }
}

async fn build_warp_pool(cfg: &Config, config_path: &str) -> Option<Arc<crate::warp::Pool>> {
    if !cfg.warp.enabled {
        return None;
    }
    let options = crate::warp::Options {
        pool_size: cfg.warp.pool_size.max(1) as usize,
        stack: cfg.warp.stack.clone(),
        source_ipv6: cfg.warp.source_ipv6.clone(),
        state_file: crate::warp::state_path(config_path),
        device_file: crate::warp::device_path(config_path),
        proxy_fallback: cfg.warp.proxy_fallback,
    };
    match crate::warp::Pool::new(options).await {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::warn!("OpenCode WARP pool is unavailable: {error:#}");
            None
        }
    }
}

impl Gateway {
    pub fn proxy_client(&self, proxy_url: &str) -> Result<reqwest::Client> {
        if let Some(client) = self.proxy_clients.lock().get(proxy_url) {
            return Ok(client.clone());
        }
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|error| anyhow!("configure WARP SOCKS5 proxy: {error}"))?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(
                self.cfg.performance.connect_timeout_seconds.max(1) as u64,
            ))
            .timeout(self.cfg.performance.attempt_timeout(Duration::from_secs(
                self.cfg.retry.timeout_seconds.max(1) as u64,
            )))
            .pool_max_idle_per_host(self.cfg.performance.max_idle_conns_per_host.max(1) as usize)
            .pool_idle_timeout(Duration::from_secs(
                self.cfg.performance.idle_conn_timeout_seconds.max(1) as u64,
            ))
            .proxy(proxy)
            .build()
            .map_err(|error| anyhow!("build WARP HTTP client: {error}"))?;
        self.proxy_clients
            .lock()
            .insert(proxy_url.to_string(), client.clone());
        Ok(client)
    }

    pub fn proxy_bun_transport(&self, proxy_url: &str) -> Result<Arc<crate::httpx::Transport>> {
        if let Some(transport) = self.proxy_bun.lock().get(proxy_url) {
            return Ok(transport.clone());
        }
        let proxy = url::Url::parse(proxy_url)
            .map_err(|error| anyhow!("parse WARP SOCKS5 proxy URL: {error}"))?;
        let transport = Arc::new(pool::build_bun_transport(&self.cfg, Some(proxy))?);
        let mut transports = self.proxy_bun.lock();
        if let Some(existing) = transports.get(proxy_url) {
            return Ok(existing.clone());
        }
        if transports.len() >= 64 {
            transports.clear();
        }
        transports.insert(proxy_url.to_string(), transport.clone());
        Ok(transport)
    }

    pub fn warp_bun_transport(
        &self,
        lease: &crate::warp::Lease,
    ) -> Result<Arc<crate::httpx::Transport>> {
        let key = format!("warp-direct://{:p}", Arc::as_ptr(lease.exit().tunnel()));
        if let Some(transport) = self.proxy_bun.lock().get(&key) {
            return Ok(transport.clone());
        }
        let dialer: Arc<dyn crate::httpx::Dialer> = Arc::new(
            crate::warp::tunnel::TunnelDialer::new(lease.exit().tunnel().clone()),
        );
        let transport = Arc::new(pool::build_bun_transport_with_dialer(
            &self.cfg,
            None,
            Some(dialer),
        )?);
        let mut transports = self.proxy_bun.lock();
        if let Some(existing) = transports.get(&key) {
            return Ok(existing.clone());
        }
        if transports.len() >= 64 {
            transports.clear();
        }
        transports.insert(key, transport.clone());
        Ok(transport)
    }
}

#[derive(Clone)]
pub struct RuntimeState {
    pub current: Arc<RwLock<Option<Arc<Gateway>>>>,
}

impl RuntimeState {
    pub fn gateway(&self) -> Option<Arc<Gateway>> {
        self.current.read().clone()
    }
}

pub struct RuntimeController {
    path: String,
    state: RuntimeState,
    cfg: Arc<RwLock<Config>>,
    monitor: Arc<Metrics>,
    rotation: Arc<Manager>,
    pricing: Arc<PricingRegistry>,
    availability: Arc<AvailabilityRegistry>,
    oauth_refresh_lock: tokio::sync::Mutex<()>,
    apply_lock: tokio::sync::Mutex<()>,
    effective: EffectiveListeners,
    logging: std::sync::OnceLock<LoggingHandle>,
}

impl RuntimeController {
    pub async fn new(config_path: &str, mut cfg: Config, monitor: Arc<Metrics>) -> Result<Self> {
        if !cfg.webui.password.is_empty() {
            cfg.webui.password_hash = config::hash_password(&cfg.webui.password)?;
            cfg.webui.password.clear();
            config::save_atomic(config_path, &cfg)?;
            let _ = std::fs::remove_file(format!("{config_path}.bak"));
        }
        let mut rotation_cfg = cfg.rotation.clone();
        rotation_cfg.defaults();
        let rotation_path = std::path::Path::new(config_path)
            .with_file_name("rotation-state.json")
            .display()
            .to_string();
        let rotation = Arc::new(Manager::new(&rotation_path, rotation_cfg)?);
        let pricing = Arc::new(PricingRegistry::new(config_path));
        let availability_path = format!(
            "{config_path}.{}.availability.json",
            config::fingerprint(&cfg.upstream.zen)
        );
        let availability = Arc::new(AvailabilityRegistry::load(&availability_path)?);
        let warp = build_warp_pool(&cfg, config_path).await;
        let gateway = Arc::new(Self::build_gateway(
            &cfg,
            rotation.clone(),
            monitor.clone(),
            Some(availability.clone()),
            warp,
        )?);
        gateway.catalog.set_pricing_store(pricing.clone());
        gateway.catalog.set_availability_store(availability.clone());
        let cache_path = crate::models::cache::catalog_cache_path(config_path);
        gateway.catalog.set_cache_path(&cache_path);
        let _ = gateway.catalog.load_cache(&cache_path);
        let effective = EffectiveListeners {
            api: cfg.listen.clone(),
            webui: cfg.webui.listen.clone(),
            webui_enabled: cfg.webui.enabled,
        };
        let controller = Self {
            path: config_path.to_string(),
            state: RuntimeState {
                current: Arc::new(RwLock::new(Some(gateway))),
            },
            cfg: Arc::new(RwLock::new(cfg)),
            monitor,
            rotation,
            pricing,
            availability,
            oauth_refresh_lock: tokio::sync::Mutex::new(()),
            apply_lock: tokio::sync::Mutex::new(()),
            effective,
            logging: std::sync::OnceLock::new(),
        };
        Ok(controller)
    }

    pub fn attach_logging(&self, logging: LoggingHandle) {
        let _ = self.logging.set(logging);
    }

    fn build_gateway(
        cfg: &Config,
        rotation: Arc<Manager>,
        monitor: Arc<Metrics>,
        availability: Option<Arc<AvailabilityRegistry>>,
        warp: Option<Arc<crate::warp::Pool>>,
    ) -> Result<Gateway> {
        let catalog = ModelCatalog::new(
            cfg.prefer,
            cfg.models.protocols.clone().into_iter().collect(),
        );
        catalog.set_refresh_interval(Duration::from_secs(cfg.models.refresh_seconds.max(1) as u64));
        catalog.set_free_only(cfg.models.free_only);
        let mut seeds: BTreeSet<String> = cfg.models.protocols.keys().cloned().collect();
        seeds.extend(cfg.models.aliases.values().cloned());
        for model in crate::config::SOTA_MODELS {
            seeds.insert(model.to_string());
        }
        let seed: Vec<String> = seeds.into_iter().collect();
        catalog.replace(seed.clone(), seed);
        let attempt_timeout = cfg
            .performance
            .attempt_timeout(Duration::from_secs(cfg.retry.timeout_seconds.max(1) as u64));
        let transports = pool::ProxyTransports::from_config(cfg);
        let anonymous = pool::AnonymousNodes::new(
            cfg.anonymous,
            &transports,
            Duration::from_secs(cfg.performance.failure_cooldown_seconds.max(1) as u64),
            pool::AnonymousBackoff::default(),
        );
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(
                cfg.performance.connect_timeout_seconds.max(1) as u64,
            ))
            .timeout(attempt_timeout)
            .pool_max_idle_per_host(cfg.performance.max_idle_conns_per_host.max(1) as usize)
            .pool_idle_timeout(Duration::from_secs(
                cfg.performance.idle_conn_timeout_seconds.max(1) as u64,
            ))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let bun_direct = Arc::new(pool::build_bun_transport(cfg, None)?);
        Ok(Gateway {
            cfg: cfg.clone(),
            catalog: Arc::new(catalog),
            rotation,
            monitor,
            client,
            bun_direct,
            proxy_clients: parking_lot::Mutex::new(HashMap::new()),
            proxy_bun: parking_lot::Mutex::new(HashMap::new()),
            warp,
            transports,
            anonymous,
            availability,
            started: OffsetDateTime::now_utc(),
        })
    }

    pub fn handler(&self) -> Router {
        let state = self.state.clone();
        Router::new()
            .route("/v1/models", get(handle_models))
            .route("/v1/chat/completions", post(handle_chat))
            .route("/v1/responses", post(handle_responses))
            .route("/v1/messages", post(handle_anthropic))
            .route("/v1/systemone", post(handle_systemone))
            .route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                track_active,
            ))
            .route("/healthz", get(handle_health))
            .with_state(state)
    }

    pub fn config(&self) -> Config {
        self.cfg.read().clone()
    }

    pub fn webui_auth_version(&self) -> String {
        self.cfg.read().webui.auth_version()
    }

    pub fn config_path(&self) -> &str {
        &self.path
    }

    pub fn rotation(&self) -> Arc<Manager> {
        self.rotation.clone()
    }

    pub fn monitor(&self) -> Arc<Metrics> {
        self.monitor.clone()
    }

    pub fn availability(&self) -> Arc<AvailabilityRegistry> {
        self.availability.clone()
    }

    pub fn availability_snapshot(&self) -> Vec<crate::models::Availability> {
        let Some(gateway) = self.state.gateway() else {
            return Vec::new();
        };
        let mut items = Vec::new();
        for model in gateway.catalog.list() {
            if gateway.catalog.is_free_model(&model) {
                items.push(self.availability.get(&model));
            }
        }
        items
    }

    pub fn restore_model(&self, model: &str) -> Result<()> {
        let Some(gateway) = self.state.gateway() else {
            return Err(anyhow!("gateway runtime is unavailable"));
        };
        if !gateway.catalog.is_free_model(model) {
            return Err(anyhow!("unknown free model"));
        }
        self.availability.restore(model, OffsetDateTime::now_utc())
    }

    pub fn set_manual_model(&self, model: &str, manual: bool) -> Result<()> {
        let Some(gateway) = self.state.gateway() else {
            return Err(anyhow!("gateway runtime is unavailable"));
        };
        if !gateway.catalog.is_free_model(model) {
            return Err(anyhow!("unknown free model"));
        }
        self.availability
            .set_manual(model, manual, OffsetDateTime::now_utc())
    }

    pub async fn check_free_models(&self) {
        let Some(gateway) = self.state.gateway() else {
            return;
        };
        if !self.cfg.read().models.active_probes {
            return;
        }
        for item in self.availability_snapshot() {
            if item.manual {
                continue;
            }
            if item
                .next_check
                .map(|next| OffsetDateTime::now_utc() < next)
                .unwrap_or(false)
            {
                continue;
            }
            let result = probe::probe_free_model(&gateway, &item.model).await;
            if !result.attempted {
                continue;
            }
            let _ = self.availability.record(
                &item.model,
                item.generation,
                result.success,
                &result.reason,
                &result.channel,
                OffsetDateTime::now_utc(),
                result.effort,
            );
        }
    }

    pub async fn refresh_pricing(&self) -> Result<()> {
        self.pricing.refresh().await
    }

    pub fn redact(&self, value: &str) -> String {
        let cfg = self.cfg.read();
        let redactor = config::secret_redactor();
        redactor.replace(&cfg);
        redactor.redact(value)
    }

    pub fn restart_status(&self) -> (EffectiveListeners, Vec<String>) {
        let cfg = self.cfg.read();
        let mut fields = Vec::new();
        if cfg.listen != self.effective.api {
            fields.push("listen".to_string());
        }
        if cfg.webui.listen != self.effective.webui {
            fields.push("webui.listen".to_string());
        }
        if cfg.webui.enabled != self.effective.webui_enabled {
            fields.push("webui.enabled".to_string());
        }
        (self.effective.clone(), fields)
    }

    pub async fn apply(&self, candidate: Config, persist: bool) -> Result<ApplyResult> {
        let _guard = self.apply_lock.lock().await;
        self.apply_locked(candidate, persist).await
    }

    async fn apply_locked(&self, candidate: Config, persist: bool) -> Result<ApplyResult> {
        let normalized = config::normalize(&self.path, candidate)?;
        let warp = build_warp_pool(&normalized, &self.path).await;
        let gateway = Self::build_gateway(
            &normalized,
            self.rotation.clone(),
            self.monitor.clone(),
            Some(self.availability.clone()),
            warp,
        )?;
        gateway.catalog.set_pricing_store(self.pricing.clone());
        gateway
            .catalog
            .set_availability_store(self.availability.clone());
        let cache_path = crate::models::cache::catalog_cache_path(&self.path);
        gateway.catalog.set_cache_path(&cache_path);
        let _ = gateway.catalog.load_cache(&cache_path);
        if persist {
            config::save_atomic(&self.path, &normalized)?;
        }
        self.rotation.configure(normalized.rotation.clone());
        if let Some(logging) = self.logging.get() {
            logging.apply(&normalized, &self.path);
        }
        *self.cfg.write() = normalized;
        *self.state.current.write() = Some(Arc::new(gateway));
        let (_, restart) = self.restart_status();
        Ok(ApplyResult {
            applied: true,
            restart_required: restart,
        })
    }

    pub async fn update<F>(&self, change: F) -> Result<ApplyResult>
    where
        F: FnOnce(&mut Config) -> Result<()>,
    {
        let _guard = self.apply_lock.lock().await;
        let mut candidate = self.cfg.read().clone();
        change(&mut candidate)?;
        self.apply_locked(candidate, true).await
    }

    pub async fn reload(&self) -> Result<ApplyResult> {
        let _guard = self.apply_lock.lock().await;
        let candidate = config::load(&self.path)?;
        self.apply_locked(candidate, false).await
    }

    pub fn shutdown(&self) {
        *self.state.current.write() = None;
    }

    pub async fn refresh_catalog(&self) {
        for plan in [crate::oauth::Plan::Go, crate::oauth::Plan::Zen] {
            let connected = {
                let cfg = self.cfg.read();
                match plan {
                    crate::oauth::Plan::Go => cfg.go_oauth.is_some(),
                    crate::oauth::Plan::Zen => cfg.zen_oauth.is_some(),
                }
            };
            if connected {
                let _ = self.resolve_oauth(plan).await;
            }
        }
        let cfg = self.cfg.read().clone();
        let Some(gateway) = self.state.gateway() else {
            return;
        };
        let mut zen = Vec::new();
        let mut go_models = Vec::new();
        for tier in [Tier::Zen, Tier::Go] {
            let (key, _) = upstream::select_key(&cfg, tier);
            if key.is_empty() {
                continue;
            }
            let base = match tier {
                Tier::Zen => &cfg.upstream.zen,
                Tier::Go => &cfg.upstream.go,
            };
            let Ok(request) = upstream::build_models_request(&gateway.client, base, &key) else {
                continue;
            };
            if let Ok(response) = request.send().await {
                if let Ok(body) = response.bytes().await {
                    if let Ok(models) = upstream::parse_models(&body) {
                        match tier {
                            Tier::Zen => zen = models,
                            Tier::Go => go_models = models,
                        }
                    }
                }
            }
        }
        if zen.is_empty() && cfg.anonymous {
            zen = fetch_anonymous_catalog(&gateway, &cfg).await;
        }
        let capabilities = fetch_catalog_capabilities(&gateway).await;
        let zen = (!zen.is_empty()).then_some(zen);
        let go_models = (!go_models.is_empty()).then_some(go_models);
        if zen.is_some() || go_models.is_some() {
            let (native, unsupported, metadata) = capabilities
                .map(|value| {
                    (
                        Some(value.protocols),
                        Some(value.unsupported),
                        Some(value.metadata),
                    )
                })
                .unwrap_or((None, None, None));
            gateway.catalog.replace_with_capabilities(
                zen,
                go_models,
                native,
                unsupported,
                metadata,
            );
            let _ = gateway.catalog.save_cache();
        }
        let available: HashMap<String, bool> = gateway
            .catalog
            .list()
            .into_iter()
            .map(|model| {
                let enabled = !self.availability.disabled(&model);
                (model, enabled)
            })
            .collect();
        self.rotation.sync(&available);
    }

    pub fn resources(&self) -> ResourceSnapshot {
        let cfg = self.cfg.read();
        let Some(gateway) = self.state.gateway() else {
            return ResourceSnapshot::default();
        };
        let mut keys = Vec::new();
        for (tier, values) in [("zen", &cfg.zen_keys), ("go", &cfg.go_keys)] {
            for (index, key) in values.iter().enumerate() {
                keys.push(KeyStatus {
                    id: config::key_display_id(key),
                    tier: tier.to_string(),
                    index,
                    proxy_index: -1,
                    bound: false,
                    failures: 0,
                    cooldown_until: None,
                });
            }
        }
        let mut proxies = Vec::new();
        for (index, transport) in gateway.transports.items.iter().enumerate() {
            let mut zen_keys = 0usize;
            let mut go_keys = 0usize;
            if cfg
                .zen_oauth
                .as_ref()
                .is_some_and(|connection| connection.proxy == transport.name)
            {
                zen_keys = 1;
            }
            if cfg
                .go_oauth
                .as_ref()
                .is_some_and(|connection| connection.proxy == transport.name)
            {
                go_keys = 1;
            }
            proxies.push(ProxyStatus {
                index,
                address: config::redact_url(&transport.name),
                healthy: transport.healthy(),
                checking: false,
                anonymous: cfg.anonymous && !transport.keys_only,
                zen_keys,
                go_keys,
            });
        }
        if proxies.is_empty() {
            proxies = cfg
                .runtime_proxies()
                .into_iter()
                .enumerate()
                .map(|(index, address)| ProxyStatus {
                    index,
                    address: config::redact_url(&address),
                    healthy: true,
                    checking: false,
                    anonymous: cfg.anonymous,
                    zen_keys: 0,
                    go_keys: 0,
                })
                .collect();
        }
        let models = gateway.catalog.snapshot();
        let metadata = gateway.catalog.metadata_snapshot();
        let warp = gateway.warp.as_ref().map(|pool| {
            let snapshot = pool.snapshot();
            WarpStatus {
                enabled: cfg.warp.enabled,
                stack: snapshot.stack,
                size: snapshot.size,
                active: snapshot.active,
                standby: snapshot.standby,
                cooling: snapshot.cooling,
                egress: snapshot.egress,
            }
        });
        ResourceSnapshot {
            models,
            keys,
            proxies,
            anonymous: cfg.anonymous,
            warp,
            metadata,
        }
    }

    pub fn debug_models(&self) -> (Vec<RouteDiagnostic>, crate::models::MetadataSnapshot) {
        let Some(gateway) = self.state.gateway() else {
            return (Vec::new(), crate::models::MetadataSnapshot::default());
        };
        let mut diagnostics = Vec::new();
        for model in gateway.catalog.list() {
            diagnostics.push(gateway.catalog.diagnostic(
                &model,
                None,
                !self.cfg.read().zen_keys.is_empty(),
                !self.cfg.read().go_keys.is_empty(),
                self.cfg.read().anonymous,
            ));
        }
        (diagnostics, gateway.catalog.metadata_snapshot())
    }

    pub fn debug_route(&self, model: &str, requested: Protocol) -> Option<RouteDiagnostic> {
        let gateway = self.state.gateway()?;
        let cfg = self.cfg.read();
        Some(gateway.catalog.diagnostic(
            model,
            Some(requested),
            !cfg.zen_keys.is_empty() || cfg.zen_oauth.is_some(),
            !cfg.go_keys.is_empty() || cfg.go_oauth.is_some(),
            cfg.anonymous,
        ))
    }

    pub fn debug_keys(&self) -> BTreeMap<String, Vec<DebugKeyView>> {
        let cfg = self.cfg.read();
        let mut result = BTreeMap::new();
        for (tier, keys) in [("zen", &cfg.zen_keys), ("go", &cfg.go_keys)] {
            let items = keys
                .iter()
                .map(|key| DebugKeyView {
                    id: config::fingerprint(key),
                    tier: tier.to_string(),
                    display: config::key_display_id(key),
                })
                .collect();
            result.insert(tier.to_string(), items);
        }
        result
    }

    pub fn debug_relays(&self) -> Vec<String> {
        self.cfg
            .read()
            .runtime_proxies()
            .into_iter()
            .map(|value| config::redact_url(&value))
            .collect()
    }

    pub fn rotation_snapshot(&self) -> crate::rotation::Snapshot {
        self.rotation.snapshot()
    }

    pub fn select_rotation(&self, id: &str, model: &str) -> Result<()> {
        self.rotation.manual(id, model)
    }
}

fn authorize(
    gateway: &Gateway,
    headers: &HeaderMap,
    protocol: Protocol,
) -> Result<String, Response> {
    let mut candidates = Vec::new();
    if let Some(value) = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
    {
        candidates.push(value.trim().to_string());
    }
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        if let Some(token) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        {
            candidates.push(token.trim().to_string());
        }
    }
    let mut matched = String::new();
    for key in &gateway.cfg.server_keys {
        if !gateway.cfg.server_key_enabled(key) {
            continue;
        }
        for candidate in &candidates {
            if candidate.len() == key.len()
                && bool::from(candidate.as_bytes().ct_eq(key.as_bytes()))
            {
                matched = key.clone();
            }
        }
    }
    if matched.is_empty() {
        return Err(errors::error_response(
            protocol,
            StatusCode::UNAUTHORIZED,
            "invalid local API key",
            "authentication_error",
            "",
        ));
    }
    Ok(config::fingerprint(&matched))
}

/// Holds the active-request guard while a response body is still being sent.
struct ActiveStreamBody<S> {
    inner: Pin<Box<S>>,
    request_guard: Option<ActiveRequestGuard>,
    stream_guard: Option<ActiveStreamGuard>,
}

impl<S: Stream> Stream for ActiveStreamBody<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.inner.as_mut().poll_next(cx);
        if matches!(next, Poll::Ready(None)) {
            self.request_guard = None;
            self.stream_guard = None;
        }
        next
    }
}

/// Tracks gateway concurrency from the moment a request arrives until its
/// response body finishes. SSE bodies additionally count as active streams.
async fn track_active(
    State(state): State<RuntimeState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(gateway) = state.gateway() else {
        return next.run(request).await;
    };
    let request_guard = gateway.monitor.track_request();
    let response = next.run(request).await;
    let is_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        })
        .unwrap_or(false);
    if !is_stream {
        drop(request_guard);
        return response;
    }
    let (parts, body) = response.into_parts();
    let stream_guard = gateway.monitor.track_stream();
    let tracked = ActiveStreamBody {
        inner: Box::pin(body.into_data_stream()),
        request_guard: Some(request_guard),
        stream_guard: Some(stream_guard),
    };
    Response::from_parts(parts, Body::from_stream(tracked))
}

async fn handle_health(State(state): State<RuntimeState>) -> Response {
    let Some(gateway) = state.gateway() else {
        return errors::json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"status": "starting", "ready": false, "version": crate::buildinfo::VERSION}),
            "",
        );
    };
    let (status, body) = health::health_payload(&gateway);
    errors::json_response(status, &body, "")
}

async fn handle_models(State(state): State<RuntimeState>, headers: HeaderMap) -> Response {
    let Some(gateway) = state.gateway() else {
        return errors::json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error": "runtime is not ready"}),
            "",
        );
    };
    if let Err(response) = authorize(&gateway, &headers, Protocol::Chat) {
        return response;
    }
    let body = health::models_payload(&gateway);
    errors::json_response(StatusCode::OK, &body, "")
}

async fn handle_chat(
    State(state): State<RuntimeState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference(state, headers, body, Protocol::Chat).await
}

async fn handle_responses(
    State(state): State<RuntimeState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference(state, headers, body, Protocol::Responses).await
}

async fn handle_anthropic(
    State(state): State<RuntimeState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference(state, headers, body, Protocol::Anthropic).await
}

async fn handle_systemone(
    State(state): State<RuntimeState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_inference(state, headers, body, Protocol::SystemOne).await
}

async fn handle_inference(
    state: RuntimeState,
    headers: HeaderMap,
    body: Bytes,
    external: Protocol,
) -> Response {
    let Some(gateway) = state.gateway() else {
        return errors::error_response(
            external,
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime is not ready",
            "upstream_error",
            "",
        );
    };
    let caller = match authorize(&gateway, &headers, external) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if body.len() > MAX_REQUEST_BODY {
        return errors::error_response(
            external,
            StatusCode::BAD_REQUEST,
            "request body is too large or unreadable",
            "invalid_request_error",
            "",
        );
    }
    let mut payload: JMap = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => {
            return errors::error_response(
                external,
                StatusCode::BAD_REQUEST,
                "request body must be a JSON object",
                "invalid_request_error",
                "",
            )
        }
    };
    let (environment, stripped_environment) = match client_environment::extract_client_environment(
        &mut payload,
        external,
        gateway.cfg.upstream.prompt_environment.as_ref(),
    ) {
        Ok(value) => value,
        Err(error) => {
            return errors::error_response(
                external,
                StatusCode::BAD_REQUEST,
                &error.to_string(),
                "invalid_request_error",
                "client_environment",
            )
        }
    };
    let public_model = crate::jsonutil::get_str(&payload, "model");
    if public_model.is_empty() {
        return errors::error_response(
            external,
            StatusCode::BAD_REQUEST,
            "model is required",
            "invalid_request_error",
            "model",
        );
    }
    let visited = BTreeSet::new();
    let mut alias = public_model.clone();
    let mut model = gateway.cfg.resolve_model(&public_model);
    let mut rotation_token = None;
    let group = gateway.rotation.group_id(&public_model);
    if !group.is_empty() {
        let Some(token) = gateway.rotation.select(&group, &visited) else {
            return errors::error_response(
                external,
                StatusCode::SERVICE_UNAVAILABLE,
                "no rotation model is currently available",
                "rotation_unavailable",
                "",
            );
        };
        model = token.model.clone();
        rotation_token = Some(token);
    }
    let started = Instant::now();
    let mut request_ids = crate::identity::derive_request_ids(&headers, &payload, "gateway");
    let response_request_id = request_ids.request.clone();
    let result = attempt_with_retries(
        &gateway,
        &mut payload,
        external,
        &model,
        &mut alias,
        &mut request_ids,
        &environment,
        stripped_environment,
        body.as_ref(),
    )
    .await;
    let success = result
        .as_ref()
        .map(|result| result.status.is_success())
        .unwrap_or(false);
    if let Some(token) = rotation_token.as_ref() {
        if !success {
            gateway.rotation.fail(
                token,
                Duration::from_secs(gateway.cfg.performance.failure_cooldown_seconds.max(1) as u64),
                "上游请求失败",
            );
        }
    }
    gateway.rotation.record(Attempt {
        request: request_ids.request.clone(),
        alias: alias.clone(),
        model: model.clone(),
        number: 1,
        outcome: if success {
            "success".into()
        } else {
            "error".into()
        },
        ..Default::default()
    });
    let duration = started.elapsed();
    let mut meta = RequestMeta {
        request: response_request_id.clone(),
        model: model.clone(),
        model_alias: alias.clone(),
        server_key_id: caller,
        ..Default::default()
    };
    match result {
        Ok(AttemptResult {
            response,
            status,
            target,
            usage,
            reported,
            outcome,
            ..
        }) => {
            meta.tier = target.tier.as_str().to_string();
            meta.protocol = target.protocol;
            meta.usage = usage;
            meta.usage_reported = reported;
            meta.outcome = outcome.clone();
            meta.channel = target.channel.clone();
            meta.anonymous = target.anonymous;
            meta.key_id = config::key_display_id(&target.key);
            let endpoint = external.path();
            gateway
                .monitor
                .record(endpoint, status.as_u16(), duration, &meta);
            gateway.monitor.record_attempt(UpstreamAttempt {
                time: OffsetDateTime::now_utc(),
                request_id: request_ids.request.clone(),
                model,
                tier: target.tier.as_str().to_string(),
                attempt: 1,
                key_id: config::key_display_id(&target.key),
                channel: target.channel,
                anonymous: target.anonymous,
                proxy_node: String::new(),
                status: status.as_u16() as i64,
                duration_ms: duration.as_millis() as i64,
                success: status.is_success(),
                outcome,
            });
            let mut response = response;
            if let Some(token) = rotation_token.as_ref() {
                if let Ok(value) = HeaderValue::from_str(&token.model) {
                    response.headers_mut().insert("x-resolved-model", value);
                }
            }
            response
        }
        Err(error) => {
            meta.outcome = "upstream_error".into();
            gateway
                .monitor
                .record(external.path(), 502, duration, &meta);
            errors::error_response(
                external,
                StatusCode::BAD_GATEWAY,
                &format!("all upstream attempts failed: {error}"),
                "upstream_error",
                &response_request_id,
            )
        }
    }
}

struct Egress {
    lease: Option<Arc<crate::warp::Lease>>,
    anonymous_node: Option<Arc<pool::AnonymousNode>>,
    proxy: Option<url::Url>,
    bun: bool,
    #[allow(dead_code)]
    label: String,
}

struct SentResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: ByteStream,
}

fn uses_bun_transport(catalog: &ModelCatalog, model: &str, target: &upstream::Target) -> bool {
    let lane = target.base_url.trim_end_matches('/').to_ascii_lowercase();
    catalog.is_free_model(model)
        && (upstream::is_v1_upstream(&target.base_url) || lane.ends_with("/inference"))
}

async fn acquire_egress(
    gateway: &Gateway,
    target: &upstream::Target,
    model: &str,
) -> Result<Egress> {
    let cfg = &gateway.cfg;
    let bun = uses_bun_transport(&gateway.catalog, model, target);
    let warp_eligible = gateway.warp.is_some()
        && gateway.catalog.is_free_model(model)
        && (target.anonymous || target.tier == Tier::Zen);
    if warp_eligible {
        match tokio::time::timeout(
            WARP_ACQUIRE_TIMEOUT,
            gateway.warp.as_ref().unwrap().acquire(),
        )
        .await
        {
            Ok(Ok(lease)) => {
                let lease = Arc::new(lease);
                let label = format!("warp:{}", lease.egress_key());
                let proxy = url::Url::parse(&lease.socks_url()).ok();
                return Ok(Egress {
                    lease: Some(lease),
                    anonymous_node: None,
                    proxy,
                    bun,
                    label,
                });
            }
            Ok(Err(error)) => {
                if !(target.anonymous && cfg.warp.proxy_fallback) {
                    return Err(error.context("acquire OpenCode WARP egress"));
                }
            }
            Err(_) => {
                if !(target.anonymous && cfg.warp.proxy_fallback) {
                    return Err(anyhow!("timed out acquiring an OpenCode WARP egress"));
                }
            }
        }
    }
    if target.anonymous {
        if !gateway.anonymous.allow_attempt() {
            return Err(anyhow!(
                "The anonymous free tier is paused after repeated upstream failures."
            ));
        }
        let mut cursor = gateway.anonymous.cursor_for(model);
        if let Some(node) = cursor.next() {
            let label = node.name().to_string();
            let proxy = if label.is_empty() {
                None
            } else {
                url::Url::parse(&label).ok()
            };
            return Ok(Egress {
                lease: None,
                anonymous_node: Some(node),
                proxy,
                bun,
                label,
            });
        }
    }
    Ok(Egress {
        lease: None,
        anonymous_node: None,
        proxy: None,
        bun,
        label: "direct".to_string(),
    })
}

async fn send_prepared(
    gateway: &Gateway,
    prepared: &upstream::PreparedHttpRequest,
    egress: &Egress,
) -> Result<SentResponse> {
    if egress.bun {
        let request = crate::httpx::Request {
            method: Method::POST,
            url: prepared.url.clone(),
            headers: prepared.headers.clone(),
            body: Some(Bytes::copy_from_slice(&prepared.body)),
        };
        let response = if let Some(node) = egress.anonymous_node.as_ref() {
            let transport = node
                .bun_transport()
                .ok_or_else(|| anyhow!("the anonymous exit has no Bun transport"))?;
            transport.execute(request).await?
        } else if let Some(lease) = egress.lease.as_ref() {
            gateway.warp_bun_transport(lease)?.execute(request).await?
        } else if let Some(proxy) = egress.proxy.as_ref() {
            gateway
                .proxy_bun_transport(proxy.as_str())?
                .execute(request)
                .await?
        } else {
            gateway.bun_direct.execute(request).await?
        };
        return Ok(SentResponse {
            status: response.status,
            headers: response.headers,
            body: Box::pin(response.body),
        });
    }
    let client = match egress.anonymous_node.as_ref() {
        Some(node) => node.client(),
        None => match egress.proxy.as_ref() {
            Some(proxy) => gateway.proxy_client(proxy.as_str())?,
            None => gateway.client.clone(),
        },
    };
    let response = client
        .post(prepared.url.clone())
        .headers(prepared.headers.clone())
        .body(prepared.body.clone())
        .send()
        .await?;
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = response.headers().clone();
    let body: ByteStream = Box::pin(
        response
            .bytes_stream()
            .map(|item| item.map_err(anyhow::Error::from)),
    );
    Ok(SentResponse {
        status,
        headers,
        body,
    })
}

async fn collect_stream(mut stream: ByteStream, limit: usize) -> Result<Bytes> {
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if output.len().saturating_add(chunk.len()) > limit {
            return Err(anyhow!("upstream response exceeds {} bytes", limit));
        }
        output.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(output))
}

fn guard_stream(source: ByteStream, egress: &Egress, gateway: &Gateway) -> ByteStream {
    if egress.lease.is_none() {
        return source;
    }
    Box::pin(first_event::LeaseGuardStream::new(
        source,
        gateway.warp.clone(),
        egress.lease.clone(),
    ))
}

fn encode_anonymous_body(payload: &JMap, protocol: Protocol, v1: bool) -> Result<Vec<u8>> {
    if v1 || protocol != Protocol::Chat {
        return Ok(serde_json::to_vec(payload)?);
    }
    const ORDER: [&str; 6] = [
        "model",
        "messages",
        "tools",
        "stream",
        "stream_options",
        "max_completion_tokens",
    ];
    let mut output = String::from("{");
    let mut written = HashSet::new();
    let mut first = true;
    let mut write = |key: &str, value: &Value, output: &mut String| -> Result<()> {
        if !first {
            output.push(',');
        }
        first = false;
        output.push_str(&serde_json::to_string(key)?);
        output.push(':');
        output.push_str(&serde_json::to_string(value)?);
        Ok(())
    };
    for key in ORDER {
        if let Some(value) = payload.get(key) {
            write(key, value, &mut output)?;
            written.insert(key);
        }
    }
    let mut rest: Vec<&String> = payload
        .keys()
        .filter(|key| !written.contains(key.as_str()))
        .collect();
    rest.sort();
    for key in rest {
        write(key, &payload[key], &mut output)?;
    }
    output.push('}');
    Ok(output.into_bytes())
}

#[allow(clippy::ptr_arg, clippy::too_many_arguments)]
async fn attempt_with_retries(
    gateway: &Arc<Gateway>,
    payload: &mut JMap,
    external: Protocol,
    model: &str,
    alias: &mut String,
    ids: &mut RequestIDs,
    environment: &PromptEnvironmentConfig,
    stripped_environment: bool,
    original_body: &[u8],
) -> Result<AttemptResult> {
    let limit = gateway.cfg.retry.max_attempts.max(1);
    let mut last_result: Option<AttemptResult> = None;
    let mut last_error: Option<anyhow::Error> = None;
    let mut tried_egresses = HashSet::new();
    for number in 1..=limit {
        match attempt(
            gateway,
            payload,
            external,
            model,
            alias,
            ids,
            environment,
            stripped_environment,
            original_body,
        )
        .await
        {
            Ok(result) => {
                let retryable = result.retryable;
                if let Some(key) = result.egress_key.as_ref() {
                    if !key.is_empty() {
                        tried_egresses.insert(key.clone());
                    }
                }
                let exhausted = retryable
                    && result.egress_key.is_some()
                    && matches!(result.status.as_u16(), 403 | 429)
                    && gateway
                        .warp
                        .as_ref()
                        .is_some_and(|pool| !pool.has_untried_active(&tried_egresses));
                if exhausted {
                    tracing::warn!(
                        "all active WARP exits returned HTTP {}; stopping retries",
                        result.status.as_u16()
                    );
                    return Ok(result);
                }
                if retryable && number < limit {
                    last_error = Some(anyhow!("upstream returned HTTP {}", result.status.as_u16()));
                    last_result = Some(result);
                    tokio::time::sleep(Duration::from_millis(75 * number as u64)).await;
                    continue;
                }
                return Ok(result);
            }
            Err(error) => {
                last_error = Some(error);
                if number < limit {
                    tokio::time::sleep(Duration::from_millis(75 * number as u64)).await;
                }
            }
        }
    }
    if let Some(result) = last_result {
        return Ok(result);
    }
    Err(last_error.unwrap_or_else(|| anyhow!("all upstream attempts failed")))
}

struct AttemptResult {
    response: Response,
    status: StatusCode,
    target: upstream::Target,
    usage: Usage,
    reported: bool,
    outcome: String,
    retryable: bool,
    egress_key: Option<String>,
}

#[allow(clippy::ptr_arg, clippy::too_many_arguments)]
async fn attempt(
    gateway: &Arc<Gateway>,
    payload: &mut JMap,
    external: Protocol,
    model: &str,
    alias: &mut String,
    ids: &mut RequestIDs,
    environment: &PromptEnvironmentConfig,
    stripped_environment: bool,
    original_body: &[u8],
) -> Result<AttemptResult> {
    let cfg = &gateway.cfg;
    let mut target = resolve_target(gateway, model, external)?;
    target.public_model = alias.clone();
    let is_system_one = target.protocol == Protocol::SystemOne;
    if is_system_one && external != Protocol::SystemOne {
        let has_questions = payload
            .get("questions")
            .and_then(Value::as_object)
            .map(|questions| !questions.is_empty())
            .unwrap_or(false);
        let has_state = payload
            .get("state")
            .map(|state| !state.is_null())
            .unwrap_or(false);
        if !has_questions || !has_state {
            let response = errors::error_response(
                external,
                StatusCode::BAD_REQUEST,
                "this model uses System One decisions, not chat; send state and typed questions to /v1/systemone",
                "invalid_request_error",
                "model",
            );
            return Ok(AttemptResult {
                response,
                status: StatusCode::BAD_REQUEST,
                target,
                usage: Usage::default(),
                reported: false,
                outcome: "invalid_request".into(),
                retryable: false,
                egress_key: None,
            });
        }
    } else if external == Protocol::SystemOne && !is_system_one {
        let response = errors::error_response(
            external,
            StatusCode::BAD_REQUEST,
            "the model does not use the systemone protocol",
            "invalid_request_error",
            "model",
        );
        return Ok(AttemptResult {
            response,
            status: StatusCode::BAD_REQUEST,
            target,
            usage: Usage::default(),
            reported: false,
            outcome: "invalid_request".into(),
            retryable: false,
            egress_key: None,
        });
    }
    if !is_system_one {
        if let Some(effort) = cfg
            .reasoning
            .effort_by_model
            .get(model)
            .cloned()
            .or_else(|| {
                if cfg.reasoning.effort.is_empty() {
                    None
                } else {
                    Some(cfg.reasoning.effort.clone())
                }
            })
        {
            forced_effort(external, payload, &effort);
        }
    }
    payload.insert("model".into(), Value::String(target.model.clone()));
    let title_request = title::is_title_generation_request(payload);
    let stream = crate::jsonutil::get_bool(payload, "stream");
    let (namespaces, custom_names) = if external == Protocol::Responses {
        let payload_value = Value::Object(payload.clone());
        (
            client_tool_namespaces(&payload_value, external),
            custom_tool_names(&payload_value, external),
        )
    } else {
        (BTreeMap::new(), Vec::new())
    };
    let mut prepared = if is_system_one {
        payload.clone()
    } else {
        prepare_request(external, target.protocol, payload, &target.base_url)?
    };
    let free_tier = gateway.catalog.is_free_model(model) || target.anonymous;
    let mut renames = ToolRenames::new();
    let mut forced_stream = false;
    if !is_system_one && free_tier {
        let v1 = upstream::is_v1_upstream(&target.base_url);
        if let Some(shaped) = shape_free_tier_body(
            &mut prepared,
            target.protocol,
            v1,
            title_request,
            Some(environment),
        ) {
            renames = shaped;
        }
        forced_stream = !stream;
    }
    for (name, namespace) in &namespaces {
        renames.declare_namespace(name, namespace);
    }
    for name in &custom_names {
        renames.mark_custom(name);
    }
    let v1 = upstream::is_v1_upstream(&target.base_url);
    if !v1 {
        let _ = crate::httpx::refresh_v2_client_version().await;
    }
    let body = if is_system_one {
        if stripped_environment || target.model != target.public_model {
            serde_json::to_vec(&prepared)?
        } else {
            original_body.to_vec()
        }
    } else if free_tier && target.protocol == Protocol::Chat && !v1 {
        encode_anonymous_body(&prepared, target.protocol, v1)?
    } else {
        serde_json::to_vec(&prepared)?
    };
    let egress = acquire_egress(gateway, &target, model).await?;
    let prepared = upstream::prepare(&target, ids, &body)?;
    let sent = match send_prepared(gateway, &prepared, &egress).await {
        Ok(sent) => sent,
        Err(error) => {
            if let (Some(pool), Some(lease)) = (gateway.warp.as_ref(), egress.lease.as_ref()) {
                pool.fail(lease, "transport error");
            }
            if let Some(node) = egress.anonymous_node.as_ref() {
                gateway.anonymous.note_failure();
                gateway
                    .anonymous
                    .mark_failure(node, None, true, Duration::ZERO);
            }
            return Err(error);
        }
    };
    let SentResponse {
        status,
        headers: upstream_headers,
        body: raw_body,
    } = sent;
    let egress_key = egress.lease.as_ref().map(|lease| lease.egress_key());
    let mut upstream_body = guard_stream(raw_body, &egress, gateway);
    if !status.is_success() {
        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BODY {
            let Some(chunk) = upstream_body.next().await else {
                break;
            };
            let Ok(chunk) = chunk else {
                break;
            };
            let remaining = MAX_ERROR_BODY - body.len();
            let take = chunk.len().min(remaining);
            body.extend_from_slice(&chunk[..take]);
        }
        let retry_after = upstream_headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(crate::warp::registrar::parse_retry_after)
            .unwrap_or_default();
        if let (Some(pool), Some(lease)) = (gateway.warp.as_ref(), egress.lease.as_ref()) {
            pool.report_with_retry_after(lease, status.as_u16(), &body, retry_after);
        }
        if let Some(node) = egress.anonymous_node.as_ref() {
            let code = status.as_u16();
            if code == 401 || code == 403 || code == 429 || code >= 500 {
                gateway.anonymous.note_failure();
                gateway
                    .anonymous
                    .mark_failure(node, Some(code), false, retry_after);
            } else {
                gateway.anonymous.note_neutral();
            }
        }
        if title_request && status == StatusCode::TOO_MANY_REQUESTS {
            let generated = title::synthesize_title(payload);
            let stream = crate::jsonutil::get_bool(payload, "stream");
            let output = title::synthesize_title_response(&target.public_model, &generated, stream);
            gateway.observe(model, true, StatusCode::OK, "");
            let response = errors::copy_upstream_response(
                StatusCode::OK,
                &upstream_headers,
                output,
                &ids.request,
            );
            return Ok(AttemptResult {
                response,
                status: StatusCode::OK,
                target,
                usage: Usage::default(),
                reported: false,
                outcome: "title_fallback".into(),
                retryable: false,
                egress_key,
            });
        }
        let text = String::from_utf8_lossy(&body);
        gateway.observe(model, false, status, &text);
        let retryable = abuse::should_retry(status, &body);
        let outcome = if abuse::is_usage_limit_reached(status, &body) {
            "upstream_usage_limit"
        } else if abuse::is_network_abuse_block(status, &body) {
            "upstream_abuse_block"
        } else if abuse::is_deterministic_client_response(status, &body) {
            "upstream_client_error"
        } else {
            "upstream_status"
        };
        let response = errors::copy_error_response(
            external,
            status,
            &upstream_headers,
            &body,
            &ids.request,
            &|value: &str| gateway.redact(value),
        );
        return Ok(AttemptResult {
            response,
            status,
            target,
            usage: Usage::default(),
            reported: false,
            outcome: outcome.into(),
            retryable,
            egress_key,
        });
    }
    if let Some(node) = egress.anonymous_node.as_ref() {
        gateway.anonymous.note_success();
        gateway.anonymous.mark_success(node);
    }
    let upstream_content_type = upstream_headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let content_type = upstream_content_type.to_ascii_lowercase();
    let first_event_timeout =
        Duration::from_secs(cfg.performance.first_event_timeout_seconds.max(0) as u64);
    if !is_system_one
        && (stream || forced_stream)
        && content_type.contains("text/event-stream")
        && !first_event_timeout.is_zero()
    {
        match first_event::read_first_event(&mut upstream_body, first_event_timeout).await {
            Ok(preflight) => {
                let stream: ByteStream = Box::pin(preflight);
                upstream_body = stream;
            }
            Err(error) => {
                if let (Some(pool), Some(lease)) = (gateway.warp.as_ref(), egress.lease.as_ref()) {
                    pool.fail(lease, "first event timeout");
                }
                if let Some(node) = egress.anonymous_node.as_ref() {
                    gateway.anonymous.note_failure();
                    gateway
                        .anonymous
                        .mark_failure(node, None, true, Duration::ZERO);
                }
                return Err(error);
            }
        }
    }
    if is_system_one && content_type.starts_with("text/event-stream") {
        let mut response = Response::new(Body::from_stream(sse::forward_response_stream(
            upstream_body,
            target.model.clone(),
            target.public_model.clone(),
        )));
        *response.status_mut() = status;
        if let Ok(value) = HeaderValue::from_str(&upstream_content_type) {
            response.headers_mut().insert(header::CONTENT_TYPE, value);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        if let Ok(value) = HeaderValue::from_str(&ids.request) {
            if !ids.request.is_empty() {
                response.headers_mut().insert("x-request-id", value);
            }
        }
        gateway.observe(model, true, status, "");
        return Ok(AttemptResult {
            response,
            status,
            target,
            usage: Usage::default(),
            reported: false,
            outcome: "success".into(),
            retryable: false,
            egress_key,
        });
    }
    if stream && !is_system_one {
        let resumer: Option<Arc<dyn crate::protocol::stream_resume::StreamResumer>> =
            if cfg.retry.stream_resume_enabled
                && cfg.retry.stream_resume_max_attempts > 0
                && target.anonymous
                && target.tier == Tier::Zen
                && target.protocol == Protocol::Chat
                && external == Protocol::Chat
            {
                Some(Arc::new(continuation::GatewayStreamResumer::new(
                    gateway.clone(),
                    target.clone(),
                    ids.clone(),
                    model.to_string(),
                    body,
                    continuation::resolve_continuation_timeout(cfg.retry.stream_resume_timeout),
                )))
            } else {
                None
            };
        let mut response = Response::new(Body::from_stream(sse::transcode_response_stream(
            upstream_body,
            sse::StreamOptions {
                from: target.protocol,
                to: external,
                model: target.public_model.clone(),
                source_model: target.model.clone(),
                renames,
                resumer,
                max_resumes: cfg.retry.stream_resume_max_attempts.max(0) as usize,
            },
        )));
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        response
            .headers_mut()
            .insert("x-accel-buffering", HeaderValue::from_static("no"));
        if let Ok(value) = HeaderValue::from_str(&ids.request) {
            if !ids.request.is_empty() {
                response.headers_mut().insert("x-request-id", value);
            }
        }
        gateway.observe(model, true, status, "");
        return Ok(AttemptResult {
            response,
            status,
            target,
            usage: Usage::default(),
            reported: false,
            outcome: "success".into(),
            retryable: false,
            egress_key,
        });
    }
    let mut raw_bytes = Vec::new();
    let mut read_error: Option<&str> = None;
    while let Some(chunk) = upstream_body.next().await {
        match chunk {
            Ok(chunk) => {
                if raw_bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BODY {
                    read_error = Some("upstream response exceeds 64 MiB");
                    break;
                }
                raw_bytes.extend_from_slice(&chunk);
            }
            Err(_) => {
                read_error = Some("failed to read upstream response");
                break;
            }
        }
    }
    if let Some(message) = read_error {
        gateway.observe(model, false, StatusCode::BAD_GATEWAY, "");
        let response = errors::error_response(
            external,
            StatusCode::BAD_GATEWAY,
            message,
            "upstream_error",
            &ids.request,
        );
        return Ok(AttemptResult {
            response,
            status: StatusCode::BAD_GATEWAY,
            target,
            usage: Usage::default(),
            reported: false,
            outcome: "upstream_error".into(),
            retryable: false,
            egress_key,
        });
    }
    let raw = Bytes::from(raw_bytes);
    if is_system_one {
        let usage_info = response_usage(target.protocol, &raw);
        let reported = usage_info.is_some();
        let usage = usage_info.unwrap_or_default();
        let output = rename_response_model(&raw, &target.model, &target.public_model);
        let mut headers_out = HeaderMap::new();
        headers_out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        gateway.observe(model, true, status, "");
        let response = errors::copy_upstream_response(status, &headers_out, output, &ids.request);
        return Ok(AttemptResult {
            response,
            status,
            target,
            usage,
            reported,
            outcome: "success".into(),
            retryable: false,
            egress_key,
        });
    }
    let bytes = if forced_stream {
        match crate::protocol::stream::collapse_stream(&raw, target.protocol, &target.model) {
            Ok(collapsed) => Bytes::from(collapsed),
            Err(_) => {
                gateway.observe(model, false, StatusCode::BAD_GATEWAY, "");
                let response = errors::error_response(
                    external,
                    StatusCode::BAD_GATEWAY,
                    "unsupported upstream response",
                    "upstream_error",
                    &ids.request,
                );
                return Ok(AttemptResult {
                    response,
                    status: StatusCode::BAD_GATEWAY,
                    target,
                    usage: Usage::default(),
                    reported: false,
                    outcome: "upstream_error".into(),
                    retryable: false,
                    egress_key,
                });
            }
        }
    } else {
        raw
    };
    let renamed = rename_response_tool(&bytes, target.protocol, &renames);
    let usage_info = response_usage(target.protocol, &renamed);
    let reported = usage_info.is_some();
    let usage = usage_info.unwrap_or_default();
    let mut output = if target.protocol != external {
        match convert_response(target.protocol, external, &renamed, &renames) {
            Ok(output) => output,
            Err(_) => {
                gateway.observe(model, false, StatusCode::BAD_GATEWAY, "");
                let response = errors::error_response(
                    external,
                    StatusCode::BAD_GATEWAY,
                    "unsupported upstream response",
                    "upstream_error",
                    &ids.request,
                );
                return Ok(AttemptResult {
                    response,
                    status: StatusCode::BAD_GATEWAY,
                    target,
                    usage,
                    reported,
                    outcome: "upstream_error".into(),
                    retryable: false,
                    egress_key,
                });
            }
        }
    } else {
        renamed
    };
    output = rename_response_model(&output, &target.model, &target.public_model);
    let mut headers_out = HeaderMap::new();
    headers_out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    gateway.observe(model, true, status, "");
    let response = errors::copy_upstream_response(status, &headers_out, output, &ids.request);
    Ok(AttemptResult {
        response,
        status,
        target,
        usage,
        reported,
        outcome: "success".into(),
        retryable: false,
        egress_key,
    })
}

fn shape_free_tier_body(
    payload: &mut JMap,
    protocol: Protocol,
    v1: bool,
    title_request: bool,
    environment: Option<&crate::config::PromptEnvironmentConfig>,
) -> Option<ToolRenames> {
    if protocol == Protocol::SystemOne {
        return None;
    }
    payload.insert("stream".into(), Value::Bool(true));
    if protocol == Protocol::Chat {
        let mut options = payload
            .get("stream_options")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        options.insert("include_usage".into(), Value::Bool(true));
        payload.insert("stream_options".into(), Value::Object(options));
    }
    opencode_prompt::inject_official_prompt(payload, protocol, v1, environment);
    let mut renames = None;
    if !title_request {
        let platform = environment.map(|env| env.platform.as_str()).unwrap_or("");
        renames = toolshape::shape_payload_in_place(payload, protocol, v1, platform);
    }
    if !v1
        && protocol == Protocol::Chat
        && !payload.contains_key("max_completion_tokens")
        && !payload.contains_key("max_tokens")
    {
        payload.insert("max_completion_tokens".into(), Value::from(32000));
    }
    renames
}

fn resolve_target(gateway: &Gateway, model: &str, external: Protocol) -> Result<upstream::Target> {
    let cfg = &gateway.cfg;
    if let Some((tier, protocol, base_url, oauth_model_id)) = upstream::oauth_route(cfg, model) {
        let (key, channel) = upstream::select_key(cfg, tier);
        return Ok(upstream::Target {
            model: oauth_model_id.clone(),
            public_model: model.to_string(),
            protocol,
            tier,
            base_url,
            key,
            anonymous: false,
            channel,
            oauth_model_id,
        });
    }
    let has_zen = !cfg.zen_keys.is_empty() || cfg.zen_oauth.is_some();
    let has_go = !cfg.go_keys.is_empty() || cfg.go_oauth.is_some();
    if let Ok(route) = gateway.catalog.route(model, has_zen, has_go, cfg.anonymous) {
        let mut target =
            upstream::target_for(cfg, model, route.protocol, route.tier, route.anonymous);
        target.public_model = model.to_string();
        return Ok(target);
    }
    let protocol = cfg
        .models
        .protocols
        .get(model)
        .and_then(|value| Protocol::from_str(value))
        .unwrap_or(external);
    let tier = if has_go {
        Tier::Go
    } else if has_zen || cfg.anonymous {
        Tier::Zen
    } else {
        return Err(anyhow!("no upstream key is configured for model {model:?}"));
    };
    let anonymous = !has_go && !has_zen && cfg.anonymous;
    let mut target = upstream::target_for(cfg, model, protocol, tier, anonymous);
    target.public_model = model.to_string();
    Ok(target)
}

fn catalog_transport(proxy: Option<&str>) -> Option<crate::httpx::Transport> {
    let mut options = crate::httpx::TransportOptions {
        response_header_timeout: Duration::from_secs(15),
        ..Default::default()
    };
    if let Some(proxy) = proxy {
        options.proxy = Some(url::Url::parse(proxy).ok()?);
    }
    crate::httpx::Transport::new(options).ok()
}

const CATALOG_DIRECT_TIMEOUT: Duration = Duration::from_secs(20);
const CATALOG_WARP_TIMEOUT: Duration = Duration::from_secs(20);
const CATALOG_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

async fn fetch_anonymous_catalog(gateway: &Gateway, cfg: &Config) -> Vec<String> {
    if let Some(transport) = catalog_transport(None) {
        match tokio::time::timeout(
            CATALOG_DIRECT_TIMEOUT,
            crate::models::discovery::fetch_models(&transport, &cfg.upstream.anonymous, "public"),
        )
        .await
        {
            Ok((models, _, Ok(()))) => return models,
            Ok((_, status, Err(error))) => {
                tracing::warn!(
                    "anonymous catalog refresh via direct egress failed (status {status}): {error}"
                );
            }
            Err(_) => tracing::warn!("anonymous catalog refresh via direct egress timed out"),
        }
    }
    let Some(pool) = gateway.warp.as_ref() else {
        return Vec::new();
    };
    let limit = cfg.retry.max_attempts.clamp(1, 4);
    let mut tried = HashSet::new();
    for _ in 0..limit {
        let lease = match tokio::time::timeout(CATALOG_ACQUIRE_TIMEOUT, pool.acquire()).await {
            Ok(Ok(lease)) => lease,
            Ok(Err(error)) => {
                tracing::warn!("anonymous catalog refresh could not acquire WARP egress: {error}");
                break;
            }
            Err(_) => {
                tracing::warn!("anonymous catalog refresh waited too long for a WARP egress");
                break;
            }
        };
        let key = lease.egress_key();
        if !key.is_empty() && !tried.insert(key) {
            if !pool.has_untried_active(&tried) {
                break;
            }
            continue;
        }
        let Some(transport) = catalog_transport(Some(&lease.socks_url())) else {
            continue;
        };
        match tokio::time::timeout(
            CATALOG_WARP_TIMEOUT,
            crate::models::discovery::fetch_models(&transport, &cfg.upstream.anonymous, "public"),
        )
        .await
        {
            Ok((models, _, Ok(()))) => return models,
            Ok((_, status, Err(error))) => {
                if status == 403 || status == 429 {
                    pool.report(&lease, status, &[]);
                }
                tracing::warn!(
                    "anonymous catalog refresh via WARP egress {lease} failed (status {status}): {error}"
                );
            }
            Err(_) => {
                tracing::warn!("anonymous catalog refresh via WARP egress {lease} timed out");
                pool.fail(&lease, "catalog request timed out");
            }
        }
        if !pool.has_untried_active(&tried) {
            break;
        }
    }
    Vec::new()
}

async fn fetch_catalog_capabilities(gateway: &Gateway) -> Option<crate::models::Capabilities> {
    if let Some(transport) = catalog_transport(None) {
        if let Ok(Ok(capabilities)) = tokio::time::timeout(
            CATALOG_DIRECT_TIMEOUT,
            crate::models::discovery::fetch_capabilities(
                &transport,
                crate::models::discovery::CAPABILITIES_URL,
            ),
        )
        .await
        {
            return Some(capabilities);
        }
    }
    let pool = gateway.warp.as_ref()?;
    let limit = gateway.cfg.retry.max_attempts.clamp(1, 3);
    let mut tried = HashSet::new();
    for _ in 0..limit {
        let lease = match tokio::time::timeout(CATALOG_ACQUIRE_TIMEOUT, pool.acquire()).await {
            Ok(Ok(lease)) => lease,
            Ok(Err(_)) | Err(_) => break,
        };
        let key = lease.egress_key();
        if !key.is_empty() && !tried.insert(key) {
            if !pool.has_untried_active(&tried) {
                break;
            }
            continue;
        }
        let Some(transport) = catalog_transport(Some(&lease.socks_url())) else {
            continue;
        };
        match tokio::time::timeout(
            CATALOG_WARP_TIMEOUT,
            crate::models::discovery::fetch_capabilities(
                &transport,
                crate::models::discovery::CAPABILITIES_URL,
            ),
        )
        .await
        {
            Ok(Ok(capabilities)) => return Some(capabilities),
            Ok(Err(error)) => {
                tracing::warn!(
                    "capability catalog refresh via WARP egress {lease} failed: {error}"
                );
            }
            Err(_) => {
                tracing::warn!("capability catalog refresh via WARP egress {lease} timed out");
                pool.fail(&lease, "capability catalog request timed out");
            }
        }
        if !pool.has_untried_active(&tried) {
            break;
        }
    }
    None
}
