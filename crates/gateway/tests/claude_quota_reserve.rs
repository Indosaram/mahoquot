mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use common::unique_temp_dir;
use http_body_util::BodyExt;
use mahoquot_gateway::config::GatewayConfig;
use mahoquot_gateway::management::settings::Settings;
use mahoquot_gateway::management::store::v8_config::Mutation;
use mahoquot_gateway::routes::create_app;
use mahoquot_gateway::state::AppState;
use mahoquot_gateway::usage::{AccountUsage, QuotaWindow};
use mahoquot_types::Strategy;
use tower::ServiceExt;

const MODEL: &str = "claude-sonnet-4-5-20250929";
const OK_MESSAGE: &str = r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
const HOUR: i64 = 3_600;

#[derive(Clone, Default)]
struct Upstream {
    tokens: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    fn take_tokens(&self) -> Vec<String> {
        std::mem::take(&mut *self.tokens.lock().unwrap())
    }
}

struct Fixture {
    dir: std::path::PathBuf,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new(prefix: &str) -> Self {
        Self {
            dir: unique_temp_dir(prefix),
            servers: Vec::new(),
        }
    }

    async fn upstream(&mut self) -> (String, Upstream) {
        let upstream = Upstream::default();
        let handle = upstream.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap| {
                let upstream = handle.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    upstream.tokens.lock().unwrap().push(auth);
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        OK_MESSAGE,
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        self.servers.push(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));
        (url, upstream)
    }

    fn write_oauth_file(&self, filename: &str, email: &str, token: &str, upstream: &str) {
        write_claude_credential(&self.dir, filename, email, token, upstream);
    }

    fn state_with_config(&self, yaml: &str) -> Arc<AppState> {
        let config_path = self.dir.join("config.yaml");
        std::fs::write(&config_path, yaml).unwrap();
        Arc::new(
            AppState::new(&GatewayConfig {
                auth_dir: self.dir.clone(),
                config_path,
                auth_refresh_enabled: false,
                max_failover: 3,
                strategy: Strategy::FillFirst,
                usage_poll_secs: 120,
                port: 0,
                ..GatewayConfig::default()
            })
            .expect("state"),
        )
    }
}

