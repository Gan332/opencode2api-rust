//! Request metrics, structured log fan-out and rotating log files.

use crate::config::{Config, LoggingConfig, Redactor};
use crate::protocol::{Protocol, Usage};
use anyhow::{anyhow, Context};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;
use tracing_subscriber::reload;

pub const PLAYGROUND_SERVER_KEY: &str = "playground";
const RECENT_LIMIT: usize = 500;
const RECENT_REQUEST_LIMIT: usize = 10_000;
const RECENT_ATTEMPT_LIMIT: usize = 20_000;
const MAX_LIFETIME_SESSIONS: usize = 500;
const LOG_FILE_LIMIT: u64 = 32 << 20;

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

    pub fn merge(&mut self, other: &TokenCounts) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_tokens += other.cached_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.total_tokens += other.total_tokens;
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

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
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
    pub total: u64,
    pub success: u64,
    pub errors: u64,
    pub success_rate: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub average_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub p50_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub p95_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub p99_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetricSeries {
    #[serde(with = "time::serde::rfc3339")]
    pub minute: OffsetDateTime,
    pub total: u64,
    pub success: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub usage_reported: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    pub uptime_seconds: i64,
    pub active_requests: i64,
    pub active_streams: i64,
    pub lifetime: MetricSummary,
    pub last_hour: MetricSummary,
    pub series: Vec<MetricSeries>,
    pub endpoints: BTreeMap<String, u64>,
    pub models: BTreeMap<String, u64>,
    pub tiers: BTreeMap<String, u64>,
    pub statuses: BTreeMap<String, u64>,
    pub usage: UsageSnapshot,
    pub upstream: UpstreamSnapshot,
}

impl Default for MetricSeries {
    fn default() -> Self {
        Self {
            minute: OffsetDateTime::UNIX_EPOCH,
            total: 0,
            success: 0,
            errors: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 0,
            usage_reported: 0,
        }
    }
}

impl Default for MonitorSnapshot {
    fn default() -> Self {
        Self {
            started_at: OffsetDateTime::UNIX_EPOCH,
            uptime_seconds: 0,
            active_requests: 0,
            active_streams: 0,
            lifetime: MetricSummary::default(),
            last_hour: MetricSummary::default(),
            series: Vec::new(),
            endpoints: BTreeMap::new(),
            models: BTreeMap::new(),
            tiers: BTreeMap::new(),
            statuses: BTreeMap::new(),
            usage: UsageSnapshot::default(),
            upstream: UpstreamSnapshot::default(),
        }
    }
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
    usage: UsagePeriod,
}

#[derive(Default)]
struct AttemptBucket {
    minute: i64,
    aggregate: AttemptAggregate,
}

struct MetricsInner {
    lifetime: MetricBucket,
    buckets: Vec<MetricBucket>,
    lifetime_usage: UsagePeriod,
    session_seen: HashMap<String, u64>,
    next_session_tick: u64,
    attempt_lifetime: AttemptAggregate,
    attempt_buckets: Vec<AttemptBucket>,
    recent_requests: VecDeque<UpstreamRequest>,
    recent_attempts: VecDeque<UpstreamAttempt>,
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

/// Keeps `active_requests` incremented until the tracked response is finished.
pub struct ActiveRequestGuard(Arc<Metrics>);

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.0.end_request();
    }
}

