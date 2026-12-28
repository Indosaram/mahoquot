use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::credential_file::write_credential_atomically;
use crate::refresh::Tokens;

/// OAuth `error` codes that prove the grant itself is dead. Anything else in
/// a 400 body (malformed request, unsupported grant type, WAF page) says
/// nothing about the stored credential.
const GRANT_REJECTION_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_token",
    "expired_token",
    "refresh_token_expired",
    "refresh_token_invalidated",
];

/// OAuth `error` codes that indicate a client/endpoint configuration mismatch
/// rather than a dead or revoked user grant (e.g., hitting the wrong IdP token
/// endpoint). Treating these as grant rejections would bench healthy accounts
/// and trigger unnecessary re-authentication loops.
const CLIENT_ERROR_CODES: &[&str] = &["invalid_client", "unauthorized_client"];

fn extract_oauth_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    value
        .get("error")
        .and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("code").and_then(Value::as_str))
        })
        .or_else(|| value.get("error_code").and_then(Value::as_str))
        .map(str::to_string)
}

/// Whether an error body is a definite grant rejection.
///
/// Only structured OAuth errors count. A body that merely contains the word
/// `invalid_grant` inside an HTML error page is not evidence of a dead grant.
pub fn is_grant_rejection_body(body: &str) -> bool {
    extract_oauth_error_code(body).is_some_and(|code| {
        GRANT_REJECTION_CODES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&code))
    })
}

/// Whether an error body indicates an OAuth client configuration error rather
/// than a revoked/expired user grant.
pub fn is_client_error_body(body: &str) -> bool {
    extract_oauth_error_code(body).is_some_and(|code| {
        CLIENT_ERROR_CODES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&code))
    })
}

pub fn format_expired_rfc3339(unix: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix, 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(thiserror::Error)]
pub enum RefreshError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    /// The upstream body is kept for local classification only and never
    /// rendered: an IdP or proxy may echo tokens or a credential-bearing URL.
    #[error("status {code}")]
    Status { code: u16, body: String },
    #[error("parse: {0}")]
    Parse(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl std::fmt::Debug for RefreshError {
    /// Derived Debug would print the retained upstream body, which the same
    /// IdP or proxy can fill with the presented tokens. Keep the enum
    /// inspectable without ever projecting that body.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::Http(error) => f.debug_tuple("Http").field(error).finish(),
            RefreshError::Status { code, body } => f
                .debug_struct("Status")
                .field("code", code)
                .field("body_bytes", &body.len())
                .finish(),
            RefreshError::Parse(message) => f.debug_tuple("Parse").field(message).finish(),
            RefreshError::Io(error) => f.debug_tuple("Io").field(error).finish(),
        }
    }
}

impl RefreshError {
    /// Whether this refresh failure proves the stored grant is dead and must
    /// not be replayed. Stricter than [`RefreshError::is_auth_failure`]: a 403
    /// may be a WAF or proxy rejection for a valid grant, and a 401 with
    /// `invalid_client` / `unauthorized_client` is a client/endpoint mismatch
    /// rather than a revoked user grant.
    pub fn is_grant_rejection(&self) -> bool {
        match self {
            RefreshError::Status { code: 401, body } => !is_client_error_body(body),
            RefreshError::Status { code: 400, body } => is_grant_rejection_body(body),
            _ => false,
        }
    }

    /// Whether this error represents an explicit, permanent authentication rejection by the IdP.
    ///
    /// Only positive evidence counts: 401 (excluding client configuration errors
    /// like `invalid_client`), or a 400 whose OAuth error code is a grant
    /// rejection. A WAF 403, a payment 402, or a non-grant 400 says nothing
    /// about the credential, so those stay retryable. Network errors, timeouts,
    /// 5xx, and I/O errors are likewise transient.
    pub fn is_auth_failure(&self) -> bool {
        match self {
            RefreshError::Status { code: 401, body } if is_client_error_body(body) => false,
            RefreshError::Status { code, body } => {
                is_auth_failure_status(*code, *code == 400 && is_grant_rejection_body(body))
            }
            _ => false,
        }
    }

