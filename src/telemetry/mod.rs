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
    attempt_lifetime: AttemptAggregate,
    attempt_buckets: Vec<AttemptBucket>,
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
                attempt_lifetime: AttemptAggregate::default(),
                attempt_buckets: (0..60).map(|_| AttemptBucket::default()).collect(),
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

    pub fn track_request(self: &Arc<Self>) -> ActiveRequestGuard {
        self.begin_request();
        ActiveRequestGuard(Arc::clone(self))
    }

    pub fn track_stream(self: &Arc<Self>) -> ActiveStreamGuard {
        self.begin_stream();
        ActiveStreamGuard(Arc::clone(self))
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
        let MetricsInner {
            lifetime,
            buckets,
            lifetime_usage,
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
            record_usage(lifetime_usage, meta);
            record_usage(&mut bucket.usage, meta);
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
                recent_requests.retain(|request| request.time >= now - time::Duration::hours(1));
                recent_requests.push(UpstreamRequest {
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
                trim(recent_requests, 10000);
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
        inner
            .recent_attempts
            .retain(|item| item.time >= attempt.time - time::Duration::hours(1));
        inner.recent_attempts.push(attempt);
        trim(&mut inner.recent_attempts, 20000);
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

fn record_usage(target: &mut UsagePeriod, meta: &RequestMeta) {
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
    if !meta.session.is_empty() {
        target
            .sessions
            .entry(meta.session.clone())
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
