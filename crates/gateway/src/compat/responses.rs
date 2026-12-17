//! OpenAI Responses API request and event adapter for Devin.
//!
//! Provides two-way translation between the OpenAI Responses API surface and
//! Devin's underlying representation:
//! 1. Inbound request normalization ([`responses_to_openai`]): parses Responses
//!    payloads (`input`, `instructions`, function tools, multi-turn history)
//!    into OpenAI chat-completions shape for downstream Devin Connect dispatch.
//!    Enforces explicit rejection of unsupported server-side state, remote URLs,
//!    and malformed tool histories without silent coercion.
//! 2. Streaming SSE event adapter ([`ResponsesStreamRenderer`]): translates
//!    common [`CodexEvent`] streams into canonical Responses SSE frames
//!    (`response.created`, `response.output_item.added`, `response.content_part.added`,
//!    `response.output_text.delta`, `response.function_call_arguments.*`,
//!    `response.output_item.done`, `response.completed` / `response.incomplete` /
//!    `response.failed`).
//! 3. Non-streaming response aggregator ([`responses_response`]): aggregates
//!    [`CodexEvent`] streams into a single canonical Responses JSON object by
//!    reusing the streaming renderer's state machine, guaranteeing exact
//!    equivalence between streaming and non-streaming outputs.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::aead::{self, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

const COMPACTION_CAPSULE_PREFIX: &str = "cpa-ag-compact-v1:";
static COMPACTION_KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();

#[derive(Serialize, Deserialize)]
struct CompactionPayload {
    summary: String,
    model: String,
    created_at: u64,
}

/// Removes inference-only controls and asks for a continuation summary.
/// The compact route must call this before dispatching to a non-Codex provider.
pub fn normalize_compaction_request(req: &Value) -> Result<Value, ResponsesError> {
    let mut normalized = req.clone();
    let obj = normalized
        .as_object_mut()
        .ok_or_else(|| ResponsesError::invalid_request("request body must be an object", None))?;
    for key in ["tools", "tool_choice", "parallel_tool_calls", "text"] {
        obj.remove(key);
    }
    let input = obj.remove("input").unwrap_or_else(|| json!([]));
    let mut items = match input {
        Value::String(text) => vec![json!({"role": "user", "content": text})],
        Value::Array(items) => items,
        _ => {
            return Err(ResponsesError::invalid_request(
                "input must be a string or array",
                Some("input"),
            ))
        }
    };
    items.retain(|item| {
        !matches!(
            item.get("type").and_then(Value::as_str),
            Some("compaction_trigger" | "additional_tools")
        )
    });
    items.push(json!({
        "role": "user",
        "content": "Summarize the conversation state for continuation by another assistant. Preserve goals, constraints, decisions, important facts, tool results, and unfinished work. Do not answer the pending task or execute tools; return only the continuation summary.",
    }));
    obj.insert("input".into(), Value::Array(items));
    obj.insert("stream".into(), json!(false));
    obj.insert("store".into(), json!(false));
    Ok(normalized)
}

/// Validate before sealing; the compact route must return HTTP 502 with this
/// error body when no assistant summary text was produced.
pub fn validate_compaction_summary(summary: &str) -> Result<(), Value> {
    if summary.trim().is_empty() {
        return Err(
            json!({"error": {"message": "empty compaction summary", "type": "server_error"}}),
        );
    }
    Ok(())
}

pub fn is_recognized_compaction_capsule(capsule: &str) -> bool {
    capsule.starts_with(COMPACTION_CAPSULE_PREFIX)
}

fn derive_compaction_key() -> LessSafeKey {
    let key_bytes = COMPACTION_KEY.get_or_init(|| {
        if let Ok(secret) = std::env::var("MAHOQUOT_COMPACTION_KEY") {
            if !secret.is_empty() {
                let digest = Sha256::digest(secret.as_bytes());
                let mut key = [0u8; 32];
                key.copy_from_slice(&digest);
                return key;
            }
        }
        let mut random = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut random);
        random
    });
    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes).expect("AES_256_GCM key");
    LessSafeKey::new(unbound)
}

// These public helpers are exercised by t25; this file is also included by a narrower test target.
#[allow(dead_code)]
pub fn seal_compaction_capsule(summary: &str, model: &str) -> Result<String, String> {
    validate_compaction_summary(summary).map_err(|error| error.to_string())?;
    let payload = CompactionPayload {
        summary: summary.to_string(),
        model: model.to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let json_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;

    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes)
        .map_err(|e| format!("rng error: {e}"))?;
    let nonce =
        Nonce::try_assume_unique_for_key(&nonce_bytes).map_err(|_| "invalid nonce".to_string())?;

    let key = derive_compaction_key();
    let mut in_out = json_bytes;
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut in_out)
        .map_err(|e| format!("seal error: {e}"))?;

    let mut combined = nonce_bytes.to_vec();
    combined.extend_from_slice(&in_out);
    let encoded = URL_SAFE_NO_PAD.encode(&combined);
    Ok(format!("{COMPACTION_CAPSULE_PREFIX}{encoded}"))
}

// These public helpers are exercised by t25; this file is also included by a narrower test target.
#[allow(dead_code)]
pub fn unseal_compaction_capsule(capsule: &str) -> Result<String, String> {
    if !is_recognized_compaction_capsule(capsule) {
        return Err("unrecognized capsule prefix".to_string());
    }
    let encoded = &capsule[COMPACTION_CAPSULE_PREFIX.len()..];
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|e| format!("decode error: {e}"))?;
    if decoded.len() < 12 + 16 {
        return Err("invalid capsule: payload too short".to_string());
    }
    let (nonce_bytes, ct) = decoded.split_at(12);
    let nonce =
        Nonce::try_assume_unique_for_key(nonce_bytes).map_err(|_| "invalid nonce".to_string())?;
    let mut ct_vec = ct.to_vec();
    let key = derive_compaction_key();
    let pt = key
        .open_in_place(nonce, aead::Aad::empty(), &mut ct_vec)
        .map_err(|e| format!("invalid or tampered capsule: {e}"))?;
    let payload: CompactionPayload =
        serde_json::from_slice(pt).map_err(|e| format!("invalid JSON in capsule: {e}"))?;
    Ok(payload.summary)
}

