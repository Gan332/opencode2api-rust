//! Incremental SSE transcoding for axum response bodies, with anonymous Chat
//! stream continuation.

use crate::gateway::first_event::ByteStream;
use crate::protocol::model::rename_stream_model;
use crate::protocol::stream::{
    split_sse_frames, BridgeStreamEncoder, BridgeStreamEvent, BridgeStreamParser,
};
use crate::protocol::stream_resume::{
    resume_text_tail, trim_resumed_overlap, ResumeAccumulator, StreamResumer,
    MAX_RESUME_PARTIAL_BYTES,
};
use crate::protocol::tools::ToolRenames;
use crate::protocol::Protocol;
use bytes::Bytes;
use futures_util::StreamExt;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::mpsc;

pub const MAX_PENDING: usize = 16 << 20;

pub struct StreamOptions {
    pub from: Protocol,
    pub to: Protocol,
    pub model: String,
    pub source_model: String,
    pub renames: ToolRenames,
    pub resumer: Option<Arc<dyn StreamResumer>>,
    pub max_resumes: usize,
}

pub fn transcode_response_stream(
    source: ByteStream,
    options: StreamOptions,
) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        run_stream(source, options, sender).await;
    });
    futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    })
}

pub fn forward_response_stream(
    mut source: ByteStream,
    source_model: String,
    public_model: String,
) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        let mut buffer = String::new();
        while let Some(chunk) = source.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => {
                    if !buffer.is_empty() {
                        let _ = sender.send(Ok(Bytes::from(buffer))).await;
                    }
                    return;
                }
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            let mut output = String::new();
            while let Some((frame, rest)) = take_frame(&buffer) {
                buffer = rest;
                let renamed = rename_stream_model(frame.as_bytes(), &source_model, &public_model);
                output.push_str(&String::from_utf8_lossy(&renamed));
            }
            if !output.is_empty() && sender.send(Ok(Bytes::from(output))).await.is_err() {
                return;
            }
        }
        if !buffer.is_empty() {
            let _ = sender.send(Ok(Bytes::from(buffer))).await;
        }
    });
    futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    })
}

fn accumulate(acc: &mut ResumeAccumulator, event: &BridgeStreamEvent) {
    match event.kind.as_str() {
        "text" => {
            acc.text.push_str(&event.text);
            if acc.text.len() > MAX_RESUME_PARTIAL_BYTES {
                acc.partial_too_large = true;
            }
        }
        "reasoning" | "reasoning_signature" => {
            acc.reasoning.push_str(&event.text);
            acc.reasoning.push_str(&event.signature);
            if acc.reasoning.len() > MAX_RESUME_PARTIAL_BYTES {
                acc.partial_too_large = true;
            }
        }
        "tool_start" | "tool_delta" => acc.tool_seen = true,
        _ => {}
    }
}