/// Keeps `active_streams` incremented until the tracked SSE body ends or is dropped.
pub struct ActiveStreamGuard(Arc<Metrics>);

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.end_stream();
    }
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
                session_seen: HashMap::new(),
                next_session_tick: 0,
                attempt_lifetime: AttemptAggregate::default(),
                attempt_buckets: (0..60).map(|_| AttemptBucket::default()).collect(),
                recent_requests: VecDeque::new(),
                recent_attempts: VecDeque::new(),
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

    pub fn track_request(self: &Arc<Self>) -> ActiveRequestGuard {
        self.begin_request();
        ActiveRequestGuard(Arc::clone(self))
    }

    pub fn track_stream(self: &Arc<Self>) -> ActiveStreamGuard {
        self.begin_stream();
        ActiveStreamGuard(Arc::clone(self))
    }

    pub fn record(&self, endpoint: &str, status: u16, duration: Duration, meta: &RequestMeta) {
        let endpoint = metric_endpoint(endpoint);
        let success = (200..400).contains(&status)
            && meta.outcome != "upstream_error"
            && meta.outcome != "stream_error";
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
        let MetricsInner {
            lifetime,
            buckets,
            lifetime_usage,
            session_seen,
            next_session_tick,
            recent_requests,
            ..
        } = &mut *inner;
        let bucket = &mut buckets[bucket_index];
        if bucket.minute != minute {
            *bucket = MetricBucket::default();
            bucket.minute = minute;
        }
        record_bucket(lifetime, endpoint, status, duration, meta, success);
        record_bucket(bucket, endpoint, status, duration, meta, success);
        if !meta.tier.is_empty() {
            record_lifetime_usage(lifetime_usage, meta, session_seen, next_session_tick);
            record_usage_bucket(&mut bucket.usage, meta);
            if !meta.request.is_empty() && !meta.model.is_empty() {
                let channel = if meta.channel.is_empty() {
                    "not_routed".to_string()
                } else {
                    meta.channel.clone()
                };
                let key_id = if meta.anonymous {
                    "anonymous".to_string()
                } else {
                    meta.key_id.clone()
                };
                let outcome = if meta.outcome.is_empty() {
                    request_outcome(status, &channel)
                } else {
                    meta.outcome.clone()
                };
                prune_front(recent_requests, now - time::Duration::hours(1), |item| {
                    item.time
                });
                recent_requests.push_back(UpstreamRequest {
                    time: now,
                    request_id: meta.request.clone(),
                    session: meta.session.clone(),
                    server_key_id: meta.server_key_id.clone(),
                    model: meta.model.clone(),
                    tier: meta.tier.clone(),
                    key_id,
                    channel,
                    anonymous: meta.anonymous,
                    proxy_node: meta.proxy.clone(),
                    attempts: meta.attempts,
                    status: status as i64,
                    duration_ms: duration.as_millis() as i64,
                    success,
                    outcome,
                });
                trim_deque(recent_requests, RECENT_REQUEST_LIMIT);
            }
        }
    }

    pub fn record_attempt(&self, attempt: UpstreamAttempt) {
        let mut inner = self.inner.lock();
        let minute = attempt.time.unix_timestamp() / 60;
        let index = minute.rem_euclid(60) as usize;
        add_attempt(&mut inner.attempt_lifetime, &attempt);
        let bucket = &mut inner.attempt_buckets[index];
        if bucket.minute != minute {
            *bucket = AttemptBucket::default();
            bucket.minute = minute;
        }
        add_attempt(&mut bucket.aggregate, &attempt);
        let cutoff = attempt.time - time::Duration::hours(1);
        prune_front(&mut inner.recent_attempts, cutoff, |item| item.time);
        inner.recent_attempts.push_back(attempt);
        trim_deque(&mut inner.recent_attempts, RECENT_ATTEMPT_LIMIT);
    }

    pub fn snapshot(&self) -> MonitorSnapshot {
        let now = OffsetDateTime::now_utc();
        let now_minute = now.unix_timestamp() / 60;
        let inner = self.inner.lock();
        let mut totals = MetricBucket::default();
        let mut endpoints = BTreeMap::new();
        let mut models = BTreeMap::new();
        let mut tiers = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        let mut series = Vec::with_capacity(60);
        let mut usage_hour = UsagePeriod::default();
        let mut upstream_hour = AttemptAggregate::default();
        for offset in (0..60).rev() {
            let minute = now_minute - offset;
            let bucket = &inner.buckets[minute.rem_euclid(60) as usize];
            let mut entry = MetricSeries {
                minute: OffsetDateTime::from_unix_timestamp(minute * 60)
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH),
                ..Default::default()
            };
            if bucket.minute == minute {
                entry.total = bucket.total;
                entry.success = bucket.success;
                entry.errors = bucket.errors;
                entry.input_tokens = bucket.usage.tokens.input_tokens;
                entry.output_tokens = bucket.usage.tokens.output_tokens;
                entry.cached_tokens = bucket.usage.tokens.cached_tokens;
                entry.reasoning_tokens = bucket.usage.tokens.reasoning_tokens;
                entry.total_tokens = bucket.usage.tokens.total_tokens;
                entry.usage_reported = bucket.usage.reported;
                totals.total += bucket.total;
                totals.success += bucket.success;
                totals.errors += bucket.errors;
                totals.duration += bucket.duration;
                for (total, count) in totals.histogram.iter_mut().zip(bucket.histogram.iter()) {
                    *total += count;
                }
                merge_counts(&mut endpoints, &bucket.endpoints);
                merge_counts(&mut models, &bucket.models);
                merge_counts(&mut tiers, &bucket.tiers);
                merge_counts(&mut statuses, &bucket.statuses);
                merge_usage_period(&mut usage_hour, &bucket.usage);
            }
            let attempt = &inner.attempt_buckets[minute.rem_euclid(60) as usize];
            if attempt.minute == minute {
                merge_attempt_aggregate(&mut upstream_hour, &attempt.aggregate);
            }
            series.push(entry);
        }
        let lifetime_total = inner.lifetime.total;
        let lifetime_duration = inner.lifetime.duration;
        let mut usage_lifetime = inner.lifetime_usage.clone();
        finalize_usage(&mut usage_lifetime);
        finalize_usage(&mut usage_hour);
        let mut attempt_lifetime = inner.attempt_lifetime.clone();
        finalize_attempts(&mut attempt_lifetime);
        finalize_attempts(&mut upstream_hour);
        let cutoff = now - time::Duration::hours(1);
        let mut recent_requests: Vec<UpstreamRequest> = inner
            .recent_requests
            .iter()
            .filter(|request| request.time >= cutoff)
            .cloned()
            .collect();
        if recent_requests.len() > RECENT_LIMIT {
            recent_requests = recent_requests.split_off(recent_requests.len() - RECENT_LIMIT);
        }
        let mut recent_attempts: Vec<UpstreamAttempt> = inner
            .recent_attempts
            .iter()
            .filter(|attempt| attempt.time >= cutoff)
            .cloned()
            .collect();
        if recent_attempts.len() > RECENT_LIMIT {
            recent_attempts = recent_attempts.split_off(recent_attempts.len() - RECENT_LIMIT);
        }
        let mut last_hour = MetricSummary {
            total: totals.total,
            success: totals.success,
            errors: totals.errors,
            success_rate: rate(totals.success, totals.total),
            average_ms: average(totals.duration, totals.total),
            ..Default::default()
        };
        if totals.total > 0 {
            last_hour.p50_ms = percentile(&totals.histogram, totals.total, 0.50);
            last_hour.p95_ms = percentile(&totals.histogram, totals.total, 0.95);
            last_hour.p99_ms = percentile(&totals.histogram, totals.total, 0.99);
        }
        MonitorSnapshot {
            started_at: self.started,
            uptime_seconds: (OffsetDateTime::now_utc() - self.started).whole_seconds(),
            active_requests: self.active.load(Ordering::Relaxed),
            active_streams: self.active_streams.load(Ordering::Relaxed),
            lifetime: MetricSummary {
                total: lifetime_total,
                success: inner.lifetime.success,
                errors: inner.lifetime.errors,
                success_rate: rate(inner.lifetime.success, lifetime_total),
                average_ms: average(lifetime_duration, lifetime_total),
                p50_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.50),
                p95_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.95),
                p99_ms: percentile(&inner.lifetime.histogram, lifetime_total, 0.99),
            },
            last_hour,
            series,
            endpoints,
            models,
            tiers,
            statuses,
            usage: UsageSnapshot {
                lifetime: usage_lifetime,
                last_hour: usage_hour,
            },
            upstream: UpstreamSnapshot {
                lifetime: attempt_lifetime,
                last_hour: upstream_hour,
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
        let now_minute = OffsetDateTime::now_utc().unix_timestamp() / 60;
        let mut window = BTreeMap::new();
        for offset in 0..60 {
            let minute = now_minute - offset;
            let bucket = &inner.buckets[minute.rem_euclid(60) as usize];
            if bucket.minute == minute {
                merge_server_keys(&mut window, &bucket.usage.server_keys);
            }
        }
        (inner.lifetime_usage.server_keys.clone(), window)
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

fn metric_endpoint(path: &str) -> &'static str {
    match path {
        "/healthz" => "/healthz",
        "/v1/models" => "/v1/models",
        "/v1/chat/completions" => "/v1/chat/completions",
        "/v1/responses" => "/v1/responses",
        "/v1/messages" => "/v1/messages",
        "/v1/systemone" => "/v1/systemone",
        _ => "other",
    }
}

