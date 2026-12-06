//! Commits an upstream stream only once it produced effective output.

use crate::protocol::stream::{
    split_sse_frames, BridgeStreamEncoder, BridgeStreamEvent, BridgeStreamParser,
};
use crate::protocol::tools::ToolRenames;
use crate::protocol::{Protocol, Usage};
use anyhow::{anyhow, Error, Result};

#[derive(Clone, Debug)]
pub struct StreamFailure {
    pub message: String,
    pub kind: String,
}

impl std::fmt::Display for StreamFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("upstream stream failed")
    }
}

impl std::error::Error for StreamFailure {}

#[derive(Default)]
pub struct RotationStreamOutcome {
    pub usage: Usage,
    pub reported: bool,
    pub committed: bool,
    pub output: String,
    pub error: Option<Error>,
}

pub fn rotation_stream(
    data: &[u8],
    from: Protocol,
    to: Protocol,
    alias: &str,
    renames: &ToolRenames,
    ready: &mut dyn FnMut() -> Result<()>,
    sink: &mut dyn FnMut(&str) -> bool,
) -> RotationStreamOutcome {
    let text = String::from_utf8_lossy(data);
    let mut parser = BridgeStreamParser::new(from);
    let mut encoder = BridgeStreamEncoder::new(to, alias, renames);
    let mut outcome = RotationStreamOutcome::default();
    let mut pending: Vec<BridgeStreamEvent> = Vec::new();

    for (name, payload) in split_sse_frames(&text) {
        let events = match parser.parse(&name, &payload) {
            Ok(events) => events,
            Err(error) => {
                outcome.error = Some(Error::new(StreamFailure {
                    message: String::new(),
                    kind: "parse_error".into(),
                }));
                outcome.usage = encoder.usage;
                outcome.reported = encoder.usage_reported;
                let _ = error;
                return outcome;
            }
        };
        for mut event in events {
            if event.kind == "error" {
                if !outcome.committed {
                    outcome.error = Some(Error::new(StreamFailure {
                        message: event.error,
                        kind: event.error_type,
                    }));
                    outcome.usage = encoder.usage;
                    outcome.reported = encoder.usage_reported;
                    return outcome;
                }
                event.error = "当前上游模型的输出中断；本次响应已结束，请重新发起请求。".into();
            }
            event.model.clear();
            let effective = matches!(
                event.kind.as_str(),
                "text" | "reasoning" | "reasoning_signature" | "tool_start" | "tool_delta" | "done"
            );
            if !outcome.committed {
                if !effective {
                    if pending.len() >= 256 {
                        outcome.error = Some(Error::new(StreamFailure {
                            message: String::new(),
                            kind: "invalid_prelude".into(),
                        }));
                        outcome.usage = encoder.usage;
                        outcome.reported = encoder.usage_reported;
                        return outcome;
                    }
                    pending.push(event);
                    continue;
                }
                if let Err(error) = ready() {
                    outcome.error = Some(error);
                    outcome.usage = encoder.usage;
                    outcome.reported = encoder.usage_reported;
                    return outcome;
                }
                outcome.committed = true;
                for held in pending.drain(..) {
                    if let Err(error) = encoder.emit(&held) {
                        outcome.error = Some(error);
                        outcome.usage = encoder.usage;
                        outcome.reported = encoder.usage_reported;
                        return outcome;
                    }
                    let chunk = encoder.take_output();
                    if !chunk.is_empty() {
                        outcome.output.push_str(&chunk);
                        if !sink(&chunk) {
                            outcome.usage = encoder.usage;
                            outcome.reported = encoder.usage_reported;
                            return outcome;
                        }
                    }
                }
            }
            let is_done = event.kind == "done";
            if let Err(error) = encoder.emit(&event) {
                outcome.error = Some(error);
                outcome.usage = encoder.usage;
                outcome.reported = encoder.usage_reported;
                return outcome;
            }
            let chunk = encoder.take_output();
            if !chunk.is_empty() {
                outcome.output.push_str(&chunk);
                if !sink(&chunk) {
                    outcome.usage = encoder.usage;
                    outcome.reported = encoder.usage_reported;
                    return outcome;
                }
            }
            if is_done {
                outcome.usage = encoder.usage;
                outcome.reported = encoder.usage_reported;
                return outcome;
            }
        }
    }

    if outcome.committed {
        let _ = encoder.emit(&BridgeStreamEvent {
            kind: "error".into(),
            error: "当前上游模型的输出中断；本次响应已结束，请重新发起请求。".into(),
            error_type: "upstream_error".into(),
            ..Default::default()
        });
        let chunk = encoder.take_output();
        if !chunk.is_empty() {
            outcome.output.push_str(&chunk);
            let _ = sink(&chunk);
        }
    }
    outcome.usage = encoder.usage;
    outcome.reported = encoder.usage_reported;
    outcome.error = Some(anyhow!("unexpected end of SSE stream"));
    outcome
}
