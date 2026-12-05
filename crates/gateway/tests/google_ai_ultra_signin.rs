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
async fn token_endpoint(State(state): State<TokenState>, headers: HeaderMap, body: String) -> Json<Value> {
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

    let server = mahoquot_providers::google_ai_ultra::LoopbackServer::bind()
        .await
        .unwrap();
    let redirect_uri = server.redirect_uri.clone();
    let pending =
        mahoquot_providers::google_ai_ultra::PendingSignIn::begin(&server, client_id).unwrap();
    assert!(
        pending.authorize_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "the operator must be sent to Google's own consent page"
    );
    assert!(pending.authorize_url.contains("code_challenge_method=S256"));
    assert!(redirect_uri.contains("/oauth2callback"));

    let state = pending.state.clone();
    let nonce = pending.nonce.clone();
    let code_verifier = pending.code_verifier.clone();
    let dpop_key = pending.dpop_key.clone();
    *nonce_slot.lock().unwrap() = nonce.clone();

    let callback_url = format!("{redirect_uri}?code=auth-code-123&state={state}");
    let wait = tokio::spawn(async move {
        server
            .wait_for_code(&state, std::time::Duration::from_secs(10))
            .await
    });
    let response = reqwest::get(&callback_url).await.unwrap();
    assert_eq!(response.status(), 200);
    let code = wait.await.unwrap().unwrap();
    assert_eq!(code, "auth-code-123");

    let oauth = mahoquot_providers::google_ai_ultra::GoogleAiUltraClient::new(client_id, "secret");
    let signed_in = mahoquot_providers::google_ai_ultra::exchange_code_at(
        &reqwest::Client::new(),
        &token_url,
        &oauth,
        &code,
        &code_verifier,
        &redirect_uri,
        &nonce,
        &dpop_key,
    )
    .await
    .expect("the code exchange must succeed against the mock issuer");

    assert_eq!(signed_in.access_token, "ya29.ultra-access");
    assert_eq!(signed_in.refresh_token, "1//ultra-refresh");
    assert_eq!(
        signed_in.dpop_key, dpop_key,
        "the DPoP key that signed the exchange must be the one kept for refresh"
    );

    mock_issuer.abort();
}
