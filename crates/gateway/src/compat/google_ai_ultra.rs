//! Google AI Ultra plan endpoint: `interactions:createPerUserQuota`.
//!
//! The plan endpoint speaks the Interactions protocol rather than Gemini's
//! `generateContent`, so requests are rebuilt as `input` steps and replies
//! arrive as `step.*` SSE frames.

use serde_json::{json, Map, Value};

use super::events::{CodexEvent, Usage};

/// Google's documented sentinel for replaying a function call the model did not
/// sign. Gemini rejects an unsigned call in the current turn, which happens
/// whenever a tool loop is resumed from another model's transcript.
pub const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

fn text_part(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn content_parts(content: &Value) -> Vec<Value> {
    match content {
        Value::String(text) => vec![text_part(text)],
        Value::Array(parts) => parts.iter().filter_map(convert_part).collect(),
        _ => Vec::new(),
    }
}

fn convert_part(part: &Value) -> Option<Value> {
    match part.get("type").and_then(Value::as_str)? {
        "text" | "input_text" | "output_text" => {
            part.get("text").and_then(Value::as_str).map(text_part)
        }
        "image" | "image_url" | "input_image" => {
            // Gemini takes inline base64 only; a remote URL cannot be fetched here.
            let url = part
                .get("image_url")
                .and_then(|image| image.get("url").or(Some(image)))
                .and_then(Value::as_str)
                .or_else(|| part.get("image_url").and_then(Value::as_str))?;
            let (mime_type, data) = data_uri(url)?;
            Some(json!({ "type": "image", "mime_type": mime_type, "data": data }))
        }
        _ => None,
    }
}

/// Split `data:<mime>;base64,<payload>`; a bare URL has no inline bytes.
fn data_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64").unwrap_or(meta);
    (!mime.is_empty() && !data.is_empty()).then(|| (mime.to_string(), data.to_string()))
}

pub fn openai_to_interactions(body: &Value, model: &str) -> Result<Value, String> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "the request has no messages array".to_string())?;

    let mut system_instruction: Option<String> = None;
    let mut steps: Vec<Value> = Vec::new();
    // Tracks whether the current assistant turn already carries a signed
    // thought step, so the sentinel is injected at most once per turn.
    let mut signed;

    for message in messages {
        match message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
        {
            "system" | "developer" => {
                // The protocol takes one instruction string, so several system
                // messages are joined in order rather than dropped.
                let text = content_parts(message.get("content").unwrap_or(&Value::Null))
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !text.is_empty() {
                    match &mut system_instruction {
                        Some(existing) => {
                            existing.push_str("\n\n");
                            existing.push_str(&text);
                        }
                        None => system_instruction = Some(text),
                    }
                }
            }
            "user" | "tool" => {
                if message.get("role").and_then(Value::as_str) == Some("tool") {
                    let call_id = message
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let parts = content_parts(message.get("content").unwrap_or(&Value::Null));
                    let text = parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut step = json!({
                        "type": "function_result",
                        "call_id": call_id,
                        "result": text,
                    });
                    if message.get("is_error").and_then(Value::as_bool) == Some(true) {
                        step["is_error"] = json!(true);
                    }
                    steps.push(step);
                } else {
                    let content = content_parts(message.get("content").unwrap_or(&Value::Null));
                    if !content.is_empty() {
                        steps.push(json!({ "type": "user_input", "content": content }));
                    }
                }
            }
            "assistant" => {
                signed = false;
                let content = message.get("content").unwrap_or(&Value::Null);
                let text = content_parts(content)
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    match steps.last_mut() {
                        Some(previous) if previous["type"] == "model_output" => {
                            previous["content"]
                                .as_array_mut()
                                .expect("model_output always carries an array")
                                .push(text_part(&text));
                        }
                        _ => steps.push(json!({
                            "type": "model_output",
                            "content": [text_part(&text)],
                        })),
                    }
                }
                for call in message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let function = call.get("function").cloned().unwrap_or_default();
                    if !signed {
                        steps.push(json!({
                            "type": "thought",
                            "signature": SKIP_THOUGHT_SIGNATURE,
                        }));
                        signed = true;
                    }
                    let arguments = function
                        .get("arguments")
                        .and_then(Value::as_str)
                        .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or(json!({})))
                        .unwrap_or_else(|| json!({}));
                    steps.push(json!({
                        "type": "function_call",
                        "id": call.get("id").and_then(Value::as_str).unwrap_or_default(),
                        "name": function.get("name").and_then(Value::as_str).unwrap_or_default(),
                        "arguments": arguments,
                    }));
                }
            }
            _ => {}
        }
    }

    let mut request = Map::new();
    request.insert("model".into(), json!(model));
    // The plan endpoint prices interactions itself and keeps no transcript, so
    // server-side storage must stay off for a proxy.
    request.insert("store".into(), json!(false));
    request.insert("stream".into(), json!(true));
    if let Some(instruction) = system_instruction {
        request.insert("system_instruction".into(), json!(instruction));
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let function = tool.get("function").unwrap_or(tool);
                let name = function.get("name").and_then(Value::as_str)?;
                let mut entry = json!({ "type": "function", "name": name });
                if let Some(description) = function.get("description").and_then(Value::as_str) {
                    entry["description"] = json!(description);
                }
                if let Some(parameters) = function.get("parameters") {
                    entry["parameters"] = parameters.clone();
                }
                Some(entry)
            })
            .collect();
        if !converted.is_empty() {
            request.insert("tools".into(), json!(converted));
        }
    }

    let mut config = Map::new();
    if let Some(max_tokens) = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
    {
        if !max_tokens.is_null() && !super::gemini::rejects_output_token_limit(model) {
            config.insert("max_output_tokens".into(), max_tokens.clone());
        }
    }
    // Gemini 4 models cannot disable thinking, so a reasoning effort is mapped
    // onto the nearest supported level instead of being passed through blindly.
    if let Some(effort) = body.get("reasoning_effort").and_then(Value::as_str) {
        let level = match effort {
            "low" | "minimal" => "low",
            "medium" => "medium",
            "high" => "high",
            _ => "low",
        };
        config.insert("thinking_level".into(), json!(level));
        config.insert("thinking_summaries".into(), json!("auto"));
    }
    if !config.is_empty() {
        request.insert("generation_config".into(), Value::Object(config));
    }

    request.insert("input".into(), json!(steps));
    Ok(Value::Object(request))
}

