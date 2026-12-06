//! Rotating WARP egress pool.

use super::endpoint::random_source;
use super::exit::Exit;
use super::registrar::{registration_pause, Registrar};
use super::{Options, Snapshot, Stack};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};

pub const DEFAULT_POOL_SIZE: usize = 2;
pub const EGRESS_COOLDOWN: Duration = Duration::from_secs(30 * 60);
const REFILL_RETRY_DELAY: Duration = Duration::from_secs(5);
const REFILL_FAILURE_THRESHOLD: i64 = 3;
const REFILL_BACKOFF_BASE: Duration = Duration::from_secs(60);
const REFILL_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
const CREATE_CONCURRENCY: usize = 2;
const SCALE_DOWN_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct DuplicateEgress(pub String);

impl std::fmt::Display for DuplicateEgress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "WARP egress is already active or cooling down: {}",
            self.0
        )
    }
}

impl std::error::Error for DuplicateEgress {}

#[derive(Default)]
struct Inner {
    active: Vec<Arc<Exit>>,
    inflight: i64,
    waiting: i64,
    next: usize,
    reserved: HashSet<String>,
    cooling: HashMap<String, Instant>,
    closed: bool,
    refilling: bool,
    scaling: bool,
    refill_failures: i64,
    refill_paused: Option<Instant>,
}

pub struct Pool {
    options: Options,
    stack: Stack,
    registrar: Registrar,
    inner: Mutex<Inner>,
    notify: Notify,
    create_slots: Arc<Semaphore>,
}

impl Pool {
    pub async fn new(options: Options) -> Result<Arc<Self>> {
        let stack = crate::warp::parse_stack(&options.stack)?;
        if !options.source_ipv6.is_empty() {
            let source = random_source(&options.source_ipv6)?;
            if !source.is_unspecified() && source.to_ipv4_mapped().is_some() {
                return Err(anyhow!("WARP outer source must be an IPv6 prefix"));
            }
        }
        if !options.state_file.is_empty() {
            super::endpoint::set_state_file(&options.state_file);
        }
        let size = options.pool_size.max(1);
        let preload = (size / 2).max(1);
        let pool = Arc::new(Self {
            options,
            stack,
            registrar: Registrar::new(),
            inner: Mutex::new(Inner::default()),
            notify: Notify::new(),
            create_slots: Arc::new(Semaphore::new(CREATE_CONCURRENCY)),
        });
        let mut first = pool.create_exit().await;
        while let Err(error) = &first {
            let Some(pause) = registration_pause(error) else {
                return Err(anyhow!("{error}"));
            };
            tracing::info!("OpenCode WARP first registration paused for {:?}", pause);
            tokio::time::sleep(pause).await;
            first = pool.create_exit().await;
        }
        let first = first?;
        tracing::info!(
            "OpenCode WARP/{} pool ready (max {} exits, preloading {})",
            first.stack.as_str(),
            size,
            preload
        );
        pool.inner.lock().active.push(first);
        pool.start_refill();
        Ok(pool)
    }

    pub fn stack(&self) -> Stack {
        self.stack
    }