async fn run_stream(
    mut source: ByteStream,
    options: StreamOptions,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
) {
    let StreamOptions {
        from,
        to,
        model,
        source_model,
        renames,
        resumer,
        max_resumes,
    } = options;
    let mut parser = BridgeStreamParser::new(from);
    let mut encoder = BridgeStreamEncoder::new(to, &model, &renames);
    let mut acc = ResumeAccumulator::default();
    let mut resumes = 0usize;
    let mut overlap_tail = String::new();
    let mut overlap_buffer = String::new();
    let mut overlap_pending = false;
    'segments: loop {
        let mut buffer = String::new();
        let mut done = false;
        let mut stream_failed = false;
        loop {
            let next = source.next().await;
            let Some(chunk) = next else {
                break;
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => {
                    stream_failed = true;
                    break;
                }
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            if buffer.len() > MAX_PENDING {
                stream_failed = true;
                break;
            }
            let mut frames_done = false;
            while let Some((frame, rest)) = take_frame(&buffer) {
                buffer = rest;
                let frame = rename_stream_model(frame.as_bytes(), &source_model, &model);
                let frame = String::from_utf8_lossy(&frame);
                for (name, data) in split_sse_frames(&frame) {
                    let events = match parser.parse(&name, &data) {
                        Ok(events) => events,
                        Err(_) => {
                            let error = BridgeStreamEvent {
                                kind: "error".into(),
                                error: "upstream SSE event could not be decoded".into(),
                                error_type: "upstream_error".into(),
                                ..Default::default()
                            };
                            let _ = encoder.emit(&error);
                            let output = encoder.take_output();
                            if !output.is_empty() {
                                let _ = sender.send(Ok(Bytes::from(output))).await;
                            }
                            return;
                        }
                    };
                    for mut event in events {
                        if event.kind != "text" && overlap_pending {
                            let trimmed = trim_resumed_overlap(&overlap_tail, &overlap_buffer);
                            overlap_pending = false;
                            if !trimmed.is_empty() {
                                let mut flushed = BridgeStreamEvent::kind("text");
                                flushed.text = trimmed;
                                if encoder.emit(&flushed).is_err() {
                                    return;
                                }
                                let output = encoder.take_output();
                                if !output.is_empty()
                                    && sender.send(Ok(Bytes::from(output))).await.is_err()
                                {
                                    return;
                                }
                            }
                        }
                        if event.kind == "text" && overlap_pending {
                            overlap_buffer.push_str(&event.text);
                            if overlap_buffer.chars().count() >= overlap_tail.chars().count() {
                                let trimmed = trim_resumed_overlap(&overlap_tail, &overlap_buffer);
                                overlap_pending = false;
                                let mut resumed = event.clone();
                                resumed.text = trimmed;
                                accumulate(&mut acc, &resumed);
                                if encoder.emit(&resumed).is_err() {
                                    return;
                                }
                                let output = encoder.take_output();
                                if !output.is_empty()
                                    && sender.send(Ok(Bytes::from(output))).await.is_err()
                                {
                                    return;
                                }
                            }
                            continue;
                        }
                        if event.kind == "error" {
                            event.error = "upstream stream failed".into();
                            event.error_type = "upstream_error".into();
                        }
                        accumulate(&mut acc, &event);
                        let terminal = event.kind == "done" || event.kind == "error";
                        let emitted = encoder.emit(&event);
                        let output = encoder.take_output();
                        if !output.is_empty()
                            && sender.send(Ok(Bytes::from(output))).await.is_err()
                        {
                            return;
                        }
                        if emitted.is_err() {
                            return;
                        }
                        if terminal {
                            done = true;
                            break;
                        }
                    }
                    if done {
                        break;
                    }
                }
                if done {
                    frames_done = true;
                    break;
                }
            }
            if done || frames_done {
                break;
            }
        }
        if done {
            return;
        }
        if overlap_pending {
            let trimmed = trim_resumed_overlap(&overlap_tail, &overlap_buffer);
            if !trimmed.is_empty() {
                let mut flushed = BridgeStreamEvent::kind("text");
                flushed.text = trimmed;
                if encoder.emit(&flushed).is_err() {
                    return;
                }
                let output = encoder.take_output();
                if !output.is_empty() && sender.send(Ok(Bytes::from(output))).await.is_err() {
                    return;
                }
            }
        }
        if let Some(resumer) = resumer.as_ref() {
            let resumable = from == Protocol::Chat
                && to == Protocol::Chat
                && resumes < max_resumes
                && !acc.tool_seen
                && !acc.partial_too_large
                && (!acc.text.is_empty() || !acc.reasoning.is_empty());
            if resumable {
                if let Ok(Some(segment)) = resumer.resume_segment(&acc.text, &acc.reasoning).await {
                    resumes += 1;
                    overlap_tail = resume_text_tail(&acc.text);
                    overlap_buffer.clear();
                    overlap_pending = !overlap_tail.is_empty();
                    parser = BridgeStreamParser::new(from);
                    source = Box::pin(futures_util::stream::once(async move {
                        Ok::<Bytes, anyhow::Error>(Bytes::from(segment))
                    }));
                    continue 'segments;
                }
            }
        }
        let error = BridgeStreamEvent {
            kind: "error".into(),
            error: if stream_failed {
                "upstream SSE stream failed".into()
            } else {
                "upstream SSE stream ended before a terminal event".into()
            },
            error_type: "upstream_error".into(),
            ..Default::default()
        };
        let _ = encoder.emit(&error);
        let output = encoder.take_output();
        if !output.is_empty() {
            let _ = sender.send(Ok(Bytes::from(output))).await;
        }
        return;
    }
}

fn take_frame(buffer: &str) -> Option<(String, String)> {
    let lf = buffer.find("\n\n");
    let crlf = buffer.find("\r\n\r\n");
    let (index, length) = match (lf, crlf) {
        (Some(lf), Some(crlf)) if crlf < lf => (crlf, 4),
        (Some(lf), _) => (lf, 2),
        (None, Some(crlf)) => (crlf, 4),
        (None, None) => return None,
    };
    let frame = buffer[..index + length].to_string();
    let rest = buffer[index + length..].to_string();
    Some((frame, rest))
}
