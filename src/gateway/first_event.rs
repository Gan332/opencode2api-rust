//! First-SSE-event preflight for streamed upstream attempts.
//!
//! A retry loop must not commit a client to a stream that never produces an
//! event. This module reads ahead until the first event carrying a `data` field
//! has been terminated by a blank line, keeping every byte read so the same
//! stream can be replayed to the caller.

use bytes::Bytes;
use futures_util::Stream;
use futures_util::StreamExt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

pub const MAX_PRELUDE_BYTES: usize = 1 << 20;

pub type ByteStream = Pin<Box<dyn Stream<Item = anyhow::Result<Bytes>> + Send>>;

pub struct FirstEventStream {
    prefix: Option<Bytes>,
    inner: ByteStream,
}

impl Stream for FirstEventStream {
    type Item = anyhow::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(prefix) = self.prefix.take() {
            if !prefix.is_empty() {
                return Poll::Ready(Some(Ok(prefix)));
            }
        }
        self.inner.as_mut().poll_next(context)
    }
}

#[derive(Debug)]
pub struct FirstEventTimeout;

impl std::fmt::Display for FirstEventTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("upstream first SSE event timed out")
    }
}

impl std::error::Error for FirstEventTimeout {}

pub fn is_timeout(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<FirstEventTimeout>().is_some() {
        return true;
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return io.kind() == std::io::ErrorKind::TimedOut;
    }
    let text = error.to_string().to_ascii_lowercase();
    text.contains("timed out") || text.contains("timeout")
}

pub fn cancelled(error: &anyhow::Error) -> bool {
    crate::protocol::stream_resume::client_canceled(Some(error))
}

pub fn skippable_upstream_status(status: u16) -> bool {
    status == 401 || status == 403 || status == 404 || status == 429 || status >= 500
}

fn find_event_end(buffer: &[u8]) -> Option<usize> {
    let mut line_start = 0usize;
    let mut index = 0usize;
    let mut has_data = false;
    while index < buffer.len() {
        if buffer[index] != b'\n' {
            index += 1;
            continue;
        }
        let mut line_end = index;
        if line_end > line_start && buffer[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line = &buffer[line_start..line_end];
        if line.is_empty() {
            if has_data {
                return Some(index + 1);
            }
            has_data = false;
        } else if line == b"data" || line.starts_with(b"data:") {
            has_data = true;
        }
        line_start = index + 1;
        index += 1;
    }
    None
}

/// Reads until the first complete data event and returns a stream that replays
/// every byte consumed. Comments and data-less events do not end the wait.
pub async fn read_first_event(
    stream: &mut ByteStream,
    timeout: Duration,
) -> anyhow::Result<FirstEventStream> {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        if find_event_end(&buffer).is_some() {
            let prefix = Bytes::copy_from_slice(&buffer[..buffer.len()]);
            return Ok(FirstEventStream {
                prefix: Some(prefix),
                inner: std::mem::replace(stream, Box::pin(futures_util::stream::empty())),
            });
        }
        if buffer.len() > MAX_PRELUDE_BYTES {
            anyhow::bail!("upstream SSE prelude exceeds 1 MiB");
        }
        let next = if timeout.is_zero() {
            stream.next().await
        } else {
            match tokio::time::timeout(timeout, stream.next()).await {
                Ok(next) => next,
                Err(_) => return Err(anyhow::Error::new(FirstEventTimeout)),
            }
        };
        match next {
            Some(Ok(chunk)) => {
                buffer.extend_from_slice(&chunk);
            }
            Some(Err(error)) => return Err(error),
            None => {
                if buffer.is_empty() {
                    anyhow::bail!("upstream SSE stream ended before the first event");
                }
                anyhow::bail!("upstream SSE stream ended before a complete first event");
            }
        }
    }
}

/// Reads the same preflight from a buffered byte slice. This is used by tests
/// and by continuation responses whose body has already been collected.
pub fn first_event_prefix(buffer: &[u8]) -> Option<usize> {
    find_event_end(buffer)
}

/// Ties a WARP lease to the response body. The lease stays checked out for the
/// whole stream and is released as soon as the body ends or is dropped. A read
/// error retires the exit that carried the broken stream.
pub struct LeaseGuardStream {
    inner: ByteStream,
    pool: Option<Arc<crate::warp::Pool>>,
    lease: Option<Arc<crate::warp::Lease>>,
    failed: bool,
}

impl LeaseGuardStream {
    pub fn new(
        inner: ByteStream,
        pool: Option<Arc<crate::warp::Pool>>,
        lease: Option<Arc<crate::warp::Lease>>,
    ) -> Self {
        Self {
            inner,
            pool,
            lease,
            failed: false,
        }
    }
}

impl Stream for LeaseGuardStream {
    type Item = anyhow::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(context) {
            Poll::Ready(Some(Err(error))) => {
                if !self.failed {
                    self.failed = true;
                    if let (Some(pool), Some(lease)) = (self.pool.as_ref(), self.lease.as_ref()) {
                        pool.fail(lease, "stream read error");
                    }
                }
                self.lease = None;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.lease = None;
                Poll::Ready(None)
            }
            other => other,
        }
    }
}