    pub fn size(&self) -> usize {
        self.options.pool_size.max(1)
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    fn preload(&self) -> usize {
        (self.size() / 2).max(1)
    }

    fn desired_locked(&self, inner: &Inner) -> usize {
        let mut want = (inner.inflight + inner.waiting + 1) as usize;
        if want < self.preload() {
            want = self.preload();
        }
        if want < 2 {
            want = 2;
        }
        want.min(self.size())
    }

    fn needs_refill_locked(&self, inner: &Inner) -> bool {
        inner.active.len() < self.desired_locked(inner)
    }

    async fn create_exit(self: &Arc<Self>) -> Result<Arc<Exit>> {
        let _permit = self
            .create_slots
            .acquire()
            .await
            .map_err(|_| anyhow!("WARP pool is closed"))?;
        let mut last_error: Option<anyhow::Error> = None;
        for _ in 0..4 {
            if self.inner.lock().closed {
                return Err(anyhow!("WARP pool is closed"));
            }
            let registration = self.registrar.register().await?;
            let source = if self.options.source_ipv6.is_empty() {
                None
            } else {
                Some(random_source(&self.options.source_ipv6)?)
            };
            let candidate = Exit::create(registration, self.stack, source).await?;
            let key = candidate.egress_key();
            let now = Instant::now();
            let mut inner = self.inner.lock();
            inner.cooling.retain(|_, until| *until > now);
            let usable = !key.is_empty()
                && !inner.reserved.contains(&key)
                && inner
                    .cooling
                    .get(&key)
                    .map(|until| *until <= now)
                    .unwrap_or(true);
            if usable {
                inner.reserved.insert(key.clone());
                drop(inner);
                tracing::info!(
                    "OpenCode WARP/{} egress {} ready at {}",
                    candidate.stack.as_str(),
                    candidate.id,
                    candidate.egress
                );
                return Ok(candidate);
            }
            drop(inner);
            let error = anyhow::Error::new(DuplicateEgress(key.clone()));
            tracing::warn!("Discarding duplicate WARP exit {}: {error}", candidate.id);
            candidate.close();
            last_error = Some(error);
        }
        Err(last_error.unwrap_or_else(|| anyhow!("could not create WARP exit")))
    }

    pub async fn acquire(self: &Arc<Self>) -> Result<Lease> {
        loop {
            let mut acquired: Option<Arc<Exit>> = None;
            let notified;
            let need_refill;
            {
                let mut inner = self.inner.lock();
                if inner.closed {
                    return Err(anyhow!("WARP pool is closed"));
                }
                let len = inner.active.len();
                for _ in 0..len {
                    let index = inner.next % len;
                    inner.next = (inner.next + 1) % len;
                    let exit = inner.active[index].clone();
                    if exit.add_ref() {
                        inner.inflight += 1;
                        acquired = Some(exit);
                        break;
                    }
                }
                if acquired.is_some() {
                    notified = None;
                    need_refill = false;
                } else {
                    inner.waiting += 1;
                    notified = Some(self.notify.notified());
                    need_refill = inner.active.len() < self.desired_locked(&inner);
                }
            }
            if let Some(exit) = acquired {
                self.start_refill();
                return Ok(Lease::new(self.clone(), exit));
            }
            if need_refill {
                self.start_refill();
            }
            if let Some(notified) = notified {
                notified.await;
            }
            self.inner.lock().waiting -= 1;
        }
    }

    pub fn report(self: &Arc<Self>, lease: &Lease, status: u16, body: &[u8]) {
        self.report_with_retry_after(lease, status, body, Duration::ZERO);
    }

    pub fn report_with_retry_after(
        self: &Arc<Self>,
        lease: &Lease,
        status: u16,
        body: &[u8],
        retry_after: Duration,
    ) {
        let (rotate, reason) = lease.exit.observe(status, body);
        if !rotate {
            return;
        }
        let cooldown = retry_after.max(EGRESS_COOLDOWN);
        self.penalize_for(&lease.exit, &reason, cooldown);
    }

    pub fn has_untried_active(&self, tried: &HashSet<String>) -> bool {
        let inner = self.inner.lock();
        inner.active.iter().any(|exit| {
            if exit.is_penalized() {
                return false;
            }
            let key = exit.egress_key();
            key.is_empty() || !tried.contains(&key)
        })
    }

    pub fn fail(self: &Arc<Self>, lease: &Lease, reason: &str) {
        if reason.is_empty() {
            return;
        }
        self.penalize_for(&lease.exit, reason, EGRESS_COOLDOWN);
    }

    fn penalize_for(self: &Arc<Self>, bad: &Arc<Exit>, reason: &str, cooldown: Duration) {
        {
            let mut inner = self.inner.lock();
            if inner.closed {
                return;
            }
            let Some(index) = active_index(&inner.active, bad) else {
                return;
            };
            if !bad.mark_penalized() {
                return;
            }
            let key = bad.egress_key();
            if !key.is_empty() {
                inner.cooling.insert(key.clone(), Instant::now() + cooldown);
                inner.reserved.remove(&key);
            }
            inner.active.remove(index);
            if inner.next >= inner.active.len() {
                inner.next = 0;
            }
            self.notify.notify_waiters();
        }
        tracing::warn!("Rotating OpenCode WARP egress {} ({})", bad.id, reason);
        let pool = self.clone();
        let old = bad.clone();
        let reason = reason.to_string();
        tokio::spawn(async move {
            pool.replace(old, reason).await;
        });
    }

    async fn replace(self: &Arc<Self>, old: Arc<Exit>, reason: String) {
        let replacement = self.create_exit().await;
        let mut inner = self.inner.lock();
        if inner.closed {
            drop(inner);
            if let Ok(replacement) = replacement {
                self.release_reservation(&replacement);
                replacement.close();
            }
            old.retire();
            return;
        }
        let replacement = match replacement {
            Ok(replacement) => replacement,
            Err(error) => {
                let restored = inner.active.is_empty();
                if restored {
                    old.clear_penalty();
                    let key = old.egress_key();
                    if !key.is_empty() {
                        inner.reserved.insert(key.clone());
                        inner.cooling.remove(&key);
                    }
                    inner.active.push(old.clone());
                    self.notify.notify_waiters();
                }
                drop(inner);
                if !restored {
                    old.retire();
                }
                if let Some(pause) = registration_pause(&error) {
                    tracing::info!("OpenCode WARP replacement paused for {:?}", pause);
                } else {
                    tracing::error!("Cannot replace OpenCode WARP egress: {error}");
                }
                self.start_refill();
                return;
            }
        };
        if active_index(&inner.active, &old).is_some() {
            drop(inner);
            self.release_reservation(&replacement);
            replacement.close();
            old.retire();
            return;
        }
        let placed = if inner.active.len() < self.size() {
            inner.active.push(replacement.clone());
            true
        } else {
            false
        };
        self.notify.notify_waiters();
        drop(inner);
        if !placed {
            self.release_reservation(&replacement);
            replacement.close();
            old.retire();
            return;
        }
        tracing::info!(
            "OpenCode WARP egress {} replaced by {} at {} ({})",
            old.id,
            replacement.id,
            replacement.egress,
            reason
        );
        old.retire();
        self.start_refill();
    }

    fn start_refill(self: &Arc<Self>) {
        {
            let mut inner = self.inner.lock();
            if inner.closed
                || inner.refilling
                || inner
                    .refill_paused
                    .map(|paused| Instant::now() < paused)
                    .unwrap_or(false)
                || !self.needs_refill_locked(&inner)
            {
                return;
            }
            inner.refilling = true;
        }
        let pool = self.clone();
        tokio::spawn(async move {
            pool.refill().await;
        });
    }

    async fn refill(self: &Arc<Self>) {
        let (shortfall, workers) = {
            let inner = self.inner.lock();
            let shortfall = self
                .desired_locked(&inner)
                .saturating_sub(inner.active.len())
                .max(1);
            (shortfall, shortfall.min(CREATE_CONCURRENCY))
        };
        let _ = shortfall;
        let mut tasks = Vec::new();
        for _ in 0..workers {
            let pool = self.clone();
            tasks.push(tokio::spawn(async move { pool.create_exit().await }));
        }
        let results = futures_util::future::join_all(tasks).await;
        let mut failures = Vec::new();
        let mut succeeded = false;
        for result in results {
            match result {
                Ok(Ok(replacement)) => {
                    let mut inner = self.inner.lock();
                    let placed = !inner.closed && inner.active.len() < self.size();
                    if placed {
                        inner.active.push(replacement.clone());
                    }
                    self.notify.notify_waiters();
                    drop(inner);
                    succeeded = true;
                    if !placed {
                        self.release_reservation(&replacement);
                        replacement.close();
                    }
                }
                Ok(Err(error)) => failures.push(error),
                Err(error) => failures.push(anyhow!("{error}")),
            }
        }
        {
            let mut inner = self.inner.lock();
            inner.refilling = false;
            if succeeded {
                inner.refill_failures = 0;
                inner.refill_paused = None;
            }
        }
        if failures.is_empty() {
            self.start_refill();
            return;
        }
        let mut delay = REFILL_RETRY_DELAY;
        let mut pause = Duration::ZERO;
        let mut duplicates = 0i64;
        let mut other = 0i64;
        for error in &failures {
            if let Some(candidate) = registration_pause(error) {
                if candidate > pause {
                    pause = candidate;
                }
            }
            if error.downcast_ref::<DuplicateEgress>().is_some() {
                duplicates += 1;
            } else if registration_pause(error).is_none() {
                other += 1;
            }
        }
        if !pause.is_zero() {
            delay = pause
                .max(REFILL_RETRY_DELAY)
                .min(super::registrar::MAX_RATE_LIMIT_PAUSE);
            tracing::info!("OpenCode WARP registration paused for {delay:?}");
        } else if duplicates > 0 {
            let failures_so_far = {
                let mut inner = self.inner.lock();
                inner.refill_failures += duplicates;
                if failures.len() as i64 > duplicates {
                    inner.refill_failures = REFILL_FAILURE_THRESHOLD;
                }
                inner.refill_failures
            };
            if failures_so_far >= REFILL_FAILURE_THRESHOLD {
                let shift = (failures_so_far - REFILL_FAILURE_THRESHOLD).min(3) as u32;
                delay = REFILL_BACKOFF_BASE * (1u32 << shift);
                if delay > REFILL_BACKOFF_MAX {
                    delay = REFILL_BACKOFF_MAX;
                }
                tracing::info!(
                    "OpenCode WARP preload paused for {delay:?} after {failures_so_far} duplicate egresses"
                );
            }
        } else if other > 0 {
            tracing::warn!("Cannot pre-register OpenCode WARP egress: {}", failures[0]);
        }
        {
            let mut inner = self.inner.lock();
            let paused = Instant::now() + delay;
            if inner
                .refill_paused
                .map(|current| paused > current)
                .unwrap_or(true)
            {
                inner.refill_paused = Some(paused);
            }
        }
        let pool = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            pool.inner.lock().refill_paused = None;
            pool.start_refill();
        });
    }

    fn released(self: &Arc<Self>) {
        let (closed, want_refill, schedule_scale_down) = {
            let mut inner = self.inner.lock();
            if inner.inflight > 0 {
                inner.inflight -= 1;
            }
            let closed = inner.closed;
            let want_refill = !closed && self.needs_refill_locked(&inner);
            let schedule =
                !closed && !inner.scaling && inner.active.len() > self.desired_locked(&inner);
            if schedule {
                inner.scaling = true;
            }
            (closed, want_refill, schedule)
        };
        if closed {
            return;
        }
        if want_refill {
            self.start_refill();
        }
        if schedule_scale_down {
            let pool = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(SCALE_DOWN_DELAY).await;
                pool.scale_down();
            });
        }
    }

    fn scale_down(self: &Arc<Self>) {
        let dropped;
        {
            let mut inner = self.inner.lock();
            inner.scaling = false;
            if inner.closed {
                return;
            }
            let want = self.desired_locked(&inner);
            let mut surplus = inner.active.len().saturating_sub(want);
            let mut kept = Vec::with_capacity(inner.active.len());
            let mut dropped_list = Vec::new();
            for candidate in inner.active.drain(..) {
                if surplus > 0 && candidate.idle() {
                    dropped_list.push(candidate);
                    surplus -= 1;
                    continue;
                }
                kept.push(candidate);
            }
            inner.active = kept;
            if inner.next >= inner.active.len() {
                inner.next = 0;
            }
            dropped = dropped_list;
        }
        for drop in dropped {
            self.release_reservation(&drop);
            drop.retire();
            tracing::info!(
                "OpenCode WARP egress {} scaled down at {}",
                drop.id,
                drop.egress
            );
        }
    }

    fn release_reservation(&self, exit: &Arc<Exit>) {
        let key = exit.egress_key();
        if key.is_empty() {
            return;
        }
        self.inner.lock().reserved.remove(&key);
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock();
        let mut egress = Vec::new();
        let mut standby = 0usize;
        for active in &inner.active {
            if active.idle() {
                standby += 1;
            }
            egress.push(active.egress.to_string());
        }
        Snapshot {
            stack: self.stack.as_str().to_string(),
            size: self.size(),
            preload: self.preload(),
            active: inner.active.len(),
            standby,
            cooling: inner.cooling.len(),
            egress,
            closed: inner.closed,
        }
    }

    pub fn close(&self) {
        let active = {
            let mut inner = self.inner.lock();
            if inner.closed {
                return;
            }
            inner.closed = true;
            let active = std::mem::take(&mut inner.active);
            self.notify.notify_waiters();
            active
        };
        for item in active {
            self.release_reservation(&item);
            item.retire();
        }
    }
}

