//! Request metrics, structured log fan-out and rotating log files.

use crate::config::Redactor;
use crate::protocol::{Protocol, Usage};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use tokio::sync::broadcast;

pub const PLAYGROUND_SERVER_KEY: &str = "playground";
const RECENT_LIMIT: usize = 500;
const LOG_FILE_LIMIT: u64 = 10 << 20;

#[derive(Clone, Debug, Default)]
pub struct RequestMeta {
    pub model_alias: String,
    pub model: String,
    pub tier: String,
    pub protocol: Protocol,
    pub request: String,
    pub session: String,
    pub key_id: String,
    pub channel: String,
    pub anonymous: bool,
    pub proxy: String,
    pub attempts: i64,
    pub legs: Vec<String>,
    pub stop: String,
    pub tail: String,
    pub stream: bool,
    pub server_key_id: String,
    pub shaped: bool,
    pub tool_renames: usize,
    pub usage: Usage,
    pub usage_reported: bool,
    pub attempt_outcome: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

impl TokenCounts {
    pub fn add(&mut self, usage: Usage) {
        self.input_tokens += positive(usage.input);
        self.output_tokens += positive(usage.output);
        self.cached_tokens += positive(usage.cached);
        self.reasoning_tokens += positive(usage.reasoning);
        self.total_tokens += positive(usage.total);
    }
}

fn positive(value: i64) -> u64 {
    if value > 0 {
        value as u64
    } else {
        0
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ServerKeyUsage {
    pub requests: u64,
    #[serde(flatten)]
    pub tokens: TokenCounts,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsagePeriod {
    pub requests: u64,
    pub reported: u64,
    pub coverage: f64,
    pub tokens: TokenCounts,
    pub models: BTreeMap<String, TokenCounts>,
    pub tiers: BTreeMap<String, TokenCounts>,
    pub sessions: BTreeMap<String, TokenCounts>,
    pub server_keys: BTreeMap<String, ServerKeyUsage>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub lifetime: UsagePeriod,
    pub last_hour: UsagePeriod,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AttemptCounts {
    pub total: u64,
    pub success: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AttemptAggregate {
    #[serde(flatten)]
    pub counts: AttemptCounts,
    pub success_rate: f64,
    pub tiers: BTreeMap<String, AttemptCounts>,
    pub channels: BTreeMap<String, AttemptCounts>,
    pub keys: BTreeMap<String, AttemptCounts>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamAttempt {
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub request_id: String,
    pub model: String,
    pub tier: String,
    pub attempt: i64,
    pub key_id: String,
    pub channel: String,
    pub anonymous: bool,
    pub proxy_node: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub status: i64,
    pub duration_ms: i64,
    pub success: bool,
    pub outcome: String,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamRequest {
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_key_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tier: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key_id: String,
    pub channel: String,
    pub anonymous: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proxy_node: String,
    pub attempts: i64,
    pub status: i64,
    pub duration_ms: i64,
    pub success: bool,
    pub outcome: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpstreamSnapshot {
    pub lifetime: AttemptAggregate,
    pub last_hour: AttemptAggregate,
    pub requests: Vec<UpstreamRequest>,
    pub recent: Vec<UpstreamAttempt>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MetricSummary {
    pub requests: u64,
    pub success: u64,
    pub errors: u64,
    pub success_rate: f64,
    pub average_ms: f64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MetricSeries {
    pub total: u64,
    pub success: u64,
    pub errors: u64,
    pub average_ms: f64,
    pub endpoints: BTreeMap<String, u64>,
    pub statuses: BTreeMap<String, u64>,
    pub models: BTreeMap<String, u64>,
    pub tiers: BTreeMap<String, u64>,
    pub channels: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub uptime_seconds: i64,
    pub active: i64,
    pub active_streams: i64,
    pub lifetime: MetricSummary,
    pub last_hour: MetricSeries,
    pub usage: UsageSnapshot,
    pub upstream: UpstreamSnapshot,
}

#[derive(Default)]
struct MetricBucket {
    minute: i64,
    total: u64,
    success: u64,
    errors: u64,
    duration: u64,
    histogram: [u64; 11],
    endpoints: BTreeMap<String, u64>,
    statuses: BTreeMap<String, u64>,
    models: BTreeMap<String, u64>,
    tiers: BTreeMap<String, u64>,
    channels: BTreeMap<String, u64>,
}

struct MetricsInner {
    lifetime: MetricBucket,
    buckets: Vec<MetricBucket>,
    lifetime_usage: UsagePeriod,
    hour_usage: UsagePeriod,
    attempt_lifetime: AttemptAggregate,
    recent_requests: Vec<UpstreamRequest>,
    recent_attempts: Vec<UpstreamAttempt>,
}

pub struct Metrics {
    started: OffsetDateTime,
    active: AtomicI64,
    active_streams: AtomicI64,
    total: AtomicU64,
    success: AtomicU64,
    errors: AtomicU64,
    inner: Mutex<MetricsInner>,
}

pub fn monitor() -> Arc<Metrics> {
    Arc::new(Metrics::new())
}

impl Metrics {
    pub fn new() -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            started: now,
            active: AtomicI64::new(0),
            active_streams: AtomicI64::new(0),
            total: AtomicU64::new(0),
            success: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            inner: Mutex::new(MetricsInner {
                lifetime: MetricBucket::default(),
                buckets: (0..60).map(|_| MetricBucket::default()).collect(),
                lifetime_usage: UsagePeriod::default(),
                hour_usage: UsagePeriod::default(),
                attempt_lifetime: AttemptAggregate::default(),
                recent_requests: Vec::new(),
                recent_attempts: Vec::new(),
            }),
        }
    }

    pub fn begin_request(&self) {
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    pub fn end_request(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn begin_stream(&self) {
        self.active_streams.fetch_add(1, Ordering::Relaxed);
    }

    pub fn end_stream(&self) {
        self.active_streams.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn record(&self, endpoint: &str, status: u16, duration: Duration, meta: &RequestMeta) {
        let success =
            status < 400 && meta.outcome != "upstream_error" && meta.outcome != "stream_error";
        self.total.fetch_add(1, Ordering::Relaxed);
        if success {
            self.success.fetch_add(1, Ordering::Relaxed);
        } else {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        let now = OffsetDateTime::now_utc();
        let minute = now.unix_timestamp() / 60;
        let mut inner = self.inner.lock();
        let bucket_index = (minute.rem_euclid(60)) as usize;
        {
            let MetricsInner {
                lifetime, buckets, ..
            } = &mut *inner;
            let bucket = &mut buckets[bucket_index];
            if bucket.minute != minute {
                *bucket = MetricBucket::default();
                bucket.minute = minute;
            }
            record_bucket(lifetime, endpoint, status, duration, meta, success);
            record_bucket(bucket, endpoint, status, duration, meta, success);
        }
        if !meta.tier.is_empty() {
            let usage = &mut inner.lifetime_usage;
            usage.requests += 1;
            if meta.usage_reported {
                usage.reported += 1;
                usage.tokens.add(meta.usage);
                if !meta.model.is_empty() {
                    usage
                        .models
                        .entry(meta.model.clone())
                        .or_default()
                        .add(meta.usage);
                }
                if !meta.tier.is_empty() {
                    usage
                        .tiers
                        .entry(meta.tier.clone())
                        .or_default()
                        .add(meta.usage);
                }
                if !meta.session.is_empty() {
                    usage
                        .sessions
                        .entry(meta.session.clone())
                        .or_default()
                        .add(meta.usage);
                }
                let key = if meta.server_key_id.is_empty() {
                    "unknown".to_string()
                } else {
                    meta.server_key_id.clone()
                };
                let entry = usage.server_keys.entry(key).or_default();
                entry.requests += 1;
                entry.tokens.add(meta.usage);
            }
            if !meta.request.is_empty() && !meta.model.is_empty() {
                inner.recent_requests.push(UpstreamRequest {
                    time: now,
                    request_id: meta.request.clone(),
                    session: meta.session.clone(),
                    server_key_id: meta.server_key_id.clone(),
                    model: meta.model.clone(),
                    tier: meta.tier.clone(),
                    key_id: meta.key_id.clone(),
                    channel: meta.channel.clone(),
                    anonymous: meta.anonymous,
                    proxy_node: meta.proxy.clone(),
                    attempts: meta.attempts,
                    status: status as i64,
                    duration_ms: duration.as_millis() as i64,
                    success,
                    outcome: meta.outcome.clone(),
                });
                trim(&mut inner.recent_requests, 10000);
            }
        }
    }

    pub fn record_attempt(&self, attempt: UpstreamAttempt) {
        let mut inner = self.inner.lock();
        add_attempt(&mut inner.attempt_lifetime, &attempt);
        inner.recent_attempts.push(attempt);
        trim(&mut inner.recent_attempts, 20000);
    }

    pub fn snapshot(&self) -> MonitorSnapshot {
        let inner = self.inner.lock();
        let mut totals = MetricBucket::default();
        let mut hour = MetricSeries::default();
        for bucket in &inner.buckets {
            totals.total += bucket.total;
            totals.success += bucket.success;
            totals.errors += bucket.errors;
            totals.duration += bucket.duration;
            for index in 0..11 {
                totals.histogram[index] += bucket.histogram[index];
            }
            merge_counts(&mut hour.endpoints, &bucket.endpoints);
            merge_counts(&mut hour.statuses, &bucket.statuses);
            merge_counts(&mut hour.models, &bucket.models);
            merge_counts(&mut hour.tiers, &bucket.tiers);
            merge_counts(&mut hour.channels, &bucket.channels);
        }
        hour.total = totals.total;
        hour.success = totals.success;
        hour.errors = totals.errors;
        hour.average_ms = average(totals.duration, totals.total);
        hour.average_ms = average(totals.duration, totals.total);
        let lifetime_total = inner.lifetime.total;
        let lifetime_duration = inner.lifetime.duration;
        let mut usage_lifetime = inner.lifetime_usage.clone();
        finalize_usage(&mut usage_lifetime);
        let mut usage_hour = inner.hour_usage.clone();
        finalize_usage(&mut usage_hour);
        let mut attempt_lifetime = inner.attempt_lifetime.clone();
        finalize_attempts(&mut attempt_lifetime);
        let mut recent_requests = inner.recent_requests.clone();
        if recent_requests.len() > RECENT_LIMIT {
            recent_requests = recent_requests.split_off(recent_requests.len() - RECENT_LIMIT);
        }
        let mut recent_attempts = inner.recent_attempts.clone();
        if recent_attempts.len() > RECENT_LIMIT {
            recent_attempts = recent_attempts.split_off(recent_attempts.len() - RECENT_LIMIT);
        }
        MonitorSnapshot {
            uptime_seconds: (OffsetDateTime::now_utc() - self.started).whole_seconds(),
            active: self.active.load(Ordering::Relaxed),
            active_streams: self.active_streams.load(Ordering::Relaxed),
            lifetime: MetricSummary {
                requests: lifetime_total,
                success: inner.lifetime.success,
                errors: inner.lifetime.errors,
                success_rate: rate(inner.lifetime.success, lifetime_total),
                average_ms: average(lifetime_duration, lifetime_total),
                p50_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.50),
                p95_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.95),
                p99_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.99),
            },
            last_hour: hour,
            usage: UsageSnapshot {
                lifetime: usage_lifetime,
                last_hour: usage_hour,
            },
            upstream: UpstreamSnapshot {
                lifetime: attempt_lifetime,
                last_hour: inner.attempt_lifetime.clone(),
                requests: recent_requests,
                recent: recent_attempts,
            },
        }
    }

    pub fn server_key_usage(
        &self,
    ) -> (
        BTreeMap<String, ServerKeyUsage>,
        BTreeMap<String, ServerKeyUsage>,
    ) {
        let inner = self.inner.lock();
        (inner.lifetime_usage.server_keys.clone(), BTreeMap::new())
    }
}

fn record_bucket(
    target: &mut MetricBucket,
    endpoint: &str,
    status: u16,
    duration: Duration,
    meta: &RequestMeta,
    success: bool,
) {
    target.total += 1;
    if success {
        target.success += 1;
    } else {
        target.errors += 1;
    }
    let milliseconds = duration.as_millis() as u64;
    target.duration += milliseconds;
    let bounds = [50u64, 100, 250, 500, 1000, 2500, 5000, 10000, 30000, 60000];
    let index = bounds
        .iter()
        .position(|bound| milliseconds <= *bound)
        .unwrap_or(bounds.len());
    target.histogram[index] += 1;
    *target.endpoints.entry(endpoint.to_string()).or_default() += 1;
    *target.statuses.entry(status.to_string()).or_default() += 1;
    if !meta.model.is_empty() {
        *target.models.entry(meta.model.clone()).or_default() += 1;
    }
    if !meta.tier.is_empty() {
        *target.tiers.entry(meta.tier.clone()).or_default() += 1;
    }
    if !meta.channel.is_empty() {
        *target.channels.entry(meta.channel.clone()).or_default() += 1;
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

fn add_attempt(target: &mut AttemptAggregate, attempt: &UpstreamAttempt) {
    target.counts.total += 1;
    if attempt.success {
        target.counts.success += 1;
    } else {
        target.counts.failed += 1;
    }
    for (map, key) in [
        (&mut target.tiers, attempt.tier.clone()),
        (&mut target.channels, attempt.channel.clone()),
        (&mut target.keys, attempt.key_id.clone()),
    ] {
        let counts = map.entry(key).or_default();
        counts.total += 1;
        if attempt.success {
            counts.success += 1;
        } else {
            counts.failed += 1;
        }
    }
    target.success_rate = rate(target.counts.success, target.counts.total);
}

fn finalize_attempts(aggregate: &mut AttemptAggregate) {
    aggregate.success_rate = rate(aggregate.counts.success, aggregate.counts.total);
}

fn finalize_usage(usage: &mut UsagePeriod) {
    usage.coverage = if usage.requests == 0 {
        0.0
    } else {
        usage.reported as f64 / usage.requests as f64
    };
}

fn merge_counts(target: &mut BTreeMap<String, u64>, source: &BTreeMap<String, u64>) {
    for (key, value) in source {
        *target.entry(key.clone()).or_default() += value;
    }
}

fn trim<T>(items: &mut Vec<T>, limit: usize) {
    if items.len() > limit {
        let excess = items.len() - limit;
        items.drain(0..excess);
    }
}

fn average(total: u64, count: u64) -> f64 {
    if count == 0 {
        0.0
    } else {
        total as f64 / count as f64
    }
}

fn rate(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

fn percentile(histogram: &[u64; 11], total: u64, percentile: f64) -> u64 {
    if total == 0 {
        return 0;
    }
    let target = (total as f64 * percentile).ceil() as u64;
    let mut seen = 0u64;
    let bounds = [
        50u64,
        100,
        250,
        500,
        1000,
        2500,
        5000,
        10000,
        30000,
        60000,
        u64::MAX,
    ];
    for (index, count) in histogram.iter().enumerate() {
        seen += count;
        if seen >= target {
            return bounds[index.min(10)];
        }
    }
    u64::MAX
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEvent {
    pub seq: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub level: String,
    pub message: String,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

pub struct LogBroker {
    capacity: usize,
    next: AtomicU64,
    events: Mutex<Vec<LogEvent>>,
    sender: broadcast::Sender<LogEvent>,
}

pub fn log_hub(capacity: usize) -> Arc<LogBroker> {
    Arc::new(LogBroker::new(capacity))
}

impl LogBroker {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (sender, _) = broadcast::channel(capacity.min(8192));
        Self {
            capacity,
            next: AtomicU64::new(1),
            events: Mutex::new(Vec::new()),
            sender,
        }
    }

    pub fn resize(&self, capacity: usize) {
        let mut events = self.events.lock();
        let capacity = capacity.max(1);
        if events.len() > capacity {
            let excess = events.len() - capacity;
            events.drain(0..excess);
        }
    }

    pub fn publish(&self, mut event: LogEvent) {
        event.seq = self.next.fetch_add(1, Ordering::Relaxed);
        if event.time.unix_timestamp() == 0 {
            event.time = OffsetDateTime::now_utc();
        }
        {
            let mut events = self.events.lock();
            events.push(event.clone());
            if events.len() > self.capacity {
                let excess = events.len() - self.capacity;
                events.drain(0..excess);
            }
        }
        let _ = self.sender.send(event);
    }

    pub fn recent(&self, after: u64, limit: usize) -> (Vec<LogEvent>, bool) {
        let events = self.events.lock();
        let mut selected: Vec<LogEvent> = events
            .iter()
            .filter(|event| event.seq > after)
            .cloned()
            .collect();
        let truncated = selected.len() > limit && limit > 0;
        if truncated {
            selected = selected.split_off(selected.len() - limit);
        }
        (selected, truncated)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEvent> {
        self.sender.subscribe()
    }
}

pub struct LogFile {
    path: Mutex<Option<PathBuf>>,
    file: Mutex<Option<File>>,
    size: AtomicU64,
    error: Mutex<Option<String>>,
}

impl Default for LogFile {
    fn default() -> Self {
        Self::new()
    }
}

impl LogFile {
    pub fn new() -> Self {
        Self {
            path: Mutex::new(None),
            file: Mutex::new(None),
            size: AtomicU64::new(0),
            error: Mutex::new(None),
        }
    }

    pub fn apply(&self, path: &str) -> anyhow::Result<()> {
        let path = path.trim();
        if path.is_empty() {
            *self.path.lock() = None;
            *self.file.lock() = None;
            self.size.store(0, Ordering::Relaxed);
            return Ok(());
        }
        let (file, size) = open_log_file(Path::new(path))?;
        *self.path.lock() = Some(PathBuf::from(path));
        *self.file.lock() = Some(file);
        self.size.store(size, Ordering::Relaxed);
        Ok(())
    }

    pub fn path(&self) -> String {
        self.path
            .lock()
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    }

    pub fn close(&self) -> anyhow::Result<()> {
        *self.file.lock() = None;
        Ok(())
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().take()
    }

    pub fn write_line(&self, line: &str) {
        if self.size.load(Ordering::Relaxed) + line.len() as u64 > LOG_FILE_LIMIT {
            if let Some(path) = self.path.lock().clone() {
                if let Err(error) = rotate(&path) {
                    *self.error.lock() = Some(error.to_string());
                }
                match open_log_file(&path) {
                    Ok((opened, size)) => {
                        *self.file.lock() = Some(opened);
                        self.size.store(size, Ordering::Relaxed);
                    }
                    Err(error) => {
                        *self.error.lock() = Some(error.to_string());
                    }
                }
            }
        }
        let mut file = self.file.lock();
        let Some(handle) = file.as_mut() else {
            return;
        };
        let _ = writeln!(handle, "{line}");
        self.size
            .fetch_add(line.len() as u64 + 1, Ordering::Relaxed);
    }
}

fn open_log_file(path: &Path) -> anyhow::Result<(File, u64)> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    Ok((file, size))
}

fn rotate(path: &Path) -> anyhow::Result<()> {
    let backup = path.with_extension(format!(
        "{}.1",
        path.extension()
            .and_then(|value| value.to_str())
            .unwrap_or("log")
    ));
    if path.exists() {
        let _ = std::fs::rename(path, backup);
    }
    Ok(())
}

pub fn set_log_level(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "trace" => "trace",
        "debug" => "debug",
        "warn" | "warning" => "warn",
        "error" => "error",
        _ => "info",
    }
}

pub fn init_logging(level: &str, redactor: Arc<Redactor>) -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_new(set_log_level(level))
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = redactor;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .try_init()
        .ok();
    Ok(())
}

pub fn recover_message(error: &str) -> String {
    format!("panic recovered: {error}")
}

pub fn log_file_path(config_path: &str, logging: &crate::config::LoggingConfig) -> String {
    let _ = logging;
    let path = Path::new(config_path);
    path.with_file_name("opencode2api.log")
        .display()
        .to_string()
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl Default for UpstreamAttempt {
    fn default() -> Self {
        Self {
            time: OffsetDateTime::UNIX_EPOCH,
            request_id: String::new(),
            model: String::new(),
            tier: String::new(),
            attempt: 0,
            key_id: String::new(),
            channel: String::new(),
            anonymous: false,
            proxy_node: String::new(),
            status: 0,
            duration_ms: 0,
            success: false,
            outcome: String::new(),
        }
    }
}

impl Default for UpstreamRequest {
    fn default() -> Self {
        Self {
            time: OffsetDateTime::UNIX_EPOCH,
            request_id: String::new(),
            session: String::new(),
            server_key_id: String::new(),
            model: String::new(),
            tier: String::new(),
            key_id: String::new(),
            channel: String::new(),
            anonymous: false,
            proxy_node: String::new(),
            attempts: 0,
            status: 0,
            duration_ms: 0,
            success: false,
            outcome: String::new(),
        }
    }
}
