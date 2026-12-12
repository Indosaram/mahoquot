mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use common::{create_auth_file_json, unique_temp_dir};
use mahoquot_gateway::account::BenchKind;
use mahoquot_gateway::{config::GatewayConfig, routes::create_app, state::AppState};
use mahoquot_types::{Health, PoolMember, Strategy};

async fn bind_fixture_listener() -> tokio::net::TcpListener {
    for port in 18840..=18899 {
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("fixture bind failed on {port}: {error}"),
        }
    }
    panic!("no available fixture port in 18840-18899");
}

const NOW_MS: i64 = 1_800_000_000_123;

fn assert_cooldown(headers: &[(&str, &str)], seconds: i64) {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    assert_eq!(
        mahoquot_gateway::relay::cooldown_deadline_from_headers(&map, NOW_MS),
        NOW_MS + seconds * 1000,
        "headers: {headers:?}"
    );
}

#[test]
fn test_cooldown_relative_reset_after_seconds_header_honored() {
    for seconds in [42, 600] {
        assert_cooldown(
            &[(
                "anthropic-ratelimit-unified-reset-after-seconds",
                &seconds.to_string(),
            )],
            seconds,
        );
    }
}

#[test]
fn test_cooldown_absolute_reset_and_mixed_headers() {
    assert_cooldown(&[("x-ratelimit-reset-at", "1800000060")], 60);
    assert_cooldown(&[("x-ratelimit-reset-at", "1799999999")], 300);
    assert_cooldown(
        &[
            ("x-ratelimit-reset-at", "1800000060"),
            ("x-ratelimit-reset-after-seconds", "42"),
        ],
        42,
    );
    assert_cooldown(
        &[
            ("retry-after", "90"),
            ("x-ratelimit-reset-after-seconds", "42"),
        ],
        90,
    );
}

#[test]
fn test_cooldown_invalid_headers_fallback_and_overflow_clamp() {
    assert_cooldown(&[], 300);
    for value in ["0", "-1", "invalid", "9223372036854775808"] {
        assert_cooldown(&[("x-ratelimit-reset-after-seconds", value)], 300);
    }
    for name in [
        "retry-after",
        "x-ratelimit-reset-at",
        "x-ratelimit-reset-after-seconds",
    ] {
        assert_cooldown(&[(name, "9223372036854775807")], 86_400);
    }
    assert_eq!(
        mahoquot_gateway::relay::cooldown_deadline_from_headers(
            &reqwest::header::HeaderMap::new(),
            i64::MAX - 1
        ),
        i64::MAX
    );
}

