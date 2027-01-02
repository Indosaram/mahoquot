pub mod chat;
pub mod claude;
pub mod command_code;
pub mod cursor;
pub mod cursor_proto;
pub mod devin;
pub mod devin_proto;
pub mod exec_bridge;
pub mod exec_ops;
pub mod meta;
pub mod xai;

#[doc(hidden)]
pub fn cursor_fixture_text(text: &str) -> cursor_proto::AgentServerMessage {
    cursor_proto::AgentServerMessage {
        message: Some(
            cursor_proto::agent_server_message::Message::InteractionUpdate(
                cursor_proto::InteractionUpdate {
                    message: Some(cursor_proto::interaction_update::Message::TextDelta(
                        cursor_proto::TextDeltaUpdate {
                            text: text.to_string(),
                        },
                    )),
                },
            ),
        ),
    }
}

#[doc(hidden)]
pub fn cursor_fixture_turn_end() -> cursor_proto::AgentServerMessage {
    cursor_proto::AgentServerMessage {
        message: Some(
            cursor_proto::agent_server_message::Message::InteractionUpdate(
                cursor_proto::InteractionUpdate {
                    message: Some(cursor_proto::interaction_update::Message::TurnEnded(
                        cursor_proto::TurnEndedUpdate::default(),
                    )),
                },
            ),
        ),
    }
}

#[doc(hidden)]
pub fn cursor_fixture_get_blob(id: u32) -> cursor_proto::AgentServerMessage {
    cursor_proto::AgentServerMessage {
        message: Some(
            cursor_proto::agent_server_message::Message::KvServerMessage(
                cursor_proto::KvServerMessage {
                    id,
                    message: Some(cursor_proto::kv_server_message::Message::GetBlobArgs(
                        cursor_proto::GetBlobArgs { blob_id: vec![1] },
                    )),
                },
            ),
        ),
    }
}

#[doc(hidden)]
pub fn cursor_is_get_blob_reply(frame: &[u8], expected_id: u32) -> bool {
    use prost::Message;
    if frame.len() < 5 {
        return false;
    }
    let Ok(message) = cursor_proto::AgentClientMessage::decode(&frame[5..]) else {
        return false;
    };
    matches!(
        message.message,
        Some(cursor_proto::agent_client_message::Message::KvClientMessage(reply))
            if reply.id == expected_id
                && matches!(reply.message, Some(cursor_proto::kv_client_message::Message::GetBlobResult(_)))
    )
}
pub mod events;
pub mod gemini;
pub mod google_ai_ultra;
pub mod kimi;
pub mod kiro;
pub mod mimo;
pub mod refusal_capture;
pub mod render;
pub mod request;
pub mod responses;
pub mod signature_ledger;
mod tool_schema;

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;

const STREAM_IDLE_TICK: std::time::Duration = std::time::Duration::from_secs(15);
const STREAM_UPSTREAM_SILENCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(300);
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use events::{CodexEvent, SseParser};
use render::{Aggregator, ChunkRenderer, GeminiChunkRenderer, DONE_FRAME};

pub use claude::{anthropic_to_openai, estimate_input_tokens, messages_payload};
pub use gemini::{openai_to_antigravity, openai_to_antigravity_with_replay, GeminiDecoder};
pub use request::{
    extract_model, openai_to_codex, openai_to_codex_with_cache_key, TranslateError,
    TranslatedRequest,
};
pub use responses::{
    responses_response, responses_to_openai, ResponsesError, ResponsesStreamRenderer,
};

pub const CODEX_PATH: &str = "/backend-api/codex/responses";

pub type UpstreamStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// Split an OpenAI `data:` URL into its MIME type and base64 payload.
pub fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let data_url = url.strip_prefix("data:")?;
    let (media_type, data) = data_url.split_once(";base64,")?;
    Some((media_type, data))
}

pub fn looks_like_sse(bytes: &[u8]) -> bool {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |offset| &bytes[offset..]);
    if start.is_empty() {
        return true;
    }
    [&b"event:"[..], &b"data:"[..], &b": "[..], &b"retry:"[..]]
        .iter()
        .any(|marker| start.starts_with(marker) || marker.starts_with(start))
}

fn preview(bytes: &[u8]) -> String {
    let end = bytes.len().min(80);
    String::from_utf8_lossy(&bytes[..end])
        .replace(['\n', '\r'], " ")
        .trim()
        .to_string()
}

fn validate_stream_head(
    first: Option<reqwest::Result<Bytes>>,
    stream: UpstreamStream,
    protocol: Protocol,
) -> Result<(Bytes, UpstreamStream), String> {
    match first {
        Some(Ok(first))
            if matches!(
                protocol,
                Protocol::Kiro | Protocol::CommandCode | Protocol::Cursor | Protocol::Devin
            ) || looks_like_sse(&first) =>
        {
            Ok((first, stream))
        }
        Some(Ok(other)) => Err(format!(
            "upstream body is not an event stream: {}",
            preview(&other)
        )),
        Some(Err(err)) => Err(err.to_string()),
        None => Err("upstream body is not an event stream: empty response".to_string()),
    }
}

pub async fn open_stream(
    resp: reqwest::Response,
    protocol: Protocol,
) -> Result<(Bytes, UpstreamStream), String> {
    let mut stream: UpstreamStream = Box::pin(resp.bytes_stream());
    let first = stream.next().await;
    validate_stream_head(first, stream, protocol)
}

async fn open_stream_until(
    resp: reqwest::Response,
    protocol: Protocol,
    until: tokio::time::Instant,
) -> Result<(Bytes, UpstreamStream), String> {
    let mut stream: UpstreamStream = Box::pin(resp.bytes_stream());
    let first = tokio::time::timeout_at(until, stream.next())
        .await
        .map_err(|_| "upstream stream timed out waiting for initial chunk".to_string())?;
    validate_stream_head(first, stream, protocol)
}

/// Incremental SSE blank-line frame cursor over a growing raw byte buffer.
/// Handles `\n\n`, `\r\n\r\n`, `\r\n\n`, and `\n\r\n` without rewriting prior bytes.
#[derive(Default)]
struct SseFrameCursor {
    cursor: usize,
    scan: usize,
}

impl SseFrameCursor {
    fn next<'a>(&mut self, buf: &'a [u8]) -> Option<&'a [u8]> {
        let start = self.cursor;
        let mut i = self.scan.max(start);
        while i < buf.len() {
            if buf[i] == b'\n' {
                if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                    self.cursor = i + 2;
                    self.scan = i + 2;
                    return Some(&buf[start..i]);
                }
                if i + 2 < buf.len() && buf[i + 1] == b'\r' && buf[i + 2] == b'\n' {
                    self.cursor = i + 3;
                    self.scan = i + 3;
                    return Some(&buf[start..i]);
                }
            } else if buf[i] == b'\r' && i + 1 < buf.len() && buf[i + 1] == b'\n' {
                if i + 2 < buf.len() && buf[i + 2] == b'\n' {
                    self.cursor = i + 3;
                    self.scan = i + 3;
                    return Some(&buf[start..i]);
                }
                if i + 3 < buf.len() && buf[i + 2] == b'\r' && buf[i + 3] == b'\n' {
                    self.cursor = i + 4;
                    self.scan = i + 4;
                    return Some(&buf[start..i]);
                }
                i += 2;
                continue;
            }
            i += 1;
        }
        self.scan = buf.len().saturating_sub(3).max(start);
        None
    }
}

fn extract_sse_data(frame: &str) -> String {
    frame
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect()
}

/// Upper bound on the Anthropic preamble buffered while looking for the first
/// visible output. The preamble includes any leading thinking blocks, so it is
/// sized for long reasoning rather than just `message_start` + `ping`.
const ANTHROPIC_PREAMBLE_CAP: usize = 1024 * 1024;

/// What the leading complete SSE frames of an Anthropic stream say.
enum AnthropicPreamble {
    /// Only `message_start` / `ping` / thinking so far; more bytes are needed.
    Pending,
    /// A content-bearing event arrived; the stream is genuinely served.
    Served,
    /// The upstream answered HTTP 200 but its first real event is an error.
    Failed(String),
    /// The safety classifier stopped the turn before any visible output. The
    /// payload is the upstream `stop_details`, when it sent one.
    Refused(Option<Value>),
}

#[derive(Default)]
struct AnthropicPreambleScanner {
    frames: SseFrameCursor,
    stop_reason: Option<String>,
}

