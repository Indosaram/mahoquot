mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::prelude::*;
use common::{unique_temp_dir, with_loopback_peer};

fn persist_management_secret(config_path: &std::path::Path, auth_dir: &std::path::Path) {
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(config_path)
    .expect("persist management secret");
}
use mahoquot_gateway::account::ProviderAccount;
use mahoquot_gateway::config::GatewayConfig;
use mahoquot_gateway::routes::create_app;
use mahoquot_gateway::state::AppState;
use mahoquot_providers::antigravity::{
    antigravity_client_id, antigravity_client_secret, AntigravityAccount,
};
use mahoquot_providers::claude::ClaudeAccount;
use mahoquot_providers::cursor::CursorAccount;
use serde_json::{json, Value};
use tower::ServiceExt;

const API_KEY: &str = "test-api-key-42";
const MANAGEMENT_KEY: &str = "test-management-key-42";

struct TestTask(tokio::task::JoinHandle<()>);

impl TestTask {
    fn spawn(future: impl std::future::Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(future))
    }

    async fn close(&mut self) {
        self.0.abort();
        match (&mut self.0).await {
            Err(error) if error.is_cancelled() => {}
            result => result.expect("fixture server failed"),
        }
    }
}

impl Drop for TestTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn test_listener() -> tokio::net::TcpListener {
    for port in 18840..=18899 {
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("test listener: {error}"),
        }
    }
    panic!("no free test port in 18840-18899");
}

async fn isolated_test(name: &str, env: &[(&str, &std::path::Path)]) -> bool {
    if std::env::var("T13_CHILD_TEST").as_deref() == Ok(name) {
        return false;
    }
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env("T13_CHILD_TEST", name)
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    use tokio::io::AsyncReadExt;

    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("isolated fixture launched");
    let mut stdout = child.stdout.take().expect("child stdout pipe");
    let mut stderr = child.stderr.take().expect("child stderr pipe");
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_bytes),
            stderr.read_to_end(&mut stderr_bytes),
        )
    })
    .await;
    let (status, stdout_result, stderr_result) = match result {
        Ok(result) => result,
        Err(_) => {
            let kill_result = child.start_kill();
            let cleanup = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(
                    child.wait(),
                    stdout.read_to_end(&mut stdout_bytes),
                    stderr.read_to_end(&mut stderr_bytes),
                )
            })
            .await;
            panic!(
                "isolated fixture timed out; kill: {kill_result:?}; wait/drain: {cleanup:?}\n{}\n{}",
                String::from_utf8_lossy(&stdout_bytes),
                String::from_utf8_lossy(&stderr_bytes)
            );
        }
    };
    stdout_result.expect("drain child stdout");
    stderr_result.expect("drain child stderr");
    assert!(
        status.expect("wait for isolated fixture").success(),
        "{}\n{}",
        String::from_utf8_lossy(&stdout_bytes),
        String::from_utf8_lossy(&stderr_bytes)
    );
    true
}

// Force listener creation to fail only in an isolated child, without touching
// an ambient callback port. Restore the descriptor limit before assertions.
struct ExhaustedDescriptors(libc::rlimit);

impl ExhaustedDescriptors {
    fn new() -> Self {
        unsafe {
            let mut old: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut old), 0);
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: old.rlim_max,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
            Self(old)
        }
    }
}

impl Drop for ExhaustedDescriptors {
    fn drop(&mut self) {
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.0) }, 0);
    }
}

async fn body_json(response: axum::response::Response) -> Value {
    use http_body_util::BodyExt;
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("json body")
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

#[derive(Clone)]
struct MockAnthropicServerState {
    hit_count: Arc<AtomicUsize>,
    last_body: Arc<tokio::sync::Mutex<Option<Value>>>,
}

#[derive(Clone)]
struct MockCursorServerState {
    poll_count: Arc<AtomicUsize>,
}

fn make_fake_jwt(sub: &str, email: &str) -> String {
    let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = BASE64_URL_SAFE_NO_PAD.encode(format!(
        r#"{{"sub":"{}","email":"{}","exp":1893456000}}"#,
        sub, email
    ));
    format!("{header}.{payload}.fake_sig")
}

fn make_codex_jwt(email: &str, account_id: &str, plan: &str) -> String {
    let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = BASE64_URL_SAFE_NO_PAD.encode(
        json!({
            "email": email,
            "https://api.openai.com/profile": { "email": email },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": plan
            },
            "exp": 1893456000_i64
        })
        .to_string(),
    );
    format!("{header}.{payload}.fake_sig")
}

#[tokio::test]
async fn test_codex_oauth_flow_persists_a_routable_account() {
    let auth_dir = unique_temp_dir("qg-t13-codex");
    let hits = Arc::new(AtomicUsize::new(0));
    let last_body = Arc::new(tokio::sync::Mutex::new(String::new()));
    let token = make_codex_jwt("codex.user@example.com", "acct-codex-123", "plus");
    let mock_app = Router::new().route(
        "/oauth/token",
        post({
            let hits = hits.clone();
            let last_body = last_body.clone();
            move |body: String| {
                let hits = hits.clone();
                let last_body = last_body.clone();
                let token = token.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    *last_body.lock().await = body;
                    axum::Json(json!({
                        "access_token": token,
                        "refresh_token": "codex-refresh-token",
                        "id_token": token,
                        "expires_in": 3600
                    }))
                }
            }
        }),
    );
    let listener = test_listener().await;
    let token_url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
    let mut server_task_0 =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));
    let start = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/codex-auth-url?token_url={}&redirect_uri={}",
                    url_encode(&token_url),
                    url_encode("http://127.0.0.1:18899/auth/callback")
                ))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let started = body_json(start).await;
    let auth_url = started["url"].as_str().unwrap();
    assert!(auth_url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
    assert!(auth_url.contains("code_challenge_method=S256"));
    assert!(auth_url.contains("originator=codex_vscode"));
    let state = started["state"].as_str().unwrap();

    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/oauth-callback?code=codex-test-code&state={state}"
                ))
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let form = last_body.lock().await.clone();
    assert!(form.contains("grant_type=authorization_code"));
    assert!(form.contains("code=codex-test-code"));
    assert!(form.contains("code_verifier="));

    let credential = auth_dir.join("codex-codex.user_example.com-plus.json");
    let account = mahoquot_providers::load_codex_account(&credential).unwrap();
    assert_eq!(account.account_id(), "acct-codex-123");
    assert_eq!(account.email(), "codex.user@example.com");

    let status = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(body_json(status).await["status"], "ok");
    server_task_0.close().await;
    std::fs::remove_dir_all(auth_dir).unwrap();
}

