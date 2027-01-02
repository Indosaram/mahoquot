use bytes::{BufMut, Bytes, BytesMut};
use serde::Serialize;
use serde_json::{json, Value};

use super::events::{CodexEvent, Usage};

pub const DONE_FRAME: &[u8] = b"data: [DONE]\n\n";

fn frame(payload: &Value) -> Bytes {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(b"data: ");
    if serde_json::to_writer(&mut buf, payload).is_err() {
        return Bytes::new();
    }
    buf.extend_from_slice(b"\n\n");
    Bytes::from(buf)
}

fn usage_value(usage: &Usage) -> Value {
    let mut value = json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens,
        "completion_tokens_details": {
            "reasoning_tokens": usage.reasoning_tokens,
        },
    });
    if usage.cached_tokens_known {
        value["prompt_tokens_details"]["cached_tokens"] = json!(usage.cached_tokens);
    }
    if usage.cache_write_tokens_known {
        value["prompt_tokens_details"]["cache_write_tokens"] = json!(usage.cache_write_tokens);
    }
    value
}

/// Gemini-native SSE. CP streams upstream-shaped frames here rather than
/// OpenAI chunks: every frame carries `candidates`/`modelVersion`/`responseId`,
/// usage rides on the terminal frame, and the stream ends without `[DONE]`.
pub struct GeminiChunkRenderer {
    id: String,
    model: String,
    terminated: bool,
    /// Gemini functionCall parts must carry a complete args object, while the
    /// decoded stream supplies incremental JSON deltas. Open calls hold only
    /// the growing argument string until the call closes (the next begin or
    /// the terminal event); text and reasoning deltas stream out immediately.
    open_calls: Vec<ToolAccumulator>,
    output_limit_reached: bool,
    replay: Option<super::signature_ledger::ReplayScope>,
}

impl GeminiChunkRenderer {
    pub fn new(model: String, created: i64) -> Self {
        Self {
            id: format!("resp-{created}"),
            model,
            terminated: false,
            open_calls: Vec::new(),
            output_limit_reached: false,
            replay: None,
        }
    }

    pub fn with_replay(
        model: String,
        created: i64,
        replay: super::signature_ledger::ReplayScope,
    ) -> Self {
        Self {
            replay: Some(replay),
            ..Self::new(model, created)
        }
    }

    pub fn terminated(&self) -> bool {
        self.terminated
    }

    fn frame_for(&self, parts: Value, finish: Option<&str>, usage: Option<&Usage>) -> Bytes {
        let mut candidate = json!({"content": {"role": "model", "parts": parts}});
        if let Some(reason) = finish {
            candidate["finishReason"] = Value::String(reason.to_string());
            candidate["index"] = json!(0);
        }
        let mut payload = json!({
            "candidates": [candidate],
            "modelVersion": self.model,
            "responseId": self.id,
        });
        if let Some(u) = usage {
            payload["usageMetadata"] = json!({
                "promptTokenCount": u.prompt_tokens,
                // L2-03: canonical completion includes thoughts; Gemini reports them separately.
                "candidatesTokenCount": u.completion_tokens.saturating_sub(u.reasoning_tokens),
                "totalTokenCount": u.total_tokens,
                "thoughtsTokenCount": u.reasoning_tokens,
            });
            if u.cached_tokens_known {
                payload["usageMetadata"]["cachedContentTokenCount"] = json!(u.cached_tokens);
            }
        }
        frame(&payload)
    }

    /// Emit every closed call as a functionCall part, restoring its arguments.
    fn close_open_calls(&mut self, out: &mut Vec<Bytes>) {
        if self.terminated {
            return;
        }
        for tool in std::mem::take(&mut self.open_calls) {
            let parsed_obj = if tool.arguments.trim().is_empty() {
                Some(json!({}))
            } else {
                match serde_json::from_str::<Value>(&tool.arguments) {
                    Ok(Value::Object(map)) => Some(Value::Object(map)),
                    _ => None,
                }
            };

            let Some(parsed) = parsed_obj else {
                if self.output_limit_reached {
                    // Truncated due to output limit: do not emit invalid functionCall args as success,
                    // and do not emit error frame. Skip this incomplete call.
                    continue;
                }
                self.terminated = true;
                self.open_calls.clear();
                out.push(frame(&json!({
                    "error": {
                        "code": 400,
                        "message": format!("invalid functionCall arguments for tool '{}': must be a JSON object", tool.name),
                        "status": "INVALID_ARGUMENT",
                    }
                })));
                return;
            };

            let mut part =
                json!({"functionCall":{"id":tool.call_id,"name":tool.name,"args":parsed}});
            if let Some(signature) = self
                .replay
                .as_ref()
                .and_then(|replay| replay.recall(&tool.call_id, &tool.name, &parsed.to_string()))
            {
                part["thoughtSignature"] = json!(signature);
            }
            out.push(self.frame_for(json!([part]), None, None));
        }
    }