    /// The IdP's structured OAuth reason (`error`, plus `error_description`)
    /// for a status failure, e.g. `invalid_grant: Refresh token expired`.
    ///
    /// This tells an expired grant from a revoked one, which the bare status
    /// cannot. It is a separate projection rather than part of `Display`
    /// because only these two named fields are read: the rest of the body
    /// (where an IdP or proxy may echo tokens) is never touched, and the
    /// values themselves are sanitized and token-shaped runs masked.
    pub fn oauth_reason(&self) -> Option<String> {
        let RefreshError::Status { body, .. } = self else {
            return None;
        };
        let value = serde_json::from_str::<Value>(body).ok()?;
        let error = value.get("error");
        let code = error
            .and_then(|error| {
                error
                    .as_str()
                    .or_else(|| error.get("code").and_then(Value::as_str))
                    .or_else(|| error.get("type").and_then(Value::as_str))
            })
            .or_else(|| value.get("error_code").and_then(Value::as_str))
            .map(sanitize_reason_text)
            .filter(|code| !code.is_empty());
        let description = value
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| {
                error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
            })
            .map(sanitize_reason_text)
            .filter(|description| !description.is_empty());
        match (code, description) {
            (Some(code), Some(description)) => Some(format!("{code}: {description}")),
            (Some(code), None) => Some(code),
            (None, Some(description)) => Some(description),
            (None, None) => None,
        }
    }
}

/// Keeps an IdP reason string loggable: printable characters only, any
/// token-shaped run (20+ credential characters) masked, and a length cap.
fn sanitize_reason_text(text: &str) -> String {
    const MAX_CHARS: usize = 160;
    const TOKEN_RUN: usize = 20;
    let is_token_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '=' | '+' | '/');
    let printable: Vec<char> = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = String::new();
    let mut i = 0;
    while i < printable.len() {
        if is_token_char(printable[i]) {
            let start = i;
            while i < printable.len() && is_token_char(printable[i]) {
                i += 1;
            }
            if i - start >= TOKEN_RUN {
                out.push_str("[redacted]");
            } else {
                out.extend(&printable[start..i]);
            }
        } else {
            out.push(printable[i]);
            i += 1;
        }
    }
    let trimmed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() > MAX_CHARS {
        let mut capped: String = trimmed.chars().take(MAX_CHARS).collect();
        capped.push('…');
        capped
    } else {
        trimmed
    }
}

pub async fn execute_refresh(
    client: &reqwest::Client,
    url: &str,
    refresh_token: &str,
) -> Result<Tokens, RefreshError> {
    let req_spec = crate::refresh::build_refresh_request(refresh_token);
    execute_refresh_spec(client, url, &req_spec).await
}

/// Cline WorkOS refresh: same transport as `execute_refresh_spec` but the
/// rotated pair arrives nested under `data` (`{data:{accessToken,
/// refreshToken}}`) and there is no `expires_in` — the sibling `expiresAt`
/// RFC3339 field carries expiry. `refresh_url_override` exists only for
/// tests (mock server target); production always passes `None` and hits
/// `CLINE_REFRESH_URL`. Hoists `data` to the top level, maps
/// camelCase, then derives `expires_in` from `expiresAt` so the shared
/// `Tokens` shape and `apply_refresh_to_file` stamping keep working.
const MAX_REFRESH_RESPONSE_BYTES: usize = 1024 * 1024;