pub struct InteractionsDecoder {
    completed: bool,
    status: Option<String>,
    usage: Option<Usage>,
}

impl Default for InteractionsDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl InteractionsDecoder {
    pub fn new() -> Self {
        Self {
            completed: false,
            status: None,
            usage: None,
        }
    }

    /// The interaction status, once `interaction.completed` has been seen.
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub fn decode(&mut self, payload: &[u8], out: &mut Vec<CodexEvent>) {
        if self.completed {
            return;
        }
        // The parser hands over a whole frame, so the `data:` lines are joined
        // here the same way the chat decoder does it.
        let mut joined = Vec::new();
        let mut saw_data = false;
        for line in payload.split(|byte| *byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(rest) = line.strip_prefix(b"data:") else {
                continue;
            };
            saw_data = true;
            joined.extend_from_slice(rest.trim_ascii_start());
            joined.push(b'\n');
        }
        let payload = if saw_data {
            joined.trim_ascii()
        } else {
            payload.trim_ascii()
        };
        let Ok(text) = std::str::from_utf8(payload) else {
            return;
        };
        let text = text.trim();
        if text.is_empty() || text == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return;
        };

        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream error");
            self.completed = true;
            out.push(CodexEvent::Failed {
                message: message.to_string(),
            });
            return;
        }

        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
        match value.get("event_type").and_then(Value::as_str) {
            Some("step.start") => {
                let step = value.get("step").unwrap_or(&Value::Null);
                match step.get("type").and_then(Value::as_str) {
                    Some("function_call") => out.push(CodexEvent::ToolCallBegin {
                        output_index: index,
                        call_id: step
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: step
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    // A pre-signed thought is replayed state, not new reasoning.
                    Some("thought") => {
                        if let Some(signature) = step.get("signature").and_then(Value::as_str) {
                            out.push(CodexEvent::ReasoningSignature(signature.to_string()));
                        }
                    }
                    _ => {}
                }
            }
            Some("step.delta") => {
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            out.push(CodexEvent::TextDelta(text.to_string()));
                        }
                    }
                    Some("thought_summary") | Some("thought") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            out.push(CodexEvent::ReasoningDelta(text.to_string()));
                        }
                    }
                    Some("thought_signature") => {
                        if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                            out.push(CodexEvent::ReasoningSignature(signature.to_string()));
                        }
                    }
                    Some("arguments_delta") => {
                        if let Some(arguments) = delta.get("arguments").and_then(Value::as_str) {
                            out.push(CodexEvent::ToolArgsDelta {
                                output_index: index,
                                delta: arguments.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Some("interaction.completed") => {
                let interaction = value.get("interaction").unwrap_or(&Value::Null);
                self.status = interaction
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(id) = interaction.get("id").and_then(Value::as_str) {
                    out.push(CodexEvent::Created {
                        response_id: id.to_string(),
                    });
                }
                self.usage = interaction.get("usage").map(usage_from);
                self.completed = true;
                out.push(CodexEvent::Completed {
                    usage: self.usage.clone(),
                });
            }
            _ => {}
        }
    }

    /// A stream that closed before `interaction.completed` is an interrupted
    /// turn, not a short answer.
    pub fn finish(&mut self, out: &mut Vec<CodexEvent>) {
        if self.completed {
            return;
        }
        self.completed = true;
        out.push(CodexEvent::Failed {
            message: "Google stream ended before interaction.completed".to_string(),
        });
    }
}

fn usage_from(usage: &Value) -> Usage {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let input = count("total_input_tokens");
    let cached = count("cached_input_tokens");
    Usage {
        prompt_tokens: input.saturating_sub(cached),
        completion_tokens: count("total_output_tokens"),
        total_tokens: count("total_tokens"),
        cached_tokens: cached,
        cached_tokens_known: input > 0,
        reasoning_tokens: count("reasoning_output_tokens"),
        cache_write_tokens: 0,
        cache_write_tokens_known: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: Value) -> Vec<u8> {
        format!("data: {value}\n\n").into_bytes()
    }

    #[test]
    fn image_generation_models_get_no_output_token_limit() {
        let body = json!({
            "messages": [{ "role": "user", "content": "a red apple" }],
            "max_tokens": 1024
        });
        let request = openai_to_interactions(&body, "gemini-nano-banana-3").unwrap();
        assert!(
            request["generation_config"]
                .get("max_output_tokens")
                .is_none(),
            "image models reject max_output_tokens"
        );
    }

    #[test]
    fn text_models_still_get_the_output_token_limit() {
        let body = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 1024
        });
        let request = openai_to_interactions(&body, "gemini-4-hydrogen").unwrap();
        assert_eq!(request["generation_config"]["max_output_tokens"], 1024);
    }

    #[test]
    fn a_chat_request_becomes_input_steps() {
        let body = json!({
            "model": "gemini-4-hydrogen",
            "messages": [
                { "role": "system", "content": "Be brief." },
                { "role": "user", "content": "Hi" },
                { "role": "assistant", "content": "Hello" },
                { "role": "user", "content": "Again" }
            ],
            "max_tokens": 64,
            "reasoning_effort": "high"
        });
        let request = openai_to_interactions(&body, "gemini-4-hydrogen").unwrap();
        assert_eq!(request["model"], "gemini-4-hydrogen");
        assert_eq!(request["store"], false);
        assert_eq!(request["stream"], true);
        assert_eq!(request["system_instruction"], "Be brief.");
        assert_eq!(request["generation_config"]["max_output_tokens"], 64);
        assert_eq!(request["generation_config"]["thinking_level"], "high");
        let input = request["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "user_input");
        assert_eq!(input[0]["content"][0]["text"], "Hi");
        assert_eq!(input[1]["type"], "model_output");
        assert_eq!(input[2]["content"][0]["text"], "Again");
    }

    #[test]
    fn consecutive_assistant_text_merges_into_one_output_step() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "go" },
                { "role": "assistant", "content": "a" },
                { "role": "assistant", "content": "b" }
            ]
        });
        let request = openai_to_interactions(&body, "m").unwrap();
        let input = request["input"].as_array().unwrap();
        assert_eq!(input.len(), 2, "one user step and one merged output step");
        assert_eq!(input[1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_tool_call_gets_the_unsigned_replay_sentinel() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "read it" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{\"p\":1}" } }
                ]},
                { "role": "tool", "tool_call_id": "c1", "content": "done" }
            ]
        });
        let request = openai_to_interactions(&body, "m").unwrap();
        let input = request["input"].as_array().unwrap();
        let thought = input
            .iter()
            .position(|step| step["type"] == "thought")
            .expect("a sentinel thought step precedes the call");
        assert_eq!(input[thought]["signature"], SKIP_THOUGHT_SIGNATURE);
        let call = input
            .iter()
            .find(|step| step["type"] == "function_call")
            .unwrap();
        assert_eq!(call["arguments"]["p"], 1);
        let result = input
            .iter()
            .find(|step| step["type"] == "function_result")
            .unwrap();
        assert_eq!(result["call_id"], "c1");
        assert_eq!(result["result"], "done");
    }

    #[test]
    fn tools_are_converted_from_the_openai_shape() {
        let body = json!({
            "messages": [{ "role": "user", "content": "x" }],
            "tools": [{ "type": "function", "function": {
                "name": "read", "description": "d", "parameters": { "type": "object" }
            }}]
        });
        let request = openai_to_interactions(&body, "m").unwrap();
        assert_eq!(request["tools"][0]["name"], "read");
        assert_eq!(request["tools"][0]["description"], "d");
        assert_eq!(request["generation_config"], Value::Null);
    }

    #[test]
    fn a_remote_image_url_is_dropped_rather_than_faked() {
        let body = json!({ "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } },
            { "type": "text", "text": "look" }
        ]}]});
        let request = openai_to_interactions(&body, "m").unwrap();
        let content = request["input"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "only the text part survives");
        assert_eq!(content[0]["text"], "look");
    }

    #[test]
    fn an_inline_image_is_passed_through() {
        let body = json!({ "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } }
        ]}]});
        let request = openai_to_interactions(&body, "m").unwrap();
        let content = request["input"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mime_type"], "image/png");
        assert_eq!(content[0]["data"], "AAA");
    }

    #[test]
    fn a_request_without_messages_is_refused() {
        let error = openai_to_interactions(&json!({}), "m").unwrap_err();
        assert!(error.contains("messages"), "got: {error}");
    }

    #[test]
    fn the_stream_yields_text_and_a_completion() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(
            &frame(json!({ "event_type": "step.start", "index": 0, "step": { "type": "model_output" } })),
            &mut out,
        );
        decoder.decode(
            &frame(json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "text", "text": "Hi" } })),
            &mut out,
        );
        decoder.decode(
            &frame(json!({ "event_type": "interaction.completed", "interaction": {
                "id": "int_1", "status": "completed",
                "usage": { "total_input_tokens": 104, "cached_input_tokens": 10, "total_output_tokens": 70, "reasoning_output_tokens": 44, "total_tokens": 174 }
            }})),
            &mut out,
        );
        assert!(matches!(&out[0], CodexEvent::TextDelta(text) if text == "Hi"));
        assert!(out.iter().any(
            |event| matches!(event, CodexEvent::Created { response_id } if response_id == "int_1")
        ));
        let usage = out
            .iter()
            .find_map(|event| match event {
                CodexEvent::Completed { usage } => usage.clone(),
                _ => None,
            })
            .expect("a completion carries usage");
        assert_eq!(
            usage.prompt_tokens, 94,
            "cached tokens are not double counted"
        );
        assert_eq!(usage.cached_tokens, 10);
        assert_eq!(usage.reasoning_tokens, 44);
        assert!(decoder.status() == Some("completed"));
    }

    #[test]
    fn tool_arguments_stream_through() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(
            &frame(json!({ "event_type": "step.start", "index": 2, "step": { "type": "function_call", "id": "c1", "name": "read" } })),
            &mut out,
        );
        decoder.decode(
            &frame(json!({ "event_type": "step.delta", "index": 2, "delta": { "type": "arguments_delta", "arguments": "{\"a\":" } })),
            &mut out,
        );
        decoder.decode(
            &frame(json!({ "event_type": "step.delta", "index": 2, "delta": { "type": "arguments_delta", "arguments": "1}" } })),
            &mut out,
        );
        assert!(
            matches!(&out[0], CodexEvent::ToolCallBegin { call_id, name, .. } if call_id == "c1" && name == "read")
        );
        let joined: String = out
            .iter()
            .filter_map(|event| match event {
                CodexEvent::ToolArgsDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(joined, "{\"a\":1}");
    }

    #[test]
    fn a_stream_that_ends_early_is_a_failure() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(
            &frame(json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "text", "text": "Partial" } })),
            &mut out,
        );
        decoder.finish(&mut out);
        assert!(matches!(out.last(), Some(CodexEvent::Failed { .. })));
    }

    #[test]
    fn an_upstream_error_frame_fails_the_turn() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(
            &frame(json!({ "error": { "message": "quota exhausted" } })),
            &mut out,
        );
        assert!(matches!(&out[0], CodexEvent::Failed { message } if message == "quota exhausted"));
    }

    #[test]
    fn a_thought_signature_delta_is_preserved() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(
            &frame(json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "thought_signature", "signature": "c2ln" } })),
            &mut out,
        );
        assert!(
            matches!(&out[0], CodexEvent::ReasoningSignature(signature) if signature == "c2ln")
        );
    }

    #[test]
    fn a_malformed_frame_is_ignored_not_panicked_on() {
        let mut decoder = InteractionsDecoder::new();
        let mut out = Vec::new();
        decoder.decode(b"not json", &mut out);
        decoder.decode(&[0xff, 0xfe], &mut out);
        assert!(out.is_empty());
    }
}