impl AnthropicPreambleScanner {
    fn advance(&mut self, buf: &[u8]) -> AnthropicPreamble {
        while let Some(raw_frame) = self.frames.next(buf) {
            let frame = String::from_utf8_lossy(raw_frame);
            let data = extract_sse_data(&frame);
            let Ok(value) = serde_json::from_str::<Value>(&data) else {
                if frame.trim().is_empty() || frame.lines().all(|l| l.starts_with(':')) {
                    continue;
                }
                return AnthropicPreamble::Served;
            };
            match value.get("type").and_then(Value::as_str) {
                // A deterministic stop is this turn's answer even with no visible
                // output: every account returns the same verdict, so failing over
                // only burns the pool and hands the client a retryable 503 it
                // will repeat forever. The renderers carry the reason downstream
                // (`refusal` / `content_filter`, `max_tokens` / `length`).
                Some("message_delta") if value["delta"]["stop_reason"] == "refusal" => {
                    return AnthropicPreamble::Refused(refusal_stop_details(&value))
                }
                Some("message_delta")
                    if value["delta"]["stop_reason"]
                        .as_str()
                        .is_some_and(anthropic_stop_is_final) =>
                {
                    return AnthropicPreamble::Served
                }
                Some("message_delta") => {
                    if self.stop_reason.is_none() {
                        self.stop_reason =
                            value["delta"]["stop_reason"].as_str().map(str::to_string);
                    }
                }
                Some("message_start") | Some("ping") | Some("content_block_stop") => continue,
                // Reasoning is not a deliverable answer: an upstream that thinks
                // and then stops without text or a tool call must stay retryable.
                Some("content_block_start")
                    if matches!(
                        value["content_block"]["type"].as_str(),
                        Some("thinking") | Some("redacted_thinking")
                    ) || (value["content_block"]["type"] == "text"
                        && value["content_block"]["text"]
                            .as_str()
                            .unwrap_or("")
                            .is_empty()) =>
                {
                    continue
                }
                Some("content_block_delta")
                    if matches!(
                        value["delta"]["type"].as_str(),
                        Some("thinking_delta") | Some("signature_delta")
                    ) || (value["delta"]["type"] == "text_delta"
                        && value["delta"]["text"].as_str().unwrap_or("").is_empty()) =>
                {
                    continue
                }
                Some("message_stop") => {
                    let stop_reason = self.stop_reason.as_deref().unwrap_or("<missing>");
                    return AnthropicPreamble::Failed(format!(
                        "unavailable: upstream message ended without text or tool calls (stop_reason={stop_reason})"
                    ));
                }
                Some("error") => {
                    let error = value.get("error");
                    let kind = error
                        .and_then(|e| e.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let message = error
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("upstream error");
                    let code = match kind {
                        "rate_limit_error" => "resource_exhausted",
                        "overloaded_error" | "api_error" => "unavailable",
                        "permission_error" => "permission_denied",
                        _ if message == "Request not allowed" => "permission_denied",
                        // A request-shaped error repeats on every account; let
                        // it reach the client as the upstream sent it.
                        _ => return AnthropicPreamble::Served,
                    };
                    return AnthropicPreamble::Failed(format!("{code}: {message}"));
                }
                _ => return AnthropicPreamble::Served,
            }
        }
        AnthropicPreamble::Pending
    }
}

#[allow(dead_code)]
fn classify_anthropic_preamble(buf: &[u8]) -> AnthropicPreamble {
    AnthropicPreambleScanner::default().advance(buf)
}

/// Whether an Anthropic `stop_reason` settles the turn on its own.
///
/// `refusal` is a content verdict on the request, `max_tokens` a budget the
/// request set, and `pause_turn` a resumable server-tool pause; none of them
/// changes by walking the pool. Only a bare `end_turn` (or a missing reason)
/// after thinking alone is the nondeterministic stall that failover cures.
fn anthropic_stop_is_final(reason: &str) -> bool {
    matches!(reason, "refusal" | "max_tokens" | "pause_turn")
}

/// The `stop_details` of a refusal frame (`message_delta` streams it on the
/// delta, a buffered message at the top level), if the upstream sent any.
pub fn refusal_stop_details(value: &Value) -> Option<Value> {
    [&value["delta"]["stop_details"], &value["stop_details"]]
        .into_iter()
        .find(|details| !details.is_null())
        .cloned()
}

/// Prefix of a failure that asks the relay to resend the turn once on the same
/// account with [`claude::REFUSAL_NUDGE`] appended, as Claude Code does.
const REFUSAL_RETRY_MARKER: &str = "refusal_retry: ";

/// The failure the relay retries in place after a pre-output refusal.
pub fn refusal_retry_failure(details: Option<&Value>) -> String {
    let details = details.map_or_else(|| "null".to_string(), Value::to_string);
    format!("{REFUSAL_RETRY_MARKER}{details}")
}

/// The upstream `stop_details` text behind a refusal-retry failure, if any.
pub fn refusal_retry_reason(reason: &str) -> Option<&str> {
    reason.strip_prefix(REFUSAL_RETRY_MARKER)
}

/// Opens an Anthropic SSE stream, holding back its preamble (including leading
/// thinking) until the first text or tool-call event. Relays such as CCAPI
/// report a spent account on streaming requests as HTTP 200 + `message_start` +
/// `event: error`, and Claude sometimes stops after thinking alone; surfacing
/// either as `Err` before any byte is committed lets the relay fail over to the
/// next account instead of serving an error or an empty 200. On deadline or cap
/// the buffered bytes are released unchanged.
enum KiroResponsesPreamble {
    Pending,
    Served,
    Failed { status: u16, raw_json: String },
}

#[derive(Default)]
struct KiroResponsesPreambleScanner {
    frames: SseFrameCursor,
}

impl KiroResponsesPreambleScanner {
    fn advance(&mut self, buf: &[u8]) -> KiroResponsesPreamble {
        while let Some(raw_frame) = self.frames.next(buf) {
            let frame = String::from_utf8_lossy(raw_frame);
            let data = extract_sse_data(&frame);
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            let event_type = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match event_type {
                "kiro:keep_alive" | "response.created" | "response.in_progress" => continue,
                "error" | "response.failed" => {
                    let err_obj = if event_type == "error" {
                        value.get("error").unwrap_or(&value)
                    } else {
                        value.pointer("/response/error").unwrap_or(&value)
                    };
                    let mut err_type = err_obj.get("type").and_then(Value::as_str);
                    let mut err_code = err_obj
                        .get("code")
                        .or_else(|| err_obj.get("reason"))
                        .and_then(Value::as_str);
                    if err_type == Some("error") {
                        err_type = None;
                    }
                    if err_type.is_none()
                        && matches!(
                            err_code,
                            Some(
                                "invalid_request"
                                    | "not_found"
                                    | "too_many_requests"
                                    | "insufficient_quota"
                                    | "server_error"
                                    | "model_error"
                            )
                        )
                    {
                        err_type = err_code;
                        err_code = None;
                    }
                    let status = kiro::infer_kiro_responses_stream_error_status(err_type, err_code);
                    let raw_json = serde_json::json!({ "error": err_obj }).to_string();
                    return KiroResponsesPreamble::Failed { status, raw_json };
                }
                _ => return KiroResponsesPreamble::Served,
            }
        }
        KiroResponsesPreamble::Pending
    }
}

#[allow(dead_code)]
fn classify_kiro_responses_preamble(buf: &[u8]) -> KiroResponsesPreamble {
    KiroResponsesPreambleScanner::default().advance(buf)
}

pub async fn open_kiro_responses_stream(
    resp: reqwest::Response,
    deadline: std::time::Duration,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    let (first, mut stream) = open_stream_until(resp, Protocol::KiroResponses, until).await?;
    let mut buf = bytes::BytesMut::from(&first[..]);
    let mut scanner = KiroResponsesPreambleScanner::default();
    loop {
        match scanner.advance(&buf) {
            KiroResponsesPreamble::Failed { status, raw_json } => {
                return Err(format!("kiro_http_error:{status}:{raw_json}"));
            }
            KiroResponsesPreamble::Served => return Ok((buf.freeze(), stream)),
            KiroResponsesPreamble::Pending if buf.len() >= ANTHROPIC_PREAMBLE_CAP => {
                return Ok((buf.freeze(), stream))
            }
            KiroResponsesPreamble::Pending => {}
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            Ok(Some(Ok(chunk))) => buf.extend_from_slice(&chunk),
            Ok(Some(Err(err))) => return Err(err.to_string()),
            Ok(None) => {
                buf.extend_from_slice(b"\n\n");
                return match scanner.advance(&buf) {
                    KiroResponsesPreamble::Failed { status, raw_json } => {
                        Err(format!("kiro_http_error:{status}:{raw_json}"))
                    }
                    KiroResponsesPreamble::Pending => Err(
                        "unavailable: upstream Kiro CreateResponse stream ended without output"
                            .to_string(),
                    ),
                    KiroResponsesPreamble::Served => {
                        let ended: UpstreamStream = Box::pin(futures::stream::empty());
                        Ok((buf.freeze(), ended))
                    }
                };
            }
            Err(_) => return Ok((buf.freeze(), stream)),
        }
    }
}

/// Opens an Anthropic stream behind the preamble hold. With `retry_refusal`, a
/// refusal that arrives before any visible output fails with
/// [`refusal_retry_failure`] so the relay can resend it once; otherwise the
/// refusal is served as the turn's answer.
pub async fn open_anthropic_stream(
    resp: reqwest::Response,
    deadline: std::time::Duration,
    retry_refusal: bool,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    let (first, stream) = open_stream_until(resp, Protocol::Anthropic, until).await?;
    hold_anthropic_preamble_until(first, stream, until, retry_refusal).await
}

#[allow(dead_code)]
async fn hold_anthropic_preamble(
    first: Bytes,
    stream: UpstreamStream,
    deadline: std::time::Duration,
    retry_refusal: bool,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    hold_anthropic_preamble_until(first, stream, until, retry_refusal).await
}

async fn hold_anthropic_preamble_until(
    first: Bytes,
    mut stream: UpstreamStream,
    until: tokio::time::Instant,
    retry_refusal: bool,
) -> Result<(Bytes, UpstreamStream), String> {
    let mut buf = bytes::BytesMut::from(&first[..]);
    let mut scanner = AnthropicPreambleScanner::default();
    loop {
        match scanner.advance(&buf) {
            AnthropicPreamble::Failed(reason) => return Err(reason),
            AnthropicPreamble::Refused(details) if retry_refusal => {
                return Err(refusal_retry_failure(details.as_ref()))
            }
            AnthropicPreamble::Served | AnthropicPreamble::Refused(_) => {
                return Ok((buf.freeze(), stream))
            }
            AnthropicPreamble::Pending if buf.len() >= ANTHROPIC_PREAMBLE_CAP => {
                return Ok((buf.freeze(), stream))
            }
            AnthropicPreamble::Pending => {}
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            Ok(Some(Ok(chunk))) => buf.extend_from_slice(&chunk),
            Ok(Some(Err(err))) => return Err(err.to_string()),
            Ok(None) => {
                // A truncated tail frame may still hold the decisive event.
                buf.extend_from_slice(b"\n\n");
                return match scanner.advance(&buf) {
                    AnthropicPreamble::Failed(reason) => Err(reason),
                    AnthropicPreamble::Pending => Err(
                        "unavailable: upstream stream ended before any text or tool calls"
                            .to_string(),
                    ),
                    AnthropicPreamble::Refused(details) if retry_refusal => {
                        Err(refusal_retry_failure(details.as_ref()))
                    }
                    AnthropicPreamble::Served | AnthropicPreamble::Refused(_) => {
                        let ended: UpstreamStream = Box::pin(futures::stream::empty());
                        Ok((buf.freeze(), ended))
                    }
                };
            }
            Err(_) => return Ok((buf.freeze(), stream)),
        }
    }
}

pub async fn collect_stream(first: Bytes, mut stream: UpstreamStream) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    extend_nonstream_bounded(&mut raw, &first)?;
    while let Some(chunk) = stream.next().await {
        extend_nonstream_bounded(&mut raw, &chunk.map_err(|e| e.to_string())?)?;
    }
    Ok(raw)
}