fn write_claude_credential(dir: &Path, filename: &str, email: &str, token: &str, upstream: &str) {
    let credential = serde_json::json!({
        "type": "claude",
        "identity_slug": "",
        "email": email,
        "access_token": token,
        "refresh_token": format!("refresh-{token}"),
        "expired": "2099-01-01T00:00:00Z",
        "upstream_override": upstream,
    });
    std::fs::write(dir.join(filename), credential.to_string()).unwrap();
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn set_account_windows(
    state: &AppState,
    email: &str,
    five_hour: (f64, i64),
    weekly: (f64, i64),
    now: i64,
) {
    let pool = state.pool.load();
    let member = pool
        .members
        .iter()
        .find(|m| m.email().as_deref() == Some(email))
        .unwrap_or_else(|| panic!("missing member for {email}"));
    member.set_usage(AccountUsage {
        primary: QuotaWindow {
            used_percent: Some(five_hour.0),
            window_minutes: Some(300),
            reset_at_unix: Some(five_hour.1),
            limit_name: Some("Session".to_string()),
            ..Default::default()
        },
        secondary: QuotaWindow {
            used_percent: Some(weekly.0),
            window_minutes: Some(10_080),
            reset_at_unix: Some(weekly.1),
            limit_name: Some("Weekly".to_string()),
            ..Default::default()
        },
        observed_at_unix: Some(now),
        ..Default::default()
    });
}

async fn send_with_session(state: &Arc<AppState>, session: &str) -> StatusCode {
    let body = serde_json::json!({
        "model": MODEL,
        "max_tokens": 16,
        "stream": false,
        "messages": [{"role": "user", "content": "ping"}],
    });
    let request = Request::post("/v1/messages")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", session)
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = create_app(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let _ = response.into_body().collect().await.unwrap();
    status
}

#[tokio::test]
async fn email_keyed_reserve_protects_thirty_percent_and_drains_in_two_stages_before_reset() {
    let mut fx = Fixture::new("claude-quota-reserve-e2e");
    let (url, upstream) = fx.upstream().await;
    fx.write_oauth_file(
        "claude-alex_mahobrowser.com.json",
        "alex@mahobrowser.com",
        "token-alex",
        &url,
    );
    fx.write_oauth_file(
        "claude-riley_noveling.dev.json",
        "riley@noveling.dev",
        "token-riley",
        &url,
    );

    let state = fx.state_with_config(
        r#"
logging-to-file: false
claude-quota-reserves:
  alex@mahobrowser.com:
    reserve-five-hour-percent: 30
    reserve-weekly-percent: 30
    weekly-drain-lead-hours: 30
    final-full-drain-lead-hours: 3
"#,
    );

    let now = now_unix();
    set_account_windows(
        &state,
        "riley@noveling.dev",
        (10.0, now + 4 * HOUR),
        (20.0, now + 140 * HOUR),
        now,
    );

    assert_eq!(send_with_session(&state, "unpolled-check").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-riley"],
        "reserved account without an initial usage reading fails closed"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (35.0, now + 3 * HOUR),
        (50.0, now + 96 * HOUR),
        now,
    );
    state.claude_reset_order.invalidate();
    assert_eq!(send_with_session(&state, "bound-alex").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-alex"],
        "alex leads by sooner weekly reset while under 70% on both windows"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (65.0, now + 3 * HOUR),
        (55.0, now + 96 * HOUR),
        now,
    );
    assert_eq!(send_with_session(&state, "bound-alex").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-alex"],
        "already-bound session keeps warm prompt cache between 60% and 70%"
    );
    assert_eq!(send_with_session(&state, "fresh-session").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-riley"],
        "new session avoids binding to alex with <10% headroom before its 70% ceiling"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (70.0, now + 3 * HOUR),
        (55.0, now + 96 * HOUR),
        now,
    );
    assert_eq!(send_with_session(&state, "bound-alex").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-riley"],
        "hitting 70% 5-hour cap evicts even the bound session to preserve 30%"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (20.0, now + 3 * HOUR),
        (72.0, now + 96 * HOUR),
        now,
    );
    assert_eq!(send_with_session(&state, "weekly-hold").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-riley"],
        "hitting 70% weekly cap holds routing when reset is 96h away"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (25.0, now + 3 * HOUR),
        (74.0, now + 24 * HOUR),
        now,
    );
    state.claude_reset_order.invalidate();
    assert_eq!(send_with_session(&state, "stage-one-drain").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-alex"],
        "Stage 1 (24h before reset -> 80% weekly ceiling) reactivates alex to drain"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (70.0, now + 3 * HOUR),
        (74.0, now + 24 * HOUR),
        now,
    );
    assert_eq!(send_with_session(&state, "stage-one-drain").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-riley"],
        "Stage 1 still stops at 70% 5-hour usage so 30% 5h capacity stays available"
    );

    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (85.0, now + 3 * HOUR),
        (94.0, now + 2 * HOUR),
        now,
    );
    state.claude_reset_order.invalidate();
    assert_eq!(send_with_session(&state, "stage-two-final").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-alex"],
        "Stage 2 (within final 3h before weekly reset) releases both windows to 100%"
    );

    let stats = serde_json::to_value(state.get_stats()).unwrap();
    let alex_stats = stats["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude-alex_mahobrowser.com")
        .expect("alex stats");
    assert_eq!(
        alex_stats["claude"]["quota_reserve"]["phase"],
        "final_full_drain"
    );
    assert_eq!(alex_stats["claude"]["quota_reserve"]["held"], false);
}

#[tokio::test]
async fn suspended_reserve_releases_routing_until_deadline_and_keeps_policy() {
    let mut fx = Fixture::new("claude-quota-reserve-suspend-e2e");
    let (url, upstream) = fx.upstream().await;
    fx.write_oauth_file(
        "claude-alex_mahobrowser.com.json",
        "alex@mahobrowser.com",
        "token-alex",
        &url,
    );
    fx.write_oauth_file(
        "claude-riley_noveling.dev.json",
        "riley@noveling.dev",
        "token-riley",
        &url,
    );
    let now = now_unix();
    let state = fx.state_with_config(&format!(
        r#"
logging-to-file: false
claude-quota-reserves:
  alex@mahobrowser.com:
    reserve-five-hour-percent: 30
    reserve-weekly-percent: 30
    weekly-drain-lead-hours: 30
    final-full-drain-lead-hours: 3
    suspended-until: {}
"#,
        now + HOUR
    ));

    // Both accounts hold normal windows; alex would lead on reset order but the
    // policy is suspended, so suspended alex is still selectable and leads.
    set_account_windows(
        &state,
        "alex@mahobrowser.com",
        (50.0, now + 3 * HOUR),
        (95.0, now + 96 * HOUR),
        now,
    );
    set_account_windows(
        &state,
        "riley@noveling.dev",
        (10.0, now + 4 * HOUR),
        (20.0, now + 140 * HOUR),
        now,
    );
    state.claude_reset_order.invalidate();
    assert_eq!(send_with_session(&state, "suspended").await, StatusCode::OK);
    assert_eq!(
        upstream.take_tokens(),
        vec!["Bearer token-alex"],
        "a suspended policy releases the account even past its weekly ceiling"
    );

    let stats = serde_json::to_value(state.get_stats()).unwrap();
    let alex_stats = stats["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude-alex_mahobrowser.com")
        .expect("alex stats");
    assert_eq!(
        alex_stats["claude"]["quota_reserve"]["phase"],
        "suspended"
    );
    assert_eq!(alex_stats["claude"]["quota_reserve"]["held"], false);

    // A past deadline expires the release without any further write: the
    // policy is still present and holds again.
    let expired = fx.state_with_config(&format!(
        r#"
logging-to-file: false
claude-quota-reserves:
  alex@mahobrowser.com:
    reserve-five-hour-percent: 30
    reserve-weekly-percent: 30
    weekly-drain-lead-hours: 30
    final-full-drain-lead-hours: 3
    suspended-until: {}
"#,
        now - 60
    ));
    set_account_windows(
        &expired,
        "alex@mahobrowser.com",
        (50.0, now + 3 * HOUR),
        (95.0, now + 96 * HOUR),
        now,
    );
    let policy = Settings::load(&fx.dir.join("config.yaml"))
        .expect("reload")
        .claude_quota_reserves
        .get("alex@mahobrowser.com")
        .cloned()
        .expect("policy still present after deadline");
    assert_eq!(policy.reserve_weekly_percent, 30.0);
    let member = {
        let pool = expired.pool.load();
        pool.members
            .iter()
            .find(|m| m.email().as_deref() == Some("alex@mahobrowser.com"))
            .expect("alex member")
            .clone()
    };
    assert!(
        mahoquot_gateway::claude_quota_reserve::is_held_by_reserve(
            &member,
            &expired.settings.current().claude_quota_reserves,
            now,
        ),
        "an expired suspension holds again at the weekly ceiling"
    );
}

#[tokio::test]
async fn v8_settings_round_trip_preserves_and_validates_claude_quota_reserves() {
    let fx = Fixture::new("claude-quota-reserve-v8");
    let state = fx.state_with_config(
        r#"
logging-to-file: false
claude-quota-reserves:
  alex@mahobrowser.com:
    reserve-five-hour-percent: 30
    reserve-weekly-percent: 30
    weekly-drain-lead-hours: 30
    final-full-drain-lead-hours: 3
"#,
    );

    state
        .settings
        .mutate_v8(
            "requests/proxy-url",
            Mutation::Put,
            Some(serde_json::json!("http://127.0.0.1:18842")),
            false,
            None,
        )
        .expect("unrelated v8 mutation preserves claude-quota-reserves");

    let reloaded = Settings::load(&fx.dir.join("config.yaml")).expect("reload");
    let policy = reloaded
        .claude_quota_reserves
        .get("alex@mahobrowser.com")
        .expect("preserved policy");
    assert_eq!(policy.reserve_five_hour_percent, 30.0);
    assert_eq!(policy.reserve_weekly_percent, 30.0);
    assert_eq!(policy.weekly_drain_lead_hours, 30.0);
    assert_eq!(policy.final_full_drain_lead_hours, 3.0);

    state
        .settings
        .mutate_v8(
            "claude-quota-reserves",
            Mutation::Put,
            Some(serde_json::json!({
                "alex@mahobrowser.com": {
                    "reserve-five-hour-percent": 25.0,
                    "reserve-weekly-percent": 30.0,
                    "weekly-drain-lead-hours": 24.0,
                    "final-full-drain-lead-hours": 2.0
                }
            })),
            false,
            None,
        )
        .expect("direct v8 mutation updates claude-quota-reserves");
    let updated = Settings::load(&fx.dir.join("config.yaml")).expect("reload updated");
    assert_eq!(
        updated.claude_quota_reserves["alex@mahobrowser.com"].reserve_five_hour_percent,
        25.0
    );

    let invalid = state.settings.mutate_v8(
        "claude-quota-reserves",
        Mutation::Put,
        Some(serde_json::json!({
            "alex@mahobrowser.com": {
                "reserve-five-hour-percent": 150.0
            }
        })),
        false,
        None,
    );
    assert!(invalid.is_err(), "out-of-range reserve percentage must be rejected");
}