fn record_usage_bucket(target: &mut UsagePeriod, meta: &RequestMeta) {
    record_usage_common(target, meta);
    if !meta.session.is_empty() {
        target
            .sessions
            .entry(meta.session.clone())
            .or_default()
            .add(meta.usage);
    }
}

fn record_lifetime_usage(
    target: &mut UsagePeriod,
    meta: &RequestMeta,
    session_seen: &mut HashMap<String, u64>,
    next_session_tick: &mut u64,
) {
    record_usage_common(target, meta);
    if meta.session.is_empty() {
        return;
    }
    let is_new = !target.sessions.contains_key(&meta.session);
    if is_new && target.sessions.len() >= MAX_LIFETIME_SESSIONS {
        let victim = session_seen
            .iter()
            .min_by_key(|(_, seen)| **seen)
            .map(|(session, _)| session.clone())
            .or_else(|| target.sessions.keys().next().cloned());
        if let Some(victim) = victim {
            target.sessions.remove(&victim);
            session_seen.remove(&victim);
        }
    }
    *next_session_tick = (*next_session_tick).wrapping_add(1);
    session_seen.insert(meta.session.clone(), *next_session_tick);
    target
        .sessions
        .entry(meta.session.clone())
        .or_default()
        .add(meta.usage);
}