#[tokio::test]
async fn test_anthropic_oauth_flow_end_to_end() {
    let auth_dir = unique_temp_dir("qg-t13-claude");

    // 1. Start mock Anthropic token server
    let server_state = MockAnthropicServerState {
        hit_count: Arc::new(AtomicUsize::new(0)),
        last_body: Arc::new(tokio::sync::Mutex::new(None)),
    };
    let s_clone = server_state.clone();

    let mock_anthropic_app = Router::new()
        .route(
            "/v1/oauth/token",
            post(
                move |State(s): State<MockAnthropicServerState>, body: String| async move {
                    s.hit_count.fetch_add(1, Ordering::SeqCst);
                    let parsed: Value = serde_json::from_str(&body).unwrap();
                    *s.last_body.lock().await = Some(parsed);

                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        json!({
                            "access_token": "mock-claude-access-token-12345",
                            "refresh_token": "mock-claude-refresh-token-67890",
                            "expires_in": 3600,
                            "account": {
                                "uuid": "claude-uuid-9999",
                                "email_address": "claude.test.user@anthropic.example.com"
                            }
                        })
                        .to_string(),
                    )
                },
            ),
        )
        .with_state(s_clone);

    let anthropic_listener = test_listener().await;
    let anthropic_port = anthropic_listener.local_addr().unwrap().port();
    let mut server_task_1 = TestTask::spawn(async move {
        axum::serve(anthropic_listener, mock_anthropic_app)
            .await
            .unwrap();
    });

    let mock_token_url = format!("http://127.0.0.1:{anthropic_port}/v1/oauth/token");

    // A stale credential for the same email is already in the pool, as when an
    // expired login is signed in again.
    std::fs::write(
        auth_dir.join("claude-claude.test.user_anthropic.example.com.json"),
        json!({
            "type": "claude",
            "access_token": "stale-access",
            "refresh_token": "stale-refresh",
            "email": "claude.test.user@anthropic.example.com",
            "expired": "2026-01-01T00:00:00Z",
            "account_id": "claude-uuid-9999"
        })
        .to_string(),
    )
    .unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let stale_id = app_state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.email().as_deref() == Some("claude.test.user@anthropic.example.com"))
        .expect("stale claude credential loaded")
        .id
        .clone();
    assert!(app_state
        .monitor
        .record_error(&stale_id, 401, "refresh failed: status 400"));
    let gateway_app = create_app(app_state.clone());

    let gateway_listener = test_listener().await;
    let gateway_port = gateway_listener.local_addr().unwrap().port();
    let mut server_task_2 = TestTask::spawn(async move {
        axum::serve(
            gateway_listener,
            gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();

    // 3. Initiate Anthropic OAuth session with token_url test override
    let start_url = format!(
        "http://127.0.0.1:{gateway_port}/v0/management/anthropic-auth-url?token_url={}&redirect_uri=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback",
        url_encode(&mock_token_url)
    );
    let start_resp = client
        .get(&start_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    let start_json: Value = start_resp.json().await.unwrap();
    assert_eq!(start_json["status"], "ok");
    assert_eq!(start_json["provider"], "anthropic");

    let auth_url = start_json["url"].as_str().unwrap();
    let state_token = start_json["state"].as_str().unwrap();

    assert!(auth_url.contains("code_challenge="));
    assert!(auth_url.contains("code_challenge_method=S256"));
    assert!(auth_url.contains(&format!("state={state_token}")));
    assert!(auth_url.contains("client_id="));
    assert!(auth_url.contains("user%3Ainference"));

    // 4. Public callback token exchange through the fixture gateway
    let callback_url =
        format!("http://127.0.0.1:{gateway_port}/v0/management/oauth-callback?code=anthropic_code_test_1&state={state_token}");
    let callback_resp = client.get(&callback_url).send().await.unwrap();
    assert_eq!(callback_resp.status(), StatusCode::OK);

    // Verify token exchange request was sent to mock server with verifier
    assert_eq!(server_state.hit_count.load(Ordering::SeqCst), 1);
    let last_body = server_state.last_body.lock().await.clone().unwrap();
    assert_eq!(last_body["grant_type"], "authorization_code");
    assert_eq!(last_body["code"], "anthropic_code_test_1");
    assert!(last_body["code_verifier"].as_str().unwrap().len() >= 40);

    // 5. Verify credential file was written and is compatible with ClaudeAccount loader
    let cred_file = auth_dir.join("claude-claude.test.user_anthropic.example.com.json");
    assert!(
        cred_file.exists(),
        "credential file {cred_file:?} should exist"
    );

    let cred_raw = std::fs::read_to_string(&cred_file).unwrap();
    let parsed_acct: ClaudeAccount = serde_json::from_str(&cred_raw).unwrap();
    assert_eq!(parsed_acct.r#type, "claude");
    assert_eq!(parsed_acct.access_token, "mock-claude-access-token-12345");
    assert_eq!(parsed_acct.refresh_token, "mock-claude-refresh-token-67890");
    assert_eq!(parsed_acct.email, "claude.test.user@anthropic.example.com");
    assert_eq!(parsed_acct.account_id, "claude-uuid-9999");
    assert!(!parsed_acct.expired.is_empty());
    assert!(
        app_state.monitor.last_error(&stale_id).is_none(),
        "a successful sign-in must clear the account's stale auth error"
    );

    // 6. Check auth status endpoint
    let status_url = format!(
        "http://127.0.0.1:{gateway_port}/v0/management/get-auth-status?state={state_token}"
    );
    let status_resp = client
        .get(&status_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: Value = status_resp.json().await.unwrap();
    assert_eq!(status_json["status"], "ok");

    server_task_2.close().await;
    server_task_1.close().await;
    std::fs::remove_dir_all(&auth_dir).ok();
}

#[tokio::test]
async fn test_cursor_oauth_flow_end_to_end() {
    let auth_dir = unique_temp_dir("qg-t13-cursor");

    // 1. Start mock Cursor poll server
    let server_state = MockCursorServerState {
        poll_count: Arc::new(AtomicUsize::new(0)),
    };
    let s_clone = server_state.clone();

    let fake_token = make_fake_jwt("user-cursor-sub-42", "cursor.user@example.com");
    let token_clone = fake_token.clone();

    let mock_cursor_app = Router::new()
        .route(
            "/auth/poll",
            get(move |State(s): State<MockCursorServerState>| {
                let tok = token_clone.clone();
                async move {
                    let count = s.poll_count.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        // First poll: pending (404)
                        return (
                            StatusCode::NOT_FOUND,
                            [("content-type", "application/json")],
                            "{}",
                        )
                            .into_response();
                    }
                    // Second poll: success (200)
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        json!({
                            "accessToken": tok,
                            "refreshToken": tok
                        })
                        .to_string(),
                    )
                        .into_response()
                }
            }),
        )
        .with_state(s_clone);

    let cursor_listener = test_listener().await;
    let cursor_port = cursor_listener.local_addr().unwrap().port();
    let mut server_task_3 = TestTask::spawn(async move {
        axum::serve(cursor_listener, mock_cursor_app).await.unwrap();
    });

    let mock_poll_url = format!("http://127.0.0.1:{cursor_port}/auth/poll");

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let gateway_app = create_app(app_state);

    let gateway_listener = test_listener().await;
    let gateway_port = gateway_listener.local_addr().unwrap().port();
    let mut server_task_4 = TestTask::spawn(async move {
        axum::serve(
            gateway_listener,
            gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();

    // 3. Initiate Cursor OAuth session with poll_url override
    let start_url = format!(
        "http://127.0.0.1:{gateway_port}/v0/management/cursor-auth-url?poll_url={}",
        url_encode(&mock_poll_url)
    );
    let start_resp = client
        .get(&start_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    let start_json: Value = start_resp.json().await.unwrap();
    assert_eq!(start_json["status"], "ok");
    assert_eq!(start_json["provider"], "cursor");

    let auth_url = start_json["url"].as_str().unwrap();
    let state_token = start_json["state"].as_str().unwrap();

    assert!(auth_url.contains("challenge="));
    assert!(auth_url.contains("uuid="));
    assert!(auth_url.contains("redirectTarget=cli"));

    // 4. First poll: gateway polls mock server, gets 404, reports "pending"
    let status_url = format!(
        "http://127.0.0.1:{gateway_port}/v0/management/get-auth-status?state={state_token}"
    );
    let poll1_resp = client
        .get(&status_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(poll1_resp.status(), StatusCode::OK);
    let poll1_json: Value = poll1_resp.json().await.unwrap();
    assert_eq!(poll1_json["status"], "pending");

    // 5. Second poll: gateway polls mock server, gets 200, writes credential, reports "ok"
    let poll2_resp = client
        .get(&status_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(poll2_resp.status(), StatusCode::OK);
    let poll2_json: Value = poll2_resp.json().await.unwrap();
    assert_eq!(poll2_json["status"], "ok");
    assert_eq!(poll2_json["provider"], "cursor");

    // 6. Verify credential file was written and matches CursorAccount loader
    let cred_file = auth_dir.join("cursor-cursor.user_example.com.json");
    assert!(
        cred_file.exists(),
        "credential file {cred_file:?} should exist"
    );

    let cred_raw = std::fs::read_to_string(&cred_file).unwrap();
    let parsed_acct: CursorAccount = serde_json::from_str(&cred_raw).unwrap();
    assert_eq!(parsed_acct.r#type, "cursor");
    assert_eq!(parsed_acct.access_token, fake_token);
    assert_eq!(parsed_acct.email, "cursor.user@example.com");
    assert_eq!(parsed_acct.account_id, "user-cursor-sub-42");
    assert!(!parsed_acct.expired.is_empty());

    server_task_4.close().await;
    server_task_3.close().await;
    std::fs::remove_dir_all(&auth_dir).ok();
}

#[tokio::test]
async fn test_oauth_session_cancellation() {
    let auth_dir = unique_temp_dir("qg-t13-cancel");

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let gateway_app = create_app(app_state);

    let gateway_listener = test_listener().await;
    let gateway_port = gateway_listener.local_addr().unwrap().port();
    let mut server_task_5 = TestTask::spawn(async move {
        axum::serve(
            gateway_listener,
            gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();

    let start_url = format!(
        "http://127.0.0.1:{gateway_port}/v0/management/anthropic-auth-url?redirect_uri=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback"
    );
    let start_resp = client
        .get(&start_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    let start_json: Value = start_resp.json().await.unwrap();
    let state_token = start_json["state"].as_str().unwrap();

    // Cancel session
    let cancel_url =
        format!("http://127.0.0.1:{gateway_port}/v0/management/oauth-session?state={state_token}");
    let cancel_resp = client
        .delete(&cancel_url)
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancel_json: Value = cancel_resp.json().await.unwrap();
    assert_eq!(cancel_json["status"], "ok");

    server_task_5.close().await;
    std::fs::remove_dir_all(&auth_dir).ok();
}

#[derive(Clone)]
struct DeviceOAuthMock {
    starts: Arc<std::sync::Mutex<Vec<String>>>,
    polls: Arc<std::sync::Mutex<Vec<String>>>,
    // The Copilot exchange advertises the catalogue host the flow will call
    // next, so it has to name this mock rather than a real endpoint.
    base: Arc<std::sync::OnceLock<String>>,
}

async fn start_device_mock() -> (String, DeviceOAuthMock, TestTask) {
    let state = DeviceOAuthMock {
        starts: Arc::new(std::sync::Mutex::new(Vec::new())),
        polls: Arc::new(std::sync::Mutex::new(Vec::new())),
        base: Arc::new(std::sync::OnceLock::new()),
    };
    let app = axum::Router::new()
        .route(
            "/device/start",
            axum::routing::post(
                |axum::extract::State(state): axum::extract::State<DeviceOAuthMock>, body: String| async move {
                    state.starts.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "device_code": "device-1",
                        "user_code": "ABCD-EFGH",
                        "verification_uri": "https://example.test/device",
                        "verification_uri_complete": "https://example.test/device?user_code=ABCD-EFGH",
                        "expires_in": 900,
                        "interval": 0
                    }))
                },
            ),
        )
        .route(
            "/device/poll",
            axum::routing::post(
                |axum::extract::State(state): axum::extract::State<DeviceOAuthMock>, body: String| async move {
                    state.polls.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "access_token": "device-access",
                        "refresh_token": "device-refresh",
                        "expires_in": 3600,
                        "email": "device@example.test"
                    }))
                },
            ),
        )
        .route(
            "/copilot/exchange",
            axum::routing::get(
                |axum::extract::State(state): axum::extract::State<DeviceOAuthMock>,
                 headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers.get("authorization").unwrap(), "token device-access");
                    let api = format!("{}/catalog", state.base.get().expect("mock base"));
                    axum::Json(serde_json::json!({
                        "token":"copilot-api-token",
                        "endpoints":{"api": api}
                    }))
                },
            ),
        )
        // Onboarding reads the account's catalogue from the provider it just
        // authenticated against. QA must answer that itself: reaching the real
        // provider with a fake token fails the flow on a 401 and sends test
        // traffic upstream.
        .route(
            "/catalog/models",
            axum::routing::get(|| async move {
                axum::Json(serde_json::json!({
                    "data": [{ "id": "mock-model-1" }, { "id": "mock-model-2" }]
                }))
            }),
        )
        .with_state(state.clone());
    let listener = test_listener().await;
    let base = format!("http://{}", listener.local_addr().unwrap());
    state.base.set(base.clone()).expect("mock base set once");
    let task = TestTask::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state, task)
}

#[tokio::test]
async fn device_oauth_starts_polls_and_writes_generic_provider_credentials() {
    let (mock_base, mock, mut mock_task) = start_device_mock().await;
    let auth_dir = unique_temp_dir("qg-t13-device-oauth");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    for provider in ["kimi", "qwen", "nous", "github-copilot"] {
        // exchange_url doubles as the catalogue base for device flows, so point
        // every provider at the mock catalogue rather than its live API.
        let exchange = if provider == "github-copilot" {
            format!("&exchange_url={}%2Fcopilot%2Fexchange", mock_base)
        } else {
            format!("&exchange_url={}%2Fcatalog", mock_base)
        };
        let start = app
            .clone()
            .oneshot(
                with_loopback_peer(Request::builder()
                    .uri(format!(
                        "/v0/management/{provider}-auth-url?device_url={}%2Fdevice%2Fstart&token_url={}%2Fdevice%2Fpoll&interval=0{exchange}",
                        mock_base, mock_base
                    ))
                    .header("X-Management-Key", MANAGEMENT_KEY)
                    .body(Body::empty())
                    .unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let start_json = body_json(start).await;
        assert_eq!(start_json["flow"], "device");
        assert_eq!(start_json["user_code"], "ABCD-EFGH");
        let state = start_json["state"].as_str().unwrap();
        let poll = app
            .clone()
            .oneshot(with_loopback_peer(
                Request::builder()
                    .uri(format!("/v0/management/get-auth-status?state={state}"))
                    .header("X-Management-Key", MANAGEMENT_KEY)
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        let status = poll.status();
        let poll_json = body_json(poll).await;
        assert_eq!(status, StatusCode::OK, "poll response: {poll_json}");
        assert_eq!(poll_json["status"], "ok");
    }
    let files = std::fs::read_dir(&auth_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("generic-"))
        .count();
    assert_eq!(files, 4);
    let starts = mock.starts.lock().unwrap().join("\n");
    assert!(starts.contains("client_id="));
    assert!(starts.contains("scope=inference%3Ainvoke"));
    let polls = mock.polls.lock().unwrap().join("\n");
    assert!(polls.contains("device_code=device-1"));
    assert!(
        polls.contains("deviceCode=device-1"),
        "Qwen must use camelCase: {polls}"
    );
    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn xai_pkce_callback_writes_a_live_generic_account() {
    let token_app = axum::Router::new()
        .route(
            "/oauth/token",
            axum::routing::post(|body: String| async move {
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("code_verifier="));
                axum::Json(json!({
                    "access_token":"xai-access", "refresh_token":"xai-refresh", "email":"grok@example.test"
                }))
            }),
        )
        // The callback reads the account's catalogue before writing the
        // credential; serve it here so the flow never calls api.x.ai.
        .route(
            "/v1/models",
            axum::routing::get(|| async move {
                axum::Json(json!({ "data": [{ "id": "grok-4.6" }] }))
            }),
        );
    let listener = test_listener().await;
    let mock_base = format!("http://{}", listener.local_addr().unwrap());
    let token_url = format!("{mock_base}/oauth/token");
    let catalog_base = format!("{mock_base}/v1");
    let mut token_task =
        TestTask::spawn(async move { axum::serve(listener, token_app).await.unwrap() });
    let auth_dir = unique_temp_dir("qg-t13-xai");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));
    let start = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/xai-auth-url?auth_url=https%3A%2F%2Fauth.example.test%2Fauthorize&token_url={}&base_url={}", url_encode(&token_url), url_encode(&catalog_base)))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    assert!(start_json["url"]
        .as_str()
        .unwrap()
        .contains("code_challenge="));
    let state = start_json["state"].as_str().unwrap();
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/oauth-callback?code=xai-code&state={state}"
                ))
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);
    let status = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(body_json(status).await["status"], "ok");
    assert!(auth_dir.join("generic-xai-grok_example.test.json").exists());
    token_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[derive(Clone)]
struct MockAntigravityServerState {
    token_hits: Arc<AtomicUsize>,
    userinfo_hits: Arc<AtomicUsize>,
    load_hits: Arc<AtomicUsize>,
    daily_hits: Arc<AtomicUsize>,
    last_token_body: Arc<tokio::sync::Mutex<Option<String>>>,
    token_response_status: StatusCode,
    token_response_body: Value,
}

#[tokio::test]
async fn test_antigravity_oauth_flow_end_to_end() {
    antigravity_oauth_flow(None, false, false).await;
}

#[tokio::test]
async fn antigravity_reauthentication_updates_original_credential() {
    antigravity_oauth_flow(Some(true), false, false).await;
}

#[tokio::test]
async fn antigravity_login_reuses_matching_email_credential() {
    antigravity_oauth_flow(Some(false), false, false).await;
}

#[tokio::test]
async fn antigravity_reauthentication_rejects_a_different_google_account() {
    antigravity_oauth_flow(Some(true), true, false).await;
}

#[tokio::test]
async fn antigravity_eligibility_denial_preserves_existing_credentials() {
    antigravity_oauth_flow(Some(true), false, true).await;
}

async fn antigravity_oauth_flow(
    reauth: Option<bool>,
    different_account: bool,
    eligibility_denied: bool,
) {
    let auth_dir = unique_temp_dir("qg-t13-antigravity");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let original_name = "antigravity-original-import.json";
    if reauth.is_some() {
        std::fs::write(auth_dir.join(original_name), json!({
            "type": "antigravity", "email": if different_account { "other@studio.dev" } else { "antigravity.user@studio.dev" },
            "identity_slug": "original-import", "access_token": "old-access",
            "refresh_token": "old-refresh", "project_id": "old-project",
            "expired": "2099-01-01T00:00:00Z", "label": "Preserved label"
        }).to_string()).unwrap();
    }

    let server_state = MockAntigravityServerState {
        token_hits: Arc::new(AtomicUsize::new(0)),
        userinfo_hits: Arc::new(AtomicUsize::new(0)),
        load_hits: Arc::new(AtomicUsize::new(0)),
        daily_hits: Arc::new(AtomicUsize::new(0)),
        last_token_body: Arc::new(tokio::sync::Mutex::new(None)),
        token_response_status: StatusCode::OK,
        token_response_body: json!({
            "access_token": "mock-ag-access-token-99",
            "refresh_token": "mock-ag-refresh-token-88",
            "expires_in": 3600
        }),
    };
    let s_clone = server_state.clone();

    let mock_app = Router::new()
        .route(
            "/token",
            post(
                move |State(s): State<MockAntigravityServerState>, body: String| async move {
                    s.token_hits.fetch_add(1, Ordering::SeqCst);
                    *s.last_token_body.lock().await = Some(body);
                    (s.token_response_status, Json(s.token_response_body))
                },
            ),
        )
        .route(
            "/userinfo",
            get(
                move |State(s): State<MockAntigravityServerState>,
                      headers: axum::http::HeaderMap| async move {
                    s.userinfo_hits.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer mock-ag-access-token-99")
                    );
                    Json(json!({
                        "email": "antigravity.user@studio.dev",
                        "id": "ag-user-123"
                    }))
                },
            ),
        )
        .route(
            "/v1internal:loadCodeAssist",
            post(
                move |State(s): State<MockAntigravityServerState>,
                      headers: axum::http::HeaderMap,
                      body: String| async move {
                    s.load_hits.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer mock-ag-access-token-99")
                    );
                    assert_eq!(
                        headers.get("user-agent").and_then(|v| v.to_str().ok()),
                        Some(mahoquot_providers::ANTIGRAVITY_USER_AGENT)
                    );
                    let body_json: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(body_json["metadata"]["ideType"], "ANTIGRAVITY");
                    if eligibility_denied {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error": {
                                "code": 403, "message": "Verify your account to continue.",
                                "details": [{"reason": "VALIDATION_REQUIRED"}]
                            }})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "cloudaicompanionProject": "mock-cca-project-456"
                        })),
                    )
                },
            ),
        )
        .route(
            "/daily",
            post(|State(s): State<MockAntigravityServerState>| async move {
                s.daily_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({"cloudaicompanionProject": "mock-daily-project"}))
            }),
        )
        .with_state(s_clone);

    let listener = test_listener().await;
    let port = listener.local_addr().unwrap().port();
    let mut mock_task =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let token_url = format!("http://127.0.0.1:{port}/token");
    let userinfo_url = format!("http://127.0.0.1:{port}/userinfo");
    let load_url = format!("http://127.0.0.1:{port}/v1internal:loadCodeAssist");
    let auth_endpoint = "https://accounts.google.com/o/oauth2/v2/auth";

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(app_state.clone());

    // 1. Request antigravity auth URL
    let mut start_uri = format!(
        "/v0/management/antigravity-auth-url?auth_url={}&token_url={}&userinfo_url={}&load_url={}&daily_url={}&redirect_uri={}",
        url_encode(auth_endpoint),
        url_encode(&token_url),
        url_encode(&userinfo_url),
        url_encode(&load_url),
        url_encode(&format!("http://127.0.0.1:{port}/daily")),
        url_encode("http://127.0.0.1:18899/oauth-callback")
    );
    if reauth == Some(true) {
        start_uri.push_str(&format!("&credential_name={original_name}"));
    }
    if reauth.is_some() {
        let member = app_state.pool.load().members[0].clone();
        app_state.force_health(&member.id, mahoquot_types::Health::AuthFailed);
        app_state
            .monitor
            .record_error(&member.id, 403, "VALIDATION_REQUIRED");
    }
    let start = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(start_uri)
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    assert_eq!(start_json["status"], "ok");
    assert_eq!(start_json["provider"], "antigravity");

    let auth_url = start_json["url"].as_str().unwrap();
    let state = start_json["state"].as_str().unwrap();

    // Assert auth URL query params
    assert!(auth_url.contains(&format!(
        "client_id={}",
        url_encode(antigravity_client_id())
    )));
    assert!(auth_url.contains("redirect_uri="));
    assert!(auth_url.contains("scope="));
    assert!(auth_url.contains("code_challenge="));
    assert!(auth_url.contains("code_challenge_method=S256"));
    assert!(auth_url.contains("access_type=offline"));
    assert!(auth_url.contains("prompt=consent"));
    assert!(auth_url.contains(&format!("state={state}")));

    // 2. Invoke public callback
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/oauth-callback?code=antigravity-code-777&state={state}"
                ))
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);
    assert_eq!(server_state.token_hits.load(Ordering::SeqCst), 1);
    assert_eq!(server_state.userinfo_hits.load(Ordering::SeqCst), 1);
    assert_eq!(server_state.load_hits.load(Ordering::SeqCst), 1);
    assert_eq!(server_state.daily_hits.load(Ordering::SeqCst), 0);

    if different_account || eligibility_denied {
        let status = app
            .oneshot(with_loopback_peer(
                Request::builder()
                    .uri(format!("/v0/management/get-auth-status?state={state}"))
                    .header("X-Management-Key", MANAGEMENT_KEY)
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(body_json(status).await["status"], "error");
        let saved: Value =
            serde_json::from_slice(&std::fs::read(auth_dir.join(original_name)).unwrap()).unwrap();
        assert_eq!(saved["access_token"], "old-access");
        assert_eq!(app_state.pool.load().members.len(), 1);
        assert!(!auth_dir
            .join("antigravity-antigravity.user_studio.dev.json")
            .exists());
        mock_task.close().await;
        std::fs::remove_dir_all(auth_dir).unwrap();
        return;
    }

    // 3. Assert token exchange fields
    assert_eq!(server_state.token_hits.load(Ordering::SeqCst), 1);
    assert_eq!(server_state.userinfo_hits.load(Ordering::SeqCst), 1);
    assert_eq!(server_state.load_hits.load(Ordering::SeqCst), 1);

    let raw_token_body = server_state.last_token_body.lock().await.clone().unwrap();
    assert!(raw_token_body.contains("grant_type=authorization_code"));
    assert!(raw_token_body.contains(&format!(
        "client_id={}",
        url_encode(antigravity_client_id())
    )));
    assert!(raw_token_body.contains(&format!(
        "client_secret={}",
        url_encode(antigravity_client_secret())
    )));
    assert!(raw_token_body.contains("code=antigravity-code-777"));
    assert!(raw_token_body.contains("redirect_uri="));
    assert!(raw_token_body.contains("code_verifier="));

    // 4. Assert antigravity-<email>.json credential file exists and has correct fields
    let cred_file = auth_dir.join(if reauth.is_some() {
        original_name
    } else {
        "antigravity-antigravity.user_studio.dev.json"
    });
    assert!(
        cred_file.exists(),
        "antigravity credential file must exist: {cred_file:?}"
    );

    let cred_raw = std::fs::read_to_string(&cred_file).unwrap();
    let account: AntigravityAccount = serde_json::from_str(&cred_raw).unwrap();
    assert_eq!(account.r#type, "antigravity");
    assert_eq!(account.access_token, "mock-ag-access-token-99");
    assert_eq!(account.refresh_token, "mock-ag-refresh-token-88");
    assert_eq!(account.project_id, "mock-cca-project-456");
    assert_eq!(account.email, "antigravity.user@studio.dev");
    assert!(!account.expired.is_empty());
    assert_eq!(account.expires_in, 3600);
    assert!(account.timestamp > 0);
    assert!(!account.disabled);
    if reauth.is_some() {
        let saved: Value = serde_json::from_str(&cred_raw).unwrap();
        assert_eq!(saved["identity_slug"], "original-import");
        assert_eq!(saved["label"], "Preserved label");
        assert!(!auth_dir
            .join("antigravity-antigravity.user_studio.dev.json")
            .exists());
        assert_eq!(app_state.pool.load().members.len(), 1);
        assert!(app_state
            .monitor
            .last_error(&app_state.pool.load().members[0].id)
            .is_none());
    }

    // 5. Assert it joins the runtime pool
    let pool_members = app_state.pool.load().members.clone();
    let found = pool_members.iter().find(|m| {
        let guard = m.inner.read().unwrap();
        match &*guard {
            ProviderAccount::Antigravity(acct) => {
                acct.email == "antigravity.user@studio.dev"
                    && acct.project_id == "mock-cca-project-456"
                    && acct.access_token == "mock-ag-access-token-99"
            }
            ProviderAccount::Codex(_)
            | ProviderAccount::Claude(_)
            | ProviderAccount::Cursor(_)
            | ProviderAccount::Kiro(_)
            | ProviderAccount::Zcode(_)
            | ProviderAccount::Vertex(_)
            | ProviderAccount::Devin(_)
            | ProviderAccount::OpenCode(_)
            | ProviderAccount::Generic(_) => false,
        }
    });
    assert!(
        found.is_some(),
        "antigravity account must join runtime pool"
    );

    // 6. Assert get-auth-status returns ok
    let status_resp = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = body_json(status_resp).await;
    assert_eq!(status_json["status"], "ok");
    assert_eq!(status_json["provider"], "antigravity");

    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_antigravity_oauth_malformed_token_response_fails_cleanly() {
    let auth_dir = unique_temp_dir("qg-t13-ag-malformed");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let token_hits = Arc::new(AtomicUsize::new(0));
    let downstream_hits = Arc::new(AtomicUsize::new(0));
    let hits = token_hits.clone();
    let downstream = downstream_hits.clone();
    let mock_app = Router::new()
        .route(
            "/token",
            post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::INTERNAL_SERVER_ERROR, "token error")
                }
            }),
        )
        .fallback(move || {
            let hits = downstream.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        });
    let listener = test_listener().await;
    let port = listener.local_addr().unwrap().port();
    let mut mock_task =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let token_url = format!("http://127.0.0.1:{port}/token");

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    let start = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/antigravity-auth-url?token_url={}&userinfo_url={}&load_url={}&daily_url={}&redirect_uri={}",
                    url_encode(&token_url),
                    url_encode(&format!("http://127.0.0.1:{port}/userinfo")),
                    url_encode(&format!("http://127.0.0.1:{port}/load")),
                    url_encode(&format!("http://127.0.0.1:{port}/daily")),
                    url_encode("http://127.0.0.1:18899/oauth-callback")
                ))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    let state = start_json["state"].as_str().unwrap();

    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!(
                    "/v0/management/oauth-callback?code=bad-code&state={state}"
                ))
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);

    let status = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::BAD_REQUEST);
    let status_json = body_json(status).await;
    assert_eq!(status_json["status"], "error");

    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
    assert_eq!(downstream_hits.load(Ordering::SeqCst), 0);
    assert!(status_json["error"].is_string());
    assert_eq!(
        std::fs::read_dir(&auth_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .count(),
        0
    );
    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_antigravity_oauth_reports_unavailable_default_callback_port() {
    if isolated_test(
        "test_antigravity_oauth_reports_unavailable_default_callback_port",
        &[],
    )
    .await
    {
        return;
    }
    let auth_dir = unique_temp_dir("qg-t13-ag-port-conflict");
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));
    let exhausted = ExhaustedDescriptors::new();
    let response = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri("/v0/management/antigravity-auth-url")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();

    drop(exhausted);
    assert_eq!(response.status(), StatusCode::CONFLICT);
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_antigravity_oauth_callback_state_edge() {
    let auth_dir = unique_temp_dir("qg-t13-ag-state-edge");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    // Callback with unknown state
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri("/v0/management/oauth-callback?code=any-code&state=nonexistent-state-123")
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);

    // No files written
    let files = std::fs::read_dir(&auth_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .count();
    assert_eq!(files, 0);

    // Status check on unknown state returns stats (default) or pending/error
    let status = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri("/v0/management/get-auth-status?state=nonexistent-state-123")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let status_json = body_json(status).await;
    assert!(status_json.get("accounts").is_some());

    std::fs::remove_dir_all(auth_dir).ok();
}

