use serde_json::{json, Map, Value};

use super::events::{CodexEvent, Usage};

pub fn openai_to_kiro(body: &Value) -> Result<Value, String> {
    openai_to_kiro_with_profile(body, None)
}

fn extract_reasoning_text(message: &Value) -> &str {
    message
        .get("reasoning_content")
        .or_else(|| message.get("thinking"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            message
                .get("reasoning_details")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|detail| {
                    detail
                        .get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "reasoning.text")
                })
                .find_map(|detail| detail.get("text").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

fn extract_reasoning_signature(message: &Value) -> Option<&str> {
    message
        .get("reasoning_signature")
        .or_else(|| message.get("signature"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            message
                .get("reasoning_details")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|detail| {
                    detail
                        .get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "reasoning.text")
                })
                .find_map(|detail| {
                    detail
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
        })
}

fn effective_kiro_session_id<'a>(body: &'a Value, session_id: Option<&'a str>) -> Option<&'a str> {
    session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body.get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

fn stable_kiro_conversation_id(session_id: Option<&str>) -> String {
    match session_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sid) => uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("kiro-conv:{sid}").as_bytes(),
        )
        .to_string(),
        None => uuid::Uuid::new_v4().to_string(),
    }
}

pub fn openai_to_kiro_with_profile(
    body: &Value,
    profile_arn: Option<&str>,
) -> Result<Value, String> {
    openai_to_kiro_with_profile_and_session(body, profile_arn, None)
}

pub fn openai_to_kiro_with_profile_and_session(
    body: &Value,
    profile_arn: Option<&str>,
    session_id: Option<&str>,
) -> Result<Value, String> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing model".to_string())?;
    let model = model.strip_prefix("kiro/").unwrap_or(model);
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing messages".to_string())?;

    let mut system = Vec::new();
    let mut conversational = Vec::new();
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let content = text_content(message.get("content").unwrap_or(&Value::Null));
        if role == "system" || role == "developer" {
            if !content.is_empty() {
                system.push(content);
            }
            continue;
        }
        conversational.push((role, content, message));
    }
    if conversational.is_empty() {
        return Err("messages contain no user turn".to_string());
    }

    let mut history = Vec::new();
    for (role, content, message) in conversational {
        if role == "assistant" {
            let mut assistant = json!({ "content": content });
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                assistant["toolUses"] = Value::Array(
                    calls
                        .iter()
                        .map(|call| {
                            let arguments = call["function"]["arguments"]
                                .as_str()
                                .and_then(|raw| serde_json::from_str(raw).ok())
                                .unwrap_or_else(|| json!({}));
                            json!({
                                "toolUseId": normalize_tool_id(call["id"].as_str().unwrap_or_default()),
                                "name": call["function"]["name"],
                                "input": arguments,
                            })
                        })
                        .collect(),
                );
            }
            if let Some(reasoning) = message
                .get("kiroRedactedReasoning")
                .or_else(|| message.get("kiro_redacted_reasoning"))
                .and_then(Value::as_str)
            {
                assistant["reasoningContent"] = json!({"redactedContent": reasoning});
            }
            history.push(json!({ "assistantResponseMessage": assistant }));
        } else {
            let mut user = json!({"content": content, "modelId": model, "origin": mahoquot_providers::KIRO_CLI_ORIGIN,
                "images": images_content(message.get("content").unwrap_or(&Value::Null)),
                "userInputMessageContext": {"toolResults": []}});
            if role == "tool" {
                let id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Kiro tool result missing tool_call_id".to_string())?;
                user["content"] = json!("");
                user["userInputMessageContext"]["toolResults"] = json!([{
                    "toolUseId": normalize_tool_id(id),
                    "content": [{"text": if content.trim().is_empty() { "Tool completed without textual output" } else { &content }}],
                    "status": if message["is_error"].as_bool() == Some(true) { "error" } else { "success" }
                }]);
            }
            if let Some(previous) = history
                .last_mut()
                .and_then(|entry: &mut Value| entry.get_mut("userInputMessage"))
            {
                let text = [
                    previous["content"].as_str().unwrap_or_default(),
                    user["content"].as_str().unwrap_or_default(),
                ]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
                previous["content"] = json!(text);
                previous["images"]
                    .as_array_mut()
                    .unwrap()
                    .extend(user["images"].as_array().unwrap().iter().cloned());
                previous["userInputMessageContext"]["toolResults"]
                    .as_array_mut()
                    .unwrap()
                    .extend(
                        user["userInputMessageContext"]["toolResults"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .cloned(),
                    );
            } else {
                history.push(json!({"userInputMessage": user}));
            }
        }
    }

    let mut context = Map::new();
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let specifications: Vec<Value> = tools
            .iter()
            .filter_map(|tool| tool.get("function"))
            .map(|function| {
                let mut schema = function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                sanitize_tool_schema(&mut schema, function["name"].as_str().unwrap_or(""));
                json!({
                    "toolSpecification": {
                        "name": function["name"],
                        "description": function["description"],
                        "inputSchema": { "json": schema },
                    }
                })
            })
            .collect();
        if !specifications.is_empty() {
            context.insert("tools".to_string(), Value::Array(specifications));
        }
    }

    let mut user_input = if history
        .last()
        .is_some_and(|entry| entry.get("userInputMessage").is_some())
    {
        history.pop().unwrap()["userInputMessage"].take()
    } else {
        json!({"content": "", "modelId": model, "origin": mahoquot_providers::KIRO_CLI_ORIGIN, "userInputMessageContext": {}})
    };
    let current = user_input["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if !system.is_empty() {
        user_input["content"] = json!([system.join("\n\n"), current]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"));
    } else if current.is_empty()
        && user_input
            .pointer("/userInputMessageContext/toolResults")
            .and_then(Value::as_array)
            .is_some_and(|results| !results.is_empty())
    {
        user_input["content"] = json!("Tool results are available in the message context");
    }
    user_input["userInputMessageContext"]
        .as_object_mut()
        .unwrap()
        .extend(context);

    let mut payload = json!({
        "conversationState": {
            "chatTriggerType": "MANUAL",
            "conversationId": stable_kiro_conversation_id(effective_kiro_session_id(body, session_id)),
            "currentMessage": {
                "userInputMessage": user_input
            },
            "history": history,
        }
    });
    if let Some(profile_arn) = profile_arn.filter(|value| !value.is_empty()) {
        payload["profileArn"] = Value::String(profile_arn.to_string());
    }
    Ok(payload)
}

pub fn openai_to_kiro_responses_with_profile(
    body: &Value,
    profile_arn: Option<&str>,
) -> Result<Value, String> {
    openai_to_kiro_responses_with_profile_and_session(body, profile_arn, None)
}

pub fn openai_to_kiro_responses_with_profile_and_session(
    body: &Value,
    profile_arn: Option<&str>,
    session_id: Option<&str>,
) -> Result<Value, String> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing model".to_string())?;
    let model = model.strip_prefix("kiro/").unwrap_or(model);
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing messages".to_string())?;

    let mut system = Vec::new();
    let mut input = Vec::new();
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let content = text_content(message.get("content").unwrap_or(&Value::Null));
        if role == "system" || role == "developer" {
            if !content.is_empty() {
                if input.is_empty() {
                    system.push(content);
                } else {
                    // Preserve the cached prefix: merging a mid-conversation
                    // system/developer turn back into `input[0]` would rewrite
                    // token 0 and bust the entire prompt cache, while Kiro
                    // `/v1/responses` rejects `"role": "developer"` in `input`.
                    input.push(json!({"role": "user", "content": content}));
                }
            }
            continue;
        }
        if role == "assistant" {
            if let Some(reasoning) = message
                .get("kiroRedactedReasoning")
                .or_else(|| message.get("kiro_redacted_reasoning"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                let encrypted = encode_kiro_redacted_reasoning_envelope(reasoning);
                input.push(json!({
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": encrypted,
                }));
            } else if message.get("reasoning_redacted").and_then(Value::as_bool) == Some(true) {
                if let Some(sig) = extract_reasoning_signature(message) {
                    let encrypted = encode_kiro_redacted_reasoning_envelope(sig);
                    input.push(json!({
                        "type": "reasoning",
                        "summary": [],
                        "encrypted_content": encrypted,
                    }));
                }
            } else if let Some(signature) = extract_reasoning_signature(message) {
                // Kiro rejects a replayed thinking block that carries no
                // signature (`400 messages.N.content.0.thinking.signature:
                // Field required`, code `kiro:thinking_signature_invalid`), so
                // unsigned reasoning is dropped while any signed block (even if
                // a chat client replayed `reasoning_details` without
                // `reasoning_content`) is preserved.
                let text = extract_reasoning_text(message);
                let encrypted = encode_kiro_text_reasoning_envelope(text, Some(signature));
                input.push(json!({
                    "type": "reasoning",
                    "summary": [],
                    "encrypted_content": encrypted,
                }));
            }
            if !content.is_empty() {
                input.push(json!({
                    "role": "assistant",
                    "content": content,
                }));
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let arguments = match &call["function"]["arguments"] {
                        Value::String(raw) => raw.clone(),
                        Value::Null => "{}".to_string(),
                        other => other.to_string(),
                    };
                    input.push(json!({
                        "type": "function_call",
                        "call_id": normalize_tool_id(call["id"].as_str().unwrap_or_default()),
                        "name": call["function"]["name"],
                        "arguments": arguments,
                    }));
                }
            }
        } else if role == "tool" {
            let id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Kiro tool result missing tool_call_id".to_string())?;
            let output = if content.trim().is_empty() {
                "Tool completed without textual output".to_string()
            } else {
                content
            };
            input.push(json!({
                "type": "function_call_output",
                "call_id": normalize_tool_id(id),
                "output": output,
            }));
        } else {
            let raw_content = message.get("content").unwrap_or(&Value::Null);
            let imgs = images_content(raw_content);
            let docs = documents_content(raw_content);
            if !imgs.is_empty() || !docs.is_empty() {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(json!({"type": "input_text", "text": content}));
                }
                for img in imgs {
                    let fmt = img["format"].as_str().unwrap_or("png");
                    let bytes = img["source"]["bytes"].as_str().unwrap_or_default();
                    parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:image/{fmt};base64,{bytes}"),
                    }));
                }
                parts.extend(docs);
                if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
            } else if !content.is_empty() {
                input.push(json!({"role": "user", "content": content}));
            }
        }
    }
    if input.is_empty() {
        return Err("messages contain no user turn".to_string());
    }
    if !system.is_empty() {
        // This account class rejects `instructions` with
        // `400 systemPrompt field is not enabled for this user`, so system text
        // rides inside the leading user turn exactly as the chat path does.
        merge_system_into_input(&mut input, &system.join("\n\n"));
    }

    let mut payload = json!({
        "model": model,
        "input": input,
        "stream": true,
        "origin": mahoquot_providers::KIRO_CLI_ORIGIN,
        "metadata": {
            "kiro:agent_mode": "vibe",
            "kiro:conversation_id": stable_kiro_conversation_id(effective_kiro_session_id(body, session_id)),
        },
    });
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let function = tool.get("function").unwrap_or(tool);
                let name = function.get("name")?.as_str()?;
                if name.is_empty() {
                    return None;
                }
                let mut schema = function
                    .get("parameters")
                    .or_else(|| function.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                sanitize_tool_schema(&mut schema, name);
                Some(json!({
                    "type": "function",
                    "name": name,
                    "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                    "parameters": schema,
                }))
            })
            .collect();
        if !converted.is_empty() {
            payload["tools"] = Value::Array(converted);
        }
    }
    let mut reasoning_obj = Map::new();
    if let Some(kind) = body
        .pointer("/reasoning/type")
        .or_else(|| body.pointer("/thinking/type"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        reasoning_obj.insert("type".to_string(), Value::String(kind.to_string()));
    }
    if let Some(raw_effort) = body
        .get("reasoning_effort")
        .or_else(|| body.pointer("/reasoning/effort"))
        .or_else(|| body.pointer("/output_config/effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        let lower = raw_effort.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "none" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            let effort = if lower == "max" && model.starts_with("claude-") {
                "xhigh".to_string()
            } else {
                lower
            };
            reasoning_obj.insert("effort".to_string(), Value::String(effort));
        } else if lower == "auto" && !reasoning_obj.contains_key("type") {
            reasoning_obj.insert("type".to_string(), Value::String("adaptive".to_string()));
        }
    }
    if let Some(summary) = body
        .pointer("/reasoning/summary")
        .or_else(|| body.pointer("/thinking/display"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        reasoning_obj.insert("summary".to_string(), Value::String(summary.to_string()));
    }
    if !reasoning_obj.is_empty() {
        payload["reasoning"] = Value::Object(reasoning_obj);
    }
    if let Some(profile_arn) = profile_arn.filter(|value| !value.is_empty()) {
        payload["profileArn"] = Value::String(profile_arn.to_string());
    }
    Ok(payload)
}