/// Upper bound on a total non-streaming upstream body buffered in memory. The
/// streaming path never buffers; only the collect path can, so it is bounded
/// here. Request-body support (512 MiB) is unrelated and unchanged.
pub const MAX_NONSTREAM_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Appends `chunk` to the buffered non-streaming `raw` body, refusing a total
/// beyond [`MAX_NONSTREAM_RESPONSE_BYTES`]. Every parsed event is derived from
/// `raw`, so bounding `raw` bounds the accumulated event list too.
pub(crate) fn extend_nonstream_bounded(raw: &mut Vec<u8>, chunk: &[u8]) -> Result<(), String> {
    if raw.len().saturating_add(chunk.len()) > MAX_NONSTREAM_RESPONSE_BYTES {
        return Err(format!(
            "upstream non-streaming response exceeds the {MAX_NONSTREAM_RESPONSE_BYTES}-byte limit"
        ));
    }
    raw.extend_from_slice(chunk);
    Ok(())
}

/// tool call well below it; past the cap the stream is released unchanged so a
/// reasoning-heavy turn never stalls behind a fixed buffer.
const CODEX_PREAMBLE_CAP: usize = 32 * 1024;

/// What the leading complete SSE frames of an OpenAI-shaped stream say.
enum CodexPreamble {
    /// Nothing content-bearing yet; more bytes are needed.
    Pending,
    /// Text, reasoning-free content, or a tool call arrived; the stream is served.
    Served,
    /// The upstream closed (or reported completion) without ever emitting
    /// content. Callers fail over instead of handing the client an empty turn.
    Empty,
}

fn codex_frame_has_content(value: &Value) -> Option<bool> {
    if value.as_str() == Some("[DONE]") {
        return Some(false);
    }
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            // Legacy completions put the text directly on the choice.
            if choice
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                return Some(true);
            }
            for holder in ["delta", "message"] {
                let Some(part) = choice.get(holder) else {
                    continue;
                };
                if part
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
                {
                    return Some(true);
                }
                // A refusal is an answer the user must see; never discard it.
                if part
                    .get("refusal")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
                {
                    return Some(true);
                }
                if part
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| !calls.is_empty())
                {
                    return Some(true);
                }
            }
            // A content verdict or token limit is deterministic for the
            // request: it is this turn's answer, not an empty stall to fail
            // over (that only turns a refusal into a retried 503).
            match choice.get("finish_reason").and_then(Value::as_str) {
                Some("content_filter" | "length") => return Some(true),
                Some(_) => return Some(false),
                None => {}
            }
        }
        return Some(false);
    }
    match value.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta") => Some(
            value
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty()),
        ),
        Some("response.output_item.added") => Some(
            value
                .pointer("/item/type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind == "function_call"),
        ),
        Some("response.function_call_arguments.delta") => Some(
            value
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|delta| !delta.is_empty()),
        ),
        // Reasoning is deliberately not content: a stream that spends its whole
        // turn thinking and then stops is the case this gate exists to catch.
        Some("response.reasoning_summary_text.delta") | Some("response.reasoning_text.delta") => {
            Some(false)
        }
        Some("response.created") | Some("response.in_progress") => Some(false),
        // A completed turn normally carried its text as deltas. Trust the final
        // document only as a rescue for an upstream that suppressed them.
        Some("response.completed") => Some(
            value
                .pointer("/response/output")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("type").and_then(Value::as_str) == Some("function_call")
                            || item
                                .get("content")
                                .and_then(Value::as_array)
                                .is_some_and(|parts| {
                                    parts.iter().any(|part| {
                                        part.get("text")
                                            .and_then(Value::as_str)
                                            .is_some_and(|text| !text.trim().is_empty())
                                    })
                                })
                    })
                }),
        ),
        // An explicit error frame is the stream's answer: let it through so the
        // existing classifier maps rate limits and auth failures as before
        // instead of being flattened into an "empty response".
        Some(
            "error"
            | "response.failed"
            | "response.incomplete"
            | "response.cancelled"
            | "response.refusal.delta"
            | "response.refusal.done",
        ) => Some(true),
        _ => None,
    }
}

#[derive(Default)]
struct CodexPreambleScanner {
    frames: SseFrameCursor,
    terminal: bool,
}

impl CodexPreambleScanner {
    fn advance(&mut self, buf: &[u8]) -> CodexPreamble {
        while let Some(raw_frame) = self.frames.next(buf) {
            let frame = String::from_utf8_lossy(raw_frame);
            let data = extract_sse_data(&frame);
            let trimmed = data.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "[DONE]" {
                self.terminal = true;
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                // Unparseable payloads are not evidence of content, but they are not
                // evidence of an empty turn either: let the stream through.
                return CodexPreamble::Served;
            };
            if codex_frame_has_content(&value) == Some(true) {
                return CodexPreamble::Served;
            }
            if value["type"] == "response.completed" {
                self.terminal = true;
                continue;
            }
            if value
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|choices| {
                    choices
                        .iter()
                        .any(|c| c.get("finish_reason").is_some_and(|r| !r.is_null()))
                })
            {
                self.terminal = true;
            }
        }
        if self.terminal {
            CodexPreamble::Empty
        } else {
            CodexPreamble::Pending
        }
    }
}

#[allow(dead_code)]
fn classify_codex_preamble(buf: &[u8]) -> CodexPreamble {
    CodexPreambleScanner::default().advance(buf)
}

/// Opens an OpenAI-shaped stream, holding back its preamble until the first
/// content-bearing event. Upstreams in this pool answer with HTTP 200 and a
/// short, well-formed stream that carries a role prelude, reasoning deltas, and
/// a terminal event but no text and no tool call. Relaying that verbatim makes
/// the client consume an empty turn; surfacing `Err` before any byte is
/// committed lets the relay fail over to another account instead. On deadline,
/// cap, or a closed-but-content-bearing stream the buffered bytes are released
/// unchanged.
pub async fn open_codex_stream(
    resp: reqwest::Response,
    deadline: std::time::Duration,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    let (first, stream) = open_stream_until(resp, Protocol::Codex, until).await?;
    hold_codex_preamble(first, stream, until).await
}

async fn hold_codex_preamble(
    first: Bytes,
    mut stream: UpstreamStream,
    until: tokio::time::Instant,
) -> Result<(Bytes, UpstreamStream), String> {
    let mut buf = bytes::BytesMut::from(&first[..]);
    let mut scanner = CodexPreambleScanner::default();
    loop {
        match scanner.advance(&buf) {
            CodexPreamble::Served => return Ok((buf.freeze(), stream)),
            CodexPreamble::Empty => {
                return Err(
                    "empty_response: upstream stream ended without text or tool calls".to_string(),
                )
            }
            CodexPreamble::Pending if buf.len() >= CODEX_PREAMBLE_CAP => {
                return Ok((buf.freeze(), stream))
            }
            CodexPreamble::Pending => {}
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            Ok(Some(Ok(chunk))) => buf.extend_from_slice(&chunk),
            Ok(Some(Err(err))) => return Err(err.to_string()),
            // End of stream before any decisive frame: flush a trailing
            // delimiter so a complete final frame without blank line is judged.
            Ok(None) => {
                buf.extend_from_slice(b"\n\n");
                return match scanner.advance(&buf) {
                    CodexPreamble::Served => {
                        let ended: UpstreamStream = Box::pin(futures::stream::empty());
                        Ok((buf.freeze(), ended))
                    }
                    CodexPreamble::Empty | CodexPreamble::Pending => Err(
                        "empty_response: upstream stream ended without text or tool calls"
                            .to_string(),
                    ),
                };
            }
            Err(_) => return Ok((buf.freeze(), stream)),
        }
    }
}

/// Upper bound on the Antigravity preamble buffered while looking for the
/// first content-bearing frame. A failure frame is tiny, so this only has to
/// hold reasoning preludes; it never has to hold a whole answer.
const GEMINI_PREAMBLE_CAP: usize = 32 * 1024;

/// What the leading complete SSE frames of an Antigravity stream say.
enum GeminiPreamble {
    /// Nothing decisive yet; more bytes are needed.
    Pending,
    /// Text, a tool call, or an error frame arrived; the stream is served.
    Served,
    /// The upstream finished without content and reported a retryable failure
    /// (`MALFORMED_FUNCTION_CALL`). Callers fail over instead of handing the
    /// client a turn the model never produced. Deterministic verdicts such as
    /// `SAFETY` never land here; they are this turn's answer.
    Failed(String),
}

/// Whether a Gemini terminal reason is worth spending a failover on.
///
/// `MALFORMED_FUNCTION_CALL` is a degenerate generation: the model emitted a
/// function call it could not finish, which is nondeterministic and routinely
/// clears on the next attempt — another account or model can serve it.
///
/// Every other reason is deterministic for the request: `SAFETY`,
/// `PROHIBITED_CONTENT`, `RECITATION`, `SPII`, `BLOCKLIST`, `IMAGE_SAFETY` are
/// content verdicts, `MAX_TOKENS` is a token limit, `STOP` is a clean end. None
/// of them changes by walking the pool, so retrying only records a failure
/// streak against healthy accounts before returning the same answer.
fn gemini_reason_is_retryable(reason: &str) -> bool {
    matches!(reason, "MALFORMED_FUNCTION_CALL")
}

/// Marks a failure the relay should retry on the account that produced it.
///
/// A malformed function call is a degenerate generation, not an account fault:
/// the same credential routinely serves the retry, while walking the pool would
/// spend a healthy peer, drop that account's prompt cache, and change nothing
/// about the cause. The relay reads this marker, retries in place, and only
/// fails over once the retry budget is spent.
const GEMINI_RETRY_MARKER: &str = "gemini_retry: ";

/// The retryable reason behind a `GEMINI_RETRY_MARKER` failure, if any.
pub(crate) fn gemini_retry_reason(reason: &str) -> Option<&str> {
    reason.strip_prefix(GEMINI_RETRY_MARKER)
}

/// Reads one Antigravity SSE frame for the two facts that decide failover:
/// whether it carries deliverable output, and whether it declares a terminal
/// failure reason. Returns `None` when the frame says neither.
fn gemini_frame_verdict(value: &Value) -> Option<Result<(), String>> {
    let response = value.get("response").unwrap_or(value);
    if response.get("error").is_some() {
        // An explicit upstream error is the stream's answer; let the existing
        // decoder map it rather than flattening it into "empty response".
        return Some(Ok(()));
    }
    // A prompt-level block has no candidate at all. It is a deterministic
    // verdict on the request, and holding it would stall the client for the
    // whole window before releasing the same answer.
    if response
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .is_some()
    {
        return Some(Ok(()));
    }
    let candidate = response
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())?;
    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
        if gemini_reason_is_retryable(reason) {
            return Some(Err(format!(
                "{GEMINI_RETRY_MARKER}Gemini generation failed: {reason}"
            )));
        }
        // Any other terminal reason is this turn's answer, whether it carries
        // content or not: a content verdict (`SAFETY`, `RECITATION`), a token
        // limit (`MAX_TOKENS`), or a clean `STOP` that produced nothing. Holding
        // those would delay the client for the whole window and then release
        // the same bytes, and the decoder already renders each one correctly.
        return Some(Ok(()));
    }
    let parts = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array);
    for part in parts.into_iter().flatten() {
        if part.get("functionCall").is_some() {
            return Some(Ok(()));
        }
        let thought = part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !thought
            && part
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        {
            return Some(Ok(()));
        }
    }
    None
}