    pub fn render(&mut self, event: CodexEvent) -> Vec<Bytes> {
        if self.terminated {
            return Vec::new();
        }
        match event {
            CodexEvent::Created { response_id } => {
                if !response_id.is_empty() {
                    self.id = response_id;
                }
                Vec::new()
            }
            CodexEvent::TextDelta(text) => {
                vec![self.frame_for(json!([{"text": text}]), None, None)]
            }
            CodexEvent::ReasoningDelta(text) => {
                vec![self.frame_for(json!([{"text": text, "thought": true}]), None, None)]
            }
            CodexEvent::ReasoningSignature(sig) => {
                vec![self.frame_for(json!([{"thoughtSignature": sig}]), None, None)]
            }
            // Gemini has no redacted-thinking wire shape; the marker is state.
            CodexEvent::ReasoningRedacted | CodexEvent::KiroRedactedReasoning(_) => Vec::new(),
            CodexEvent::ToolCallBegin {
                output_index,
                call_id,
                name,
            } => {
                if let Some(tool) = self
                    .open_calls
                    .iter_mut()
                    .find(|tool| tool.output_index == output_index)
                {
                    tool.call_id = call_id;
                    tool.name = name;
                } else {
                    self.open_calls.push(ToolAccumulator {
                        output_index,
                        call_id,
                        name,
                        arguments: String::new(),
                    });
                }
                Vec::new()
            }
            CodexEvent::ToolArgsDelta {
                output_index,
                delta,
            } => {
                if let Some(tool) = self
                    .open_calls
                    .iter_mut()
                    .find(|tool| tool.output_index == output_index)
                {
                    tool.arguments.push_str(&delta);
                }
                Vec::new()
            }
            CodexEvent::ContentFilterReached => Vec::new(),
            CodexEvent::UpstreamStop { .. } => Vec::new(),
            CodexEvent::OutputLimitReached => {
                self.output_limit_reached = true;
                Vec::new()
            }
            CodexEvent::Completed { usage } => {
                let mut out = Vec::new();
                self.close_open_calls(&mut out);
                if self.terminated {
                    return out;
                }
                self.terminated = true;
                out.push(self.frame_for(
                    json!([]),
                    Some(if self.output_limit_reached {
                        "MAX_TOKENS"
                    } else {
                        "STOP"
                    }),
                    usage.as_ref(),
                ));
                out
            }
            CodexEvent::Failed { message } => {
                self.terminated = true;
                self.open_calls.clear();
                vec![frame(&json!({
                    "error": {"code": 500, "message": message, "status": "INTERNAL"},
                }))]
            }
        }
    }

    pub fn close_unterminated(&mut self) -> Vec<Bytes> {
        if self.terminated {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.close_open_calls(&mut out);
        if self.terminated {
            return out;
        }
        self.terminated = true;
        let finish = if self.output_limit_reached {
            "MAX_TOKENS"
        } else {
            "STOP"
        };
        out.push(self.frame_for(json!([]), Some(finish), None));
        out
    }
}

/// Size of the slab `ChunkRenderer` cuts its frames from (about 20 frames).
/// A frame the client has not drained yet pins at most one slab.
const CHUNK_SLAB_BYTES: usize = 4096;

/// The deltas that make up nearly every frame of a stream, serialized straight
/// from the event instead of through a `Value`.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StreamDelta<'a> {
    Content(&'a str),
    ReasoningContent(&'a str),
    ToolCalls([ToolArgsChunk<'a>; 1]),
}

#[derive(Serialize)]
struct ToolArgsChunk<'a> {
    index: usize,
    function: ToolArgsFunction<'a>,
}

#[derive(Serialize)]
struct ToolArgsFunction<'a> {
    arguments: &'a str,
}

/// Everything a chunk frame carries before its `delta`; constant until the
/// response id changes.
fn chunk_prefix(id: &str, created: i64, model: &str) -> String {
    let head = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
    })
    .to_string();
    let fields = head.trim_end_matches('}');
    format!(r#"data: {fields},"choices":[{{"index":0,"delta":"#)
}

pub struct ChunkRenderer {
    prefix: String,
    slab: BytesMut,
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    role_sent: bool,
    saw_tool_call: bool,
    output_limit_reached: bool,
    content_filter_reached: bool,
    /// The provider's own terminal stop reason, when it named one.
    upstream_stop: Option<String>,
    terminated: bool,
    tool_slots: Vec<u64>,
}

impl ChunkRenderer {
    pub fn new(model: String, created: i64, include_usage: bool) -> Self {
        let id = format!("chatcmpl-{created}");
        Self {
            prefix: chunk_prefix(&id, created, &model),
            slab: BytesMut::with_capacity(CHUNK_SLAB_BYTES),
            id,
            model,
            created,
            include_usage,
            role_sent: false,
            saw_tool_call: false,
            output_limit_reached: false,
            content_filter_reached: false,
            upstream_stop: None,
            terminated: false,
            tool_slots: Vec::new(),
        }
    }

    pub fn terminated(&self) -> bool {
        self.terminated
    }

    fn slot(&mut self, output_index: u64) -> usize {
        match self.tool_slots.iter().position(|i| *i == output_index) {
            Some(pos) => pos,
            None => {
                self.tool_slots.push(output_index);
                self.tool_slots.len() - 1
            }
        }
    }