#[derive(Clone)]
struct MockCommandCodeWhoamiState {
    hit_count: Arc<AtomicUsize>,
    last_auth_header: Arc<tokio::sync::Mutex<Option<String>>>,
    status_code: StatusCode,
    user_id: String,
    user_name: String,
}

#[tokio::test]
async fn test_command_code_oauth_flow_end_to_end() {
    // Given: a mock /alpha/whoami endpoint and an isolated gateway instance
    let auth_dir = unique_temp_dir("qg-t13-cc-e2e");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let server_state = MockCommandCodeWhoamiState {
        hit_count: Arc::new(AtomicUsize::new(0)),
        last_auth_header: Arc::new(tokio::sync::Mutex::new(None)),
        status_code: StatusCode::OK,
        user_id: "cc-user-123".to_string(),
        user_name: "command-user".to_string(),
    };
    let s_clone = server_state.clone();

    let mock_app = Router::new()
        .route(
            "/alpha/whoami",
            get(
                move |State(s): State<MockCommandCodeWhoamiState>,
                      headers: axum::http::HeaderMap| async move {
                    s.hit_count.fetch_add(1, Ordering::SeqCst);
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *s.last_auth_header.lock().await = auth;
                    (
                        s.status_code,
                        Json(json!({
                            "user": {
                                "id": s.user_id,
                                "userName": s.user_name,
                            }
                        })),
                    )
                },
            ),
        )
        // Onboarding fetches the account's catalogue before writing the
        // credential, so the mock owns that endpoint too.
        .route(
            "/provider/v1/models",
            get(
                || async move { Json(json!({ "data": [{ "id": "deepseek/deepseek-v4-flash" }] })) },
            ),
        )
        .with_state(s_clone);

    let listener = test_listener().await;
    let port = listener.local_addr().unwrap().port();
    let mut mock_task =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let whoami_url = format!("http://127.0.0.1:{port}/alpha/whoami");
    let callback_url = "http://127.0.0.1:18899/callback";

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(app_state.clone());

    // When: GET /v0/management/command-code-auth-url is requested
    let start_uri = format!(
        "/v0/management/command-code-auth-url?whoami_url={}&callback={}&base_url={}",
        url_encode(&whoami_url),
        url_encode(callback_url),
        url_encode(&format!("http://127.0.0.1:{port}/provider/v1"))
    );
    let start = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(start_uri)
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();

    // Then: returns studio URL with callback and random state
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    assert_eq!(start_json["status"], "ok");
    assert_eq!(start_json["provider"], "command-code");

    let auth_url = start_json["url"].as_str().unwrap();
    let state = start_json["state"].as_str().unwrap();
    assert!(!state.is_empty());
    assert!(auth_url.contains("https://commandcode.ai/studio/auth/cli"));
    assert!(auth_url.contains(&format!("callback={}", url_encode(callback_url))));
    assert!(auth_url.contains(&format!("state={}", url_encode(state))));

    // When: callback ingestion arrives with matching state and required fields
    let callback_payload = json!({
        "apiKey": "cc-test-api-key-456",
        "state": state,
        "userId": "cc-user-123",
        "userName": "command-user",
        "keyName": "dev-box"
    });
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("POST")
                .uri("/v0/management/oauth-callback")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(callback_payload.to_string()))
                .unwrap(),
        ))
        .await
        .unwrap();

    // Then: whoami is validated, generic credential is written, and pool is rescanned
    assert_eq!(callback.status(), StatusCode::OK);
    assert_eq!(server_state.hit_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        server_state.last_auth_header.lock().await.as_deref(),
        Some("Bearer cc-test-api-key-456")
    );

    let cred_file = auth_dir.join("generic-command-code-command-user.json");
    assert!(
        cred_file.exists(),
        "credential file must exist: {cred_file:?}"
    );
    let cred_raw = std::fs::read_to_string(&cred_file).unwrap();
    let cred_json: Value = serde_json::from_str(&cred_raw).unwrap();
    assert_eq!(cred_json["type"], "generic");
    assert_eq!(cred_json["provider"], "command-code");
    assert_eq!(cred_json["api_key"], "cc-test-api-key-456");
    assert_eq!(cred_json["label"], "command-user");
    assert_eq!(
        cred_json["base_url"],
        format!("http://127.0.0.1:{port}/provider/v1")
    );
    assert_eq!(cred_json["models"], json!(["deepseek/deepseek-v4-flash"]));
    assert_eq!(cred_json["disabled"], false);

    // Then: credential is in runtime pool
    let pool_members = app_state.pool.load().members.clone();
    let found = pool_members.iter().find(|m| {
        let guard = m.inner.read().unwrap();
        match &*guard {
            ProviderAccount::Generic(acct) => {
                acct.provider == "command-code"
                    && acct.api_key == "cc-test-api-key-456"
                    && acct.label == "command-user"
            }
            _ => false,
        }
    });
    assert!(
        found.is_some(),
        "command-code generic credential must join pool"
    );

    // Then: get-auth-status returns ok
    let status_resp = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = body_json(status_resp).await;
    assert_eq!(status_json["status"], "ok");
    assert_eq!(status_json["provider"], "command-code");

    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_command_code_oauth_mismatched_state_fails_without_persistence() {
    // Given: a gateway with a registered command-code session
    let auth_dir = unique_temp_dir("qg-t13-cc-mismatch");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(app_state);

    let start = app
        .clone()
        .oneshot(
            with_loopback_peer(Request::builder()
                .uri("/v0/management/command-code-auth-url?callback=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    let real_state = start_json["state"].as_str().unwrap();

    // When: callback is submitted with a mismatched state
    let callback_payload = json!({
        "apiKey": "cc-test-api-key-456",
        "state": "mismatched-state-999",
        "userId": "cc-user-123",
        "userName": "command-user",
        "keyName": "dev-box"
    });
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("POST")
                .uri("/v0/management/oauth-callback")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(callback_payload.to_string()))
                .unwrap(),
        ))
        .await
        .unwrap();

    // Then: callback fails and no credentials are written
    assert_ne!(callback.status(), StatusCode::OK);
    let files = std::fs::read_dir(&auth_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "config.yaml"
        })
        .count();
    assert_eq!(
        files, 0,
        "no credential file may be persisted on mismatched state"
    );

    // Real session remains pending
    let status_resp = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={real_state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = body_json(status_resp).await;
    assert_eq!(status_json["status"], "pending");

    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_command_code_oauth_malformed_callback_fails_without_persistence() {
    // Given: a gateway with a registered command-code session
    let auth_dir = unique_temp_dir("qg-t13-cc-malformed");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    let start = app
        .clone()
        .oneshot(
            with_loopback_peer(Request::builder()
                .uri("/v0/management/command-code-auth-url?callback=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    let state = start_json["state"].as_str().unwrap();

    // When: callback is missing required fields (apiKey is empty / missing userId)
    for bad_payload in [
        json!({ "state": state, "userId": "u1", "userName": "alice", "keyName": "k1" }),
        json!({ "apiKey": "", "state": state, "userId": "u1", "userName": "alice", "keyName": "k1" }),
        json!({ "apiKey": "k", "state": state, "userId": "", "userName": "alice", "keyName": "k1" }),
        json!("not an object"),
    ] {
        let callback = app
            .clone()
            .oneshot(with_loopback_peer(
                Request::builder()
                    .method("POST")
                    .uri("/v0/management/oauth-callback")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_payload.to_string()))
                    .unwrap(),
            ))
            .await
            .unwrap();

        // Then: callback is rejected
        assert_ne!(callback.status(), StatusCode::OK);
    }

    let files = std::fs::read_dir(&auth_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "config.yaml"
        })
        .count();
    assert_eq!(files, 0, "no credentials written on malformed callback");

    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_command_code_oauth_whoami_failure_fails_without_persistence() {
    // Given: a mock whoami endpoint returning 401 Unauthorized
    let auth_dir = unique_temp_dir("qg-t13-cc-whoami-fail");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let mock_app = Router::new().route(
        "/alpha/whoami",
        get(|| async { (StatusCode::UNAUTHORIZED, "Invalid API key") }),
    );
    let listener = test_listener().await;
    let port = listener.local_addr().unwrap().port();
    let mut mock_task =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let whoami_url = format!("http://127.0.0.1:{port}/alpha/whoami");

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    let start = app
        .clone()
        .oneshot(
            with_loopback_peer(Request::builder()
                .uri(format!(
                    "/v0/management/command-code-auth-url?whoami_url={}&callback=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback",
                    url_encode(&whoami_url)
                ))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_json = body_json(start).await;
    let state = start_json["state"].as_str().unwrap();

    // When: callback arrives with invalid API key
    let callback_payload = json!({
        "apiKey": "invalid-key-xyz",
        "state": state,
        "userId": "u1",
        "userName": "alice",
        "keyName": "k1"
    });
    let callback = app
        .clone()
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("POST")
                .uri("/v0/management/oauth-callback")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(callback_payload.to_string()))
                .unwrap(),
        ))
        .await
        .unwrap();

    // Then: callback fails and no credential is saved
    assert_ne!(callback.status(), StatusCode::OK);
    let files = std::fs::read_dir(&auth_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "config.yaml"
        })
        .count();
    assert_eq!(files, 0, "no credential saved when whoami fails");

    let status_resp = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri(format!("/v0/management/get-auth-status?state={state}"))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::BAD_REQUEST);
    let status_json = body_json(status_resp).await;
    assert_eq!(status_json["status"], "error");

    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_command_code_oauth_rejects_whoami_without_identity() {
    let auth_dir = unique_temp_dir("qg-t13-cc-empty-identity");
    std::fs::remove_dir_all(&auth_dir).ok();
    std::fs::create_dir_all(&auth_dir).unwrap();

    let mock_app = Router::new().route(
        "/alpha/whoami",
        get(|| async { Json(json!({"user": {"id": "", "userName": ""}})) }),
    );
    let listener = test_listener().await;
    let port = listener.local_addr().unwrap().port();
    let mut mock_task =
        TestTask::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));
    let start = app
        .clone()
        .oneshot(
            with_loopback_peer(Request::builder()
                .uri(format!(
                    "/v0/management/command-code-auth-url?whoami_url={}&callback=http%3A%2F%2F127.0.0.1%3A18899%2Fcallback",
                    url_encode(&format!("http://127.0.0.1:{port}/alpha/whoami"))
                ))
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap()),
        )
        .await
        .unwrap();
    let state = body_json(start).await["state"]
        .as_str()
        .unwrap()
        .to_string();
    let callback = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("POST")
                .uri("/v0/management/oauth-callback")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "apiKey": "valid-key-without-identity",
                        "state": state,
                        "userId": "attacker-selected-id",
                        "userName": "attacker-selected-name",
                        "keyName": "dev-box"
                    })
                    .to_string(),
                ))
                .unwrap(),
        ))
        .await
        .unwrap();

    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        std::fs::read_dir(&auth_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
            .count(),
        0
    );
    mock_task.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}