#[tokio::test]
async fn test_t3_failover() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: Account A override always 429, Account B 200 SSE
    let listener_a = bind_fixture_listener().await;
    let port_a = listener_a.local_addr().unwrap().port();
    let app_a = Router::new().route(
        common::CODEX_PATH,
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", "300")],
                "{\"error\":\"rate limited\"}",
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener_a, app_a)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let listener_b = bind_fixture_listener().await;
    let port_b = listener_b.local_addr().unwrap().port();
    let app_b = Router::new().route(
        common::CODEX_PATH,
        post(|| async {
            (
                StatusCode::OK,
                [("Content-Type", "text/event-stream")],
                common::codex_sse("hello"),
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener_b, app_b)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3");
    let json_a = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port_a}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json_a).unwrap();

    let json_b = create_auth_file_json(
        "b",
        "acc_b",
        "token_b",
        Some(&format!("http://127.0.0.1:{port_b}")),
    );
    std::fs::write(temp_dir.join("codex-b-plus.json"), json_b).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst, // FillFirst will always try 'a' first
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: client makes single request
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();

    // Then: single client response 200 SSE
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        res.headers().get("content-type").unwrap().to_str().unwrap(),
        "text/event-stream"
    );
    let body = res.text().await.unwrap();
    assert!(body.contains("data: [DONE]"));

    // Stats checks
    let stats = state.get_stats();
    assert!(
        stats.failed_over >= 1,
        "failed_over must be >= 1, got {}",
        stats.failed_over
    );
    assert_eq!(
        stats.exposed_errors, 0,
        "exposed_errors must be 0, got {}",
        stats.exposed_errors
    );

    // Account A state is Cooldown
    let acct_a = state.find_member("a").expect("member a exists");
    assert!(
        matches!(acct_a.health(), Health::Cooldown { .. }),
        "acct a must be in Cooldown, was {:?}",
        acct_a.health()
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3_limit_exhaustion_429_records_no_account_error() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: the upstream answers 429 with a cline daily-limit body
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let cap_body =
        "{\"error\":{\"code\":\"INFERENCE_CAP_ERROR\",\"message\":\"Error 429: Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 8h 48m\"}}"
            .to_string();
    let app = Router::new().route(
        common::CODEX_PATH,
        post(move || {
            let body = cap_body.clone();
            async move {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("Retry-After", "300")],
                    body,
                )
            }
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3q");
    let json = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    // A stale banner from an older failure must be wiped by the quota cooldown.
    state
        .monitor
        .record_error("a", 502, "refresh network error: stale");
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: the attempt fails with a limit-exhaustion 429
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();
    // The pool is exhausted, so the client gets a deterministic 503 with the
    // earliest known reset — the raw upstream 429 body must not leak.
    assert_eq!(res.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.headers().get("retry-after").is_some());
    let payload: serde_json::Value = res.json().await.unwrap();
    assert_eq!(payload["error"]["type"], "quota_exhausted");
    assert_eq!(payload["error"]["code"], "MODEL_QUOTA_EXHAUSTED");

    // Then: the account is benched but carries NO error banner
    let acct_a = state.find_member("a").expect("member a exists");
    assert!(
        matches!(acct_a.health(), Health::Cooldown { .. }),
        "acct a must be in Cooldown, was {:?}",
        acct_a.health()
    );
    assert!(
        state.monitor.last_error("a").is_none(),
        "limit exhaustion must not surface an account error banner"
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3_plain_429_passes_through_without_banner() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: the upstream answers 429 with a generic body (no limit signature)
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        common::CODEX_PATH,
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", "300")],
                "{\"error\":\"rate limited\"}",
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3r");
    let json = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: the attempt fails with a non-quota 429
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    res.bytes().await.unwrap();

    // Then: the raw 429 still passes through, but no error banner is left on
    // the account — rate limiting is an operating state, not a fault.
    assert!(
        state.monitor.last_error("a").is_none(),
        "a plain 429 must not paint the account with an error banner"
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3b_final_failure_records_the_attempted_account() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: the only available account's upstream always answers 429
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        common::CODEX_PATH,
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", "300")],
                "{\"error\":\"rate limited\"}",
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3b");
    let json = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: the single attempt fails with 429 and no failover target remains
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    res.bytes().await.unwrap();

    // Then: the recorded usage event names the attempted account, not "unknown"
    state.history.flush().unwrap();
    let rows = state
        .history
        .store()
        .unwrap()
        .export(&mahoquot_gateway::request_history::HistoryQuery::default())
        .unwrap();
    assert_eq!(rows.len(), 1, "exactly one usage event is recorded");
    assert_eq!(rows[0].status_code, 429);
    assert_eq!(
        rows[0].account_identifier, "a",
        "failed request must keep the attempted account id"
    );
    assert_eq!(rows[0].provider, "codex");

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3c_final_failure_attribution_names_the_last_attempted_account() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: account A answers HTTP 500, account B closes connections
    let listener_a = bind_fixture_listener().await;
    let port_a = listener_a.local_addr().unwrap().port();
    let app_a = Router::new().route(
        common::CODEX_PATH,
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"boom\"}") }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener_a, app_a)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    // Hold the port and close accepted connections to force a transport failure.
    let dead = bind_fixture_listener().await;
    let dead_port = dead.local_addr().unwrap().port();
    let transport_server = tokio::spawn(async move {
        loop {
            let (connection, _) = dead.accept().await.unwrap();
            drop(connection);
        }
    });

    let temp_dir = unique_temp_dir("qgw-test-t3c");
    for (id, upstream) in [
        ("a", format!("http://127.0.0.1:{port_a}")),
        ("b", format!("http://127.0.0.1:{dead_port}")),
    ] {
        let json = create_auth_file_json(
            id,
            &format!("acc_{id}"),
            &format!("token_{id}"),
            Some(&upstream),
        );
        std::fs::write(temp_dir.join(format!("codex-{id}-plus.json")), json).unwrap();
    }

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: A fails with HTTP 500, then B fails during transport
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);

    res.bytes().await.unwrap();

    // Then: the usage event names B — the last ATTEMPTED account — not A,
    // whose HTTP failure merely produced the final response body.
    state.history.flush().unwrap();
    let rows = state
        .history
        .store()
        .unwrap()
        .export(&mahoquot_gateway::request_history::HistoryQuery::default())
        .unwrap();
    assert_eq!(rows.len(), 1, "exactly one usage event is recorded");
    assert_eq!(
        rows[0].account_identifier, "b",
        "attribution must follow the last attempted account, not the last HTTP failure"
    );
    assert_eq!(rows[0].provider, "codex");

    transport_server.abort();
    assert!(transport_server.await.unwrap_err().is_cancelled());
    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn server_error_failover_keeps_health_and_moves_to_the_next_account() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: Account A (FillFirst order) always answers 500, Account B 200 SSE
    let listener_a = bind_fixture_listener().await;
    let port_a = listener_a.local_addr().unwrap().port();
    let app_a = Router::new().route(
        common::CODEX_PATH,
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"boom\"}") }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener_a, app_a)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let listener_b = bind_fixture_listener().await;
    let port_b = listener_b.local_addr().unwrap().port();
    let app_b = Router::new().route(
        common::CODEX_PATH,
        post(|| async {
            (
                StatusCode::OK,
                [("Content-Type", "text/event-stream")],
                common::codex_sse("hello"),
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener_b, app_b)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3-server-error");
    let json_a = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port_a}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json_a).unwrap();

    let json_b = create_auth_file_json(
        "b",
        "acc_b",
        "token_b",
        Some(&format!("http://127.0.0.1:{port_b}")),
    );
    std::fs::write(temp_dir.join("codex-b-plus.json"), json_b).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: one request bound to the affinity session (A is first in FillFirst
    // order, so without exclusion the bound account would be retried forever)
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .header("x-session-id", "conv-server-error")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();

    // Then: the client still gets a 200 SSE from account B
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.unwrap();
    assert!(body.contains("data: [DONE]"));

    // And: a transient upstream 5xx never benches account A
    let acct_a = state.find_member("a").expect("member a exists");
    assert_eq!(
        acct_a.health(),
        Health::Available,
        "5xx must leave health unchanged, was {:?}",
        acct_a.health()
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3_limit_exhaustion_walks_pool_beyond_max_failover() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: three accounts whose upstreams answer a cline daily-cap 429 and
    // one healthy account — with max_failover only 2.
    let mut cap_urls: Vec<String> = Vec::new();
    for _ in 0..3 {
        let listener = bind_fixture_listener().await;
        let port = listener.local_addr().unwrap().port();
        cap_urls.push(format!("http://127.0.0.1:{port}"));
        let app = Router::new().route(
            common::CODEX_PATH,
            post(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("Retry-After", "300")],
                    "{\"error\":{\"code\":\"INFERENCE_CAP_ERROR\",\"message\":\"Error 429: Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 8h 48m\"}}",
                )
            }),
        );
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        shutdowns.push(shutdown);
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    stopped.await.unwrap();
                })
                .await
                .unwrap();
        }));
    }
    let ok_listener = bind_fixture_listener().await;
    let ok_port = ok_listener.local_addr().unwrap().port();
    let sse_body = common::codex_sse("ok");
    let app_ok = Router::new().route(
        common::CODEX_PATH,
        post(move || {
            let sse_body = sse_body.clone();
            async move {
                (
                    StatusCode::OK,
                    [("Content-Type", "text/event-stream")],
                    sse_body,
                )
            }
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(ok_listener, app_ok)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3walk");
    for (index, url) in cap_urls.iter().enumerate() {
        let id = format!("w{index}");
        let json =
            create_auth_file_json(&id, &format!("acc_{id}"), &format!("token_{id}"), Some(url));
        std::fs::write(temp_dir.join(format!("codex-{id}-plus.json")), json).unwrap();
    }
    let ok_json = create_auth_file_json(
        "wok",
        "acc_wok",
        "token_wok",
        Some(&format!("http://127.0.0.1:{ok_port}")),
    );
    std::fs::write(temp_dir.join("codex-wok-plus.json"), ok_json).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 2,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: one request walks the pool
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();

    // Then: exhaustion 429s must not consume the failover budget — the
    // request rides past the budget cap onto the healthy account.
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert!(res.text().await.unwrap().contains("data: [DONE]"));
    for index in 0..3 {
        let id = format!("w{index}");
        let member = state.find_member(&id).expect("capped member exists");
        assert!(
            matches!(member.health(), Health::Cooldown { .. }),
            "{id} must be benched, was {:?}",
            member.health()
        );
    }

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

#[tokio::test]
async fn test_t3_plain_429_budget_still_caps_pool_walk() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    // Given: three accounts whose upstreams always answer a PLAIN 429 (no
    // exhaustion signature) and max_failover = 2.
    let mut counts: Vec<Arc<AtomicUsize>> = Vec::new();
    let mut plain_urls: Vec<String> = Vec::new();
    for _ in 0..3 {
        let listener = bind_fixture_listener().await;
        let port = listener.local_addr().unwrap().port();
        plain_urls.push(format!("http://127.0.0.1:{port}"));
        let count = Arc::new(AtomicUsize::new(0));
        counts.push(count.clone());
        let app = Router::new().route(
            common::CODEX_PATH,
            post(move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("Retry-After", "300")],
                        "{\"error\":\"rate limited\"}",
                    )
                }
            }),
        );
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        shutdowns.push(shutdown);
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    stopped.await.unwrap();
                })
                .await
                .unwrap();
        }));
    }

    let temp_dir = unique_temp_dir("qgw-test-t3budget");
    for (index, url) in plain_urls.iter().enumerate() {
        let id = format!("p{index}");
        let json =
            create_auth_file_json(&id, &format!("acc_{id}"), &format!("token_{id}"), Some(url));
        std::fs::write(temp_dir.join(format!("codex-{id}-plus.json")), json).unwrap();
    }

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 2,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: one request faces a pool of shared-limiter 429s
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(common::OPENAI_REQUEST)
        .send()
        .await
        .unwrap();

    // Then: the raw 429 still passes through, and the failover budget
    // (max_failover = 2) caps the walk — the third account is never hit.
    assert_eq!(res.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(counts[0].load(Ordering::SeqCst), 1, "account 0 hit once");
    assert_eq!(counts[1].load(Ordering::SeqCst), 1, "account 1 hit once");
    assert_eq!(counts[2].load(Ordering::SeqCst), 0, "account 2 never hit");

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

/// A sustained upstream 5xx streak must (a) leave `Health` untouched, so the
/// account is never benched for other requests, and (b) release session
/// affinity, so the conversation stops replaying the same failing account.
#[tokio::test]
async fn test_t3_sustained_5xx_releases_affinity_without_benching() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Given: an upstream that answers 503 on every attempt
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let counter = hits.clone();
    let app = Router::new().route(
        common::CODEX_PATH,
        post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("content-type", "application/json")],
                    r#"{"error":{"message":"upstream overloaded"}}"#.to_string(),
                )
            }
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3-5xx");
    let json = create_auth_file_json(
        "a",
        "acc_a",
        "token_a",
        Some(&format!("http://127.0.0.1:{port}")),
    );
    std::fs::write(temp_dir.join("codex-a-plus.json"), json).unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 1,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: true,
        ..Default::default()
    };

    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: the same session retries several times
    for _ in 0..4 {
        let res = client
            .post(&gw_url)
            .header("Content-Type", "application/json")
            .body(common::session_request("stuck-session"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    }

    let member = state.find_member("a").expect("member a exists");

    // Then: the streak advanced...
    assert!(
        member.fail_streak.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "a sustained 5xx run must advance the streak, got {}",
        member.fail_streak.load(std::sync::atomic::Ordering::SeqCst)
    );

    // ...but the account is still Available, never benched for other traffic.
    assert_eq!(
        member.health(),
        Health::Available,
        "a transient upstream 5xx must never bench the account"
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

/// The model an operator's `claude-api` route serves. It is deliberately absent
/// from the catalog: the models a generic credential declares are what bind it,
/// which is how an Anthropic-key lane is configured in practice.
const ANTHROPIC_API_MODEL: &str = "claude-opus-5-5-api";
const ANTHROPIC_MESSAGES_PATH: &str = "/v1/messages";

/// Verbatim shape of Anthropic's drained-key rejection: 400, `error.type`
/// `invalid_request_error`, and a message naming the empty credit balance.
const ANTHROPIC_CREDIT_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."},"request_id":"req_fixture"}"#;

const ANTHROPIC_OK_BODY: &str = r#"{"id":"msg_fixture","type":"message","role":"assistant","content":[{"type":"text","text":"claude fixture"}],"model":"claude-opus-5-5-api","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// A generic credential speaking the Anthropic wire protocol — the `claude-api`
/// lane. The file name must not start with `claude-`, or the loader classifies
/// it as a Claude *subscription* account instead of a plain API key.
fn anthropic_api_credential(slug: &str, base_url: &str) -> String {
    serde_json::json!({
        "type": "generic",
        "identity_slug": slug,
        "provider": "claude-api",
        "adapter": "anthropic",
        "base_url": base_url,
        "models": [ANTHROPIC_API_MODEL],
        "api_key": format!("fixture-{slug}"),
    })
    .to_string()
}

fn anthropic_api_body() -> String {
    serde_json::json!({
        "model": ANTHROPIC_API_MODEL,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string()
}

/// Given two Anthropic API keys on one route, the first drained and the second
/// funded: a credit rejection must bench the drained key and fail over instead
/// of handing the first 400 to the client while the peer sits idle.
#[tokio::test]
async fn test_t3_credit_rejection_fails_over_to_a_funded_key() {
    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();

    let drained_listener = bind_fixture_listener().await;
    let drained_port = drained_listener.local_addr().unwrap().port();
    let drained_app = Router::new().route(
        ANTHROPIC_MESSAGES_PATH,
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                [("Content-Type", "application/json")],
                ANTHROPIC_CREDIT_BODY,
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(drained_listener, drained_app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let funded_listener = bind_fixture_listener().await;
    let funded_port = funded_listener.local_addr().unwrap().port();
    let funded_app = Router::new().route(
        ANTHROPIC_MESSAGES_PATH,
        post(|| async {
            (
                StatusCode::OK,
                [("Content-Type", "application/json")],
                ANTHROPIC_OK_BODY,
            )
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(funded_listener, funded_app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3credit");
    std::fs::write(
        temp_dir.join("generic-claude-a.json"),
        anthropic_api_credential("claude-a", &format!("http://127.0.0.1:{drained_port}")),
    )
    .unwrap();
    std::fs::write(
        temp_dir.join("generic-claude-b.json"),
        anthropic_api_credential("claude-b", &format!("http://127.0.0.1:{funded_port}")),
    )
    .unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: false,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: one request meets the drained key first.
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(anthropic_api_body())
        .send()
        .await
        .unwrap();

    // Then: the funded peer served it instead of the 400 reaching the client.
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "body: {text}");
    assert!(text.contains("claude fixture"), "body: {text}");

    // And the drained key is out of rotation, with the cause recorded so the
    // pool answer can say "out of credit" rather than guessing a daily cap.
    let drained = state
        .find_member("claude-a")
        .expect("drained member exists");
    assert_eq!(
        drained.bench_kind_for_model(ANTHROPIC_API_MODEL, now_ms()),
        Some(BenchKind::OutOfCredit),
        "the credit rejection must bench the key with its cause"
    );
    assert!(
        !drained.group_available(ANTHROPIC_API_MODEL, now_ms()),
        "a drained key must drop out of the rest of the walk"
    );
    let funded = state.find_member("claude-b").expect("funded member exists");
    assert_eq!(
        funded.health(),
        Health::Available,
        "the funded key served the request and stays in rotation"
    );

    let stats = state.get_stats();
    assert_eq!(
        stats.exposed_client_errors, 0,
        "a billing rejection on one key is not a client error"
    );
    assert!(stats.served >= 1, "the funded key must be credited a serve");

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

/// Given a single drained key, the client must be told the pool is out of
/// credit — and the walk must not re-attempt the key it just benched.
#[tokio::test]
async fn test_t3_drained_claude_api_key_reports_credit_exhaustion() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut servers = Vec::new();
    let mut shutdowns = Vec::new();
    let hits = Arc::new(AtomicUsize::new(0));

    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::clone(&hits);
    let app = Router::new().route(
        ANTHROPIC_MESSAGES_PATH,
        post(move || {
            let calls = Arc::clone(&calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::BAD_REQUEST,
                    [("Content-Type", "application/json")],
                    ANTHROPIC_CREDIT_BODY,
                )
            }
        }),
    );
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let temp_dir = unique_temp_dir("qgw-test-t3credit-solo");
    std::fs::write(
        temp_dir.join("generic-claude-a.json"),
        anthropic_api_credential("claude-a", &format!("http://127.0.0.1:{port}")),
    )
    .unwrap();

    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: false,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let app = create_app(state.clone());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    shutdowns.push(shutdown);
    servers.push(tokio::spawn(async move {
        axum::serve(gw_listener, app)
            .with_graceful_shutdown(async {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    }));

    let client = reqwest::Client::new();
    let gw_url = format!("http://127.0.0.1:{gw_port}/v1/chat/completions");

    // When: the only key on the route is drained. The first request is the one
    // that matters — nothing is benched yet, so no probe path is involved.
    let res = client
        .post(&gw_url)
        .header("Content-Type", "application/json")
        .body(anthropic_api_body())
        .send()
        .await
        .unwrap();

    // Then: a deterministic pool answer, not the upstream 400.
    let status = res.status();
    let retry_after = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_string());
    let text = res.text().await.unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "body: {text}"
    );
    assert!(text.contains("MODEL_QUOTA_EXHAUSTED"), "body: {text}");
    assert!(text.contains("out of credit"), "body: {text}");
    assert!(text.contains("add credits to resume"), "body: {text}");
    assert!(
        retry_after.is_some_and(|secs| secs.parse::<u64>().is_ok_and(|secs| secs > 0)),
        "a known bench deadline must be advertised so the client can retry on schedule"
    );

    let member = state.find_member("claude-a").expect("member exists");
    assert_eq!(
        member.bench_kind_for_model(ANTHROPIC_API_MODEL, now_ms()),
        Some(BenchKind::OutOfCredit)
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the benched key must not be re-attempted inside the same request"
    );

    drop(client);
    for shutdown in shutdowns {
        shutdown.send(()).unwrap();
    }
    for server in servers {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

/// An Anthropic key bills an uncached prefix in full, and the OpenAI-shaped
/// request a client sends carries no breakpoint. The body that reaches the key
/// must mark the last turn so system + tools + history are cached, and keep the
/// client's tools as Anthropic tool definitions.
#[tokio::test]
async fn test_t3_claude_api_key_request_carries_a_cache_breakpoint_and_tools() {
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        ANTHROPIC_MESSAGES_PATH,
        post(move |body: axum::body::Bytes| {
            let seen_tx = seen_tx.clone();
            async move {
                seen_tx
                    .send(serde_json::from_slice(&body).unwrap())
                    .unwrap();
                (
                    StatusCode::OK,
                    [("Content-Type", "application/json")],
                    ANTHROPIC_OK_BODY,
                )
            }
        }),
    );
    let (upstream_shutdown, upstream_stopped) = tokio::sync::oneshot::channel::<()>();
    let upstream = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                upstream_stopped.await.unwrap();
            })
            .await
            .unwrap();
    });

    let temp_dir = unique_temp_dir("qgw-test-t3apicache");
    std::fs::write(
        temp_dir.join("generic-claude-a.json"),
        anthropic_api_credential("claude-a", &format!("http://127.0.0.1:{port}")),
    )
    .unwrap();
    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: false,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let gw_app = create_app(state.clone());
    let (gw_shutdown, gw_stopped) = tokio::sync::oneshot::channel::<()>();
    let gateway = tokio::spawn(async move {
        axum::serve(gw_listener, gw_app)
            .with_graceful_shutdown(async {
                gw_stopped.await.unwrap();
            })
            .await
            .unwrap();
    });

    let request = serde_json::json!({
        "model": ANTHROPIC_API_MODEL,
        "messages": [
            {"role": "system", "content": "You are a coding agent."},
            {"role": "user", "content": "read the file"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "read", "arguments": "{\"path\":\"a.rs\"}"}
            }]},
            {"role": "tool", "tool_call_id": "call_1", "content": "fn main() {}"},
            {"role": "user", "content": "now explain it"}
        ],
        "tools": [{"type": "function", "function": {
            "name": "read",
            "description": "Read a file",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        }}]
    });
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{gw_port}/v1/chat/completions"))
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "body: {text}");

    let sent = tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
        .await
        .expect("the key must receive the request")
        .expect("upstream channel open");
    let last_message = sent["messages"].as_array().unwrap().last().unwrap().clone();
    let last_block = last_message["content"].as_array().unwrap().last().unwrap();
    assert_eq!(
        last_block["cache_control"],
        serde_json::json!({"type": "ephemeral"}),
        "the last turn must carry the breakpoint: {sent}"
    );
    // The shared translator renames tools (`read` -> `custom_read`); the
    // definition and the replayed call must agree on the wire name.
    assert_eq!(
        sent["tools"][0]["name"], sent["messages"][1]["content"][0]["name"],
        "{sent}"
    );
    assert_eq!(
        sent["tools"][0]["input_schema"]["properties"]["path"]["type"], "string",
        "{sent}"
    );
    assert!(
        sent["messages"].to_string().contains("\"tool_use\"")
            && sent["messages"].to_string().contains("\"tool_result\""),
        "the tool round trip must reach the key as Anthropic blocks: {sent}"
    );

    gw_shutdown.send(()).unwrap();
    upstream_shutdown.send(()).unwrap();
    for server in [gateway, upstream] {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}

/// Anthropic binds a replayed thinking signature to the system prompt it was
/// produced under, and newer API accounts enforce it: a client that rebuilds
/// its system prompt between turns gets a permanent 400 on that conversation.
/// The key must receive the drop_block opt-in together with the beta that
/// makes the field legal.
#[tokio::test]
async fn test_t3_claude_api_key_request_drops_thinking_bound_to_an_old_prefix() {
    let (seen_tx, mut seen_rx) =
        tokio::sync::mpsc::unbounded_channel::<(Option<String>, serde_json::Value)>();
    let listener = bind_fixture_listener().await;
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        ANTHROPIC_MESSAGES_PATH,
        post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let seen_tx = seen_tx.clone();
                async move {
                    let beta = headers
                        .get("anthropic-beta")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    seen_tx
                        .send((beta, serde_json::from_slice(&body).unwrap()))
                        .unwrap();
                    (
                        StatusCode::OK,
                        [("Content-Type", "application/json")],
                        ANTHROPIC_OK_BODY,
                    )
                }
            },
        ),
    );
    let (upstream_shutdown, upstream_stopped) = tokio::sync::oneshot::channel::<()>();
    let upstream = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                upstream_stopped.await.unwrap();
            })
            .await
            .unwrap();
    });

    let temp_dir = unique_temp_dir("qgw-test-t3apibinding");
    std::fs::write(
        temp_dir.join("generic-claude-a.json"),
        anthropic_api_credential("claude-a", &format!("http://127.0.0.1:{port}")),
    )
    .unwrap();
    let config = GatewayConfig {
        usage_poll_secs: 120,
        port: 0,
        auth_dir: temp_dir.clone(),
        config_path: temp_dir.join("config.yaml"),
        strategy: Strategy::FillFirst,
        max_failover: 3,
        log_level: "info".to_string(),
        api_keys: mahoquot_gateway::inbound::ApiKeys::default(),
        models_env: None,
        refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
        auth_refresh_enabled: false,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(&config).unwrap());
    let gw_listener = bind_fixture_listener().await;
    let gw_port = gw_listener.local_addr().unwrap().port();
    let gw_app = create_app(state.clone());
    let (gw_shutdown, gw_stopped) = tokio::sync::oneshot::channel::<()>();
    let gateway = tokio::spawn(async move {
        axum::serve(gw_listener, gw_app)
            .with_graceful_shutdown(async {
                gw_stopped.await.unwrap();
            })
            .await
            .unwrap();
    });

    // A protobuf-shaped signature (leading 0x12) so the translator replays it.
    let request = serde_json::json!({
        "model": ANTHROPIC_API_MODEL,
        "messages": [
            {"role": "system", "content": "system prompt rebuilt since the last turn"},
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer",
             "reasoning_content": "", "reasoning_signature": "EgAAAAAAAAAAAAAAAAAAAAAA"},
            {"role": "user", "content": "second question"}
        ]
    });
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{gw_port}/v1/chat/completions"))
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "body: {text}");

    let (beta, sent) = tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
        .await
        .expect("the key must receive the request")
        .expect("upstream channel open");
    assert_eq!(
        sent["messages"][1]["content"][0]["type"], "thinking",
        "the signed thinking must be replayed: {sent}"
    );
    assert_eq!(
        sent["thinking"],
        serde_json::json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
        "{sent}"
    );
    assert!(
        beta.as_deref().is_some_and(|beta| beta
            .split(',')
            .any(|flag| flag.trim() == "thinking-binding-controls-2026-08-01")),
        "the binding beta must ride along: {beta:?}"
    );

    gw_shutdown.send(()).unwrap();
    upstream_shutdown.send(()).unwrap();
    for server in [gateway, upstream] {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
    drop(state);
    std::fs::remove_dir_all(&temp_dir).unwrap();
}
