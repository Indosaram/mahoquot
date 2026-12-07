use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::prelude::*;
#[cfg(test)]
use mahoquot_providers::credential_file::write_credential_atomically;
use mahoquot_providers::{antigravity_client_id, antigravity_client_secret};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::state::AppState;

const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_DEFAULT_AUTH_URL: &str = "https://claude.ai/oauth/authorize";
const CLAUDE_DEFAULT_TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";
const CLAUDE_DEFAULT_REDIRECT: &str = "http://localhost:54545/callback";
const CLAUDE_SCOPES: &str = "org:create_api_key user:profile user:inference";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_DEFAULT_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_DEFAULT_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_DEFAULT_REDIRECT: &str = "http://localhost:1455/auth/callback";
const CODEX_SCOPES: &str = "openid profile email offline_access";

const COMMAND_CODE_STUDIO_URL: &str = "https://commandcode.ai";
const COMMAND_CODE_DEFAULT_WHOAMI_URL: &str = "https://api.commandcode.ai/alpha/whoami";
const COMMAND_CODE_DEFAULT_BASE_URL: &str = "https://api.commandcode.ai/provider/v1";
const COMMAND_CODE_DEFAULT_CALLBACK_URL: &str = "http://127.0.0.1:5959/callback";

const CURSOR_DEFAULT_LOGIN_URL: &str = "https://cursor.com/loginDeepControl";
const CURSOR_DEFAULT_POLL_URL: &str = "https://api2.cursor.sh/auth/poll";

const ANTIGRAVITY_DEFAULT_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const ANTIGRAVITY_DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const ANTIGRAVITY_DEFAULT_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const ANTIGRAVITY_DEFAULT_LOAD_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const ANTIGRAVITY_DEFAULT_DAILY_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:onboardUser";
const ANTIGRAVITY_DEFAULT_REDIRECT: &str = "http://localhost:51121/oauth-callback";
const ANTIGRAVITY_SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs";

const PROVIDERS: &[(&str, &str, bool)] = &[];

pub fn create_antigravity_auth_url(
    params: &HashMap<String, String>,
) -> (String, String, OAuthSession) {
    let state = new_state();
    let (verifier, challenge) = generate_pkce();

    let client_id = params
        .get("client_id")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_ANTIGRAVITY_CLIENT_ID").ok())
        .unwrap_or_else(|| antigravity_client_id().to_string());

    let client_secret = params
        .get("client_secret")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_ANTIGRAVITY_CLIENT_SECRET").ok())
        .unwrap_or_else(|| antigravity_client_secret().to_string());

    let auth_url = params
        .get("auth_url")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_ANTIGRAVITY_AUTH_URL").ok())
        .unwrap_or_else(|| ANTIGRAVITY_DEFAULT_AUTH_URL.to_string());

    let token_url = params
        .get("token_url")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_ANTIGRAVITY_TOKEN_URL").ok())
        .unwrap_or_else(|| ANTIGRAVITY_DEFAULT_TOKEN_URL.to_string());

    let userinfo_url = params
        .get("userinfo_url")
        .cloned()
        .unwrap_or_else(|| ANTIGRAVITY_DEFAULT_USERINFO_URL.to_string());

    let load_url = params
        .get("load_url")
        .cloned()
        .unwrap_or_else(|| ANTIGRAVITY_DEFAULT_LOAD_URL.to_string());
    let daily_url = params.get("daily_url").cloned();

    let redirect_uri = params
        .get("redirect_uri")
        .cloned()
        .unwrap_or_else(|| ANTIGRAVITY_DEFAULT_REDIRECT.to_string());

    let prompt = if params.get("force_account_select").map(String::as_str) == Some("true") {
        "consent select_account"
    } else {
        "consent"
    };

    let url = format!(
        "{auth_url}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt={}&state={}",
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(ANTIGRAVITY_SCOPES),
        url_encode(&challenge),
        url_encode(prompt),
        url_encode(&state),
    );

    let extra_meta = json!({
        "client_id": client_id,
        "client_secret": client_secret,
        "userinfo_url": userinfo_url,
        "load_url": load_url,
        "daily_url": daily_url,
        "credential_name": params.get("credential_name"),
    })
    .to_string();

    let session = OAuthSession {
        state: state.clone(),
        provider: "antigravity".to_string(),
        verifier,
        challenge,
        redirect_uri,
        token_url,
        poll_url: extra_meta,
        uuid: String::new(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };

    (url, state, session)
}

fn antigravity_daily_url<'a>(session: &OAuthSession, meta: &'a Value) -> Result<&'a str, String> {
    if let Some(url) = meta
        .get("daily_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(url);
    }
    if session.token_url != ANTIGRAVITY_DEFAULT_TOKEN_URL
        || meta
            .get("userinfo_url")
            .and_then(Value::as_str)
            .is_some_and(|url| url != ANTIGRAVITY_DEFAULT_USERINFO_URL)
        || meta
            .get("load_url")
            .and_then(Value::as_str)
            .is_some_and(|url| url != ANTIGRAVITY_DEFAULT_LOAD_URL)
    {
        return Err("Custom Antigravity endpoints require daily_url".to_string());
    }
    Ok(ANTIGRAVITY_DEFAULT_DAILY_URL)
}

/// Onboarding is an asynchronous operation: the first answer may report
/// `done: false` with no project yet, and persisting that as a completed login
/// leaves an unusable credential. Poll within a fixed bound instead, and fail
/// the login rather than store an account whose project is still unknown.
const ANTIGRAVITY_ONBOARD_ATTEMPTS: u32 = 6;

async fn onboard_antigravity_project(
    client: &reqwest::Client,
    daily_url: &str,
    access_token: &str,
) -> Result<String, String> {
    let mut last = String::from("no response");
    for attempt in 0..ANTIGRAVITY_ONBOARD_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
        }
        let response = client
            .post(daily_url)
            .header("authorization", format!("Bearer {access_token}"))
            .header("accept", "*/*")
            .header("content-type", "application/json")
            .header("user-agent", mahoquot_providers::ANTIGRAVITY_USER_AGENT)
            .json(&json!({
                "tier_id": "free-tier",
                "metadata": {
                    "ide_type": "ANTIGRAVITY",
                    "ide_name": "antigravity",
                    "ide_version": "2.5.5"
                }
            }))
            .send()
            .await
            .map_err(|error| format!("onboarding request failed: {error}"))?;
        let status = response.status();
        let data: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            // 429 and 5xx may clear; a rejected request will not.
            if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
                return Err(format!("onboarding rejected with status {status}"));
            }
            last = format!("status {status}");
            continue;
        }
        let mut project = extract_antigravity_project_id(&data);
        if project.is_empty() {
            if let Some(inner) = data.get("response") {
                project = extract_antigravity_project_id(inner);
            }
        }
        let done = data
            .get("done")
            .and_then(Value::as_bool)
            .or_else(|| data.get("response")?.get("done")?.as_bool())
            .unwrap_or(true);
        if done {
            return if project.is_empty() {
                Err("onboarding finished without a project".to_string())
            } else {
                Ok(project)
            };
        }
        last = "operation still pending".to_string();
    }
    Err(format!(
        "gave up after {ANTIGRAVITY_ONBOARD_ATTEMPTS} attempts: {last}"
    ))
}

fn extract_antigravity_project_id(data: &Value) -> String {
    for key in ["cloudaicompanionProject", "projectId", "project"] {
        if let Some(val) = data.get(key) {
            if let Some(s) = val.as_str().filter(|s| !s.is_empty()) {
                return s.to_string();
            }
            if let Some(obj) = val.as_object() {
                if let Some(id) = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return id.to_string();
                }
            }
        }
    }
    String::new()
}

async fn exchange_antigravity_code(
    state: &AppState,
    session: &mut OAuthSession,
    code: &str,
) -> Result<(), String> {
    let extra_meta: Value = serde_json::from_str(&session.poll_url).unwrap_or(json!({}));
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    let requested_name = extra_meta.get("credential_name").and_then(Value::as_str);
    let expected_target = if let Some(name) = requested_name {
        if name.is_empty() || name.contains(['/', '\\']) || !name.ends_with(".json") {
            return Err("Invalid reauthentication credential name".to_string());
        }
        let raw = tokio::fs::read(auth_dir.join(name))
            .await
            .map_err(|e| format!("Cannot read reauthentication target: {e}"))?;
        Some(serde_json::from_slice::<Value>(&raw).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let client_id = extra_meta
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(antigravity_client_id());
    let client_secret = extra_meta
        .get("client_secret")
        .and_then(Value::as_str)
        .unwrap_or(antigravity_client_secret());
    let userinfo_url = extra_meta
        .get("userinfo_url")
        .and_then(Value::as_str)
        .unwrap_or(ANTIGRAVITY_DEFAULT_USERINFO_URL);
    let load_url = extra_meta
        .get("load_url")
        .and_then(Value::as_str)
        .unwrap_or(ANTIGRAVITY_DEFAULT_LOAD_URL);
    // A redirected onboarding chain must never silently send its token to the
    // production fallback. Validate before even exchanging the code.
    let daily_url = antigravity_daily_url(session, &extra_meta)?;

    let response = state
        .http_client()
        .post(&session.token_url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("redirect_uri", session.redirect_uri.as_str()),
            ("code_verifier", session.verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|error| format!("Antigravity token request failed: {error}"))?;

    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("Antigravity token response was invalid JSON: {error}"))?;

    if !status.is_success() {
        return Err(format!(
            "Antigravity token exchange failed ({status}): {body}"
        ));
    }

    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "Antigravity token response missing access_token".to_string())?;

    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");

    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);

    let id_token = body.get("id_token").and_then(Value::as_str).unwrap_or("");

    let mut email = String::new();
    if let Some(claims) = decode_jwt_claims(id_token).or_else(|| decode_jwt_claims(access_token)) {
        if let Some(em) = claims
            .get("email")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            email = em.to_string();
        }
    }
    if email.is_empty() {
        if let Some(em) = body
            .get("email")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            email = em.to_string();
        }
    }
    if email.is_empty() {
        let userinfo_resp = state
            .http_client()
            .get(userinfo_url)
            .header("authorization", format!("Bearer {access_token}"))
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("Antigravity userinfo request failed: {e}"))?;

        if userinfo_resp.status().is_success() {
            if let Ok(info) = userinfo_resp.json::<Value>().await {
                if let Some(em) = info.get("email").and_then(Value::as_str) {
                    email = em.to_string();
                }
            }
        }
    }
    if email.is_empty() {
        email = "antigravity-account".to_string();
    }

    let mut project_id = String::new();
    let load_resp = state
        .http_client()
        .post(load_url)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "*/*")
        .header("content-type", "application/json")
        .header("user-agent", mahoquot_providers::ANTIGRAVITY_USER_AGENT)
        .json(&json!({
            "metadata": {
                "ideType": "ANTIGRAVITY"
            }
        }))
        .send()
        .await;

    if let Ok(resp) = load_resp {
        let status = resp.status();
        if status == StatusCode::FORBIDDEN {
            let body: Value = resp.json().await.map_err(|e| e.to_string())?;
            let error = body.get("error").unwrap_or(&body);
            return Err(format!(
                "Antigravity eligibility check failed for {email}: {}. Verify this Google account in your browser, then reauthenticate.",
                error.get("message").and_then(Value::as_str).unwrap_or("Google denied account eligibility")
            ));
        } else if status.is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                project_id = extract_antigravity_project_id(&data);
            }
        }
    }

    if project_id.is_empty() {
        project_id = onboard_antigravity_project(&state.http_client(), daily_url, access_token)
            .await
            .map_err(|error| format!("Antigravity onboarding failed for {email}: {error}"))?;
    }
    if project_id.is_empty() {
        return Err(format!(
            "Antigravity onboarding for {email} returned no project; reauthenticate once the account is provisioned"
        ));
    }

    let now_secs = current_timestamp_secs();
    let now_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let expired_rfc3339 = format_rfc3339(now_secs.saturating_add(expires_in.max(0) as u64));

    let credential = json!({
        "type": "antigravity",
        "access_token": access_token,
        "refresh_token": refresh_token,
        "project_id": project_id,
        "email": email,
        "expires_in": expires_in,
        "timestamp": now_millis,
        "expired": expired_rfc3339,
        "disabled": false
    });

    let filename = format!("antigravity-{}.json", sanitize_filename(&email));
    let mut target = auth_dir.join(filename);
    let mut existing = expected_target;
    if let Some(name) = requested_name {
        target = auth_dir.join(name);
    } else {
        let mut entries = tokio::fs::read_dir(&auth_dir)
            .await
            .map_err(|e| e.to_string())?;
        while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let raw = tokio::fs::read(entry.path())
                .await
                .map_err(|e| e.to_string())?;
            if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
                if value["type"] == "antigravity"
                    && value["email"]
                        .as_str()
                        .is_some_and(|old| old.eq_ignore_ascii_case(&email))
                {
                    if existing.is_some() {
                        return Err("Multiple credentials match this Google account; reauthenticate from its account card".to_string());
                    }
                    target = entry.path();
                    existing = Some(value);
                }
            }
        }
    }
    persist_antigravity_credential(state, session, &target, &credential, existing.as_ref())?;

    session.saved_account_email = Some(email);
    session.status = SessionStatus::Completed;
    Ok(())
}

