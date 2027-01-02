mod common;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use common::unique_temp_dir;
use mahoquot_gateway::account::ProviderKind;
use mahoquot_gateway::config::GatewayConfig;
use mahoquot_gateway::quota::{
    consume_reset_credit, reset_attempt_policy, retain_redeem_request_id, QuotaError,
    ResetAttemptPolicy,
};
use mahoquot_gateway::state::AppState;
use mahoquot_gateway::usage::{
    parse_cursor_usage_summary, parse_kiro_usage_summary, parse_xai_billing_credits,
};

#[test]
fn xai_billing_credits_report_weekly_pool_and_products() {
    let usage = parse_xai_billing_credits(
        &serde_json::json!({"config": {
            "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2029-12-25T00:00:00.5+00:00", "end": "2030-01-01T00:00:00.693535+00:00"},
            "creditUsagePercent": 25.0,
            "productUsage": [{"product": "GrokBuild", "usagePercent": 25.0}, {"product": "GrokChat"}]
        }}),
        1_800_000_000,
    )
    .expect("pool percent present");
    let buckets = &usage.groups[0].buckets;
    assert_eq!(usage.primary.used_percent, Some(25.0));
    assert_eq!(usage.primary.reset_at_unix, Some(1_893_456_000));
    assert_eq!(buckets[0].display_name.as_deref(), Some("Weekly"));
    assert_eq!(buckets[1].display_name.as_deref(), Some("GrokBuild"));
    assert_eq!(buckets[2].used_percent, Some(0.0));
    assert!(parse_xai_billing_credits(&serde_json::json!({"config": {}}), 0).is_none());
}

#[test]
fn cursor_and_kiro_quota_payloads_normalize_to_account_usage() {
    let cursor = parse_cursor_usage_summary(
        &serde_json::json!({
            "membershipType": "pro",
            "billingCycleEnd": "2030-01-01T00:00:00Z",
            "individualUsage": {
                "plan": { "enabled": true, "limit": 1000, "remaining": 250 },
                "onDemand": { "enabled": true, "limit": 100, "remaining": 80 }
            }
        }),
        1_800_000_000,
    );
    assert_eq!(cursor.plan_type.as_deref(), Some("pro"));
    assert_eq!(cursor.observed_at_unix, Some(1_800_000_000));
    assert_eq!(
        cursor.groups[0].buckets[0].display_name.as_deref(),
        Some("Plan")
    );
    assert_eq!(cursor.groups[0].buckets[0].used_percent, Some(75.0));
    assert_eq!(
        cursor.groups[0].buckets[1].display_name.as_deref(),
        Some("On-Demand")
    );
    assert_eq!(cursor.groups[0].buckets[1].used_percent, Some(20.0));
    assert_eq!(
        cursor.groups[0].buckets[0].reset_at_unix,
        Some(1_893_456_000)
    );

    let kiro = parse_kiro_usage_summary(
        &serde_json::json!({
            "usageBreakdownList": [
                { "displayName": "Agentic requests", "currentUsage": 30, "usageLimit": 100, "nextDateReset": 1900000000 }
            ]
        }),
        1_800_000_000,
    );
    assert_eq!(kiro.observed_at_unix, Some(1_800_000_000));
    assert_eq!(kiro.groups[0].buckets[0].used_percent, Some(30.0));
    assert_eq!(kiro.groups[0].buckets[0].reset_at_unix, Some(1_900_000_000));
    assert_eq!(kiro.credits_balance, None);
    assert_eq!(kiro.has_credits, None);

    let kiro_power = parse_kiro_usage_summary(
        &serde_json::json!({
            "nextDateReset": 1_801_440_000.0,
            "subscriptionInfo": {
                "type": "Q_DEVELOPER_STANDALONE_POWER",
                "subscriptionTitle": "KIRO POWER"
            },
            "usageBreakdownList": [{
                "resourceType": "CREDIT",
                "displayName": "Credit",
                "currentUsageWithPrecision": 136.23,
                "usageLimitWithPrecision": 10000.0,
                "nextDateReset": 1_801_440_000.0
            }]
        }),
        1_798_763_000,
    );
    assert_eq!(kiro_power.plan_type.as_deref(), Some("KIRO POWER"));
    assert_eq!(kiro_power.credits_balance, Some(9863.77));
    assert_eq!(kiro_power.has_credits, Some(true));

    let kiro_pooled = parse_kiro_usage_summary(
        &serde_json::json!({
            "nextDateReset": 1_801_440_000.0,
            "subscriptionInfo": {
                "type": "KIRO_POOLING_SEAT",
                "subscriptionTitle": "KIRO PRO+"
            },
            "usageBreakdownList": [
                {
                    "resourceType": "CREDIT",
                    "displayName": "Credit",
                    "dimensionType": "NON_POOLED",
                    "currentUsageWithPrecision": 0.0,
                    "usageLimitWithPrecision": 999999.0
                },
                {
                    "resourceType": "CREDIT",
                    "displayName": "Credit",
                    "dimensionType": "POOLED",
                    "currentUsageWithPrecision": 21000.0,
                    "usageLimitWithPrecision": 23000.0,
                    "nextDateReset": 1_801_440_000.0
                }
            ]
        }),
        1_798_763_000,
    );
    assert_eq!(kiro_pooled.plan_type.as_deref(), Some("KIRO PRO+"));
    assert_eq!(kiro_pooled.credits_balance, Some(2000.0));
    assert_eq!(kiro_pooled.has_credits, Some(true));
    assert_eq!(kiro_pooled.groups[0].buckets.len(), 1);
}

