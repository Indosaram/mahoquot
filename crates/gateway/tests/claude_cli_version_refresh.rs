//! The Claude Code version on the wire follows the npm `stable` dist-tag. Kept
//! in its own test binary because it moves the process-wide version.

use axum::{http::StatusCode, routing::get, Router};

#[tokio::test]
async fn npm_stable_tag_moves_the_claimed_version_forward_only() {
    let app = Router::new().route(
        "/@anthropic-ai/claude-code",
        get(|| async {
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"name":"@anthropic-ai/claude-code","dist-tags":{"stable":"2.9.1","latest":"2.9.7","next":"2.9.9"}}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    use mahoquot_gateway::claude_wire as wire;
    assert_eq!(wire::cli_version(), wire::PINNED_CLI_VERSION);
    let changed = wire::refresh_cli_version_from_url(
        &reqwest::Client::new(),
        &format!("http://{addr}/@anthropic-ai/claude-code"),
    )
    .await
    .unwrap();
    assert!(changed);
    assert_eq!(wire::cli_version(), "2.9.1");
    assert_eq!(wire::user_agent("cli"), "claude-cli/2.9.1 (external, cli)");
    assert!(!wire::update_cli_version("2.1.300"));
    assert!(!wire::update_cli_version("not-a-version"));
    assert_eq!(wire::cli_version(), "2.9.1");

    let wire = wire::build(
        serde_json::json!({"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]}),
        &wire::Identity::new("a", "u", None, "d"),
        None,
        false,
    )
    .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&wire.body).unwrap();
    assert!(body["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("cc_version=2.9.1."));
    server.abort();
}