#[tokio::test]
async fn test_command_code_oauth_reports_unavailable_default_callback_port() {
    if isolated_test(
        "test_command_code_oauth_reports_unavailable_default_callback_port",
        &[],
    )
    .await
    {
        return;
    }
    let auth_dir = unique_temp_dir("qg-t13-cc-port-conflict");
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));
    let exhausted = ExhaustedDescriptors::new();
    let response = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .uri("/v0/management/command-code-auth-url")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();

    drop(exhausted);
    assert_eq!(response.status(), StatusCode::CONFLICT);
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_zcode_quota_reads_the_desktop_app_balance_log() {
    use mahoquot_gateway::quota::refresh_account_usage;

    let auth_dir = unique_temp_dir("qg-t13-zcode-quota");
    let logs_dir = auth_dir
        .parent()
        .unwrap()
        .join(format!("zcode-logs-{}", std::process::id()));
    std::fs::create_dir_all(&logs_dir).unwrap();
    // Neither an older nor a newer unbound log may replace this account's quota.
    std::fs::write(
        logs_dir.join("2026-08-30.log"),
        r#"{"balances":[{"show_name":"STALE","used_units":9,"total_units":10,"period_end":1000}]}"#,
    )
    .unwrap();
    std::fs::write(
        logs_dir.join("2026-08-31.log"),
        r#"host poll ok {"success":true,"data":{"balances":[{"show_name":"GLM-5.3","used_units":300000,"total_units":3000000,"period_end":1788191999},{"show_name":"GLM-5.3-Flash","used_units":1000,"total_units":5000000,"period_end":1788191999}]}}"#,
    )
    .unwrap();
    if isolated_test(
        "test_zcode_quota_reads_the_desktop_app_balance_log",
        &[("ZCODE_LOGS_DIR", logs_dir.as_path())],
    )
    .await
    {
        std::fs::remove_dir_all(auth_dir).unwrap();
        std::fs::remove_dir_all(logs_dir).unwrap();
        return;
    }
    let inherited_logs = std::path::PathBuf::from(std::env::var_os("ZCODE_LOGS_DIR").unwrap());
    assert!(
        std::fs::read_to_string(inherited_logs.join("2026-08-31.log"))
            .unwrap()
            .contains("GLM-5.3-Flash")
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let hits = calls.clone();
    let probe = Router::new().route(
        "/api/v1/zcode-plan/billing/balance",
        get(move || {
            let hits = hits.clone();
            async move {
                if hits.fetch_add(1, Ordering::SeqCst) != 0 {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(json!({"code": 0, "data": {"balances": [
                    {"show_name":"ACCOUNT-ONLY", "used_units": 25, "total_units":100,
                     "expires_at":1900000000},
                    {"show_name":"ACCOUNT-FLASH", "used_units":1, "total_units":200,
                     "expires_at":1900000001}
                ]}}))
                .into_response()
            }
        }),
    );
    let listener = test_listener().await;
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut probe_task =
        TestTask::spawn(async move { axum::serve(listener, probe).await.unwrap() });

    std::fs::write(
        auth_dir.join("zcode-desktop.json"),
        serde_json::json!({
            "identity_slug": "",
            "access_token": "key_id_9.secret_9",
            "refresh_token": "upstream-zai-token",
            "email": "",
            "expired": "2099-12-31T00:00:00Z",
            "type": "zcode",
            "disabled": false,
            "usage_override": base
        })
        .to_string(),
    )
    .unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let state = Arc::new(AppState::new(&config).unwrap());
    let snapshot = state.pool.load();
    let member = snapshot
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Zcode)
        .expect("zcode member")
        .clone();

    refresh_account_usage(&state, &member)
        .await
        .expect("account-bound billing snapshot");
    let snapshot_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let usage = member.usage_snapshot_at(snapshot_time);
    assert_eq!(usage.refresh_status.as_deref(), Some("ok"));
    assert_eq!(usage.last_refresh_error, None);
    assert!(usage.refreshed_at_unix.is_some());
    let group = usage
        .groups
        .iter()
        .find(|group| group.display_name.as_deref() == Some("GLM Coding Plan"))
        .unwrap();
    assert_eq!(group.buckets.len(), 2);
    assert_eq!(
        group.buckets[0].display_name.as_deref(),
        Some("ACCOUNT-ONLY")
    );
    assert_eq!(group.buckets[0].used_percent, Some(25.0));
    assert_eq!(group.buckets[0].reset_at_unix, Some(1_900_000_000));
    assert_eq!(
        group.buckets[1].display_name.as_deref(),
        Some("ACCOUNT-FLASH")
    );
    assert_eq!(group.buckets[1].used_percent, Some(0.5));
    assert_eq!(group.buckets[1].reset_at_unix, Some(1_900_000_001));
    let error = refresh_account_usage(&state, &member)
        .await
        .expect_err("unbound logs cannot replace failed billing");
    assert!(error.to_string().contains("503"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let failed = member.usage_snapshot_at(snapshot_time);
    assert_eq!(failed.refreshed_at_unix, usage.refreshed_at_unix);
    assert_eq!(failed.refresh_status.as_deref(), Some("error"));
    assert_eq!(failed.last_refresh_error, Some(error.to_string()));
    let mut expected = usage;
    expected.refresh_status = Some("error".to_string());
    expected.last_refresh_error = Some(error.to_string());
    assert_eq!(
        serde_json::to_value(failed).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    probe_task.close().await;

    std::fs::remove_dir_all(auth_dir).ok();
    std::fs::remove_dir_all(logs_dir).ok();
}

#[tokio::test]
async fn test_zcode_plan_billing_probe_reads_balance_windows() {
    use mahoquot_gateway::quota::refresh_account_usage;

    let auth_dir = unique_temp_dir("qg-t13-zcode-probe");
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<(String, String)>>::new()));
    let seen_route = seen.clone();
    let probe = Router::new().route(
        "/api/v1/zcode-plan/billing/balance",
        get(move |headers: axum::http::HeaderMap| async move {
            let captured = seen_route.clone();
            let headers = headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect::<Vec<_>>();
            captured.lock().unwrap().push(headers);
            Json(json!({
                "code": 0,
                "data": {
                    "balances": [
                        {"show_name": "GLM-5.3", "total_units": 3000000.0,
                         "used_units": 300000.0, "expires_at": 1900000000},
                        {"show_name": "GLM-5.3-Flash", "totalUnits": 5000000,
                         "remainingUnits": 4950000}
                    ]
                }
            }))
        }),
    );
    let probe_listener = test_listener().await;
    let probe_port = probe_listener.local_addr().unwrap().port();
    let mut server_task_6 = TestTask::spawn(async move {
        axum::serve(probe_listener, probe).await.unwrap();
    });

    std::fs::write(
        auth_dir.join("zcode-plan.json"),
        serde_json::json!({
            "identity_slug": "",
            "access_token": "eyJhbGciOiJub25lIn0.eyJ1c2VyX2lkIjoidXNyLTQyIn0.sig",
            "refresh_token": "",
            "email": "",
            "expired": "2099-12-31T00:00:00Z",
            "type": "zcode",
            "disabled": false,
            "usage_override": format!("http://127.0.0.1:{probe_port}")
        })
        .to_string(),
    )
    .unwrap();

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let state = Arc::new(AppState::new(&config).unwrap());
    let snapshot = state.pool.load();
    let member = snapshot
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Zcode)
        .expect("zcode member")
        .clone();

    refresh_account_usage(&state, &member)
        .await
        .expect("billing balance probe");

    let usage = member.usage_snapshot();
    let group = usage
        .groups
        .iter()
        .find(|group| group.display_name.as_deref() == Some("GLM Coding Plan"))
        .expect("coding plan group from the billing probe");
    assert_eq!(group.buckets.len(), 2);
    assert_eq!(group.buckets[0].display_name.as_deref(), Some("GLM-5.3"));
    assert_eq!(group.buckets[0].used_percent, Some(10.0));
    assert_eq!(group.buckets[0].reset_at_unix, Some(1_900_000_000));
    assert_eq!(
        group.buckets[1].display_name.as_deref(),
        Some("GLM-5.3-Flash")
    );
    assert_eq!(group.buckets[1].used_percent, Some(1.0));

    {
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let header = |name: &str| {
            captured[0]
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        assert!(header("authorization").is_some_and(|v| v.ends_with(".sig")));
        assert!(header("x-device-mid").is_some_and(|v| !v.is_empty()));
        assert_eq!(header("x-title").as_deref(), Some("Z Code@cli"));
        assert_eq!(header("x-zcode-agent"), None);
    }
    // The device id persists for later probes so the control plane sees one
    // continuous device per install.
    assert!(auth_dir.join("zcode-plan-device-mid").exists());

    server_task_6.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn test_zcode_oauth_flow_end_to_end() {
    if isolated_test("test_zcode_oauth_flow_end_to_end", &[]).await {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering};

    use mahoquot_providers::zcode::ZcodeAccount;

    let auth_dir = unique_temp_dir("qg-t13-zcode");

    // Mock plan-gateway control plane: cli/init issues the flow, cli/poll
    // flips pending -> ready on the second call.
    let ready = Arc::new(AtomicBool::new(false));
    let poll_gate = ready.clone();
    let zcode_api = Router::new()
        .route(
            "/api/v1/oauth/cli/init",
            post(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "flow_id": "flow-1",
                        "authorize_url": "https://zcode.z.ai/authorize?x=1",
                        "poll_interval_sec": 0
                    }
                }))
            }),
        )
        .route(
            "/api/v1/oauth/cli/poll/flow-1",
            get(move || {
                let gate = poll_gate.clone();
                async move {
                    if !gate.swap(true, Ordering::SeqCst) {
                        Json(json!({ "code": 0, "data": { "status": "pending" } })).into_response()
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "status": "ready",
                                "token": "eyJhbGciOiJub25lIn0.eyJ1c2VyX2lkIjoiNjc0NDAzMTY2NDUxMjg4MDAwIn0.c2ln",
                                "user": { "user_id": "674403166451288000", "email": "zcode.user@zai.example" },
                                "zai": { "access_token": "upstream-zai-token" }
                            }
                        }))
                        .into_response()
                    }
                }
            }),
        );
    let zcode_listener = test_listener().await;
    let zcode_port = zcode_listener.local_addr().unwrap().port();
    let mut server_task_7 = TestTask::spawn(async move {
        axum::serve(zcode_listener, zcode_api).await.unwrap();
    });
    let api_base = format!("http://127.0.0.1:{zcode_port}");
    // Point the gateway's CLI flow at the mock instead of zcode.z.ai.
    unsafe {
        std::env::set_var(
            "ZCODE_CLI_INIT_URL",
            format!("{api_base}/api/v1/oauth/cli/init"),
        );
        std::env::set_var(
            "ZCODE_CLI_POLL_URL",
            format!("{api_base}/api/v1/oauth/cli/poll/flow-1"),
        );
    }

    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec![API_KEY.to_string()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: MANAGEMENT_KEY.to_string(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .expect("persist management settings");
    let app_state = Arc::new(AppState::new(&config).unwrap());
    let gateway_app = create_app(app_state);
    let gateway_listener = test_listener().await;
    let gateway_port = gateway_listener.local_addr().unwrap().port();
    let mut server_task_8 = TestTask::spawn(async move {
        axum::serve(
            gateway_listener,
            gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = reqwest::Client::new();

    let start_resp = client
        .get(format!(
            "http://127.0.0.1:{gateway_port}/v0/management/zcode-auth-url"
        ))
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json: Value = start_resp.json().await.unwrap();
    assert_eq!(start_json["status"], "ok");
    assert_eq!(start_json["provider"], "zcode");
    assert_eq!(start_json["url"], "https://zcode.z.ai/authorize?x=1");
    let state_token = start_json["state"].as_str().unwrap().to_string();

    let auth_status_url = |state: &str| {
        format!("http://127.0.0.1:{gateway_port}/v0/management/get-auth-status?state={state}")
    };
    let pending_resp = client
        .get(auth_status_url(&state_token))
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(
        pending_resp.json::<Value>().await.unwrap()["status"],
        "pending"
    );

    let done_resp = client
        .get(auth_status_url(&state_token))
        .header("X-Management-Key", MANAGEMENT_KEY)
        .send()
        .await
        .unwrap();
    let done_json: Value = done_resp.json().await.unwrap();
    assert_eq!(done_json["status"], "ok");
    assert_eq!(done_json["provider"], "zcode");

    let cred_file = auth_dir.join("zcode-zcode.user_zai.example.json");
    assert!(
        cred_file.exists(),
        "credential file {cred_file:?} should exist"
    );
    let parsed: ZcodeAccount =
        serde_json::from_str(&std::fs::read_to_string(&cred_file).unwrap()).unwrap();
    assert!(parsed.access_token.starts_with("eyJhbGciOiJub25lIn0."));
    assert_eq!(parsed.refresh_token, "upstream-zai-token");
    assert_eq!(parsed.email, "zcode.user@zai.example");
    assert_eq!(parsed.r#type, "zcode");

    // The callback paste route is gone with the flow that needed it.
    let callback_resp = client
        .post(format!(
            "http://127.0.0.1:{gateway_port}/v0/management/zcode-callback"
        ))
        .header("X-Management-Key", MANAGEMENT_KEY)
        .json(&json!({ "state": state_token, "callback_url": "zcode://oauth/callback?code=x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(callback_resp.status(), StatusCode::NOT_FOUND);

    unsafe {
        std::env::remove_var("ZCODE_CLI_INIT_URL");
        std::env::remove_var("ZCODE_CLI_POLL_URL");
    }
    server_task_8.close().await;
    server_task_7.close().await;
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn kiro_auth_url_refuses_a_malformed_region_before_any_upstream_call() {
    // given a gateway with the management secret configured
    let auth_dir = unique_temp_dir("mahoquot-kiro-idc-reject");
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::new(vec![API_KEY.to_string()]),
        config_path: auth_dir.join("config.yaml"),
        ..GatewayConfig::default()
    };
    persist_management_secret(&config.config_path, &auth_dir);
    let app = create_app(Arc::new(AppState::new(&config).unwrap()));

    // when the device flow is started with a region that would reshape the
    // OIDC host
    let response = app
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("GET")
                .uri("/v0/management/kiro-auth-url?region=NOT_A_REGION")
                .header("X-Management-Key", MANAGEMENT_KEY)
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();

    // then it is refused locally, with no request leaving the process
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["provider"], "kiro");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("invalid AWS region"),
        "unexpected error: {}",
        body["error"]
    );

    std::fs::remove_dir_all(auth_dir).ok();
}