    fn chunk(&mut self, delta: &impl Serialize, finish_reason: Option<&str>) -> Bytes {
        self.slab.extend_from_slice(self.prefix.as_bytes());
        let delta = serde_json::to_writer((&mut self.slab).writer(), delta);
        self.slab.extend_from_slice(br#","finish_reason":"#);
        let finish = serde_json::to_writer((&mut self.slab).writer(), &finish_reason);
        self.slab.extend_from_slice(b"}]}\n\n");
        let chunk = self.slab.split();
        if delta.and(finish).is_err() {
            return Bytes::new();
        }
        chunk.freeze()
    }

    fn role_prelude(&mut self, out: &mut Vec<Bytes>) {
        if !self.role_sent {
            self.role_sent = true;
            out.push(self.chunk(&json!({"role": "assistant", "content": ""}), None));
        }
    }

    pub fn open(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.role_prelude(&mut out);
        out
    }

    /// Keepalive for a quiet upstream on the `chat.completion.chunk` path.
    ///
    /// Only the Anthropic renderer emitted a keepalive, so `/v1/chat/completions`
    /// callers sat in byte silence for the whole thinking phase of a long turn.
    /// Clients that bound provider silence (mhc cancels after an idle timeout)
    /// killed the request even though the upstream was healthy.
    ///
    /// The frame still carries a real `choices[0].delta` because mhc only re-arms
    /// its idle bound on a public event, not on SSE comments: an empty delta is
    /// classified as progress and deliberately does not reset the timer.
    pub fn tick(&mut self) -> Bytes {
        if self.terminated {
            return Bytes::new();
        }
        let mut out = Vec::new();
        self.role_prelude(&mut out);
        out.push(self.chunk(&json!({}), None));
        out.concat().into()
    }

    pub fn render(&mut self, event: CodexEvent) -> Vec<Bytes> {
        if self.terminated {
            return Vec::new();
        }
        let mut out = Vec::new();
        match event {
            CodexEvent::Created { response_id } => {
                if !response_id.is_empty() {
                    self.id = format!("chatcmpl-{response_id}");
                    self.prefix = chunk_prefix(&self.id, self.created, &self.model);
                }
            }
            CodexEvent::TextDelta(text) => {
                self.role_prelude(&mut out);
                out.push(self.chunk(&StreamDelta::Content(&text), None));
            }
            CodexEvent::ReasoningDelta(text) => {
                // Forward reasoning as the de-facto `reasoning_content` delta
                // field. Dropping it left the client byte-silent for the whole
                // thinking phase (minutes on GLM-5.x), tripping idle timeouts —
                // the "responds nothing and stalls" symptom. Parsers that
                // don't know the field simply ignore it, but bytes still flow.
                self.role_prelude(&mut out);
                out.push(self.chunk(&StreamDelta::ReasoningContent(&text), None));
            }
            // Claude 5 classifiers read a prior turn without its signed thinking
            // as reasoning dumped into text (`reasoning_extraction` refusal), so
            // the signature must survive the client round-trip. It rides the
            // OpenRouter-style `reasoning_details` field, which chat clients
            // already replay verbatim on the next request.
            CodexEvent::ReasoningSignature(signature) => {
                self.role_prelude(&mut out);
                out.push(self.chunk(
                    &json!({"reasoning_details": [signed_reasoning_detail(&signature)]}),
                    None,
                ));
            }
            // Redaction is a state marker with no chat.completion delta shape.
            CodexEvent::ReasoningRedacted | CodexEvent::KiroRedactedReasoning(_) => {}
            CodexEvent::ToolCallBegin {
                output_index,
                call_id,
                name,
            } => {
                self.role_prelude(&mut out);
                self.saw_tool_call = true;
                let index = self.slot(output_index);
                out.push(self.chunk(
                    &json!({"tool_calls": [{
                        "index": index,
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": ""},
                    }]}),
                    None,
                ));
            }
            CodexEvent::ToolArgsDelta {
                output_index,
                delta,
            } => {
                self.role_prelude(&mut out);
                let index = self.slot(output_index);
                let call = ToolArgsChunk {
                    index,
                    function: ToolArgsFunction { arguments: &delta },
                };
                out.push(self.chunk(&StreamDelta::ToolCalls([call]), None));
            }
            CodexEvent::OutputLimitReached => self.output_limit_reached = true,
            CodexEvent::ContentFilterReached => self.content_filter_reached = true,
            CodexEvent::UpstreamStop { reason, .. } => self.upstream_stop = Some(reason),
            CodexEvent::Completed { usage } => {
                self.role_prelude(&mut out);
                let reason = match self.upstream_stop.as_deref() {
                    Some(upstream) => super::claude::openai_finish_for_upstream(upstream),
                    None if self.content_filter_reached => "content_filter",
                    None if self.output_limit_reached => "length",
                    None if self.saw_tool_call => "tool_calls",
                    None => "stop",
                };
                out.push(self.chunk(&json!({}), Some(reason)));
                if self.include_usage {
                    let usage = usage.as_ref().map(usage_value).unwrap_or(Value::Null);
                    out.push(frame(&json!({
                        "id": self.id,
                        "object": "chat.completion.chunk",
                        "created": self.created,
                        "model": self.model,
                        "choices": [],
                        "usage": usage,
                    })));
                }
                out.push(Bytes::from_static(DONE_FRAME));
                self.terminated = true;
            }
            CodexEvent::Failed { message } => {
                out.push(frame(&json!({
                    "error": {"message": message, "type": "upstream_error"},
                })));
                out.push(Bytes::from_static(DONE_FRAME));
                self.terminated = true;
            }
        }
        out
    }

    pub fn close_unterminated(&mut self) -> Vec<Bytes> {
        if self.terminated {
            return Vec::new();
        }
        self.render(CodexEvent::Failed {
            message: "upstream stream ended before completion".into(),
        })
    }
}

/// One `reasoning_details` entry carrying an upstream thinking signature; the
/// text stays empty because the reasoning itself streams as `reasoning_content`.
pub(crate) fn signed_reasoning_detail(signature: &str) -> Value {
    json!({
        "type": "reasoning.text",
        "text": "",
        "signature": signature,
        "format": "anthropic-claude-v1",
        "index": 0,
    })
}

#[derive(Default)]
struct ToolAccumulator {
    output_index: u64,
    call_id: String,
    name: String,
    arguments: String,
}

pub struct Aggregator {
    id: String,
    model: String,
    created: i64,
    text: String,
    reasoning: String,
    native_events: Vec<CodexEvent>,
    keep_native: bool,
    reasoning_signature: Option<String>,
    tools: Vec<ToolAccumulator>,
    usage: Option<Usage>,
    failure: Option<String>,
    output_limit_reached: bool,
    content_filter_reached: bool,
    /// The provider's own terminal stop reason, when it named one.
    upstream_stop: Option<String>,
    /// Set when the caller has a signature source, so the Gemini-shaped reply
    /// can put `thoughtSignature` back on the calls that arrived with one.
    replay: Option<super::signature_ledger::ReplayScope>,
}

impl Aggregator {
    pub fn new(model: String, created: i64) -> Self {
        Self {
            id: format!("chatcmpl-{created}"),
            model,
            created,
            text: String::new(),
            reasoning: String::new(),
            native_events: Vec::new(),
            keep_native: true,
            reasoning_signature: None,
            tools: Vec::new(),
            usage: None,
            failure: None,
            output_limit_reached: false,
            content_filter_reached: false,
            upstream_stop: None,
            replay: None,
        }
    }