#[derive(Default)]
struct GeminiPreambleScanner {
    frames: SseFrameCursor,
    served: bool,
    terminal_failure: Option<String>,
}

impl GeminiPreambleScanner {
    fn advance(&mut self, buf: &[u8]) -> GeminiPreamble {
        // Every buffered frame is judged before the hold is released. The observed
        // failure arrives as a text fragment (`}`) in one frame and the terminal
        // `finishReason` in the next one of the same read: releasing on the
        // fragment alone would commit the very turn this gate exists to retry.
        while let Some(raw_frame) = self.frames.next(buf) {
            let frame = String::from_utf8_lossy(raw_frame);
            let data = extract_sse_data(&frame);
            let trimmed = data.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                // Unparseable payloads are not evidence of content, but they are
                // not evidence of an empty turn either: let the stream through.
                return GeminiPreamble::Served;
            };
            match gemini_frame_verdict(&value) {
                Some(Ok(())) => self.served = true,
                Some(Err(reason)) => self.terminal_failure = Some(reason),
                None => {}
            }
        }
        match self.terminal_failure.clone() {
            Some(reason) => GeminiPreamble::Failed(reason),
            None if self.served => GeminiPreamble::Served,
            None => GeminiPreamble::Pending,
        }
    }
}

#[allow(dead_code)]
fn classify_gemini_preamble(buf: &[u8]) -> GeminiPreamble {
    GeminiPreambleScanner::default().advance(buf)
}

/// Opens an Antigravity stream, holding back its preamble until the first
/// content-bearing frame. Gemini reports a degenerate generation as the
/// `finishReason` of an HTTP 200 stream that carries no output at all, and the
/// observed shape puts a stray text fragment in the frame *before* that reason.
/// Committing either to the client spends the one failover the request had,
/// because the relay contract forbids retrying after the first byte. Holding the
/// preamble turns those turns into an `Err` the relay can fail over on.
///
/// Only a retryable reason (`MALFORMED_FUNCTION_CALL`) triggers that: content
/// verdicts and token-limit stops are terminal answers and pass through, as does
/// an upstream error frame. On deadline, cap, or a served stream the buffered
/// bytes are released unchanged, so no content is ever dropped.
///
/// The gate is bounded by the first content-bearing frame, so a failure that
/// only surfaces after a long answer has begun still reaches the client as
/// before — the window is deliberately short to keep the first byte prompt.
pub async fn open_gemini_stream(
    resp: reqwest::Response,
    deadline: std::time::Duration,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    let (first, stream) = open_stream_until(resp, Protocol::Antigravity, until).await?;
    hold_gemini_preamble_until(first, stream, until).await
}

#[allow(dead_code)]
async fn hold_gemini_preamble(
    first: Bytes,
    stream: UpstreamStream,
    deadline: std::time::Duration,
) -> Result<(Bytes, UpstreamStream), String> {
    let until = tokio::time::Instant::now() + deadline;
    hold_gemini_preamble_until(first, stream, until).await
}

async fn hold_gemini_preamble_until(
    first: Bytes,
    mut stream: UpstreamStream,
    until: tokio::time::Instant,
) -> Result<(Bytes, UpstreamStream), String> {
    let mut buf = bytes::BytesMut::from(&first[..]);
    let mut scanner = GeminiPreambleScanner::default();
    loop {
        match scanner.advance(&buf) {
            GeminiPreamble::Served => return Ok((buf.freeze(), stream)),
            GeminiPreamble::Failed(reason) => return Err(reason),
            GeminiPreamble::Pending if buf.len() >= GEMINI_PREAMBLE_CAP => {
                return Ok((buf.freeze(), stream))
            }
            GeminiPreamble::Pending => {}
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            Ok(Some(Ok(chunk))) => buf.extend_from_slice(&chunk),
            Ok(Some(Err(err))) => return Err(err.to_string()),
            // End of stream before any decisive frame. The tail may still hold
            // the answer once its delimiter is supplied, so judge it first: a
            // content tail is served, a failure reason fails over, and only a
            // genuinely empty turn is truncated.
            Ok(None) => {
                buf.extend_from_slice(b"\n\n");
                return match scanner.advance(&buf) {
                    GeminiPreamble::Failed(reason) => Err(reason),
                    GeminiPreamble::Served => {
                        let ended: UpstreamStream = Box::pin(futures::stream::empty());
                        Ok((buf.freeze(), ended))
                    }
                    GeminiPreamble::Pending => {
                        Err("stream truncated before finish reason".to_string())
                    }
                };
            }
            Err(_) => return Ok((buf.freeze(), stream)),
        }
    }
}

/// The model id an upstream envelope declares as the one it actually served.
///
/// Codex answers `response.created`/`response.completed` with its own
/// `response.model`, and that value is authoritative: the backend may answer a
/// request for one id with a different one (its safety-buffering path answers
/// `gpt-6-astra` with the faster `gpt-6-luna` surface and announces that plan in
/// `x-codex-safety-buffering-faster-model`). Nothing in this gateway rewrites
/// that field, so it is the only place a caller can learn that the id it asked
/// for was not the id that ran.
pub fn served_codex_model(buf: &[u8]) -> Option<String> {
    for raw_line in buf.split(|&byte| byte == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if !matches!(
            value.get("type").and_then(Value::as_str),
            Some("response.created" | "response.completed" | "response.in_progress")
        ) {
            continue;
        }
        if let Some(model) = value
            .get("response")
            .and_then(|response| response.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            return Some(model.to_string());
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Codex,
    Antigravity,
    Anthropic,
    Kiro,
    KiroResponses,
    CommandCode,
    Cursor,
    Devin,
    /// A generic OpenAI chat-completions upstream. Only the reply shape
    /// differs from Codex: the request is already chat-shaped.
    Chat,
    /// Google AI Ultra plan endpoint, whose replies are `step.*` interactions.
    Interactions,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Anthropic => "anthropic",
            Self::Kiro => "kiro",
            Self::KiroResponses => "kiro-responses",
            Self::CommandCode => "command-code",
            Self::Cursor => "cursor",
            Self::Devin => "devin",
            Self::Chat => "chat",
            Self::Interactions => "interactions",
        }
    }
}

pub struct ProtocolSession {
    pub protocol: Protocol,
    pub cursor_reply: Option<tokio::sync::mpsc::Sender<Bytes>>,
    pub replay: Option<signature_ledger::ReplayScope>,
    /// Request-scoped Gemini tool-name codec. Names outside Gemini's identifier
    /// set are rewritten on the way out, so the same mapping must decode the
    /// reply or the client sees names it never sent.
    pub gemini_tool_names: Option<gemini::GeminiToolNames>,
}

struct ProtocolParser {
    sse: SseParser,
    gemini: Option<gemini::GeminiDecoder>,
    anthropic: Option<claude::AnthropicDecoder>,
    kiro: Option<kiro::KiroDecoder>,
    kiro_responses: Option<kiro::KiroResponsesDecoder>,
    command_code: Option<command_code::CommandCodeDecoder>,
    cursor: Option<cursor::CursorDecoder>,
    devin: Option<devin::DevinDecoder>,
    chat: Option<chat::ChatDecoder>,
    interactions: Option<google_ai_ultra::InteractionsDecoder>,
}

impl ProtocolParser {
    fn new(protocol: Protocol) -> Self {
        Self::with_cursor_reply(protocol, None)
    }

    /// Builds the parser a relayed reply is decoded with. An Antigravity
    /// upstream emits the `thoughtSignature` that must come back on the next
    /// turn, so the decoder writes it into the same scope the request was
    /// translated with.
    fn with_session(session: &ProtocolSession) -> Self {
        Self::with_session_parts(
            session.protocol,
            session.cursor_reply.clone(),
            session.replay.clone(),
            session.gemini_tool_names.clone(),
        )
    }

    fn with_cursor_reply(
        protocol: Protocol,
        cursor_reply: Option<tokio::sync::mpsc::Sender<Bytes>>,
    ) -> Self {
        Self::with_parts(protocol, cursor_reply, None)
    }

    fn with_parts(
        protocol: Protocol,
        cursor_reply: Option<tokio::sync::mpsc::Sender<Bytes>>,
        replay: Option<signature_ledger::ReplayScope>,
    ) -> Self {
        Self::with_session_parts(protocol, cursor_reply, replay, None)
    }

    fn with_session_parts(
        protocol: Protocol,
        cursor_reply: Option<tokio::sync::mpsc::Sender<Bytes>>,
        replay: Option<signature_ledger::ReplayScope>,
        gemini_tool_names: Option<gemini::GeminiToolNames>,
    ) -> Self {
        Self {
            sse: SseParser::default(),
            gemini: match protocol {
                Protocol::Codex => None,
                Protocol::Antigravity => Some({
                    let decoder = match replay {
                        Some(replay) => gemini::GeminiDecoder::with_replay(replay),
                        None => gemini::GeminiDecoder::new(),
                    };
                    match gemini_tool_names {
                        Some(names) => decoder.with_tool_names(names),
                        None => decoder,
                    }
                }),
                Protocol::Anthropic => None,
                Protocol::Kiro => None,
                Protocol::KiroResponses => None,
                Protocol::CommandCode => None,
                Protocol::Cursor => None,
                Protocol::Devin => None,
                Protocol::Chat => None,
                Protocol::Interactions => None,
            },
            anthropic: (protocol == Protocol::Anthropic).then(claude::AnthropicDecoder::new),
            kiro: (protocol == Protocol::Kiro).then(kiro::KiroDecoder::new),
            kiro_responses: (protocol == Protocol::KiroResponses)
                .then(kiro::KiroResponsesDecoder::new),
            command_code: (protocol == Protocol::CommandCode)
                .then(command_code::CommandCodeDecoder::new),
            cursor: (protocol == Protocol::Cursor).then(|| match cursor_reply {
                Some(sender) => cursor::CursorDecoder::with_reply_sender(sender),
                None => cursor::CursorDecoder::new(),
            }),
            devin: (protocol == Protocol::Devin).then(devin::DevinDecoder::new),
            chat: (protocol == Protocol::Chat).then(chat::ChatDecoder::new),
            interactions: (protocol == Protocol::Interactions)
                .then(google_ai_ultra::InteractionsDecoder::new),
        }
    }

