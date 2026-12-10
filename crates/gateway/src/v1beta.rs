//! The Gemini-native `/v1beta` surface.
//!
//! Clients that already speak Gemini (Gemini CLI, the Antigravity IDE) post
//! `{"contents":[...]}` with the model in the URL path rather than the body,
//! so this surface wraps the request instead of translating it - the antigravity
//! upstream envelope is `{model, project, request}` and `request` is exactly the
//! Gemini body the client sent.
//!
//! Two shape details were captured from CLIProxyAPI v7.2.140 and are load-bearing:
//! the collection response omits the OpenAI-style `object` field and nests under
//! `models`, and the single-model response drops `supportedGenerationMethods`
//! that the collection includes.

use serde_json::{json, Value};

use crate::models_route::ModelEntry;

#[derive(Debug, PartialEq, Eq)]
pub enum GeminiAction {
    Generate,
    StreamGenerate,
    CountTokens,
    Unknown(String),
}

/// Model ids never contain a colon, so the first one splits id from verb.
pub fn parse_action(action: &str) -> (String, Option<GeminiAction>) {
    let mut trimmed = action.trim_start_matches('/');
    if let Some(stripped) = trimmed.strip_prefix("models/") {
        trimmed = stripped;
    }
    match trimmed.split_once(':') {
        None => (trimmed.to_string(), None),
        Some((model, verb)) => {
            let parsed = match verb {
                "generateContent" => GeminiAction::Generate,
                "streamGenerateContent" => GeminiAction::StreamGenerate,
                "countTokens" => GeminiAction::CountTokens,
                other => GeminiAction::Unknown(other.to_string()),
            };
            (model.to_string(), Some(parsed))
        }
    }
}

fn modalities_for(id: &str) -> (Vec<&'static str>, Vec<&'static str>) {
    let out = if id.contains("image") {
        vec!["text", "image"]
    } else {
        vec!["text"]
    };
    (vec!["text", "image", "audio", "video"], out)
}

fn model_object(entry: &ModelEntry, with_methods: bool) -> Value {
    let (inputs, outputs) = modalities_for(&entry.id);
    let mut obj = json!({
        "name": format!("models/{}", entry.id),
        "displayName": entry.id,
        "description": entry.id,
        "supportedInputModalities": inputs,
        "supportedOutputModalities": outputs,
    });
    if with_methods {
        obj.as_object_mut()
            .expect("model_object builds a map")
            .insert(
                "supportedGenerationMethods".into(),
                json!(["generateContent"]),
            );
    }
    obj
}

pub fn models_payload(entries: &[ModelEntry]) -> Value {
    json!({
        "models": entries
            .iter()
            .map(|e| model_object(e, true))
            .collect::<Vec<_>>(),
    })
}

pub fn single_model_payload(entry: &ModelEntry) -> Value {
    model_object(entry, false)
}

/// Gemini's own 404 shape, which nests `error` with a numeric `code`.
pub fn model_not_found(name: &str) -> Value {
    json!({"error": {
        "code": 404,
        "message": format!("models/{name} is not found or your account does not have access to it."),
        "status": "NOT_FOUND",
    }})
}

pub fn contents_not_specified() -> Value {
    json!({"error": {
        "code": 400,
        "message": "* GenerateContentRequest.contents: contents is not specified\n",
        "status": "INVALID_ARGUMENT",
    }})
}

/// Wrapper `requestType` (proto field 7, TYPE_STRING) sent on the
/// v1internal GenerateContentRequest. Local captures of the client (1.4.12,
/// 1.5.0, 1.5.27 and 1.5.28) show the main agent turn sends `"agent"`, and
/// computeRequestID uses the same field as the requestId label.
pub const ANTIGRAVITY_REQUEST_TYPE: &str = "agent";

/// `trajectory_source` label the CLI attaches to every agent request.
const ANTIGRAVITY_TRAJECTORY_SOURCE: &str = "CORTEX_TRAJECTORY_SOURCE_CLI";