    pub fn with_replay(mut self, replay: super::signature_ledger::ReplayScope) -> Self {
        self.replay = Some(replay);
        self
    }

    pub(crate) fn without_native_events(mut self) -> Self {
        self.keep_native = false;
        self
    }

    pub fn push(&mut self, event: CodexEvent) {
        if self.keep_native {
            self.native_events.push(event.clone());
        }
        match event {
            CodexEvent::Created { response_id } => {
                if !response_id.is_empty() {
                    self.id = format!("chatcmpl-{response_id}");
                }
            }
            CodexEvent::TextDelta(text) => self.text.push_str(&text),
            CodexEvent::ReasoningDelta(text) => self.reasoning.push_str(&text),
            CodexEvent::ToolCallBegin {
                output_index,
                call_id,
                name,
            } => self.tools.push(ToolAccumulator {
                output_index,
                call_id,
                name,
                arguments: String::new(),
            }),
            CodexEvent::ToolArgsDelta {
                output_index,
                delta,
            } => {
                if let Some(tool) = self
                    .tools
                    .iter_mut()
                    .find(|t| t.output_index == output_index)
                {
                    tool.arguments.push_str(&delta);
                }
            }
            CodexEvent::ReasoningSignature(sig) => self.reasoning_signature = Some(sig),
            // Kept in native_events for surfaces that can express redaction;
            // the aggregate itself has no redacted-thinking shape.
            CodexEvent::ReasoningRedacted | CodexEvent::KiroRedactedReasoning(_) => {}
            CodexEvent::Completed { usage } => self.usage = usage,
            CodexEvent::OutputLimitReached => self.output_limit_reached = true,
            CodexEvent::ContentFilterReached => self.content_filter_reached = true,
            CodexEvent::UpstreamStop { reason, .. } => self.upstream_stop = Some(reason),
            CodexEvent::Failed { message } => self.failure = Some(message),
        }
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Legacy `/v1/completions` shape: `text` on the choice and no `message`,
    /// with `object` set to `text_completion` rather than `chat.completion`.
    pub fn into_text_completion(self) -> Value {
        let mut payload = json!({
            "id": self.id,
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "text": self.text, "finish_reason": match self.upstream_stop.as_deref() {
                Some(upstream) => super::claude::openai_finish_for_upstream(upstream),
                None if self.content_filter_reached => "content_filter",
                None if self.output_limit_reached => "length",
                None => "stop",
            }}],
        });
        if let Some(usage) = self.usage.as_ref() {
            payload["usage"] = usage_value(usage);
        }
        payload
    }

    /// Gemini-native shape for the `/v1beta` surface, which nests text under
    /// `candidates[].content.parts[]` instead of `choices[]`.
    pub fn into_gemini(self) -> Result<Value, String> {
        let replay = self.replay;
        let mut renderer = match replay {
            Some(replay) => {
                GeminiChunkRenderer::with_replay(self.model.clone(), self.created, replay)
            }
            None => GeminiChunkRenderer::new(self.model.clone(), self.created),
        };
        let mut parts = Vec::new();
        for event in self.native_events {
            for frame in renderer.render(event) {
                let Some(json_bytes) = frame.strip_prefix(b"data: ") else {
                    continue;
                };
                let payload: Value =
                    serde_json::from_slice(json_bytes).expect("renderer emits JSON");
                if let Some(error) = payload.pointer("/error/message").and_then(Value::as_str) {
                    return Err(error.to_string());
                }
                if let Some(emitted) = payload
                    .pointer("/candidates/0/content/parts")
                    .and_then(Value::as_array)
                {
                    parts.extend(emitted.iter().cloned());
                }
            }
        }
        for frame in renderer.close_unterminated() {
            let Some(json_bytes) = frame.strip_prefix(b"data: ") else {
                continue;
            };
            let payload: Value = serde_json::from_slice(json_bytes).expect("renderer emits JSON");
            if let Some(error) = payload.pointer("/error/message").and_then(Value::as_str) {
                return Err(error.to_string());
            }
            if let Some(emitted) = payload
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
            {
                parts.extend(emitted.iter().cloned());
            }
        }
        // Gemini's FinishReason enum has no TOOL_CALLS member, and strict
        // proto-JSON decoders reject unknown enum values outright. Native
        // Gemini pairs functionCall parts with STOP, which is what the
        // streaming renderer already emits for the identical turn.
        let mut payload = json!({
            "candidates": [{
                "content": {"role": "model", "parts": parts},
                "finishReason": if self.output_limit_reached { "MAX_TOKENS" } else { "STOP" },
                "index": 0,
            }],
            "modelVersion": self.model,
            "responseId": self.id,
        });
        if let Some(usage) = self.usage.as_ref() {
            payload["usageMetadata"] = json!({
                "promptTokenCount": usage.prompt_tokens,
                // L2-03: canonical completion includes thoughts; Gemini reports them separately.
                "candidatesTokenCount": usage.completion_tokens.saturating_sub(usage.reasoning_tokens),
                "totalTokenCount": usage.total_tokens,
                "thoughtsTokenCount": usage.reasoning_tokens,
            });
            if usage.cached_tokens_known {
                payload["usageMetadata"]["cachedContentTokenCount"] = json!(usage.cached_tokens);
            }
        }
        Ok(payload)
    }

