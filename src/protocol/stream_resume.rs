//! Resuming interrupted Chat streams without repeating delivered text.

use crate::protocol::stream::{BridgeStreamEvent, BridgeStreamParser};
use crate::protocol::Protocol;
use anyhow::Result;
use async_trait::async_trait;

pub const MAX_RESUME_PARTIAL_BYTES: usize = 512 << 10;
pub const MAX_RESUME_OVERLAP_RUNES: usize = 200;

#[async_trait]
pub trait StreamResumer: Send + Sync {
    async fn resume_segment(&self, partial: &str, reasoning: &str) -> Result<Option<Vec<u8>>>;
}

pub trait StreamResumeObserver: Send + Sync {
    fn resume_skipped(&self, reason: &str);
}

#[derive(Debug)]
pub struct ClientWriteError {
    pub message: String,
}

impl std::fmt::Display for ClientWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("downstream write failed")
    }
}

impl std::error::Error for ClientWriteError {}

pub fn client_canceled(error: Option<&anyhow::Error>) -> bool {
    let Some(error) = error else {
        return false;
    };
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return io.kind() == std::io::ErrorKind::BrokenPipe
            || io.kind() == std::io::ErrorKind::ConnectionReset
            || io.kind() == std::io::ErrorKind::ConnectionAborted;
    }
    let text = error.to_string().to_ascii_lowercase();
    text.contains("broken pipe") || text.contains("connection reset") || text.contains("canceled")
}

#[derive(Default)]
pub struct ResumeAccumulator {
    pub text: String,
    pub reasoning: String,
    pub tool_seen: bool,
    pub partial_too_large: bool,
}

impl ResumeAccumulator {
    pub fn observe(
        &mut self,
        parser: &mut BridgeStreamParser,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<BridgeStreamEvent>> {
        let events = parser.parse(event_name, data)?;
        for event in &events {
            match event.kind.as_str() {
                "text" => {
                    self.text.push_str(&event.text);
                    if self.text.len() > MAX_RESUME_PARTIAL_BYTES {
                        self.partial_too_large = true;
                    }
                }
                "reasoning" | "reasoning_signature" => {
                    self.reasoning.push_str(&event.text);
                    self.reasoning.push_str(&event.signature);
                }
                "tool_start" | "tool_delta" => self.tool_seen = true,
                _ => {}
            }
        }
        Ok(events)
    }

    pub fn skip_reason(
        &self,
        parse_error: bool,
        upstream_error: bool,
        segment_delivered: bool,
        resumes_left: bool,
    ) -> &'static str {
        if parse_error {
            "invalid_stream"
        } else if upstream_error {
            "upstream_error"
        } else if self.tool_seen {
            "tool_seen"
        } else if self.partial_too_large {
            "partial_too_large"
        } else if !segment_delivered {
            "no_new_output"
        } else if resumes_left {
            "resume_failed"
        } else {
            "resume_limit"
        }
    }
}

pub fn resume_text_tail(text: &str) -> String {
    let chars: Vec<char> = text.chars().rev().take(MAX_RESUME_OVERLAP_RUNES).collect();
    chars.into_iter().rev().collect()
}

pub fn trim_resumed_overlap(previous_tail: &str, segment: &str) -> String {
    if previous_tail.is_empty() {
        return segment.to_string();
    }
    let mut best = 0usize;
    let hay: Vec<char> = segment.chars().collect();
    let needle: Vec<char> = previous_tail.chars().collect();
    let limit = hay.len().min(needle.len());
    for size in 1..=limit {
        if hay[..size] == needle[needle.len() - size..] {
            best = size;
        }
    }
    hay[best..].iter().collect()
}

pub fn is_resumable(protocol: Protocol) -> bool {
    protocol == Protocol::Chat
}