fn create_codex_auth_url(params: &HashMap<String, String>) -> (String, String, OAuthSession) {
    let state = new_state();
    let (verifier, challenge) = generate_pkce();
    let auth_url = params
        .get("auth_url")
        .cloned()
        .unwrap_or_else(|| CODEX_DEFAULT_AUTH_URL.to_string());
    let token_url = params
        .get("token_url")
        .cloned()
        .unwrap_or_else(|| CODEX_DEFAULT_TOKEN_URL.to_string());
    let redirect_uri = params
        .get("redirect_uri")
        .cloned()
        .unwrap_or_else(|| CODEX_DEFAULT_REDIRECT.to_string());
    let url = format!(
        "{auth_url}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&originator=codex_vscode",
        url_encode(CODEX_CLIENT_ID),
        url_encode(&redirect_uri),
        url_encode(CODEX_SCOPES),
        url_encode(&challenge),
        url_encode(&state),
    );
    let session = OAuthSession {
        state: state.clone(),
        provider: "codex".to_string(),
        verifier,
        challenge,
        redirect_uri,
        token_url,
        poll_url: String::new(),
        uuid: String::new(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };
    (url, state, session)
}

fn create_xai_auth_url(params: &HashMap<String, String>) -> (String, String, OAuthSession) {
    let state = new_state();
    let (verifier, challenge) = generate_pkce();
    let auth_url = params
        .get("auth_url")
        .cloned()
        .unwrap_or_else(|| "https://auth.x.ai/oauth2/authorize".to_string());
    let token_url = params
        .get("token_url")
        .cloned()
        .unwrap_or_else(|| "https://auth.x.ai/oauth2/token".to_string());
    let redirect_uri = params
        .get("redirect_uri")
        .cloned()
        .unwrap_or_else(|| "http://127.0.0.1:56121/callback".to_string());
    // The catalog host is overridable like every other endpoint in this flow, so
    // a QA run can point it at a mock instead of reaching api.x.ai with a fake
    // token. Without it the callback always calls the live provider.
    let base_url = params
        .get("base_url")
        .cloned()
        .unwrap_or_else(|| "https://api.x.ai/v1".to_string());
    let client_id = "b1a00492-073a-47ea-816f-4c329264a828";
    let scope = "openid profile email offline_access grok-cli:access api:access";
    let url = format!(
        "{auth_url}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        url_encode(client_id), url_encode(&redirect_uri), url_encode(scope), url_encode(&challenge), state
    );
    let session = OAuthSession {
        state: state.clone(),
        provider: "xai".to_string(),
        verifier,
        challenge: client_id.to_string(),
        redirect_uri,
        token_url,
        poll_url: base_url,
        uuid: "grok-4.6,grok-4.5,grok-4.3".to_string(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };
    (url, state, session)
}

async fn exchange_xai_code(
    state: &AppState,
    session: &mut OAuthSession,
    code: &str,
) -> Result<(), String> {
    // auth.x.ai is unreachable through the egress proxy. A proxied exchange
    // fails closed and the desktop reports a successful callback anyway.
    let client = state.direct_client();
    let response = client
        .post(&session.token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", session.challenge.as_str()),
            ("code", code),
            ("redirect_uri", session.redirect_uri.as_str()),
            ("code_verifier", session.verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("xAI token exchange failed ({status}): {body}"));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "xAI token response missing access_token".to_string())?;
    let email = body
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("xai-account");
    let models = fetch_credential_models(&client, &session.poll_url, access_token, "xai").await?;
    let credential = json!({
        "type":"generic", "provider":"xai", "label":email, "adapter":"openai-chat",
        "base_url":session.poll_url, "api_key":access_token, "auth_mode":"oauth",
        "refresh_token":body.get("refresh_token"), "expired":expiry_from_token_body(&body),
        "token_url":session.token_url, "client_id":session.challenge,
        "models":models, "disabled":false
    });
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    let rendered = serde_json::to_string_pretty(&credential).map_err(|error| error.to_string())?;
    persist_session_credential(
        state,
        session,
        &auth_dir.join(format!("generic-xai-{}.json", sanitize_filename(email))),
        rendered.as_bytes(),
    )
    .map_err(|error| error.to_string())?;
    session.saved_account_email = Some(email.to_string());
    session.status = SessionStatus::Completed;
    Ok(())
}

pub(crate) struct DeviceProvider {
    pub(crate) client_id: &'static str,
    pub(crate) device_url: &'static str,
    pub(crate) token_url: &'static str,
    pub(crate) base_url: &'static str,
    pub(crate) camel_case_poll: bool,
    pub(crate) scope: Option<&'static str>,
}

/// Reads the account's model catalogue from the provider it just authenticated
/// against.
///
/// A credential must never carry a baked-in model list: a static list invents
/// models the account may not actually have, and it rots silently the moment
/// upstream changes its lineup. The catalogue is the provider's to declare, so
/// an unreachable or empty one fails the flow instead of falling back to a
/// guess.
async fn fetch_credential_models(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    provider: &str,
) -> Result<Vec<String>, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let response = client
        .get(&url)
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|error| format!("{provider} model catalog unreachable: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let reason = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        return Err(if reason.is_empty() {
            format!("{provider} model catalog rejected the token ({status})")
        } else {
            format!("{provider} model catalog rejected the token ({status}): {reason}")
        });
    }
    let parsed: Value = response
        .json()
        .await
        .map_err(|error| format!("{provider} model catalog is not JSON: {error}"))?;
    let ids = crate::management::creds::model_ids_from_catalog(&parsed);
    if ids.is_empty() {
        return Err(format!("{provider} returned an empty model catalog"));
    }
    Ok(ids)
}

pub(crate) fn device_provider(provider: &str) -> Option<DeviceProvider> {
    match provider {
        "kimi" => Some(DeviceProvider {
            client_id: "17e5f671-d194-4dfb-9706-5516cb48c098",
            device_url: "https://auth.kimi.com/api/oauth/device_authorization",
            token_url: "https://auth.kimi.com/api/oauth/token",
            base_url: "https://api.kimi.com/coding/v1",
            camel_case_poll: false,
            scope: None,
        }),
        "qwen" => Some(DeviceProvider {
            client_id: "e883ade2-e6e3-4d6d-adf7-f92ceff5fdcb",
            device_url: "https://openapi.qoder.sh/api/v1/deviceToken/register",
            token_url: "https://openapi.qoder.sh/api/v1/deviceToken/poll",
            base_url: "https://openapi.qoder.sh/api/v1",
            camel_case_poll: true,
            scope: None,
        }),
        "nous" => Some(DeviceProvider {
            client_id: "hermes-cli",
            device_url: "https://portal.nousresearch.com/api/oauth/device/code",
            token_url: "https://portal.nousresearch.com/api/oauth/token",
            base_url: "https://inference-api.nousresearch.com/v1",
            camel_case_poll: false,
            scope: Some("inference:invoke"),
        }),
        "github-copilot" => Some(DeviceProvider {
            client_id: "Iv1.b507a08c87ecfe98",
            device_url: "https://github.com/login/device/code",
            token_url: "https://github.com/login/oauth/access_token",
            base_url: "https://api.github.com/copilot_internal/v2/token",
            camel_case_poll: false,
            scope: Some("read:user"),
        }),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Pending,
    Exchanging,
    Completed,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct OAuthSession {
    pub state: String,
    pub provider: String,
    pub verifier: String,
    pub challenge: String,
    pub redirect_uri: String,
    pub token_url: String,
    pub poll_url: String,
    pub uuid: String,
    pub status: SessionStatus,
    pub created_at: Instant,
    pub saved_account_email: Option<String>,
}

static SESSIONS: LazyLock<RwLock<HashMap<String, OAuthSession>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Maximum number of concurrent OAuth sessions retained in memory.
pub const MAX_OAUTH_SESSIONS: usize = 32;

/// Idle lifetime of an OAuth session and of its callback listener task.
pub const OAUTH_SESSION_TTL: Duration = Duration::from_secs(1800);

/// Handle to a spawned OAuth callback listener.
///
/// `OAuthSession` is `Clone` (handlers clone it out of the registry and write it
/// back), so the non-cloneable task handles live in this parallel registry
/// keyed by session state instead of inside the session value.
struct ListenerHandle {
    abort: tokio::task::AbortHandle,
    join: tokio::task::JoinHandle<()>,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ListenerHandle {
    /// Stops the listener immediately; the callback port is released as soon as
    /// the task is cancelled.
    fn abort_now(&self) {
        self.abort.abort();
    }

    /// Aborts the listener and awaits its task so callers observe completion.
    async fn shutdown(self) {
        self.abort.abort();
        let _ = self.join.await;
    }
}

static LISTENERS: LazyLock<Mutex<HashMap<String, ListenerHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Loopback callback ports for the browser-redirect providers. Kept fixed to
/// the production values; tests inject an already-bound listener through
/// `spawn_callback_listener` instead of overriding ports.
fn callback_port(provider: &str) -> u16 {
    match provider {
        "anthropic" => 54545,
        "antigravity" => 51121,
        "codex" => 1455,
        "command-code" => 5959,
        "google-ai-ultra" => 51123,
        _ => 0,
    }
}

/// The port actually bound for `provider` under `offset`.
fn callback_port_with_offset(provider: &str, offset: u16) -> u16 {
    callback_port(provider).saturating_add(offset)
}

/// Binds the provider's callback port on loopback.
async fn bind_callback_listener(
    provider: &str,
    offset: u16,
) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(("127.0.0.1", callback_port_with_offset(provider, offset))).await
}

/// Spawns a callback listener task that exits on the first of the OAuth
/// callback signal or its own TTL `deadline`.
///
/// Takes an already-bound listener and an explicit deadline so tests can drive
/// the task deterministically without touching production ports.
fn spawn_callback_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    finished: Arc<Notify>,
    deadline: tokio::time::Instant,
) -> ListenerHandle {
    let (ready, wait_until_published) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(async move {
        if wait_until_published.await.is_err() {
            return;
        }
        let server = axum::serve(listener, app)
            .with_graceful_shutdown(async move { finished.notified().await });
        // `with_graceful_shutdown` alone still waits for every in-flight
        // connection, so a hung callback would keep the port forever. Racing
        // the whole server future against the TTL deadline hard-bounds the
        // task: when the deadline fires the future is dropped, closing the
        // listener and every accepted connection.
        tokio::select! {
            _ = server => {}
            _ = tokio::time::sleep_until(deadline) => {}
        }
    });
    ListenerHandle {
        abort: join.abort_handle(),
        join,
        ready: Some(ready),
    }
}

/// Updates a session already in the registry in place.
///
/// Late writes from a callback or status poll must never resurrect a session
/// that was cancelled or evicted while the write was in flight, so an absent
/// state is a no-op. The caller holds the `SESSIONS` write guard.
fn update_session_in(sessions: &mut HashMap<String, OAuthSession>, session: OAuthSession) {
    if let Some(slot) = sessions.get_mut(&session.state) {
        if session.provider == "command-code"
            && (slot.status != SessionStatus::Exchanging || slot.uuid != session.uuid)
        {
            return;
        }
        *slot = session;
    }
}

/// Removes sessions idle for at least `ttl`, returning their listener handles
/// for the caller to stop. `now` is supplied so callers and tests stay
/// deterministic instead of reading the wall clock internally.
fn sweep_expired(
    sessions: &mut HashMap<String, OAuthSession>,
    listeners: &mut HashMap<String, ListenerHandle>,
    now: Instant,
    ttl: Duration,
) -> Vec<ListenerHandle> {
    let expired: Vec<String> = sessions
        .iter()
        .filter(|(_, session)| now.saturating_duration_since(session.created_at) >= ttl)
        .map(|(state, _)| state.clone())
        .collect();
    let mut handles = Vec::with_capacity(expired.len());
    for state in expired {
        sessions.remove(&state);
        if let Some(handle) = listeners.remove(&state) {
            handles.push(handle);
        }
    }
    handles
}

/// Evicts the oldest sessions until at most `cap` remain, returning their
/// listener handles.
fn enforce_cap(
    sessions: &mut HashMap<String, OAuthSession>,
    listeners: &mut HashMap<String, ListenerHandle>,
    cap: usize,
) -> Vec<ListenerHandle> {
    if sessions.len() <= cap {
        return Vec::new();
    }
    let mut ordered: Vec<(Instant, String)> = sessions
        .iter()
        .map(|(state, session)| (session.created_at, state.clone()))
        .collect();
    ordered.sort_by_key(|(created_at, _)| *created_at);
    let excess = sessions.len() - cap;
    let mut handles = Vec::new();
    for (_, state) in ordered.into_iter().take(excess) {
        sessions.remove(&state);
        if let Some(handle) = listeners.remove(&state) {
            handles.push(handle);
        }
    }
    handles
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let k: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while !(msg.len() + 8).is_multiple_of(64) {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut h_val = h[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h_val
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h_val = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(h_val);
    }

    let mut out = [0u8; 32];
    for (i, val) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&val.to_be_bytes());
    }
    out
}

pub fn generate_pkce() -> (String, String) {
    let mut random_bytes = [0u8; 32];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut random_bytes);
    let verifier = BASE64_URL_SAFE_NO_PAD.encode(random_bytes);
    let hash = sha256(verifier.as_bytes());
    let challenge = BASE64_URL_SAFE_NO_PAD.encode(hash);
    (verifier, challenge)
}

fn json_status(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn new_state() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    // Exactly 64 hex chars (24 nanos + 40 random): the ZCode plan gateway
    // validates the cli/init + cli/poll bearer as randomBytes(32) and rejects
    // any other length with 400 {code:3004, msg:"invalid_flow"}.
    let mut rand_tail = [0u8; 20];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut rand_tail);
    format!("{nanos:024x}{}", hex::encode(&rand_tail))
}

mod hex {
    pub fn encode(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }
}

pub fn format_rfc3339(secs_since_epoch: u64) -> String {
    let mut days = (secs_since_epoch / 86400) as i64;
    let rem_secs = (secs_since_epoch % 86400) as u32;

    let hours = rem_secs / 3600;
    let minutes = (rem_secs % 3600) / 60;
    let seconds = rem_secs % 60;

    days += 719468;
    let era = if days >= 0 { days } else { days - 146096 } / 146097;
    let doe = (days - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

fn current_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn url_encode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{:02X}", b));
        }
    }
    encoded
}