fn record_usage_common(target: &mut UsagePeriod, meta: &RequestMeta) {
    target.requests += 1;
    if meta.usage_reported {
        target.reported += 1;
    }
    target.tokens.add(meta.usage);
    if !meta.model.is_empty() {
        target
            .models
            .entry(meta.model.clone())
            .or_default()
            .add(meta.usage);
    }
    if !meta.tier.is_empty() {
        target
            .tiers
            .entry(meta.tier.clone())
            .or_default()
            .add(meta.usage);
    }
    if !meta.server_key_id.is_empty() {
        let entry = target
            .server_keys
            .entry(meta.server_key_id.clone())
            .or_default();
        entry.requests += 1;
        entry.tokens.add(meta.usage);
    }
}

fn merge_usage_period(target: &mut UsagePeriod, source: &UsagePeriod) {
    target.requests += source.requests;
    target.reported += source.reported;
    target.tokens.merge(&source.tokens);
    merge_token_counts(&mut target.models, &source.models);
    merge_token_counts(&mut target.tiers, &source.tiers);
    merge_token_counts(&mut target.sessions, &source.sessions);
    merge_server_keys(&mut target.server_keys, &source.server_keys);
}

fn merge_token_counts(
    target: &mut BTreeMap<String, TokenCounts>,
    source: &BTreeMap<String, TokenCounts>,
) {
    for (key, value) in source {
        target.entry(key.clone()).or_default().merge(value);
    }
}

fn merge_server_keys(
    target: &mut BTreeMap<String, ServerKeyUsage>,
    source: &BTreeMap<String, ServerKeyUsage>,
) {
    for (key, value) in source {
        let entry = target.entry(key.clone()).or_default();
        entry.requests += value.requests;
        entry.tokens.merge(&value.tokens);
    }
}