fn active_index(active: &[Arc<Exit>], target: &Arc<Exit>) -> Option<usize> {
    active
        .iter()
        .position(|candidate| Arc::ptr_eq(candidate, target))
}

pub struct Lease {
    pool: Arc<Pool>,
    exit: Arc<Exit>,
    released: AtomicBool,
}

impl Lease {
    fn new(pool: Arc<Pool>, exit: Arc<Exit>) -> Self {
        Self {
            pool,
            exit,
            released: AtomicBool::new(false),
        }
    }

    pub fn socks_url(&self) -> String {
        self.exit.socks_url()
    }

    pub fn socks_addr(&self) -> std::net::SocketAddr {
        self.exit.socks_addr()
    }

    pub fn egress_key(&self) -> String {
        self.exit.egress_key()
    }

    pub fn egress(&self) -> std::net::IpAddr {
        self.exit.egress
    }

    pub fn dial_network(&self) -> &'static str {
        self.exit.dial_network()
    }

    pub fn exit(&self) -> &Arc<Exit> {
        &self.exit
    }

    pub fn release(&self) {
        if self.released.swap(true, Ordering::Relaxed) {
            return;
        }
        self.exit.release();
        self.pool.released();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
    }
}

impl std::fmt::Display for Lease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.exit.id, self.exit.egress)
    }
}