    /// Canonical OpenAI Responses shape for the `/v1/responses` surface,
    /// converting accumulated native events into a Responses JSON object.
    pub fn into_responses(self) -> Result<Value, String> {
        super::responses::responses_response(&self.native_events, &self.model, self.created)
    }

    pub fn into_completion(self) -> Value {
        let mut message = json!({"role": "assistant", "content": Value::Null});
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        if let Some(signature) = self.reasoning_signature.as_deref() {
            message["reasoning_details"] = json!([signed_reasoning_detail(signature)]);
        }
        if !self.text.is_empty() {
            message["content"] = Value::String(self.text);
        }
        if !self.tools.is_empty() {
            message["tool_calls"] = Value::Array(
                self.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t.call_id,
                            "type": "function",
                            "function": {"name": t.name, "arguments": t.arguments},
                        })
                    })
                    .collect(),
            );
        }
        let finish_reason = match self.upstream_stop.as_deref() {
            Some(upstream) => super::claude::openai_finish_for_upstream(upstream),
            None if self.content_filter_reached => "content_filter",
            None if self.output_limit_reached => "length",
            None if self.tools.is_empty() => "stop",
            None => "tool_calls",
        };

        let mut payload = json!({
            "id": self.id,
            "object": "chat.completion",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
        });
        if let Some(usage) = self.usage.as_ref() {
            payload["usage"] = usage_value(usage);
        }
        payload
    }
}

#[cfg(test)]
mod openai_stream_tests {
    use super::*;

