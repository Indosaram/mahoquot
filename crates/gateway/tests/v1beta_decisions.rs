mod common;

use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode, Uri},
    routing::post,
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use mahoquot_gateway::{config::GatewayConfig, routes::create_app, state::AppState};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::client::Request as WsRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tower::ServiceExt;

#[derive(Default)]
struct Captured {
    requests: Vec<(Method, Uri, HeaderMap, Value)>,
}

async fn mock_decisions_upstream(
    State(seen): State<Arc<Mutex<Captured>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let request: Value = serde_json::from_slice(&body).unwrap();
    seen.lock()
        .unwrap()
        .requests
        .push((method, uri, headers, request));
    (
        StatusCode::OK,
        Json(json!({
            "answers": {
                "action": {
                    "type": "choice",
                    "choice": "send_continue_ko",
                    "confidence": 0.96,
                    "probabilities": {
                        "send_continue_ko": 0.96,
                        "send_continue_en": 0.02,
                        "wait_for_user": 0.02
                    }
                },
                "needs_user_choice": {
                    "type": "noul",
                    "noul": 0.04,
                    "confidence": 0.95
                }
            }
        })),
    )
}

fn bind_test_port() -> tokio::net::TcpListener {
    for port in 18840..=18899 {
        if let Ok(candidate) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            candidate.set_nonblocking(true).unwrap();
            return tokio::net::TcpListener::from_std(candidate).unwrap();
        }
    }
    panic!("no free port in 18840..=18899");
}

#[tokio::test]
async fn v1beta_decisions_validates_payload_and_returns_503_when_no_backend() {
    let auth = common::unique_temp_dir("decisions-empty");
    let config = GatewayConfig {
        auth_dir: auth.clone(),
        config_path: auth.join("config.yaml"),
        auth_refresh_enabled: false,
        api_keys: mahoquot_gateway::inbound::ApiKeys::from_env_value("fixture-key"),
        ..GatewayConfig::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state);

    // Invalid body -> 400
    let bad = app
        .clone()
        .oneshot(
            Request::post("/v1beta/decisions")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .body(Body::from(json!({"model": "gemini-decision-2"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Valid body without any worker or google account -> 503
    let valid_body = json!({
        "model": "gemini-decision-2",
        "input": "계속이라고 보내주시면 마무리하겠습니다.",
        "questions": {
            "should_continue": { "type": "noul", "instructions": "Does it ask to send continue?" }
        }
    });
    let unavailable = app
        .oneshot(
            Request::post("/v1beta/decisions")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .body(Body::from(valid_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    std::fs::remove_dir_all(auth).unwrap();
}

#[tokio::test]
async fn v1beta_decisions_relays_to_google_api_key_account() {
    let seen: Arc<Mutex<Captured>> = Arc::default();
    let listener = bind_test_port();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn({
        let seen = seen.clone();
        async move {
            axum::serve(
                listener,
                Router::new()
                    .fallback(post(mock_decisions_upstream))
                    .with_state(seen),
            )
            .await
            .unwrap();
        }
    });

    let auth = common::unique_temp_dir("decisions-google-account");
    std::fs::write(
        auth.join("google-aistudio-fixture.json"),
        json!({
            "type": "generic",
            "provider": "google",
            "adapter": "google",
            "base_url": upstream,
            "api_key": "fixture-google-api-key",
            "identity_slug": "google-aistudio-fixture",
            "models": ["gemini-2.5-flash"],
            "disabled": false
        })
        .to_string(),
    )
    .unwrap();

    let config = GatewayConfig {
        auth_dir: auth.clone(),
        config_path: auth.join("config.yaml"),
        auth_refresh_enabled: false,
        api_keys: mahoquot_gateway::inbound::ApiKeys::from_env_value("fixture-key"),
        ..GatewayConfig::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(Arc::clone(&state));

    let payload = json!({
        "model": "gemini-decision-2",
        "input": "\"계속\"이라고 보내주시면 F3 결과를 확인해 완료 마감을 처리하겠습니다.",
        "questions": {
            "action": {
                "type": "choice",
                "instructions": "Choose next action",
                "criteria": {
                    "send_continue_ko": "Asks user to reply 계속 to continue",
                    "wait_for_user": "Otherwise"
                }
            }
        }
    });

    let response = app
        .oneshot(
            Request::post("/v1beta/decisions")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let raw = axum::body::to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(body["answers"]["action"]["choice"], "send_continue_ko");

    assert!(
        state
            .wait_for_outcome_recordings(std::time::Duration::from_secs(5))
            .await
    );
    server.abort();
    let _ = server.await;

    let captured = seen.lock().unwrap().requests.clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].1.path(), "/v1beta/decisions");
    assert_eq!(
        captured[0]
            .2
            .get("x-goog-api-key")
            .and_then(|v| v.to_str().ok()),
        Some("fixture-google-api-key")
    );
    assert_eq!(captured[0].3["model"], "gemini-decision-2");
    std::fs::remove_dir_all(auth).unwrap();
}

#[tokio::test]
async fn v1beta_decisions_relays_to_connected_aistudio_worker() {
    let auth = common::unique_temp_dir("decisions-aistudio-worker");
    std::fs::write(
        auth.join("config.yaml"),
        "routing:\n  strategy: fill-first\napi-keys:\n  - test-key\n",
    )
    .unwrap();

    let listener = bind_test_port();
    let port = listener.local_addr().unwrap().port();
    let config = GatewayConfig {
        port,
        auth_dir: auth.clone(),
        config_path: auth.join("config.yaml"),
        auth_refresh_enabled: false,
        ..GatewayConfig::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state);
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });

    let tcp = TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    let ws_req = WsRequest::builder()
        .uri(format!("ws://127.0.0.1:{port}/v1/ws"))
        .header("host", format!("127.0.0.1:{port}"))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("x-aistudio-worker-id", "aistudio-decisions-worker-1")
        .header("authorization", "Bearer test-key")
        .body(())
        .unwrap();
    let (mut ws_stream, _) = tokio_tungstenite::client_async(ws_req, tcp).await.unwrap();

    let client = reqwest::Client::new();
    let req_handle = tokio::spawn(async move {
        client
            .post(format!("http://127.0.0.1:{port}/v1beta/decisions"))
            .header("authorization", "Bearer test-key")
            .json(&json!({
                "model": "gemini-decision-2",
                "input": "계속이라고 보내주세요.",
                "questions": {
                    "action": { "type": "choice", "instructions": "decide" }
                }
            }))
            .send()
            .await
            .unwrap()
    });

    let frame = ws_stream.next().await.unwrap().unwrap();
    let msg: Value = serde_json::from_str(&frame.into_text().unwrap()).unwrap();
    assert_eq!(msg["type"], "http_request");
    assert_eq!(msg["payload"]["method"], "POST");
    assert_eq!(msg["payload"]["url"], "/v1beta/decisions");
    let req_id = msg["id"].as_str().unwrap().to_string();

    ws_stream
        .send(TungsteniteMessage::Text(
            json!({
                "id": req_id,
                "type": "http_response",
                "payload": {
                    "status": 200,
                    "headers": {"content-type": "application/json"},
                    "body": json!({
                        "answers": {
                            "action": { "type": "choice", "choice": "send_continue_ko", "confidence": 0.98 }
                        }
                    }).to_string()
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let resp = req_handle.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["answers"]["action"]["choice"], "send_continue_ko");

    server_task.abort();
    let _ = server_task.await;
    std::fs::remove_dir_all(auth).unwrap();
}