async fn read_bounded_text(mut resp: reqwest::Response) -> Result<String, RefreshError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > MAX_REFRESH_RESPONSE_BYTES {
            return Err(RefreshError::Parse(format!(
                "refresh response exceeded {MAX_REFRESH_RESPONSE_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub async fn execute_cline_refresh(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<Tokens, RefreshError> {
    execute_cline_refresh_to(client, refresh_token, None).await
}

pub async fn execute_cline_refresh_to(
    client: &reqwest::Client,
    refresh_token: &str,
    refresh_url_override: Option<&str>,
) -> Result<Tokens, RefreshError> {
    let req_spec = crate::refresh::build_cline_refresh_request(refresh_token);
    let url = refresh_url_override
        .map(str::to_string)
        .unwrap_or(req_spec.url.clone());
    let request = client.post(url).json(
        req_spec
            .json_body
            .as_ref()
            .unwrap_or(&serde_json::Value::Null),
    );
    let resp = request.send().await?;
    let status = resp.status();
    let body = read_bounded_text(resp).await?;
    if !status.is_success() {
        return Err(RefreshError::Status {
            code: status.as_u16(),
            body,
        });
    }
    let mut value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| RefreshError::Parse(e.to_string()))?;
    if let Some(data) = value.get_mut("data") {
        value = data.take();
    }
    let expires_in = value
        .get("expiresAt")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp() - chrono::Utc::now().timestamp())
        .filter(|secs| *secs > 0);
    // Re-attach the `workos:` scheme the server strips: the CLI stores
    // `workos:eyJ...` and sends it back verbatim, and the bare JWT alone
    // is rejected with 401 re-authenticate. Verified live 2026-09-10.
    // NOTE: `parse_refresh_response` maps camelCase (`accessToken`) but
    // the prefix check must run on the camelCase key — snake_case
    // `access_token` does not exist yet at this point.
    if let Some(map) = value.as_object_mut() {
        if let Some(tok) = map.get("accessToken").and_then(|v| v.as_str()) {
            if !tok.starts_with("workos:") {
                map.insert(
                    "accessToken".to_string(),
                    serde_json::Value::String(format!("workos:{tok}")),
                );
            }
        }
        if let Some(secs) = expires_in {
            map.insert(
                "expires_in".to_string(),
                serde_json::Value::Number(secs.into()),
            );
        }
    }
    crate::refresh::parse_refresh_value(value).map_err(RefreshError::Parse)
}

pub async fn execute_refresh_spec(
    client: &reqwest::Client,
    url: &str,
    req_spec: &crate::refresh::RefreshRequest,
) -> Result<Tokens, RefreshError> {
    let request = client.post(url);
    let request = req_spec
        .headers
        .iter()
        .fold(request, |request, (name, value)| {
            request.header(name, value)
        });
    let request = match &req_spec.json_body {
        Some(body) => request.json(body),
        None => request.form(&req_spec.form_fields),
    };
    let resp = request.send().await?;

    let status = resp.status();
    let body = read_bounded_text(resp).await?;

    if !status.is_success() {
        return Err(RefreshError::Status {
            code: status.as_u16(),
            body,
        });
    }

    crate::refresh::parse_refresh_response(&body).map_err(RefreshError::Parse)
}

pub fn apply_refresh_to_file(
    path: &Path,
    tokens: &Tokens,
    now_unix: i64,
) -> Result<(), RefreshError> {
    let content = std::fs::read_to_string(path)?;
    let mut root: Value =
        serde_json::from_str(&content).map_err(|e| RefreshError::Parse(e.to_string()))?;
    apply_refresh_to_value(&mut root, tokens, now_unix)?;
    let serialized =
        serde_json::to_string(&root).map_err(|e| RefreshError::Parse(e.to_string()))?;
    write_credential_atomically(path, serialized.as_bytes()).map_err(RefreshError::Io)
}

pub fn apply_refresh_to_value(
    root: &mut Value,
    tokens: &Tokens,
    now_unix: i64,
) -> Result<(), RefreshError> {
    let obj = root
        .as_object_mut()
        .ok_or_else(|| RefreshError::Parse("root is not a JSON object".to_string()))?;

    let access_token_field = if obj.get("type").and_then(Value::as_str) == Some("generic") {
        "api_key"
    } else {
        "access_token"
    };
    obj.insert(
        access_token_field.to_string(),
        Value::String(tokens.access_token.clone()),
    );

    if let Some(ref rt) = tokens.refresh_token {
        obj.insert("refresh_token".to_string(), Value::String(rt.clone()));
    }

    if let Some(ref idt) = tokens.id_token {
        obj.insert("id_token".to_string(), Value::String(idt.clone()));
    }

    let exp_unix = now_unix + tokens.expires_in.unwrap_or(3600);
    let exp_dt = DateTime::<Utc>::from_timestamp(exp_unix, 0)
        .ok_or_else(|| RefreshError::Parse("invalid timestamp for expired".to_string()))?;
    obj.insert(
        "expired".to_string(),
        Value::String(exp_dt.to_rfc3339_opts(SecondsFormat::Secs, true)),
    );

    let lr_dt = DateTime::<Utc>::from_timestamp(now_unix, 0)
        .ok_or_else(|| RefreshError::Parse("invalid timestamp for last_refresh".to_string()))?;
    let lr_str = lr_dt.to_rfc3339_opts(SecondsFormat::Secs, true);
    obj.insert("last_refresh".to_string(), Value::String(lr_str.clone()));

    // CLIProxyAPI writes `timestamp` as epoch millis for antigravity but as an
    // RFC3339 string for codex; rewriting it with the wrong type makes the
    // credential unloadable on the next start, so mirror whichever is there.
    match obj.get("timestamp") {
        Some(Value::Number(_)) => {
            obj.insert(
                "timestamp".to_string(),
                Value::Number((now_unix * 1000).into()),
            );
        }
        Some(_) => {
            obj.insert("timestamp".to_string(), Value::String(lr_str));
        }
        None => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn execute_refresh_success() {
        let app = Router::new().route(
            "/oauth/token",
            post(|body: String| async move {
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":3600}"#,
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/oauth/token");
        let tokens = execute_refresh(&client, &url, "my-rt").await.unwrap();

        assert_eq!(tokens.access_token, "new-at");
        assert_eq!(tokens.refresh_token.as_deref(), Some("new-rt"));
        assert_eq!(tokens.expires_in, Some(3600));
    }

    #[tokio::test]
    async fn execute_cline_refresh_hoists_nested_data() {
        // Cline nests the rotated pair under `data` and reports expiry as
        // RFC3339 `expiresAt` instead of `expires_in`; the executor must
        // hoist and derive so `apply_refresh_to_file` keeps working.
        let app = Router::new().route(
            "/api/v1/auth/refresh",
            post(|body: String| async move {
                assert!(body.contains("refresh_token"));
                assert!(body.contains("refreshToken"));
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"data":{"accessToken":"new-at","refreshToken":"new-rt","expiresAt":"2030-01-01T00:00:00Z"}}"#,
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Exercise the real executor against the mock: nested `data`,
        // `workos:` re-attach, `expiresAt` derive are all asserted.
        let client = reqwest::Client::new();
        let tokens = crate::refresh_exec::execute_cline_refresh_to(
            &client,
            "old-rt",
            Some(&format!("http://{addr}/api/v1/auth/refresh")),
        )
        .await
        .expect("cline refresh against mock");
        assert_eq!(tokens.access_token, "workos:new-at");
        assert_eq!(tokens.refresh_token.as_deref(), Some("new-rt"));
        assert!(tokens.expires_in.unwrap_or(0) > 0);

        // Builder shape: JSON grant, cline endpoint.
        let spec = crate::refresh::build_cline_refresh_request("old-rt");
        assert_eq!(spec.url, crate::refresh::CLINE_REFRESH_URL);
        let payload = spec.json_body.expect("cline refresh is JSON");
        assert_eq!(
            payload.get("refreshToken").and_then(|v| v.as_str()),
            Some("old-rt")
        );
    }

    #[tokio::test]
    async fn execute_refresh_status_error_429() {
        let app = Router::new().route(
            "/oauth/token",
            post(|| async { (axum::http::StatusCode::TOO_MANY_REQUESTS, "slow down") }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/oauth/token");
        let err = execute_refresh(&client, &url, "my-rt").await.unwrap_err();

        match err {
            RefreshError::Status { code, body } => {
                assert_eq!(code, 429);
                assert_eq!(body, "slow down");
            }
            other => panic!("expected Status error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn claude_refresh_uses_anthropic_json_contract() {
        let app = Router::new().route(
            "/v1/oauth/token",
            post(|headers: axum::http::HeaderMap, body: String| async move {
                assert_eq!(
                    headers.get("content-type").and_then(|v| v.to_str().ok()),
                    Some("application/json")
                );
                let value: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(value["grant_type"], "refresh_token");
                assert_eq!(value["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
                assert_eq!(value["refresh_token"], "claude-rt");
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"access_token":"new-claude","refresh_token":"new-rt","expires_in":3600}"#,
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let spec = crate::refresh::build_claude_refresh_request("claude-rt");
        let tokens = execute_refresh_spec(
            &reqwest::Client::new(),
            &format!("http://{addr}/v1/oauth/token"),
            &spec,
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "new-claude");
    }

    #[tokio::test]
    async fn cursor_refresh_uses_bearer_empty_json_and_camelcase_response() {
        let app = Router::new().route(
            "/auth/exchange_user_api_key",
            post(|headers: axum::http::HeaderMap, body: String| async move {
                assert_eq!(headers["authorization"], "Bearer cursor-rt");
                assert_eq!(body, "{}");
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"accessToken":"cursor-new","refreshToken":"cursor-new-rt"}"#,
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let spec = crate::refresh::build_cursor_refresh_request("cursor-rt");
        let tokens = execute_refresh_spec(
            &reqwest::Client::new(),
            &format!("http://{addr}/auth/exchange_user_api_key"),
            &spec,
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "cursor-new");
        assert_eq!(tokens.refresh_token.as_deref(), Some("cursor-new-rt"));
    }

    #[tokio::test]
    async fn kiro_social_refresh_uses_refresh_token_json() {
        let app = Router::new().route(
            "/refreshToken",
            post(|body: String| async move {
                let value: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(value["refreshToken"], "kiro-rt");
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"accessToken":"kiro-new","refreshToken":"kiro-new-rt","expiresIn":3600}"#,
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let spec = crate::refresh::build_kiro_social_refresh_request("kiro-rt", "us-east-1");
        let tokens = execute_refresh_spec(
            &reqwest::Client::new(),
            &format!("http://{addr}/refreshToken"),
            &spec,
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "kiro-new");
    }

    #[tokio::test]
    async fn execute_refresh_parse_error_malformed_json() {
        let app = Router::new().route(
            "/oauth/token",
            post(|| async { (axum::http::StatusCode::OK, "not-json-content") }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/oauth/token");
        let err = execute_refresh(&client, &url, "my-rt").await.unwrap_err();

        assert!(matches!(err, RefreshError::Parse(_)));
    }

    fn refresh_preserves_numeric_timestamp_type(dir: &std::path::Path) {
        let path = dir.join("antigravity-account.json");
        std::fs::write(
            &path,
            r#"{"access_token":"old","refresh_token":"oldrt","expires_in":3599,
                "timestamp":1787883220105,"email":"a@b.c","disabled":false}"#,
        )
        .unwrap();

        let tokens = Tokens {
            access_token: "new-at".to_string(),
            refresh_token: Some("new-rt".to_string()),
            id_token: None,
            token_type: Some("bearer".to_string()),
            expires_in: Some(3599),
        };
        let now_unix = 1750000000;
        apply_refresh_to_file(&path, &tokens, now_unix).unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            val["timestamp"].is_number(),
            "antigravity timestamp must stay numeric or the credential fails to load: {}",
            val["timestamp"]
        );
        assert_eq!(val["timestamp"], now_unix * 1000);

        let reparsed = apply_refresh_to_file(&path, &tokens, now_unix + 10);
        assert!(
            reparsed.is_ok(),
            "a refreshed file must refresh again cleanly"
        );
    }

    #[test]
    fn apply_refresh_to_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("qprov-apply-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("codex-account.json");

        refresh_preserves_numeric_timestamp_type(&dir);

        let initial_json = r#"{"access_token":"old","refresh_token":"oldrt","expired":"2020-01-01T00:00:00Z","last_refresh":"2019-01-01T00:00:00Z","project_id":"p1","disabled":false,"email":"a@b.c","type":"plus","expires_in":3600}"#;
        std::fs::write(&file_path, initial_json).unwrap();

        let new_tokens = Tokens {
            access_token: "new-at".to_string(),
            refresh_token: Some("new-rt".to_string()),
            id_token: None,
            token_type: Some("bearer".to_string()),
            expires_in: Some(3600),
        };

        let now_unix = 1750000000;
        apply_refresh_to_file(&file_path, &new_tokens, now_unix).unwrap();

        let updated_content = std::fs::read_to_string(&file_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&updated_content).unwrap();

        assert_eq!(val["access_token"], "new-at");
        assert_eq!(val["refresh_token"], "new-rt");
        assert_eq!(val["project_id"], "p1");
        assert_eq!(val["disabled"], false);
        assert_eq!(val["email"], "a@b.c");
        assert_eq!(val["type"], "plus");
        assert_eq!(val["expires_in"], 3600);

        let expired_str = val["expired"].as_str().unwrap();
        let exp_dt = chrono::DateTime::parse_from_rfc3339(expired_str).unwrap();
        assert!(exp_dt.timestamp() > now_unix);
        assert_eq!(exp_dt.timestamp(), now_unix + 3600);

        let last_refresh_str = val["last_refresh"].as_str().unwrap();
        let lr_dt = chrono::DateTime::parse_from_rfc3339(last_refresh_str).unwrap();
        assert_eq!(lr_dt.timestamp(), now_unix);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn apply_refresh_updates_timestamp_only_when_present() {
        let dir = std::env::temp_dir().join(format!("qprov-apply-ts-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Case 1: timestamp key present
        let with_ts_path = dir.join("with-ts.json");
        std::fs::write(
            &with_ts_path,
            r#"{"access_token":"old","timestamp":"2019-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        let tokens = Tokens {
            access_token: "new-at".to_string(),
            refresh_token: None,
            id_token: Some("new-id".to_string()),
            token_type: None,
            expires_in: None,
        };

        let now_unix = 1750000000;
        apply_refresh_to_file(&with_ts_path, &tokens, now_unix).unwrap();

        let content1 = std::fs::read_to_string(&with_ts_path).unwrap();
        let val1: serde_json::Value = serde_json::from_str(&content1).unwrap();
        let expected_now_rfc = DateTime::<Utc>::from_timestamp(now_unix, 0)
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        let expected_exp_rfc = DateTime::<Utc>::from_timestamp(now_unix + 3600, 0)
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Secs, true);

        assert_eq!(val1["access_token"], "new-at");
        assert_eq!(val1["id_token"], "new-id");
        assert_eq!(val1["timestamp"], expected_now_rfc.as_str());
        assert_eq!(val1["last_refresh"], expected_now_rfc.as_str());
        assert_eq!(val1["expired"], expected_exp_rfc.as_str());

        // Case 2: timestamp key absent
        let without_ts_path = dir.join("without-ts.json");
        std::fs::write(&without_ts_path, r#"{"access_token":"old"}"#).unwrap();

        apply_refresh_to_file(&without_ts_path, &tokens, now_unix).unwrap();

        let content2 = std::fs::read_to_string(&without_ts_path).unwrap();
        let val2: serde_json::Value = serde_json::from_str(&content2).unwrap();
        assert_eq!(val2["access_token"], "new-at");
        assert!(val2.get("timestamp").is_none());
        assert_eq!(val2["last_refresh"], expected_now_rfc.as_str());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_status_error_never_renders_the_upstream_body() {
        // An IdP or an intercepting proxy can echo the presented tokens in an
        // error page; the Display projection reaches logs verbatim.
        let error = RefreshError::Status {
            code: 400,
            body: "{\"error\":\"invalid_grant\",\"echo\":\"refresh_token=SECRET-RT\"} SECRET-BODY"
                .to_string(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("status 400"), "{rendered}");
        assert!(!rendered.contains("SECRET"), "body leaked: {rendered}");
        assert!(
            !rendered.contains("invalid_grant"),
            "body leaked: {rendered}"
        );
        assert!(!format!("{error:?}").contains("SECRET"), "debug leaked");
    }

    #[test]
    fn the_oauth_reason_names_why_a_grant_was_refused() {
        let expired = RefreshError::Status {
            code: 400,
            body: r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#
                .to_string(),
        };
        assert_eq!(
            expired.oauth_reason().as_deref(),
            Some("invalid_grant: Refresh token expired")
        );

        let nested = RefreshError::Status {
            code: 400,
            body: r#"{"error":{"type":"invalid_grant","message":"Refresh token revoked"}}"#
                .to_string(),
        };
        assert_eq!(
            nested.oauth_reason().as_deref(),
            Some("invalid_grant: Refresh token revoked")
        );

        let bare = RefreshError::Status {
            code: 400,
            body: r#"{"error":"invalid_grant"}"#.to_string(),
        };
        assert_eq!(bare.oauth_reason().as_deref(), Some("invalid_grant"));
    }

    #[test]
    fn the_oauth_reason_never_carries_the_rest_of_the_body_or_a_token() {
        let echoing = RefreshError::Status {
            code: 400,
            body: concat!(
                r#"{"error":"invalid_grant","#,
                r#""error_description":"token sk-ant-ort01-AAAAAAAAAAAAAAAAAAAAAAAA is expired","#,
                r#""echo":"refresh_token=SECRET-RT"}"#
            )
            .to_string(),
        };
        let reason = echoing.oauth_reason().unwrap();
        assert!(!reason.contains("SECRET"), "{reason}");
        assert!(!reason.contains("AAAAAAAAAAAA"), "{reason}");
        assert!(reason.contains("[redacted]"), "{reason}");

        let html = RefreshError::Status {
            code: 400,
            body: "<html>invalid_grant</html>".to_string(),
        };
        assert_eq!(html.oauth_reason(), None);
        assert_eq!(
            RefreshError::Io(std::io::Error::other("reset")).oauth_reason(),
            None
        );

        let long = RefreshError::Status {
            code: 400,
            body: format!(r#"{{"error_description":"{}"}}"#, "word ".repeat(100)),
        };
        assert!(long.oauth_reason().unwrap().chars().count() <= 161);
    }

    #[test]
    fn client_config_errors_on_401_are_not_grant_rejections() {
        let invalid_client = RefreshError::Status {
            code: 401,
            body: r#"{"error":"invalid_client","error_description":"Invalid client specified."}"#
                .to_string(),
        };
        assert!(!invalid_client.is_grant_rejection());
        assert!(!invalid_client.is_auth_failure());

        let unauthorized_client = RefreshError::Status {
            code: 401,
            body: r#"{"error":"unauthorized_client"}"#.to_string(),
        };
        assert!(!unauthorized_client.is_grant_rejection());
        assert!(!unauthorized_client.is_auth_failure());

        let plain_401 = RefreshError::Status {
            code: 401,
            body: r#"{"error":"invalid_token"}"#.to_string(),
        };
        assert!(plain_401.is_grant_rejection());
        assert!(plain_401.is_auth_failure());

        let empty_401 = RefreshError::Status {
            code: 401,
            body: String::new(),
        };
        assert!(empty_401.is_grant_rejection());
        assert!(empty_401.is_auth_failure());
    }
}

fn is_auth_failure_status(code: u16, grant_rejected: bool) -> bool {
    code == 401 || (code == 400 && grant_rejected)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_refresh_error_is_auth_failure() {
        let code: u16 = kani::any();
        let grant_rejected: bool = kani::any();
        let is_auth = is_auth_failure_status(code, grant_rejected);
        if code == 401 {
            assert!(is_auth);
        } else if code == 400 {
            assert_eq!(is_auth, grant_rejected);
        } else {
            assert!(!is_auth);
        }
    }
}
