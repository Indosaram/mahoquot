//! Sign-in for the Google AI Ultra adapter, end to end over real sockets.
//!
//! The unit tests cover the pieces; this drives the path an operator actually
//! takes: the handler publishes a session and a loopback listener, the browser
//! hits `/oauth2callback`, the code is exchanged against the token endpoint, and
//! a credential file lands in the auth directory that the pool can reload.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

/// Picks a free port from the reserved test range rather than letting the OS
/// choose: the gateway's own rule keeps test traffic off production ports.
fn test_port() -> u16 {
    for port in 18840..18899u16 {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in the reserved test range");
}

fn base64url(bytes: &[u8]) -> String {
    use base64::prelude::*;
    BASE64_URL_SAFE_NO_PAD.encode(bytes)
}

fn urlencoded(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// A structurally valid ID token. The exchange only checks issuer, audience,
/// nonce, and expiry, so the signature is irrelevant here.
fn id_token(client_id: &str, nonce: &str, email: &str) -> String {
    let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": "https://accounts.google.com",
        "aud": client_id,
        "nonce": nonce,
        "email": email,
        "exp": 4_000_000_000i64,
    });
    let payload = base64url(claims.to_string().as_bytes());
    format!("{header}.{payload}.signature")
}

#[derive(Clone)]
struct TokenState {
    client_id: String,
    email: String,
    nonce: Arc<Mutex<String>>,
}

/// Stands in for `oauth2.googleapis.com/token`.
async fn token_endpoint(
    State(state): State<TokenState>,
    headers: HeaderMap,
    body: String,
) -> Json<Value> {
    assert_eq!(
        headers.get("user-agent").and_then(|v| v.to_str().ok()),
        Some(mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_USER_AGENT),
        "the token endpoint must identify the app, not the HTTP client"
    );
    let form: HashMap<String, String> = body
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code"),
        "the sign-in must exchange an authorization code"
    );
    assert!(
        form.get("code_verifier").is_some_and(|v| !v.is_empty()),
        "PKCE verifier must accompany the exchange"
    );
    Json(json!({
        "access_token": "ya29.ultra-access",
        "refresh_token": "1//ultra-refresh",
        "expires_in": 3600,
        "token_type": "Bearer",
        "scope": "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota",
        "id_token": id_token(
            &state.client_id,
            &state.nonce.lock().unwrap(),
            &state.email
        ),
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_callback_code_is_exchanged_and_written_as_a_credential() {
    let client_id = "test-client.apps.googleusercontent.com";
    let email = "operator@example.com";

    let port = test_port();
    let token_state = TokenState {
        client_id: client_id.to_string(),
        email: email.to_string(),
        nonce: Arc::new(Mutex::new(String::new())),
    };
    let nonce_slot = Arc::clone(&token_state.nonce);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let app = Router::new()
        .route("/token", post(token_endpoint))
        .with_state(token_state);
    let mock_issuer = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // The sign-in must be exchangeable against a token endpoint we control; the
    // provider takes the URL as a parameter for exactly this reason.
    let token_url = format!("http://127.0.0.1:{port}/token");

    // Drive the handler the operator's app actually calls, so the session, the
    // listener, and the redirect the browser is handed all come from production
    // code rather than from a hand-built sign-in.
    let root = std::env::temp_dir().join(format!("ultra-signin-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let state = Arc::new(
        mahoquot_gateway::state::AppState::new(&mahoquot_gateway::config::GatewayConfig {
            auth_dir: root.clone(),
            config_path: root.join("config.yaml"),
            auth_refresh_enabled: false,
            ..Default::default()
        })
        .unwrap(),
    );
    use tower::ServiceExt;
    let response = mahoquot_gateway::management::oauth::oauth_routes()
        .with_state(Arc::clone(&state))
        .oneshot(
            axum::http::Request::get(format!(
                "/google-ai-ultra-auth-url?client_id={client_id}&client_secret=secret&token_url={token_url}"
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let state_param = body["state"].as_str().unwrap().to_string();
    let authorize_url = body["url"].as_str().unwrap().to_string();
    assert!(
        authorize_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "the operator must be sent to Google's own consent page"
    );
    assert!(authorize_url.contains("code_challenge_method=S256"));
    let redirect_uri = format!(
        "http://localhost:{}{}",
        51123 + state.oauth_callback_port_offset,
        mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_CALLBACK_PATH
    );
    assert!(
        authorize_url.contains(&urlencoded(&redirect_uri)),
        "the redirect must be the fixed port the app forwards: {authorize_url}"
    );

    // The mock issuer has to echo the nonce the production URL carried, exactly
    // as Google does, or the ID token check rejects the exchange.
    let nonce = authorize_url
        .split("nonce=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("the authorize URL must carry a nonce")
        .to_string();
    *nonce_slot.lock().unwrap() = nonce;

    // The listener the handler just bound answers Google's registered path.
    let callback_url = format!("{redirect_uri}?code=auth-code-123&state={state_param}");
    let response = reqwest::get(&callback_url).await.unwrap();
    assert_eq!(response.status(), 200);

    let saved: Value = {
        let mut found = None;
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = std::fs::read(&path) {
                if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
                    if value["provider"] == "google-ai-ultra" {
                        found = Some(value);
                        break;
                    }
                }
            }
        }
        found.expect("the exchange must write a credential")
    };
    assert_eq!(saved["api_key"], "ya29.ultra-access");
    assert_eq!(saved["refresh_token"], "1//ultra-refresh");
    assert_eq!(saved["provider"], "google-ai-ultra");
    assert!(
        saved["dpop_key"].is_object(),
        "the DPoP key must be kept for refresh"
    );

    mock_issuer.abort();
    let _ = std::fs::remove_dir_all(&root);
}