fn normalize_tool_id(id: &str) -> String {
    id.replace('|', "_")
}

fn text_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn documents_content(value: &Value) -> Vec<Value> {
    let Value::Array(blocks) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in blocks {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "input_file" => {
                if let Some(file_data) = block.get("file_data").and_then(Value::as_str) {
                    if !file_data.is_empty() {
                        let filename = block
                            .get("filename")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("document");
                        out.push(json!({
                            "type": "input_file",
                            "filename": filename,
                            "file_data": file_data,
                        }));
                    }
                }
            }
            "file" => {
                let file = block.get("file").unwrap_or(block);
                if let Some(file_data) = file.get("file_data").and_then(Value::as_str) {
                    if !file_data.is_empty() {
                        let filename = file
                            .get("filename")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("document");
                        out.push(json!({
                            "type": "input_file",
                            "filename": filename,
                            "file_data": file_data,
                        }));
                    }
                }
            }
            "document" => {
                if let Some(source) = block.get("source") {
                    let media = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/pdf");
                    let filename = block
                        .get("title")
                        .or_else(|| block.get("filename"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("document");
                    let data_uri = match source.get("type").and_then(Value::as_str) {
                        Some("base64") => source
                            .get("data")
                            .and_then(Value::as_str)
                            .map(|b64| format!("data:{media};base64,{b64}")),
                        Some("text") => source.get("data").and_then(Value::as_str).map(|txt| {
                            use base64::Engine as _;
                            let b64 =
                                base64::engine::general_purpose::STANDARD.encode(txt.as_bytes());
                            format!("data:{media};base64,{b64}")
                        }),
                        _ => None,
                    };
                    if let Some(file_data) = data_uri {
                        out.push(json!({
                            "type": "input_file",
                            "filename": filename,
                            "file_data": file_data,
                        }));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub fn infer_kiro_responses_stream_error_status(err_type: Option<&str>, code: Option<&str>) -> u16 {
    let lower_type = err_type.unwrap_or_default().to_ascii_lowercase();
    let raw_code = code.unwrap_or_default();
    let norm_code = raw_code
        .strip_prefix("kiro:")
        .or_else(|| raw_code.strip_prefix("KIRO:"))
        .unwrap_or(raw_code)
        .to_ascii_uppercase();
    if raw_code == "context_length_exceeded" || norm_code == "CONTENT_LENGTH_EXCEEDS_THRESHOLD" {
        return 413;
    }
    if raw_code == "model_not_found" || lower_type == "not_found" {
        return 404;
    }
    if lower_type == "too_many_requests"
        || raw_code == "rate_limit_exceeded"
        || matches!(
            norm_code.as_str(),
            "USER_REQUEST_RATE_EXCEEDED"
                | "SERVICE_REQUEST_RATE_EXCEEDED"
                | "CREDIT_CONSUMPTION_RATE_EXCEEDED"
                | "INSUFFICIENT_MODEL_CAPACITY"
                | "HOURLY_REQUEST_COUNT"
                | "DAILY_REQUEST_COUNT"
                | "WEEKLY_REQUEST_COUNT"
        )
    {
        return 429;
    }
    if lower_type == "insufficient_quota"
        || raw_code == "credit_balance_exhausted"
        || matches!(
            norm_code.as_str(),
            "MONTHLY_REQUEST_COUNT"
                | "OVERAGE_REQUEST_LIMIT_EXCEEDED"
                | "CONVERSATION_LIMIT_EXCEEDED"
                | "SEAT_UNAVAILABLE"
                | "USAGE_LIMIT_REACHED"
        )
    {
        return 402;
    }
    if raw_code == "access_denied"
        || raw_code == "kiro:model_requires_user_opt_in"
        || matches!(
            norm_code.as_str(),
            "TEMPORARILY_SUSPENDED" | "FEATURE_NOT_SUPPORTED" | "NEW_USER_ACCESS_PAUSED"
        )
    {
        return 403;
    }
    if lower_type == "invalid_request"
        || raw_code.starts_with("invalid_")
        || raw_code.starts_with("unsupported_")
        || raw_code.starts_with("missing_")
    {
        return 400;
    }
    if raw_code == "server_is_overloaded" || norm_code == "MODEL_TEMPORARILY_UNAVAILABLE" {
        return 503;
    }
    500
}

fn images_content(value: &Value) -> Vec<Value> {
    let Value::Array(blocks) = value else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            let url = block
                .get("image_url")
                .and_then(|image| image.get("url"))
                .or_else(|| block.get("imageUrl"))
                .and_then(Value::as_str)?;
            let encoded = url.strip_prefix("data:image/")?;
            let (format, bytes) = encoded.split_once(";base64,")?;
            let format = if format == "jpg" { "jpeg" } else { format };
            matches!(format, "jpeg" | "png" | "gif" | "webp")
                .then(|| json!({"format": format, "source": {"bytes": bytes}}))
        })
        .collect()
}

/// Kiro validates tool input schemas against draft 2020-12. The root must be
/// an object schema; a root-level `array`, an array-of-objects root, and the
/// empty schema all answer `400 kiro:request_body_invalid` (nested arrays are
/// fine). A non-object root therefore degrades to a permissive object - the
/// only repair that keeps the request valid - and the loss is logged because
/// the model then sees a parameter shape the caller never declared.
fn sanitize_tool_schema(schema: &mut Value, tool_name: &str) {
    if schema.is_object() {
        sanitize_schema(schema);
        if schema.get("type").and_then(Value::as_str) == Some("object") {
            return;
        }
    }
    tracing::warn!(
        tool = %tool_name,
        original = %schema,
        "Kiro requires an object root schema; the tool's parameters were replaced with a permissive object"
    );
    *schema = json!({"type": "object", "properties": {}});
}

/// Prepends system text to the first user turn of a Responses `input` array.
fn merge_system_into_input(input: &mut [Value], system: &str) {
    if system.is_empty() {
        return;
    }
    let Some(first_user) = input.iter_mut().find(|entry| {
        entry.get("type").is_none() && entry.get("role").and_then(Value::as_str) == Some("user")
    }) else {
        return;
    };
    match first_user.get_mut("content") {
        Some(Value::String(text)) => {
            *text = if text.is_empty() {
                system.to_string()
            } else {
                format!("{system}\n\n{text}")
            };
        }
        Some(Value::Array(parts)) => {
            parts.insert(0, json!({"type": "input_text", "text": system}));
        }
        _ => {
            first_user["content"] = json!(system);
        }
    }
}

/// Kiro validates tool input schemas against draft 2020-12. Live probes of
/// `runtime.<region>.kiro.dev/v1/responses` show it accepts the ordinary
/// keyword set (`format`, `pattern`, `minLength`, `default`, `title`, `$ref`,
/// `$defs`, `const`, `enum`, `anyOf`, `oneOf`, nested `items`, and
/// `additionalProperties`) and refuses only structural damage:
///
/// - a root that is not an object schema (`root array`, `array of objects`, and
///   the empty schema `{}` all answer `400 kiro:request_body_invalid`), which
///   [`sanitize_tool_schema`] repairs;
/// - `properties` that is present but not an object;
/// - `required` that is present but not an array;
/// - `items` that is present but neither an object nor an array;
/// - a member value that is not a schema at all.
///
/// Everything else is forwarded unchanged: dropping a well-formed keyword only
/// hides the contract from the model without fixing any request.
fn sanitize_schema(value: &mut Value) {
    match value {
        Value::Object(map) => {
            // Shape checks only. See the doc comment above: these are the sole
            // structural faults the upstream rejects. An absent `required` is
            // fine, so only a present-but-wrong shape is removed - which also
            // covers the empty array, itself a rejected shape.
            match map.get("required") {
                Some(Value::Array(names)) if !names.is_empty() => {}
                Some(_) => {
                    map.remove("required");
                }
                None => {}
            }
            if !matches!(map.get("properties"), Some(Value::Object(_))) {
                map.remove("properties");
            }
            if !matches!(map.get("items"), Some(Value::Object(_) | Value::Array(_))) {
                map.remove("items");
            }

            // Property values are schemas; a string or number where a schema
            // belongs is invalid and cannot be repaired, so it is dropped.
            if let Some(Value::Object(props)) = map.get_mut("properties") {
                let invalid: Vec<String> = props
                    .iter()
                    .filter(|(_, value)| !value.is_object())
                    .map(|(name, _)| name.clone())
                    .collect();
                for name in invalid {
                    props.remove(&name);
                }
                for value in props.values_mut() {
                    sanitize_schema(value);
                }
            }

            // Combinators are accepted by the upstream (live probes: `oneOf`,
            // `anyOf`, and nested combinators all answer 200), so a multi-variant
            // combinator is preserved verbatim; replacing it with a permissive
            // object used to erase the real contract from the model's view. A
            // single-variant combinator is flattened because it means exactly
            // what its variant means. Either way the variants are sanitized
            // *before* they are merged, so a keyword that round-trips through
            // the flattening still passes the shape checks.
            for combiner in ["oneOf", "anyOf", "allOf"] {
                if let Some(Value::Array(mut variants)) = map.remove(combiner) {
                    variants.retain(|v| v.is_object());
                    variants.iter_mut().for_each(sanitize_schema);
                    if variants.len() == 1 {
                        if let Value::Object(variant_obj) = variants.remove(0) {
                            for (k, v) in variant_obj {
                                map.entry(k).or_insert(v);
                            }
                        }
                    } else {
                        map.insert(combiner.to_string(), Value::Array(variants));
                    }
                }
            }

            // A declared type may be a string or a union array of strings (both
            // answer 200 upstream). Anything else is malformed and becomes
            // "object" so the schema stays usable.
            match map.get("type") {
                Some(Value::String(_)) => {}
                Some(Value::Array(types))
                    if !types.is_empty() && types.iter().all(Value::is_string) => {}
                Some(_) => {
                    map.insert("type".to_string(), Value::String("object".to_string()));
                }
                None => {
                    // If the node looks like a schema but lacks type, infer a safe one.
                    if map.contains_key("properties")
                        || map.contains_key("required")
                        || map.contains_key("additionalProperties")
                    {
                        map.insert("type".to_string(), Value::String("object".to_string()));
                    } else if map.contains_key("items") {
                        map.insert("type".to_string(), Value::String("array".to_string()));
                    }
                }
            }

            // Ensure object schemas have a properties map (Kiro expects it).
            if map.get("type").and_then(Value::as_str) == Some("object")
                && !map.contains_key("properties")
            {
                map.insert("properties".to_string(), Value::Object(Map::new()));
            }
            // `required` naming a property that is absent is accepted upstream
            // (live probe: 200), so it is forwarded as written rather than
            // silently filtered down to the declared subset.

            match map.get_mut("items") {
                Some(Value::Object(_)) => {
                    let items = map.get_mut("items").expect("checked above");
                    sanitize_schema(items);
                }
                Some(Value::Array(variants)) => variants.iter_mut().for_each(sanitize_schema),
                _ => {}
            }
        }
        Value::Array(values) => values.iter_mut().for_each(sanitize_schema),
        _ => {}
    }
}

/// Upper bound on a single declared AWS event-stream frame. The four-byte
/// length prefix is authoritative before any payload arrives, so an oversized
/// declaration is refused as soon as it is read instead of buffering the
/// payload it promises.
pub const MAX_KIRO_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound on the JSON retained between chunks. A payload that never
/// closes its object would otherwise keep growing for the lifetime of the
/// request.
pub const MAX_KIRO_JSON_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Context window Kiro charges `contextUsagePercentage` against, in tokens.
///
/// The models advertise 1,000,000, but the runtime charges 1.50x per token
/// against that number while every other model charges 1.00x. kiro-lb inverted
/// the measured slopes and landed on 665,853 / 667,824 / 668,300 / 667,364
/// across four models - all within 0.3% of 666,667 - so the percentage is of
/// 666,667, not of the advertised window. Using 1,000,000 here would inflate
/// every derived count by 1.50x.
///
/// Only `claude-opus-5.5` is enabled for Kiro, so one constant covers the
/// closed catalog. Replace with a per-model table before enabling more.
pub const KIRO_CONTEXT_WINDOW_TOKENS: u64 = 666_667;

/// Chars per token used when splitting the context total into input/output.
/// Upstream never reports the split, so the output side is approximated from
/// the text it streamed and the input side is the remainder.
const KIRO_CHARS_PER_TOKEN: u64 = 4;

/// Empirical `kimi-k3` Kiro credit rates per `KIRO_CONTEXT_WINDOW_TOKENS` token
/// (`1 / 603` billing-unit scaling measured across cold, partial-hit, warm, and
/// output-heavy live Kiro `/v1/responses` runs).
const KIMI_K3_UNCACHED_INPUT_CREDITS_PER_TOKEN: f64 = 0.0375 / 603.0;
const KIMI_K3_CACHED_INPUT_CREDITS_PER_TOKEN: f64 = 0.00375 / 603.0;
const KIMI_K3_OUTPUT_CREDITS_PER_TOKEN: f64 = 0.15 / 603.0;
const KIRO_MIN_CREDITS_CACHE_PROMPT_TOKENS: u64 = 1024;
const KIRO_MIN_CREDITS_CACHE_HIT_NOISE_FLOOR: u64 = 256;

fn derive_kiro_cached_tokens(
    model: Option<&str>,
    prompt: u64,
    completion: u64,
    credits: Option<f64>,
) -> (u64, bool) {
    let is_kimi_k3 = model.is_none_or(|m| m.eq_ignore_ascii_case("kimi-k3"));
    let Some(credits) = credits.filter(|c| c.is_finite() && *c > 0.0) else {
        return (0, false);
    };
    if !is_kimi_k3 || prompt < KIRO_MIN_CREDITS_CACHE_PROMPT_TOKENS {
        return (0, false);
    }
    let expected_uncached = (prompt as f64) * KIMI_K3_UNCACHED_INPUT_CREDITS_PER_TOKEN
        + (completion as f64) * KIMI_K3_OUTPUT_CREDITS_PER_TOKEN;
    let saved = expected_uncached - credits;
    if saved <= 0.0 {
        return (0, true);
    }
    let per_token_saving =
        KIMI_K3_UNCACHED_INPUT_CREDITS_PER_TOKEN - KIMI_K3_CACHED_INPUT_CREDITS_PER_TOKEN;
    let raw_cached = (saved / per_token_saving).round() as u64;
    let cached = if raw_cached < KIRO_MIN_CREDITS_CACHE_HIT_NOISE_FLOOR {
        0
    } else {
        raw_cached.min(prompt)
    };
    (cached, true)
}

#[derive(Default)]
pub struct KiroDecoder {
    wire: Vec<u8>,
    framed: Option<bool>,
    buffer: String,
    /// Bytes of a character split across chunk boundaries, awaiting completion.
    pending: Vec<u8>,
    completed: bool,
    /// Why upstream said the turn ended. Kept separate from `completed`
    /// because a Kiro turn is not finished when this arrives: the context
    /// percentage ships in its own later frame.
    stop_reason: Option<String>,
    usage: Option<Usage>,
    /// Authoritative context occupancy reported by upstream. Kiro never sends
    /// `tokenUsage`, but it does send this, and it is the only real signal of
    /// how much context a turn occupied.
    context_usage_percentage: Option<f64>,
    /// Characters of assistant text streamed this turn, used to split the
    /// context total into input and output.
    output_chars: u64,
    current_tool: Option<(String, String, u64)>,
}

impl KiroDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the usage to report when upstream sent `contextUsagePercentage`
    /// but no `tokenUsage`.
    ///
    /// The total is upstream's own context occupancy, so it is measured, not
    /// invented. The input/output split is not reported by upstream: the output
    /// side is approximated from the streamed text and the input side is what
    /// remains, which mirrors how kiro-lb derives `prompt_tokens`.
    fn derived_usage(&self) -> Option<Usage> {
        let percentage = self.context_usage_percentage?;
        if !(percentage.is_finite() && percentage > 0.0) {
            return None;
        }
        let capped = percentage.min(100.0);
        let total_tokens = ((capped / 100.0) * KIRO_CONTEXT_WINDOW_TOKENS as f64).ceil() as u64;
        if total_tokens == 0 {
            return None;
        }
        let completion_tokens = (self.output_chars / KIRO_CHARS_PER_TOKEN).min(total_tokens);
        Some(Usage {
            prompt_tokens: total_tokens.saturating_sub(completion_tokens),
            completion_tokens,
            total_tokens,
            cached_tokens: 0,
            cached_tokens_known: false,
            reasoning_tokens: 0,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
        })
    }

    /// Usage to report: whatever upstream sent verbatim, else the context
    /// derivation, else nothing.
    fn take_usage(&mut self) -> Option<Usage> {
        self.usage.take().or_else(|| self.derived_usage())
    }

    pub fn decode(&mut self, bytes: &[u8], out: &mut Vec<CodexEvent>) {
        if self.completed {
            return;
        }
        self.wire.extend_from_slice(bytes);
        if self.framed.is_none() {
            let first = self
                .wire
                .iter()
                .position(|byte| !byte.is_ascii_whitespace());
            let Some(index) = first else {
                // Whitespace alone never selects a framing, so cap what is
                // otherwise an unbounded run of prefix padding.
                if self.wire.len() > MAX_KIRO_FRAME_BYTES {
                    self.fail("Kiro stream exceeds the frame limit".to_string(), out);
                }
                return;
            };
            self.framed = Some(self.wire[index] != b'{');
        }
        if self.framed == Some(false) {
            let bytes = std::mem::take(&mut self.wire);
            self.decode_json(&bytes, out);
            return;
        }
        let mut consumed = 0usize;
        while !self.completed && self.wire.len().saturating_sub(consumed) >= 12 {
            let slice = &self.wire[consumed..];
            let total = u32::from_be_bytes(slice[..4].try_into().unwrap()) as usize;
            let headers = u32::from_be_bytes(slice[4..8].try_into().unwrap()) as usize;
            if total > MAX_KIRO_FRAME_BYTES {
                self.fail("Kiro frame exceeds the size limit".to_string(), out);
                return;
            }
            if total < 16 || headers > total - 16 {
                self.fail("Invalid Kiro event-stream framing".to_string(), out);
                return;
            }
            if slice.len() < total {
                break;
            }
            let frame = &slice[..total];
            let mut cursor = 12;
            let header_end = 12 + headers;
            let mut error_type = None;
            while cursor < header_end {
                let name_len = frame[cursor] as usize;
                cursor += 1;
                if cursor + name_len >= header_end {
                    self.fail("Invalid Kiro event-stream headers".to_string(), out);
                    return;
                }
                let name = &frame[cursor..cursor + name_len];
                let value_type = frame[cursor + name_len];
                cursor += name_len + 1;
                let value_len = match value_type {
                    0 | 1 => 0,
                    2 => 1,
                    3 => 2,
                    4 => 4,
                    5 | 8 => 8,
                    9 => 16,
                    6 | 7 => {
                        if cursor + 2 > header_end {
                            self.fail("Invalid Kiro event-stream headers".to_string(), out);
                            return;
                        }
                        let len = u16::from_be_bytes(frame[cursor..cursor + 2].try_into().unwrap())
                            as usize;
                        cursor += 2;
                        len
                    }
                    _ => {
                        self.fail("Invalid Kiro event-stream headers".to_string(), out);
                        return;
                    }
                };
                if cursor + value_len > header_end {
                    self.fail("Invalid Kiro event-stream headers".to_string(), out);
                    return;
                }
                if value_type == 7 && name == b":message-type" {
                    let value = &frame[cursor..cursor + value_len];
                    if value == b"exception" || value == b"error" {
                        error_type = Some(String::from_utf8_lossy(value).into_owned());
                    }
                }
                cursor += value_len;
            }
            let payload_start = consumed + header_end;
            let payload_end = consumed + total - 4;
            consumed += total;
            if let Some(error_type) = error_type {
                let value = serde_json::from_slice(&self.wire[payload_start..payload_end])
                    .unwrap_or(Value::Null);
                self.fail(kiro_error_message(&value).unwrap_or(error_type), out);
                return;
            } else {
                self.pending
                    .extend_from_slice(&self.wire[payload_start..payload_end]);
                self.decode_json(&[], out);
                if self.completed {
                    break;
                }
            }
        }
        if consumed > 0 && consumed <= self.wire.len() {
            self.wire.drain(..consumed);
        }
    }

    fn fail(&mut self, message: String, out: &mut Vec<CodexEvent>) {
        self.completed = true;
        let _ = std::mem::take(&mut self.wire);
        let _ = std::mem::take(&mut self.pending);
        let _ = std::mem::take(&mut self.buffer);
        out.push(CodexEvent::Failed { message });
    }

    /// Publishes this turn's single `Completed` event.
    fn complete(&mut self, out: &mut Vec<CodexEvent>) {
        self.completed = true;
        if self.stop_reason.as_deref() == Some("CONTENT_FILTERED") {
            out.push(CodexEvent::ContentFilterReached);
        }
        let usage = self.take_usage();
        out.push(CodexEvent::Completed { usage });
    }

    fn decode_json(&mut self, bytes: &[u8], out: &mut Vec<CodexEvent>) {
        // Chunks arrive unaligned to UTF-8 boundaries, so decode from the
        // accumulated bytes: converting each chunk on its own would replace a
        // trailing partial character with U+FFFD before the next chunk can
        // complete it.
        self.pending.extend_from_slice(bytes);
        let mut pending_consumed = 0usize;
        loop {
            match std::str::from_utf8(&self.pending[pending_consumed..]) {
                Ok(text) => {
                    self.buffer.push_str(text);
                    pending_consumed = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid_upto = error.valid_up_to();
                    if valid_upto > 0 {
                        self.buffer.push_str(
                            std::str::from_utf8(
                                &self.pending[pending_consumed..pending_consumed + valid_upto],
                            )
                            .expect("valid_up_to bounds a valid prefix"),
                        );
                        pending_consumed += valid_upto;
                    }
                    // Advance past a genuine invalid sequence while keeping any
                    // trailing incomplete multi-byte character buffered.
                    match error.error_len() {
                        Some(err_len) => {
                            self.buffer.push('\u{FFFD}');
                            pending_consumed += err_len;
                        }
                        None => break,
                    }
                }
            }
        }
        if pending_consumed > 0 {
            self.pending.drain(..pending_consumed);
        }
        let mut offset = 0usize;
        while let Some((rel_start, rel_end)) = next_json_object(&self.buffer[offset..]) {
            let start = offset + rel_start;
            let end = offset + rel_end;
            offset = end + 1;
            let Ok(value) = serde_json::from_str::<Value>(&self.buffer[start..=end]) else {
                self.fail("Invalid Kiro JSON payload".to_string(), out);
                return;
            };
            if let Some(tokens) = value.get("tokenUsage") {
                let count = |key: &str| tokens.get(key).and_then(Value::as_u64).unwrap_or(0);
                let prompt = count("uncachedInputTokens")
                    .saturating_add(count("cacheReadInputTokens"))
                    .saturating_add(count("cacheWriteInputTokens"));
                let output = count("outputTokens");
                self.usage = Some(Usage {
                    prompt_tokens: prompt,
                    completion_tokens: output,
                    total_tokens: tokens
                        .get("totalTokens")
                        .and_then(Value::as_u64)
                        .unwrap_or_else(|| prompt.saturating_add(output)),
                    cached_tokens: count("cacheReadInputTokens"),
                    cached_tokens_known: tokens
                        .get("cacheReadInputTokens")
                        .and_then(Value::as_u64)
                        .is_some(),
                    cache_write_tokens: count("cacheWriteInputTokens"),
                    cache_write_tokens_known: tokens
                        .get("cacheWriteInputTokens")
                        .and_then(Value::as_u64)
                        .is_some(),
                    reasoning_tokens: 0,
                });
            }
            if let Some(percentage) = value
                .get("contextUsagePercentage")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0)
            {
                self.context_usage_percentage = Some(percentage);
            }
            if let Some(redacted) = value.get("redactedContent").and_then(Value::as_str) {
                out.push(CodexEvent::KiroRedactedReasoning(redacted.to_string()));
            }
            if value.get("__type").is_some() || value.get("error").is_some() {
                self.fail(
                    kiro_error_message(&value).unwrap_or_else(|| "Kiro upstream error".to_string()),
                    out,
                );
                return;
            } else if let Some(content) = value.get("content").and_then(Value::as_str) {
                self.output_chars = self
                    .output_chars
                    .saturating_add(content.chars().count() as u64);
                out.push(CodexEvent::TextDelta(content.to_string()));
            } else if let (Some(name), Some(id)) = (
                value.get("name").and_then(Value::as_str),
                value.get("toolUseId").and_then(Value::as_str),
            ) {
                let index = self.current_tool.as_ref().map_or(0, |tool| tool.2 + 1);
                self.current_tool = Some((id.to_string(), name.to_string(), index));
                out.push(CodexEvent::ToolCallBegin {
                    output_index: index,
                    call_id: id.to_string(),
                    name: name.to_string(),
                });
                if let Some(input) = value.get("input") {
                    out.push(CodexEvent::ToolArgsDelta {
                        output_index: index,
                        delta: input
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| input.to_string()),
                    });
                }
            } else if let Some(input) = value.get("input").and_then(Value::as_str) {
                if let Some((_, _, index)) = &self.current_tool {
                    out.push(CodexEvent::ToolArgsDelta {
                        output_index: *index,
                        delta: input.to_string(),
                    });
                }
            } else if let Some(text) = value.get("text").and_then(Value::as_str) {
                self.output_chars = self
                    .output_chars
                    .saturating_add(text.chars().count() as u64);
                out.push(CodexEvent::ReasoningDelta(text.to_string()));
            } else if let Some(signature) = value.get("signature").and_then(Value::as_str) {
                out.push(CodexEvent::ReasoningSignature(signature.to_string()));
            }
            if let Some(reason) = value.get("stopReason") {
                self.stop_reason = Some(reason.as_str().unwrap_or_default().to_string());
                if self.stop_reason.as_deref() == Some("CONTENT_FILTERED") {
                    // The client only sees Kiro's canned "cannot continue"
                    // sentence; the filter category travels in these details
                    // and is otherwise lost.
                    let details = value
                        .get("stopDetails")
                        .map(Value::to_string)
                        .unwrap_or_default();
                    tracing::warn!(details = %details, "Kiro content filter ended the turn");
                }
            }
            // Ending the turn here used to be wrong: live CodeWhisperer sends
            // `contextUsagePercentage` in a separate `contextUsageEvent` frame
            // that arrives after the `metadataEvent` carrying `stopReason`, so
            // terminating on `stopReason` discarded the only usage signal a
            // Kiro turn ever carries. Only finish once a usage signal is in
            // hand; otherwise keep draining, and let `finish` close the turn.
            if self.stop_reason.is_some()
                && (self.usage.is_some() || self.context_usage_percentage.is_some())
            {
                if offset > 0 && offset <= self.buffer.len() {
                    self.buffer.drain(..offset);
                }
                self.complete(out);
                return;
            }
        }
        if offset > 0 && offset <= self.buffer.len() {
            self.buffer.drain(..offset);
        }
        // Checked after draining every complete object so a large but valid
        // payload is never mistaken for stuck accumulation; only the
        // unterminated remainder is bounded.
        if self.buffer.len() > MAX_KIRO_JSON_BUFFER_BYTES {
            self.fail("Kiro JSON buffer exceeds the size limit".to_string(), out);
        }
    }

    pub fn finish(&mut self, out: &mut Vec<CodexEvent>) {
        if !self.completed {
            if !self.wire.is_empty() || !self.pending.is_empty() || !self.buffer.trim().is_empty() {
                self.fail("Truncated Kiro stream".to_string(), out);
                return;
            }
            self.complete(out);
        }
    }
}

#[derive(Default)]
pub struct KiroResponsesDecoder {
    completed: bool,
    next_tool_index: u64,
    tool_indices: std::collections::HashMap<String, u64>,
    argued_tools: std::collections::HashSet<u64>,
    last_tool_index: Option<u64>,
    text_streamed: bool,
    reasoning_streamed: bool,
    refusal_streamed: bool,
    output_chars: u64,
    reasoning_chars: u64,
}

impl KiroResponsesDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_tool_index(&self, value: &Value, item_id_key: &str) -> Option<u64> {
        let item_id = value
            .get(item_id_key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let call_id = value
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match (item_id, call_id) {
            (None, None) => self.last_tool_index,
            (item_id, call_id) => item_id
                .and_then(|id| self.tool_indices.get(id).copied())
                .or_else(|| call_id.and_then(|id| self.tool_indices.get(id).copied())),
        }
    }

    fn derive_usage(&self, response: Option<&Value>) -> Option<Usage> {
        let usage = response?.get("usage")?;
        let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
        let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
        let total_tokens = usage.get("total_tokens").and_then(Value::as_u64);
        if input_tokens.unwrap_or(0) > 0 || output_tokens.unwrap_or(0) > 0 {
            let prompt = input_tokens.unwrap_or(0);
            let completion = output_tokens.unwrap_or(0);
            let cached = usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64);
            let reasoning = usage
                .pointer("/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            return Some(Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: total_tokens.unwrap_or_else(|| prompt.saturating_add(completion)),
                cached_tokens: cached.unwrap_or(0),
                cached_tokens_known: cached.is_some(),
                reasoning_tokens: reasoning,
                cache_write_tokens: 0,
                cache_write_tokens_known: false,
            });
        }
        let percentage = usage
            .get("kiro:context_usage_percentage")
            .and_then(Value::as_f64)
            .filter(|pct| pct.is_finite() && *pct > 0.0)?;
        let total = ((percentage / 100.0) * KIRO_CONTEXT_WINDOW_TOKENS as f64).round() as u64;
        if total == 0 {
            return None;
        }
        let completion = if self.output_chars == 0 {
            0
        } else {
            self.output_chars.div_ceil(KIRO_CHARS_PER_TOKEN).min(total)
        };
        let reasoning_tokens = if self.reasoning_chars == 0 {
            0
        } else {
            self.reasoning_chars
                .div_ceil(KIRO_CHARS_PER_TOKEN)
                .min(completion)
        };
        let prompt = total.saturating_sub(completion);
        let credits = usage.pointer("/kiro:credits/value").and_then(Value::as_f64);
        let model = response
            .and_then(|r| r.get("model"))
            .and_then(Value::as_str);
        let (cached_tokens, cached_tokens_known) =
            derive_kiro_cached_tokens(model, prompt, completion, credits);
        Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            cached_tokens,
            cached_tokens_known,
            reasoning_tokens,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
        })
    }

    pub fn decode_frame(&mut self, frame: &[u8], out: &mut Vec<CodexEvent>) {
        if self.completed {
            return;
        }
        let Ok(raw) = std::str::from_utf8(frame) else {
            return;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "kiro:keep_alive" => {}
            "response.created" => {
                if let Some(id) = value.pointer("/response/id").and_then(Value::as_str) {
                    out.push(CodexEvent::Created {
                        response_id: id.to_string(),
                    });
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        self.text_streamed = true;
                        self.output_chars = self
                            .output_chars
                            .saturating_add(delta.chars().count() as u64);
                        out.push(CodexEvent::TextDelta(delta.to_string()));
                    }
                }
            }
            "response.output_text.done" => {
                if !self.text_streamed {
                    if let Some(text) = value.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            self.text_streamed = true;
                            self.output_chars = self
                                .output_chars
                                .saturating_add(text.chars().count() as u64);
                            out.push(CodexEvent::TextDelta(text.to_string()));
                        }
                    }
                }
            }
            "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        self.reasoning_streamed = true;
                        let chars = delta.chars().count() as u64;
                        self.output_chars = self.output_chars.saturating_add(chars);
                        self.reasoning_chars = self.reasoning_chars.saturating_add(chars);
                        out.push(CodexEvent::ReasoningDelta(delta.to_string()));
                    }
                }
            }
            "response.reasoning_text.done" | "response.reasoning_summary_text.done" => {
                if !self.reasoning_streamed {
                    if let Some(text) = value.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            self.reasoning_streamed = true;
                            let chars = text.chars().count() as u64;
                            self.output_chars = self.output_chars.saturating_add(chars);
                            self.reasoning_chars = self.reasoning_chars.saturating_add(chars);
                            out.push(CodexEvent::ReasoningDelta(text.to_string()));
                        }
                    }
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        self.refusal_streamed = true;
                        self.output_chars = self
                            .output_chars
                            .saturating_add(delta.chars().count() as u64);
                        out.push(CodexEvent::TextDelta(delta.to_string()));
                    }
                }
            }
            "response.refusal.done" => {
                if !self.refusal_streamed {
                    if let Some(refusal) = value.get("refusal").and_then(Value::as_str) {
                        if !refusal.is_empty() {
                            self.output_chars = self
                                .output_chars
                                .saturating_add(refusal.chars().count() as u64);
                            out.push(CodexEvent::TextDelta(refusal.to_string()));
                        }
                    }
                }
            }
            "response.output_item.added" => {
                let Some(item) = value.get("item") else {
                    return;
                };
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let output_index = self.next_tool_index;
                    self.next_tool_index += 1;
                    if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                        self.tool_indices.insert(item_id.to_string(), output_index);
                    }
                    if !call_id.is_empty() {
                        self.tool_indices.insert(call_id.clone(), output_index);
                    }
                    self.last_tool_index = Some(output_index);
                    out.push(CodexEvent::ToolCallBegin {
                        output_index,
                        call_id,
                        name,
                    });
                    if let Some(args) = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.argued_tools.insert(output_index);
                        self.output_chars = self
                            .output_chars
                            .saturating_add(args.chars().count() as u64);
                        out.push(CodexEvent::ToolArgsDelta {
                            output_index,
                            delta: args.to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = self.resolve_tool_index(&value, "item_id");
                if let (Some(output_index), Some(delta)) =
                    (output_index, value.get("delta").and_then(Value::as_str))
                {
                    if !delta.is_empty() {
                        self.argued_tools.insert(output_index);
                        self.output_chars = self
                            .output_chars
                            .saturating_add(delta.chars().count() as u64);
                        out.push(CodexEvent::ToolArgsDelta {
                            output_index,
                            delta: delta.to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let output_index = self.resolve_tool_index(&value, "item_id");
                if let Some(output_index) = output_index {
                    if !self.argued_tools.contains(&output_index) {
                        if let Some(args) = value
                            .get("arguments")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.argued_tools.insert(output_index);
                            self.output_chars = self
                                .output_chars
                                .saturating_add(args.chars().count() as u64);
                            out.push(CodexEvent::ToolArgsDelta {
                                output_index,
                                delta: args.to_string(),
                            });
                        }
                    }
                }
            }
            "response.output_item.done" => {
                let Some(item) = value.get("item") else {
                    return;
                };
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => {
                        if !self.reasoning_streamed {
                            if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                                for entry in summary {
                                    if let Some(text) = entry
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        self.reasoning_streamed = true;
                                        let chars = text.chars().count() as u64;
                                        self.output_chars = self.output_chars.saturating_add(chars);
                                        self.reasoning_chars =
                                            self.reasoning_chars.saturating_add(chars);
                                        out.push(CodexEvent::ReasoningDelta(text.to_string()));
                                    }
                                }
                            }
                        }
                        if let Some(encrypted) = item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if let Some(event) = decode_kiro_reasoning_envelope(encrypted) {
                                out.push(event);
                            }
                        }
                    }
                    Some("function_call") => {
                        let output_index = self.resolve_tool_index(item, "id");
                        if let Some(output_index) = output_index {
                            if !self.argued_tools.contains(&output_index) {
                                if let Some(args) = item
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    self.argued_tools.insert(output_index);
                                    self.output_chars = self
                                        .output_chars
                                        .saturating_add(args.chars().count() as u64);
                                    out.push(CodexEvent::ToolArgsDelta {
                                        output_index,
                                        delta: args.to_string(),
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = value.get("response");
                let incomplete = event_type == "response.incomplete"
                    || response
                        .and_then(|r| r.get("status"))
                        .and_then(Value::as_str)
                        == Some("incomplete");
                if incomplete {
                    match response
                        .and_then(|r| r.pointer("/incomplete_details/reason"))
                        .and_then(Value::as_str)
                    {
                        Some("max_output_tokens") => out.push(CodexEvent::OutputLimitReached),
                        Some("content_filter") => {
                            // The client only sees Kiro's canned "cannot continue"
                            // sentence; the filter category travels in these
                            // details and is otherwise lost.
                            let details = response
                                .and_then(|r| r.get("incomplete_details"))
                                .map(Value::to_string)
                                .unwrap_or_default();
                            tracing::warn!(
                                details = %details,
                                "Kiro content filter ended the turn"
                            );
                            out.push(CodexEvent::ContentFilterReached);
                        }
                        _ => {}
                    }
                }
                self.completed = true;
                out.push(CodexEvent::Completed {
                    usage: self.derive_usage(response),
                });
            }
            "error" | "response.failed" => {
                let err_obj = if event_type == "error" {
                    value.get("error").unwrap_or(&value)
                } else {
                    value.pointer("/response/error").unwrap_or(&value)
                };
                let message = kiro_error_message(err_obj)
                    .unwrap_or_else(|| "Kiro CreateResponse stream error".to_string());
                self.completed = true;
                out.push(CodexEvent::Failed { message });
            }
            _ => {}
        }
    }

    pub fn finish(&mut self, out: &mut Vec<CodexEvent>) {
        if !self.completed {
            self.completed = true;
            out.push(CodexEvent::Failed {
                message: "Kiro CreateResponse stream ended before completion".into(),
            });
        }
    }
}

fn encode_kiro_redacted_reasoning_envelope(raw: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        if parsed
            .get("redactedContent")
            .and_then(Value::as_str)
            .is_some()
            || parsed
                .pointer("/reasoningText/text")
                .and_then(Value::as_str)
                .is_some()
        {
            return raw.to_string();
        }
    }
    json!({"redactedContent": raw}).to_string()
}

fn encode_kiro_text_reasoning_envelope(text: &str, signature: Option<&str>) -> String {
    let mut inner = Map::new();
    inner.insert("text".to_string(), Value::String(text.to_string()));
    if let Some(sig) = signature {
        inner.insert("signature".to_string(), Value::String(sig.to_string()));
    }
    json!({"reasoningText": Value::Object(inner)}).to_string()
}

fn decode_kiro_reasoning_envelope(raw: &str) -> Option<CodexEvent> {
    let parsed = serde_json::from_str::<Value>(raw).ok()?;
    if let Some(redacted) = parsed
        .get("redactedContent")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        return Some(CodexEvent::KiroRedactedReasoning(redacted.to_string()));
    }
    if parsed
        .pointer("/reasoningText/text")
        .and_then(Value::as_str)
        .is_some()
    {
        if let Some(sig) = parsed
            .pointer("/reasoningText/signature")
            .and_then(Value::as_str)
        {
            return Some(CodexEvent::ReasoningSignature(sig.to_string()));
        }
    }
    None
}

fn kiro_error_message(value: &Value) -> Option<String> {
    [
        value.get("message"),
        value.get("Message"),
        value.pointer("/error/message"),
        value.get("__type"),
        value.get("error"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .map(str::to_string)
}

fn next_json_object(input: &str) -> Option<(usize, usize)> {
    let start = input.find('{')?;
    let mut depth = 0u32;
    let mut string = false;
    let mut escaped = false;
    for (offset, ch) in input[start..].char_indices() {
        if string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                string = false;
            }
            continue;
        }
        match ch {
            '"' => string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, start + offset));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_prior_tool_result_survives_new_user() {
        let body = json!({"model":"kiro/claude-opus-5.5", "messages":[
            {"role":"user","content":"look"},
            {"role":"assistant","content":"", "tool_calls":[{"id":"a|b","function":{"name":"read","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"a|b","is_error":true,"content":[{"type":"text","text":"done"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AQID"}}]},
            {"role":"user","content":"next"}
        ]});
        let wire = openai_to_kiro(&body).unwrap();
        let state = &wire["conversationState"];
        assert_eq!(state["history"].as_array().unwrap().len(), 2);
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["toolUses"][0]["toolUseId"],
            "a_b"
        );
        let user = &state["currentMessage"]["userInputMessage"];
        assert_eq!(user["content"], "next");
        let results = user["userInputMessageContext"]["toolResults"]
            .as_array()
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["toolUseId"], "a_b");
        assert_eq!(results[0]["status"], "error");
        assert_eq!(user["images"][0]["source"]["bytes"], "AQID");
    }

    #[test]
    fn kiro_redacted_reasoning_roundtrips() {
        for with_tool in [false, true] {
            let mut decoder = KiroDecoder::new();
            let mut events = Vec::new();
            decoder.decode(
                &aws_frame("event", br#"{"redactedContent":"opaque-1"}"#),
                &mut events,
            );
            if with_tool {
                decoder.decode(
                    &aws_frame(
                        "event",
                        br#"{"name":"lookup","toolUseId":"call_1","input":"{}","stop":true}"#,
                    ),
                    &mut events,
                );
            }
            decoder.decode(
                &aws_frame("event", br#"{"stopReason":"end_turn"}"#),
                &mut events,
            );
            decoder.finish(&mut events);
            assert!(events.iter().any(|event| matches!(
                event, CodexEvent::KiroRedactedReasoning(blob) if blob == "opaque-1"
            )));
            let mut renderer = super::super::responses::ResponsesStreamRenderer::new(
                "kiro/claude-opus-5.5".into(),
                0,
            );
            let frames: Vec<_> = events
                .into_iter()
                .flat_map(|event| renderer.render(event))
                .collect();
            let completed = frames
                .iter()
                .find_map(|frame| {
                    let text = std::str::from_utf8(frame).unwrap();
                    text.lines().find_map(|line| {
                        let value: Value =
                            serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
                        (value["type"] == "response.completed").then_some(value)
                    })
                })
                .expect("completed Responses SSE event");
            let mut input = vec![json!({"role":"user","content":"hi"})];
            input.extend(
                completed["response"]["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            );
            if with_tool {
                input.push(
                    json!({"type":"function_call_output","call_id":"call_1","output":"found"}),
                );
            } else {
                input.push(json!({"role":"user","content":"next"}));
            }
            let chat = super::super::responses::responses_to_openai(
                &json!({"model":"kiro/claude-opus-5.5","input":input}),
            )
            .unwrap();
            let replay = openai_to_kiro(&chat).unwrap();
            let assistant = &replay["conversationState"]["history"][1]["assistantResponseMessage"];
            assert_eq!(assistant["reasoningContent"]["redactedContent"], "opaque-1");
            if with_tool {
                assert_eq!(assistant["toolUses"][0]["toolUseId"], "call_1");
                assert_eq!(assistant["toolUses"][0]["name"], "lookup");
                assert_eq!(assistant["toolUses"][0]["input"], json!({}));
                assert_eq!(
                    replay["conversationState"]["currentMessage"]["userInputMessage"]
                        ["userInputMessageContext"]["toolResults"][0]["toolUseId"],
                    "call_1"
                );
            }
        }
    }

    #[test]
    fn kiro_metadata_usage_survives_stop_and_eof() {
        for stop in [false, true] {
            let mut metadata = json!({"tokenUsage":{"uncachedInputTokens":10,"cacheReadInputTokens":3,"cacheWriteInputTokens":2,"outputTokens":4,"totalTokens":19}});
            if stop {
                metadata["stopReason"] = json!("end_turn");
            }
            let mut decoder = KiroDecoder::new();
            let mut events = Vec::new();
            decoder.decode(
                &aws_frame("event", &serde_json::to_vec(&metadata).unwrap()),
                &mut events,
            );
            decoder.finish(&mut events);
            let CodexEvent::Completed { usage: Some(usage) } = &events[0] else {
                panic!("missing usage: {events:?}")
            };
            assert_eq!(
                (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens,
                    usage.cached_tokens,
                    usage.cache_write_tokens
                ),
                (15, 4, 19, 3, 2)
            );
            assert!(usage.cached_tokens_known && usage.cache_write_tokens_known);
        }
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(br#"{"tokenUsage":{"cacheReadInputTokens":0,"cacheWriteInputTokens":0},"stopReason":"end_turn"}"#, &mut events);
        assert!(
            matches!(&events[0], CodexEvent::Completed { usage: Some(usage) } if usage.cached_tokens_known && usage.cache_write_tokens_known)
        );
    }

    #[test]
    fn kiro_context_usage_fills_tokens_when_upstream_sends_no_token_usage() {
        // The shape live CodeWhisperer sends: contextUsagePercentage, no
        // tokenUsage. Without this path the turn reports zero tokens.
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame("event", br#"{"content":"abcdefgh"}"#),
            &mut events,
        );
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"contextUsagePercentage":42.0,"stopReason":"end_turn"}"#,
            ),
            &mut events,
        );
        let CodexEvent::Completed { usage: Some(usage) } = &events[1] else {
            panic!("missing usage: {events:?}")
        };
        // 42% of the 666,667 window the runtime actually charges against.
        assert_eq!(usage.total_tokens, 280_001);
        // 8 streamed chars at 4 chars/token.
        assert_eq!(usage.completion_tokens, 2);
        assert_eq!(usage.prompt_tokens, 279_999);
        assert_eq!(
            usage.prompt_tokens + usage.completion_tokens,
            usage.total_tokens
        );
        // Upstream reported no cache detail, so none is invented.
        assert!(!usage.cached_tokens_known && !usage.cache_write_tokens_known);
        assert_eq!((usage.cached_tokens, usage.cache_write_tokens), (0, 0));
    }

    #[test]
    fn kiro_context_usage_is_capped_at_a_full_window() {
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"contextUsagePercentage":180.0,"stopReason":"end_turn"}"#,
            ),
            &mut events,
        );
        let CodexEvent::Completed { usage: Some(usage) } = &events[0] else {
            panic!("missing usage: {events:?}")
        };
        assert_eq!(usage.total_tokens, KIRO_CONTEXT_WINDOW_TOKENS);
    }

    #[test]
    fn kiro_token_usage_wins_over_context_usage() {
        // Both signals present: upstream's own tokenUsage is exact, so the
        // context derivation must not overwrite it.
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"tokenUsage":{"uncachedInputTokens":10,"outputTokens":4,"totalTokens":14},"contextUsagePercentage":42.0,"stopReason":"end_turn"}"#,
            ),
            &mut events,
        );
        let CodexEvent::Completed { usage: Some(usage) } = &events[0] else {
            panic!("missing usage: {events:?}")
        };
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens
            ),
            (10, 4, 14)
        );
    }

    #[test]
    fn kiro_without_any_usage_signal_reports_none() {
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame("event", br#"{"content":"hello","stopReason":"end_turn"}"#),
            &mut events,
        );
        // A turn is not closed on `stopReason` alone: the usage frame follows
        // it, so only EOF proves no usage signal is coming.
        decoder.finish(&mut events);
        assert!(
            matches!(events.last(), Some(CodexEvent::Completed { usage: None })),
            "a turn with no usage signal must not fabricate one: {events:?}"
        );
    }

    #[test]
    fn kiro_content_filtered_stop_reason_is_a_refusal() {
        // Kiro's filter answers 200 with a canned sentence and a metadata frame
        // carrying `stopReason: CONTENT_FILTERED`; reporting that as a plain
        // stop hid the refusal from the client.
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"content":"The selected model cannot continue this conversation."}"#,
            ),
            &mut events,
        );
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"stopReason":"CONTENT_FILTERED","stopDetails":{"refusal":{"category":"REASONING_EXTRACTION"}}}"#,
            ),
            &mut events,
        );
        decoder.decode(
            &aws_frame("event", br#"{"contextUsagePercentage":42.0}"#),
            &mut events,
        );
        let tail = &events[events.len() - 2..];
        assert!(
            matches!(
                tail,
                [
                    CodexEvent::ContentFilterReached,
                    CodexEvent::Completed { usage: Some(_) }
                ]
            ),
            "{events:?}"
        );
    }

    #[test]
    fn kiro_context_usage_after_stop_reason_still_records_usage() {
        // Production order, captured from live CodeWhisperer: the metadata
        // frame carries only `stopReason`, and the percentage arrives in its
        // own `contextUsageEvent` frame afterwards. Terminating on
        // `stopReason` discarded it, which is why every kiro row recorded zero
        // tokens.
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame("event", br#"{"content":"abcdefgh"}"#),
            &mut events,
        );
        decoder.decode(
            &aws_frame("event", br#"{"stopReason":"end_turn"}"#),
            &mut events,
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CodexEvent::Completed { .. })),
            "stopReason must not close the turn before the usage frame arrives: {events:?}"
        );
        decoder.decode(
            &aws_frame("event", br#"{"contextUsagePercentage":42.0}"#),
            &mut events,
        );
        let Some(CodexEvent::Completed { usage: Some(usage) }) = events.last() else {
            panic!("the trailing usage frame must close the turn: {events:?}")
        };
        assert_eq!(usage.total_tokens, 280_001);
        assert_eq!(usage.completion_tokens, 2);
        decoder.finish(&mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, CodexEvent::Completed { .. }))
                .count(),
            1,
            "exactly one Completed event: {events:?}"
        );
    }

    #[test]
    fn kiro_zero_context_usage_is_ignored() {
        // 0% means "not reported" in this field, not "an empty context".
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            &aws_frame(
                "event",
                br#"{"contextUsagePercentage":0.0,"stopReason":"end_turn"}"#,
            ),
            &mut events,
        );
        decoder.finish(&mut events);
        assert!(matches!(
            events.last(),
            Some(CodexEvent::Completed { usage: None })
        ));
    }

    fn aws_frame(message_type: &str, payload: &[u8]) -> Vec<u8> {
        fn crc(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
                }
            }
            !crc
        }
        let mut headers = vec![13];
        headers.extend_from_slice(b":message-type");
        headers.push(7);
        headers.extend_from_slice(&(message_type.len() as u16).to_be_bytes());
        headers.extend_from_slice(message_type.as_bytes());
        let mut frame = ((16 + headers.len() + payload.len()) as u32)
            .to_be_bytes()
            .to_vec();
        frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        frame.extend_from_slice(&crc(&frame).to_be_bytes());
        frame.extend(headers);
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&crc(&frame).to_be_bytes());
        frame
    }

    #[test]
    fn kiro_decoder_fails_on_an_oversized_declared_frame() {
        // Only the twelve-byte prelude is delivered: the decoder must refuse
        // the declared length without waiting for (or buffering) the payload
        // it promises.
        let mut prelude = (MAX_KIRO_FRAME_BYTES as u32 + 1).to_be_bytes().to_vec();
        prelude.extend_from_slice(&0u32.to_be_bytes());
        prelude.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(prelude.len(), 12);

        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(&prelude, &mut events);
        decoder.finish(&mut events);
        assert_failure_terminates(&events);
    }

    #[test]
    fn kiro_decoder_fails_when_the_json_buffer_exceeds_the_cap() {
        let mut payload = br#"{"content":""#.to_vec();
        payload.extend(std::iter::repeat_n(b'a', MAX_KIRO_JSON_BUFFER_BYTES + 1));
        assert!(payload.len() > MAX_KIRO_JSON_BUFFER_BYTES);

        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(&payload, &mut events);
        decoder.finish(&mut events);
        assert_failure_terminates(&events);
    }

    /// A limit breach must surface as an error frame and leave the renderer
    /// terminated, so the stream ends instead of silently truncating (§9).
    fn assert_failure_terminates(events: &[CodexEvent]) {
        assert!(
            matches!(events, [.., CodexEvent::Failed { .. }]),
            "expected a terminal failure, got {events:?}"
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, CodexEvent::Completed { .. })));
        let mut renderer =
            super::super::render::ChunkRenderer::new("kiro/test".to_string(), 0, false);
        let frames: Vec<_> = events
            .iter()
            .cloned()
            .flat_map(|event| renderer.render(event))
            .collect();
        assert!(!frames.is_empty());
        assert!(renderer.terminated());
        assert!(renderer.close_unterminated().is_empty());
    }

    #[test]
    fn clean_aws_eof_completes_without_stop_reason_at_every_split() {
        let mut wire = aws_frame("event", br#"{"content":"hello"}"#);
        wire.extend(aws_frame(
            "event",
            br#"{"name":"lookup","toolUseId":"clean-eof","input":"{}"}"#,
        ));
        for split in 0..=wire.len() {
            let mut decoder = KiroDecoder::new();
            let mut events = Vec::new();
            decoder.decode(&wire[..split], &mut events);
            decoder.decode(&wire[split..], &mut events);
            decoder.finish(&mut events);
            decoder.finish(&mut events);
            assert_eq!(events.first(), Some(&CodexEvent::TextDelta("hello".into())));
            assert_eq!(events.last(), Some(&CodexEvent::Completed { usage: None }));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, CodexEvent::Completed { .. }))
                    .count(),
                1
            );
            assert!(!events
                .iter()
                .any(|event| matches!(event, CodexEvent::Failed { .. })));
        }
    }

    #[test]
    fn error_payload_emits_failed_event_and_prevents_completed() {
        for (payload, expected) in [
            (
                r#"{"__type":"ValidationException","message":"Token limit exceeded"}"#,
                "Token limit exceeded",
            ),
            (
                r#"{"error":"AccessDeniedException","Message":"Denied"}"#,
                "Denied",
            ),
            (r#"{"error":{"message":"Nested denial"}}"#, "Nested denial"),
            (r#"{"__type":"ValidationException"}"#, "ValidationException"),
            (
                r#"{"error":"AccessDeniedException"}"#,
                "AccessDeniedException",
            ),
        ] {
            let mut decoder = KiroDecoder::new();
            let mut events = Vec::new();
            decoder.decode(payload.as_bytes(), &mut events);
            decoder.decode(
                br#"{"stopReason":"end_turn"}{"content":"late"}"#,
                &mut events,
            );
            decoder.finish(&mut events);
            assert!(
                matches!(events.as_slice(), [CodexEvent::Failed { message }] if message == expected),
                "{payload}: {events:?}"
            );
        }
    }

    #[test]
    fn aws_error_frames_fail_at_every_chunk_boundary_after_text() {
        for message_type in ["exception", "error"] {
            let text = aws_frame("event", br#"{"content":"committed"}"#);
            let error = aws_frame(message_type, br#"{"message":"Denied"}"#);
            let stop = aws_frame("event", br#"{"stopReason":"end_turn"}"#);
            let wire = [text, error, stop].concat();
            for split in 0..=wire.len() {
                let mut decoder = KiroDecoder::new();
                let mut events = Vec::new();
                decoder.decode(&wire[..split], &mut events);
                decoder.decode(&wire[split..], &mut events);
                decoder.finish(&mut events);
                assert!(
                    matches!(events.as_slice(), [CodexEvent::TextDelta(text), CodexEvent::Failed { message }] if text == "committed" && message == "Denied"),
                    "{message_type} split {split}: {events:?}"
                );
                let mut renderer =
                    super::super::render::ChunkRenderer::new("kiro/test".to_string(), 0, false);
                let frames: Vec<_> = events
                    .into_iter()
                    .flat_map(|event| renderer.render(event))
                    .collect();
                let payloads: Vec<Value> = frames
                    .iter()
                    .filter(|frame| frame.as_ref() != super::super::render::DONE_FRAME)
                    .map(|frame| serde_json::from_slice(&frame[6..frame.len() - 2]).unwrap())
                    .collect();
                assert_eq!(payloads.last().unwrap()["error"]["message"], "Denied");
                assert!(payloads
                    .iter()
                    .all(|payload| payload["choices"][0]["finish_reason"].is_null()));
                assert!(renderer.terminated());
                assert!(renderer.close_unterminated().is_empty());
            }
        }
    }

    #[test]
    fn normal_message_and_partial_aws_frames_are_not_errors() {
        let wire = [
            aws_frame("event", br#"{"message":"metadata"}"#),
            aws_frame("event", br#"{"content":"hello {world}"}"#),
        ]
        .concat();
        for split in 0..=wire.len() {
            let mut decoder = KiroDecoder::new();
            let mut events = Vec::new();
            decoder.decode(&wire[..split], &mut events);
            decoder.decode(&wire[split..], &mut events);
            decoder.finish(&mut events);
            assert!(
                matches!(events.as_slice(), [CodexEvent::TextDelta(text), CodexEvent::Completed { .. }] if text == "hello {world}"),
                "split {split}: {events:?}"
            );
        }
    }

    #[test]
    fn truncated_aws_frame_fails_instead_of_completing() {
        let wire = aws_frame("event", br#"{"content":"hello"}"#);
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(&wire[..wire.len() - 1], &mut events);
        decoder.finish(&mut events);
        assert!(
            matches!(events.as_slice(), [CodexEvent::Failed { .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn multibyte_split_across_chunks_survives_reassembly() {
        // Network chunks are not aligned to UTF-8 boundaries. Converting each
        // chunk with from_utf8_lossy replaces the trailing partial sequence
        // with U+FFFD before the buffer can rejoin it, corrupting CJK/emoji
        // text and tool-argument JSON.
        let full: Vec<u8> = br#"{"content":""#
            .iter()
            .copied()
            .chain("あい".bytes())
            .chain(br#""}"#.iter().copied())
            .collect();
        // Split inside the first multi-byte character.
        let split = full
            .iter()
            .position(|b| *b == 0xe3)
            .expect("multibyte start")
            + 1;
        let mut decoder = KiroDecoder::new();
        let mut out = Vec::new();
        decoder.decode(&full[..split], &mut out);
        decoder.decode(&full[split..], &mut out);
        let text: String = out
            .iter()
            .filter_map(|event| match event {
                CodexEvent::TextDelta(delta) => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "あい", "chunk split corrupted the text");
        assert!(!text.contains('�'), "decoder emitted replacement chars");
    }

    #[test]
    fn decodes_streamed_tool_call_into_codex_events() {
        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            br#"{"name":"lookup","toolUseId":"call_1"}{"input":"{\"q\":\"x\"}","stop":true}"#,
            &mut events,
        );
        assert!(events.iter().any(|event| matches!(event, CodexEvent::ToolCallBegin { call_id, name, .. } if call_id == "call_1" && name == "lookup")));
        assert!(events.iter().any(
            |event| matches!(event, CodexEvent::ToolArgsDelta { delta, .. } if delta.contains("q"))
        ));
    }

    #[test]
    fn replays_tool_results_images_and_reasoning_on_kiro_wire() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [
                {"role":"user","content":"look"},
                {"role":"assistant","content":"", "kiroRedactedReasoning":"blob", "tool_calls":[{
                    "id":"call|1", "type":"function",
                    "function":{"name":"inspect","arguments":"{}"}
                }]},
                {"role":"tool","tool_call_id":"call|1","content":[
                    {"type":"text","text":"done"},
                    {"type":"image_url","image_url":{"url":"data:image/jpg;base64,abc"}}
                ]}
            ]
        }))
        .unwrap();
        let state = &payload["conversationState"];
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["toolUses"][0]["toolUseId"],
            "call_1"
        );
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["reasoningContent"]["redactedContent"],
            "blob"
        );
        let current = &state["currentMessage"]["userInputMessage"];
        assert_eq!(
            current["userInputMessageContext"]["toolResults"][0]["toolUseId"],
            "call_1"
        );
        assert_eq!(
            current["userInputMessageContext"]["toolResults"][0]["content"][0]["text"],
            "done"
        );
        assert_eq!(current["images"][0]["format"], "jpeg");
        assert_eq!(current["images"][0]["source"]["bytes"], "abc");
    }

    #[test]
    fn profile_reasoning_and_object_tool_input_follow_reference_wire() {
        let payload = openai_to_kiro_with_profile(
            &json!({
                "model":"kiro/claude-opus-5.5",
                "messages":[{"role":"user","content":"hi"}]
            }),
            Some("arn:aws:codewhisperer:us-east-1:123:profile/abc"),
        )
        .expect("translation");
        assert_eq!(
            payload["profileArn"],
            "arn:aws:codewhisperer:us-east-1:123:profile/abc"
        );

        let mut decoder = KiroDecoder::new();
        let mut events = Vec::new();
        decoder.decode(
            br#"{"text":"internal"}{"name":"bash","toolUseId":"call_1","input":{"cmd":"ls"}}"#,
            &mut events,
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, CodexEvent::TextDelta(text) if text == "internal")));
        assert!(events.iter().any(
            |event| matches!(event, CodexEvent::ToolArgsDelta { delta, .. } if delta.contains("ls"))
        ));
    }

    #[test]
    fn sanitize_schema_preserves_accepted_keywords_and_flattens_single_variant_unions() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "do_thing",
                    "description": "d",
                    "parameters": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "a": {
                                "oneOf": [
                                    {"type":"string","format":"date-time","pattern":"^x"},
                                    {"type":"number"}
                                ]
                            },
                            "b": {
                                "type": "object",
                                "properties": {"x": {"type":"string","minLength":1}},
                                "required": [],
                                "additionalProperties": false
                            },
                            "c": {
                                "anyOf": [{"type":"string"}]
                            }
                        },
                        "required": ["a", "ghost"]
                    }
                }
            }]
        }))
        .expect("translation");

        let schema = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"];
        // Every keyword below answers 200 on the live endpoint, so it survives.
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)));
        // `required` is forwarded as written, including a name with no property.
        let req = schema["required"].as_array().expect("required array");
        assert_eq!(req, &vec![json!("a"), json!("ghost")]);

        let props = schema["properties"].as_object().expect("props");
        // A multi-variant combinator is preserved: the upstream accepts it.
        let a = &props["a"];
        let variants = a["oneOf"].as_array().expect("oneOf preserved");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["format"], json!("date-time"));
        assert_eq!(variants[0]["pattern"], json!("^x"));

        // b: an empty required is the one shape upstream rejects, so it goes.
        let b = &props["b"];
        assert!(b.get("required").is_none());
        assert_eq!(b.get("additionalProperties"), Some(&json!(false)));
        let bx = &b["properties"]["x"];
        assert_eq!(bx["minLength"], json!(1));
        assert_eq!(bx.get("type").and_then(Value::as_str), Some("string"));

        // c: single-variant anyOf flattened
        let c = &props["c"];
        assert!(c.get("anyOf").is_none());
        assert_eq!(c.get("type").and_then(Value::as_str), Some("string"));
    }

    /// The live `todo` schema (dumped from the 400 that started this) carries a
    /// stray `"type": "array"` member beside real properties, and properties
    /// literally named `type`/`items`/`properties`. Sanitizing the `properties`
    /// map as if it were a schema used to inject `"type"` into that map, which
    /// draft 2020-12 rejects.
    #[test]
    fn sanitize_schema_keeps_property_names_that_shadow_keywords() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "todo",
                    "description": "d",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "op": {"type": "string"},
                            "list": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "phase": {"type": "string"},
                                        "items": {"type": "array", "items": {"type": "string"}},
                                        "type": "array"
                                    },
                                    "required": ["phase", "items"]
                                }
                            },
                            "type": "array",
                            "title": {"type": "string"},
                            "default": {"type": "string"},
                            "properties": {"type": "string"},
                            "items": {"type": "string"}
                        }
                    }
                }
            }]
        }))
        .expect("translation");

        let schema = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"];
        let props = schema["properties"].as_object().expect("props");

        // The stray string member is not a schema and is dropped; crucially the
        // container itself never gains a keyword of its own, which is what made
        // draft 2020-12 reject the tool.
        assert!(props.get("type").is_none());
        // Object-valued properties named after schema keywords survive instead
        // of being deleted by the container's DROP_KEYS pass.
        assert_eq!(props["title"], json!({"type": "string"}));
        assert_eq!(props["default"], json!({"type": "string"}));
        assert_eq!(props["properties"], json!({"type": "string"}));
        assert_eq!(props["items"], json!({"type": "string"}));

        let list = &props["list"];
        assert_eq!(list["type"], "array");
        let inner = &list["items"];
        assert_eq!(inner["type"], "object");
        let inner_props = inner["properties"].as_object().expect("inner props");
        assert!(inner_props.get("type").is_none());
        assert_eq!(inner_props["items"]["type"], "array");
        assert_eq!(inner["required"], json!(["phase", "items"]));
    }

    /// A root `array` schema is refused as `Improperly formed request` by a
    /// different validation path than the draft one, so the root degrades to a
    /// permissive object while nested arrays stay intact.
    #[test]
    fn sanitize_tool_schema_degrades_non_object_root() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{
                "type": "function",
                "function": {"name": "arr", "description": "d", "parameters": {"type": "array", "items": {"type": "string"}}}
            }, {
                "type": "function",
                "function": {"name": "none", "description": "d"}
            }]
        }))
        .expect("translation");

        let tools = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"];
        let arr = &tools[0]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(arr["type"], "object");
        assert_eq!(arr["properties"], json!({}));
        // Nested arrays are legal and must not be flattened by the root guard.
        let nested = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{
                "type": "function",
                "function": {"name": "t", "description": "d", "parameters": {
                    "type": "object",
                    "properties": {"tags": {"type": "array", "items": {"type": "string"}}}
                }}
            }]
        }))
        .unwrap();
        let tags = &nested["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"]
            ["properties"]["tags"];
        assert_eq!(tags["type"], "array");
        assert_eq!(tags["items"]["type"], "string");
        // A tool without parameters still gets a valid object schema.
        let none = &tools[1]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(none["type"], "object");
    }

    /// Union combinators are accepted upstream (live probes of `oneOf`,
    /// `anyOf`, and nested combinators all answer 200), so a multi-variant
    /// combinator used to be replaced by a permissive object, which erased the
    /// real parameter contract from the model's view. It must survive intact.
    #[test]
    fn sanitize_schema_preserves_multi_variant_combinators() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{"type":"function","function":{"name":"t","description":"d","parameters":
                {"type":"object","properties":{
                    "value": {"oneOf":[{"type":"string"},{"type":"number"}]},
                    "tags": {"anyOf":[{"type":"string"},{"type":"null"}]}
                }}
            }}]
        }))
        .unwrap();
        let props = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"]
            ["properties"];
        let value = props["value"]["oneOf"].as_array().expect("oneOf preserved");
        assert_eq!(value.len(), 2);
        assert_eq!(value[0]["type"], json!("string"));
        assert_eq!(value[1]["type"], json!("number"));
        let tags = props["tags"]["anyOf"].as_array().expect("anyOf preserved");
        assert_eq!(tags.len(), 2);
    }

    /// A single-variant combinator means exactly what its variant means, so it
    /// is flattened - but the variant must still pass the shape checks after
    /// being merged. Previously the merge happened after sanitizing, so a
    /// `required` that is not an array, or an empty one, leaked through.
    #[test]
    fn sanitize_schema_rechecks_merged_single_variant() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{"type":"function","function":{"name":"t","description":"d","parameters":
                {"type":"object","properties":{
                    "a": {"oneOf":[{"type":"object","required":[],"properties":{"x":{"type":"string"}}}]}
                }}
            }}]
        }))
        .unwrap();
        let a = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"]
            ["properties"]["a"];
        assert!(a.get("oneOf").is_none(), "single variant flattened");
        assert_eq!(a["type"], json!("object"));
        // An empty `required` is a shape the upstream rejects, so it must not
        // survive the merge.
        assert!(a.get("required").is_none(), "empty required leaked: {a}");
    }

    /// `required` is forwarded as written, including a name with no matching
    /// property: the live endpoint answers 200 for that shape, and filtering it
    /// only hid the contract from the model.
    #[test]
    fn sanitize_schema_forwards_required_with_unknown_names() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{"type":"function","function":{"name":"t","description":"d","parameters":
                {"type":"object","required":["a","ghost"],"properties":{"a":{"type":"string"}}}
            }}]
        }))
        .unwrap();
        let schema = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(schema["required"], json!(["a", "ghost"]));
    }

    /// Union `type` arrays are accepted upstream, so they reach the wire intact.
    #[test]
    fn sanitize_schema_preserves_type_unions() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{"type":"function","function":{"name":"t","description":"d","parameters":
                {"type":"object","properties":{"a":{"type":["string","null"]}}}
            }}]
        }))
        .unwrap();
        let a = &payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"][0]["toolSpecification"]["inputSchema"]["json"]
            ["properties"]["a"];
        assert_eq!(a["type"], json!(["string", "null"]));
    }

    /// Some Kiro account classes answer `400 systemPrompt field is not enabled
    /// for this user` with `param: instructions`, so the Responses path must not
    /// send `instructions`; the system text belongs to the leading user turn.
    #[test]
    fn responses_path_merges_system_into_first_user_turn_instead_of_instructions() {
        let payload = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/claude-opus-5.5",
                "messages": [
                    {"role":"system","content":"be brief"},
                    {"role":"system","content":"stay in Korean"},
                    {"role":"user","content":"ping"},
                    {"role":"user","content":"pong"}
                ]
            }),
            None,
        )
        .expect("translation");

        assert!(payload.get("instructions").is_none());
        let input = payload["input"].as_array().expect("input");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"], "be brief\n\nstay in Korean\n\nping");
        // Only the first user turn carries the system text.
        assert_eq!(input[1]["content"], "pong");

        // Structured content keeps its parts and gains a leading system part.
        let parts = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/claude-opus-5.5",
                "messages": [
                    {"role":"system","content":"be brief"},
                    {"role":"user","content":[{"type":"text","text":"see image"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AQID"}}]}
                ]
            }),
            None,
        )
        .expect("translation");
        let input = parts["input"].as_array().expect("input");
        assert!(parts.get("instructions").is_none());
        let content = input[0]["content"].as_array().expect("parts");
        assert_eq!(
            content[0],
            json!({"type": "input_text", "text": "be brief"})
        );
        assert_eq!(content[1]["type"], "input_text");
        assert_eq!(content[2]["type"], "input_image");
    }

    /// Kiro rejects a replayed thinking block with no signature
    /// (`400 messages.N.content.0.thinking.signature: Field required`, code
    /// `kiro:thinking_signature_invalid`). The transcript cannot reconstruct a
    /// signature, so unsigned reasoning is dropped rather than replayed.
    #[test]
    fn responses_path_drops_unsigned_reasoning_instead_of_replaying_it() {
        let payload = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/claude-opus-5.5",
                "messages": [
                    {"role":"user","content":"ping"},
                    {"role":"assistant","content":"pong","reasoning_content":"unsigned"},
                    {"role":"user","content":"again"}
                ]
            }),
            None,
        )
        .expect("translation");
        let input = payload["input"].as_array().expect("input");
        assert!(
            input.iter().all(|item| item["type"] != "reasoning"),
            "unsigned reasoning must not be replayed: {input:?}"
        );
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"], "pong");

        // A signed block is still replayed with its signature intact.
        let signed = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/claude-opus-5.5",
                "messages": [
                    {"role":"user","content":"ping"},
                    {"role":"assistant","content":"pong",
                     "reasoning_content":"signed","reasoning_signature":"sig-1"}
                ]
            }),
            None,
        )
        .expect("translation");
        let input = signed["input"].as_array().expect("input");
        let reasoning = input
            .iter()
            .find(|item| item["type"] == "reasoning")
            .expect("signed reasoning is replayed");
        let envelope: Value =
            serde_json::from_str(reasoning["encrypted_content"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["reasoningText"]["text"], "signed");
        assert_eq!(envelope["reasoningText"]["signature"], "sig-1");
    }

    /// Real tool shapes from the 400 dump. Only the structural faults are
    /// repaired: a keyword the upstream accepts (a `const`, a nested array
    /// parameter, a `required` name with no property) is forwarded as written.
    #[test]
    fn sanitize_schema_repairs_real_kiro_400_dump_shapes() {
        let payload = openai_to_kiro(&json!({
            "model": "kiro/claude-opus-5.5",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [
                {"type":"function","function":{
                    "name":"show_html_page","description":"d",
                    "parameters":{
                        "type":"object",
                        "properties":{"html":{"type":"string"},"height":{"type":"integer"}},
                        "required":["html","title"]
                    }
                }},
                {"type":"function","function":{
                    "name":"ast_grep_search","description":"d",
                    "parameters":{
                        "type":"object",
                        "properties":{"lang":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}}},
                        "required":["pattern","lang"]
                    }
                }},
                {"type":"function","function":{
                    "name":"eval","description":"d",
                    "parameters":{
                        "type":"object",
                        "properties":{
                            "action":{"type":"object","properties":{}},
                            "language":{"description":"kernel","const":"js","type":"string"}
                        }
                    }
                }}
            ]
        }))
        .expect("translation");

        let tools = payload["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["tools"]
            .as_array()
            .expect("tools");
        let show = &tools[0]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(show["required"], json!(["html", "title"]));
        assert_eq!(show["properties"]["height"]["type"], json!("integer"));

        let ast = &tools[1]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(ast["required"], json!(["pattern", "lang"]));
        assert_eq!(ast["properties"]["paths"]["items"]["type"], json!("string"));

        let ev = &tools[2]["toolSpecification"]["inputSchema"]["json"];
        assert_eq!(ev["properties"]["language"]["const"], json!("js"));
        assert_eq!(ev["properties"]["language"]["type"], "string");
    }

    #[test]
    fn responses_path_passes_max_effort_for_kimi_k3_and_clamps_claude_to_xhigh() {
        let kimi = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/kimi-k3",
                "reasoning_effort": "max",
                "messages": [{"role":"user","content":"hi"}]
            }),
            None,
        )
        .unwrap();
        assert_eq!(kimi["model"], "kimi-k3");
        assert_eq!(kimi["reasoning"]["effort"], "max");

        let claude = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/claude-opus-5.5",
                "reasoning_effort": "max",
                "messages": [{"role":"user","content":"hi"}]
            }),
            None,
        )
        .unwrap();
        assert_eq!(claude["model"], "claude-opus-5.5");
        assert_eq!(claude["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn responses_path_keeps_leading_prefix_byte_identical_across_mid_developer_turns() {
        let turn1 = openai_to_kiro_responses_with_profile_and_session(
            &json!({
                "model": "kiro/kimi-k3",
                "messages": [
                    {"role": "system", "content": "root sys"},
                    {"role": "user", "content": "hello"}
                ]
            }),
            None,
            Some("sess-mid-dev"),
        )
        .unwrap();
        let turn2 = openai_to_kiro_responses_with_profile_and_session(
            &json!({
                "model": "kiro/kimi-k3",
                "messages": [
                    {"role": "system", "content": "root sys"},
                    {"role": "user", "content": "hello"},
                    {"role": "assistant", "content": "hi"},
                    {"role": "developer", "content": "mid reminder"},
                    {"role": "user", "content": "next"}
                ]
            }),
            None,
            Some("sess-mid-dev"),
        )
        .unwrap();

        let in1 = turn1["input"].as_array().unwrap();
        let in2 = turn2["input"].as_array().unwrap();
        assert_eq!(in2[0], in1[0], "leading prefix must remain identical");
        assert_eq!(in2[1], json!({"role": "assistant", "content": "hi"}));
        assert_eq!(in2[2], json!({"role": "user", "content": "mid reminder"}));
        assert_eq!(in2[3], json!({"role": "user", "content": "next"}));
        assert_eq!(
            turn1["metadata"]["kiro:conversation_id"],
            turn2["metadata"]["kiro:conversation_id"]
        );
    }

    #[test]
    fn responses_path_replays_chat_reasoning_details_and_prompt_cache_key() {
        let payload = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/kimi-k3",
                "prompt_cache_key": "cache-key-42",
                "messages": [
                    {"role": "user", "content": "ping"},
                    {
                        "role": "assistant",
                        "content": "pong",
                        "reasoning_content": "thought",
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": "",
                            "signature": ".KTR~~sig",
                            "format": "anthropic-claude-v1",
                            "index": 0
                        }]
                    },
                    {"role": "user", "content": "again"}
                ]
            }),
            None,
        )
        .unwrap();
        let input = payload["input"].as_array().unwrap();
        let reasoning = input
            .iter()
            .find(|item| item["type"] == "reasoning")
            .expect("reasoning_details signature should be replayed");
        let envelope: Value =
            serde_json::from_str(reasoning["encrypted_content"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["reasoningText"]["text"], "thought");
        assert_eq!(envelope["reasoningText"]["signature"], ".KTR~~sig");

        let payload2 = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/kimi-k3",
                "prompt_cache_key": "cache-key-42",
                "messages": [{"role": "user", "content": "ping"}]
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            payload["metadata"]["kiro:conversation_id"],
            payload2["metadata"]["kiro:conversation_id"]
        );

        // Also replay signed `reasoning_details` when `reasoning_content` is omitted
        // (as OpenRouter-style clients do on tool-call assistant turns).
        let omitted_text = openai_to_kiro_responses_with_profile(
            &json!({
                "model": "kiro/kimi-k3",
                "messages": [
                    {"role": "user", "content": "ping"},
                    {
                        "role": "assistant",
                        "content": null,
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": "",
                            "signature": ".KTR~~sig-only",
                            "format": "anthropic-claude-v1",
                            "index": 0
                        }],
                        "tool_calls": [{
                            "id": "read_0",
                            "type": "function",
                            "function": {"name": "read", "arguments": "{\"path\":\"/etc/hosts\"}"}
                        }]
                    },
                    {"role": "tool", "tool_call_id": "read_0", "content": "127.0.0.1 localhost"}
                ]
            }),
            None,
        )
        .unwrap();
        let inp = omitted_text["input"].as_array().unwrap();
        let rs = inp
            .iter()
            .find(|item| item["type"] == "reasoning")
            .expect("signature-only reasoning_details should still replay");
        let env: Value = serde_json::from_str(rs["encrypted_content"].as_str().unwrap()).unwrap();
        assert_eq!(env["reasoningText"]["signature"], ".KTR~~sig-only");
    }

    #[test]
    fn kiro_responses_decoder_counts_tool_args_and_reasoning_tokens() {
        let mut dec = KiroResponsesDecoder::new();
        let mut events = Vec::new();
        dec.decode_frame(
            br#"{"type":"response.reasoning_text.delta","delta":"12345678"}"#,
            &mut events,
        );
        dec.decode_frame(
            br#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read"}}"#,
            &mut events,
        );
        dec.decode_frame(
            br#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"abcdefgh"}"#,
            &mut events,
        );
        dec.decode_frame(
            br#"{"type":"response.completed","response":{"status":"completed","usage":{"kiro:context_usage_percentage":10.0}}}"#,
            &mut events,
        );
        let Some(CodexEvent::Completed { usage: Some(usage) }) = events.last() else {
            panic!("expected completed usage: {events:?}");
        };
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.reasoning_tokens, 2);
        assert!(!usage.cached_tokens_known);
    }

    #[test]
    fn kiro_responses_decoder_derives_cached_tokens_from_credits() {
        // Cold ~53.9K turn: credits ~3.37 -> cached_tokens = 0, known = true
        let mut cold = KiroResponsesDecoder::new();
        let mut cold_events = Vec::new();
        cold.decode_frame(
            br#"{"type":"response.completed","response":{"model":"kimi-k3","status":"completed","usage":{"kiro:credits":{"value":3.37035655058043},"kiro:context_usage_percentage":8.0849}}}"#,
            &mut cold_events,
        );
        let Some(CodexEvent::Completed { usage: Some(cu) }) = cold_events.last() else {
            panic!("expected cold completed usage: {cold_events:?}");
        };
        assert!(cu.cached_tokens_known);
        assert_eq!(cu.cached_tokens, 0);

        // Warm ~54.1K turn: credits ~0.3569 -> ~53.8K cached (~99.5%)
        let mut warm = KiroResponsesDecoder::new();
        let mut warm_events = Vec::new();
        warm.decode_frame(
            br#"{"type":"response.output_text.delta","delta":"12345678901234567890"}"#,
            &mut warm_events,
        );
        warm.decode_frame(
            br#"{"type":"response.completed","response":{"model":"kimi-k3","status":"completed","usage":{"kiro:credits":{"value":0.3568864013267},"kiro:context_usage_percentage":8.111}}}"#,
            &mut warm_events,
        );
        let Some(CodexEvent::Completed { usage: Some(wu) }) = warm_events.last() else {
            panic!("expected warm completed usage: {warm_events:?}");
        };
        assert!(wu.cached_tokens_known);
        assert!(wu.cached_tokens > 53_000 && wu.cached_tokens <= wu.prompt_tokens);

        // Half-hit ~91.6K turn: credits ~3.1936 -> ~44.9K cached (~49%)
        let mut half = KiroResponsesDecoder::new();
        let mut half_events = Vec::new();
        half.decode_frame(
            br#"{"type":"response.completed","response":{"model":"kimi-k3","status":"completed","usage":{"kiro:credits":{"value":3.193615257048093},"kiro:context_usage_percentage":13.74}}}"#,
            &mut half_events,
        );
        let Some(CodexEvent::Completed { usage: Some(hu) }) = half_events.last() else {
            panic!("expected half completed usage: {half_events:?}");
        };
        assert!(hu.cached_tokens_known);
        assert!((44_000..=46_000).contains(&hu.cached_tokens));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_next_json_object_bounds() {
        let choices: [u8; 4] = [b'{', b'}', b'"', b'a'];
        let i0: usize = kani::any();
        let i1: usize = kani::any();
        let i2: usize = kani::any();
        let i3: usize = kani::any();
        kani::assume(
            i0 < choices.len()
                && i1 < choices.len()
                && i2 < choices.len()
                && i3 < choices.len()
        );
        let buf = [choices[i0], choices[i1], choices[i2], choices[i3]];
        let s = std::str::from_utf8(&buf).unwrap();
        if let Some((start, end)) = next_json_object(s) {
            assert!(start < end);
            assert!(end < buf.len());
            assert_eq!(buf[start], b'{');
            assert_eq!(buf[end], b'}');
        }
    }
}