pub fn unseal_compaction_capsule_for_model(
    capsule: &str,
    expected_model: &str,
) -> Result<String, String> {
    if !is_recognized_compaction_capsule(capsule) {
        return Err("unrecognized capsule prefix".to_string());
    }
    let encoded = &capsule[COMPACTION_CAPSULE_PREFIX.len()..];
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|e| format!("decode error: {e}"))?;
    if decoded.len() < 12 + 16 {
        return Err("invalid capsule: payload too short".to_string());
    }
    let (nonce_bytes, ct) = decoded.split_at(12);
    let nonce =
        Nonce::try_assume_unique_for_key(nonce_bytes).map_err(|_| "invalid nonce".to_string())?;
    let mut ct_vec = ct.to_vec();
    let key = derive_compaction_key();
    let pt = key
        .open_in_place(nonce, aead::Aad::empty(), &mut ct_vec)
        .map_err(|e| format!("invalid or tampered capsule: {e}"))?;
    let payload: CompactionPayload =
        serde_json::from_slice(pt).map_err(|e| format!("invalid JSON in capsule: {e}"))?;
    if !expected_model.is_empty() && payload.model != expected_model {
        return Err(format!(
            "model mismatch: capsule sealed for '{}' but requested for '{}'",
            payload.model, expected_model
        ));
    }
    Ok(payload.summary)
}

use crate::compat::events::{CodexEvent, Usage};
use crate::compat::split_data_url;

/// Errors returned during Responses request normalization.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ResponsesError {
    #[error("invalid request: {message}")]
    InvalidRequest {
        message: String,
        param: Option<String>,
    },
    #[error("unsupported feature: {message}")]
    Unsupported {
        message: String,
        param: Option<String>,
    },
}

impl ResponsesError {
    pub fn invalid_request(message: impl Into<String>, param: Option<&str>) -> Self {
        Self::InvalidRequest {
            message: message.into(),
            param: param.map(str::to_string),
        }
    }

    pub fn unsupported(message: impl Into<String>, param: Option<&str>) -> Self {
        Self::Unsupported {
            message: message.into(),
            param: param.map(str::to_string),
        }
    }

    pub fn to_json_value(&self) -> Value {
        let (message, param) = match self {
            Self::InvalidRequest { message, param } => (message, param),
            Self::Unsupported { message, param } => (message, param),
        };
        json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "param": param,
                "code": Value::Null,
            }
        })
    }
}

impl From<ResponsesError> for String {
    fn from(err: ResponsesError) -> Self {
        err.to_string()
    }
}