pub fn create_anthropic_auth_url(
    params: &HashMap<String, String>,
) -> (String, String, OAuthSession) {
    let state = new_state();
    let (verifier, challenge) = generate_pkce();

    let auth_base = params
        .get("auth_url")
        .cloned()
        .or_else(|| std::env::var("ANTHROPIC_AUTH_URL").ok())
        .unwrap_or_else(|| CLAUDE_DEFAULT_AUTH_URL.to_string());

    let token_url = params
        .get("token_url")
        .cloned()
        .or_else(|| std::env::var("ANTHROPIC_TOKEN_URL").ok())
        .unwrap_or_else(|| CLAUDE_DEFAULT_TOKEN_URL.to_string());

    let redirect_uri = params
        .get("redirect_uri")
        .cloned()
        .unwrap_or_else(|| CLAUDE_DEFAULT_REDIRECT.to_string());

    let url = format!(
        "{}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        auth_base,
        url_encode(CLAUDE_CLIENT_ID),
        url_encode(&redirect_uri),
        url_encode(CLAUDE_SCOPES),
        url_encode(&challenge),
        state
    );

    let session = OAuthSession {
        state: state.clone(),
        provider: "anthropic".to_string(),
        verifier,
        challenge,
        redirect_uri,
        token_url,
        poll_url: String::new(),
        uuid: String::new(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };

    (url, state, session)
}

pub fn create_cursor_auth_url(params: &HashMap<String, String>) -> (String, String, OAuthSession) {
    let state = new_state();
    let (verifier, challenge) = generate_pkce();
    let uuid = new_state();

    let auth_base = params
        .get("auth_url")
        .cloned()
        .or_else(|| std::env::var("CURSOR_AUTH_URL").ok())
        .unwrap_or_else(|| CURSOR_DEFAULT_LOGIN_URL.to_string());

    let poll_url = params
        .get("poll_url")
        .cloned()
        .or_else(|| std::env::var("CURSOR_POLL_URL").ok())
        .unwrap_or_else(|| CURSOR_DEFAULT_POLL_URL.to_string());

    let url = format!(
        "{}?challenge={}&uuid={}&mode=login&redirectTarget=cli",
        auth_base,
        url_encode(&challenge),
        url_encode(&uuid)
    );

    let session = OAuthSession {
        state: state.clone(),
        provider: "cursor".to_string(),
        verifier,
        challenge,
        redirect_uri: String::new(),
        token_url: String::new(),
        poll_url,
        uuid,
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };

    (url, state, session)
}

/// Publishes a freshly created session, together with the callback listener
/// handle when the flow opened one, in a single critical section.
///
/// Session and listener enter their registries under one lock acquisition
/// (`SESSIONS` then `LISTENERS`), so a listener can never be recorded for a
/// session that a concurrent `cancel_session` or cap/sweep eviction already
/// removed. Sweep runs before the insert and the cap after it, so the just
/// created session is never the eviction victim.
fn publish_session(session: OAuthSession, listener: Option<ListenerHandle>) {
    let now = Instant::now();
    let mut sessions = SESSIONS.write().unwrap();
    let mut listeners = LISTENERS.lock().unwrap();
    for handle in sweep_expired(&mut sessions, &mut listeners, now, OAUTH_SESSION_TTL) {
        handle.abort_now();
    }
    let state = session.state.clone();
    sessions.insert(state.clone(), session);
    if let Some(handle) = listener {
        listeners.insert(state.clone(), handle);
    }
    for handle in enforce_cap(&mut sessions, &mut listeners, MAX_OAUTH_SESSIONS) {
        handle.abort_now();
    }
    if sessions.contains_key(&state) {
        if let Some(handle) = listeners.get_mut(&state) {
            if let Some(ready) = handle.ready.take() {
                let _ = ready.send(());
            }
        }
    } else if let Some(handle) = listeners.remove(&state) {
        handle.abort_now();
    }
}

fn session_is_active(state: &str) -> bool {
    SESSIONS.read().unwrap().get(state).is_some_and(|session| {
        Instant::now().saturating_duration_since(session.created_at) < OAUTH_SESSION_TTL
    })
}

#[cfg(test)]
fn write_session_credential(
    session: &OAuthSession,
    path: &std::path::Path,
    contents: &[u8],
) -> Result<(), String> {
    write_session_credential_with(session, || {
        write_credential_atomically(path, contents).map_err(|error| error.to_string())
    })
}

/// Runs a synchronous credential mutation under the shared composition lock.
///
/// `block_in_place` is only legal on the multi-threaded runtime; management
/// handlers run there, while unit tests use the current-thread runtime and must
/// not panic on the same code path.
fn with_composition_lock<T>(_state: &AppState, body: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current()
        .map(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi_thread {
        tokio::task::block_in_place(body)
    } else {
        body()
    }
}

fn persist_session_credential(
    state: &AppState,
    session: &OAuthSession,
    path: &std::path::Path,
    contents: &[u8],
) -> Result<(), String> {
    with_composition_lock(state, || {
        let _mutation = state.settings.composition_lock();
        write_session_credential_with(session, || {
            super::creds::persist_credential(state, path, contents)
                .map_err(|error| error.to_string())
        })
    })
}

fn merge_antigravity_credential(
    issued: &Value,
    expected: Option<&Value>,
    current: Option<Value>,
) -> Result<Value, String> {
    if let Some(expected) = expected {
        let mut current = current.ok_or("Reauthentication target was removed")?;
        if current["type"] != "antigravity"
            || !current["email"].as_str().is_some_and(|email| {
                issued["email"]
                    .as_str()
                    .is_some_and(|new| email.eq_ignore_ascii_case(new))
            })
            || current["type"] != expected["type"]
            || current["refresh_token"] != expected["refresh_token"]
            || current["access_token"] != expected["access_token"]
        {
            return Err(
                "Reauthentication target changed or belongs to a different Google account"
                    .to_string(),
            );
        }
        for field in [
            "access_token",
            "refresh_token",
            "project_id",
            "email",
            "expires_in",
            "timestamp",
            "expired",
        ] {
            if field != "refresh_token"
                || issued[field]
                    .as_str()
                    .is_some_and(|token| !token.is_empty())
            {
                current[field] = issued[field].clone();
            }
        }
        Ok(current)
    } else if current.is_some() {
        Err("OAuth credential target already exists".to_string())
    } else {
        Ok(issued.clone())
    }
}

fn persist_antigravity_credential(
    state: &AppState,
    session: &OAuthSession,
    path: &std::path::Path,
    issued: &Value,
    expected: Option<&Value>,
) -> Result<(), String> {
    with_composition_lock(state, || {
        let _mutation = state.settings.composition_lock();
        write_session_credential_with(session, || {
            let current = match std::fs::read(path) {
                Ok(raw) => {
                    Some(serde_json::from_slice::<Value>(&raw).map_err(|error| error.to_string())?)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.to_string()),
            };
            let credential = merge_antigravity_credential(issued, expected, current)?;
            let contents =
                serde_json::to_vec_pretty(&credential).map_err(|error| error.to_string())?;
            super::creds::persist_credential(state, path, &contents)
                .map_err(|error| error.to_string())
        })
    })
}

fn write_session_credential_with(
    session: &OAuthSession,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let sessions = SESSIONS.read().unwrap();
    if !sessions.get(&session.state).is_some_and(|active| {
        Instant::now().saturating_duration_since(active.created_at) < OAUTH_SESSION_TTL
            && (session.provider != "command-code"
                || (active.status == SessionStatus::Exchanging
                    && active.uuid == session.uuid
                    && active.created_at == session.created_at))
    }) {
        return Err("OAuth session expired or cancelled".to_string());
    }
    persist()
}

async fn start_device_session(
    state: &AppState,
    provider: &str,
    params: &HashMap<String, String>,
) -> Result<Value, String> {
    let spec = device_provider(provider)
        .ok_or_else(|| format!("unsupported device provider: {provider}"))?;
    let device_url = params
        .get("device_url")
        .map(String::as_str)
        .unwrap_or(spec.device_url);
    let token_url = params
        .get("token_url")
        .cloned()
        .unwrap_or_else(|| spec.token_url.to_string());
    let mut start_form = vec![("client_id", spec.client_id)];
    if let Some(scope) = spec.scope {
        start_form.push(("scope", scope));
    }
    let response = state
        .http_client()
        .post(device_url)
        .header("accept", "application/json")
        .form(&start_form)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("device authorization failed ({status}): {body}"));
    }
    let device_code = body
        .get("device_code")
        .or_else(|| body.get("deviceCode"))
        .and_then(Value::as_str)
        .ok_or_else(|| "device authorization missing device_code".to_string())?;
    let user_code = body
        .get("user_code")
        .or_else(|| body.get("userCode"))
        .and_then(Value::as_str)
        .ok_or_else(|| "device authorization missing user_code".to_string())?;
    let url = body
        .get("verification_uri_complete")
        .or_else(|| body.get("verificationUriComplete"))
        .or_else(|| body.get("verification_uri"))
        .or_else(|| body.get("verificationUri"))
        .and_then(Value::as_str)
        .ok_or_else(|| "device authorization missing verification URI".to_string())?;
    let state_token = format!("{}-{}", &provider[..3.min(provider.len())], new_state());
    publish_session(
        OAuthSession {
            state: state_token.clone(),
            provider: provider.to_string(),
            verifier: device_code.to_string(),
            challenge: spec.client_id.to_string(),
            redirect_uri: params
                .get("exchange_url")
                .cloned()
                .unwrap_or_else(|| spec.base_url.to_string()),
            token_url,
            poll_url: if spec.camel_case_poll {
                "camel"
            } else {
                "snake"
            }
            .to_string(),
            uuid: {
                let catalog_models: Vec<String> =
                    if let Ok(pid) = mahoquot_registry::ProviderId::new(provider) {
                        let contrib =
                            mahoquot_registry::embedded_snapshot().contribution_for_provider(&pid);
                        contrib
                            .models
                            .iter()
                            .map(|m| match m {
                                mahoquot_registry::ContributionItem::Descriptor(d) => {
                                    d.id.as_str().to_string()
                                }
                                mahoquot_registry::ContributionItem::Discovered(d) => {
                                    d.id.as_str().to_string()
                                }
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                catalog_models.join(",")
            },
            status: SessionStatus::Pending,
            created_at: Instant::now(),
            saved_account_email: None,
        },
        None,
    );
    Ok(json!({
        "url": url,
        "state": state_token,
        "provider": provider,
        "status": "ok",
        "flow": "device",
        "user_code": user_code,
        "expires_in": body.get("expires_in").or_else(|| body.get("expiresIn")).cloned().unwrap_or(json!(900)),
    }))
}

async fn poll_device_session(
    state: &AppState,
    session: &mut OAuthSession,
) -> Result<Option<Value>, String> {
    let response = if session.poll_url == "camel" {
        state
            .http_client()
            .post(&session.token_url)
            .form(&[("deviceCode", session.verifier.as_str())])
            .send()
            .await
    } else {
        state
            .http_client()
            .post(&session.token_url)
            .form(&[
                ("client_id", session.challenge.as_str()),
                ("device_code", session.verifier.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .await
    }
    .map_err(|error| error.to_string())?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    if body
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| error == "authorization_pending")
    {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("device token poll failed ({status}): {body}"));
    }
    let mut access_token = body
        .get("access_token")
        .or_else(|| body.get("accessToken"))
        .and_then(Value::as_str)
        .ok_or_else(|| "device token response missing access_token".to_string())?
        .to_string();
    let mut upstream_base = session.redirect_uri.clone();
    if session.provider == "github-copilot" {
        let exchange = state
            .http_client()
            .get(&session.redirect_uri)
            .header("authorization", format!("token {access_token}"))
            .header("accept", "application/json")
            .header("editor-version", "opencodex/0.1.0")
            .header("editor-plugin-version", "opencodex/0.1.0")
            .header("copilot-integration-id", "vscode-chat")
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let exchange_status = exchange.status();
        let exchange_body: Value = exchange.json().await.map_err(|error| error.to_string())?;
        if !exchange_status.is_success() {
            return Err(format!(
                "Copilot token exchange failed ({exchange_status}): {exchange_body}"
            ));
        }
        access_token = exchange_body
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| "Copilot exchange missing token".to_string())?
            .to_string();
        upstream_base = exchange_body
            .get("endpoints")
            .and_then(|v| v.get("api"))
            .and_then(Value::as_str)
            .unwrap_or("https://api.githubcopilot.com")
            .to_string();
    }
    let models = fetch_credential_models(
        &state.http_client(),
        &upstream_base,
        &access_token,
        &session.provider,
    )
    .await?;
    let email = body
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or(&session.provider);
    let credential = json!({
        "type": "generic",
        "provider": session.provider,
        "label": email,
        "adapter": "openai-chat",
        "base_url": upstream_base,
        "api_key": access_token,
        "auth_mode": if matches!(session.provider.as_str(), "kimi") { "oauth" } else { "" },
        "refresh_token": body.get("refresh_token").or_else(|| body.get("refreshToken")),
        "expired": expiry_from_token_body(&body),
        "token_url": session.token_url,
        "client_id": session.challenge,
        "models": models,
        "disabled": false,
    });
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    std::fs::create_dir_all(&auth_dir).map_err(|error| error.to_string())?;
    let filename = format!(
        "generic-{}-{}.json",
        session.provider,
        sanitize_filename(email)
    );
    let rendered = serde_json::to_string_pretty(&credential).map_err(|error| error.to_string())?;
    persist_session_credential(
        state,
        session,
        &auth_dir.join(filename),
        rendered.as_bytes(),
    )
    .map_err(|error| error.to_string())?;
    session.saved_account_email = Some(email.to_string());
    session.status = SessionStatus::Completed;
    Ok(Some(credential))
}

fn expiry_from_token_body(body: &Value) -> String {
    let expires_in = body
        .get("expires_in")
        .or_else(|| body.get("expiresIn"))
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let expires_at = std::time::SystemTime::now()
        .checked_add(std::time::Duration::from_secs(expires_in.max(0) as u64))
        .unwrap_or(std::time::SystemTime::now());
    let unix = expires_at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    mahoquot_providers::format_expired_rfc3339(unix)
}

pub async fn exchange_anthropic_code(
    state: &AppState,
    client: &reqwest::Client,
    auth_dir: &std::path::Path,
    session: &mut OAuthSession,
    code: &str,
    state_param: &str,
) -> Result<Value, String> {
    let mut exchange_code = code.to_string();
    let mut exchange_state = state_param.to_string();
    if let Some(hash_idx) = code.find('#') {
        exchange_code = code[..hash_idx].to_string();
        let frag = &code[hash_idx + 1..];
        if !frag.is_empty() {
            exchange_state = frag.to_string();
        }
    }

    let payload = json!({
        "grant_type": "authorization_code",
        "client_id": CLAUDE_CLIENT_ID,
        "code": exchange_code,
        "state": exchange_state,
        "redirect_uri": session.redirect_uri,
        "code_verifier": session.verifier,
    });

    let resp = client
        .post(&session.token_url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("HTTP request error: {e}"))?;

    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| format!("failed reading body: {e}"))?;

    if !status.is_success() {
        return Err(format!("token endpoint HTTP {status}: {body_text}"));
    }

    let parsed: Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("invalid JSON token response: {e}"))?;

    let access_token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing access_token".to_string())?;
    let refresh_token = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");

    let expires_in_sec = parsed
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600)
        .max(0) as u64;
    let expired_rfc3339 = format_rfc3339(current_timestamp_secs() + expires_in_sec);

    let account_obj = parsed.get("account");
    let email = account_obj
        .and_then(|a| a.get("email_address"))
        .and_then(Value::as_str)
        .unwrap_or("claude-user@anthropic.com");
    let account_id = account_obj
        .and_then(|a| a.get("uuid"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let cred_json = json!({
        "type": "claude",
        "access_token": access_token,
        "refresh_token": refresh_token,
        "email": email,
        "expired": expired_rfc3339,
        "account_id": account_id,
        "identity_slug": "",
        "disabled": false
    });

    let filename = format!("claude-{}.json", sanitize_filename(email));
    let file_path = auth_dir.join(&filename);
    let rendered = serde_json::to_string_pretty(&cred_json)
        .map_err(|e| format!("failed to format json: {e}"))?;
    persist_session_credential(state, session, &file_path, rendered.as_bytes())
        .map_err(|e| format!("failed writing credential file: {e}"))?;

    session.saved_account_email = Some(email.to_string());
    session.status = SessionStatus::Completed;

    Ok(cred_json)
}

async fn exchange_codex_code(
    state: &AppState,
    session: &mut OAuthSession,
    code: &str,
) -> Result<(), String> {
    let response = state
        .http_client()
        .post(&session.token_url)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_CLIENT_ID),
            ("code", code),
            ("redirect_uri", session.redirect_uri.as_str()),
            ("code_verifier", session.verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|error| format!("Codex token request failed: {error}"))?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("Codex token response was invalid: {error}"))?;
    if !status.is_success() {
        return Err(format!("Codex token exchange failed ({status}): {body}"));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Codex token response missing access_token".to_string())?;
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id_token = body.get("id_token").and_then(Value::as_str).unwrap_or("");
    let claims = decode_jwt_claims(id_token).or_else(|| decode_jwt_claims(access_token));
    let profile = claims
        .as_ref()
        .and_then(|value| value.get("https://api.openai.com/profile"));
    let auth = claims
        .as_ref()
        .and_then(|value| value.get("https://api.openai.com/auth"));
    let email = body
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            claims
                .as_ref()
                .and_then(|value| value.get("email"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            profile
                .and_then(|value| value.get("email"))
                .and_then(Value::as_str)
        })
        .unwrap_or("codex-account");
    let account_id = auth
        .and_then(|value| value.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = auth
        .and_then(|value| value.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = current_timestamp_secs();
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600);
    let credential = json!({
        "type": "codex",
        "identity_slug": "",
        "access_token": access_token,
        "account_id": account_id,
        "email": email,
        "expired": format_rfc3339(now.saturating_add(expires_in)),
        "id_token": id_token,
        "last_refresh": format_rfc3339(now),
        "refresh_token": refresh_token
    });
    let suffix = if plan.is_empty() {
        String::new()
    } else {
        format!("-{}", sanitize_filename(plan))
    };
    let filename = format!("codex-{}{}.json", sanitize_filename(email), suffix);
    let rendered = serde_json::to_string_pretty(&credential).map_err(|error| error.to_string())?;
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    persist_session_credential(
        state,
        session,
        &auth_dir.join(filename),
        rendered.as_bytes(),
    )
    .map_err(|error| error.to_string())?;
    session.saved_account_email = Some(email.to_string());
    session.status = SessionStatus::Completed;
    Ok(())
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload_bytes = BASE64_URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| {
            let mut padded = parts[1].to_string();
            while !padded.len().is_multiple_of(4) {
                padded.push('=');
            }
            BASE64_STANDARD.decode(padded)
        })
        .ok()?;
    serde_json::from_slice(&payload_bytes).ok()
}

pub async fn poll_cursor_session(
    state: &AppState,
    client: &reqwest::Client,
    auth_dir: &std::path::Path,
    session: &mut OAuthSession,
) -> Result<Option<Value>, String> {
    let poll_url = format!(
        "{}?uuid={}&verifier={}",
        session.poll_url,
        url_encode(&session.uuid),
        url_encode(&session.verifier)
    );

    let resp = client
        .get(&poll_url)
        .send()
        .await
        .map_err(|e| format!("Cursor poll HTTP error: {e}"))?;

    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Cursor poll error {status}: {body}"));
    }

    let body_text = resp
        .text()
        .await
        .map_err(|e| format!("failed reading body: {e}"))?;
    let parsed: Value =
        serde_json::from_str(&body_text).map_err(|e| format!("invalid JSON poll response: {e}"))?;

    let access_token = parsed
        .get("accessToken")
        .or_else(|| parsed.get("access_token"))
        .and_then(Value::as_str)
        .ok_or_else(|| "missing accessToken in poll response".to_string())?;

    let refresh_token = parsed
        .get("refreshToken")
        .or_else(|| parsed.get("refresh_token"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let claims = decode_jwt_claims(access_token).or_else(|| decode_jwt_claims(refresh_token));

    let email = claims
        .as_ref()
        .and_then(|c| c.get("email"))
        .and_then(Value::as_str)
        .unwrap_or("cursor-user@cursor.com");

    let account_id = claims
        .as_ref()
        .and_then(|c| c.get("sub"))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_else(|| session.uuid.clone());

    let expired_rfc3339 = claims
        .as_ref()
        .and_then(|c| c.get("exp"))
        .and_then(Value::as_i64)
        .filter(|&exp| exp > 0)
        .map(|exp| format_rfc3339(exp as u64))
        .unwrap_or_else(|| format_rfc3339(current_timestamp_secs() + 30 * 86400));

    let cred_json = json!({
        "type": "cursor",
        "access_token": access_token,
        "refresh_token": refresh_token,
        "email": email,
        "expired": expired_rfc3339,
        "account_id": account_id,
        "identity_slug": "",
        "disabled": false
    });

    let filename = format!("cursor-{}.json", sanitize_filename(email));
    let file_path = auth_dir.join(&filename);
    let rendered = serde_json::to_string_pretty(&cred_json)
        .map_err(|e| format!("failed formatting json: {e}"))?;
    persist_session_credential(state, session, &file_path, rendered.as_bytes())
        .map_err(|e| format!("failed writing credential file: {e}"))?;

    session.saved_account_email = Some(email.to_string());
    session.status = SessionStatus::Completed;

    Ok(Some(cred_json))
}

pub async fn cancel_session(Query(params): Query<HashMap<String, String>>) -> Response {
    let Some(state) = params
        .get("state")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "missing state", "status": "error" }),
        );
    };

    let handle = {
        let mut sessions = SESSIONS.write().unwrap();
        sessions.remove(state);
        LISTENERS.lock().unwrap().remove(state)
    };
    if let Some(handle) = handle {
        handle.shutdown().await;
    }
    json_status(StatusCode::OK, json!({ "status": "ok" }))
}

