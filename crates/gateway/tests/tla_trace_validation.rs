#![cfg(feature = "tla-trace")]

use std::io::Write;
use std::sync::Arc;

use mahoquot_gateway::inbound::AuthIdentity;
use mahoquot_gateway::management::settings::ScopedApiKey;
use mahoquot_gateway::monitor::MonitorState;

#[test]
fn emit_egress_relay_trace() {
    let trace_path = std::env::var("MAHOQUOT_TLA_TRACE_EGRESS")
        .unwrap_or_else(|_| "../../formal/evidence/EgressRelay.trace.ndjson".to_string());
    let _ = std::fs::remove_file(&trace_path);
    std::env::set_var("MAHOQUOT_TLA_TRACE", &trace_path);

    let monitor = Arc::new(MonitorState::default());
    {
        let g1 = monitor.track_in_flight();
        let g2 = monitor.track_in_flight();
        assert_eq!(monitor.in_flight(), 2);
        drop(g1); // simulates early cancel / timeout
        assert_eq!(monitor.in_flight(), 1);
        drop(g2); // simulates normal stream completion
    }
    assert_eq!(monitor.in_flight(), 0);
}

#[test]
fn emit_auth_gate_trace() {
    let trace_path = std::env::var("MAHOQUOT_TLA_TRACE_AUTH")
        .unwrap_or_else(|_| "../../formal/evidence/AuthGate.trace.ndjson".to_string());
    let _ = std::fs::remove_file(&trace_path);

    let active_key = Arc::new(ScopedApiKey {
        id: "sk1".into(),
        name: "test".into(),
        key_identifier: "id1".into(),
        key_prefix: "mq-sh-...".into(),
        raw_key: None,
        allowed_providers: vec![],
        allowed_accounts: vec![],
        allowed_models: vec!["m1".into()],
        token_limit: 100,
        token_used: 0,
        is_active: true,
        created_at_ms: 0,
        expires_at_ms: Some(1000),
    });
    let id_scoped = AuthIdentity::Scoped(Arc::clone(&active_key));

    let mut revoked = (*active_key).clone();
    revoked.is_active = false;

    let events = vec![
        format!(
            "{{\"event\":\"AuthCheck\",\"kind\":\"Scoped\",\"target\":\"Management\",\"usable\":{},\"admitted\":{}}}",
            active_key.is_usable_at(500),
            id_scoped.may_manage()
        ),
        format!(
            "{{\"event\":\"AuthCheck\",\"kind\":\"Scoped\",\"target\":\"AllowedModel\",\"usable\":{},\"admitted\":{}}}",
            active_key.is_usable_at(500),
            active_key.is_usable_at(500) && active_key.allowed_models.iter().any(|m| m == "m1")
        ),
        format!(
            "{{\"event\":\"AuthCheck\",\"kind\":\"Scoped\",\"target\":\"DisallowedModel\",\"usable\":{},\"admitted\":{}}}",
            active_key.is_usable_at(500),
            active_key.is_usable_at(500) && active_key.allowed_models.iter().any(|m| m == "m2")
        ),
        format!(
            "{{\"event\":\"AuthCheck\",\"kind\":\"Scoped\",\"target\":\"AllowedModel\",\"usable\":{},\"admitted\":{}}}",
            active_key.is_usable_at(1000),
            active_key.is_usable_at(1000)
        ),
        format!(
            "{{\"event\":\"AuthCheck\",\"kind\":\"Scoped\",\"target\":\"AllowedModel\",\"usable\":{},\"admitted\":{}}}",
            revoked.is_usable_at(500),
            revoked.is_usable_at(500)
        ),
    ];

    let mut f = std::fs::File::create(&trace_path).unwrap();
    for e in events {
        writeln!(f, "{e}").unwrap();
    }
}