    fn push(&mut self, chunk: &[u8], events: &mut Vec<CodexEvent>) {
        if let Some(decoder) = self.cursor.as_mut() {
            decoder.decode(chunk, events);
            return;
        }
        if let Some(decoder) = self.command_code.as_mut() {
            decoder.decode(chunk, events);
            return;
        }
        if let Some(decoder) = self.kiro.as_mut() {
            decoder.decode(chunk, events);
            return;
        }
        if let Some(decoder) = self.kiro_responses.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.push_raw_data(chunk, &mut frames);
            for frame in frames {
                decoder.decode_frame(&frame, events);
            }
            push_limit_failure(result, events);
            return;
        }
        if let Some(decoder) = self.devin.as_mut() {
            decoder.decode(chunk, events);
            return;
        }
        if let Some(decoder) = self.chat.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.push_raw_data(chunk, &mut frames);
            for frame in frames {
                decoder.decode_frame(&frame, events);
            }
            push_limit_failure(result, events);
            return;
        }
        if let Some(decoder) = self.interactions.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.push_raw_data(chunk, &mut frames);
            for frame in frames {
                decoder.decode(&frame, events);
            }
            push_limit_failure(result, events);
            return;
        }
        if let Some(decoder) = self.anthropic.as_mut() {
            let result = self
                .sse
                .push_frames(chunk, |frame| decoder.decode(frame, events));
            push_limit_failure(result, events);
            return;
        }
        match self.gemini.as_mut() {
            None => self.sse.push(chunk, events),
            Some(decoder) => {
                let mut frames = Vec::new();
                let result = self.sse.push_raw_data(chunk, &mut frames);
                for frame in frames {
                    decoder.decode(&frame, events);
                }
                push_limit_failure(result, events);
            }
        }
    }

    fn finish(&mut self, events: &mut Vec<CodexEvent>) {
        if let Some(decoder) = self.cursor.as_mut() {
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.command_code.as_mut() {
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.kiro.as_mut() {
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.kiro_responses.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.finish_raw_data(&mut frames);
            for frame in frames {
                decoder.decode_frame(&frame, events);
            }
            push_limit_failure(result, events);
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.devin.as_mut() {
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.chat.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.finish_raw_data(&mut frames);
            for frame in frames {
                decoder.decode_frame(&frame, events);
            }
            push_limit_failure(result, events);
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.interactions.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.finish_raw_data(&mut frames);
            for frame in frames {
                decoder.decode(&frame, events);
            }
            push_limit_failure(result, events);
            decoder.finish(events);
            return;
        }
        if let Some(decoder) = self.anthropic.as_mut() {
            let mut frames = Vec::new();
            let result = self.sse.finish_raw_data(&mut frames);
            for frame in frames {
                decoder.decode(&frame, events);
            }
            push_limit_failure(result, events);
            decoder.finish(events);
            return;
        }
        match self.gemini.as_mut() {
            None => self.sse.finish(events),
            Some(decoder) => {
                let mut frames = Vec::new();
                let result = self.sse.finish_raw_data(&mut frames);
                for frame in frames {
                    decoder.decode(&frame, events);
                }
                push_limit_failure(result, events);
                decoder.finish(events);
            }
        }
    }
}

/// Surfaces a raw SSE accumulation breach as a terminal failure event. The
/// parser never reports the same breach twice, so at most one `Failed` is
/// emitted per stream.
fn push_limit_failure(result: Result<(), events::SseLimitError>, events: &mut Vec<CodexEvent>) {
    if let Err(error) = result {
        events.push(CodexEvent::Failed {
            message: error.message().to_string(),
        });
    }
}

// Only the elapsed upstream poll is charged; downstream pulls and generated
// ticks do not consume or reset the silence budget.
fn remaining_upstream_budget(
    remaining: std::time::Duration,
    upstream_wait: std::time::Duration,
    received_chunk: bool,
) -> std::time::Duration {
    if received_chunk {
        STREAM_UPSTREAM_SILENCE_BUDGET
    } else {
        remaining.saturating_sub(upstream_wait)
    }
}

struct TranslateState {
    upstream: UpstreamStream,
    parser: ProtocolParser,
    renderer: StreamRenderer,
    pending: VecDeque<Bytes>,
    drained: bool,
    last_emit: std::time::Instant,
    upstream_budget: std::time::Duration,
}

/// Streaming surfaces differ per client protocol: OpenAI chunk objects versus
/// Gemini `candidates` envelopes. Upstream parsing is shared.
enum StreamRenderer {
    OpenAi(Box<ChunkRenderer>),
    Gemini(Box<GeminiChunkRenderer>),
    Anthropic(Box<claude::AnthropicStreamRenderer>),
    Responses(Box<responses::ResponsesStreamRenderer>),
}

impl StreamRenderer {
    fn render(&mut self, event: CodexEvent) -> Vec<Bytes> {
        match self {
            Self::OpenAi(r) => r.render(event),
            Self::Gemini(r) => r.render(event),
            Self::Anthropic(r) => r.render(event),
            Self::Responses(r) => r.render(event),
        }
    }

    fn close_unterminated(&mut self) -> Vec<Bytes> {
        match self {
            Self::OpenAi(r) => r.close_unterminated(),
            Self::Gemini(r) => r.close_unterminated(),
            Self::Anthropic(r) => r.close_unterminated(),
            Self::Responses(r) => r.close_unterminated(),
        }
    }

    fn terminated(&self) -> bool {
        match self {
            Self::OpenAi(r) => r.terminated(),
            Self::Gemini(r) => r.terminated(),
            Self::Anthropic(r) => r.terminated(),
            Self::Responses(r) => r.terminated(),
        }
    }

    fn open(&mut self) -> Vec<Bytes> {
        match self {
            Self::OpenAi(renderer) => renderer.open(),
            _ => Vec::new(),
        }
    }

    fn tick(&mut self) -> Bytes {
        match self {
            Self::OpenAi(renderer) => renderer.tick(),
            Self::Anthropic(renderer) => renderer.tick(),
            Self::Gemini(_) | Self::Responses(_) => Bytes::from_static(b": keepalive\n\n"),
        }
    }
}

pub struct StreamingBodyParams {
    pub first: Bytes,
    pub upstream: UpstreamStream,
    pub model: String,
    pub created: i64,
    pub include_usage: bool,
    pub shape: ReplyShape,
    pub session: ProtocolSession,
    pub upstream_capture: Option<Arc<std::sync::Mutex<Option<crate::usage::ResponseTokenUsage>>>>,
    pub devin_outcome: Option<Arc<std::sync::Mutex<Option<devin::DevinOutcome>>>>,
}

pub fn streaming_body(params: StreamingBodyParams) -> Body {
    let StreamingBodyParams {
        first,
        upstream,
        model,
        created,
        include_usage,
        shape,
        session,
        upstream_capture,
        devin_outcome,
    } = params;
    let parser = ProtocolParser::with_session(&session);
    let renderer = match shape {
        ReplyShape::Gemini => StreamRenderer::Gemini(Box::new(match session.replay {
            Some(replay) => GeminiChunkRenderer::with_replay(model, created, replay),
            None => GeminiChunkRenderer::new(model, created),
        })),
        ReplyShape::Anthropic => StreamRenderer::Anthropic(Box::new(
            claude::AnthropicStreamRenderer::new(model, created),
        )),
        ReplyShape::Responses => StreamRenderer::Responses(Box::new(
            responses::ResponsesStreamRenderer::new(model, created),
        )),
        _ => StreamRenderer::OpenAi(Box::new(ChunkRenderer::new(model, created, include_usage))),
    };
    let mut state = TranslateState {
        upstream,
        parser,
        renderer,
        pending: VecDeque::new(),
        drained: false,
        last_emit: std::time::Instant::now(),
        upstream_budget: STREAM_UPSTREAM_SILENCE_BUDGET,
    };
    let mut events = Vec::new();
    state.parser.push(&first, &mut events);
    for event in events {
        handle_stream_event(event, &mut state, upstream_capture.as_ref());
    }
    if session.protocol == Protocol::Cursor && state.pending.is_empty() {
        state.pending.extend(state.renderer.open());
    }

    Body::from_stream(futures::stream::unfold(
        (state, upstream_capture, devin_outcome),
        |(mut state, upstream_capture, devin_outcome)| async move {
            loop {
                if let Some(frame) = state.pending.pop_front() {
                    if !frame.is_empty() {
                        state.last_emit = std::time::Instant::now();
                    }
                    return Some((
                        Ok::<Bytes, std::io::Error>(frame),
                        (state, upstream_capture, devin_outcome),
                    ));
                }
                if state.drained || state.renderer.terminated() {
                    capture_devin_outcome(&state.parser, devin_outcome.as_ref());
                    return None;
                }
                if state.last_emit.elapsed() >= STREAM_IDLE_TICK {
                    let frame = state.renderer.tick();
                    state.last_emit = std::time::Instant::now();
                    if !frame.is_empty() {
                        state.pending.push_back(frame);
                    }
                    continue;
                }
                let poll_budget = STREAM_IDLE_TICK.min(state.upstream_budget);
                let poll_started = std::time::Instant::now();
                let next = tokio::time::timeout(poll_budget, state.upstream.next()).await;
                state.upstream_budget = remaining_upstream_budget(
                    state.upstream_budget,
                    poll_started.elapsed(),
                    matches!(&next, Ok(Some(Ok(_)))),
                );
                let next = match next {
                    Ok(item) => item,
                    Err(_) => {
                        if state.upstream_budget.is_zero() {
                            state.drained = true;
                            state.upstream = Box::pin(futures::stream::empty());
                            state.pending.extend(error_frames(
                                &mut state.renderer,
                                "upstream stall timeout",
                            ));
                            continue;
                        }
                        let frame = state.renderer.tick();
                        state.last_emit = std::time::Instant::now();
                        if !frame.is_empty() {
                            state.pending.push_back(frame);
                        }
                        continue;
                    }
                };
                match next {
                    Some(Ok(chunk)) => {
                        let mut events = Vec::new();
                        state.parser.push(&chunk, &mut events);
                        for event in events {
                            handle_stream_event(event, &mut state, upstream_capture.as_ref());
                        }
                    }
                    Some(Err(err)) => {
                        state.drained = true;
                        state
                            .pending
                            .extend(error_frames(&mut state.renderer, &err.to_string()));
                        capture_devin_outcome(&state.parser, devin_outcome.as_ref());
                    }
                    None => {
                        state.drained = true;
                        let mut events = Vec::new();
                        state.parser.finish(&mut events);
                        for event in events {
                            handle_stream_event(event, &mut state, upstream_capture.as_ref());
                        }
                        state.pending.extend(state.renderer.close_unterminated());
                        capture_devin_outcome(&state.parser, devin_outcome.as_ref());
                    }
                }
            }
        },
    ))
}

fn capture_devin_outcome(
    parser: &ProtocolParser,
    devin_outcome: Option<&Arc<std::sync::Mutex<Option<devin::DevinOutcome>>>>,
) {
    if let (Some(target), Some(devin)) = (devin_outcome, parser.devin.as_ref()) {
        *target.lock().unwrap_or_else(|p| p.into_inner()) = Some(devin.outcome().clone());
    }
}

fn handle_stream_event(
    event: CodexEvent,
    state: &mut TranslateState,
    upstream_capture: Option<&Arc<std::sync::Mutex<Option<crate::usage::ResponseTokenUsage>>>>,
) {
    if state.renderer.terminated() {
        return;
    }
    capture_stream_usage(&event, upstream_capture);
    state.pending.extend(state.renderer.render(event));
}

fn capture_stream_usage(
    event: &CodexEvent,
    capture: Option<&Arc<std::sync::Mutex<Option<crate::usage::ResponseTokenUsage>>>>,
) {
    let (Some(capture), CodexEvent::Completed { usage: Some(usage) }) = (capture, event) else {
        return;
    };
    *capture
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(crate::usage::ResponseTokenUsage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_input_tokens: usage.cached_tokens,
            cached_input_tokens_known: usage.cached_tokens_known,
            cache_write_tokens: usage.cache_write_tokens,
            cache_write_tokens_known: usage.cache_write_tokens_known,
            reasoning_tokens: usage.reasoning_tokens,
        });
}

pub async fn collect_stream_with_replies(
    first: Bytes,
    mut stream: UpstreamStream,
    session: ProtocolSession,
) -> Result<
    (
        Vec<u8>,
        Option<crate::usage::ResponseTokenUsage>,
        Option<devin::DevinOutcome>,
    ),
    String,
> {
    let mut parser = ProtocolParser::with_session(&session);
    let mut raw = Vec::new();
    let mut usage: Option<crate::usage::ResponseTokenUsage> = None;
    // Only the events of the chunk under hand are retained. `raw` is the
    // bounded source of truth, so keeping a second, whole-stream copy of the
    // parsed events would double the retained memory for no benefit.
    let mut events = Vec::new();
    extend_nonstream_bounded(&mut raw, &first)?;
    parser.push(&first, &mut events);
    let mut failed = record_collected_events(&mut events, &mut usage);
    while !failed {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk.map_err(|e| e.to_string())?;
        extend_nonstream_bounded(&mut raw, &chunk)?;
        parser.push(&chunk, &mut events);
        failed = record_collected_events(&mut events, &mut usage);
    }
    // A terminal failure stops the read and drops the upstream instead of
    // consuming the remaining body forever; `finish` is skipped so no
    // `Completed` is published after the failure.
    if !failed {
        parser.finish(&mut events);
        record_collected_events(&mut events, &mut usage);
    }
    let devin_outcome = parser.devin.as_ref().map(|d| d.outcome().clone());
    Ok((raw, usage, devin_outcome))
}

/// Records the latest completion usage and reports whether a terminal failure
/// was observed. Draining the per-chunk events each call keeps the collector
/// from retaining a whole-stream copy of the parsed data.
fn record_collected_events(
    events: &mut Vec<CodexEvent>,
    usage: &mut Option<crate::usage::ResponseTokenUsage>,
) -> bool {
    let mut failed = false;
    for event in events.drain(..) {
        match event {
            CodexEvent::Completed {
                usage: Some(completed),
            } => {
                *usage = Some(crate::usage::ResponseTokenUsage {
                    input_tokens: completed.prompt_tokens,
                    output_tokens: completed.completion_tokens,
                    cached_input_tokens: completed.cached_tokens,
                    cached_input_tokens_known: completed.cached_tokens_known,
                    cache_write_tokens: completed.cache_write_tokens,
                    cache_write_tokens_known: completed.cache_write_tokens_known,
                    reasoning_tokens: completed.reasoning_tokens,
                });
            }
            CodexEvent::Failed { .. } => failed = true,
            _ => {}
        }
    }
    failed
}

fn error_frames(renderer: &mut StreamRenderer, message: &str) -> Vec<Bytes> {
    if renderer.terminated() {
        return Vec::new();
    }
    renderer.render(CodexEvent::Failed {
        message: message.to_string(),
    })
}

/// Client-visible JSON shape for a non-streaming reply. The upstream parsing is
/// identical for all three; only the final envelope differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyShape {
    Chat,
    TextCompletion,
    Gemini,
    Anthropic,
    Responses,
}

