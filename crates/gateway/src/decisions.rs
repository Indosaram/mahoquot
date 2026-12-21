//! Gemini Decisions API (`POST /v1beta/decisions`): native Google & AI Studio worker relay.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use mahoquot_types::{PoolMember, SessionHint};
use serde_json::{json, Value};

use crate::account::ProviderKind;
use crate::inbound::ResolvedAuth;
use crate::state::AppState;

const MAX_JSON: usize = 32 * 1024 * 1024;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    let message = message.into();
    let kind = match status {
        StatusCode::BAD_REQUEST => "invalid_request_error",
        StatusCode::FORBIDDEN => "permission_error",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        _ => "upstream_error",
    };
    (
        status,
        Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "type": kind,
            }
        })),
    )
        .into_response()
}

fn parse_request(raw: &Bytes) -> Result<(Value, String), String> {
    let body: Value = serde_json::from_slice(raw).map_err(|err| format!("invalid JSON: {err}"))?;
    let obj = body
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_string())?;

    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required field: model".to_string())?;
    let model = raw_model
        .strip_prefix("models/")
        .unwrap_or(raw_model)
        .to_string();

    if obj.get("input").is_none_or(Value::is_null) {
        return Err("missing required field: input".to_string());
    }

    let questions = obj
        .get("questions")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing required object field: questions".to_string())?;
    if questions.is_empty() {
        return Err("questions must contain at least one question".to_string());
    }

    Ok((body, model))
}

fn decisions_url_for_base(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/decisions") {
        base.to_string()
    } else if base.ends_with("/v1beta") {
        format!("{base}/decisions")
    } else if let Some(origin) = base.strip_suffix("/v1") {
        format!("{origin}/v1beta/decisions")
    } else {
        format!("{base}/v1beta/decisions")
    }
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<ResolvedAuth>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let (body, model) = match parse_request(&raw) {
        Ok(parsed) => parsed,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };

    if let Some(scoped) = auth.identity.scoped() {
        if !crate::models_route::allow_list_admits(&scoped.allowed_models, &model) {
            return error(StatusCode::FORBIDDEN, "model is not permitted");
        }
        if state
            .scoped_keys
            .get(&scoped.key_identifier)
            .is_some_and(|entry| entry.is_exhausted())
        {
            return error(StatusCode::TOO_MANY_REQUESTS, "token quota exhausted");
        }
    }

    // Priority 1: Connected AI Studio worker (exact model match, or any connected worker for gemini-decision*)
    if let Some(worker_id) = state
        .aistudio
        .worker_for_decisions(&model, auth.identity.scoped().map(|k| k.as_ref()))
    {
        let mut worker_headers = headers.clone();
        worker_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return match crate::aistudio::execute(
            &state.aistudio,
            &worker_id,
            "POST",
            "/v1beta/decisions",
            worker_headers,
            raw.to_vec(),
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) => error(
                StatusCode::BAD_GATEWAY,
                format!("AI Studio worker error: {err:?}"),
            ),
        };
    }

    // Priority 2: Healthy native Google (`google` or `google-ai-ultra`) generic account in pool
    let settings = state.settings.current();
    let binding = settings
        .api_key_bindings
        .iter()
        .find(|b| Some(&b.key_identifier) == auth.key_identifier.as_ref());
    let pool = state.pool.load_full();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);

    let eligible: Vec<_> = pool
        .members
        .iter()
        .filter(|member| {
            member.kind() == ProviderKind::Generic
                && (matches!(
                    member.generic_adapter().as_deref(),
                    Some("google") | Some("google-ai-ultra")
                ) || member.provider_name().eq_ignore_ascii_case("ai-studio"))
                && !member.is_manually_disabled()
                && member.health().is_available(now_ms)
                && state.scheduler.permits(member.id())
                && crate::models_route::member_matches_scope(
                    member,
                    auth.identity.scoped().map(|k| k.as_ref()),
                )
                && binding.is_none_or(|binding| {
                    binding
                        .account
                        .as_deref()
                        .is_none_or(|id| id == member.id())
                        && binding
                            .provider
                            .as_deref()
                            .is_none_or(|provider| provider == member.provider_name())
                })
        })
        .cloned()
        .collect();

    // Prefer `ai-studio` and `google` API-key accounts over `google-ai-ultra`
    let google_api_accounts: Vec<_> = eligible
        .iter()
        .filter(|m| {
            m.provider_name().eq_ignore_ascii_case("ai-studio")
                || m.generic_adapter().as_deref() == Some("google")
        })
        .cloned()
        .collect();
    let accounts = if !google_api_accounts.is_empty() {
        google_api_accounts
    } else {
        eligible
    };

    let candidates: Vec<Arc<dyn PoolMember>> = accounts
        .iter()
        .map(|member| member.clone() as Arc<dyn PoolMember>)
        .collect();
    let Some(index) = state
        .router
        .select(&candidates, &SessionHint { affinity_key: None })
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no eligible Decisions account or AI Studio worker",
        );
    };
    let Some(member) = accounts.get(index).cloned() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no eligible Decisions account or AI Studio worker",
        );
    };

    let url = decisions_url_for_base(&member.effective_base_url());
    let activity = member.begin_activity();
    let started = Instant::now();
    let response = match crate::relay::send_interactions(&state, &member, &url, &body).await {
        Ok(response) => response,
        Err(message) => return error(StatusCode::BAD_GATEWAY, message),
    };

    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let payload = match axum::body::to_bytes(Body::from_stream(response.bytes_stream()), MAX_JSON)
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => return error(StatusCode::BAD_GATEWAY, err.to_string()),
    };

    let resp = (status, [(header::CONTENT_TYPE, content_type)], payload).into_response();
    crate::relay::count_interactions_response(
        state,
        member,
        &auth,
        &headers,
        model,
        raw.len(),
        started,
        activity,
        resp,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_decisions_url_without_duplicating_v1beta() {
        assert_eq!(
            decisions_url_for_base("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1beta/decisions"
        );
        assert_eq!(
            decisions_url_for_base("https://generativelanguage.googleapis.com/v1beta/"),
            "https://generativelanguage.googleapis.com/v1beta/decisions"
        );
        assert_eq!(
            decisions_url_for_base("http://127.0.0.1:2048/v1"),
            "http://127.0.0.1:2048/v1beta/decisions"
        );
        assert_eq!(
            decisions_url_for_base("http://127.0.0.1:18850/v1beta/decisions"),
            "http://127.0.0.1:18850/v1beta/decisions"
        );
    }

    #[test]
    fn parse_request_validates_required_fields() {
        assert!(parse_request(&Bytes::from_static(b"{}")).is_err());
        assert!(parse_request(&Bytes::from_static(
            br#"{"model":"gemini-decision-2","input":"hi","questions":{}}"#
        ))
        .is_err());
        let (_, model) = parse_request(&Bytes::from_static(
            br#"{"model":"models/gemini-decision-2","input":"hi","questions":{"q":{"type":"noul","instructions":"test"}}}"#,
        ))
        .unwrap();
        assert_eq!(model, "gemini-decision-2");
    }
}