/// The client shapes these ids as random v4 UUIDs. They are derived from the
/// session id so one conversation keeps the same cascade and trajectory.
fn conversation_uuid(kind: &str, session_id: &str) -> uuid::Uuid {
    let seed = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("{kind}:{session_id}").as_bytes(),
    );
    uuid::Builder::from_random_bytes(*seed.as_bytes()).into_uuid()
}

/// Per-request label context. The client derives these from the live
/// conversation, so each field is supplied by the caller that owns the state;
/// nothing here is inferred from the model name.
#[derive(Debug, Clone, Default)]
pub struct AntigravityLabels {
    /// `model_enum` from the catalog entry for the exact variant id. `None`
    /// drops the label rather than inventing a placeholder.
    pub model_enum: Option<String>,
    /// Present from the second turn of a cascade onward.
    pub last_execution_id: Option<String>,
    pub used_claude: bool,
    pub used_claude_conservative: bool,
    pub used_non_gemini_model: bool,
}

/// Step bookkeeping the client derives from the conversation it sends. Every
/// content is one trajectory step: the request carries `steps` of them, the
/// last (`steps - 1`) is the step being answered, and `model_turns` counts the
/// model turns already taken. Captures of 1.5.27 and 1.5.28 agree on all three
/// across a first turn, a tool round trip and a continued conversation.
#[derive(Debug, Clone, Copy)]
struct StepCounts {
    steps: u64,
    model_turns: u64,
}

fn step_counts(body: &Value) -> StepCounts {
    let contents = body
        .get("contents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let model_turns = contents
        .iter()
        .filter(|content| content.get("role").and_then(Value::as_str) == Some("model"))
        .count();
    StepCounts {
        steps: contents.len() as u64,
        model_turns: model_turns as u64,
    }
}

/// Inner `GenerateContentRequest` fields this build understands, in the
/// declaration order of the upstream proto (`google.cloud.aiplatform.v1`).
/// `labels` (field 10) is synthesized by the wrapper and written in its
/// declared slot, which is where the client puts it; `sessionId` follows the
/// declared fields.
const INNER_FIELD_ORDER: &[&str] = &[
    "model",
    "contents",
    "systemInstruction",
    "cachedContent",
    "tools",
    "toolConfig",
    "labels",
    "safetySettings",
    "modelArmorConfig",
    "generationConfig",
];

/// Gemini's `labels` is `map<string, string>`, so every value must be a JSON
/// string. Booleans and integers sent raw are rejected by the upstream proto
/// parser with `Invalid value at 'request.labels[N].value' (TYPE_STRING)`.
fn proto_string<T: ToString>(value: T) -> String {
    value.to_string()
}

/// The client marshals this map with its keys sorted, so they are inserted in
/// that order here.
fn ordered_labels(
    cascade: &uuid::Uuid,
    trajectory: &uuid::Uuid,
    labels: &AntigravityLabels,
    counts: StepCounts,
) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    out.insert("cascade_id".into(), json!(cascade.to_string()));
    if let Some(execution) = labels.last_execution_id.as_deref() {
        out.insert("last_execution_id".into(), json!(execution));
    }
    out.insert(
        "last_step_index".into(),
        json!(proto_string(counts.steps.saturating_sub(1))),
    );
    // The catalog is authoritative. An unknown enum is omitted rather than
    // replaced with a placeholder, because a wrong value is worse than none.
    if let Some(model_enum) = labels.model_enum.as_deref().filter(|v| !v.is_empty()) {
        out.insert("model_enum".into(), json!(model_enum));
    }
    out.insert(
        "request_id".into(),
        json!(format!("{trajectory}-{}", counts.model_turns)),
    );
    out.insert("root_cascade_id".into(), json!(cascade.to_string()));
    out.insert("trajectory_id".into(), json!(trajectory.to_string()));
    out.insert(
        "trajectory_source".into(),
        json!(ANTIGRAVITY_TRAJECTORY_SOURCE),
    );
    out.insert(
        "used_claude".into(),
        json!(proto_string(labels.used_claude)),
    );
    out.insert(
        "used_claude_conservative".into(),
        json!(proto_string(labels.used_claude_conservative)),
    );
    out.insert(
        "used_non_gemini_model".into(),
        json!(proto_string(labels.used_non_gemini_model)),
    );
    out
}