    #[test]
    fn reasoning_signature_survives_the_chat_round_trip() {
        let mut r = ChunkRenderer::new("claude-opus-5-6".into(), 0, false);
        let frames = r.render(CodexEvent::ReasoningSignature("SIG".into()));
        let text = String::from_utf8(frames.concat()).unwrap();
        assert!(text.contains(r#""reasoning_details":[{"#), "{text}");
        assert!(text.contains(r#""signature":"SIG""#), "{text}");
        let mut agg = Aggregator::new("claude-opus-5-6".into(), 1);
        agg.push(CodexEvent::ReasoningSignature("SIG".into()));
        let message = &agg.into_completion()["choices"][0]["message"];
        assert_eq!(message["reasoning_details"][0]["signature"], "SIG");
    }

    #[test]
    fn cache_presence_render_omits_missing_but_retains_zero_and_positive() {
        for value in [None, Some(0), Some(17)] {
            // Given normalized usage retaining upstream presence.
            let usage = Usage {
                prompt_tokens: 30,
                completion_tokens: 2,
                total_tokens: 32,
                cached_tokens: value.unwrap_or(0),
                cached_tokens_known: value.is_some(),
                cache_write_tokens: value.unwrap_or(0),
                cache_write_tokens_known: value.is_some(),
                reasoning_tokens: 0,
            };
            // When rendered to client usage.
            let wire = usage_value(&usage);
            // Then missing fields stay absent while genuine zeros survive.
            assert_eq!(
                wire.pointer("/prompt_tokens_details/cached_tokens")
                    .and_then(Value::as_u64),
                value
            );
            assert_eq!(
                wire.pointer("/prompt_tokens_details/cache_write_tokens")
                    .and_then(Value::as_u64),
                value
            );
            let mut aggregate = Aggregator::new("gemini".into(), 1);
            aggregate.push(CodexEvent::Completed { usage: Some(usage) });
            assert_eq!(
                aggregate
                    .into_gemini()
                    .expect("valid usage")
                    .pointer("/usageMetadata/cachedContentTokenCount")
                    .and_then(Value::as_u64),
                value
            );
        }
    }

    /// A chunk frame built the plain way, from one `Value`.
    fn dom_chunk(id: &str, model: &str, delta: Value, finish: Option<&str>) -> Bytes {
        frame(&json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 7,
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }))
    }

    #[test]
    fn slab_frames_are_byte_equal_to_dom_frames() {
        let model = "vendor/\"m\"\\{}}";
        let long = "x".repeat(3 * CHUNK_SLAB_BYTES);
        let texts = [
            "",
            "plain",
            "한국어 é 👩‍👩‍👧‍👦 🚀",
            "\"quoted\" \\ / \n\r\t\u{8}\u{c}\u{0}\u{1f}\u{7f}\u{2028}",
            "}]}",
            long.as_str(),
        ];
        let mut r = ChunkRenderer::new(model.into(), 7, false);
        let mut got = r.open();
        let mut want = vec![dom_chunk(
            "chatcmpl-7",
            model,
            json!({"role": "assistant", "content": ""}),
            None,
        )];
        for response_id in ["", "msg_\"1}", "msg_2"] {
            let id = match response_id {
                "" => "chatcmpl-7".to_string(),
                named => format!("chatcmpl-{named}"),
            };
            got.extend(r.render(CodexEvent::Created {
                response_id: response_id.into(),
            }));
            for text in texts {
                got.extend(r.render(CodexEvent::TextDelta(text.into())));
                want.push(dom_chunk(&id, model, json!({"content": text}), None));
                got.extend(r.render(CodexEvent::ReasoningDelta(text.into())));
                want.push(dom_chunk(
                    &id,
                    model,
                    json!({"reasoning_content": text}),
                    None,
                ));
                got.extend(r.render(CodexEvent::ToolArgsDelta {
                    output_index: 9,
                    delta: text.into(),
                }));
                want.push(dom_chunk(
                    &id,
                    model,
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": text}}]}),
                    None,
                ));
            }
        }
        got.extend(r.render(CodexEvent::Completed { usage: None }));
        want.push(dom_chunk("chatcmpl-msg_2", model, json!({}), Some("stop")));
        want.push(Bytes::from_static(DONE_FRAME));
        // Every frame is compared after all were cut, so a slab reused under a
        // live frame would show up here.
        assert_eq!(got, want);
    }

    fn payloads(frames: Vec<Bytes>) -> Vec<Value> {
        frames
            .iter()
            .filter_map(|f| {
                let text = String::from_utf8_lossy(f);
                let body = text.strip_prefix("data: ")?.trim();
                serde_json::from_str(body).ok()
            })
            .collect()
    }

    // The thinking phase can run for minutes on GLM-5.x. Forwarding reasoning
    // as `reasoning_content` keeps bytes flowing so client idle timeouts do not
    // fire; clients that don't know the field ignore it.
    #[test]
    fn reasoning_deltas_forward_as_reasoning_content() {
        let mut r = ChunkRenderer::new("glm-5.3".into(), 0, false);
        let mut frames = r.render(CodexEvent::ReasoningDelta(" pondering".into()));
        frames.extend(r.render(CodexEvent::TextDelta("answer".into())));
        let out = payloads(frames);
        let reasoning: Vec<&Value> = out
            .iter()
            .filter(|frame| {
                frame["choices"][0]["delta"]
                    .get("reasoning_content")
                    .is_some()
            })
            .collect();
        assert_eq!(reasoning.len(), 1);
        assert_eq!(
            reasoning[0]["choices"][0]["delta"]["reasoning_content"],
            " pondering"
        );
        let text = out
            .iter()
            .find(|frame| frame["choices"][0]["delta"]["content"] == "answer")
            .expect("text delta");
        assert_eq!(text["choices"][0]["delta"]["content"], "answer");
        // The role prelude must precede both.
        assert_eq!(out[0]["choices"][0]["delta"]["role"], "assistant");
    }
}

#[cfg(test)]
mod gemini_stream_tests {
    use super::*;

    fn payloads(frames: Vec<Bytes>) -> Vec<Value> {
        frames
            .iter()
            .filter_map(|f| {
                let text = String::from_utf8_lossy(f);
                let body = text.strip_prefix("data: ")?.trim();
                serde_json::from_str(body).ok()
            })
            .collect()
    }

    fn usage() -> Usage {
        Usage {
            prompt_tokens: 5,
            completion_tokens: 1,
            total_tokens: 92,
            cached_tokens: 0,
            cached_tokens_known: false,
            reasoning_tokens: 86,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
        }
    }

    // Gemini-native streams carry usageMetadata only on the terminal frame;
    // earlier chunks stream out immediately so TTFT survives translation.
    #[test]
    fn text_deltas_stream_immediately_and_usage_rides_the_terminal_frame() {
        let mut r = GeminiChunkRenderer::new("gemini-3-flash".into(), 1);
        let immediate = payloads(r.render(CodexEvent::TextDelta("OK".into())));
        assert_eq!(immediate.len(), 1);
        assert!(immediate[0].get("usageMetadata").is_none());
        assert_eq!(
            immediate[0]["candidates"][0]["content"]["parts"][0]["text"],
            "OK"
        );

        let out = payloads(r.render(CodexEvent::Completed {
            usage: Some(usage()),
        }));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["usageMetadata"]["promptTokenCount"], 5);
        assert_eq!(out[0]["usageMetadata"]["thoughtsTokenCount"], 86);
        assert_eq!(out[0]["modelVersion"], "gemini-3-flash");
        assert!(out[0].get("responseId").is_some());
        assert!(out[0].get("choices").is_none());
    }

    #[test]
    fn terminal_frame_sets_stop_and_stream_has_no_done_sentinel() {
        let mut r = GeminiChunkRenderer::new("gemini-3-flash".into(), 1);
        let mut frames = r.render(CodexEvent::TextDelta("a".into()));
        frames.extend(r.render(CodexEvent::TextDelta("b".into())));
        frames.extend(r.render(CodexEvent::Completed {
            usage: Some(usage()),
        }));
        let rendered: Vec<String> = frames
            .iter()
            .map(|f| String::from_utf8_lossy(f).to_string())
            .collect();
        assert!(!rendered.iter().any(|f| f.contains("[DONE]")));
        let out = payloads(frames);
        assert_eq!(out.len(), 3);
        assert!(out[0]["candidates"][0].get("finishReason").is_none());
        assert_eq!(out[2]["candidates"][0]["finishReason"], "STOP");
        assert!(r.terminated());
    }

    #[test]
    fn tool_calls_stream_as_function_call_parts_with_restored_arguments() {
        let mut r = GeminiChunkRenderer::new("gemini-3-flash".into(), 1);
        let mut frames = r.render(CodexEvent::ToolCallBegin {
            output_index: 0,
            call_id: "call_1".into(),
            name: "weather".into(),
        });
        frames.extend(r.render(CodexEvent::ToolArgsDelta {
            output_index: 0,
            delta: "{\"city\":".into(),
        }));
        frames.extend(r.render(CodexEvent::ToolArgsDelta {
            output_index: 0,
            delta: "\"seoul\"}".into(),
        }));
        frames.extend(r.render(CodexEvent::ToolCallBegin {
            output_index: 1,
            call_id: "call_2".into(),
            name: "clock".into(),
        }));
        frames.extend(r.render(CodexEvent::ToolArgsDelta {
            output_index: 1,
            delta: "{}".into(),
        }));
        frames.extend(r.render(CodexEvent::Completed { usage: None }));

        let out = payloads(frames);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0]["candidates"][0]["content"]["parts"][0]["functionCall"],
            json!({"id":"call_1", "name": "weather", "args": {"city": "seoul"}})
        );
        assert_eq!(
            out[1]["candidates"][0]["content"]["parts"][0]["functionCall"],
            json!({"id":"call_2", "name": "clock", "args": {}})
        );
        assert_eq!(out[2]["candidates"][0]["finishReason"], "STOP");
    }

    #[test]
    fn reasoning_signature_is_emitted_as_thought_signature_part() {
        let mut r = GeminiChunkRenderer::new("m".into(), 1);
        let mut frames = r.render(CodexEvent::ReasoningSignature("SIG".into()));
        frames.extend(r.render(CodexEvent::Completed { usage: None }));
        let out = payloads(frames);
        assert_eq!(
            out[0]["candidates"][0]["content"]["parts"][0]["thoughtSignature"],
            "SIG"
        );
    }

    #[test]
    fn created_event_overrides_response_id() {
        let mut r = GeminiChunkRenderer::new("m".into(), 1);
        r.render(CodexEvent::Created {
            response_id: "resp-xyz".into(),
        });
        r.render(CodexEvent::TextDelta("x".into()));
        let out = payloads(r.render(CodexEvent::Completed { usage: None }));
        assert_eq!(out[0]["responseId"], "resp-xyz");
    }
    #[test]
    fn non_streaming_gemini_carries_tool_calls_and_a_matching_finish_reason() {
        // into_gemini is the non-streaming counterpart of GeminiChunkRenderer,
        // which emits every closed call as a functionCall part. Dropping them
        // here silently turns an agent's tool turn into an empty text reply.
        let mut agg = Aggregator::new("gemini-2.5-pro".to_string(), 1_700_000_000);
        agg.push(CodexEvent::ToolCallBegin {
            output_index: 0,
            call_id: "call_1".to_string(),
            name: "get_weather".to_string(),
        });
        agg.push(CodexEvent::ToolArgsDelta {
            output_index: 0,
            delta: "{\"city\":\"Seoul\"}".to_string(),
        });
        let out = agg.into_gemini().expect("valid tool call");

        let parts = out["candidates"][0]["content"]["parts"]
            .as_array()
            .expect("parts array");
        let call = parts
            .iter()
            .find_map(|part| part.get("functionCall"))
            .unwrap_or_else(|| panic!("no functionCall part emitted: {out}"));
        assert_eq!(call["name"], "get_weather");
        assert_eq!(call["args"]["city"], "Seoul");
        // Gemini's FinishReason enum has no TOOL_CALLS member; native Gemini
        // reports STOP alongside functionCall parts, which is also what the
        // streaming GeminiChunkRenderer emits for the identical turn.
        assert_eq!(
            out["candidates"][0]["finishReason"], "STOP",
            "finishReason must stay inside the Gemini enum: {out}"
        );
    }
}