/// Normalizes an inbound OpenAI Responses request into an OpenAI chat-completions
/// request ready for Devin protobuf conversion.
///
/// Features supported:
/// - `instructions` string -> top-level system message
/// - `input` string or structured array -> chat messages
/// - Base64 data URI vision images (`data:image/...;base64,...`)
/// - Multi-turn tool call history (`function_call` + `function_call_output`)
/// - Reasoning content, signature, and redaction flags
/// - Function tool definitions and forced `tool_choice`
/// - Sampling parameters (`temperature`, `top_p`) and `max_output_tokens` -> `max_tokens`
///
/// Rejections (HTTP 400 equivalent `ResponsesError`):
/// - Remote/stateful server-side context (`previous_response_id`)
/// - Asynchronous background processing (`background = true`)
/// - Server-side response persistence (`store = true`)
/// - Remote image URLs (`http://`, `https://`)
/// - Non-function tools (`web_search`, `file_search`, `computer`, etc.)
/// - Malformed tool histories (unmatched outputs, duplicate call IDs, malformed JSON arguments)
pub fn responses_to_openai(req: &Value) -> Result<Value, ResponsesError> {
    let obj = req
        .as_object()
        .ok_or_else(|| ResponsesError::invalid_request("request body must be an object", None))?;

    // ─── 1. Unsupported stateful/remote/background features ─────────────────
    if let Some(prev_id) = obj.get("previous_response_id") {
        if !prev_id.is_null() {
            return Err(ResponsesError::unsupported(
                "previous_response_id is not supported for Devin models",
                Some("previous_response_id"),
            ));
        }
    }
    if obj.get("background").and_then(Value::as_bool) == Some(true) {
        return Err(ResponsesError::unsupported(
            "background=true is not supported",
            Some("background"),
        ));
    }
    if obj.get("store").and_then(Value::as_bool) == Some(true) {
        return Err(ResponsesError::unsupported(
            "store=true is not supported",
            Some("store"),
        ));
    }

    // ─── 2. Tools validation and translation ─────────────────────────────────
    let mut mapped_tools = Vec::new();
    if let Some(tools_val) = obj.get("tools") {
        let tools_arr = tools_val.as_array().ok_or_else(|| {
            ResponsesError::invalid_request("tools must be an array", Some("tools"))
        })?;

        for tool in tools_arr {
            let tool_type = tool
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("function");
            if tool_type != "function" {
                return Err(ResponsesError::unsupported(
                    format!(
                        "unsupported tool type '{tool_type}': only function tools are supported"
                    ),
                    Some("tools"),
                ));
            }

            let name = tool
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| tool.get("name"))
                .and_then(Value::as_str);
            let name = name.filter(|n| !n.trim().is_empty()).ok_or_else(|| {
                ResponsesError::invalid_request("tool function missing name", Some("tools"))
            })?;

            let description = tool
                .get("function")
                .and_then(|f| f.get("description"))
                .or_else(|| tool.get("description"))
                .cloned();

            let parameters = tool
                .get("function")
                .and_then(|f| f.get("parameters"))
                .or_else(|| tool.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

            let mut function = json!({
                "name": name,
                "parameters": parameters,
            });
            if let Some(desc) = description {
                function["description"] = desc;
            }
            if let Some(strict) = tool
                .get("function")
                .and_then(|f| f.get("strict"))
                .or_else(|| tool.get("strict"))
            {
                function["strict"] = strict.clone();
            }

            mapped_tools.push(json!({
                "type": "function",
                "function": function,
            }));
        }
    }

    // Tool choice mapping
    let mapped_tool_choice = if let Some(choice) = obj.get("tool_choice") {
        match choice {
            Value::String(_) => Some(choice.clone()),
            Value::Object(map) => {
                if let Some(name) = map.get("name").and_then(Value::as_str) {
                    Some(json!({
                        "type": "function",
                        "function": {"name": name}
                    }))
                } else {
                    Some(choice.clone())
                }
            }
            _ => Some(choice.clone()),
        }
    } else {
        None
    };

    // ─── 3. Instructions & Messages Normalization ────────────────────────────
    let mut messages = Vec::new();

    if let Some(instructions) = obj.get("instructions").and_then(Value::as_str) {
        if !instructions.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": instructions,
            }));
        }
    }

    let mut defined_tool_calls: HashSet<String> = HashSet::new();
    let mut answered_tool_calls: HashSet<String> = HashSet::new();

    let target_model = obj.get("model").and_then(Value::as_str).unwrap_or("");

    match obj.get("input") {
        Some(Value::String(text)) => {
            messages.push(json!({
                "role": "user",
                "content": text,
            }));
        }
        Some(Value::Array(items)) => {
            for item in items {
                let item_type = item.get("type").and_then(Value::as_str);

                match item_type {
                    Some("compaction") => {
                        let capsule = item
                            .get("encrypted_content")
                            .or_else(|| item.get("content"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ResponsesError::invalid_request(
                                    "missing compaction encrypted_content",
                                    Some("input"),
                                )
                            })?;

                        let unsealed = unseal_compaction_capsule_for_model(capsule, target_model)
                            .map_err(|err| {
                            ResponsesError::invalid_request(
                                format!("invalid compaction capsule: {err}"),
                                Some("input"),
                            )
                        })?;

                        messages.push(json!({
                            "role": "developer",
                            "content": unsealed,
                        }));
                    }
                    Some("reasoning") => {
                        let kiro_blob = item
                            .get("kiroRedactedReasoning")
                            .and_then(Value::as_str)
                            .or_else(|| {
                                item.get("encrypted_content")
                                    .and_then(Value::as_str)
                                    .filter(|raw| {
                                        serde_json::from_str::<Value>(raw).ok().is_some_and(|v| {
                                            v.get("redactedContent").is_some()
                                                || v.get("reasoningText").is_some()
                                        })
                                    })
                            });
                        if let Some(blob) = kiro_blob {
                            messages.push(json!({
                                "role": "assistant",
                                "content": "",
                                "kiroRedactedReasoning": blob,
                            }));
                        } else if let Some(sig) = item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let summary_text = item
                                .get("summary")
                                .and_then(Value::as_array)
                                .map(|parts| {
                                    parts
                                        .iter()
                                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("")
                                })
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    item.get("content")
                                        .and_then(Value::as_array)
                                        .map(|parts| {
                                            parts
                                                .iter()
                                                .filter_map(|p| {
                                                    p.get("text").and_then(Value::as_str)
                                                })
                                                .collect::<Vec<_>>()
                                                .join("")
                                        })
                                        .filter(|s| !s.is_empty())
                                });
                            if let Some(text) = summary_text {
                                messages.push(json!({
                                    "role": "assistant",
                                    "content": "",
                                    "reasoning_content": text,
                                    "reasoning_signature": sig,
                                }));
                            }
                        }
                    }
                    Some("function_call") => {
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .filter(|id| !id.trim().is_empty())
                            .ok_or_else(|| {
                                ResponsesError::invalid_request(
                                    "missing function_call call_id",
                                    Some("input"),
                                )
                            })?;

                        if !defined_tool_calls.insert(call_id.to_string()) {
                            return Err(ResponsesError::invalid_request(
                                format!("duplicate function_call call_id: '{call_id}'"),
                                Some("input"),
                            ));
                        }

                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|n| !n.trim().is_empty())
                            .ok_or_else(|| {
                                ResponsesError::invalid_request(
                                    "missing function_call name",
                                    Some("input"),
                                )
                            })?;

                        let arguments = match item.get("arguments") {
                            Some(Value::String(s)) => {
                                // Enforce valid JSON argument structure: reject malformed histories
                                if let Err(err) = serde_json::from_str::<serde::de::IgnoredAny>(s) {
                                    return Err(ResponsesError::invalid_request(
                                        format!(
                                            "malformed JSON in function_call arguments for '{name}': {err}"
                                        ),
                                        Some("input"),
                                    ));
                                }
                                s.clone()
                            }
                            Some(Value::Object(map)) => {
                                serde_json::to_string(map).unwrap_or_else(|_| "{}".to_string())
                            }
                            Some(_) => {
                                return Err(ResponsesError::invalid_request(
                                    format!("invalid function_call arguments type for '{name}': must be a JSON string or object"),
                                    Some("input"),
                                ));
                            }
                            None => "{}".to_string(),
                        };

                        // Keep opaque reasoning and its tool use on the same
                        // assistant turn when replaying Responses output items.
                        let mut message = if messages.last().is_some_and(|message| {
                            (message.get("kiroRedactedReasoning").is_some()
                                || message.get("reasoning_signature").is_some())
                                && message["content"] == ""
                                && message.get("tool_calls").is_none()
                        }) {
                            messages.pop().unwrap()
                        } else {
                            json!({"role": "assistant", "content": Value::Null})
                        };
                        message["tool_calls"] = json!([{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments}
                        }]);
                        messages.push(message);
                    }
                    Some("function_call_output") => {
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("tool_call_id"))
                            .and_then(Value::as_str)
                            .filter(|id| !id.trim().is_empty())
                            .ok_or_else(|| {
                                ResponsesError::invalid_request(
                                    "missing function_call_output call_id",
                                    Some("input"),
                                )
                            })?;

                        if !defined_tool_calls.contains(call_id) {
                            return Err(ResponsesError::invalid_request(
                                format!("unmatched function_call_output for call_id: '{call_id}' (no preceding function_call)"),
                                Some("input"),
                            ));
                        }
                        if !answered_tool_calls.insert(call_id.to_string()) {
                            return Err(ResponsesError::invalid_request(
                                format!("duplicate function_call_output for call_id: '{call_id}'"),
                                Some("input"),
                            ));
                        }

                        let output = match item.get("output") {
                            Some(Value::String(s)) => Value::String(s.clone()),
                            Some(Value::Array(parts)) => {
                                let mut mapped = Vec::with_capacity(parts.len());
                                for part in parts {
                                    match part.get("type").and_then(Value::as_str) {
                                        Some("input_text" | "output_text" | "text") => {
                                            if let Some(text) =
                                                part.get("text").and_then(Value::as_str)
                                            {
                                                mapped.push(json!({"type": "text", "text": text}));
                                            }
                                        }
                                        Some("input_image") => {
                                            let url = part
                                                .get("image_url")
                                                .and_then(Value::as_str)
                                                .ok_or_else(|| {
                                                    ResponsesError::invalid_request(
                                                        "missing image_url",
                                                        Some("input"),
                                                    )
                                                })?;
                                            if !url.starts_with("data:") {
                                                return Err(ResponsesError::unsupported(
                                                    "remote image url is unsupported",
                                                    Some("input"),
                                                ));
                                            }
                                            if split_data_url(url).is_none() {
                                                return Err(ResponsesError::invalid_request(
                                                    "invalid base64 data url for image",
                                                    Some("input"),
                                                ));
                                            }
                                            let mut image = json!({"url": url});
                                            if let Some(detail) = part.get("detail") {
                                                image["detail"] = detail.clone();
                                            }
                                            mapped.push(
                                                json!({"type": "image_url", "image_url": image}),
                                            );
                                        }
                                        _ => mapped.push(
                                            json!({"type": "text", "text": part.to_string()}),
                                        ),
                                    }
                                }
                                Value::Array(mapped)
                            }
                            Some(val) => Value::String(val.to_string()),
                            None => Value::String(String::new()),
                        };

                        let mut tool_msg = json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": output,
                        });
                        if item.get("is_error").and_then(Value::as_bool) == Some(true)
                            || item.get("status").and_then(Value::as_str) == Some("error")
                        {
                            tool_msg["is_error"] = json!(true);
                        }
                        messages.push(tool_msg);
                    }
                    Some("configuration_update") => {
                        // Documented cache-preserving effort switch: the item
                        // carries no message content, only the new level. It is
                        // forwarded as an effort marker so the provider adapter
                        // (codex item or Anthropic effort-only system message)
                        // can keep every earlier block inside the cached prefix.
                        if let Some(effort) = item
                            .pointer("/reasoning/effort")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            messages.push(json!({
                                "role": "system",
                                "content": "",
                                "x_effort_update": effort,
                            }));
                        }
                    }
                    _ => {
                        // Regular message turn
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");

                        let mut text_parts = Vec::new();
                        let mut image_parts = Vec::new();
                        let mut reasoning_text: Option<String> = None;
                        let mut reasoning_signature: Option<String> = None;
                        let mut reasoning_redacted = item
                            .get("reasoning_redacted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let kiro_redacted_reasoning = item
                            .get("kiroRedactedReasoning")
                            .and_then(Value::as_str)
                            .map(str::to_string);

                        if let Some(r) = item
                            .get("reasoning_content")
                            .or_else(|| item.get("thinking"))
                            .and_then(Value::as_str)
                        {
                            reasoning_text = Some(r.to_string());
                        }
                        if let Some(sig) = item
                            .get("reasoning_signature")
                            .or_else(|| item.get("signature"))
                            .and_then(Value::as_str)
                        {
                            reasoning_signature = Some(sig.to_string());
                        }

                        match item.get("content") {
                            Some(Value::String(s)) => {
                                text_parts.push(s.clone());
                            }
                            Some(Value::Array(parts)) => {
                                for part in parts {
                                    let ptype = part.get("type").and_then(Value::as_str);
                                    match ptype {
                                        Some("input_text") | Some("text") | Some("output_text") => {
                                            if let Some(t) =
                                                part.get("text").and_then(Value::as_str)
                                            {
                                                text_parts.push(t.to_string());
                                            }
                                        }
                                        Some("input_image") | Some("image_url") => {
                                            let url_opt = part
                                                .get("image_url")
                                                .and_then(|u| {
                                                    u.get("url")
                                                        .and_then(Value::as_str)
                                                        .or_else(|| u.as_str())
                                                })
                                                .or_else(|| {
                                                    part.get("data").and_then(Value::as_str)
                                                })
                                                .or_else(|| {
                                                    part.get("url").and_then(Value::as_str)
                                                });

                                            let Some(url) = url_opt else {
                                                return Err(ResponsesError::invalid_request(
                                                    "missing image_url",
                                                    Some("input"),
                                                ));
                                            };

                                            if !url.starts_with("data:") {
                                                return Err(ResponsesError::unsupported(
                                                    "remote image url is unsupported",
                                                    Some("input"),
                                                ));
                                            }

                                            if split_data_url(url).is_none() {
                                                return Err(ResponsesError::invalid_request(
                                                    "invalid base64 data url for image",
                                                    Some("input"),
                                                ));
                                            }

                                            image_parts.push(json!({
                                                "type": "image_url",
                                                "image_url": {"url": url}
                                            }));
                                        }
                                        Some("input_file") | Some("file") | Some("document") => {
                                            image_parts.push(part.clone());
                                        }
                                        Some("reasoning") | Some("thinking") => {
                                            if let Some(r) = part
                                                .get("reasoning")
                                                .or_else(|| part.get("thinking"))
                                                .or_else(|| part.get("text"))
                                                .and_then(Value::as_str)
                                            {
                                                reasoning_text = Some(r.to_string());
                                            }
                                            if let Some(sig) =
                                                part.get("signature").and_then(Value::as_str)
                                            {
                                                reasoning_signature = Some(sig.to_string());
                                            }
                                            if part.get("redacted").and_then(Value::as_bool)
                                                == Some(true)
                                            {
                                                reasoning_redacted = true;
                                            }
                                        }
                                        Some("reasoning_redacted") => {
                                            reasoning_redacted = true;
                                        }
                                        _ => {
                                            if let Some(t) =
                                                part.get("text").and_then(Value::as_str)
                                            {
                                                text_parts.push(t.to_string());
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }

                        let combined_text = text_parts.join("");
                        let mut msg = json!({"role": role});

                        if !image_parts.is_empty() {
                            let mut full_parts = Vec::new();
                            if !combined_text.is_empty() {
                                full_parts.push(json!({"type": "text", "text": combined_text}));
                            }
                            full_parts.extend(image_parts);
                            msg["content"] = Value::Array(full_parts);
                        } else {
                            msg["content"] = Value::String(combined_text);
                        }

                        if role == "assistant" {
                            if let Some(r) = reasoning_text {
                                msg["reasoning_content"] = json!(r);
                            }
                            if let Some(sig) = reasoning_signature {
                                msg["reasoning_signature"] = json!(sig);
                            }
                            if reasoning_redacted {
                                msg["reasoning_redacted"] = json!(true);
                            }
                            if let Some(blob) = kiro_redacted_reasoning {
                                msg["kiroRedactedReasoning"] = json!(blob);
                            }
                        }

                        messages.push(msg);
                    }
                }
            }
        }
        None => {}
        Some(other) => {
            return Err(ResponsesError::invalid_request(
                format!("invalid input type: expected string or array, got {other:?}"),
                Some("input"),
            ));
        }
    }

    // ─── 4. Build Chat Completions Request Body ──────────────────────────────
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("devin/glm-5-2");

    let mut chat = json!({
        "model": model,
        "messages": messages,
        "stream": obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
    });

    if !mapped_tools.is_empty() {
        chat["tools"] = Value::Array(mapped_tools);
    }
    if let Some(choice) = mapped_tool_choice {
        chat["tool_choice"] = choice;
    }

    if let Some(t) = obj.get("temperature") {
        chat["temperature"] = t.clone();
    }
    if let Some(p) = obj.get("top_p") {
        chat["top_p"] = p.clone();
    }
    if let Some(max_out) = obj
        .get("max_output_tokens")
        .or_else(|| obj.get("max_tokens"))
    {
        chat["max_tokens"] = max_out.clone();
    }

    for key in ["reasoning", "parallel_tool_calls"] {
        if let Some(value) = obj.get(key) {
            chat[key] = value.clone();
        }
    }
    Ok(chat)
}

// ─── Stream Renderer Helpers ─────────────────────────────────────────────────

fn sse_frame(event_name: &str, payload: &Value) -> Bytes {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(b"event: ");
    buf.extend_from_slice(event_name.as_bytes());
    buf.extend_from_slice(b"\ndata: ");
    if serde_json::to_writer(&mut buf, payload).is_err() {
        return Bytes::new();
    }
    buf.extend_from_slice(b"\n\n");
    Bytes::from(buf)
}

fn build_usage_json(usage: Option<&Usage>) -> Value {
    match usage {
        None => Value::Null,
        Some(u) => {
            let mut value = json!({
            "input_tokens": u.prompt_tokens,
            "output_tokens": u.completion_tokens,
            "total_tokens": u.total_tokens,
            "output_tokens_details": {
                "reasoning_tokens": u.reasoning_tokens,
            }
            });
            if u.cached_tokens_known {
                value["input_tokens_details"] = json!({"cached_tokens":u.cached_tokens});
            }
            if u.cache_write_tokens_known {
                if value.get("input_tokens_details").is_none() {
                    value["input_tokens_details"] = json!({});
                }
                value["input_tokens_details"]["cache_write_tokens"] = json!(u.cache_write_tokens);
            }
            value
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum TextItemState {
    Unstarted,
    Open { item_id: String, output_index: u64 },
    Done,
}

#[derive(Debug, Clone)]
struct ToolCallItem {
    item_id: String,
    output_index: u64,
    decoder_index: u64,
    call_id: String,
    name: String,
    arguments: String,
    args_done_emitted: bool,
    item_done_emitted: bool,
}

impl ToolCallItem {
    fn value(&self, status: &str) -> Value {
        if self.name == "web_search" && self.call_id.starts_with("srvtoolu_") {
            let query = serde_json::from_str::<Value>(&self.arguments)
                .ok()
                .and_then(|args| args.get("query").cloned())
                .unwrap_or(Value::Null);
            json!({"id":self.item_id,"type":"web_search_call","status":status,
                "action":{"type":"search","query":query}})
        } else {
            json!({"id":self.item_id,"type":"function_call","status":status,
                "arguments":self.arguments,"call_id":self.call_id,"name":self.name})
        }
    }
}

/// Renderer translating upstream [`CodexEvent`] streams into standard OpenAI
/// Responses SSE frames.
pub struct ResponsesStreamRenderer {
    id: String,
    model: String,
    created: i64,
    created_sent: bool,
    terminated: bool,
    output_limit_reached: bool,
    content_filter_reached: bool,
    /// The provider's own terminal stop reason, when it named one.
    upstream_stop: Option<String>,
    failure: Option<String>,
    usage: Option<Usage>,
    text_accumulator: String,
    reasoning_accumulator: String,
    reasoning_signature: Option<String>,
    reasoning_redacted: bool,
    /// Kiro's opaque redacted blob; carried to the replay surface verbatim.
    kiro_redacted_reasoning: Option<String>,
    text_state: TextItemState,
    tools: Vec<ToolCallItem>,
    next_output_index: u64,
    closed_text: std::collections::BTreeMap<u64, Value>,
    reasoning_index: Option<u64>,
    /// Monotonic `sequence_number` for locally rendered events (Task 9).
    next_sequence: u64,
    emit: bool,
}

impl ResponsesStreamRenderer {
    pub fn new(model: String, created: i64) -> Self {
        Self {
            id: format!("resp_{created}"),
            model,
            created,
            created_sent: false,
            terminated: false,
            output_limit_reached: false,
            content_filter_reached: false,
            upstream_stop: None,
            failure: None,
            usage: None,
            text_accumulator: String::new(),
            reasoning_accumulator: String::new(),
            reasoning_signature: None,
            reasoning_redacted: false,
            kiro_redacted_reasoning: None,
            text_state: TextItemState::Unstarted,
            tools: Vec::new(),
            next_output_index: 0,
            closed_text: std::collections::BTreeMap::new(),
            reasoning_index: None,
            next_sequence: 0,
            emit: true,
        }
    }

    fn push_frame(&mut self, out: &mut Vec<Bytes>, event_name: &str, mut payload: Value) {
        if !self.emit {
            return;
        }
        if let Some(object) = payload.as_object_mut() {
            object.insert("sequence_number".into(), json!(self.next_sequence));
            self.next_sequence += 1;
        }
        out.push(sse_frame(event_name, &payload));
    }

    pub fn terminated(&self) -> bool {
        self.terminated
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    fn ensure_created_frame(&mut self, out: &mut Vec<Bytes>) {
        if !self.created_sent {
            self.created_sent = true;
            if self.emit {
                let payload = json!({
                    "type": "response.created",
                    "response": {
                        "id": self.id,
                        "object": "response",
                        "status": "in_progress",
                        "model": self.model,
                    }
                });
                self.push_frame(out, "response.created", payload);
            }
        }
    }

    fn close_text_item(&mut self, out: &mut Vec<Bytes>) {
        if let TextItemState::Open {
            item_id,
            output_index,
        } = std::mem::replace(&mut self.text_state, TextItemState::Done)
        {
            let item_status = if self.output_limit_reached || self.content_filter_reached {
                "incomplete"
            } else {
                "completed"
            };
            let mut item = json!({
                        "id": item_id,
                        "type": "message",
                        "status": item_status,
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": self.text_accumulator,
                        }]
            });
            if !self.reasoning_accumulator.is_empty() {
                item["reasoning_content"] = json!(self.reasoning_accumulator);
            }
            if let Some(sig) = &self.reasoning_signature {
                item["reasoning_signature"] = json!(sig);
            }
            if self.reasoning_redacted {
                item["reasoning_redacted"] = json!(true);
            }
            if let Some(blob) = &self.kiro_redacted_reasoning {
                item["kiroRedactedReasoning"] = json!(blob);
            }
            if self.emit {
                let payload = json!({"type":"response.output_item.done", "output_index":output_index, "item":item});
                self.push_frame(out, "response.output_item.done", payload);
            }
            self.closed_text.insert(output_index, item);
            self.text_accumulator.clear();
        }
    }

    fn close_tool_item(&mut self, idx: usize, out: &mut Vec<Bytes>) {
        if idx >= self.tools.len() {
            return;
        }
        let args_done = if !self.tools[idx].args_done_emitted {
            self.tools[idx].args_done_emitted = true;
            self.emit.then(|| {
                let tool = &self.tools[idx];
                json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": tool.item_id,
                    "output_index": tool.output_index,
                    "arguments": tool.arguments,
                })
            })
        } else {
            None
        };
        if let Some(payload) = args_done {
            self.push_frame(out, "response.function_call_arguments.done", payload);
        }
        let item_done = if !self.tools[idx].item_done_emitted {
            self.tools[idx].item_done_emitted = true;
            let item_status = if self.output_limit_reached || self.content_filter_reached {
                "incomplete"
            } else {
                "completed"
            };
            self.emit.then(|| {
                let tool = &self.tools[idx];
                json!({
                    "type": "response.output_item.done",
                    "output_index": tool.output_index,
                    "item": tool.value(item_status)
                })
            })
        } else {
            None
        };
        if let Some(payload) = item_done {
            self.push_frame(out, "response.output_item.done", payload);
        }
    }

    fn ensure_reasoning_item(&mut self, out: &mut Vec<Bytes>) -> u64 {
        self.ensure_created_frame(out);
        if let Some(index) = self.reasoning_index {
            return index;
        }
        let index = self.next_output_index;
        self.next_output_index += 1;
        self.reasoning_index = Some(index);
        if self.emit {
            let payload = json!({
                "type":"response.output_item.added", "output_index":index,
                "item":{"id":format!("rs_{index}"),"type":"reasoning","summary":[]}
            });
            self.push_frame(out, "response.output_item.added", payload);
        }
        index
    }

    fn reasoning_item(&self, index: u64) -> Value {
        let mut item = json!({"id":format!("rs_{index}"),"type":"reasoning",
            "summary":if self.reasoning_accumulator.is_empty() { json!([]) }
                else { json!([{"type":"summary_text","text":self.reasoning_accumulator}]) }});
        if let Some(sig) = &self.reasoning_signature {
            item["encrypted_content"] = json!(sig);
        }
        if let Some(blob) = &self.kiro_redacted_reasoning {
            item["kiroRedactedReasoning"] = json!(blob);
        }
        item
    }

    fn close_reasoning_item(&mut self, out: &mut Vec<Bytes>) {
        if let Some(index) = self.reasoning_index {
            if self.emit {
                let payload = json!({
                    "type":"response.output_item.done","output_index":index,
                    "item":self.reasoning_item(index)
                });
                self.push_frame(out, "response.output_item.done", payload);
            }
        }
    }

    pub fn render(&mut self, event: CodexEvent) -> Vec<Bytes> {
        if self.terminated {
            return Vec::new();
        }

        let mut out = Vec::new();

        match event {
            CodexEvent::Created { response_id } => {
                if !response_id.is_empty() {
                    self.id = if response_id.starts_with("resp_") {
                        response_id
                    } else {
                        format!("resp_{response_id}")
                    };
                }
                self.ensure_created_frame(&mut out);
            }
            CodexEvent::ReasoningDelta(delta) => {
                let index = self.ensure_reasoning_item(&mut out);
                self.reasoning_accumulator.push_str(&delta);
                if self.emit {
                    let payload = json!({
                        "type": "response.reasoning_text.delta",
                        "delta": delta,
                        "output_index": index,
                        "item_id": format!("rs_{index}"),
                    });
                    self.push_frame(&mut out, "response.reasoning_text.delta", payload);
                }
            }
            CodexEvent::ReasoningSignature(sig) => {
                self.ensure_reasoning_item(&mut out);
                self.reasoning_signature = Some(sig);
            }
            CodexEvent::ReasoningRedacted => {
                self.ensure_reasoning_item(&mut out);
                self.reasoning_redacted = true;
            }
            CodexEvent::KiroRedactedReasoning(blob) => {
                self.ensure_reasoning_item(&mut out);
                self.kiro_redacted_reasoning = Some(blob);
            }
            CodexEvent::TextDelta(delta) => {
                self.ensure_created_frame(&mut out);

                let (item_id, output_index) = match self.text_state {
                    TextItemState::Unstarted | TextItemState::Done => {
                        let out_idx = self.next_output_index;
                        self.next_output_index += 1;
                        let id = format!("msg_{out_idx}");
                        if self.emit {
                            let added_payload = json!({
                                "type": "response.output_item.added",
                                "output_index": out_idx,
                                "item": {
                                    "id": id,
                                    "type": "message",
                                    "status": "in_progress",
                                    "role": "assistant",
                                    "content": [],
                                }
                            });
                            self.push_frame(&mut out, "response.output_item.added", added_payload);
                            let part_payload = json!({
                                "type": "response.content_part.added",
                                "output_index": out_idx,
                                "content_index": 0,
                                "item_id": id,
                                "part": {
                                    "type": "output_text",
                                    "text": "",
                                }
                            });
                            self.push_frame(&mut out, "response.content_part.added", part_payload);
                        }
                        self.text_state = TextItemState::Open {
                            item_id: id.clone(),
                            output_index: out_idx,
                        };
                        (id, out_idx)
                    }
                    TextItemState::Open {
                        ref item_id,
                        output_index,
                    } => (item_id.clone(), output_index),
                };

                self.text_accumulator.push_str(&delta);
                if self.emit {
                    let payload = json!({
                        "type": "response.output_text.delta",
                        "output_index": output_index,
                        "content_index": 0,
                        "item_id": item_id,
                        "delta": delta,
                    });
                    self.push_frame(&mut out, "response.output_text.delta", payload);
                }
            }
            CodexEvent::ToolCallBegin {
                output_index: decoder_idx,
                call_id,
                name,
            } => {
                self.ensure_created_frame(&mut out);
                // Close any open text item before starting a tool call
                self.close_text_item(&mut out);

                let resp_output_idx = self.next_output_index;
                self.next_output_index += 1;
                let item_id = if name == "web_search" && call_id.starts_with("srvtoolu_") {
                    call_id.clone()
                } else {
                    format!("fc_{resp_output_idx}")
                };

                let tool_item = ToolCallItem {
                    item_id,
                    output_index: resp_output_idx,
                    decoder_index: decoder_idx,
                    call_id,
                    name,
                    arguments: String::new(),
                    args_done_emitted: false,
                    item_done_emitted: false,
                };
                let added_item = self.emit.then(|| tool_item.value("in_progress"));
                self.tools.push(tool_item);

                if let Some(added_item) = added_item {
                    let payload = json!({
                        "type": "response.output_item.added",
                        "output_index": resp_output_idx,
                        "item": added_item
                    });
                    self.push_frame(&mut out, "response.output_item.added", payload);
                }
            }
            CodexEvent::ToolArgsDelta {
                output_index: decoder_idx,
                delta,
            } => {
                self.ensure_created_frame(&mut out);

                let emit = self.emit;
                let payload = self
                    .tools
                    .iter_mut()
                    .find(|t| t.decoder_index == decoder_idx && !t.args_done_emitted)
                    .and_then(|tool| {
                        tool.arguments.push_str(&delta);
                        emit.then(|| {
                            json!({
                                "type": "response.function_call_arguments.delta",
                                "output_index": tool.output_index,
                                "item_id": tool.item_id,
                                "delta": delta,
                            })
                        })
                    });
                if let Some(payload) = payload {
                    self.push_frame(&mut out, "response.function_call_arguments.delta", payload);
                }
            }
            CodexEvent::ContentFilterReached => {
                self.content_filter_reached = true;
            }
            CodexEvent::OutputLimitReached => {
                self.output_limit_reached = true;
            }
            CodexEvent::UpstreamStop { reason, .. } => {
                self.upstream_stop = Some(reason);
            }
            CodexEvent::Completed { usage } => {
                self.ensure_created_frame(&mut out);
                self.close_reasoning_item(&mut out);
                self.close_text_item(&mut out);
                for i in 0..self.tools.len() {
                    self.close_tool_item(i, &mut out);
                }

                self.usage = usage;
                self.terminated = true;

                if self.emit {
                    let resp_val = self.current_response();
                    if self.output_limit_reached || self.content_filter_reached {
                        let payload = json!({
                            "type": "response.incomplete",
                            "response": resp_val,
                        });
                        self.push_frame(&mut out, "response.incomplete", payload);
                    } else {
                        let payload = json!({
                            "type": "response.completed",
                            "response": resp_val,
                        });
                        self.push_frame(&mut out, "response.completed", payload);
                    }
                }
            }
            CodexEvent::Failed { message } => {
                self.close_reasoning_item(&mut out);
                self.close_text_item(&mut out);
                for i in 0..self.tools.len() {
                    self.close_tool_item(i, &mut out);
                }

                self.failure = Some(message.clone());
                self.terminated = true;

                if self.emit {
                    let payload = json!({
                        "type": "response.failed",
                        "response": {
                            "id": self.id,
                            "object": "response",
                            "status": "failed",
                            "error": {
                                "message": message,
                                "type": "server_error",
                            }
                        }
                    });
                    self.push_frame(&mut out, "response.failed", payload);
                }
            }
        }

        out
    }

    pub fn close_unterminated(&mut self) -> Vec<Bytes> {
        self.render(CodexEvent::Failed {
            message: "upstream stream ended before completion".into(),
        })
    }

    /// Assembles the complete canonical Responses JSON response object.
    pub fn current_response(&self) -> Value {
        let mut output_items = self.closed_text.clone();
        if let Some(index) = self.reasoning_index {
            output_items.insert(index, self.reasoning_item(index));
        }
        if let TextItemState::Open {
            ref item_id,
            output_index,
        } = self.text_state
        {
            output_items.insert(
                output_index,
                json!({
                    "id":item_id,"type":"message","status":"in_progress","role":"assistant",
                    "content":[{"type":"output_text","text":self.text_accumulator}]
                }),
            );
        }

        for tool in &self.tools {
            let status = if self.output_limit_reached || self.content_filter_reached {
                "incomplete"
            } else {
                "completed"
            };
            output_items.insert(tool.output_index, tool.value(status));
        }

        let status = if self.failure.is_some() {
            "failed"
        } else if self.output_limit_reached || self.content_filter_reached {
            "incomplete"
        } else if self.terminated {
            "completed"
        } else {
            "in_progress"
        };

        let mut payload = json!({
            "id": self.id,
            "object": "response",
            "created_at": self.created,
            "status": status,
            "model": self.model,
            "output": output_items.into_values().collect::<Vec<_>>(),
            "usage": build_usage_json(self.usage.as_ref()),
        });

        if self.output_limit_reached || self.content_filter_reached {
            payload["incomplete_details"] = json!({"reason": if self.content_filter_reached { "content_filter" } else { "max_output_tokens" }});
        }
        if let Some(ref err) = self.failure {
            payload["error"] = json!({"message": err, "type": "server_error"});
        }

        payload
    }

    pub fn into_response(self) -> Value {
        self.current_response()
    }
}

#[cfg(test)]
mod effort_cache_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn configuration_update_becomes_an_effort_marker() {
        let req = json!({
            "model": "claude-opus-5-5",
            "input": [
                {"role": "user", "content": "a"},
                {"role": "assistant", "content": "b"},
                {"type": "configuration_update", "reasoning": {"effort": "high"}},
                {"role": "user", "content": "c"}
            ]
        });
        let chat = responses_to_openai(&req).expect("valid conversion");
        let messages = chat["messages"].as_array().expect("messages array");
        let marker = messages
            .iter()
            .find(|message| message.get("x_effort_update").is_some())
            .expect("effort marker message");
        assert_eq!(marker["role"], "system");
        assert_eq!(marker["x_effort_update"], "high");
        assert_eq!(messages.len(), 4);
    }
}