pub(crate) async fn auth_status(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Some(session_state) = params
        .get("state")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let session_opt = {
            let sessions = SESSIONS.read().unwrap();
            sessions.get(session_state).cloned()
        };

        if let Some(mut session) = session_opt {
            if Instant::now().saturating_duration_since(session.created_at) >= OAUTH_SESSION_TTL {
                let handle = {
                    let mut sessions = SESSIONS.write().unwrap();
                    sessions.remove(session_state);
                    LISTENERS.lock().unwrap().remove(session_state)
                };
                if let Some(handle) = handle {
                    handle.shutdown().await;
                }
                return json_status(
                    StatusCode::NOT_FOUND,
                    json!({ "status": "error", "error": "OAuth session expired" }),
                );
            }
            if session.provider == "zcode" && session.status == SessionStatus::Pending {
                let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
                let poll_result =
                    poll_zcode_session(&state, &state.http_client(), &auth_dir, &mut session).await;
                if !session_is_active(session_state) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match poll_result {
                    Ok(Some(_cred)) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after zcode onboarding: {error}");
                        }
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::OK,
                            json!({ "status": "ok", "provider": "zcode" }),
                        );
                    }
                    Ok(None) => {
                        return json_status(StatusCode::OK, json!({ "status": "pending" }));
                    }
                    Err(err) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        session.status = SessionStatus::Failed(err.clone());
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::BAD_REQUEST,
                            json!({ "status": "error", "error": err }),
                        );
                    }
                }
            }
            if session.provider == "cursor" && session.status == SessionStatus::Pending {
                let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
                let poll_result =
                    poll_cursor_session(&state, &state.http_client(), &auth_dir, &mut session)
                        .await;
                if !session_is_active(session_state) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match poll_result {
                    Ok(Some(_cred)) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after cursor onboarding: {error}");
                        }
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::OK,
                            json!({ "status": "ok", "provider": "cursor" }),
                        );
                    }
                    Ok(None) => {
                        return json_status(StatusCode::OK, json!({ "status": "pending" }));
                    }
                    Err(err) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        session.status = SessionStatus::Failed(err.clone());
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::BAD_REQUEST,
                            json!({ "status": "error", "error": err }),
                        );
                    }
                }
            }
            if session.provider == "kiro" && session.status == SessionStatus::Pending {
                let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
                let poll_result =
                    poll_kiro_session(&state, &state.http_client(), &auth_dir, &mut session).await;
                if !session_is_active(session_state) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match poll_result {
                    Ok(Some(_label)) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after kiro idc onboarding: {error}");
                        }
                        update_session_in(&mut SESSIONS.write().unwrap(), session.clone());
                        return json_status(
                            StatusCode::OK,
                            json!({ "status": "ok", "provider": "kiro" }),
                        );
                    }
                    Ok(None) => return json_status(StatusCode::OK, json!({ "status": "pending" })),
                    Err(err) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        session.status = SessionStatus::Failed(err.clone());
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::BAD_REQUEST,
                            json!({ "status": "error", "error": err }),
                        );
                    }
                }
            }
            if device_provider(&session.provider).is_some()
                && session.status == SessionStatus::Pending
            {
                let poll_result = poll_device_session(&state, &mut session).await;
                if !session_is_active(session_state) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match poll_result {
                    Ok(Some(_)) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after device onboarding: {error}");
                        }
                        update_session_in(&mut SESSIONS.write().unwrap(), session.clone());
                        return json_status(
                            StatusCode::OK,
                            json!({ "status": "ok", "provider": session.provider }),
                        );
                    }
                    Ok(None) => return json_status(StatusCode::OK, json!({ "status": "pending" })),
                    Err(error) => {
                        if !session_is_active(session_state) {
                            return json_status(
                                StatusCode::NOT_FOUND,
                                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                            );
                        }
                        session.status = SessionStatus::Failed(error.clone());
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::BAD_REQUEST,
                            json!({ "status": "error", "error": error }),
                        );
                    }
                }
            }

            match session.status {
                SessionStatus::Completed => {
                    return json_status(
                        StatusCode::OK,
                        json!({ "status": "ok", "provider": session.provider }),
                    );
                }
                SessionStatus::Pending | SessionStatus::Exchanging => {
                    return json_status(StatusCode::OK, json!({ "status": "pending" }));
                }
                SessionStatus::Failed(msg) => {
                    return json_status(
                        StatusCode::BAD_REQUEST,
                        json!({ "status": "error", "error": msg }),
                    );
                }
            }
        }
    }

    json_status(
        StatusCode::OK,
        json!({ "status": "ok", "accounts": state.get_stats() }),
    )
}

pub fn create_command_code_auth_url(
    params: &HashMap<String, String>,
) -> (String, String, OAuthSession) {
    let state = new_state();
    let auth_base = params
        .get("auth_url")
        .or_else(|| params.get("studio_url"))
        .cloned()
        .or_else(|| std::env::var("COMMAND_CODE_STUDIO_URL").ok())
        .unwrap_or_else(|| COMMAND_CODE_STUDIO_URL.to_string());

    let callback_url = params
        .get("callback")
        .or_else(|| params.get("callback_url"))
        .or_else(|| params.get("redirect_uri"))
        .cloned()
        .unwrap_or_else(|| COMMAND_CODE_DEFAULT_CALLBACK_URL.to_string());

    let whoami_url = params
        .get("whoami_url")
        .cloned()
        .or_else(|| std::env::var("COMMAND_CODE_WHOAMI_URL").ok())
        .unwrap_or_else(|| COMMAND_CODE_DEFAULT_WHOAMI_URL.to_string());

    let base_url = params
        .get("base_url")
        .cloned()
        .unwrap_or_else(|| COMMAND_CODE_DEFAULT_BASE_URL.to_string());

    let url = if auth_base.contains("/studio/auth/cli") {
        format!(
            "{}?callback={}&state={}",
            auth_base,
            url_encode(&callback_url),
            url_encode(&state)
        )
    } else {
        format!(
            "{}/studio/auth/cli?callback={}&state={}",
            auth_base.trim_end_matches('/'),
            url_encode(&callback_url),
            url_encode(&state)
        )
    };

    let session = OAuthSession {
        state: state.clone(),
        provider: "command-code".to_string(),
        verifier: String::new(),
        challenge: base_url,
        redirect_uri: callback_url,
        token_url: whoami_url,
        poll_url: String::new(),
        uuid: "deepseek/deepseek-v4-flash".to_string(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };

    (url, state, session)
}

async fn exchange_command_code_callback(
    state: &AppState,
    session: &mut OAuthSession,
    api_key: &str,
    _user_name: &str,
) -> Result<(), String> {
    let whoami_url = if session.token_url.is_empty() {
        COMMAND_CODE_DEFAULT_WHOAMI_URL
    } else {
        &session.token_url
    };

    let response = state
        .http_client()
        .get(whoami_url)
        .header("authorization", format!("Bearer {api_key}"))
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|err| format!("Command Code whoami request failed: {err}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Command Code whoami validation failed with status {status}"
        ));
    }

    let body: Value = response
        .json()
        .await
        .map_err(|err| format!("Command Code whoami response was invalid JSON: {err}"))?;

    let validated_user_id = body
        .get("user")
        .and_then(|u| u.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "Command Code whoami response missing user.id".to_string())?;
    let validated_user_name = body
        .get("user")
        .and_then(|u| u.get("userName").or_else(|| u.get("username")))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "Command Code whoami response missing user.userName".to_string())?;

    let final_label = validated_user_name.trim();

    let base_url =
        if session.challenge.is_empty() || session.challenge == COMMAND_CODE_DEFAULT_BASE_URL {
            "https://api.commandcode.ai"
        } else {
            &session.challenge
        };

    let models =
        fetch_credential_models(&state.http_client(), base_url, api_key, "command-code").await?;

    let credential = json!({
        "type": "generic",
        "provider": "command-code",
        "account_id": validated_user_id,
        "label": final_label,
        "adapter": "command-code",
        "base_url": base_url,
        "api_key": api_key,
        "auth_mode": "oauth",
        "models": models,
        "disabled": false,
    });

    let filename = format!(
        "generic-command-code-{}.json",
        sanitize_filename(final_label)
    );
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    let rendered = serde_json::to_string_pretty(&credential).map_err(|e| e.to_string())?;
    persist_session_credential(
        state,
        session,
        &auth_dir.join(filename),
        rendered.as_bytes(),
    )?;

    session.saved_account_email = Some(final_label.to_string());
    state.rescan_pool().map_err(|error| error.to_string())?;
    session.status = SessionStatus::Completed;
    Ok(())
}

fn claim_command_code_session(state: &str) -> Result<OAuthSession, String> {
    let mut sessions = SESSIONS.write().unwrap();
    let session = sessions
        .get_mut(state)
        .filter(|session| {
            session.provider == "command-code"
                && session.status == SessionStatus::Pending
                && Instant::now().saturating_duration_since(session.created_at) < OAUTH_SESSION_TTL
        })
        .ok_or_else(|| "Command Code OAuth state is not pending".to_string())?;
    session.status = SessionStatus::Exchanging;
    session.uuid = new_state();
    Ok(session.clone())
}

pub async fn oauth_callback(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if !body.is_empty() {
        let Ok(body_json) = serde_json::from_slice::<Value>(&body) else {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Command Code callback must be valid JSON", "status": "error" }),
            );
        };

        if !body_json.is_object() {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Command Code callback must be an object", "status": "error" }),
            );
        }

        let state_val = body_json.get("state").and_then(Value::as_str).unwrap_or("");
        if state_val.is_empty() {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Command Code callback missing state", "status": "error" }),
            );
        }

        let api_key = body_json
            .get("apiKey")
            .or_else(|| body_json.get("api_key"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_id = body_json
            .get("userId")
            .or_else(|| body_json.get("user_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_name = body_json
            .get("userName")
            .or_else(|| body_json.get("user_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let key_name = body_json
            .get("keyName")
            .or_else(|| body_json.get("key_name"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if api_key.trim().is_empty()
            || user_id.trim().is_empty()
            || user_name.trim().is_empty()
            || key_name.trim().is_empty()
        {
            return json_status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Command Code callback missing required fields", "status": "error" }),
            );
        }

        let mut session = match claim_command_code_session(state_val) {
            Ok(session) => session,
            Err(error) => {
                return json_status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": error, "status": "error" }),
                )
            }
        };
        let exchange_result =
            exchange_command_code_callback(&state, &mut session, api_key, user_name).await;
        if !session_is_active(state_val) {
            return json_status(
                StatusCode::NOT_FOUND,
                json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
            );
        }
        match exchange_result {
            Ok(()) => {
                update_session_in(&mut SESSIONS.write().unwrap(), session);
                return json_status(
                    StatusCode::OK,
                    json!({ "status": "ok", "success": true, "provider": "command-code" }),
                );
            }
            Err(err) => {
                session.status = SessionStatus::Failed(err.clone());
                update_session_in(&mut SESSIONS.write().unwrap(), session);
                return json_status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": err, "status": "error" }),
                );
            }
        }
    }
    if let (Some(code), Some(state_param)) = (params.get("code"), params.get("state")) {
        let session_opt = {
            let sessions = SESSIONS.read().unwrap();
            sessions.get(state_param).cloned()
        };

        if let Some(mut session) = session_opt {
            if session.provider == "codex" && session.status == SessionStatus::Pending {
                let exchange_result = exchange_codex_code(&state, &mut session, code).await;
                if !session_is_active(state_param) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match exchange_result {
                    Ok(()) => {
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after Codex onboarding: {error}");
                        }
                    }
                    Err(error) => session.status = SessionStatus::Failed(error),
                }
                update_session_in(&mut SESSIONS.write().unwrap(), session);
            } else if session.provider == "anthropic"
                && matches!(
                    session.status,
                    SessionStatus::Pending | SessionStatus::Failed(_)
                )
            {
                let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
                let exchange_res = exchange_anthropic_code(
                    &state,
                    &state.http_client(),
                    &auth_dir,
                    &mut session,
                    code,
                    state_param,
                )
                .await;
                if !session_is_active(state_param) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }

                match exchange_res {
                    Ok(_) => {
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after anthropic onboarding: {error}");
                        }
                    }
                    Err(err) => {
                        session.status = SessionStatus::Failed(err.clone());
                        update_session_in(&mut SESSIONS.write().unwrap(), session);
                        return json_status(
                            StatusCode::BAD_REQUEST,
                            json!({"status":"error","error":err}),
                        );
                    }
                }

                update_session_in(&mut SESSIONS.write().unwrap(), session);
            } else if session.provider == "google-ai-ultra"
                && matches!(
                    session.status,
                    SessionStatus::Pending | SessionStatus::Failed(_)
                )
            {
                let exchange_result =
                    exchange_google_ai_ultra_code(&state, &mut session, code).await;
                if !session_is_active(state_param) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match exchange_result {
                    Ok(()) => {
                        if let Err(error) = state.rescan_pool() {
                            eprintln!(
                                "pool rescan failed after Google AI Ultra onboarding: {error}"
                            );
                        }
                    }
                    Err(error) => {
                        session.status = SessionStatus::Failed(error);
                    }
                }
                update_session_in(&mut SESSIONS.write().unwrap(), session);
            } else if session.provider == "xai" && session.status == SessionStatus::Pending {
                let exchange_result = exchange_xai_code(&state, &mut session, code).await;
                if !session_is_active(state_param) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match exchange_result {
                    Ok(()) => {
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after xAI onboarding: {error}");
                        }
                    }
                    Err(error) => session.status = SessionStatus::Failed(error),
                }
                update_session_in(&mut SESSIONS.write().unwrap(), session);
            } else if session.provider == "antigravity" && session.status == SessionStatus::Pending
            {
                let exchange_result = exchange_antigravity_code(&state, &mut session, code).await;
                if !session_is_active(state_param) {
                    return json_status(
                        StatusCode::NOT_FOUND,
                        json!({ "status": "error", "error": "OAuth session expired or cancelled" }),
                    );
                }
                match exchange_result {
                    Ok(()) => {
                        if let Err(error) = state.rescan_pool() {
                            eprintln!("pool rescan failed after Antigravity onboarding: {error}");
                        }
                        for member in &state.pool.load().members {
                            if member.kind() == crate::account::ProviderKind::Antigravity
                                && member.email() == session.saved_account_email
                            {
                                state.monitor.clear_error(&member.id);
                            }
                        }
                    }
                    Err(error) => session.status = SessionStatus::Failed(error),
                }
                update_session_in(&mut SESSIONS.write().unwrap(), session);
            }
        }
    }

    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::static_pages::CALLBACK_HTML,
    )
        .into_response()
}

