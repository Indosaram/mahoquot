//! Regression test for F-003: when no master `api_keys` are configured, a
//! revoked or expired scoped API key must be rejected (`None`) instead of
//! falling through to `AuthIdentity::Master`.

mod common;

use std::sync::Arc;

use common::unique_temp_dir;
use mahoquot_gateway::inbound::{ApiKeys, AuthIdentity};
use mahoquot_gateway::management::settings::{ScopedApiKey, Settings};
use mahoquot_gateway::management::store::SettingsStore;
use mahoquot_gateway::request_history::stable_key_identifier;

fn build_api_keys(label: &str, raw_key: &str, is_active: bool, expires_at_ms: Option<i64>) -> ApiKeys {
    let dir = unique_temp_dir(&format!("f003-{label}"));
    let config_path = dir.join("config.yaml");
    let settings = Settings {
        api_keys: Vec::new(),
        scoped_api_keys: vec![ScopedApiKey {
            id: format!("shk_{label}"),
            name: label.to_string(),
            key_identifier: stable_key_identifier(raw_key),
            key_prefix: "mq-sh-test".to_string(),
            raw_key: None,
            allowed_providers: Vec::new(),
            allowed_accounts: Vec::new(),
            allowed_models: Vec::new(),
            token_limit: 0,
            token_used: 0,
            is_active,
            created_at_ms: 0,
            expires_at_ms,
        }],
        ..Settings::default()
    };
    let store = Arc::new(SettingsStore::new(settings, config_path));
    ApiKeys::with_live_settings(store, ApiKeys::new(Vec::new()))
}

#[test]
fn active_scoped_key_without_master_keys_resolves_as_scoped() {
    let raw = "mq-sh-active-f003-test";
    let keys = build_api_keys("active", raw, true, None);

    let identity = keys.authorizes(Some(raw));
    assert!(
        matches!(identity, Some(AuthIdentity::Scoped(_))),
        "expected Some(AuthIdentity::Scoped(_)), got {identity:?}"
    );
    assert!(!identity.unwrap().may_manage());
}

#[test]
fn revoked_scoped_key_without_master_keys_is_rejected() {
    let raw = "mq-sh-revoked-f003-test";
    let keys = build_api_keys("revoked", raw, false, None);

    let identity = keys.authorizes(Some(raw));
    assert!(
        identity.is_none(),
        "revoked scoped key must be rejected (None), got {identity:?}"
    );
}

#[test]
fn expired_scoped_key_without_master_keys_is_rejected() {
    let raw = "mq-sh-expired-f003-test";
    let keys = build_api_keys("expired", raw, true, Some(1));

    let identity = keys.authorizes(Some(raw));
    assert!(
        identity.is_none(),
        "expired scoped key must be rejected (None), got {identity:?}"
    );
}

#[test]
fn open_gateway_without_presented_key_still_allows_master() {
    let raw = "mq-sh-open-f003-test";
    let keys = build_api_keys("open", raw, false, None);

    let identity = keys.authorizes(None);
    assert!(
        matches!(identity, Some(AuthIdentity::Master)),
        "open gateway with no presented key must still allow Master, got {identity:?}"
    );
}