/// Aggregates an entire stream of [`CodexEvent`]s into a single canonical Responses
/// JSON response object.
///
/// Reuses [`ResponsesStreamRenderer`] directly to guarantee that stream and
/// non-stream representations are perfectly identical in IDs, structure, and lifecycle.
pub fn responses_response(
    events: &[CodexEvent],
    model: &str,
    created: i64,
) -> Result<Value, String> {
    let mut renderer = ResponsesStreamRenderer::new(model.to_string(), created);
    renderer.emit = false;
    for event in events {
        renderer.render(event.clone());
        if renderer.terminated() {
            break;
        }
    }
    if !renderer.terminated() {
        renderer.close_unterminated();
    }
    if let Some(err) = renderer.failure() {
        return Err(err.to_string());
    }
    Ok(renderer.current_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_claude_controls_survive_translation() {
        let request = json!({"model":"claude-opus-4-6","input":"hi","reasoning":{"effort":"high"},"parallel_tool_calls":false,
            "tools":[{"type":"function","name":"f","parameters":{"type":"object","properties":{}}}]});
        let chat = responses_to_openai(&request).unwrap();
        assert_eq!(chat["reasoning"]["effort"], "high");
        assert_eq!(chat["parallel_tool_calls"], false);
        let claude = crate::compat::claude::openai_to_anthropic(&chat).unwrap();
        assert_eq!(claude["tool_choice"]["disable_parallel_tool_use"], true);
        assert_eq!(claude["output_config"]["effort"], "high");
    }

    #[test]
    fn responses_tool_output_array_retains_image_order() {
        let mut request = json!({"model":"gpt-5","input":[
            {"type":"function_call","call_id":"c","name":"f","arguments":"{}"},
            {"type":"function_call_output","call_id":"c","output":[
                {"type":"input_text","text":"before"},
                {"type":"input_image","image_url":"data:image/png;base64,aGVsbG8=","detail":"high"},
                {"type":"output_text","text":"after"}
            ]}
        ]});
        let chat = responses_to_openai(&request).unwrap();
        assert_eq!(
            chat["messages"][1]["content"][0],
            json!({"type":"text","text":"before"})
        );
        assert_eq!(
            chat["messages"][1]["content"][1]["image_url"]["detail"],
            "high"
        );
        assert_eq!(
            chat["messages"][1]["content"][2],
            json!({"type":"text","text":"after"})
        );
        let translated =
            crate::compat::request::openai_to_codex(&serde_json::to_vec(&chat).unwrap()).unwrap();
        let codex: Value = serde_json::from_slice(&translated.body).unwrap();
        assert_eq!(
            codex["input"][1]["output"],
            json!([
                {"type":"input_text","text":"before"},
                {"type":"input_image","image_url":"data:image/png;base64,aGVsbG8=","detail":"high"},
                {"type":"input_text","text":"after"}
            ])
        );
        for malformed in [
            json!({"type":"input_image"}),
            json!({"type":"input_image","image_url":"data:bad"}),
        ] {
            request["input"][1]["output"][1] = malformed;
            assert!(matches!(
                responses_to_openai(&request),
                Err(ResponsesError::InvalidRequest { .. })
            ));
        }
        request["input"][1]["output"] = json!({"ok":true});
        assert_eq!(
            responses_to_openai(&request).unwrap()["messages"][1]["content"],
            r#"{"ok":true}"#
        );
    }

    #[test]
    fn compact_requests_summary_and_rejects_tool_only_reply() {
        let request = json!({"model":"gpt-5","input":[
            {"role":"user","content":"What is 2+2?"},
            {"type":"compaction_trigger"},{"type":"additional_tools"}
        ],"tools":[],"tool_choice":"required","parallel_tool_calls":true,"text":{"format":{"type":"json_object"}}});
        let normalized = normalize_compaction_request(&request).unwrap();
        for key in ["tools", "tool_choice", "parallel_tool_calls", "text"] {
            assert!(normalized.get(key).is_none());
        }
        assert_eq!(normalized["input"].as_array().unwrap().len(), 2);
        assert_eq!(normalized["input"][1]["role"], "user");
        assert!(!normalized["input"][1]["content"]
            .as_str()
            .unwrap()
            .is_empty());
        assert!(responses_to_openai(&normalized).is_ok());
        let string_input = normalize_compaction_request(&json!({"input":"history"})).unwrap();
        assert_eq!(string_input["input"][0]["content"], "history");
        let tool_only = json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"c"}]}}]});
        let summary = tool_only
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(
            validate_compaction_summary(summary).unwrap_err(),
            json!({"error":{"message":"empty compaction summary","type":"server_error"}})
        );
        assert!(seal_compaction_capsule(summary, "gpt-5").is_err());
        assert!(validate_compaction_summary("  ").is_err());
        let capsule = seal_compaction_capsule("Goals and unfinished work", "gpt-5").unwrap();
        assert_eq!(
            unseal_compaction_capsule_for_model(&capsule, "gpt-5").unwrap(),
            "Goals and unfinished work"
        );
    }

    #[test]
    fn responses_signed_summary_reasoning_roundtrips_with_tool_call() {
        let req = json!({
            "model": "kiro/kimi-k3",
            "input": [
                {"role": "user", "content": "check"},
                {
                    "id": "rs_0",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "thinking step"}],
                    "encrypted_content": ".KTR~~sig-1"
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"/etc/hosts\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "127.0.0.1 localhost"
                }
            ]
        });
        let chat = responses_to_openai(&req).unwrap();
        let kiro = crate::compat::kiro::openai_to_kiro_responses_with_profile_and_session(
            &chat,
            None,
            Some("sess-resp-rt"),
        )
        .unwrap();
        let input = kiro["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        let env: Value =
            serde_json::from_str(input[1]["encrypted_content"].as_str().unwrap()).unwrap();
        assert_eq!(env["reasoningText"]["text"], "thinking step");
        assert_eq!(env["reasoningText"]["signature"], ".KTR~~sig-1");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
    }
}