async fn anthropic_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (url, state, session) = create_anthropic_auth_url(&params);
    let listener = if !params.contains_key("redirect_uri") {
        let listener = match bind_callback_listener(
            "anthropic",
            app_state.oauth_callback_port_offset,
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) => {
                return json_status(
                    StatusCode::CONFLICT,
                    json!({
                        "status": "error",
                        "error": format!("Anthropic callback port {} is unavailable: {error}", callback_port_with_offset("anthropic", app_state.oauth_callback_port_offset))
                    }),
                );
            }
        };
        {
            let finished = Arc::new(Notify::new());
            let callback_state1 = app_state.clone();
            let callback_finished1 = finished.clone();
            let expected_state1 = state.clone();
            let callback_state2 = app_state.clone();
            let callback_finished2 = finished.clone();
            let expected_state2 = state.clone();
            let callback_app = Router::new()
                .route(
                    "/callback",
                    get(move |Query(query): Query<HashMap<String, String>>| {
                        let callback_state = callback_state1.clone();
                        let callback_finished = callback_finished1.clone();
                        let expected_state = expected_state1.clone();
                        async move {
                            if query.get("state") != Some(&expected_state)
                                || query.get("code").is_none_or(|code| code.is_empty())
                            {
                                return json_status(StatusCode::BAD_REQUEST,
                                    json!({"status":"error","error":"Invalid Anthropic OAuth callback"}));
                            }
                            let response = oauth_callback(
                                State(callback_state),
                                Query(query),
                                axum::body::Bytes::new(),
                            )
                            .await;
                            if response.status().is_success() {
                                callback_finished.notify_one();
                            }
                            response
                        }
                    }),
                )
                .route(
                    "/oauth-callback",
                    get(move |Query(query): Query<HashMap<String, String>>| {
                        let callback_state = callback_state2.clone();
                        let callback_finished = callback_finished2.clone();
                        let expected_state = expected_state2.clone();
                        async move {
                            if query.get("state") != Some(&expected_state)
                                || query.get("code").is_none_or(|code| code.is_empty())
                            {
                                return json_status(StatusCode::BAD_REQUEST,
                                    json!({"status":"error","error":"Invalid Anthropic OAuth callback"}));
                            }
                            let response = oauth_callback(
                                State(callback_state),
                                Query(query),
                                axum::body::Bytes::new(),
                            )
                            .await;
                            if response.status().is_success() {
                                callback_finished.notify_one();
                            }
                            response
                        }
                    }),
                );
            Some(spawn_callback_listener(
                listener,
                callback_app,
                finished,
                tokio::time::Instant::now() + OAUTH_SESSION_TTL,
            ))
        }
    } else {
        None
    };
    publish_session(session, listener);
    json_status(
        StatusCode::OK,
        json!({ "url": url, "state": state, "provider": "anthropic", "status": "ok" }),
    )
}

fn auth_url_for(
    provider: &'static str,
    endpoint: &'static str,
    device: bool,
    params: &HashMap<String, String>,
) -> Response {
    if provider == "anthropic" {
        let (url, state, session) = create_anthropic_auth_url(params);
        publish_session(session, None);
        return json_status(
            StatusCode::OK,
            json!({
                "url": url,
                "state": state,
                "provider": provider,
                "status": "ok",
            }),
        );
    }

    let state = if device {
        format!("{}-{}", &provider[..3.min(provider.len())], new_state())
    } else {
        new_state()
    };
    let mut body = json!({
        "url": format!("{endpoint}?state={state}"),
        "state": state,
        "provider": provider,
        "status": "ok",
    });
    if device {
        body["flow"] = json!("device");
        body["expires_in"] = json!(1800);
        body["user_code"] = json!(state);
    }
    json_status(StatusCode::OK, body)
}

async fn bound_oauth_callback(
    state: Arc<AppState>,
    provider: &str,
    expected: &str,
    finished: Arc<Notify>,
    query: HashMap<String, String>,
    body: axum::body::Bytes,
) -> Response {
    let valid_shape = if provider == "command-code" {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .is_some_and(|value| value.get("state").and_then(Value::as_str) == Some(expected))
    } else {
        body.is_empty()
            && query.get("state").map(String::as_str) == Some(expected)
            && query
                .get("code")
                .is_some_and(|code| !code.trim().is_empty())
    };
    let valid_session = SESSIONS
        .read()
        .unwrap()
        .get(expected)
        .is_some_and(|session| {
            session.provider == provider && session.status == SessionStatus::Pending
        });
    if !valid_shape || !valid_session {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({"status":"error","error":"Invalid OAuth callback"}),
        );
    }
    let response = oauth_callback(State(state), Query(query), body).await;
    let completed = SESSIONS
        .read()
        .unwrap()
        .get(expected)
        .is_some_and(|session| {
            session.provider == provider && session.status == SessionStatus::Completed
        });
    if completed && response.status().is_success() {
        finished.notify_one();
        response
    } else if response.status().is_success() {
        json_status(
            StatusCode::BAD_REQUEST,
            json!({"status":"error","error":"OAuth exchange did not complete"}),
        )
    } else {
        response
    }
}

async fn antigravity_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (url, state, session) = create_antigravity_auth_url(&params);
    let listener = if !params.contains_key("redirect_uri") {
        let listener = match bind_callback_listener(
            "antigravity",
            app_state.oauth_callback_port_offset,
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) => {
                return json_status(
                    StatusCode::CONFLICT,
                    json!({
                        "status": "error",
                        "error": format!("Antigravity callback port {} is unavailable: {error}", callback_port_with_offset("antigravity", app_state.oauth_callback_port_offset))
                    }),
                );
            }
        };
        let finished = Arc::new(Notify::new());
        let callback_state = app_state.clone();
        let callback_finished = finished.clone();
        let expected_state = state.clone();
        let callback_app = Router::new().route(
            "/oauth-callback",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let callback_state = callback_state.clone();
                let callback_finished = callback_finished.clone();
                let expected_state = expected_state.clone();
                async move {
                    bound_oauth_callback(
                        callback_state,
                        "antigravity",
                        &expected_state,
                        callback_finished,
                        query,
                        axum::body::Bytes::new(),
                    )
                    .await
                }
            }),
        );
        Some(spawn_callback_listener(
            listener,
            callback_app,
            finished,
            tokio::time::Instant::now() + OAUTH_SESSION_TTL,
        ))
    } else {
        None
    };
    publish_session(session, listener);
    json_status(
        StatusCode::OK,
        json!({
            "url": url,
            "state": state,
            "provider": "antigravity",
            "status": "ok",
        }),
    )
}

async fn cursor_auth_url_handler(Query(params): Query<HashMap<String, String>>) -> Response {
    let (url, state, session) = create_cursor_auth_url(&params);
    publish_session(session, None);
    json_status(
        StatusCode::OK,
        json!({
            "url": url,
            "state": state,
            "provider": "cursor",
            "status": "ok",
        }),
    )
}

async fn codex_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (url, state, session) = create_codex_auth_url(&params);
    let listener = if !params.contains_key("redirect_uri") {
        let listener = match bind_callback_listener("codex", app_state.oauth_callback_port_offset)
            .await
        {
            Ok(listener) => listener,
            Err(error) => {
                return json_status(
                    StatusCode::CONFLICT,
                    json!({
                        "status": "error",
                        "error": format!("Codex callback port {} is unavailable: {error}", callback_port_with_offset("codex", app_state.oauth_callback_port_offset))
                    }),
                );
            }
        };
        let finished = Arc::new(Notify::new());
        let callback_state = app_state.clone();
        let callback_finished = finished.clone();
        let expected_state = state.clone();
        let callback_app = Router::new().route(
            "/auth/callback",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let callback_state = callback_state.clone();
                let callback_finished = callback_finished.clone();
                let expected_state = expected_state.clone();
                async move {
                    bound_oauth_callback(
                        callback_state,
                        "codex",
                        &expected_state,
                        callback_finished,
                        query,
                        axum::body::Bytes::new(),
                    )
                    .await
                }
            }),
        );
        Some(spawn_callback_listener(
            listener,
            callback_app,
            finished,
            tokio::time::Instant::now() + OAUTH_SESSION_TTL,
        ))
    } else {
        None
    };
    publish_session(session, listener);
    json_status(
        StatusCode::OK,
        json!({ "url": url, "state": state, "provider": "codex", "status": "ok" }),
    )
}

async fn command_code_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (url, state, session) = create_command_code_auth_url(&params);
    let listener = if !params.contains_key("redirect_uri") && !params.contains_key("callback") {
        let listener = match bind_callback_listener(
            "command-code",
            app_state.oauth_callback_port_offset,
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) => {
                return json_status(
                    StatusCode::CONFLICT,
                    json!({
                        "status": "error",
                        "error": format!("Command Code callback port {} is unavailable: {error}", callback_port_with_offset("command-code", app_state.oauth_callback_port_offset))
                    }),
                )
            }
        };
        let finished = Arc::new(Notify::new());
        let callback_state = app_state.clone();
        let callback_finished = finished.clone();
        let expected_state = state.clone();
        let callback_app = Router::new().route(
            "/callback",
            post(move |body: axum::body::Bytes| {
                let callback_state = callback_state.clone();
                let callback_finished = callback_finished.clone();
                let expected_state = expected_state.clone();
                async move {
                    bound_oauth_callback(
                        callback_state,
                        "command-code",
                        &expected_state,
                        callback_finished,
                        HashMap::new(),
                        body,
                    )
                    .await
                }
            })
            .options(|| async {
                (
                    StatusCode::NO_CONTENT,
                    [
                        (
                            header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            "https://commandcode.ai",
                        ),
                        (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS"),
                        (header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type"),
                    ],
                )
            }),
        );
        Some(spawn_callback_listener(
            listener,
            callback_app,
            finished,
            tokio::time::Instant::now() + OAUTH_SESSION_TTL,
        ))
    } else {
        None
    };
    publish_session(session, listener);
    json_status(
        StatusCode::OK,
        json!({ "url": url, "state": state, "provider": params.get("provider").map(String::as_str).unwrap_or("command-code"), "status": "ok" }),
    )
}

pub async fn devin_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut params = params;
    params.insert("provider".into(), "devin".into());
    command_code_auth_url_handler(State(app_state), Query(params)).await
}

async fn start_zcode_plan_session(
    state: &AppState,
    params: &HashMap<String, String>,
) -> Result<(String, OAuthSession), String> {
    let _ = params;
    // The CLI poll token doubles as the init/poll bearer (the desktop client's
    // own flow sends a random hex blob as its bearer); the session state is a
    // separate handle so get-auth-status cannot replay the poll bearer.
    let poll_token = new_state();
    let init_url = std::env::var("ZCODE_CLI_INIT_URL")
        .ok()
        .unwrap_or_else(|| mahoquot_providers::zcode::ZCODE_OAUTH_CLI_INIT_URL.to_string());
    let init_response: Value = state
        .http_client()
        .post(&init_url)
        .bearer_auth(&poll_token)
        .header("content-type", "application/json")
        .header("user-agent", mahoquot_providers::zcode::ZCODE_SDK_UA)
        .json(&json!({ "provider": "zai" }))
        .send()
        .await
        .map_err(|err| format!("ZCode plan login init request failed: {err}"))?
        .error_for_status()
        .map_err(|err| format!("ZCode plan login init request failed: {err}"))?
        .json()
        .await
        .map_err(|err| format!("ZCode plan login init response was not valid JSON: {err}"))?;
    let init = mahoquot_providers::zcode::parse_cli_init(&init_response)
        .map_err(|detail| format!("ZCode plan login init failed: {detail}"))?;

    let session = OAuthSession {
        state: new_state(),
        provider: "zcode".to_string(),
        verifier: poll_token,
        challenge: String::new(),
        redirect_uri: init.flow_id,
        token_url: String::new(),
        poll_url: String::new(),
        uuid: String::new(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };
    Ok((init.authorize_url, session))
}

/// One poll step of the gateway's OAuth CLI flow. `Ok(Some(...))` completes
/// the session (credential written), `Ok(None)` keeps it pending, `Err` fails
/// it terminally — the plan JWT has no refresh grant, so a rejected flow needs
/// a fresh browser login.
pub(crate) async fn poll_zcode_session(
    state: &AppState,
    client: &reqwest::Client,
    auth_dir: &Path,
    session: &mut OAuthSession,
) -> Result<Option<String>, String> {
    let flow_id = session.redirect_uri.trim();
    if flow_id.is_empty() {
        return Err("ZCode plan login has no flow id".to_string());
    }
    let poll_url_override = std::env::var("ZCODE_CLI_POLL_URL").ok();
    let poll_url = poll_url_override.unwrap_or_else(|| {
        format!(
            "{}{}/{}",
            mahoquot_providers::zcode::ZCODE_PLAN_ORIGIN,
            mahoquot_providers::zcode::ZCODE_OAUTH_CLI_POLL_PREFIX,
            url_encode(flow_id)
        )
    });
    let poll_response: Value = client
        .get(&poll_url)
        .bearer_auth(&session.verifier)
        .header("user-agent", mahoquot_providers::zcode::ZCODE_SDK_UA)
        .send()
        .await
        .map_err(|err| format!("ZCode plan login poll request failed: {err}"))?
        .error_for_status()
        .map_err(|err| format!("ZCode plan login poll request failed: {err}"))?
        .json()
        .await
        .map_err(|err| format!("ZCode plan login poll response was not valid JSON: {err}"))?;
    match mahoquot_providers::zcode::parse_cli_poll(&poll_response) {
        mahoquot_providers::zcode::ZcodeCliPoll::Pending => Ok(None),
        mahoquot_providers::zcode::ZcodeCliPoll::Ready {
            token,
            email,
            user_id,
            zai_access_token,
        } => {
            let identity = email
                .or(user_id)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| format!("zcode-{}", sanitize_filename(&session.state)));
            let filename = format!("zcode-{}.json", sanitize_filename(&identity));
            let credential = json!({
                "identity_slug": "",
                "access_token": token,
                "refresh_token": zai_access_token.unwrap_or_default(),
                "email": identity,
                // The plan JWT carries no `exp` claim: a stale token is rejected
                // by the gateway (401/3012) and the relay marks the account for
                // re-login instead of attempting a refresh.
                "expired": "2099-12-31T00:00:00Z",
                "type": "zcode",
                "disabled": false,
            });
            let rendered = serde_json::to_string_pretty(&credential).map_err(|e| e.to_string())?;
            persist_session_credential(
                state,
                session,
                &auth_dir.join(filename),
                rendered.as_bytes(),
            )?;
            session.saved_account_email = Some(identity.clone());
            session.status = SessionStatus::Completed;
            Ok(Some(identity))
        }
        mahoquot_providers::zcode::ZcodeCliPoll::Failed(message) => {
            Err(format!("ZCode plan login failed: {message}"))
        }
    }
}