fn merge_attempt_aggregate(target: &mut AttemptAggregate, source: &AttemptAggregate) {
    target.counts.total += source.counts.total;
    target.counts.success += source.counts.success;
    target.counts.failed += source.counts.failed;
    merge_attempt_counts(&mut target.tiers, &source.tiers);
    merge_attempt_counts(&mut target.channels, &source.channels);
    merge_attempt_counts(&mut target.keys, &source.keys);
    target.success_rate = rate(target.counts.success, target.counts.total);
}

fn merge_attempt_counts(
    target: &mut BTreeMap<String, AttemptCounts>,
    source: &BTreeMap<String, AttemptCounts>,
) {
    for (key, value) in source {
        let entry = target.entry(key.clone()).or_default();
        entry.total += value.total;
        entry.success += value.success;
        entry.failed += value.failed;
    }
}

fn request_outcome(status: u16, channel: &str) -> String {
    if channel.is_empty() || channel == "not_routed" {
        return "not_routed".into();
    }
    if (200..400).contains(&status) {
        return "success".into();
    }
    if (400..500).contains(&status) {
        return "client_error".into();
    }
    if status >= 500 {
        return "server_error".into();
    }
    "unknown".into()
}

fn merge_counts(target: &mut BTreeMap<String, u64>, source: &BTreeMap<String, u64>) {
    for (key, value) in source {
        *target.entry(key.clone()).or_default() += value;
    }
}

fn prune_front<T>(
    items: &mut VecDeque<T>,
    cutoff: OffsetDateTime,
    time: impl Fn(&T) -> OffsetDateTime,
) {
    while items.front().is_some_and(|item| time(item) < cutoff) {
        items.pop_front();
    }
}

fn trim_deque<T>(items: &mut VecDeque<T>, limit: usize) {
    while items.len() > limit {
        items.pop_front();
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
        50u64, 100, 250, 500, 1000, 2500, 5000, 10000, 30000, 60000, 60001,
    ];
    for (index, count) in histogram.iter().enumerate() {
        seen += count;
        if seen >= target {
            return bounds[index.min(10)];
        }
    }
    60001
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEvent {
    pub seq: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub level: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub component: String,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

pub struct LogBroker {
    capacity: AtomicUsize,
    next: AtomicU64,
    events: Mutex<VecDeque<LogEvent>>,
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
            capacity: AtomicUsize::new(capacity),
            next: AtomicU64::new(1),
            events: Mutex::new(VecDeque::new()),
            sender,
        }
    }

    pub fn resize(&self, capacity: usize) {
        let capacity = capacity.max(1);
        let mut events = self.events.lock();
        self.capacity.store(capacity, Ordering::Relaxed);
        while events.len() > capacity {
            events.pop_front();
        }
    }

    pub fn publish(&self, mut event: LogEvent) -> LogEvent {
        event.seq = self.next.fetch_add(1, Ordering::Relaxed);
        if event.time.unix_timestamp() == 0 {
            event.time = OffsetDateTime::now_utc();
        }
        {
            let mut events = self.events.lock();
            events.push_back(event.clone());
            let capacity = self.capacity.load(Ordering::Relaxed);
            while events.len() > capacity {
                events.pop_front();
            }
        }
        let _ = self.sender.send(event.clone());
        event
    }

    pub fn recent(&self, after: u64, limit: usize) -> (Vec<LogEvent>, bool) {
        let events = self.events.lock();
        let oldest = events.front().map(|event| event.seq).unwrap_or(0);
        let gap = after > 0 && oldest > 0 && after.saturating_add(1) < oldest;
        let capacity = events.len();
        let limit = if limit == 0 || limit > capacity {
            capacity
        } else {
            limit
        };
        let mut selected: Vec<LogEvent> = events
            .iter()
            .rev()
            .filter(|event| event.seq > after)
            .take(limit)
            .cloned()
            .collect();
        selected.reverse();
        (selected, gap)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEvent> {
        self.sender.subscribe()
    }
}

struct LogFileState {
    path: Option<PathBuf>,
    file: Option<File>,
    size: u64,
    pending: Option<String>,
    failed: bool,
}

pub struct LogFile {
    state: Mutex<LogFileState>,
}

impl Default for LogFile {
    fn default() -> Self {
        Self::new()
    }
}

impl LogFile {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LogFileState {
                path: None,
                file: None,
                size: 0,
                pending: None,
                failed: false,
            }),
        }
    }

    pub fn apply(&self, path: &str) -> anyhow::Result<()> {
        let path = path.trim();
        if path.is_empty() {
            let mut state = self.state.lock();
            state.path = None;
            state.file = None;
            state.size = 0;
            state.failed = false;
            return Ok(());
        }
        let target = clean_absolute_path(Path::new(path))?;
        let mut state = self.state.lock();
        if state.path.as_ref() == Some(&target) && state.file.is_some() {
            return Ok(());
        }
        let (file, size) = open_log_file(&target)?;
        state.path = Some(target);
        state.file = Some(file);
        state.size = size;
        state.failed = false;
        Ok(())
    }

    pub fn path(&self) -> String {
        self.state
            .lock()
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    }

    pub fn close(&self) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        state.path = None;
        state.file = None;
        state.size = 0;
        state.failed = false;
        Ok(())
    }

    pub fn take_error(&self) -> Option<String> {
        self.state.lock().pending.take()
    }

    pub fn write_line(&self, line: &str) {
        let mut state = self.state.lock();
        let Some(path) = state.path.clone() else {
            return;
        };
        if state.file.is_none() {
            match open_log_file(&path) {
                Ok((file, size)) => {
                    state.file = Some(file);
                    state.size = size;
                }
                Err(error) => {
                    record_file_error(&mut state, &error);
                    return;
                }
            }
        }
        let record_len = line.len() as u64 + 1;
        if state.size > 0
            && (state.size >= LOG_FILE_LIMIT || record_len > LOG_FILE_LIMIT - state.size)
        {
            if let Err(error) = rotate_locked(&mut state) {
                record_file_error(&mut state, &error);
                return;
            }
        }
        let Some(file) = state.file.as_mut() else {
            return;
        };
        let result = file
            .write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"));
        match result {
            Ok(()) => {
                state.size += record_len;
                state.failed = false;
            }
            Err(error) => record_file_error(&mut state, &anyhow!("write log file: {error}")),
        }
    }
}