#[derive(Clone, Default)]
struct ResetMockState {
    attempts: Arc<Mutex<Vec<(String, String)>>>,
}

#[tokio::test]
async fn reset_credit_refresh_retry_is_idempotent() {
    let mock_state = ResetMockState::default();
    let attempts = Arc::clone(&mock_state.attempts);
    let mock = Router::new()
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(
                |State(state): State<ResetMockState>, headers: HeaderMap, body: String| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let redeem_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()
                        ["redeem_request_id"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let mut calls = state.attempts.lock().unwrap();
                    calls.push((auth.clone(), redeem_id));
                    if auth == "Bearer stale-token" {
                        (StatusCode::UNAUTHORIZED, "token expired")
                    } else {
                        (StatusCode::OK, "")
                    }
                },
            ),
        )
        .route(
            "/backend-api/wham/usage",
            get(|| async {
                axum::Json(serde_json::json!({
                    "rate_limit_reset_credits": { "available_count": 0 }
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(|| async {
                axum::Json(serde_json::json!({
                    "access_token": "fresh-token",
                    "refresh_token": "fresh-refresh",
                    "expires_in": 3600
                }))
            }),
        )
        .with_state(mock_state);
    let mut listener = None;
    for port in 18840..=18899 {
        if let Ok(bound) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            listener = Some(bound);
            break;
        }
    }
    let listener = listener.expect("reserved test port range 18840-18899 is exhausted");
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let auth_dir = unique_temp_dir("reset-refresh-retry");
    std::fs::write(
        auth_dir.join("codex-reset.json"),
        serde_json::to_vec(&serde_json::json!({
            "access_token": "stale-token",
            "refresh_token": "refresh-token",
            "account_id": "account-1",
            "email": "reset@example.test",
            "expired": "2099-01-01T00:00:00Z",
            "id_token": "id",
            "last_refresh": "2026-01-01T00:00:00Z",
            "type": "plus",
            "upstream_override": base
        }))
        .unwrap(),
    )
    .unwrap();
    let state = AppState::new(&GatewayConfig {
        auth_dir: auth_dir.clone(),
        config_path: auth_dir.join("config.yaml"),
        refresh_url: format!("{base}/oauth/token"),
        auth_refresh_enabled: true,
        ..GatewayConfig::default()
    })
    .unwrap();
    let member = state.pool.load().members[0].clone();

    consume_reset_credit(&state, &member).await.unwrap();

    let calls = attempts.lock().unwrap();
    assert_eq!(calls.len(), 2, "reset performs at most one retry");
    assert_eq!(calls[0].0, "Bearer stale-token");
    assert_eq!(calls[1].0, "Bearer fresh-token");
    assert_eq!(calls[0].1, calls[1].1, "retry reuses redeem_request_id");
    assert_eq!(member.access_token(), "fresh-token");
    assert_eq!(member.usage_snapshot().reset_credits_available, Some(0));
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn reset_credit_route_selects_codex_when_another_provider_shares_id() {
    use axum::body::Body;
    use axum::http::Request;
    use common::with_loopback_peer;
    use http_body_util::BodyExt;
    use mahoquot_gateway::account::ProviderKind;
    use mahoquot_gateway::inbound::ApiKeys;
    use tower::ServiceExt;

    // Given a non-Codex account appears first with the same runtime id.
    let auth_dir = unique_temp_dir("reset-provider-collision");
    for (name, provider) in [("a-other.json", "antigravity"), ("b-codex.json", "codex")] {
        std::fs::write(
            auth_dir.join(name),
            serde_json::to_vec(&serde_json::json!({
                "type": provider,
                "identity_slug": "shared-reset",
                "access_token": "token",
                "refresh_token": "refresh",
                "project_id": "reset-project",
                "account_id": "account",
                "email": "reset@example.test",
                "expired": "2099-01-01T00:00:00Z",
                "id_token": "id",
                "last_refresh": "2026-01-01T00:00:00Z",
                "upstream_override": "http://127.0.0.1:18899"
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let config = GatewayConfig {
        auth_dir: auth_dir.clone(),
        config_path: auth_dir.join("config.yaml"),
        api_keys: ApiKeys::new(vec!["reset-test".to_string()]),
        auth_refresh_enabled: false,
        ..GatewayConfig::default()
    };
    mahoquot_gateway::management::settings::Settings {
        api_keys: vec!["reset-test".into()],
        remote_management: mahoquot_gateway::management::settings::RemoteManagement {
            secret_key: "reset-test".into(),
            ..Default::default()
        },
        auth_dir: auth_dir.to_string_lossy().into_owned(),
        ..Default::default()
    }
    .persist(&config.config_path)
    .unwrap();
    let state = Arc::new(AppState::new(&config).unwrap());
    assert_eq!(
        state.find_member("shared-reset").unwrap().kind(),
        ProviderKind::Antigravity
    );
    let codex = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == ProviderKind::Codex)
        .unwrap()
        .clone();
    assert_eq!(codex.id, "shared-reset");
    codex.set_usage(mahoquot_gateway::usage::AccountUsage {
        reset_credits_available: Some(0),
        credits_balance: Some(0.0),
        ..Default::default()
    });

    // When the real reset route resolves the shared id (no upstream needed).
    let response = mahoquot_gateway::routes::create_app(state)
        .oneshot(with_loopback_peer(
            Request::builder()
                .method("POST")
                .uri("/admin/accounts/shared-reset/reset")
                .header("X-Management-Key", "reset-test")
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    std::fs::remove_dir_all(auth_dir).unwrap();

    // Then Codex's empty banked-reset balance is reported, not unsupported provider.
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&body)
    );
}

#[test]
fn reset_credit_policy_retains_redeem_id() {
    assert_eq!(
        reset_attempt_policy(StatusCode::UNAUTHORIZED, false, "token expired"),
        ResetAttemptPolicy::RefreshAndRetry
    );
    assert_eq!(
        retain_redeem_request_id("redeem-first", "redeem-second"),
        "redeem-first"
    );
}

#[tokio::test]
async fn reset_credit_errors_are_truthful_and_distinct() {
    let auth_dir = unique_temp_dir("reset-distinct-errors");
    std::fs::write(
        auth_dir.join("codex-reset.json"),
        serde_json::to_vec(&serde_json::json!({
            "access_token": "token",
            "refresh_token": "refresh",
            "account_id": "account-1",
            "email": "reset@example.test",
            "expired": "2099-01-01T00:00:00Z",
            "id_token": "id",
            "last_refresh": "2026-01-01T00:00:00Z",
            "type": "plus"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        auth_dir.join("claude-plain.json"),
        serde_json::to_vec(&serde_json::json!({
            "type": "claude",
            "api_key": "sk-relay-static-key",
            "access_token": "token",
            "refresh_token": "refresh",
            "email": "claude@example.test",
            "expired": "2099-01-01T00:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
    let state = AppState::new(&GatewayConfig {
        auth_dir: auth_dir.clone(),
        config_path: auth_dir.join("config.yaml"),
        auth_refresh_enabled: false,
        ..GatewayConfig::default()
    })
    .unwrap();
    let codex_member = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Codex)
        .unwrap()
        .clone();
    let claude_member = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Claude)
        .unwrap()
        .clone();

    // A relay-keyed Claude account holds no Anthropic OAuth grant to spend.
    assert!(matches!(
        consume_reset_credit(&state, &claude_member).await,
        Err(mahoquot_gateway::quota::QuotaError::Unsupported)
    ));

    codex_member.set_usage(mahoquot_gateway::usage::AccountUsage {
        reset_credits_available: Some(0),
        ..Default::default()
    });
    assert!(matches!(
        consume_reset_credit(&state, &codex_member).await,
        Err(mahoquot_gateway::quota::QuotaError::NoCredit)
    ));
    std::fs::remove_dir_all(auth_dir).ok();
}

#[test]
fn reset_credit_no_credit_is_distinct() {
    assert_eq!(
        reset_attempt_policy(StatusCode::BAD_REQUEST, false, "no reset credits available"),
        ResetAttemptPolicy::NoCredit
    );
}

#[test]
fn reset_credit_other_failure_is_upstream_error() {
    assert_eq!(
        reset_attempt_policy(StatusCode::SERVICE_UNAVAILABLE, false, "offline"),
        ResetAttemptPolicy::Upstream
    );
}

#[test]
fn partial_header_updates_preserve_reset_credits_and_poll_freshness() {
    let auth_dir = unique_temp_dir("codex-partial-headers");
    std::fs::write(
        auth_dir.join("codex-plain.json"),
        common::create_auth_file_json(
            "quota-partial",
            "acc-123",
            "token",
            Some("http://127.0.0.1:18899"),
        ),
    )
    .unwrap();
    let state = AppState::new(&GatewayConfig {
        auth_dir: auth_dir.clone(),
        config_path: auth_dir.join("config.yaml"),
        auth_refresh_enabled: false,
        ..GatewayConfig::default()
    })
    .unwrap();
    let member = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Codex)
        .unwrap()
        .clone();

    // 1. Establish full baseline usage (simulating a full poll)
    member.set_usage(mahoquot_gateway::usage::AccountUsage {
        plan_type: Some("pro".to_string()),
        primary: mahoquot_gateway::usage::QuotaWindow {
            used_percent: Some(25.0),
            window_minutes: Some(300),
            reset_after_seconds: Some(12000),
            reset_at_unix: Some(1_800_012_000),
            limit_name: None,
        },
        reset_credits_available: Some(2),
        reset_credits: vec![mahoquot_gateway::usage::ResetCredit {
            id: None,
            granted_at_unix: Some(1_790_000_000),
            expires_at_unix: Some(1_792_000_000),
            status: Some("active".to_string()),
            label: None,
        }],
        refreshed_at_unix: Some(1_800_000_000),
        observed_at_unix: Some(1_800_000_000),
        refresh_status: Some("ok".to_string()),
        ..Default::default()
    });

    // 2. Partial header update arrives on a request
    let partial_header_usage = mahoquot_gateway::usage::AccountUsage {
        primary: mahoquot_gateway::usage::QuotaWindow {
            used_percent: Some(40.0),
            window_minutes: Some(300),
            reset_after_seconds: Some(11000),
            reset_at_unix: Some(1_800_012_000),
            limit_name: None,
        },
        observed_at_unix: Some(1_800_001_000),
        ..Default::default()
    };
    member.update_usage_from_headers(partial_header_usage);

    let snapshot = member.usage_snapshot();
    // Headers updated observed_at and primary used_percent:
    assert_eq!(snapshot.primary.used_percent, Some(40.0));
    assert_eq!(snapshot.observed_at_unix, Some(1_800_001_000));

    // Crucial: poll-only fields are preserved intact!
    assert_eq!(snapshot.reset_credits_available, Some(2));
    assert_eq!(snapshot.reset_credits.len(), 1);
    assert_eq!(snapshot.refreshed_at_unix, Some(1_800_000_000));
    assert_eq!(snapshot.refresh_status.as_deref(), Some("ok"));

    std::fs::remove_dir_all(auth_dir).ok();
}

#[test]
fn successful_snapshot_clears_absent_fields_and_header_update_merges_by_window() {
    use mahoquot_gateway::usage::{AccountUsage, QuotaWindow};

    let member = mahoquot_gateway::account::AccountMember::for_test_with_id(
        "quota-snapshot",
        mahoquot_gateway::account::ProviderAccount::Generic(
            mahoquot_gateway::account::GenericAccount {
                identity_slug: "quota-snapshot".to_string(),
                provider: "openai".to_string(),
                label: "test".to_string(),
                email: String::new(),
                adapter: "openai-chat".to_string(),
                base_url: "https://example.test".to_string(),
                api_key: "key".to_string(),
                auth_mode: "key".to_string(),
                refresh_token: String::new(),
                expired: String::new(),
                token_url: String::new(),
                client_id: String::new(),
                project_id: String::new(),
                models: Vec::new(),
                static_headers: Default::default(),
                disabled: false,
            },
        ),
    );
    member.record_quota_refresh_failure("old error");
    member.set_usage(AccountUsage {
        refreshed_at_unix: Some(1000),
        last_refresh_error: Some("old error".into()),
        refresh_status: Some("ok".into()),
        groups: vec![mahoquot_gateway::usage::QuotaGroup {
            models: Some("old-model".into()),
            ..Default::default()
        }],
        model_availability: Some(Default::default()),
        ..Default::default()
    });
    member.set_usage(AccountUsage {
        refreshed_at_unix: Some(1100),
        refresh_status: Some("ok".into()),
        ..Default::default()
    });
    let snapshot = member.usage_snapshot_at(1100);
    assert_eq!(snapshot.last_refresh_error, None);
    assert!(snapshot.groups.is_empty());
    assert_eq!(snapshot.model_availability, None);

    let mut windows = AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(10.0),
            window_minutes: Some(300),
            reset_at_unix: Some(2000),
            ..Default::default()
        },
        ..Default::default()
    };
    windows.apply_header_update(AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(45.0),
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(windows.primary.used_percent, Some(45.0));
    assert_eq!(windows.primary.window_minutes, Some(300));
    assert_eq!(windows.primary.reset_at_unix, Some(2000));
    windows.apply_header_update(AccountUsage {
        secondary: QuotaWindow {
            used_percent: Some(5.0),
            window_minutes: Some(10080),
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(windows.primary.window_minutes, Some(300));
    assert_eq!(windows.secondary.window_minutes, Some(10080));

    let mut short_only = AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(20.0),
            window_minutes: Some(300),
            ..Default::default()
        },
        ..Default::default()
    };
    short_only.apply_header_update(AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(60.0),
            window_minutes: Some(10080),
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(short_only.primary.window_minutes, Some(300));
    assert_eq!(short_only.primary.used_percent, Some(20.0));
    assert_eq!(short_only.secondary.window_minutes, Some(10080));
    assert_eq!(short_only.secondary.used_percent, Some(60.0));
}

#[test]
fn quota_snapshot_age_marks_only_successful_snapshot_stale() {
    let member = mahoquot_gateway::account::AccountMember::for_test_with_id(
        "quota-age",
        mahoquot_gateway::account::ProviderAccount::Generic(
            mahoquot_gateway::account::GenericAccount {
                identity_slug: "quota-age".to_string(),
                provider: "openai".to_string(),
                label: "test".to_string(),
                email: String::new(),
                adapter: "openai-chat".to_string(),
                base_url: "https://example.test".to_string(),
                api_key: "key".to_string(),
                auth_mode: "key".to_string(),
                refresh_token: String::new(),
                expired: String::new(),
                token_url: String::new(),
                client_id: String::new(),
                project_id: String::new(),
                models: Vec::new(),
                static_headers: Default::default(),
                disabled: false,
            },
        ),
    );
    member.set_usage(mahoquot_gateway::usage::AccountUsage {
        refreshed_at_unix: Some(1000),
        refresh_status: Some("ok".into()),
        ..Default::default()
    });
    assert_eq!(
        member.usage_snapshot_at(1360).refresh_status.as_deref(),
        Some("ok")
    );
    assert_eq!(
        member.usage_snapshot_at(1361).refresh_status.as_deref(),
        Some("stale")
    );
    member.record_quota_refresh_failure("429");
    assert_eq!(
        member.usage_snapshot_at(2000).refresh_status.as_deref(),
        Some("error")
    );
}

#[test]
fn quota_refresh_failure_records_error_without_discarding_last_valid_snapshot() {
    let auth_dir = unique_temp_dir("codex-refresh-failure");
    std::fs::write(
        auth_dir.join("codex-plain.json"),
        common::create_auth_file_json(
            "quota-failure",
            "acc-123",
            "token",
            Some("http://127.0.0.1:18899"),
        ),
    )
    .unwrap();
    let state = AppState::new(&GatewayConfig {
        auth_dir: auth_dir.clone(),
        config_path: auth_dir.join("config.yaml"),
        auth_refresh_enabled: false,
        ..GatewayConfig::default()
    })
    .unwrap();
    let member = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == mahoquot_gateway::account::ProviderKind::Codex)
        .unwrap()
        .clone();

    member.set_usage(mahoquot_gateway::usage::AccountUsage {
        plan_type: Some("plus".to_string()),
        primary: mahoquot_gateway::usage::QuotaWindow {
            used_percent: Some(30.0),
            window_minutes: Some(300),
            ..Default::default()
        },
        reset_credits_available: Some(1),
        refreshed_at_unix: Some(1_790_000_000),
        refresh_status: Some("ok".to_string()),
        ..Default::default()
    });

    // Simulate poll error
    member.record_quota_refresh_failure("Rate limited (429)");

    let snapshot = member.usage_snapshot();
    // Error recorded:
    assert_eq!(
        snapshot.last_refresh_error.as_deref(),
        Some("Rate limited (429)")
    );
    assert_eq!(snapshot.refresh_status.as_deref(), Some("error"));

    // Previous valid snapshot preserved:
    assert_eq!(snapshot.primary.used_percent, Some(30.0));
    assert_eq!(snapshot.reset_credits_available, Some(1));
    assert_eq!(snapshot.refreshed_at_unix, Some(1_790_000_000));
    assert_eq!(snapshot.plan_type.as_deref(), Some("plus"));

    std::fs::remove_dir_all(auth_dir).ok();
}

/// Cursor reports the auto and named pools separately. A live ultra account can sit at 3%
/// total while its named pool is fully spent, which is why `cursor/auto` answers and
/// `cursor/claude-opus-5.5` is rejected. The total must not hide that split.
#[test]
fn cursor_quota_separates_auto_and_named_pools() {
    let usage = parse_cursor_usage_summary(
        &serde_json::json!({
            "membershipType": "ultra",
            "billingCycleEnd": "2026-11-16T16:48:30Z",
            "individualUsage": {
                "plan": {
                    "enabled": true,
                    "used": 10258,
                    "limit": 40000,
                    "remaining": 29742,
                    "autoPercentUsed": 0.07666666666666667,
                    "apiPercentUsed": 100,
                    "totalPercentUsed": 3.309032258064516
                },
                "onDemand": { "enabled": false }
            }
        }),
        1_800_000_000,
    );
    let buckets = &usage.groups[0].buckets;
    let by_name = |name: &str| {
        buckets
            .iter()
            .find(|bucket| bucket.display_name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing {name} bucket"))
            .used_percent
    };
    assert_eq!(by_name("Named"), Some(100.0));
    assert_eq!(by_name("Auto"), Some(0.08));
    assert_eq!(by_name("Plan"), Some(25.64));
}

/// Serves the three Anthropic verbs a Claude reset needs, so the whole claim
/// path runs against a local mock instead of the live upstream.
#[derive(Clone, Default)]
struct ClaudeResetMock {
    claims: Arc<Mutex<Vec<(String, String, String)>>>,
    claim_status: StatusCode,
    claim_body: &'static str,
}

async fn claude_reset_mock(
    claim_status: StatusCode,
    claim_body: &'static str,
) -> (String, ClaudeResetMock, tokio::task::JoinHandle<()>) {
    let mock_state = ClaudeResetMock {
        claim_status,
        claim_body,
        ..Default::default()
    };
    let claims = Arc::clone(&mock_state.claims);
    let mock = Router::new()
        .route(
            "/api/oauth/profile",
            get(|| async {
                axum::Json(serde_json::json!({"organization": {"uuid": "org-uuid-live"}}))
            }),
        )
        .route(
            "/api/oauth/usage",
            get(|| async {
                axum::Json(serde_json::json!({"cedar_ember": {
                    "eligible": true,
                    "grants": [{
                        "id": "full-reset-2611",
                        "label": "One full limit reset (November 2026)",
                        "resets_left": 1,
                        "ends_at": "2027-12-10T22:00:00+00:00",
                        "paused": false
                    }],
                    "next_grant_id": "full-reset-2611"
                }}))
            }),
        )
        .route(
            "/api/organizations/{org}/reset_rate_limits",
            post(
                |State(state): State<ClaudeResetMock>,
                 axum::extract::Path(org): axum::extract::Path<String>,
                 body: String| async move {
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    state.claims.lock().unwrap().push((
                        org,
                        parsed["grant_id"].as_str().unwrap_or_default().to_string(),
                        parsed["request_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    ));
                    (state.claim_status, state.claim_body)
                },
            ),
        )
        .with_state(mock_state);

    let mut listener = None;
    for port in 18840..=18899 {
        if let Ok(bound) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            listener = Some(bound);
            break;
        }
    }
    let listener = listener.expect("reserved test port range 18840-18899 is exhausted");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    (
        base,
        ClaudeResetMock {
            claims,
            ..Default::default()
        },
        handle,
    )
}

/// Build an OAuth Claude account pointed at `base`, optionally pre-banked.
async fn claude_member_at(base: &str, credits: Option<i64>) -> (Arc<AppState>, std::path::PathBuf) {
    let auth_dir = unique_temp_dir("claude-reset");
    std::fs::write(
        auth_dir.join("claude-oauth.json"),
        serde_json::to_vec(&serde_json::json!({
            "type": "claude",
            "access_token": "oauth-token",
            "refresh_token": "refresh",
            "email": "claude@example.test",
            "expired": "2099-01-01T00:00:00Z",
            "upstream_override": base
        }))
        .unwrap(),
    )
    .unwrap();
    let state = Arc::new(
        AppState::new(&GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        })
        .unwrap(),
    );
    if let Some(count) = credits {
        let member = claude_oauth_member(&state);
        member.set_usage(mahoquot_gateway::usage::AccountUsage {
            reset_credits_available: Some(count),
            ..Default::default()
        });
    }
    (state, auth_dir)
}

fn claude_oauth_member(
    state: &Arc<AppState>,
) -> std::sync::Arc<mahoquot_gateway::account::AccountMember> {
    state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.kind() == ProviderKind::Claude)
        .expect("claude oauth member")
        .clone()
}

#[tokio::test]
async fn claude_reset_success_posts_the_offer_grant_to_the_profile_org() {
    let (base, mock, handle) = claude_reset_mock(
        StatusCode::OK,
        r#"{"result":"reset","cleared":["five_hour","seven_day"]}"#,
    )
    .await;
    let (state, auth_dir) = claude_member_at(&base, Some(1)).await;
    let member = claude_oauth_member(&state);

    consume_reset_credit(&state, &member).await.unwrap();

    let claims = mock.claims.lock().unwrap();
    assert_eq!(claims.len(), 1, "one grant is claimed once");
    // The org comes from the profile, the grant from the offer: neither is
    // guessed from the local auth file.
    assert_eq!(claims[0].0, "org-uuid-live");
    assert_eq!(claims[0].1, "full-reset-2611");
    assert!(!claims[0].2.is_empty(), "a request id is always sent");
    drop(claims);
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn claude_reset_throttle_is_rate_limited_not_an_empty_bank() {
    let (base, _mock, handle) = claude_reset_mock(StatusCode::TOO_MANY_REQUESTS, "").await;
    let (state, auth_dir) = claude_member_at(&base, Some(1)).await;
    let member = claude_oauth_member(&state);

    // A 429 says the verb was throttled, not that the grant is gone: reporting
    // NoCredit would answer 409 "no resets" and tell the user to stop retrying.
    let error = consume_reset_credit(&state, &member).await.unwrap_err();
    assert!(
        matches!(error, QuotaError::RateLimited),
        "expected RateLimited, got {error:?}"
    );
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn claude_reset_refusal_is_reported_with_its_own_reason() {
    let (base, _mock, handle) = claude_reset_mock(
        StatusCode::OK,
        r#"{"result":"not_limited","reason":"not_next_grant"}"#,
    )
    .await;
    let (state, auth_dir) = claude_member_at(&base, Some(1)).await;
    let member = claude_oauth_member(&state);

    // A 200 carrying a refusal verdict must never be read as a spent reset.
    let error = consume_reset_credit(&state, &member).await.unwrap_err();
    match &error {
        QuotaError::Rejected(message) => {
            assert!(message.contains("not_limited"), "{message}");
            assert!(message.contains("not_next_grant"), "{message}");
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn claude_reset_uses_cached_org_and_offer_without_hitting_throttled_usage() {
    let claims: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let claims_clone = Arc::clone(&claims);
    let mock = Router::new()
        .route(
            "/api/oauth/profile",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "profile throttled") }),
        )
        .route(
            "/api/oauth/usage",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "usage throttled") }),
        )
        .route(
            "/api/organizations/{org}/reset_rate_limits",
            post(
                move |axum::extract::Path(org): axum::extract::Path<String>, body: String| {
                    let claims_clone = Arc::clone(&claims_clone);
                    async move {
                        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                        claims_clone.lock().unwrap().push((
                            org,
                            parsed["grant_id"].as_str().unwrap_or_default().to_string(),
                            parsed["request_id"].as_str().unwrap_or_default().to_string(),
                        ));
                        (
                            StatusCode::OK,
                            r#"{"result":"reset","cleared":["five_hour"]}"#,
                        )
                    }
                },
            ),
        );
    let mut listener = None;
    for port in 18840..=18899 {
        if let Ok(bound) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            listener = Some(bound);
            break;
        }
    }
    let listener = listener.expect("reserved test port range 18840-18899 is exhausted");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let (state, auth_dir) = claude_member_at(&base, Some(2)).await;
    let member = claude_oauth_member(&state);
    member.set_claude_organization_uuid(Some("org-cached".to_string()));
    member.set_claude_reset_offer(Some(mahoquot_gateway::usage::CedarEmberStatus {
        eligible: Some(true),
        ineligible_reason: None,
        grants: vec![mahoquot_gateway::usage::CedarEmberGrant {
            id: Some("cached-grant-1".to_string()),
            label: Some("Cached full reset".to_string()),
            resets_left: Some(1),
            resets_total: Some(1),
            starts_at: None,
            ends_at: Some("2027-12-10T22:00:00+00:00".to_string()),
            paused: Some(false),
            usable_now: Some(true),
        }],
        next_grant_id: Some("cached-grant-1".to_string()),
    }));

    consume_reset_credit(&state, &member).await.unwrap();

    let recorded = claims.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "org-cached");
    assert_eq!(recorded[0].1, "cached-grant-1");
    drop(recorded);
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn claude_reset_explicit_grant_id_claims_selected_grant_without_usage_call() {
    let claims: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let claims_clone = Arc::clone(&claims);
    let mock = Router::new()
        .route(
            "/api/oauth/profile",
            get(|| async {
                axum::Json(serde_json::json!({"organization": {"uuid": "org-uuid-live"}}))
            }),
        )
        .route(
            "/api/oauth/usage",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "usage throttled") }),
        )
        .route(
            "/api/organizations/{org}/reset_rate_limits",
            post(
                move |axum::extract::Path(org): axum::extract::Path<String>, body: String| {
                    let claims_clone = Arc::clone(&claims_clone);
                    async move {
                        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                        claims_clone.lock().unwrap().push((
                            org,
                            parsed["grant_id"].as_str().unwrap_or_default().to_string(),
                            parsed["request_id"].as_str().unwrap_or_default().to_string(),
                        ));
                        (
                            StatusCode::OK,
                            r#"{"result":"reset","cleared":["five_hour"]}"#,
                        )
                    }
                },
            ),
        );
    let mut listener = None;
    for port in 18840..=18899 {
        if let Ok(bound) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            listener = Some(bound);
            break;
        }
    }
    let listener = listener.expect("reserved test port range 18840-18899 is exhausted");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let (state, auth_dir) = claude_member_at(&base, Some(2)).await;
    let member = claude_oauth_member(&state);

    mahoquot_gateway::quota::consume_reset_credit_with_grant(
        &state,
        &member,
        Some("opus-launch-2612"),
    )
    .await
    .unwrap();

    let recorded = claims.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "org-uuid-live");
    assert_eq!(recorded[0].1, "opus-launch-2612");
    drop(recorded);
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}

#[tokio::test]
async fn claude_reset_429_preserves_upstream_detail_and_maps_to_too_many_requests() {
    let (base, _mock, handle) = claude_reset_mock(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"message":"rate limit exceeded"}}"#,
    )
    .await;
    let (state, auth_dir) = claude_member_at(&base, Some(1)).await;
    let member = claude_oauth_member(&state);

    let error = consume_reset_credit(&state, &member).await.unwrap_err();
    assert_eq!(
        mahoquot_gateway::quota::reset_error_status(&error),
        reqwest::StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        error.to_string().contains("rate limit exceeded"),
        "expected detail in error message, got: {error}"
    );
    handle.abort();
    std::fs::remove_dir_all(auth_dir).ok();
}