#[cfg(test)]
mod open_frame_tests {
    use super::*;

    #[test]
    fn open_emits_role_chunk_once() {
        let mut renderer = ChunkRenderer::new("cursor/x".to_string(), 7, false);
        let first = renderer.open();
        assert_eq!(first.len(), 1);
        let frame = String::from_utf8_lossy(&first[0]);
        assert!(frame.starts_with("data: "), "not an SSE frame: {frame}");
        assert!(frame.contains("\"role\":\"assistant\""), "no role: {frame}");
        assert!(renderer.open().is_empty(), "role chunk repeated");
    }

    #[test]
    fn tick_keeps_a_chat_stream_alive_without_terminating_it() {
        // A long thinking phase upstream sends no events at all. Before the
        // tick existed the chat path emitted nothing either, so clients that
        // bound provider silence cancelled a healthy request (mhc's 5m idle
        // guard produced `status: 499` at the gateway).
        let mut renderer = ChunkRenderer::new("cursor/claude-opus-5.5".to_string(), 7, false);
        let first = renderer.tick();
        let frame = String::from_utf8_lossy(&first);
        assert!(frame.starts_with("data: "), "not an SSE frame: {frame}");
        assert!(
            frame.contains("\"object\":\"chat.completion.chunk\""),
            "keepalive must stay a chat chunk: {frame}"
        );
        assert!(
            frame.contains("\"choices\""),
            "keepalive must carry a choice so clients re-arm their idle bound: {frame}"
        );
        assert!(
            !renderer.terminated(),
            "a keepalive must not end the stream"
        );
        // The first tick also carries the role prelude, later ticks must not.
        let second = String::from_utf8_lossy(&renderer.tick()).into_owned();
        assert!(second.starts_with("data: "), "not an SSE frame: {second}");
        assert!(
            !second.contains("\"role\":\"assistant\""),
            "role chunk repeated by keepalive: {second}"
        );
    }