async fn zcode_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    match start_zcode_plan_session(&app_state, &params).await {
        Ok((url, session)) => {
            let state = session.state.clone();
            publish_session(session, None);
            json_status(
                StatusCode::OK,
                json!({ "url": url, "state": state, "provider": "zcode", "status": "ok" }),
            )
        }
        Err(error) => json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": error, "status": "error", "provider": "zcode" }),
        ),
    }
}

/// An SSO OIDC login has no PKCE, no redirect and no callback listener: the
/// operator approves a user code on the portal and this side polls the token
/// endpoint. `OAuthSession` is shared with the redirect-based providers, so the
/// device-flow state rides in its existing slots:
///
/// | slot          | holds           |
/// |---------------|-----------------|
/// | `challenge`   | OIDC client id  |
/// | `verifier`    | OIDC client secret |
/// | `redirect_uri`| Identity Center start URL |
/// | `uuid`        | device code     |
/// | `poll_url`    | Identity Center region |
/// | `token_url`   | profile ARN, once resolved |
async fn start_kiro_session(
    state: &AppState,
    params: &HashMap<String, String>,
) -> Result<(String, String, OAuthSession), String> {
    let region = params
        .get("region")
        .map(String::as_str)
        .unwrap_or(mahoquot_providers::kiro_idc::KIRO_IDC_DEFAULT_REGION)
        .to_string();
    let start_url = params
        .get("start_url")
        .map(String::as_str)
        .unwrap_or(mahoquot_providers::kiro_idc::KIRO_IDC_DEFAULT_START_URL)
        .to_string();

    let client = state.http_client();
    let registration = mahoquot_providers::kiro_idc::register_client(&client, &region).await?;
    let authorization = mahoquot_providers::kiro_idc::start_device_authorization(
        &client,
        &region,
        &registration,
        &start_url,
    )
    .await?;

    let url = if authorization.verification_uri_complete.is_empty() {
        authorization.verification_uri.clone()
    } else {
        authorization.verification_uri_complete.clone()
    };

    let session = OAuthSession {
        state: new_state(),
        provider: "kiro".to_string(),
        verifier: registration.client_secret,
        challenge: registration.client_id,
        redirect_uri: start_url,
        token_url: String::new(),
        poll_url: region,
        uuid: authorization.device_code,
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };

    Ok((url, authorization.user_code, session))
}

/// Polls the device token once. `Ok(None)` means the operator has not approved
/// the code yet; `Ok(Some(label))` means a credential file was written.
pub(crate) async fn poll_kiro_session(
    state: &AppState,
    client: &reqwest::Client,
    auth_dir: &Path,
    session: &mut OAuthSession,
) -> Result<Option<String>, String> {
    let region = session.poll_url.clone();
    let registration = mahoquot_providers::kiro_idc::IdcClient {
        client_id: session.challenge.clone(),
        client_secret: session.verifier.clone(),
    };
    let outcome = mahoquot_providers::kiro_idc::poll_device_token(
        client,
        &region,
        &registration,
        &session.uuid,
    )
    .await?;
    let (access_token, refresh_token, expires_in) = match outcome {
        mahoquot_providers::kiro_idc::IdcPollOutcome::Pending
        | mahoquot_providers::kiro_idc::IdcPollOutcome::SlowDown => return Ok(None),
        mahoquot_providers::kiro_idc::IdcPollOutcome::Approved {
            access_token,
            refresh_token,
            expires_in,
        } => (access_token, refresh_token, expires_in),
    };

    let profile_arn =
        mahoquot_providers::kiro_idc::resolve_profile_arn(client, &access_token).await?;
    session.token_url = profile_arn.clone();

    // The token names no account and the account list is keyed by this label, so
    // the usage endpoint is asked once. It is optional by construction: a
    // failure only costs a generated label.
    let email =
        mahoquot_providers::kiro_idc::fetch_account_email(client, &access_token, &profile_arn)
            .await;
    let label = email
        .clone()
        .unwrap_or_else(|| format!("kiro-{}", &session.state[..12]));

    // The ARN carries the region the profile lives in, and that is the region
    // the runtime host and the OIDC token host both answer on.
    let credential_region = mahoquot_providers::kiro_idc::region_from_profile_arn(&profile_arn)
        .unwrap_or(&region)
        .to_string();

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    let expired = mahoquot_providers::format_expired_rfc3339(now_unix + expires_in.max(0));

    let credential = mahoquot_providers::kiro_idc::credential_document(
        &label,
        &credential_region,
        &registration,
        &access_token,
        &refresh_token,
        &expired,
        &profile_arn,
    );
    let rendered = serde_json::to_string_pretty(&credential).map_err(|error| error.to_string())?;
    let filename = format!("kiro-{}.json", sanitize_filename(&label));
    persist_session_credential(
        state,
        session,
        &auth_dir.join(filename),
        rendered.as_bytes(),
    )?;

    session.saved_account_email = Some(label.clone());
    session.status = SessionStatus::Completed;
    Ok(Some(label))
}

async fn kiro_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    match start_kiro_session(&app_state, &params).await {
        Ok((url, user_code, session)) => {
            let state = session.state.clone();
            publish_session(session, None);
            json_status(
                StatusCode::OK,
                json!({
                    "url": url,
                    "state": state,
                    "provider": "kiro",
                    "status": "ok",
                    "flow": "device",
                    "user_code": user_code,
                }),
            )
        }
        Err(error) => json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": error, "status": "error", "provider": "kiro" }),
        ),
    }
}

async fn xai_auth_url_handler(Query(params): Query<HashMap<String, String>>) -> Response {
    let (url, state, session) = create_xai_auth_url(&params);
    publish_session(session, None);
    json_status(
        StatusCode::OK,
        json!({ "url":url, "state":state, "provider":"xai", "status":"ok" }),
    )
}

async fn device_auth_url(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    provider: &'static str,
) -> Response {
    match start_device_session(&state, provider, &params).await {
        Ok(body) => json_status(StatusCode::OK, body),
        Err(error) => json_status(
            StatusCode::BAD_REQUEST,
            json!({ "status": "error", "error": error }),
        ),
    }
}

pub fn oauth_routes() -> Router<Arc<AppState>> {
    let mut router = Router::new()
        .route("/get-auth-status", get(auth_status))
        .route("/codex-auth-url", get(codex_auth_url_handler))
        .route("/cursor-auth-url", get(cursor_auth_url_handler))
        .route("/anthropic-auth-url", get(anthropic_auth_url_handler))
        .route("/antigravity-auth-url", get(antigravity_auth_url_handler))
        .route("/xai-auth-url", get(xai_auth_url_handler))
        .route("/command-code-auth-url", get(command_code_auth_url_handler))
        .route("/zcode-auth-url", get(zcode_auth_url_handler))
        .route("/kiro-auth-url", get(kiro_auth_url_handler))
        .route("/devin-auth-url", get(devin_auth_url_handler))
        .route(
            "/google-ai-ultra-auth-url",
            get(google_ai_ultra_auth_url_handler),
        )
        .route(
            "/kimi-auth-url",
            get(|state, params| device_auth_url(state, params, "kimi")),
        )
        .route(
            "/qwen-auth-url",
            get(|state, params| device_auth_url(state, params, "qwen")),
        )
        .route(
            "/nous-auth-url",
            get(|state, params| device_auth_url(state, params, "nous")),
        )
        .route(
            "/github-copilot-auth-url",
            get(|state, params| device_auth_url(state, params, "github-copilot")),
        );

    for (provider, endpoint, device) in PROVIDERS {
        router = router.route(
            Box::leak(format!("/{provider}-auth-url").into_boxed_str()),
            get(
                move |Query(params): Query<HashMap<String, String>>| async move {
                    auth_url_for(provider, endpoint, *device, &params)
                },
            ),
        );
    }
    router
}

async fn google_ai_ultra_auth_url_handler(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let client_id = params
        .get("client_id")
        .cloned()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(mahoquot_providers::google_ai_ultra::CLIENT_ID_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let client_secret = params
        .get("client_secret")
        .cloned()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(mahoquot_providers::google_ai_ultra::CLIENT_SECRET_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let (Some(client_id), Some(client_secret)) = (client_id, client_secret) else {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({
                "status": "error",
                "error": format!(
                    "register a Google OAuth client first and pass client_id/client_secret, or set {} / {}",
                    mahoquot_providers::google_ai_ultra::CLIENT_ID_ENV,
                    mahoquot_providers::google_ai_ultra::CLIENT_SECRET_ENV
                )
            }),
        );
    };
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({ "status": "error", "error": "the Google AI Ultra OAuth client is empty" }),
        );
    }
    let callback_port =
        callback_port_with_offset("google-ai-ultra", app_state.oauth_callback_port_offset);
    let state = new_state();
    let (verifier, challenge) = generate_pkce();
    let nonce = mahoquot_providers::google_ai_ultra::random_token(32);
    let dpop_key = match mahoquot_providers::google_ai_ultra::DpopKey::generate() {
        Ok(key) => key,
        Err(error) => {
            return json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "status": "error", "error": error }),
            )
        }
    };
    let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_else(|| {
        format!(
            "http://localhost:{callback_port}{}",
            mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_CALLBACK_PATH
        )
    });
    let authorize_url = mahoquot_providers::google_ai_ultra::authorize_url(
        &client_id,
        &redirect_uri,
        &challenge,
        &state,
        &nonce,
    );
    let token_url = params.get("token_url").cloned().unwrap_or_else(|| {
        mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_TOKEN_URL.to_string()
    });
    let session = OAuthSession {
        state: state.clone(),
        provider: mahoquot_providers::google_ai_ultra::PROVIDER.to_string(),
        verifier,
        challenge,
        redirect_uri,
        token_url,
        poll_url: json!({
            "client_id": client_id,
            "client_secret": client_secret,
            "nonce": nonce,
            "dpop_key": dpop_key,
            "credential_name": params.get("credential_name"),
        })
        .to_string(),
        uuid: String::new(),
        status: SessionStatus::Pending,
        created_at: Instant::now(),
        saved_account_email: None,
    };
    let listener = if !params.contains_key("redirect_uri") {
        let listener = match bind_callback_listener(
            "google-ai-ultra",
            app_state.oauth_callback_port_offset,
        )
        .await
        {
            Ok(listener) => listener,
            Err(error) => {
                return json_status(
                    StatusCode::CONFLICT,
                    json!({
                        "status": "error",
                        "error": format!("Google AI Ultra callback port {callback_port} is unavailable: {error}")
                    }),
                );
            }
        };
        let finished = Arc::new(Notify::new());
        let callback_state = app_state.clone();
        let callback_finished = finished.clone();
        let expected_state = state.clone();
        let callback_app = Router::new().route(
            // The Google client is registered on this exact path, so this
            // listener answers it rather than the `/oauth-callback` path the
            // first-party providers share.
            mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_CALLBACK_PATH,
            get(move |Query(query): Query<HashMap<String, String>>| {
                let callback_state = callback_state.clone();
                let callback_finished = callback_finished.clone();
                let expected_state = expected_state.clone();
                async move {
                    bound_oauth_callback(
                        callback_state,
                        "google-ai-ultra",
                        &expected_state,
                        callback_finished,
                        query,
                        axum::body::Bytes::new(),
                    )
                    .await
                }
            }),
        );
        Some(spawn_callback_listener(
            listener,
            callback_app,
            finished,
            tokio::time::Instant::now() + OAUTH_SESSION_TTL,
        ))
    } else {
        None
    };
    publish_session(session, listener);
    json_status(
        StatusCode::OK,
        json!({
            "url": authorize_url,
            "state": state,
            "provider": mahoquot_providers::google_ai_ultra::PROVIDER,
            "status": "ok",
        }),
    )
}