pub fn aggregate(
    raw: &[u8],
    model: String,
    created: i64,
    protocol: Protocol,
    shape: ReplyShape,
) -> Result<Value, String> {
    // One response in, one response out: the ledger exists only for this call,
    // so a signature that arrived on the body is re-emitted on it (the Gemini
    // shape needs it back on the functionCall) without outliving the aggregate.
    let replay = signature_ledger::SignatureLedger::in_memory().scope(&model, "");
    let mut parser = ProtocolParser::with_parts(protocol, None, Some(replay.clone()));
    let mut events = Vec::new();
    parser.push(raw, &mut events);
    parser.finish(&mut events);

    let mut aggregator = Aggregator::new(model, created).with_replay(replay);
    if !matches!(shape, ReplyShape::Gemini | ReplyShape::Responses) {
        aggregator = aggregator.without_native_events();
    }
    for event in events {
        aggregator.push(event);
    }
    match aggregator.failure() {
        Some(message) => Err(message.to_string()),
        None => match shape {
            ReplyShape::Chat => Ok(aggregator.into_completion()),
            ReplyShape::TextCompletion => Ok(aggregator.into_text_completion()),
            ReplyShape::Gemini => aggregator.into_gemini(),
            ReplyShape::Anthropic => Ok(aggregator.into_completion()),
            ReplyShape::Responses => aggregator.into_responses(),
        },
    }
}

