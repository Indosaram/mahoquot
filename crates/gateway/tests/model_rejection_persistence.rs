//! A model an upstream says does not exist leaves the advertised list, stays
//! out across a restart, and is only dropped when no account can serve it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use mahoquot_gateway::config::GatewayConfig;
use mahoquot_gateway::routes::create_app;
use mahoquot_gateway::state::AppState;
use mahoquot_types::Strategy;
use serde_json::{json, Value};
use tower::ServiceExt;

#[path = "common/mod.rs"]
mod common;
use common::{create_auth_file_json, unique_temp_dir};

const RETIRED: &str = "gpt-5.6-sol";
const KEPT: &str = "gpt-5.6-terra";

async fn spawn_unknown_model_upstream() -> String {
    let app = axum::Router::new().fallback(|| async {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .body(Body::from(
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: gpt-5.6-sol"}}"#,
            ))
            .unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn spawn_serving_upstream() -> String {
    let app = axum::Router::new().fallback(|| async {
        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "text/event-stream")
            .body(Body::from(common::codex_sse("ok")))
            .unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn state_for(dir: &std::path::Path) -> Arc<AppState> {
    Arc::new(
        AppState::new(&GatewayConfig {
            auth_dir: dir.to_path_buf(),
            config_path: dir.join("config.yaml"),
            strategy: Strategy::FillFirst,
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        })
        .unwrap(),
    )
}

async fn advertised(state: &Arc<AppState>) -> Vec<String> {
    let response = create_app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_string))
        .collect()
}

async fn request(state: &Arc<AppState>, model: &str) -> StatusCode {
    create_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn an_unknown_model_leaves_the_list_and_stays_out_after_a_restart() {
    // given one account whose upstream does not have the model
    let upstream = spawn_unknown_model_upstream().await;
    let dir = unique_temp_dir("model-rejection-restart");
    std::fs::write(
        dir.join("codex-a.json"),
        create_auth_file_json("a", "acc_a", "token_a", Some(&upstream)),
    )
    .unwrap();
    let state = state_for(&dir);
    let before = advertised(&state).await;
    assert!(before.iter().any(|id| id == RETIRED), "{before:?}");
    assert!(before.iter().any(|id| id == KEPT), "{before:?}");

    // when a client asks for it and the upstream answers "no such model"
    assert!(!request(&state, RETIRED).await.is_success());

    // then the model is no longer advertised, while the account's other
    // models still are
    let listed = advertised(&state).await;
    assert!(!listed.iter().any(|id| id == RETIRED), "{listed:?}");
    assert!(listed.iter().any(|id| id == KEPT), "{listed:?}");
    // and the record is on disk
    let saved = std::fs::read_to_string(dir.join("model-rejections.json")).unwrap();
    assert!(saved.contains(RETIRED), "{saved}");

    // and after a restart the model is still not advertised or routed to
    drop(state);
    let restarted = state_for(&dir);
    let listed = advertised(&restarted).await;
    assert!(!listed.iter().any(|id| id == RETIRED), "{listed:?}");
    assert!(!restarted.find_member("a").unwrap().supports_model(RETIRED));

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn one_accounts_rejection_does_not_hide_a_model_another_account_serves() {
    // given two accounts, only the first of which lacks the model
    let missing = spawn_unknown_model_upstream().await;
    let serving = spawn_serving_upstream().await;
    let dir = unique_temp_dir("model-rejection-peer");
    std::fs::write(
        dir.join("codex-a.json"),
        create_auth_file_json("a", "acc_a", "token_a", Some(&missing)),
    )
    .unwrap();
    std::fs::write(
        dir.join("codex-b.json"),
        create_auth_file_json("b", "acc_b", "token_b", Some(&serving)),
    )
    .unwrap();
    let state = state_for(&dir);

    // when the first account answers "no such model"
    // then the request fails over and the client is served by the peer
    assert_eq!(request(&state, RETIRED).await, StatusCode::OK);

    // and only the first account is excluded, so the model stays advertised
    assert!(!state.find_member("a").unwrap().supports_model(RETIRED));
    assert!(state.find_member("b").unwrap().supports_model(RETIRED));
    let listed = advertised(&state).await;
    assert!(listed.iter().any(|id| id == RETIRED), "{listed:?}");

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn one_request_walks_every_account_before_the_model_is_dropped() {
    // given more accounts than the failover ceiling (3), none with the model
    let dir = unique_temp_dir("model-rejection-walk");
    let ids = ["a", "b", "c", "d", "e"];
    for id in ids {
        let upstream = spawn_unknown_model_upstream().await;
        std::fs::write(
            dir.join(format!("codex-{id}.json")),
            create_auth_file_json(
                id,
                &format!("acc_{id}"),
                &format!("token_{id}"),
                Some(&upstream),
            ),
        )
        .unwrap();
    }
    let state = state_for(&dir);

    // when a single request is made
    assert_eq!(request(&state, RETIRED).await, StatusCode::NOT_FOUND);

    // then every account was tried and excluded, so the model is gone from
    // the list after one request rather than one request per account
    for id in ids {
        assert!(
            !state.find_member(id).unwrap().supports_model(RETIRED),
            "account {id} was not reached"
        );
    }
    let listed = advertised(&state).await;
    assert!(!listed.iter().any(|id| id == RETIRED), "{listed:?}");
    // and no account was benched for it: its other models stay advertised
    assert!(listed.iter().any(|id| id == KEPT), "{listed:?}");

    std::fs::remove_dir_all(&dir).ok();
}