    #[test]
    fn tick_stops_once_the_stream_is_terminated() {
        let mut renderer = ChunkRenderer::new("cursor/x".to_string(), 7, false);
        renderer.render(CodexEvent::Completed { usage: None });
        assert!(renderer.terminated());
        assert!(
            renderer.tick().is_empty(),
            "a terminated stream must not emit keepalives"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::events::SseParser;

    fn decode(values: Vec<Value>) -> Vec<CodexEvent> {
        let wire = values
            .into_iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        // Split frames across pushes to exercise persistent per-call state.
        for chunk in wire.as_bytes().chunks(7) {
            parser.push(chunk, &mut events);
        }
        parser.finish(&mut events);
        events
    }

    #[test]
    fn codex_done_only_arguments_survive_chat_rendering() {
        for use_delta in [false, true] {
            let mut values = vec![
                json!({"type":"response.output_item.added","output_index":4,"item":{"type":"function_call","call_id":"a","name":"f"}}),
                json!({"type":"response.output_item.added","output_index":8,"item":{"type":"function_call","call_id":"b","name":"g"}}),
            ];
            if use_delta {
                values.push(json!({"type":"response.function_call_arguments.delta","output_index":4,"delta":"{\"x\":1}"}));
            }
            values.extend([
                json!({"type":"response.output_item.done","output_index":8,"item":{"type":"function_call","arguments":"{\"y\":2}"}}),
                json!({"type":"response.function_call_arguments.done","output_index":4,"arguments":"{\"x\":1}"}),
                json!({"type":"response.output_item.done","output_index":4,"item":{"type":"function_call","arguments":"{\"x\":1}"}}),
                json!({"type":"response.completed","response":{}}),
            ]);
            let mut aggregate = Aggregator::new("model".into(), 0);
            let mut renderer = ChunkRenderer::new("model".into(), 0, true);
            let mut arguments = [String::new(), String::new()];
            for event in decode(values) {
                aggregate.push(event.clone());
                for frame in renderer.render(event) {
                    if frame.as_ref() == DONE_FRAME {
                        continue;
                    }
                    let value: Value = serde_json::from_slice(&frame[6..]).unwrap();
                    if let Some(call) = value.pointer("/choices/0/delta/tool_calls/0") {
                        if let Some(delta) =
                            call.pointer("/function/arguments").and_then(Value::as_str)
                        {
                            arguments[call["index"].as_u64().unwrap() as usize].push_str(delta);
                        }
                    }
                }
            }
            let completion = aggregate.into_completion();
            for (index, expected) in [r#"{"x":1}"#, r#"{"y":2}"#].iter().enumerate() {
                assert_eq!(arguments[index], *expected);
                assert_eq!(
                    completion["choices"][0]["message"]["tool_calls"][index]["function"]
                        ["arguments"],
                    *expected
                );
            }
        }
    }

    #[test]
    fn codex_incomplete_preserves_chat_reason_and_usage() {
        for (reason, finish) in [
            ("max_tokens", "length"),
            ("max_output_tokens", "length"),
            ("content_filter", "content_filter"),
        ] {
            let events = decode(vec![
                json!({"type":"response.output_text.delta","delta":"partial"}),
                json!({"type":"response.incomplete","response":{"error":null,"incomplete_details":{"reason":reason},"usage":{"input_tokens":3,"output_tokens":1}}}),
            ]);
            let mut aggregate = Aggregator::new("model".into(), 0);
            let mut renderer = ChunkRenderer::new("model".into(), 0, true);
            let mut frames = Vec::new();
            for event in events {
                aggregate.push(event.clone());
                frames.extend(renderer.render(event));
            }
            assert!(aggregate.failure().is_none());
            let completion = aggregate.into_completion();
            assert_eq!(completion["choices"][0]["message"]["content"], "partial");
            assert_eq!(completion["choices"][0]["finish_reason"], finish);
            assert_eq!(completion["usage"]["prompt_tokens"], 3);
            assert_eq!(completion["usage"]["completion_tokens"], 1);
            assert_eq!(
                frames.iter().filter(|f| f.as_ref() == DONE_FRAME).count(),
                1
            );
            let values: Vec<Value> = frames
                .iter()
                .filter(|f| f.as_ref() != DONE_FRAME)
                .map(|f| serde_json::from_slice(&f[6..]).unwrap())
                .collect();
            assert_eq!(
                values
                    .iter()
                    .filter(|v| v
                        .pointer("/choices/0/finish_reason")
                        .and_then(Value::as_str)
                        == Some(finish))
                    .count(),
                1
            );
            assert!(values
                .iter()
                .any(|v| v.pointer("/usage/prompt_tokens") == Some(&json!(3))
                    && v.pointer("/usage/completion_tokens") == Some(&json!(1))));
            assert!(!values.iter().any(|v| v.get("error").is_some()));
        }
    }
}