pub fn anthropic_response(
    raw: &[u8],
    model: &str,
    created: i64,
    protocol: Protocol,
    stream: bool,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;

    let mut parser = ProtocolParser::new(protocol);
    let mut events = Vec::new();
    parser.push(raw, &mut events);
    parser.finish(&mut events);

    for event in &events {
        if let CodexEvent::Failed { message } = event {
            return (
                StatusCode::BAD_GATEWAY,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": message,
                    }
                })
                .to_string(),
            )
                .into_response();
        }
    }

    let id = format!("msg_{created}");

    if stream {
        let (frames, _) = claude::render_anthropic_stream(&events, &id, model);
        let body = frames.concat();
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            body,
        )
            .into_response();
    }

    let mut text = String::new();
    let mut thinking_text = String::new();
    let mut usage: Option<events::Usage> = None;
    let mut tool_calls_by_index: std::collections::BTreeMap<u64, (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut finish = "stop";
    let mut reasoning_signature: Option<String> = None;

    for event in events {
        match event {
            CodexEvent::TextDelta(t) => text.push_str(&t),
            CodexEvent::ReasoningDelta(r) => thinking_text.push_str(&r),
            CodexEvent::ReasoningSignature(sig) => reasoning_signature = Some(sig),
            CodexEvent::Completed { usage: u } => usage = u,
            CodexEvent::OutputLimitReached => finish = "length",
            CodexEvent::ToolCallBegin {
                call_id,
                name,
                output_index,
            } => {
                if finish != "length" {
                    finish = "tool_calls";
                }
                tool_calls_by_index.insert(output_index, (call_id, name, String::new()));
            }
            CodexEvent::ToolArgsDelta {
                delta,
                output_index,
            } => {
                if let Some(tool) = tool_calls_by_index.get_mut(&output_index) {
                    tool.2.push_str(&delta);
                } else if let Some(last) = tool_calls_by_index.values_mut().last() {
                    last.2.push_str(&delta);
                }
            }
            _ => {}
        }
    }

    let tool_calls: Vec<(String, String, String)> = tool_calls_by_index.into_values().collect();

    let payload = claude::messages_payload_full(
        &id,
        model,
        &text,
        &tool_calls,
        finish,
        usage.as_ref(),
        if thinking_text.is_empty() {
            None
        } else {
            Some(&thinking_text)
        },
        reasoning_signature.as_deref(),
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response()
}

pub fn error_stream_body(message: &str) -> Body {
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(b"data: ");
    let payload = json!({"error": {"message": message, "type": "upstream_error"}});
    if serde_json::to_writer(&mut buf, &payload).is_ok() {
        buf.extend_from_slice(b"\n\n");
        buf.extend_from_slice(DONE_FRAME);
    }
    Body::from(buf)
}

#[cfg(test)]
mod bounded_stream_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    /// A source that counts its polls and records its own drop, so a body that
    /// keeps consuming after a terminal failure is directly observable.
    struct CountingSource {
        chunks: VecDeque<Bytes>,
        polls: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
    }

    impl Stream for CountingSource {
        type Item = reqwest::Result<Bytes>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            match self.chunks.pop_front() {
                Some(chunk) => Poll::Ready(Some(Ok(chunk))),
                None => Poll::Ready(None),
            }
        }
    }

    impl Drop for CountingSource {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Drives a `streaming_body` that must terminate on its very first chunk,
    /// returning the rendered body text plus the source's poll and drop counts.
    async fn drain_after_terminal_first(
        first: Bytes,
        protocol: Protocol,
    ) -> (String, usize, usize) {
        let polls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let source = CountingSource {
            chunks: VecDeque::from(vec![Bytes::from_static(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"late\"}\n\n",
            )]),
            polls: Arc::clone(&polls),
            drops: Arc::clone(&drops),
        };
        let body = streaming_body(StreamingBodyParams {
            first,
            upstream: Box::pin(source),
            model: "fixture".into(),
            created: 0,
            include_usage: false,
            shape: ReplyShape::Chat,
            session: ProtocolSession {
                protocol,
                cursor_reply: None,
                replay: None,
                gemini_tool_names: None,
            },
            upstream_capture: None,
            devin_outcome: None,
        });
        let collected = http_body_util::BodyExt::collect(body).await.unwrap();
        (
            String::from_utf8_lossy(&collected.to_bytes()).to_string(),
            polls.load(Ordering::SeqCst),
            drops.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn an_sse_limit_failure_stops_polling_and_drops_the_upstream() {
        let (text, polls, drops) = drain_after_terminal_first(
            Bytes::from(vec![b'a'; events::MAX_SSE_LINE_BYTES + 1]),
            Protocol::Codex,
        )
        .await;
        assert!(
            text.contains("size limit"),
            "expected a terminal failure frame: {text}"
        );
        assert_eq!(
            polls, 0,
            "the upstream must not be polled after the limit failure"
        );
        assert_eq!(
            drops, 1,
            "the upstream must be dropped when the stream ends"
        );
    }

    #[tokio::test]
    async fn a_kiro_frame_limit_failure_stops_polling_and_drops_the_upstream() {
        let mut prelude = (kiro::MAX_KIRO_FRAME_BYTES as u32 + 1)
            .to_be_bytes()
            .to_vec();
        prelude.extend_from_slice(&0u32.to_be_bytes());
        prelude.extend_from_slice(&0u32.to_be_bytes());
        let (text, polls, drops) =
            drain_after_terminal_first(Bytes::from(prelude), Protocol::Kiro).await;
        assert!(
            text.contains("error"),
            "expected a terminal error frame: {text}"
        );
        assert_eq!(
            polls, 0,
            "the upstream must not be polled after the frame limit"
        );
        assert_eq!(
            drops, 1,
            "the upstream must be dropped when the stream ends"
        );
    }

    #[tokio::test]
    async fn a_cursor_frame_limit_failure_stops_polling_and_drops_the_upstream() {
        let mut prelude = vec![0u8];
        prelude.extend_from_slice(&(cursor::MAX_CURSOR_FRAME_BYTES as u32 + 1).to_be_bytes());
        let (text, polls, drops) =
            drain_after_terminal_first(Bytes::from(prelude), Protocol::Cursor).await;
        assert!(
            text.contains("error"),
            "expected a terminal error frame: {text}"
        );
        assert_eq!(
            polls, 0,
            "the upstream must not be polled after the frame limit"
        );
        assert_eq!(
            drops, 1,
            "the upstream must be dropped when the stream ends"
        );
    }

    fn chunks(parts: &[&'static str]) -> UpstreamStream {
        let items: Vec<reqwest::Result<Bytes>> = parts
            .iter()
            .map(|p| Ok(Bytes::from_static(p.as_bytes())))
            .collect();
        Box::pin(futures::stream::iter(items))
    }

    const MESSAGE_START: &str =
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n";

    #[tokio::test]
    async fn a_200_stream_that_opens_with_a_rate_limit_error_fails_over() {
        let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"This request would exceed your account's rate limit. Please try again later.\"}}\n\n";
        let result = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[error]),
            std::time::Duration::from_secs(5),
            false,
        )
        .await;
        let reason = result.err().expect("rate-limit preamble must fail over");
        assert!(reason.starts_with("resource_exhausted: "), "{reason}");
        assert!(reason.contains("rate limit"), "{reason}");
    }

    #[tokio::test]
    async fn a_served_stream_releases_every_buffered_byte_in_order() {
        let block =
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0}\n\n";
        let tail = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (first, mut rest) = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[block, tail]),
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .expect("served stream");
        assert_eq!(first, Bytes::from(format!("{MESSAGE_START}{block}")));
        assert_eq!(
            rest.next().await.unwrap().unwrap(),
            Bytes::from_static(tail.as_bytes())
        );
        assert!(rest.next().await.is_none());
    }

    #[tokio::test]
    async fn a_request_shaped_stream_error_is_passed_through_not_failed_over() {
        let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad\"}}\n\n";
        let (first, _) = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[error]),
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .expect("request errors reach the client verbatim");
        assert!(first.ends_with(error.as_bytes()));
    }

    #[tokio::test]
    async fn an_early_request_denial_is_not_served_as_a_success() {
        for kind in ["permission_error", "invalid_request_error"] {
            let error = format!(
                "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"Request not allowed\"}}}}\n\n"
            );
            let result = hold_anthropic_preamble(
                Bytes::from(error),
                chunks(&[]),
                std::time::Duration::from_secs(5),
                false,
            )
            .await;
            assert_eq!(
                result.err().expect("denial must reach the failover path"),
                "permission_denied: Request not allowed"
            );
        }
    }

    #[tokio::test]
    async fn a_message_that_stops_after_thinking_alone_fails_over() {
        let frames = [
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hm\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":96}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ];
        let reason = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&frames),
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .err()
        .expect("an empty finish must reach the failover path");
        assert!(reason.starts_with("unavailable: "), "{reason}");
        assert!(reason.contains("stop_reason=end_turn"), "{reason}");
    }

    #[tokio::test]
    async fn a_deterministic_empty_stop_is_served_not_failed_over() {
        for reason in ["refusal", "max_tokens", "pause_turn"] {
            let delta = format!(
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{}}}}\n\n"
            );
            let stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
            let (first, mut rest) = hold_anthropic_preamble(
                Bytes::from_static(MESSAGE_START.as_bytes()),
                chunks(&[&*Box::leak(delta.clone().into_boxed_str()), stop]),
                std::time::Duration::from_secs(5),
                false,
            )
            .await
            .unwrap_or_else(|err| panic!("{reason} must reach the client, got {err}"));
            assert_eq!(first, Bytes::from(format!("{MESSAGE_START}{delta}")));
            assert_eq!(
                rest.next().await.unwrap().unwrap(),
                Bytes::from_static(stop.as_bytes())
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_before_output_asks_for_one_resend() {
        let thinking = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n";
        let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"category\":\"cyber\"}},\"usage\":{}}\n\n";
        let reason = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[thinking, delta]),
            std::time::Duration::from_secs(5),
            true,
        )
        .await
        .err()
        .expect("a pre-output refusal must not be served while a resend is allowed");
        let details: Value = serde_json::from_str(refusal_retry_reason(&reason).unwrap()).unwrap();
        assert_eq!(details, json!({"category": "cyber"}));

        // Text already shown keeps the refusal on the served stream.
        let text = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let served = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[text, delta]),
            std::time::Duration::from_secs(5),
            true,
        )
        .await;
        assert!(served.is_ok());
    }

    #[test]
    fn codex_content_filter_and_length_finishes_are_answers() {
        for finish in ["content_filter", "length"] {
            let buf = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]})
            );
            assert!(
                matches!(
                    classify_codex_preamble(buf.as_bytes()),
                    CodexPreamble::Served
                ),
                "{finish} must be served"
            );
        }
        let buf = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
        );
        assert!(matches!(
            classify_codex_preamble(buf.as_bytes()),
            CodexPreamble::Empty
        ));
    }

    #[tokio::test]
    async fn a_stream_that_ends_without_any_content_fails_over() {
        let reason = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[]),
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .err()
        .expect("a bare message_start must not be served");
        assert!(reason.starts_with("unavailable: "), "{reason}");
    }

    #[tokio::test]
    async fn thinking_followed_by_text_is_released_whole() {
        let thinking = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n";
        let text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"answer\"}}\n\n";
        let tail = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (first, mut rest) = hold_anthropic_preamble(
            Bytes::from_static(MESSAGE_START.as_bytes()),
            chunks(&[thinking, text, tail]),
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .expect("text after thinking is a served answer");
        assert_eq!(
            first,
            Bytes::from(format!("{MESSAGE_START}{thinking}{text}"))
        );
        assert_eq!(
            rest.next().await.unwrap().unwrap(),
            Bytes::from_static(tail.as_bytes())
        );
    }

    #[test]
    fn responses_and_gemini_idle_tick_is_complete_comment() {
        for mut renderer in [
            StreamRenderer::Responses(Box::new(responses::ResponsesStreamRenderer::new(
                "fixture".into(),
                0,
            ))),
            StreamRenderer::Gemini(Box::new(GeminiChunkRenderer::new("fixture".into(), 0))),
        ] {
            assert!(!renderer.terminated());
            assert_eq!(renderer.tick(), Bytes::from_static(b": keepalive\n\n"));
            assert!(!renderer.terminated());
            assert_eq!(renderer.tick(), Bytes::from_static(b": keepalive\n\n"));
        }
    }

    #[tokio::test]
    async fn anthropic_empty_text_preamble_remains_retryable() {
        for content in [
            json!({"type":"content_block_start","content_block":{"type":"text"}}),
            json!({"type":"content_block_start","content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta"}}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":""}}),
        ] {
            let first = Bytes::from(format!("{MESSAGE_START}data: {content}\n\n"));
            assert!(matches!(
                classify_anthropic_preamble(&first),
                AnthropicPreamble::Pending
            ));
            for (terminal, expected_code) in [
                (json!({"type":"message_stop"}), "unavailable:"),
                (
                    json!({"type":"error","error":{"type":"rate_limit_error","message":"limited"}}),
                    "resource_exhausted:",
                ),
            ] {
                let (send, receive) = tokio::sync::oneshot::channel();
                let source: UpstreamStream = Box::pin(futures::stream::once(async move {
                    Ok(receive.await.expect("terminal gate"))
                }));
                let preamble = hold_anthropic_preamble(
                    first.clone(),
                    source,
                    std::time::Duration::from_secs(5),
                    false,
                );
                tokio::pin!(preamble);
                assert!(futures::poll!(&mut preamble).is_pending());
                send.send(Bytes::from(format!("data: {terminal}\n\n")))
                    .expect("preamble must still be waiting");
                let reason = preamble.await.err().expect("empty text must be retryable");
                assert!(reason.starts_with(expected_code), "{reason}");
            }
        }
    }

    #[tokio::test]
    async fn anthropic_nonempty_text_releases_preamble() {
        for content in [
            json!({"type":"content_block_start","content_block":{"type":"text","text":"answer"}}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"answer"}}),
        ] {
            let first = Bytes::from(format!("{MESSAGE_START}data: {content}\n\n"));
            let source: UpstreamStream = Box::pin(futures::stream::pending());
            let preamble = hold_anthropic_preamble(
                first.clone(),
                source,
                std::time::Duration::from_secs(5),
                false,
            );
            tokio::pin!(preamble);
            match futures::poll!(&mut preamble) {
                Poll::Ready(Ok((buffered, _))) => assert_eq!(buffered, first),
                _ => panic!("nonempty text must release without another upstream poll"),
            }
        }
    }

    #[test]
    fn translate_stall_budget_accounts_only_upstream_wait() {
        use std::time::Duration;

        let remaining =
            remaining_upstream_budget(STREAM_UPSTREAM_SILENCE_BUDGET, STREAM_IDLE_TICK, false);
        assert_eq!(remaining, Duration::from_secs(285));
        // Downstream backpressure and tick generation supply no upstream wait.
        assert_eq!(
            remaining_upstream_budget(remaining, Duration::ZERO, false),
            remaining
        );
        assert_eq!(
            remaining_upstream_budget(remaining, Duration::from_secs(1), true),
            STREAM_UPSTREAM_SILENCE_BUDGET
        );
        assert_eq!(
            remaining_upstream_budget(remaining, Duration::from_secs(285), false),
            Duration::ZERO
        );
        assert_eq!(
            remaining_upstream_budget(remaining, Duration::from_secs(600), false),
            Duration::ZERO
        );
        assert_eq!(
            STREAM_IDLE_TICK.min(Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn bounded_nonstream_append_allows_exactly_the_cap() {
        let mut raw = vec![0u8; MAX_NONSTREAM_RESPONSE_BYTES - 3];
        assert!(extend_nonstream_bounded(&mut raw, &[1, 2, 3]).is_ok());
        assert_eq!(raw.len(), MAX_NONSTREAM_RESPONSE_BYTES);
    }

    #[test]
    fn bounded_nonstream_append_enforces_the_cap() {
        let mut raw = vec![0u8; MAX_NONSTREAM_RESPONSE_BYTES];
        let error = extend_nonstream_bounded(&mut raw, &[1]).unwrap_err();
        assert!(error.contains("limit"), "{error}");
        assert_eq!(raw.len(), MAX_NONSTREAM_RESPONSE_BYTES);
    }
}

#[cfg(test)]
mod chat_parser_tests {
    use super::*;

    fn gemini_chunks(parts: &[&'static str]) -> UpstreamStream {
        let items: Vec<reqwest::Result<Bytes>> = parts
            .iter()
            .map(|part| Ok(Bytes::from_static(part.as_bytes())))
            .collect();
        Box::pin(futures::stream::iter(items))
    }

    /// The failure this gate exists for: Gemini answers 200 with a stream that
    /// carries no output at all and reports `MALFORMED_FUNCTION_CALL`. Before
    /// the hold, the relay had already committed the first byte, so the client
    /// got a terminal error on a turn another account could have served.
    #[tokio::test]
    async fn a_malformed_function_call_preamble_fails_over() {
        let frame = "data: {\"candidates\":[{\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n";
        let result = hold_gemini_preamble(
            Bytes::from_static(frame.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await;
        let reason = result.err().expect("a malformed call must retry");
        assert_eq!(
            gemini_retry_reason(&reason),
            Some("Gemini generation failed: MALFORMED_FUNCTION_CALL")
        );
    }

    /// The marker is what tells the relay to retry in place instead of walking
    /// the pool. A content verdict must never carry it.
    #[test]
    fn only_a_degenerate_generation_carries_the_retry_marker() {
        assert_eq!(gemini_retry_reason("upstream exploded"), None);
        assert_eq!(
            gemini_retry_reason("gemini_retry: Gemini generation failed: MALFORMED_FUNCTION_CALL"),
            Some("Gemini generation failed: MALFORMED_FUNCTION_CALL")
        );
    }

    /// A failure reason split across chunks must still be caught before commit.
    /// The split lands mid-frame, which is what a TCP chunk boundary does: the
    /// buffered prefix carries no newline, so the frame is only judged once its
    /// delimiter arrives.
    #[tokio::test]
    async fn a_failure_reason_arriving_in_a_later_chunk_still_fails_over() {
        let result = hold_gemini_preamble(
            Bytes::from_static(b"data: {\"candidates\":[{"),
            gemini_chunks(&["\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n"]),
            std::time::Duration::from_secs(5),
        )
        .await;
        let reason = result.err().expect("a malformed call must fail over");
        assert!(reason.contains("MALFORMED_FUNCTION_CALL"), "{reason}");
    }

    /// A content verdict is deterministic for the request, so retrying it only
    /// walks the pool, records a failure streak on healthy accounts, and ends
    /// with the same answer. It must reach the client through the decoder as a
    /// content-filter stop, exactly as it did before this gate existed.
    #[tokio::test]
    async fn content_verdicts_are_passed_through_not_failed_over() {
        for reason in [
            "SAFETY",
            "PROHIBITED_CONTENT",
            "RECITATION",
            "SPII",
            "BLOCKLIST",
        ] {
            let frame = format!("data: {{\"candidates\":[{{\"finishReason\":\"{reason}\"}}]}}\n\n");
            let (first, _) = hold_gemini_preamble(
                Bytes::from(frame.clone()),
                gemini_chunks(&[]),
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap_or_else(|error| panic!("{reason} must not fail over: {error}"));
            assert_eq!(first, Bytes::from(frame), "{reason} must pass through");
        }
    }

    /// The exact shape observed in production on 2026-11-21: the turn streamed
    /// a one-character text fragment and then reported
    /// `MALFORMED_FUNCTION_CALL`. Releasing the hold on the fragment would hand
    /// the client the broken turn this gate exists to retry, so a terminal
    /// failure anywhere in the buffered window wins over content.
    #[tokio::test]
    async fn a_text_fragment_before_a_failure_reason_still_fails_over() {
        let fragment = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"}\"}]}}]}\n\n";
        let failure = "data: {\"candidates\":[{\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n";
        let result = hold_gemini_preamble(
            Bytes::from(format!("{fragment}{failure}")),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await;
        let reason = result.err().expect("a malformed call must retry");
        assert_eq!(
            gemini_retry_reason(&reason),
            Some("Gemini generation failed: MALFORMED_FUNCTION_CALL")
        );
    }

    /// A thinking prelude alone is not an answer, so it must not release the
    /// hold; the real text behind it must.
    #[tokio::test]
    async fn a_thinking_prelude_keeps_the_hold_until_real_text_arrives() {
        let thought = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"pondering\",\"thought\":true}]}}]}\n\n";
        let text = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"answer\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let (first, mut rest) = hold_gemini_preamble(
            Bytes::from_static(thought.as_bytes()),
            gemini_chunks(&[text]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("served stream");
        assert_eq!(first, Bytes::from(format!("{thought}{text}")));
        assert!(rest.next().await.is_none());
    }

    /// A tool call is deliverable output; the hold must release immediately so
    /// the client is never delayed behind a preamble it does not need.
    #[tokio::test]
    async fn a_tool_call_preamble_releases_the_stream_unchanged() {
        let call = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"bash\",\"args\":{}}}]}}]}\n\n";
        let (first, _) = hold_gemini_preamble(
            Bytes::from_static(call.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("a tool call is content");
        assert_eq!(first, Bytes::from_static(call.as_bytes()));
    }

    /// An upstream `error` frame is the stream's answer: it must reach the
    /// client through the existing decoder instead of being flattened into a
    /// failover, or real rate limits would retry the whole pool.
    #[tokio::test]
    async fn an_explicit_error_frame_is_passed_through_not_failed_over() {
        let error = "data: {\"error\":{\"message\":\"upstream busy\"}}\n\n";
        let (first, _) = hold_gemini_preamble(
            Bytes::from_static(error.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("explicit errors reach the client verbatim");
        assert_eq!(first, Bytes::from_static(error.as_bytes()));
    }

    /// A token-limit stop is a legitimate terminal answer, not a failure: it
    /// must reach the decoder as `length` instead of being held and then
    /// reported as truncation.
    #[tokio::test]
    async fn a_token_limit_stop_is_passed_through_not_failed_over() {
        let frame = "data: {\"candidates\":[{\"finishReason\":\"MAX_TOKENS\"}]}\n\n";
        let (first, _) = hold_gemini_preamble(
            Bytes::from_static(frame.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("a token limit is not a transport failure");
        assert_eq!(first, Bytes::from_static(frame.as_bytes()));
    }

    /// A prompt-level block has no candidate at all. Holding it would stall the
    /// client for the whole window before releasing the same deterministic
    /// answer, so it must pass straight through.
    #[tokio::test]
    async fn a_prompt_level_block_is_passed_through_not_held() {
        let frame = "data: {\"promptFeedback\":{\"blockReason\":\"PROHIBITED_CONTENT\"}}\n\n";
        let (first, _) = hold_gemini_preamble(
            Bytes::from_static(frame.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("a prompt block is the request's answer");
        assert_eq!(first, Bytes::from_static(frame.as_bytes()));
    }

    /// A stream that closes with its answer still in an unterminated tail frame
    /// must be served, not reported as truncation.
    #[tokio::test]
    async fn a_content_tail_without_a_trailing_delimiter_is_served() {
        let tail = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"done\"}]}}]}";
        let (first, _) = hold_gemini_preamble(
            Bytes::from_static(tail.as_bytes()),
            gemini_chunks(&[]),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("a content tail is an answer");
        assert!(first.starts_with(tail.as_bytes()));
    }

    #[test]
    fn anthropic_events_do_not_depend_on_how_reads_split_the_stream() {
        let payloads = [
            json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":3}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"a much longer first delta 🚀"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"한"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let mut decoder = claude::AnthropicDecoder::new();
        let mut expected = Vec::new();
        for payload in &payloads {
            decoder.decode(payload.to_string().as_bytes(), &mut expected);
        }
        assert_eq!(expected.len(), 5, "{expected:?}");
        for eol in ["\n", "\r\n"] {
            let wire: String = payloads
                .iter()
                .map(|payload| format!("event: x{eol}data: {payload}{eol}{eol}"))
                .collect();
            // The largest size delivers every frame in a single read.
            for size in [1, 7, 64, 200, wire.len()] {
                let mut parser = ProtocolParser::new(Protocol::Anthropic);
                let mut events = Vec::new();
                for chunk in wire.as_bytes().chunks(size) {
                    parser.push(chunk, &mut events);
                }
                parser.finish(&mut events);
                assert_eq!(events, expected, "eol {eol:?}, {size}-byte reads");
            }
        }
    }

    #[test]
    fn a_chat_session_parser_decodes_chat_frames() {
        let session = ProtocolSession {
            protocol: Protocol::Chat,
            cursor_reply: None,
            replay: None,
            gemini_tool_names: None,
        };
        let mut parser = ProtocolParser::with_session(&session);
        let mut events = Vec::new();
        parser.push(
            b"data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            &mut events,
        );
        parser.push(b"data: [DONE]\n\n", &mut events);
        parser.finish(&mut events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CodexEvent::TextDelta(text) if text == "hi")),
            "{events:?}"
        );
    }
}