fn record_file_error(state: &mut LogFileState, error: &anyhow::Error) {
    if !state.failed && state.pending.is_none() {
        state.pending = Some(error.to_string());
    }
    state.failed = true;
}

fn clean_absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = std::path::absolute(path).context("resolve log file path")?;
    let mut clean = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    Ok(clean)
}

fn ensure_parent_dir(parent: &Path) -> anyhow::Result<()> {
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = Some(parent);
    while let Some(directory) = cursor {
        if directory.as_os_str().is_empty() || directory.exists() {
            break;
        }
        missing.push(directory.to_path_buf());
        cursor = directory.parent();
    }
    std::fs::create_dir_all(parent).context("create log directory")?;
    #[cfg(unix)]
    for directory in missing {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("set permissions on {}", directory.display()))?;
    }
    Ok(())
}

fn same_file(current: &std::fs::Metadata, opened: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        current.dev() == opened.dev() && current.ino() == opened.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (current, opened);
        true
    }
}

fn open_log_file(path: &Path) -> anyhow::Result<(File, u64)> {
    if let Some(parent) = path.parent() {
        ensure_parent_dir(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(info) if !info.file_type().is_file() => {
            return Err(anyhow!("log file is not a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(anyhow!("inspect log file: {error}")),
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open log file {}", path.display()))?;
    let opened = file.metadata().context("inspect opened log file")?;
    if !opened.file_type().is_file() {
        return Err(anyhow!("opened log file is not a regular file"));
    }
    let current = std::fs::symlink_metadata(path).context("inspect log file")?;
    if !current.file_type().is_file() || !same_file(&current, &opened) {
        return Err(anyhow!("log file changed while opening"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("set log file permissions")?;
    }
    let size = opened.len();
    Ok((file, size))
}

fn rotation_backup(path: &Path) -> PathBuf {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".1");
    PathBuf::from(backup)
}

fn rotate_locked(state: &mut LogFileState) -> anyhow::Result<()> {
    let path = state
        .path
        .clone()
        .ok_or_else(|| anyhow!("log file path is not configured"))?;
    let current = std::fs::symlink_metadata(&path).context("inspect active log file")?;
    let opened = state
        .file
        .as_ref()
        .ok_or_else(|| anyhow!("log file is not open"))?
        .metadata()
        .context("inspect open log file")?;
    if !current.file_type().is_file()
        || !opened.file_type().is_file()
        || !same_file(&current, &opened)
    {
        return Err(anyhow!(
            "active log file was replaced or is not a regular file"
        ));
    }
    let backup = rotation_backup(&path);
    match std::fs::symlink_metadata(&backup) {
        Ok(info) if !info.file_type().is_file() => {
            return Err(anyhow!("log backup is not a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(anyhow!("inspect log backup: {error}")),
    }
    match std::fs::remove_file(&backup) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(anyhow!("remove previous log backup: {error}")),
    }
    state.file.take();
    std::fs::rename(&path, &backup).context("rotate log file")?;
    match open_log_file(&path) {
        Ok((file, size)) => {
            state.file = Some(file);
            state.size = size;
            state.failed = false;
            Ok(())
        }
        Err(error) => {
            state.size = 0;
            Err(anyhow!("reopen log file: {error}"))
        }
    }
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

fn level_filter(level: &str) -> LevelFilter {
    match set_log_level(level) {
        "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "warn" => LevelFilter::WARN,
        "error" => LevelFilter::ERROR,
        _ => LevelFilter::INFO,
    }
}

#[derive(Default)]
struct EventVisitor {
    message: Option<String>,
    component: Option<String>,
    fields: BTreeMap<String, String>,
}

impl EventVisitor {
    fn insert(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => self.message = Some(value),
            "component" => self.component = Some(value),
            name => {
                self.fields.insert(name.to_string(), value);
            }
        }
    }
}

impl Visit for EventVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.insert(field, value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.insert(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, value.to_string());
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.insert(field, String::from_utf8_lossy(value).into_owned());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.insert(field, format!("{value:?}"));
    }
}

fn sensitive_log_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|character| !matches!(character, '_' | '-' | '.'))
        .flat_map(char::to_lowercase)
        .collect();
    if matches!(normalized.as_str(), "token" | "bearer" | "jwt") {
        return true;
    }
    [
        "password",
        "authorization",
        "cookie",
        "secret",
        "credential",
        "apikey",
        "privatekey",
        "accesstoken",
        "refreshtoken",
        "authtoken",
        "sessiontoken",
        "idtoken",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
}

fn format_log_time(time: OffsetDateTime) -> String {
    use time::format_description::well_known::Rfc3339;
    time.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn serialize_log_record(event: &LogEvent) -> String {
    let mut output = serde_json::Map::new();
    for (key, value) in &event.fields {
        output.insert(key.clone(), serde_json::Value::String(value.clone()));
    }
    output.insert(
        "time".to_string(),
        serde_json::Value::String(format_log_time(event.time)),
    );
    output.insert(
        "level".to_string(),
        serde_json::Value::String(event.level.clone()),
    );
    output.insert(
        "message".to_string(),
        serde_json::Value::String(event.message.clone()),
    );
    if !event.component.is_empty() {
        output.insert(
            "component".to_string(),
            serde_json::Value::String(event.component.clone()),
        );
    }
    serde_json::Value::Object(output).to_string()
}

struct StructuredLayer {
    broker: Arc<LogBroker>,
    file: Arc<LogFile>,
    redactor: Arc<Redactor>,
    stdout: bool,
}

impl StructuredLayer {
    fn new(broker: Arc<LogBroker>, file: Arc<LogFile>, redactor: Arc<Redactor>) -> Self {
        Self {
            broker,
            file,
            redactor,
            stdout: true,
        }
    }

    fn emit_stdout(&self, line: &str) {
        if self.stdout {
            let mut output = std::io::stdout().lock();
            let _ = writeln!(output, "{line}");
        }
    }

    fn report_file_error(&self, error: &str) {
        let mut fields = BTreeMap::new();
        fields.insert("event".to_string(), "log_file_error".to_string());
        fields.insert("error".to_string(), self.redactor.redact(error));
        let event = LogEvent {
            seq: 0,
            time: OffsetDateTime::now_utc(),
            level: "warn".to_string(),
            message: "log file sink problem".to_string(),
            component: "logging".to_string(),
            fields,
        };
        self.emit_stdout(&serialize_log_record(&event));
        self.broker.publish(event);
    }
}

impl<S> Layer<S> for StructuredLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _context: LayerContext<'_, S>) {
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        let message = self
            .redactor
            .redact(visitor.message.as_deref().unwrap_or_default());
        let component = self
            .redactor
            .redact(visitor.component.as_deref().unwrap_or_default());
        let mut fields = BTreeMap::new();
        for (key, value) in visitor.fields {
            let redacted_key = self.redactor.redact(&key);
            let redacted_value = if sensitive_log_key(&key) {
                "***".to_string()
            } else {
                self.redactor.redact(&value)
            };
            fields.insert(redacted_key, redacted_value);
        }
        let record = LogEvent {
            seq: 0,
            time: OffsetDateTime::now_utc(),
            level: event.metadata().level().as_str().to_ascii_lowercase(),
            message,
            component,
            fields,
        };
        let line = serialize_log_record(&record);
        self.emit_stdout(&line);
        self.file.write_line(&line);
        self.broker.publish(record);
        if let Some(error) = self.file.take_error() {
            self.report_file_error(&error);
        }
    }
}

#[derive(Clone)]
pub struct LoggingHandle {
    filter: reload::Handle<LevelFilter, Registry>,
    broker: Arc<LogBroker>,
    file: Arc<LogFile>,
    redactor: Arc<Redactor>,
}

impl LoggingHandle {
    pub fn apply(&self, cfg: &Config, config_path: &str) {
        self.redactor.replace(cfg);
        let _ = self.filter.reload(level_filter(&cfg.logging.level));
        self.broker.resize(cfg.logging.ring_size.max(1) as usize);
        let path = cfg.log_file_path(config_path);
        if let Err(error) = self.file.apply(&path) {
            tracing::warn!(
                component = "logging",
                event = "log_file_open_failed",
                error = %error,
                "log file could not be opened; keeping previous sink"
            );
        }
    }

    pub fn broker(&self) -> Arc<LogBroker> {
        self.broker.clone()
    }

    pub fn file(&self) -> Arc<LogFile> {
        self.file.clone()
    }
}

pub fn init_logging_with(
    level: &str,
    redactor: Arc<Redactor>,
    broker: Arc<LogBroker>,
    file: Arc<LogFile>,
) -> anyhow::Result<LoggingHandle> {
    let (filter, filter_handle) = reload::Layer::<LevelFilter, Registry>::new(level_filter(level));
    let layer = StructuredLayer::new(broker.clone(), file.clone(), redactor.clone());
    let subscriber = tracing_subscriber::registry().with(filter).with(layer);
    let _ = tracing::subscriber::set_global_default(subscriber);
    Ok(LoggingHandle {
        filter: filter_handle,
        broker,
        file,
        redactor,
    })
}

pub fn init_logging(level: &str, redactor: Arc<Redactor>) -> anyhow::Result<()> {
    let broker = log_hub(2000);
    let file = Arc::new(LogFile::new());
    let _ = init_logging_with(level, redactor, broker, file)?;
    Ok(())
}

pub fn recover_message(error: &str) -> String {
    format!("panic recovered: {error}")
}

pub fn log_file_path(config_path: &str, logging: &LoggingConfig) -> String {
    if logging.file_path.is_empty() || Path::new(&logging.file_path).is_absolute() {
        return logging.file_path.clone();
    }
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&logging.file_path)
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
