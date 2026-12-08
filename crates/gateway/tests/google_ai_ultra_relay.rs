//! The plan endpoint speaks Interactions, not chat completions.

mod common;

use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, Request, Uri},
    routing::post,
    Router,
};
use mahoquot_gateway::{config::GatewayConfig, routes::create_app, state::AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Default)]
struct Captured {
    requests: Vec<(Method, Uri, HeaderMap, Value)>,
}

async fn interactions_reply(
    State(seen): State<Arc<Mutex<Captured>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ([(&'static str, &'static str); 1], String) {
    let request: Value = serde_json::from_slice(&body).unwrap();
    seen.lock()
        .unwrap()
        .requests
        .push((method, uri, headers, request));
    let frames = [
        json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"Hello "}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"from the plan"}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"interaction.completed","interaction":{
            "id":"int_fixture","status":"completed",
            "usage":{"total_input_tokens":12,"total_output_tokens":4,"total_tokens":16}
        }}),
    ];
    let mut text = String::new();
    for frame in frames {
        text.push_str(&format!("data: {frame}\n\n"));
    }
    ([("content-type", "text/event-stream")], text)
}

async fn exercise() -> (Value, Uri, String, HeaderMap) {
    let seen: Arc<Mutex<Captured>> = Arc::default();
    let mut listener = None;
    // Test ports are constrained to this range, so scan it instead of hoping an
    // ephemeral port lands inside.
    for port in 18840..=18899 {
        if let Ok(candidate) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            listener = Some(candidate);
            break;
        }
    }
    let listener = listener.expect("a free port in the test range");
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn({
        let seen = seen.clone();
        async move {
            axum::serve(
                listener,
                Router::new()
                    .fallback(post(interactions_reply))
                    .with_state(seen),
            )
            .await
            .unwrap();
        }
    });
    let auth = common::unique_temp_dir("google-ai-ultra-relay");
    std::fs::write(
        auth.join("google-ai-ultra-fixture.json"),
        json!({
            "type": "generic",
            "provider": "google-ai-ultra",
            "adapter": "google-ai-ultra",
            "base_url": upstream,
            "api_key": "fixture-access",
            "identity_slug": "google-ai-ultra-fixture",
            "models": ["gemini-4-hydrogen"],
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
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        app.oneshot(
            Request::post("/v1/chat/completions")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .header("x-session-id", "google-ai-ultra-session")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "messages": [
                            { "role": "system", "content": "Be brief." },
                            { "role": "user", "content": "Say hello" }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    })
    .await
    .expect("the plan relay completes");
    assert_eq!(response.status(), 200);
    let raw = axum::body::to_bytes(response.into_body(), 2_000_000)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    assert!(
        state
            .wait_for_outcome_recordings(std::time::Duration::from_secs(5))
            .await,
        "outcome recording did not finish"
    );
    server.abort();
    let _ = server.await;
    let captured = seen.lock().unwrap().requests.clone();
    assert_eq!(captured.len(), 1, "exactly one upstream call: {text}");
    let (_, uri, headers, body) = captured[0].clone();
    std::fs::remove_dir_all(auth).unwrap();
    (body, uri, text, headers)
}

#[tokio::test]
async fn the_plan_call_uses_a_plain_bearer_without_dpop() {
    let (_, _, _, headers) = exercise().await;
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer fixture-access"),
        "the interactions endpoint takes the access token as a plain bearer"
    );
    assert!(
        !headers.contains_key("dpop"),
        "DPoP belongs to the token endpoint, not to model calls: {headers:?}"
    );
    assert_eq!(
        headers.get("user-agent").and_then(|v| v.to_str().ok()),
        Some(mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_USER_AGENT),
        "Google identifies apps by User-Agent, so the plan call carries ours"
    );
}

#[tokio::test]
async fn a_chat_request_is_rebuilt_as_interaction_steps() {
    let (body, uri, text, _) = exercise().await;
    assert_eq!(
        uri.path(),
        "/interactions:createPerUserQuota",
        "the plan endpoint is addressed, not generateContent"
    );
    assert_eq!(body["model"], "gemini-4-hydrogen");
    assert_eq!(body["store"], false);
    assert_eq!(body["system_instruction"], "Be brief.");
    let input = body["input"].as_array().expect("input steps are sent");
    assert_eq!(input[0]["type"], "user_input");
    assert_eq!(input[0]["content"][0]["text"], "Say hello");
    assert!(text.contains("Hello "), "{text}");
}

#[tokio::test]
async fn the_step_stream_arrives_as_chat_deltas() {
    let (_, _, text, _) = exercise().await;
    assert!(text.contains("Hello "), "{text}");
    assert!(text.contains("from the plan"), "{text}");
    assert!(
        text.contains("[DONE]"),
        "the chat stream is terminated: {text}"
    );
    assert!(!text.contains("interaction.completed"), "{text}");
    assert!(!text.contains("step.delta"), "{text}");
}