/// Rebuilds the inner request with the proto's field order while preserving
/// every field the caller sent. Ordering matters because the client emits the
/// protobuf declaration order, and the gateway previously emitted alphabetical
/// order from `serde_json`'s default map.
fn inner_with_labels(
    body: &Value,
    cascade: &uuid::Uuid,
    trajectory: &uuid::Uuid,
    labels: &AntigravityLabels,
    counts: StepCounts,
    session_id: Option<&str>,
) -> Value {
    let Some(map) = body.as_object() else {
        return body.clone();
    };
    let mut out = serde_json::Map::new();
    for key in INNER_FIELD_ORDER {
        if *key == "labels" {
            out.insert(
                "labels".into(),
                Value::Object(ordered_labels(cascade, trajectory, labels, counts)),
            );
        } else if let Some(value) = map.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    if let Some(session_id) = session_id {
        out.insert("sessionId".into(), json!(session_id));
    }
    for (key, value) in map {
        if INNER_FIELD_ORDER.contains(&key.as_str()) || key == "labels" || key == "sessionId" {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

pub fn wrap_for_antigravity(model: &str, project_id: &str, body: &Value) -> Value {
    wrap_for_antigravity_with_labels(model, project_id, body, &AntigravityLabels::default())
}

/// Fields of the `v1internal` wrapper in proto declaration order:
/// `project` (1), `requestId` (2), `request` (3), `model` (4), `userAgent` (6),
/// `requestType` (7). `userPromptId` (5) is not derivable from gateway state
/// and is therefore omitted rather than fabricated.
pub fn wrap_for_antigravity_with_labels(
    model: &str,
    project_id: &str,
    body: &Value,
    labels: &AntigravityLabels,
) -> Value {
    let session_id = body
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let (cascade, trajectory) = match session_id {
        Some(id) => (
            conversation_uuid("cascade", id),
            conversation_uuid("trajectory", id),
        ),
        None => (uuid::Uuid::new_v4(), uuid::Uuid::new_v4()),
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let counts = step_counts(body);
    // computeRequestID: {requestType}/{cascadeId}/{epoch ms}/{trajectoryId}/{steps}
    let request_id = format!(
        "{ANTIGRAVITY_REQUEST_TYPE}/{cascade}/{now_ms}/{trajectory}/{steps}",
        steps = counts.steps
    );
    let mut out = serde_json::Map::new();
    out.insert("project".into(), json!(project_id));
    out.insert("requestId".into(), json!(request_id));
    out.insert(
        "request".into(),
        inner_with_labels(body, &cascade, &trajectory, labels, counts, session_id),
    );
    out.insert("model".into(), json!(model));
    // CLIAuthProvider.GetUserAgentName: the wire value is the product name,
    // not the HTTP User-Agent string.
    out.insert("userAgent".into(), json!("antigravity"));
    out.insert("requestType".into(), json!(ANTIGRAVITY_REQUEST_TYPE));
    Value::Object(out)
}

/// Builds the labels for one upstream Antigravity request from the account's
/// live catalog entry for `model`.
///
/// The enum is looked up by the exact variant id because the catalog assigns a
/// distinct enum per thinking level. `uses_claude` describes the conversation
/// content; the vendor flags additionally follow the catalog, so a model the
/// catalog reports as non-Google is labelled as such even before its first
/// Claude turn.
pub fn labels_for(
    member: &crate::account::AccountMember,
    model: &str,
    uses_claude: bool,
) -> AntigravityLabels {
    let entry = member.antigravity_catalog_entry(model);
    let vendor = entry.as_ref().and_then(|entry| {
        entry
            .api_provider
            .as_deref()
            .or(entry.model_provider.as_deref())
    });
    let is_non_gemini = match vendor {
        Some(vendor) => !vendor.eq_ignore_ascii_case("google"),
        None => uses_claude,
    };
    AntigravityLabels {
        model_enum: entry.and_then(|entry| entry.model_enum),
        last_execution_id: None,
        used_claude: uses_claude,
        used_claude_conservative: uses_claude,
        used_non_gemini_model: is_non_gemini,
    }
}

/// Re-applies labels to an envelope that was wrapped before the account's
/// catalog entry was known.
pub fn apply_catalog_labels(
    mut envelope: Value,
    member: &crate::account::AccountMember,
    model: &str,
    uses_claude: bool,
) -> Value {
    let Some(request) = envelope.get("request").cloned() else {
        return envelope;
    };
    let labels = labels_for(member, model, uses_claude);
    let counts = step_counts(&request);
    let session_id = request
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (cascade, trajectory) = match session_id.as_deref() {
        Some(id) => (
            conversation_uuid("cascade", id),
            conversation_uuid("trajectory", id),
        ),
        None => (uuid::Uuid::new_v4(), uuid::Uuid::new_v4()),
    };
    let rebuilt = inner_with_labels(
        &request,
        &cascade,
        &trajectory,
        &labels,
        counts,
        session_id.as_deref(),
    );
    if let Some(map) = envelope.as_object_mut() {
        map.insert("request".into(), rebuilt);
        if let Some(request_id) = envelope_request_id(&cascade, &trajectory, counts.steps) {
            map.insert("requestId".into(), json!(request_id));
        }
    }
    envelope
}

fn envelope_request_id(cascade: &uuid::Uuid, trajectory: &uuid::Uuid, steps: u64) -> Option<String> {
    Some(format!(
        "{ANTIGRAVITY_REQUEST_TYPE}/{cascade}/{}/{trajectory}/{steps}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            owned_by: "google".to_string(),
        }
    }

    #[test]
    fn action_splits_on_the_verb_colon() {
        let (m, a) = parse_action("/gemini-3.7-flash-high:generateContent");
        assert_eq!(m, "gemini-3.7-flash-high");
        assert_eq!(a, Some(GeminiAction::Generate));

        let (m, a) = parse_action("gemini-3-flash:streamGenerateContent");
        assert_eq!(m, "gemini-3-flash");
        assert_eq!(a, Some(GeminiAction::StreamGenerate));

        let (m, a) = parse_action("/gemini-3-flash:countTokens");
        assert_eq!(m, "gemini-3-flash");
        assert_eq!(a, Some(GeminiAction::CountTokens));
    }

    #[test]
    fn a_bare_model_path_has_no_action() {
        let (m, a) = parse_action("/gemini-3.7-flash-high");
        assert_eq!(m, "gemini-3.7-flash-high");
        assert_eq!(a, None);
    }

    #[test]
    fn parse_action_strips_models_prefix() {
        let (m, a) = parse_action("models/gemini-2.0-flash:generateContent");
        assert_eq!(m, "gemini-2.0-flash");
        assert_eq!(a, Some(GeminiAction::Generate));

        let (m, a) = parse_action("/models/gemini-2.0-flash:streamGenerateContent");
        assert_eq!(m, "gemini-2.0-flash");
        assert_eq!(a, Some(GeminiAction::StreamGenerate));

        let (m, a) = parse_action("models/gemini-2.0-flash");
        assert_eq!(m, "gemini-2.0-flash");
        assert_eq!(a, None);

        let (m, a) = parse_action("/models/gemini-2.0-flash");
        assert_eq!(m, "gemini-2.0-flash");
        assert_eq!(a, None);
    }

    #[test]
    fn collection_nests_under_models_and_keeps_methods() {
        let payload = models_payload(&[entry("gemini-3.7-flash-high")]);
        assert!(payload.get("object").is_none());
        let first = &payload["models"][0];
        assert_eq!(first["name"], "models/gemini-3.7-flash-high");
        assert_eq!(first["supportedGenerationMethods"][0], "generateContent");
    }

    #[test]
    fn single_model_drops_generation_methods() {
        let payload = single_model_payload(&entry("gemini-3.7-flash-high"));
        assert_eq!(payload["name"], "models/gemini-3.7-flash-high");
        assert!(payload.get("supportedGenerationMethods").is_none());
    }

    #[test]
    fn image_models_advertise_image_output() {
        let payload = single_model_payload(&entry("gemini-3.1-flash-image"));
        let outputs = payload["supportedOutputModalities"].as_array().unwrap();
        assert!(outputs.iter().any(|v| v == "image"));
    }

    #[test]
    fn envelope_carries_the_antigravity_client_identity_fields() {
        let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
        let wrapped = wrap_for_antigravity("gemini-3-flash", "proj-1", &body);
        assert_eq!(wrapped["model"], "gemini-3-flash");
        assert_eq!(wrapped["project"], "proj-1");
        // The client body passes through untouched; the labels the client adds
        // are now present beside it.
        assert_eq!(wrapped["request"]["contents"], body["contents"]);
        assert_eq!(wrapped["request"]["labels"]["last_step_index"], "0");
        assert_eq!(wrapped["request"]["labels"]["used_claude"], "false");
        assert_eq!(
            wrapped["request"]["labels"]["trajectory_source"],
            "CORTEX_TRAJECTORY_SOURCE_CLI"
        );
        assert_eq!(
            wrapped["request"]["labels"]["request_id"],
            format!(
                "{}-0",
                wrapped["request"]["labels"]["trajectory_id"]
                    .as_str()
                    .unwrap()
            )
        );
        assert_eq!(
            wrapped["request"]["labels"]["cascade_id"],
            wrapped["request"]["labels"]["root_cascade_id"]
        );
        // An unknown catalog entry drops the label instead of inventing one.
        assert!(wrapped["request"]["labels"].get("model_enum").is_none());
        assert_eq!(wrapped["userAgent"], "antigravity");
        assert_eq!(wrapped["requestType"], "agent");
        let id = wrapped["requestId"].as_str().unwrap();
        let parts: Vec<&str> = id.split('/').collect();
        assert_eq!(parts.len(), 5, "{id}");
        assert_eq!(parts[0], "agent");
        assert_eq!(
            uuid::Uuid::parse_str(parts[1]).unwrap().get_version_num(),
            4
        );
        assert!(parts[2].parse::<u64>().unwrap() > 1_700_000_000_000, "{id}");
        assert_eq!(
            uuid::Uuid::parse_str(parts[3]).unwrap().get_version_num(),
            4
        );
        // A first turn carries one step.
        assert_eq!(parts[4], "1");
    }

    #[test]
    fn request_id_keeps_conversation_ids_stable_per_session() {
        let turn = |session: &str, contents: Value| {
            let body = json!({"contents": contents, "sessionId": session});
            let wrapped = wrap_for_antigravity("gemini-3-flash", "proj-1", &body);
            wrapped["requestId"]
                .as_str()
                .unwrap()
                .split('/')
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let user = json!({"role": "user", "parts": [{"text": "hi"}]});
        let model = json!({"role": "model", "parts": [{"text": "ok"}]});
        let first = turn("-3750763034362895579", json!([user]));
        let second = turn(
            "-3750763034362895579",
            json!([user.clone(), model, user.clone(), user.clone()]),
        );
        let other = turn("other-session", json!([user]));
        assert_eq!(first[1], second[1]);
        assert_eq!(first[3], second[3]);
        assert_ne!(first[1], first[3]);
        assert_ne!(first[1], other[1]);
        // The suffix is the number of steps (contents) the request carries,
        // as captured from the client: 1 for a first turn, 4 for this one.
        assert_eq!(first[4], "1");
        assert_eq!(second[4], "4");
    }

    #[test]
    fn labels_are_emitted_in_the_captured_key_order() {
        let body = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [{"text": "ok"}]},
                {"role": "user", "parts": [{"text": "again"}]},
            ],
            "systemInstruction": {"parts": [{"text": "s"}]},
            "tools": [],
            "generationConfig": {"maxOutputTokens": 1},
            "sessionId": "4330433453664238289",
        });
        let labels = AntigravityLabels {
            model_enum: Some("MODEL_PLACEHOLDER_M419".into()),
            last_execution_id: Some("exec-1".into()),
            used_claude: true,
            used_claude_conservative: true,
            used_non_gemini_model: true,
        };
        let wrapped = wrap_for_antigravity_with_labels("m", "p", &body, &labels);
        // The client sorts the label keys.
        let keys: Vec<&str> = wrapped["request"]["labels"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "cascade_id",
                "last_execution_id",
                "last_step_index",
                "model_enum",
                "request_id",
                "root_cascade_id",
                "trajectory_id",
                "trajectory_source",
                "used_claude",
                "used_claude_conservative",
                "used_non_gemini_model",
            ]
        );
        // `labels` sits in its declared proto slot, between `tools` and
        // `generationConfig`, with `sessionId` last.
        let inner: Vec<&str> = wrapped["request"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            inner,
            ["contents", "systemInstruction", "tools", "labels", "generationConfig", "sessionId"]
        );
        let labels = &wrapped["request"]["labels"];
        assert_eq!(labels["last_step_index"], "2");
        let trajectory = labels["trajectory_id"].as_str().unwrap();
        assert_eq!(labels["request_id"], format!("{trajectory}-1"));
        assert!(wrapped["requestId"].as_str().unwrap().ends_with("/3"));
    }

    #[test]
    fn every_label_value_is_a_json_string() {
        // Gemini declares `labels` as map<string, string>. Emitting a boolean or
        // an integer makes the upstream proto parser reject the whole request
        // with `Invalid value at 'request.labels[N].value' (TYPE_STRING)`,
        // which fails every call rather than one field.
        let user = json!({"role": "user", "parts": [{"text": "hi"}]});
        let body = json!({"contents": [user.clone(), user.clone(), user.clone(), user]});
        let labels = AntigravityLabels {
            used_claude: true,
            used_non_gemini_model: false,
            used_claude_conservative: false,
            model_enum: Some("MODEL_PLACEHOLDER_M36".into()),
            last_execution_id: Some("exec-1".into()),
        };
        let wrapped = wrap_for_antigravity_with_labels("gemini-3-flash", "proj-1", &body, &labels);
        let map = wrapped["request"]["labels"]
            .as_object()
            .expect("labels must be an object");
        for (key, value) in map {
            assert!(
                value.is_string(),
                "label {key} must be a JSON string for map<string,string>, got {value:?}"
            );
        }
        assert_eq!(map["used_claude"], "true");
        assert_eq!(map["used_claude_conservative"], "false");
        assert_eq!(map["last_step_index"], "3");
    }

    #[test]
    fn wrapper_fields_follow_proto_declaration_order() {
        let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
        let wrapped = wrap_for_antigravity_with_labels(
            "gemini-3-flash",
            "proj-1",
            &body,
            &AntigravityLabels::default(),
        );
        let text = wrapped.to_string();
        let order = [
            "project",
            "requestId",
            "request",
            "model",
            "userAgent",
            "requestType",
        ];
        let mut last = 0usize;
        for key in order {
            let at = text
                .find(&format!("\"{key}\""))
                .unwrap_or_else(|| panic!("missing {key} in {text}"));
            assert!(at >= last, "{key} out of order in {text}");
            last = at;
        }
        // `request` carries the rebuilt object, not a JSON-encoded string.
        assert!(wrapped["request"].is_object());
    }

    #[test]
    fn unknown_model_enum_is_dropped_not_invented() {
        let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
        let wrapped = wrap_for_antigravity_with_labels(
            "gemini-3-flash",
            "p",
            &body,
            &AntigravityLabels::default(),
        );
        assert!(wrapped["request"]["labels"].get("model_enum").is_none());
    }
}