async fn exchange_google_ai_ultra_code(
    state: &AppState,
    session: &mut OAuthSession,
    code: &str,
) -> Result<(), String> {
    use mahoquot_providers::google_ai_ultra;

    let meta: Value = serde_json::from_str(&session.poll_url).unwrap_or_else(|_| json!({}));
    let field = |name: &str| meta.get(name).and_then(Value::as_str).unwrap_or_default();
    let token_url = session.token_url.clone();
    let redirect_uri = session.redirect_uri.clone();
    let oauth =
        google_ai_ultra::GoogleAiUltraClient::new(field("client_id"), field("client_secret"));
    let dpop_key: google_ai_ultra::DpopKey = serde_json::from_value(meta["dpop_key"].clone())
        .map_err(|error| format!("sign-in lost its DPoP key: {error}"))?;
    let signed_in = google_ai_ultra::exchange_code_at(
        &state.http_client(),
        &token_url,
        &oauth,
        code,
        &session.verifier,
        &redirect_uri,
        field("nonce"),
        &dpop_key,
    )
    .await?;

    let email = signed_in
        .id_token
        .as_deref()
        .and_then(|token| decode_jwt_claims(token))
        .and_then(|claims| {
            claims
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let now_secs = current_timestamp_secs();
    let credential = json!({
        "type": "generic",
        "provider": google_ai_ultra::PROVIDER,
        "adapter": google_ai_ultra::PROVIDER,
        "auth_mode": "oauth",
        "label": if email.is_empty() { "Google AI Ultra".to_string() } else { email.clone() },
        "email": email,
        "api_key": signed_in.access_token,
        "refresh_token": signed_in.refresh_token,
        "id_token": signed_in.id_token,
        "client_id": oauth.client_id,
        "client_secret": oauth.client_secret,
        "dpop_key": signed_in.dpop_key,
        "token_url": token_url,
        "base_url": google_ai_ultra::GOOGLE_AI_ULTRA_BASE_URL,
        "models": google_ai_ultra::GOOGLE_AI_ULTRA_MODELS,
        "expired": format_rfc3339(now_secs.saturating_add(signed_in.expires_in.unwrap_or(3600).max(0) as u64)),
        "timestamp": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0),
        "disabled": false,
    });
    let auth_dir = std::path::PathBuf::from(state.settings.current().auth_dir.clone());
    tokio::fs::create_dir_all(&auth_dir)
        .await
        .map_err(|error| format!("cannot create the credential directory: {error}"))?;
    let name = if credential["email"].as_str().is_some_and(|e| !e.is_empty()) {
        format!(
            "google-ai-ultra-{}.json",
            sanitize_filename(credential["email"].as_str().unwrap_or_default())
        )
    } else {
        format!("google-ai-ultra-{}.json", session.state)
    };
    let path = auth_dir.join(name);
    let contents = serde_json::to_vec_pretty(&credential)
        .map_err(|error| format!("cannot serialize the credential: {error}"))?;
    persist_session_credential(state, session, &path, &contents)?;
    session.saved_account_email = if email.is_empty() { None } else { Some(email) };
    session.status = SessionStatus::Completed;
    Ok(())
}

pub async fn start_oauth_by_provider(
    State(state): State<Arc<crate::state::AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let provider = params.get("provider").map(String::as_str).unwrap_or("");
    match provider {
        "devin" => {
            let mut routed = params;
            routed.insert("provider".into(), "command-code".into());
            command_code_auth_url_handler(State(state), Query(routed)).await
        }
        "claude" | "anthropic" => anthropic_auth_url_handler(State(state), Query(params)).await,
        "codex" => codex_auth_url_handler(State(state), Query(params)).await,
        "cursor" => cursor_auth_url_handler(Query(params)).await,
        "antigravity" => antigravity_auth_url_handler(State(state), Query(params)).await,
        "xai" => xai_auth_url_handler(Query(params)).await,
        "command-code" => command_code_auth_url_handler(State(state), Query(params)).await,
        "zcode" => zcode_auth_url_handler(State(state), Query(params)).await,
        "google-ai-ultra" => google_ai_ultra_auth_url_handler(State(state), Query(params)).await,
        "kiro" => kiro_auth_url_handler(State(state), Query(params)).await,
        "kimi" => device_auth_url(State(state), Query(params), "kimi").await,
        "qwen" => device_auth_url(State(state), Query(params), "qwen").await,
        "nous" => device_auth_url(State(state), Query(params), "nous").await,
        _ => (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error":"provider not found"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reauth_preserves_operator_disabled() {
        let old = json!({"type":"antigravity", "email":"u@example.com", "refresh_token":"old", "access_token":"a", "disabled":true, "label":"operator"});
        let issued = json!({"type":"antigravity", "email":"u@example.com", "refresh_token":"new", "access_token":"b", "disabled":false});
        let merged = merge_antigravity_credential(&issued, Some(&old), Some(old.clone())).unwrap();
        assert_eq!(merged["disabled"], true);
        assert_eq!(merged["label"], "operator");
        assert_eq!(merged["refresh_token"], "new");
        assert_eq!(merged["access_token"], "b");
        let mut changed = old.clone();
        changed["refresh_token"] = json!("concurrent-rotation");
        assert!(merge_antigravity_credential(&issued, Some(&old), Some(changed)).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oauth_write_takes_composition_lock() {
        let mut fixture = ReviewFixture::new();
        let session = test_session(&new_state(), Instant::now());
        fixture.insert(session.clone());
        let path = fixture.root.join("antigravity.json");
        let old = json!({"type":"antigravity", "email":"u@example.com", "access_token":"a", "refresh_token":"r", "label":"old", "disabled":false});
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let issued = json!({"type":"antigravity", "email":"u@example.com", "access_token":"b", "refresh_token":"s", "disabled":false});
        let state = Arc::clone(&fixture.state);
        let worker_path = path.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let mutation = fixture.state.settings.composition_lock();
        let worker = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            persist_antigravity_credential(&state, &session, &worker_path, &issued, Some(&old))
        });
        // Make an acknowledged metadata edit while the writer coordinator is
        // held. The OAuth commit must re-read it after acquiring that lock.
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut current: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        current["label"] = json!("latest");
        current["disabled"] = json!(true);
        write_credential_atomically(&path, &serde_json::to_vec(&current).unwrap()).unwrap();
        drop(mutation);
        review_bounded(worker).await.unwrap().unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["label"], "latest");
        assert_eq!(saved["disabled"], true);
        assert_eq!(saved["refresh_token"], "s");
    }

    #[test]
    fn xai_defaults_use_the_published_oauth2_endpoints() {
        let (url, _, session) = create_xai_auth_url(&HashMap::new());
        assert!(url.starts_with("https://auth.x.ai/oauth2/authorize?"));
        assert_eq!(session.token_url, "https://auth.x.ai/oauth2/token");
    }

    #[tokio::test]
    async fn the_google_ai_ultra_sign_in_route_answers_with_consent_url() {
        use tower::ServiceExt;

        let fixture = ReviewFixture::new();
        let response = oauth_routes()
            .with_state(fixture.state.clone())
            .oneshot(
                axum::http::Request::get(
                    "/google-ai-ultra-auth-url?client_id=desktop-client&client_secret=desktop-secret",
                )
                .body(axum::body::Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["provider"], "google-ai-ultra");
        let url = body["url"].as_str().expect("consent url");
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("code_challenge_method=S256"));
        // The same fixed loopback port every browser-redirect provider uses, so
        // the app's remote forwarder can carry the redirect back to the gateway.
        let expected_redirect = format!(
            "redirect_uri={}",
            url_encode(&format!(
                "http://localhost:{}/oauth2callback",
                51123 + fixture.state.oauth_callback_port_offset
            ))
        );
        assert!(url.contains(&expected_redirect), "got: {url}");
        let key = body["state"].as_str().expect("state");
        assert_eq!(SESSIONS.read().unwrap()[key].provider, "google-ai-ultra");
        SESSIONS.write().unwrap().remove(key);
    }

    #[tokio::test]
    async fn the_google_ai_ultra_sign_in_route_requires_a_registered_client() {
        use tower::ServiceExt;

        let fixture = ReviewFixture::new();
        let response = oauth_routes()
            .with_state(fixture.state.clone())
            .oneshot(
                axum::http::Request::get("/google-ai-ultra-auth-url")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains(mahoquot_providers::google_ai_ultra::CLIENT_ID_ENV),
            "the error must name the variable to set: {body}"
        );
    }

    #[test]
    fn every_provider_upstream_advertises_has_a_route() {
        let groups: Value =
            serde_json::from_str(include_str!("../../../../.omo/upstream/route-groups.json"))
                .expect("route groups");
        let advertised: Vec<String> = groups["creds_oauth"]
            .as_array()
            .expect("group")
            .iter()
            .filter_map(|r| r.as_str())
            .filter(|r| r.ends_with("-auth-url"))
            .map(|r| r.split_once(' ').expect("pair").1.to_string())
            .collect();
        let explicit = [
            "anthropic",
            "codex",
            "cursor",
            "xai",
            "antigravity",
            "kimi",
            "qwen",
            "nous",
            "github-copilot",
            "command-code",
            "kiro",
        ];
        for path in &advertised {
            let provider = path.trim_start_matches('/').trim_end_matches("-auth-url");
            assert!(
                PROVIDERS.iter().any(|(p, _, _)| *p == provider) || explicit.contains(&provider),
                "no provider for {path}"
            );
        }
        assert!(!advertised.is_empty());
    }

    #[test]
    fn each_login_attempt_gets_a_distinct_state() {
        let first = new_state();
        let second = new_state();
        assert_ne!(first, second);
        assert!(!first.is_empty());
        // ZCode plan gateway contract: bearer must be exactly 64 hex chars
        // (randomBytes(32)); anything else is rejected as invalid_flow (3004).
        assert_eq!(first.len(), 64, "state must be 64 hex chars");
        assert!(
            first.chars().all(|c| c.is_ascii_hexdigit()),
            "state must be hex"
        );
        assert_eq!(second.len(), 64);
    }

    #[test]
    fn pkce_generation_produces_valid_challenge() {
        let (verifier, challenge) = generate_pkce();
        assert!(!verifier.is_empty());
        assert!(!challenge.is_empty());
        assert_ne!(verifier, challenge);

        let hash = sha256(verifier.as_bytes());
        let expected_challenge = BASE64_URL_SAFE_NO_PAD.encode(hash);
        assert_eq!(challenge, expected_challenge);
    }

    #[test]
    fn sha256_matches_the_standard_abc_vector() {
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[test]
    fn anthropic_auth_url_carries_full_pkce_and_scopes() {
        let mut params = HashMap::new();
        params.insert(
            "redirect_uri".to_string(),
            "http://localhost:54545/callback".to_string(),
        );
        let (url, state, session) = create_anthropic_auth_url(&params);

        assert!(url.starts_with(CLAUDE_DEFAULT_AUTH_URL));
        assert!(url.contains("code_challenge="));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("state={state}")));
        assert!(url.contains("org%3Acreate_api_key"));
        assert_eq!(session.provider, "anthropic");
        assert_eq!(session.status, SessionStatus::Pending);
    }

    #[test]
    fn antigravity_auth_url_carries_pkce_client_id_and_scopes() {
        let mut params = HashMap::new();
        params.insert(
            "redirect_uri".to_string(),
            "http://localhost:51121/oauth-callback".to_string(),
        );
        let (url, state, session) = create_antigravity_auth_url(&params);

        assert!(url.starts_with(ANTIGRAVITY_DEFAULT_AUTH_URL));
        assert!(url.contains("client_id="));
        assert!(url.contains("code_challenge="));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains(&format!("state={state}")));
        assert!(url.contains("cloud-platform"));
        assert_eq!(session.provider, "antigravity");
        assert_eq!(session.status, SessionStatus::Pending);
    }

    #[test]
    fn cursor_auth_url_carries_pkce_and_uuid() {
        let params = HashMap::new();
        let (url, state, session) = create_cursor_auth_url(&params);

        assert!(url.starts_with(CURSOR_DEFAULT_LOGIN_URL));
        assert!(url.contains("challenge="));
        assert!(url.contains("uuid="));
        assert!(url.contains("redirectTarget=cli"));
        assert_eq!(session.provider, "cursor");
        assert_eq!(session.state, state);
    }

    #[test]
    fn command_code_auth_url_carries_studio_url_and_callback() {
        let mut params = HashMap::new();
        params.insert(
            "callback".to_string(),
            "http://127.0.0.1:5959/callback".to_string(),
        );
        let (url, state, session) = create_command_code_auth_url(&params);

        assert!(url.starts_with(COMMAND_CODE_STUDIO_URL));
        assert!(url.contains("/studio/auth/cli"));
        assert!(url.contains("callback="));
        assert!(url.contains(&format!("state={state}")));
        assert_eq!(session.provider, "command-code");
        assert_eq!(session.status, SessionStatus::Pending);
    }

    fn test_session(state: &str, created_at: Instant) -> OAuthSession {
        OAuthSession {
            state: state.to_string(),
            provider: "anthropic".to_string(),
            verifier: String::new(),
            challenge: String::new(),
            redirect_uri: String::new(),
            token_url: String::new(),
            poll_url: String::new(),
            uuid: String::new(),
            status: SessionStatus::Pending,
            created_at,
            saved_account_email: None,
        }
    }

    #[tokio::test]
    async fn token_exchange_uses_published_default_proxy_and_explicit_direct_client() {
        use crate::state::task2_proxy_consumers::{bounded, Fixture, Peer};
        let mut a = Peer::start("a").await;
        let mut b = Peer::start("b").await;
        let mut target = Peer::start("target").await;
        let fixture = Fixture::new(&target.url);
        let session_id = format!("task2-{}", new_state());
        let mut session = test_session(&session_id, Instant::now());
        session.provider = "codex".into();
        session.token_url = format!("{}/token", target.url);
        SESSIONS
            .write()
            .expect("sessions")
            .insert(session_id.clone(), session.clone());
        struct SessionGuard(String);
        impl Drop for SessionGuard {
            fn drop(&mut self) {
                SESSIONS.write().expect("sessions cleanup").remove(&self.0);
            }
        }
        let _session = SessionGuard(session_id);
        for (proxy, peer, token) in [
            (a.url.clone(), &mut a, "token-a"),
            (b.url.clone(), &mut b, "token-b"),
            ("direct".into(), &mut target, "token-target"),
        ] {
            fixture.proxy(&proxy);
            bounded(exchange_codex_code(
                &fixture.state,
                &mut session,
                "dummy-code",
            ))
            .await
            .expect("token exchange");
            peer.captured("/token").await;
            let saved: Value = serde_json::from_slice(
                &std::fs::read(fixture.dir.join("codex-task2_example.invalid.json"))
                    .expect("saved credential"),
            )
            .expect("saved JSON");
            assert_eq!(saved["access_token"], token);
            assert_eq!(session.status, SessionStatus::Completed);
        }
        a.close().await;
        b.close().await;
        target.close().await;
    }

    #[test]
    fn removed_session_cannot_commit_a_credential() {
        let state = format!("removed-{}", new_state());
        let session = test_session(&state, Instant::now());
        let path = std::env::temp_dir().join(format!("oauth-{state}.json"));
        SESSIONS
            .write()
            .unwrap()
            .insert(state.clone(), session.clone());
        assert!(session_is_active(&state));

        SESSIONS.write().unwrap().remove(&state);
        let result = write_session_credential(&session, &path, b"{}");

        assert_eq!(result.unwrap_err(), "OAuth session expired or cancelled");
        assert!(!path.exists());
    }

    fn dummy_listener() -> ListenerHandle {
        let join = tokio::spawn(std::future::pending::<()>());
        ListenerHandle {
            abort: join.abort_handle(),
            join,
            ready: None,
        }
    }

    /// Deterministic test-port fixture: hands out distinct ports from the
    /// project's reserved test range 18840-18899 and returns an already-bound
    /// listener, so no test ever touches a production callback port.
    static TEST_PORT_CURSOR: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    async fn allocate_test_listener() -> (tokio::net::TcpListener, u16) {
        for _ in 0..60 {
            let offset = TEST_PORT_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 60;
            let port = 18840 + offset;
            if let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                return (listener, port);
            }
        }
        panic!("no free test port available in 18840-18899");
    }

    // A listener's port ownership is asserted by awaiting its `JoinHandle`, not by
    // rebinding the port afterwards. `spawn_callback_listener` moves the listener
    // into the task that serves it, so a resolved join means that task - and the
    // socket it owned - was dropped. A rebind cannot express the same fact: these
    // ports are shared with every other test in this binary, so a failed rebind
    // may just mean a concurrent test legitimately took the port after it closed.

    #[tokio::test]
    async fn sweep_expired_returns_the_listeners_of_expired_sessions() {
        let now = Instant::now();
        let mut sessions = HashMap::new();
        let mut listeners = HashMap::new();
        sessions.insert(
            "expired".to_string(),
            test_session(
                "expired",
                now - Duration::from_secs(OAUTH_SESSION_TTL.as_secs() + 1),
            ),
        );
        listeners.insert("expired".to_string(), dummy_listener());
        sessions.insert("fresh".to_string(), test_session("fresh", now));
        listeners.insert("fresh".to_string(), dummy_listener());

        let swept = sweep_expired(&mut sessions, &mut listeners, now, OAUTH_SESSION_TTL);

        assert_eq!(swept.len(), 1);
        assert!(!sessions.contains_key("expired"));
        assert!(sessions.contains_key("fresh"));
        assert!(!listeners.contains_key("expired"));
        assert!(listeners.contains_key("fresh"));
        for handle in swept {
            handle.shutdown().await;
        }
        // The surviving listener is stopped explicitly; dropping its
        // JoinHandle would only detach the task.
        for (_, handle) in listeners.drain() {
            handle.shutdown().await;
        }
    }

    #[tokio::test]
    async fn enforce_session_cap_evicts_oldest_by_created_at() {
        let now = Instant::now();
        let mut sessions = HashMap::new();
        let mut listeners = HashMap::new();
        for index in 0..3u64 {
            let state = format!("cap-{index}");
            sessions.insert(
                state.clone(),
                test_session(&state, now + Duration::from_secs(index)),
            );
            listeners.insert(state, dummy_listener());
        }

        let evicted = enforce_cap(&mut sessions, &mut listeners, 2);

        assert_eq!(evicted.len(), 1);
        assert!(!sessions.contains_key("cap-0"));
        assert!(sessions.contains_key("cap-1"));
        assert!(sessions.contains_key("cap-2"));
        assert!(!listeners.contains_key("cap-0"));
        for handle in evicted {
            handle.shutdown().await;
        }
        // The survivors are stopped explicitly; dropping their JoinHandles
        // would only detach the tasks.
        for (_, handle) in listeners.drain() {
            handle.shutdown().await;
        }
    }

    #[tokio::test]
    async fn listener_task_exits_on_its_own_ttl_deadline() {
        let (listener, port) = allocate_test_listener().await;
        let app = Router::new().route("/callback", get(|| async { "ok" }));
        let finished = Arc::new(Notify::new());
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let mut handle = spawn_callback_listener(listener, app, finished, deadline);
        handle.ready.take().unwrap().send(()).unwrap();

        // A client that opened a connection but never finishes its request is
        // still in flight; the TTL deadline must drop it and the listener.
        use tokio::io::AsyncWriteExt;
        let mut hung = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        hung.write_all(b"GET /callback HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();

        let ListenerHandle { join, .. } = handle;
        tokio::time::timeout(Duration::from_secs(5), join)
            .await
            .expect("listener must self-terminate on its TTL deadline")
            .expect("listener task must not panic");

        drop(hung);
    }

    struct ReviewFixture {
        state: Arc<AppState>,
        root: std::path::PathBuf,
        sessions: Vec<String>,
        tasks: Vec<tokio::task::AbortHandle>,
    }

    /// Hands each fixture its own 100-port slice, so two tests that open a
    /// provider's fixed callback port never contend for it.
    fn next_test_callback_offset() -> u16 {
        use std::sync::atomic::{AtomicU16, Ordering};
        static NEXT: AtomicU16 = AtomicU16::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed) * 100
    }

    impl ReviewFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("review-oauth-{}", new_state()));
            std::fs::create_dir(&root).unwrap();
            let state = Arc::new(
                AppState::new(&crate::config::GatewayConfig {
                    auth_dir: root.clone(),
                    config_path: root.join("config.yaml"),
                    auth_refresh_enabled: false,
                    // The callback ports are fixed per provider, so parallel
                    // tests each need their own slice of the port range.
                    oauth_callback_port_offset: next_test_callback_offset(),
                    ..Default::default()
                })
                .unwrap(),
            );
            Self {
                state,
                root,
                sessions: Vec::new(),
                tasks: Vec::new(),
            }
        }

        fn insert(&mut self, session: OAuthSession) {
            self.sessions.push(session.state.clone());
            SESSIONS
                .write()
                .unwrap()
                .insert(session.state.clone(), session);
        }
    }

    impl Drop for ReviewFixture {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
            for state in &self.sessions {
                SESSIONS.write().unwrap().remove(state);
            }
            std::fs::remove_dir_all(&self.root).expect("remove owned OAuth fixture");
        }
    }

    async fn review_bounded<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("OAuth fixture deadline")
    }

    #[tokio::test]
    async fn review_callback_listeners_reject_invalid_then_complete_locally() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for provider in ["codex", "antigravity", "command-code"] {
            let mut fixture = ReviewFixture::new();
            let hits = Arc::new(AtomicUsize::new(0));
            let daily_hits = Arc::new(AtomicUsize::new(0));
            let seen = hits.clone();
            let daily_seen = daily_hits.clone();
            let mock = Router::new()
                .route("/token", post(move || { let seen = seen.clone(); async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"access_token":"fixture-token","refresh_token":"fixture-refresh","email":"fixture@example.invalid"}))
                }}))
                .route("/userinfo", get(|| async { Json(json!({"email":"fixture@example.invalid"})) }))
                .route("/load", post(|| async { Json(json!({})) }))
                .route("/daily", post(move || { let seen = daily_seen.clone(); async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"response":{"projectId":"local-project"}}))
                }}))
                .route("/whoami", get({ let seen = hits.clone(); move || { let seen = seen.clone(); async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"user":{"id":"fixture-id","userName":"fixture-user"}}))
                }}}))
                .route("/models", get(|| async { Json(json!({"data":[{"id":"fixture-model"}]})) }));
            let (upstream, upstream_port) = allocate_test_listener().await;
            let base = format!("http://127.0.0.1:{upstream_port}");
            let task = tokio::spawn(async move { axum::serve(upstream, mock).await.unwrap() });
            fixture.tasks.push(task.abort_handle());
            let params = HashMap::from([
                ("token_url".into(), format!("{base}/token")),
                ("userinfo_url".into(), format!("{base}/userinfo")),
                ("load_url".into(), format!("{base}/load")),
                ("daily_url".into(), format!("{base}/daily")),
                ("whoami_url".into(), format!("{base}/whoami")),
                ("base_url".into(), base.clone()),
            ]);
            let (_, key, session) = match provider {
                "codex" => create_codex_auth_url(&params),
                "antigravity" => create_antigravity_auth_url(&params),
                _ => create_command_code_auth_url(&params),
            };
            fixture.insert(session);
            let finished = Arc::new(Notify::new());
            let app = Router::new().route(
                "/callback",
                get({
                    let state = fixture.state.clone();
                    let key = key.clone();
                    let finished = finished.clone();
                    move |Query(query): Query<HashMap<String, String>>| {
                        let state = state.clone();
                        let key = key.clone();
                        let finished = finished.clone();
                        async move {
                            bound_oauth_callback(
                                state,
                                provider,
                                &key,
                                finished,
                                query,
                                axum::body::Bytes::new(),
                            )
                            .await
                        }
                    }
                })
                .post({
                    let state = fixture.state.clone();
                    let key = key.clone();
                    let finished = finished.clone();
                    move |body: axum::body::Bytes| {
                        let state = state.clone();
                        let key = key.clone();
                        let finished = finished.clone();
                        async move {
                            bound_oauth_callback(
                                state,
                                provider,
                                &key,
                                finished,
                                HashMap::new(),
                                body,
                            )
                            .await
                        }
                    }
                }),
            );
            let (listener, port) = allocate_test_listener().await;
            let mut handle = spawn_callback_listener(
                listener,
                app,
                finished,
                tokio::time::Instant::now() + OAUTH_SESSION_TTL,
            );
            fixture.tasks.push(handle.abort.clone());
            handle.ready.take().unwrap().send(()).unwrap();
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let url = format!("http://127.0.0.1:{port}/callback");
            for request in [
                client.get(&url),
                client
                    .get(&url)
                    .query(&[("state", "wrong"), ("code", "valid")]),
                client.post(&url).body("{"),
            ] {
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                response.bytes().await.unwrap();
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            let request = if provider == "command-code" {
                client.post(&url).json(&json!({"state":key,"apiKey":"fixture-key","userId":"id","userName":"name","keyName":"key"}))
            } else {
                client
                    .get(&url)
                    .query(&[("state", key.as_str()), ("code", "valid")])
            };
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.bytes().await.unwrap();
            review_bounded(handle.join).await.unwrap();
            assert_eq!(
                SESSIONS.read().unwrap()[&key].status,
                SessionStatus::Completed
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            if provider == "antigravity" {
                assert_eq!(daily_hits.load(Ordering::SeqCst), 1);
                let saved: Value = serde_json::from_slice(
                    &std::fs::read(
                        fixture
                            .root
                            .join("antigravity-fixture_example.invalid.json"),
                    )
                    .unwrap(),
                )
                .unwrap();
                assert_eq!(saved["project_id"], "local-project");
            }
            task.abort();
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn review_command_code_claim_rejects_overlap_and_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut fixture = ReviewFixture::new();
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = Router::new()
            .route(
                "/whoami",
                get({
                    let arrived = arrived.clone();
                    let release = release.clone();
                    let hits = hits.clone();
                    move || {
                        let arrived = arrived.clone();
                        let release = release.clone();
                        let hits = hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            arrived.notify_one();
                            release.notified().await;
                            Json(json!({"user":{"id":"id","userName":"fixture-user"}}))
                        }
                    }
                }),
            )
            .route(
                "/models",
                get(|| async { Json(json!({"data":[{"id":"fixture-model"}]})) }),
            );
        let (listener, port) = allocate_test_listener().await;
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        fixture.tasks.push(task.abort_handle());
        let (_, key, session) = create_command_code_auth_url(&HashMap::from([
            (
                "whoami_url".into(),
                format!("http://127.0.0.1:{port}/whoami"),
            ),
            ("base_url".into(), format!("http://127.0.0.1:{port}")),
        ]));
        fixture.insert(session);
        let payload = axum::body::Bytes::from(json!({"state":key,"apiKey":"first-key","userId":"id","userName":"name","keyName":"key"}).to_string());
        let arrival = arrived.notified();
        let first = tokio::spawn(oauth_callback(
            State(fixture.state.clone()),
            Query(HashMap::new()),
            payload.clone(),
        ));
        fixture.tasks.push(first.abort_handle());
        review_bounded(arrival).await;
        let overlap = review_bounded(oauth_callback(
            State(fixture.state.clone()),
            Query(HashMap::new()),
            payload,
        ))
        .await;
        assert_eq!(overlap.status(), StatusCode::BAD_REQUEST);
        release.notify_one();
        assert_eq!(
            review_bounded(first).await.unwrap().status(),
            StatusCode::OK
        );
        let path = fixture.root.join("generic-command-code-fixture-user.json");
        let before = std::fs::read(&path).unwrap();
        let replay = axum::body::Bytes::from(json!({"state":key,"apiKey":"second-key","userId":"id","userName":"name","keyName":"key"}).to_string());
        assert_eq!(
            review_bounded(oauth_callback(
                State(fixture.state.clone()),
                Query(HashMap::new()),
                replay
            ))
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert_eq!(
            SESSIONS.read().unwrap()[&key].status,
            SessionStatus::Completed
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn review_antigravity_custom_chain_requires_daily_before_exchange() {
        let mut fixture = ReviewFixture::new();
        let (_, _, mut session) = create_antigravity_auth_url(&HashMap::from([(
            "token_url".into(),
            "http://127.0.0.1:18899/token".into(),
        )]));
        fixture.insert(session.clone());
        let error = review_bounded(exchange_antigravity_code(
            &fixture.state,
            &mut session,
            "fixture-code",
        ))
        .await
        .unwrap_err();
        assert_eq!(error, "Custom Antigravity endpoints require daily_url");
        assert_eq!(session.status, SessionStatus::Pending);
    }

    #[tokio::test]
    async fn review_failed_exchange_does_not_finish_listener() {
        use tower::ServiceExt;
        let mut fixture = ReviewFixture::new();
        let (listener, port) = allocate_test_listener().await;
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/token",
                    post(|| async {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error":"invalid_grant"})),
                        )
                    }),
                ),
            )
            .await
            .unwrap();
        });
        fixture.tasks.push(task.abort_handle());
        let (_, key, session) = create_codex_auth_url(&HashMap::from([(
            "token_url".into(),
            format!("http://127.0.0.1:{port}/token"),
        )]));
        fixture.insert(session);
        let finished = Arc::new(Notify::new());
        let response = review_bounded(bound_oauth_callback(
            fixture.state.clone(),
            "codex",
            &key,
            finished.clone(),
            HashMap::from([("state".into(), key.clone()), ("code".into(), "bad".into())]),
            axum::body::Bytes::new(),
        ))
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(matches!(
            SESSIONS.read().unwrap()[&key].status,
            SessionStatus::Failed(_)
        ));
        assert!(
            std::future::poll_fn(|cx| {
                let future = finished.notified();
                tokio::pin!(future);
                std::task::Poll::Ready(std::future::Future::poll(future.as_mut(), cx).is_pending())
            })
            .await
        );
        let response = oauth_routes()
            .with_state(fixture.state.clone())
            .oneshot(
                axum::http::Request::get(format!("/get-auth-status?state={key}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["status"], "error");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn review_command_code_commit_requires_current_claim() {
        let mut fixture = ReviewFixture::new();
        let (_, key, session) = create_command_code_auth_url(&HashMap::new());
        fixture.insert(session.clone());
        let path = fixture.root.join("claim.json");
        assert!(write_session_credential(&session, &path, b"pending").is_err());
        let claimed = claim_command_code_session(&key).unwrap();
        assert!(claim_command_code_session(&key).is_err());
        let mut stale = claimed.clone();
        stale.uuid = new_state();
        assert!(write_session_credential(&stale, &path, b"stale").is_err());
        write_session_credential(&claimed, &path, b"accepted").unwrap();
        let mut completed = claimed.clone();
        completed.status = SessionStatus::Completed;
        update_session_in(&mut SESSIONS.write().unwrap(), completed);
        assert!(write_session_credential(&claimed, &path, b"replay").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"accepted");
        SESSIONS.write().unwrap().remove(&key);
        assert!(write_session_credential(&claimed, &path, b"cancelled").is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_session_commit_survives_authoritative_store_reconstruction() {
        use mahoquot_registry::store::{LocalStore, StorageManager};
        let mut fixture = ReviewFixture::new();
        let remote = Arc::new(LocalStore::new(fixture.root.join("remote")).unwrap());
        let storage =
            Arc::new(StorageManager::new(remote.clone(), fixture.root.join("spool")).unwrap());
        fixture.state.settings.set_storage_manager(storage);
        let session = test_session(&new_state(), Instant::now());
        fixture.insert(session.clone());
        let path = fixture.root.join("claude-store.json");
        persist_session_credential(
            &fixture.state,
            &session,
            &path,
            b"{\"access_token\":\"rotated\"}",
        )
        .unwrap();
        let reopened = StorageManager::new(remote, fixture.root.join("reopened")).unwrap();
        reopened.sync_all_to_spool().unwrap();
        assert_eq!(
            std::fs::read(reopened.auth_dir().join("claude-store.json")).unwrap(),
            std::fs::read(&path).unwrap()
        );
        SESSIONS.write().unwrap().remove(&session.state);
        assert!(persist_session_credential(&fixture.state, &session, &path, b"cancelled").is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{\"access_token\":\"rotated\"}"
        );
    }

    #[tokio::test]
    async fn cancel_session_aborts_and_awaits_the_listener() {
        let (listener, _port) = allocate_test_listener().await;
        let app = Router::new().route("/callback", get(|| async { "ok" }));
        let finished = Arc::new(Notify::new());
        let state_key = format!("cancel-{}", new_state());
        let deadline = tokio::time::Instant::now() + OAUTH_SESSION_TTL;
        let handle = spawn_callback_listener(listener, app, finished, deadline);
        // `cancel_session` consumes the handle, so keep its abort handle to
        // observe the task itself: the status and map assertions below would
        // also pass if cancellation aborted without awaiting the listener.
        let abort = handle.abort.clone();
        {
            let mut sessions = SESSIONS.write().unwrap();
            sessions.insert(state_key.clone(), test_session(&state_key, Instant::now()));
            LISTENERS.lock().unwrap().insert(state_key.clone(), handle);
        }

        let mut params = HashMap::new();
        params.insert("state".to_string(), state_key.clone());
        let response = cancel_session(Query(params)).await;

        // No await separates the return above from this check, so a listener
        // that only got aborted would still be running here.
        assert!(
            abort.is_finished(),
            "cancel_session must await the listener task before responding"
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!SESSIONS.read().unwrap().contains_key(&state_key));
        assert!(!LISTENERS.lock().unwrap().contains_key(&state_key));
    }

    #[tokio::test]
    async fn antigravity_login_waits_for_project_before_persist() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = Router::new().route(
            "/daily",
            post({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        let attempt = hits.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            // The live endpoint answers before provisioning settles.
                            Json(json!({"done": false}))
                        } else {
                            Json(json!({"done": true, "response": {"projectId": "late-project"}}))
                        }
                    }
                }
            }),
        );
        let (listener, port) = allocate_test_listener().await;
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}/daily");
        let project = onboard_antigravity_project(&client, &url, "fixture-token")
            .await
            .expect("pending onboarding must be retried, not persisted empty");
        assert_eq!(project, "late-project");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        task.abort();
        let _ = task.await;

        let empty = Router::new().route("/daily", post(|| async { Json(json!({"done": true})) }));
        let (listener, port) = allocate_test_listener().await;
        let task = tokio::spawn(async move { axum::serve(listener, empty).await.unwrap() });
        let url = format!("http://127.0.0.1:{port}/daily");
        let error = onboard_antigravity_project(&client, &url, "fixture-token")
            .await
            .expect_err("a finished onboarding without a project must fail the login");
        assert!(
            error.contains("without a project"),
            "unexpected error: {error}"
        );
        task.abort();
        let _ = task.await;
    }
}
