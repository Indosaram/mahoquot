#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ProviderKeyEntry {
    Key(String),
    Config(ProviderKeyConfig),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProviderKeyConfig {
    #[serde(rename = "api-key", default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(
        rename = "api-key-entries",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub api_key_entries: Vec<ProviderKeyEntry>,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

impl ProviderKeyEntry {
    pub fn matches_key(&self, key: &str) -> bool {
        match self {
            Self::Key(k) => k == key,
            Self::Config(c) => {
                c.api_key == key || c.api_key_entries.iter().any(|e| e.matches_key(key))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PayloadContext<'a> {
    pub model: &'a str,
    pub requested_model: &'a str,
    pub protocol: &'a str,
    pub from_protocol: &'a str,
    pub headers: &'a axum::http::HeaderMap,
    pub original: &'a serde_json::Value,
}

impl PassthroughSettings {
    pub fn validate(&self) -> Result<(), String> {
        for kind in [
            "default",
            "default-raw",
            "override",
            "override-raw",
            "filter",
        ] {
            let Some(rules) = self.extra.get(kind) else {
                continue;
            };
            let rules = rules
                .as_array()
                .ok_or_else(|| format!("payload.{kind} must be an array"))?;
            for (index, rule) in rules.iter().enumerate() {
                let object = rule
                    .as_object()
                    .ok_or_else(|| format!("payload.{kind}[{index}] must be an object"))?;
                if let Some(params) = object.get("params") {
                    if params.is_array() {
                        if kind != "filter" {
                            return Err(format!(
                                "payload.{kind}[{index}].params must be an object"
                            ));
                        }
                        for fragment in params.as_array().unwrap() {
                            if !fragment.is_string() {
                                return Err(format!(
                                    "payload.{kind}[{index}].params entries must be strings"
                                ));
                            }
                        }
                    } else if kind == "filter" || !params.is_object() {
                        return Err(format!("payload.{kind}[{index}].params has invalid type"));
                    }
                }
                for field in ["models", "match", "not-match", "exist", "not-exist"] {
                    if let Some(value) = object.get(field) {
                        if !value.is_array() {
                            return Err(format!(
                                "payload.{kind}[{index}].{field} must be an array"
                            ));
                        }
                    }
                }
                if let Some(params) = object.get("params") {
                    let valid_params = if kind == "filter" {
                        params
                            .as_array()
                            .is_some_and(|values| values.iter().all(serde_json::Value::is_string))
                    } else {
                        params.is_object()
                    };
                    if !valid_params {
                        return Err(format!("payload.{kind}[{index}].params has invalid type"));
                    }
                    // `-raw` rules carry raw JSON text per value (upstream
                    // applies them with SetRawBytes): anything that is not a
                    // string holding valid JSON is invalid configuration.
                    if kind.ends_with("-raw") {
                        for (path, value) in params.as_object().into_iter().flatten() {
                            let parses = value.as_str().is_some_and(|raw| {
                                serde_json::from_str::<serde_json::Value>(raw).is_ok()
                            });
                            if !parses {
                                return Err(format!(
                                    "payload.{kind}[{index}].params.{path} must be a raw JSON string"
                                ));
                            }
                        }
                    }
                }
                if let Some(models) = object.get("models").and_then(serde_json::Value::as_array) {
                    for model in models {
                        if !model.is_object()
                            || model.get("name").is_some_and(|name| !name.is_string())
                        {
                            return Err(format!(
                                "payload.{kind}[{index}].models entries must be model-rule objects"
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Applies the configured `payload` rules (default/override/filter) through the
    /// same engine the HTTP relay uses, so WebSocket, media and Interactions
    /// requests honour identical rules.
    pub fn apply(
        &self,
        payload: &mut serde_json::Value,
        ctx: &PayloadContext<'_>,
    ) -> Result<(), String> {
        if self.extra.is_empty() {
            return Ok(());
        }
        if !payload.is_object() {
            return Err("payload rules require a JSON object body".into());
        }
        let rule_ctx = crate::relay_payload::PayloadRuleContext {
            model: ctx.model,
            requested_model: ctx.requested_model,
            protocol: ctx.protocol,
            from_protocol: ctx.from_protocol,
            headers: ctx.headers,
            original_body: ctx.original,
        };
        crate::relay_payload::apply_payload_rules(&self.extra, payload, &rule_ctx);
        Ok(())
    }
}

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

fn default_catalog_refresh_enabled() -> bool {
    true
}

fn default_catalog_url() -> String {
    crate::registry::DEFAULT_REMOTE_CATALOG_URL.to_string()
}

fn default_catalog_signature_url() -> String {
    crate::registry::DEFAULT_REMOTE_SIGNATURE_URL.to_string()
}

fn default_catalog_refresh_interval_secs() -> u64 {
    3600
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCatalogSettings {
    #[serde(
        rename = "refresh-enabled",
        default = "default_catalog_refresh_enabled"
    )]
    pub refresh_enabled: bool,
    #[serde(default = "default_catalog_url")]
    pub url: String,
    #[serde(rename = "signature-url", default = "default_catalog_signature_url")]
    pub signature_url: String,
    #[serde(
        rename = "refresh-interval-secs",
        default = "default_catalog_refresh_interval_secs"
    )]
    pub refresh_interval_secs: u64,
    #[serde(
        rename = "allowed-blackouts",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub allowed_blackouts: Vec<String>,
    #[serde(
        rename = "custom-models",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub custom_models: Vec<mahoquot_registry::ModelDescriptor>,
}

impl Default for ModelCatalogSettings {
    fn default() -> Self {
        Self {
            refresh_enabled: default_catalog_refresh_enabled(),
            url: default_catalog_url(),
            signature_url: default_catalog_signature_url(),
            refresh_interval_secs: default_catalog_refresh_interval_secs(),
            allowed_blackouts: Vec::new(),
            custom_models: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteManagement {
    #[serde(rename = "allow-remote", default)]
    pub allow_remote: bool,
    #[serde(rename = "secret-key", default)]
    pub secret_key: String,
    #[serde(rename = "disable-control-panel", default)]
    pub disable_control_panel: bool,
}

/// Upstream exposes these through `GET /config` even when unset, and a client
/// that reads the config expects the key to exist. They are carried verbatim so
/// the document round-trips without dropping fields this build does not act on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PassthroughSettings {
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginsSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub dir: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingSettings {
    #[serde(default)]
    pub strategy: String,
    /// Local effective session affinity stays on unless explicitly disabled.
    #[serde(
        rename = "session-affinity",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub session_affinity: Option<bool>,
    /// Opt-in bounded prefix (LCP) matcher for session-less conversations.
    #[serde(
        rename = "session-affinity-lcp",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub session_affinity_lcp: bool,
    /// Binding TTL (Go duration); non-positive or invalid falls back to 1h.
    #[serde(
        rename = "session-affinity-ttl",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub session_affinity_ttl: String,
    #[serde(
        rename = "lcp-max-turns",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub lcp_max_turns: Option<usize>,
    #[serde(
        rename = "lcp-max-groups",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub lcp_max_groups: Option<usize>,
    #[serde(
        rename = "lcp-max-prefixes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub lcp_max_prefixes: Option<usize>,
}

impl RoutingSettings {
    /// Binding TTL in milliseconds; canonical 1h for non-positive/invalid.
    pub fn affinity_ttl_ms(&self) -> i64 {
        parse_go_duration_ms(&self.session_affinity_ttl)
            .filter(|ms| *ms > 0)
            .unwrap_or(3_600_000)
    }

    pub fn lcp_bounds(&self) -> mahoquot_router::lcp::Bounds {
        let defaults = mahoquot_router::lcp::Bounds::default();
        mahoquot_router::lcp::Bounds {
            max_turns: self
                .lcp_max_turns
                .filter(|v| *v > 0)
                .unwrap_or(defaults.max_turns),
            max_groups: self
                .lcp_max_groups
                .filter(|v| *v > 0)
                .unwrap_or(defaults.max_groups),
            max_prefixes: self
                .lcp_max_prefixes
                .filter(|v| *v > 0)
                .unwrap_or(defaults.max_prefixes),
            ttl_ms: self.affinity_ttl_ms(),
        }
    }
}

/// Go `time.ParseDuration` subset (ns/us/ms/s/m/h, decimals, sign) in ms.
/// Sub-millisecond positive durations round up to 1ms so "1ns" still expires.
fn parse_go_duration_ms(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (negative, mut rest) = match raw.as_bytes()[0] {
        b'-' => (true, &raw[1..]),
        b'+' => (false, &raw[1..]),
        _ => (false, raw),
    };
    if rest == "0" {
        return Some(0);
    }
    let mut total_ns = 0f64;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let value: f64 = rest[..end].parse().ok()?;
        rest = &rest[end..];
        let (unit, scale) = [
            ("ns", 1.0),
            ("us", 1e3),
            ("µs", 1e3),
            ("μs", 1e3),
            ("ms", 1e6),
            ("s", 1e9),
            ("m", 60e9),
            ("h", 3600e9),
        ]
        .into_iter()
        .find(|(unit, _)| rest.starts_with(unit))?;
        rest = &rest[unit.len()..];
        total_ns += value * scale;
    }
    let ms = (total_ns / 1e6).ceil() as i64;
    Some(if negative { -ms } else { ms })
}

/// An inbound key route stores only the key's stable one-way identifier. Raw
/// client keys remain in the canonical `api-keys` setting and are never copied
/// into routing metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiKeyBinding {
    pub key_identifier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// A delegated inbound key with a restricted blast radius.
///
/// Only the one-way `key_identifier` (SHA-256 of the raw key, as produced by
/// [`crate::request_history::stable_key_identifier`]) is persisted; the raw key
/// is shown to the operator once at mint time and never stored. `key_prefix` is
/// a non-secret display fragment so a key can be recognised in a list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopedApiKey {
    pub id: String,
    pub name: String,
    pub key_identifier: String,
    pub key_prefix: String,
    #[serde(skip_serializing, default)]
    pub raw_key: Option<String>,
    #[serde(default)]
    pub allowed_providers: Vec<String>,
    #[serde(default)]
    pub allowed_accounts: Vec<String>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub token_limit: u64,
    #[serde(default)]
    pub token_used: u64,
    #[serde(default = "yes")]
    pub is_active: bool,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

impl ScopedApiKey {
    /// True when the key may still authenticate at `now_ms`: active, and either
    /// non-expiring or not yet past its expiry.
    pub fn is_usable_at(&self, now_ms: i64) -> bool {
        self.is_active && self.expires_at_ms.map(|at| now_ms < at).unwrap_or(true)
    }

    /// True when the key has consumed its allowance. A zero `token_limit` means
    /// unlimited, matching the serde default for keys minted without a cap.
    pub fn is_exhausted(&self) -> bool {
        self.token_limit > 0 && self.token_used >= self.token_limit
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaExceededSettings {
    #[serde(rename = "switch-project", default = "yes")]
    pub switch_project: bool,
    #[serde(rename = "switch-preview-model", default = "yes")]
    pub switch_preview_model: bool,
}

impl Default for QuotaExceededSettings {
    fn default() -> Self {
        Self {
            switch_project: true,
            switch_preview_model: true,
        }
    }
}

fn yes() -> bool {
    true
}

/// Total retained log bytes across the active file and its segments (1 GiB).
fn default_log_size_mb() -> i64 {
    1024
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderProxyPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub sticky: bool,
    #[serde(rename = "ttl-secs", default)]
    pub ttl_secs: u64,
    #[serde(default)]
    pub url: String,
}

impl Default for ProviderProxyPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            sticky: true,
            ttl_secs: 0,
            url: String::new(),
        }
    }
}

/// Size at which the active log rolls into a numbered segment. Segments are
/// deleted whole, so this is also the granularity of the total cap.
fn default_log_segment_mb() -> i64 {
    64
}

fn default_port() -> u16 {
    18801
}

fn default_max_retry() -> usize {
    3
}

fn default_warmup_idle_secs() -> u64 {
    3600
}

fn default_warmup_min_interval_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarmupProviderPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_warmup_idle_secs")]
    pub idle_secs: u64,
    #[serde(default = "default_warmup_min_interval_secs")]
    pub min_interval_secs: u64,
}

impl Default for WarmupProviderPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            idle_secs: default_warmup_idle_secs(),
            min_interval_secs: default_warmup_min_interval_secs(),
        }
    }
}

impl WarmupProviderPolicy {
    pub fn validate(&self, provider: &str) -> Result<(), SettingsError> {
        if !(1..=86400).contains(&self.idle_secs) {
            return Err(SettingsError::InvalidWarmupPolicy(format!(
                "provider '{provider}' idle_secs {} out of bounds (1..=86400)",
                self.idle_secs
            )));
        }
        if !(1..=604800).contains(&self.min_interval_secs) {
            return Err(SettingsError::InvalidWarmupPolicy(format!(
                "provider '{provider}' min_interval_secs {} out of bounds (1..=604800)",
                self.min_interval_secs
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WarmupAccountPolicy {
    #[default]
    Inherit,
    Off,
    Custom {
        #[serde(default)]
        model: Option<String>,
        idle_secs: u64,
        min_interval_secs: u64,
    },
}

impl WarmupAccountPolicy {
    pub fn validate(&self, account_id: &str) -> Result<(), SettingsError> {
        match self {
            WarmupAccountPolicy::Inherit | WarmupAccountPolicy::Off => Ok(()),
            WarmupAccountPolicy::Custom {
                idle_secs,
                min_interval_secs,
                ..
            } => {
                if !(1..=86400).contains(idle_secs) {
                    return Err(SettingsError::InvalidWarmupPolicy(format!(
                        "account '{account_id}' idle_secs {idle_secs} out of bounds (1..=86400)"
                    )));
                }
                if !(1..=604800).contains(min_interval_secs) {
                    return Err(SettingsError::InvalidWarmupPolicy(format!(
                        "account '{account_id}' min_interval_secs {min_interval_secs} out of bounds (1..=604800)"
                    )));
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveWarmupPolicy {
    pub enabled: bool,
    pub model: Option<String>,
    pub idle_secs: u64,
    pub min_interval_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarmupSettings {
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, WarmupProviderPolicy>,
    #[serde(default)]
    pub accounts: std::collections::BTreeMap<String, WarmupAccountPolicy>,
}

impl WarmupSettings {
    pub fn validate(&self) -> Result<(), SettingsError> {
        for (provider, policy) in &self.providers {
            policy.validate(provider)?;
        }
        for (account_id, policy) in &self.accounts {
            policy.validate(account_id)?;
        }
        Ok(())
    }

    pub fn effective_provider_policy(&self, provider: &str) -> WarmupProviderPolicy {
        self.providers.get(provider).cloned().unwrap_or_default()
    }

    pub fn effective_account_policy(
        &self,
        provider: &str,
        account_id: &str,
    ) -> EffectiveWarmupPolicy {
        let provider_policy = self.effective_provider_policy(provider);
        let account_policy = self
            .accounts
            .get(account_id)
            .unwrap_or(&WarmupAccountPolicy::Inherit);

        match account_policy {
            WarmupAccountPolicy::Inherit => EffectiveWarmupPolicy {
                enabled: provider_policy.enabled,
                model: provider_policy.model,
                idle_secs: provider_policy.idle_secs,
                min_interval_secs: provider_policy.min_interval_secs,
            },
            WarmupAccountPolicy::Off => EffectiveWarmupPolicy {
                enabled: false,
                model: None,
                idle_secs: provider_policy.idle_secs,
                min_interval_secs: provider_policy.min_interval_secs,
            },
            WarmupAccountPolicy::Custom {
                model,
                idle_secs,
                min_interval_secs,
            } => EffectiveWarmupPolicy {
                enabled: true,
                model: model.clone(),
                idle_secs: *idle_secs,
                min_interval_secs: *min_interval_secs,
            },
        }
    }
}

/// The persisted settings document, mirroring the YAML keys CLIProxyAPI uses
/// so a `config.yaml` written by either proxy is readable by the other.
///
/// Only the fields mahoquot-rs actually honours are modelled. `extra` captures
/// every other key verbatim so round-tripping a CLIProxyAPI config through
/// mahoquot never silently drops settings this build does not implement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    /// Runtime-only Home coordination marker set by the Home coordinator.
    /// Never persisted and never part of the v8 document (Home owns it).
    #[serde(default, skip_serializing)]
    pub home: crate::home::HomeConfig,
    #[serde(
        rename = "github-token",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub github_token: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(rename = "auth-dir", default, skip_serializing_if = "String::is_empty")]
    pub auth_dir: String,
    #[serde(default)]
    pub debug: bool,
    #[serde(rename = "logging-to-file", default = "yes")]
    pub logging_to_file: bool,
    #[serde(rename = "logs-max-total-size-mb", default = "default_log_size_mb")]
    pub logs_max_total_size_mb: i64,
    #[serde(rename = "logs-segment-size-mb", default = "default_log_segment_mb")]
    pub logs_segment_size_mb: i64,
    #[serde(rename = "error-logs-max-files", default)]
    pub error_logs_max_files: i64,
    #[serde(rename = "usage-statistics-enabled", default)]
    pub usage_statistics_enabled: bool,
    #[serde(rename = "request-log", default)]
    pub request_log: bool,
    #[serde(rename = "proxy-url", default)]
    pub proxy_url: String,
    #[serde(rename = "proxy-providers", default)]
    pub proxy_providers: std::collections::BTreeMap<String, ProviderProxyPolicy>,
    #[serde(rename = "request-retry", default)]
    pub request_retry: i64,
    #[serde(rename = "max-retry-credentials", default = "default_max_retry")]
    pub max_retry_credentials: usize,
    #[serde(rename = "max-retry-interval", default)]
    pub max_retry_interval: i64,
    #[serde(rename = "force-model-prefix", default)]
    pub force_model_prefix: bool,
    #[serde(rename = "ws-auth", default)]
    pub ws_auth: bool,
    #[serde(default)]
    pub routing: RoutingSettings,
    #[serde(default)]
    pub plugins: PluginsSettings,
    #[serde(default, rename = "commercial-mode")]
    pub commercial_mode: bool,
    #[serde(default, rename = "disable-cooling")]
    pub disable_cooling: bool,
    #[serde(default, rename = "disable-image-generation")]
    pub disable_image_generation: bool,
    #[serde(default, rename = "disable-claude-cloak-mode")]
    pub disable_claude_cloak_mode: bool,
    #[serde(default, rename = "save-cooldown-status")]
    pub save_cooldown_status: bool,
    #[serde(default, rename = "passthrough-headers")]
    pub passthrough_headers: bool,
    #[serde(default, rename = "auth-auto-refresh-workers")]
    pub auth_auto_refresh_workers: i64,
    #[serde(default, rename = "transient-error-cooldown-seconds")]
    pub transient_error_cooldown_seconds: i64,
    #[serde(default, rename = "redis-usage-queue-retention-seconds")]
    pub redis_usage_queue_retention_seconds: i64,
    #[serde(default, rename = "claude-code")]
    pub claude_code: PassthroughSettings,
    #[serde(default)]
    pub codex: PassthroughSettings,
    #[serde(default)]
    pub antigravity: PassthroughSettings,
    #[serde(default)]
    pub xai: PassthroughSettings,
    #[serde(default)]
    pub tls: PassthroughSettings,
    #[serde(default)]
    pub payload: PassthroughSettings,
    #[serde(default)]
    pub streaming: PassthroughSettings,
    #[serde(default)]
    pub pprof: PassthroughSettings,
    #[serde(default, rename = "claude-header-defaults")]
    pub claude_header_defaults: PassthroughSettings,
    #[serde(default, rename = "codex-header-defaults")]
    pub codex_header_defaults: PassthroughSettings,
    /// Proxy-wide ChatGPT fast mode.
    ///
    /// When enabled, every codex-bound upstream request carries
    /// `service_tier: "priority"`. The ChatGPT codex backend only accepts that
    /// field on its Responses surface, and every codex-bound request — the
    /// `/v1/responses` passthrough as well as the chat-completions and
    /// Anthropic translations — is normalised onto that one upstream path, so a
    /// single switch governs them all. An explicit client tier is overwritten:
    /// the operator's switch outranks the caller's preference.
    #[serde(default, rename = "codex-fast-mode")]
    pub codex_fast_mode: bool,
    #[serde(default, rename = "credential-concurrency")]
    pub credential_concurrency: PassthroughSettings,
    #[serde(default, rename = "credential-in-flight")]
    pub credential_in_flight: PassthroughSettings,
    #[serde(rename = "quota-exceeded", default)]
    pub quota_exceeded: QuotaExceededSettings,
    #[serde(rename = "remote-management", default)]
    pub remote_management: RemoteManagement,
    #[serde(rename = "api-keys", default)]
    pub api_keys: Vec<String>,
    #[serde(rename = "api-key-bindings", default)]
    pub api_key_bindings: Vec<ApiKeyBinding>,
    #[serde(rename = "scoped-api-keys", default)]
    pub scoped_api_keys: Vec<ScopedApiKey>,
    #[serde(rename = "oauth-excluded-models", default)]
    pub oauth_excluded_models: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(rename = "gemini-api-key", default)]
    pub gemini_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "claude-api-key", default)]
    pub claude_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "codex-api-key", default)]
    pub codex_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "xai-api-key", default)]
    pub xai_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "vertex-api-key", default)]
    pub vertex_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "interactions-api-key", default)]
    pub interactions_api_key: Vec<ProviderKeyEntry>,
    #[serde(rename = "openai-compatibility", default)]
    pub openai_compatibility: Vec<ProviderKeyEntry>,
    #[serde(rename = "oauth-model-alias", default)]
    pub oauth_model_alias: serde_json::Value,
    #[serde(rename = "oauth-request-scoped-errors", default)]
    pub oauth_request_scoped_errors: serde_json::Value,
    #[serde(
        rename = "model-catalog",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub model_catalog: Option<ModelCatalogSettings>,
    #[serde(
        rename = "omo-profile",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub omo_profile: Option<OmoProfile>,
    /// Upper bound on every `contextWindow` the derived omo profile
    /// advertises. Clients size compaction from this value, so a smaller cap
    /// keeps prompts short even when the catalog allows a larger window.
    #[serde(
        rename = "omo-profile-max-context",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub omo_profile_max_context: Option<u64>,
    #[serde(default)]
    pub warmup: WarmupSettings,
    #[serde(
        rename = "credit-codex-account-ids",
        alias = "creditCodexAccountIds",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub credit_codex_account_ids: Vec<String>,

    /// Which Claude members serve first: subscription OAuth, Console API keys,
    /// or API keys only (OAuth never receives a request).
    #[serde(rename = "claude-route-mode", default)]
    pub claude_route_mode: ClaudeRouteMode,
    /// Monthly (UTC) limit per Claude API-key account, in weighted token
    /// units: input + output + cache writes + cache reads / 10. An
    /// operator-defined approximation, not Anthropic's billing formula.
    #[serde(
        rename = "claude-api-key-budgets",
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub claude_api_key_budgets: std::collections::BTreeMap<String, u64>,
    /// Claude accounts benched because an upstream answer looked like account
    /// enforcement. Never cleared automatically; an operator removes entries.
    #[serde(
        rename = "claude-suspected-accounts",
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub claude_suspected_accounts: std::collections::BTreeMap<String, SuspectedAccount>,
    /// Fixed outbound proxy per Claude account. Never rotated, never falls
    /// back to the direct client.
    #[serde(
        rename = "claude-account-egress",
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub claude_account_egress: std::collections::BTreeMap<String, String>,
    #[serde(
        rename = "claude-quota-reserves",
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub claude_quota_reserves:
        std::collections::BTreeMap<String, crate::claude_quota_reserve::ClaudeQuotaReservePolicy>,

    #[serde(flatten)]
    pub extra: serde_yaml::Mapping,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            home: Default::default(),
            github_token: String::new(),
            port: default_port(),
            auth_dir: String::new(),
            debug: false,
            logging_to_file: true,
            logs_max_total_size_mb: default_log_size_mb(),
            logs_segment_size_mb: default_log_segment_mb(),
            error_logs_max_files: 0,
            usage_statistics_enabled: false,
            request_log: false,
            proxy_url: String::new(),
            proxy_providers: std::collections::BTreeMap::new(),
            request_retry: 0,
            max_retry_credentials: default_max_retry(),
            max_retry_interval: 0,
            force_model_prefix: false,
            ws_auth: false,
            routing: RoutingSettings::default(),
            plugins: PluginsSettings::default(),
            commercial_mode: false,
            disable_cooling: false,
            disable_image_generation: false,
            disable_claude_cloak_mode: false,
            save_cooldown_status: false,
            passthrough_headers: false,
            auth_auto_refresh_workers: 0,
            transient_error_cooldown_seconds: 0,
            redis_usage_queue_retention_seconds: 60,
            claude_code: PassthroughSettings::default(),
            codex: PassthroughSettings::default(),
            antigravity: PassthroughSettings::default(),
            xai: PassthroughSettings::default(),
            tls: PassthroughSettings::default(),
            payload: PassthroughSettings::default(),
            streaming: PassthroughSettings::default(),
            pprof: PassthroughSettings::default(),
            claude_header_defaults: PassthroughSettings::default(),
            codex_header_defaults: PassthroughSettings::default(),
            codex_fast_mode: false,
            credential_concurrency: PassthroughSettings::default(),
            credential_in_flight: PassthroughSettings::default(),
            quota_exceeded: QuotaExceededSettings::default(),
            remote_management: RemoteManagement::default(),
            api_keys: Vec::new(),
            api_key_bindings: Vec::new(),
            scoped_api_keys: Vec::new(),
            oauth_excluded_models: std::collections::BTreeMap::new(),
            gemini_api_key: Vec::new(),
            claude_api_key: Vec::new(),
            codex_api_key: Vec::new(),
            xai_api_key: Vec::new(),
            vertex_api_key: Vec::new(),
            interactions_api_key: Vec::new(),
            openai_compatibility: Vec::new(),
            oauth_model_alias: serde_json::Value::Null,
            oauth_request_scoped_errors: serde_json::Value::Null,
            model_catalog: None,
            omo_profile: None,
            omo_profile_max_context: None,
            warmup: WarmupSettings::default(),
            credit_codex_account_ids: Vec::new(),
            claude_route_mode: ClaudeRouteMode::default(),
            claude_api_key_budgets: Default::default(),
            claude_suspected_accounts: Default::default(),
            claude_account_egress: Default::default(),
            claude_quota_reserves: Default::default(),
            extra: serde_yaml::Mapping::new(),
        }
    }
}

/// The shared omo client profile served by `/v0/management/omo-profile`.
///
/// `compat` and `models` hold opaque client JSON, so the gateway stores them
/// without interpreting anything beyond each model's `id`. `revision` is the
/// optimistic-concurrency counter behind the endpoint's ETag; 0 means unset.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OmoProfile {
    #[serde(default)]
    pub revision: u64,
    #[serde(rename = "updated-at", default)]
    pub updated_at: u64,
    #[serde(default)]
    pub compat: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub models: Vec<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("store error: {0}")]
    Store(mahoquot_registry::store::StoreError),
    #[error("failed to read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_yaml::Error,
    },
    #[error("failed to serialise settings: {0}")]
    Serialise(#[from] serde_yaml::Error),
    #[error("failed to write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("registry validation error: {0}")]
    Validation(#[from] mahoquot_registry::RegistryError),
    #[error("invalid model-catalog setting: {0}")]
    InvalidCatalogConfig(String),
    #[error("invalid warmup policy: {0}")]
    InvalidWarmupPolicy(String),
    #[error("invalid claude-account-egress entry for {account}: {message}")]
    InvalidClaudeEgress { account: String, message: String },
    #[error("invalid claude-quota-reserves entry for {account}: {message}")]
    InvalidClaudeQuotaReserve { account: String, message: String },
    #[error("invalid proxy url: {0}")]
    InvalidProxyUrl(String),
}

/// Provider id that official-endpoint Console keys used before the credential
/// migration moved them onto the built-in `claude` provider.
pub const LEGACY_CLAUDE_API_PROVIDER: &str = "claude-api";

impl Settings {
    pub fn has_legacy_claude_api_custom_models(&self) -> bool {
        self.model_catalog.as_ref().is_some_and(|catalog| {
            catalog.custom_models.iter().any(|desc| {
                desc.bindings
                    .keys()
                    .any(|pid| pid.as_str() == LEGACY_CLAUDE_API_PROVIDER)
            })
        })
    }

    /// Moves custom models bound to the retired `claude-api` provider onto
    /// `claude`, carrying the binding, ownership and thinking metadata so the
    /// model keeps routing and reasoning exactly as before the key migration.
    pub fn retarget_legacy_claude_api_custom_models(&mut self) -> bool {
        let Some(catalog) = self.model_catalog.as_mut() else {
            return false;
        };
        let claude = mahoquot_registry::ProviderId::claude();
        let legacy_thinking = format!("thinking.{LEGACY_CLAUDE_API_PROVIDER}");
        let claude_thinking = format!("thinking.{claude}");
        let mut changed = false;
        for desc in &mut catalog.custom_models {
            let Some(legacy) = desc
                .bindings
                .keys()
                .find(|pid| pid.as_str() == LEGACY_CLAUDE_API_PROVIDER)
                .cloned()
            else {
                continue;
            };
            if let Some(mut binding) = desc.bindings.remove(&legacy) {
                binding.provider_id = claude.clone();
                desc.bindings.entry(claude.clone()).or_insert(binding);
            }
            if desc.owned_by == LEGACY_CLAUDE_API_PROVIDER {
                desc.owned_by = "anthropic".to_string();
            }
            if let Some(thinking) = desc.metadata.remove(&legacy_thinking) {
                desc.metadata
                    .entry(claude_thinking.clone())
                    .or_insert(thinking);
            }
            changed = true;
        }
        changed
    }

    pub fn validate_claude_egress(&self) -> Result<(), SettingsError> {
        for (account, url) in &self.claude_account_egress {
            let scheme_ok = reqwest::Url::parse(url.trim())
                .map(|u| matches!(u.scheme(), "http" | "https" | "socks5" | "socks5h"))
                .unwrap_or(false);
            if !scheme_ok {
                return Err(SettingsError::InvalidClaudeEgress {
                    account: account.clone(),
                    message: "must be an http, https or socks5 URL".to_string(),
                });
            }
            crate::proxy_policy::build_http_client(Some(url)).map_err(|_| {
                // The builder's message echoes the URL, which may carry proxy
                // credentials; keep it out of errors and logs.
                SettingsError::InvalidClaudeEgress {
                    account: account.clone(),
                    message: "proxy client could not be built".to_string(),
                }
            })?;
        }
        Ok(())
    }

    pub fn validate_claude_quota_reserves(&self) -> Result<(), SettingsError> {
        for (account, policy) in &self.claude_quota_reserves {
            if account.trim().is_empty() {
                return Err(SettingsError::InvalidClaudeQuotaReserve {
                    account: account.clone(),
                    message: "account identifier must not be empty".to_string(),
                });
            }
            policy
                .validate()
                .map_err(|message| SettingsError::InvalidClaudeQuotaReserve {
                    account: account.clone(),
                    message,
                })?;
        }
        Ok(())
    }

    pub fn validate_proxy_settings(&self) -> Result<(), SettingsError> {
        // An unrecognised routing strategy is invalid configuration: it is
        // rejected before anything is persisted or published (Task 7).
        if crate::management::scalar_table::normalize_routing_strategy(&self.routing.strategy)
            .is_none()
        {
            return Err(SettingsError::Validation(
                mahoquot_registry::RegistryError::DeserializationError(format!(
                    "unsupported routing strategy {:?}",
                    self.routing.strategy
                )),
            ));
        }
        if !self.proxy_url.trim().is_empty() {
            crate::proxy_policy::validate_proxy_url_candidate(&self.proxy_url)
                .map_err(|e| SettingsError::InvalidProxyUrl(e.to_string()))?;
        }
        for (provider, policy) in &self.proxy_providers {
            if policy.enabled && !policy.url.trim().is_empty() {
                crate::proxy_policy::validate_proxy_url_candidate(&policy.url)
                    .map_err(|e| SettingsError::InvalidProxyUrl(format!("{provider}: {e}")))?;
            }
        }
        Ok(())
    }
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let raw = std::fs::read_to_string(path).map_err(|source| SettingsError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        // A document written by a v8 management write is read back through
        // the v8 schema so restart serves exactly what was persisted.
        if let Ok(Some(settings)) =
            crate::management::store::v8_config::runtime_of_v8_document(&raw)
        {
            return Ok(settings);
        }
        Self::from_yaml(&raw).map_err(|source| SettingsError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn from_yaml(raw: &str) -> Result<Self, serde_yaml::Error> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_yaml::from_str(raw)
    }

    pub fn to_yaml(&self) -> Result<String, SettingsError> {
        Ok(serde_yaml::to_string(self)?)
    }

    pub fn is_codex_account_credit_enabled(&self, account_id: &str) -> bool {
        self.credit_codex_account_ids
            .iter()
            .any(|id| id == account_id)
    }

    pub fn set_codex_account_credit_use(&mut self, account_id: String, enabled: bool) {
        if enabled {
            if !self.is_codex_account_credit_enabled(&account_id) {
                self.credit_codex_account_ids.push(account_id);
                self.credit_codex_account_ids.sort();
            }
        } else {
            self.credit_codex_account_ids.retain(|id| id != &account_id);
        }
    }

    pub fn set_all_codex_accounts_credit_use(
        &mut self,
        current_account_ids: &[String],
        enabled: bool,
    ) {
        if enabled {
            let mut ids = current_account_ids.to_vec();
            ids.sort();
            ids.dedup();
            self.credit_codex_account_ids = ids;
        } else {
            self.credit_codex_account_ids.clear();
        }
    }

    /// Write the document so a reader never observes a partial file: render to
    /// a sibling temp file, fsync it, then rename over the target. A crash
    /// mid-write leaves either the old file or the new one, never a truncated
    /// config that would fail to parse on the next boot.
    pub fn persist(&self, path: &Path) -> Result<(), SettingsError> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        const MAX_TEMP_ATTEMPTS: usize = 32;

        let rendered = self.to_yaml()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| SettingsError::Write {
                    path: path.to_path_buf(),
                    source,
                })?;
            }
        }

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let mut opened = None;
        let mut last_err = None;
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp_path = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
            match options.open(&temp_path) {
                Ok(file) => {
                    opened = Some((temp_path, file));
                    break;
                }
                Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some((temp_path, source));
                }
                Err(source) => {
                    return Err(SettingsError::Write {
                        path: temp_path,
                        source,
                    });
                }
            }
        }
        let (temp_path, mut file) = match opened {
            Some(pair) => pair,
            None => {
                let (err_path, source) = last_err.unwrap_or_else(|| {
                    (
                        path.to_path_buf(),
                        std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "exhausted temp file attempts",
                        ),
                    )
                });
                return Err(SettingsError::Write {
                    path: err_path,
                    source,
                });
            }
        };

        let result = (|| -> std::io::Result<()> {
            file.write_all(rendered.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp_path, path)
        })();
        result.map_err(|source| {
            let _ = std::fs::remove_file(&temp_path);
            SettingsError::Write {
                path: path.to_path_buf(),
                source,
            }
        })
    }

    /// Parse `oauth_model_alias` JSON value into typed `ModelAliasRule` list.
    pub fn parse_model_aliases(
        &self,
    ) -> Result<Vec<mahoquot_registry::ModelAliasRule>, SettingsError> {
        let mut rules = Vec::new();
        if self.oauth_model_alias.is_null() {
            return Ok(rules);
        }

        let mut root = &self.oauth_model_alias;
        if let Some(obj) = root.as_object() {
            if obj.len() == 1 && obj.contains_key("items") {
                root = &obj["items"];
            }
        }

        match root {
            serde_json::Value::Object(map) => {
                for (key, val) in map {
                    match val {
                        serde_json::Value::String(target_str) => {
                            let alias_id = mahoquot_registry::ModelId::new(key)?;
                            let target_id = mahoquot_registry::ModelId::new(target_str)?;
                            rules.push(mahoquot_registry::ModelAliasRule {
                                alias: alias_id,
                                target: target_id,
                                provider_id: None,
                            });
                        }
                        serde_json::Value::Object(inner_map) => {
                            let pid = mahoquot_registry::ProviderId::canonical(key)?;
                            for (alias_str, target_val) in inner_map {
                                let target_str = target_val.as_str().ok_or_else(|| {
                                    SettingsError::InvalidCatalogConfig(format!(
                                        "alias target for '{alias_str}' must be a string"
                                    ))
                                })?;
                                let alias_id = mahoquot_registry::ModelId::new(alias_str)?;
                                let target_id = mahoquot_registry::ModelId::new(target_str)?;
                                rules.push(mahoquot_registry::ModelAliasRule {
                                    alias: alias_id,
                                    target: target_id,
                                    provider_id: Some(pid.clone()),
                                });
                            }
                        }
                        serde_json::Value::Array(items) => {
                            let pid = mahoquot_registry::ProviderId::canonical(key)?;
                            for item in items {
                                let item_obj = item.as_object().ok_or_else(|| {
                                    SettingsError::InvalidCatalogConfig(
                                        "alias item in array must be an object".to_string(),
                                    )
                                })?;
                                let alias_str = item_obj
                                    .get("alias")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| item_obj.get("from").and_then(|v| v.as_str()))
                                    .ok_or_else(|| {
                                        SettingsError::InvalidCatalogConfig(
                                            "alias item missing 'alias' field".to_string(),
                                        )
                                    })?;
                                let target_str = item_obj
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| item_obj.get("target").and_then(|v| v.as_str()))
                                    .or_else(|| item_obj.get("model").and_then(|v| v.as_str()))
                                    .or_else(|| item_obj.get("to").and_then(|v| v.as_str()))
                                    .ok_or_else(|| {
                                        SettingsError::InvalidCatalogConfig(
                                            "alias item missing 'name' or 'target' field"
                                                .to_string(),
                                        )
                                    })?;
                                let alias_id = mahoquot_registry::ModelId::new(alias_str)?;
                                let target_id = mahoquot_registry::ModelId::new(target_str)?;
                                rules.push(mahoquot_registry::ModelAliasRule {
                                    alias: alias_id,
                                    target: target_id,
                                    provider_id: Some(pid.clone()),
                                });
                            }
                        }
                        _ => {
                            return Err(SettingsError::InvalidCatalogConfig(format!(
                                "unsupported alias value format for key '{key}'"
                            )));
                        }
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    let item_obj = item.as_object().ok_or_else(|| {
                        SettingsError::InvalidCatalogConfig(
                            "top-level alias array item must be an object".to_string(),
                        )
                    })?;
                    let alias_str = item_obj
                        .get("alias")
                        .and_then(|v| v.as_str())
                        .or_else(|| item_obj.get("from").and_then(|v| v.as_str()))
                        .ok_or_else(|| {
                            SettingsError::InvalidCatalogConfig(
                                "alias item missing 'alias' field".to_string(),
                            )
                        })?;
                    let target_str = item_obj
                        .get("name")
                        .and_then(|v| v.as_str())
                        .or_else(|| item_obj.get("target").and_then(|v| v.as_str()))
                        .or_else(|| item_obj.get("model").and_then(|v| v.as_str()))
                        .or_else(|| item_obj.get("to").and_then(|v| v.as_str()))
                        .ok_or_else(|| {
                            SettingsError::InvalidCatalogConfig(
                                "alias item missing 'name' or 'target' field".to_string(),
                            )
                        })?;
                    let pid = match item_obj
                        .get("provider")
                        .or_else(|| item_obj.get("provider_id"))
                        .and_then(|v| v.as_str())
                    {
                        Some(p) if !p.trim().is_empty() => {
                            Some(mahoquot_registry::ProviderId::canonical(p)?)
                        }
                        _ => None,
                    };
                    let alias_id = mahoquot_registry::ModelId::new(alias_str)?;
                    let target_id = mahoquot_registry::ModelId::new(target_str)?;
                    rules.push(mahoquot_registry::ModelAliasRule {
                        alias: alias_id,
                        target: target_id,
                        provider_id: pid,
                    });
                }
            }
            _ => {
                return Err(SettingsError::InvalidCatalogConfig(
                    "oauth-model-alias must be an object or array".to_string(),
                ));
            }
        }

        Ok(rules)
    }

    /// Parse `oauth_excluded_models` into typed `ModelExclusionRule` list.
    pub fn parse_model_exclusions(
        &self,
    ) -> Result<Vec<mahoquot_registry::ModelExclusionRule>, SettingsError> {
        let mut rules = Vec::new();
        for (provider_str, models) in &self.oauth_excluded_models {
            let pid = if provider_str == "*"
                || provider_str.is_empty()
                || provider_str.eq_ignore_ascii_case("all")
            {
                None
            } else {
                Some(mahoquot_registry::ProviderId::canonical(provider_str)?)
            };

            for model_str in models {
                let model_id = mahoquot_registry::ModelId::new(model_str)?;
                rules.push(mahoquot_registry::ModelExclusionRule {
                    model_id,
                    provider_id: pid.clone(),
                });
            }
        }
        Ok(rules)
    }

    pub fn validate_warmup(&self) -> Result<(), SettingsError> {
        self.warmup.validate()
    }

    /// Validate this settings document atomically against an active registry snapshot,
    /// returning the composed candidate snapshot on success.
    pub fn validate_against_registry(
        &self,
        snapshot: &mahoquot_registry::RegistrySnapshot,
    ) -> Result<mahoquot_registry::RegistrySnapshot, SettingsError> {
        self.validate_warmup()?;
        let aliases = self.parse_model_aliases()?;
        let exclusions = self.parse_model_exclusions()?;

        let mut allowed_blackouts = Vec::new();
        let mut custom_models = Vec::new();

        if let Some(ref cat) = self.model_catalog {
            validate_catalog_url(&cat.url, "catalog url")?;
            validate_catalog_url(&cat.signature_url, "signature url")?;

            for pid_str in &cat.allowed_blackouts {
                allowed_blackouts.push(mahoquot_registry::ProviderId::canonical(pid_str)?);
            }
            custom_models = cat.custom_models.clone();
        }

        let candidate = snapshot.compose_with_settings(
            aliases,
            exclusions.into_iter().collect(),
            custom_models,
            &allowed_blackouts,
        )?;

        Ok(candidate)
    }
}

fn validate_catalog_url(url_str: &str, field_name: &str) -> Result<(), SettingsError> {
    if url_str.trim().is_empty() {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(url_str).map_err(|e| {
        SettingsError::InvalidCatalogConfig(format!("invalid {field_name} '{url_str}': {e}"))
    })?;

    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        return Err(SettingsError::InvalidCatalogConfig(format!(
            "{field_name} must contain a non-empty host: '{url_str}'"
        )));
    }

    if scheme != "https" {
        let is_localhost = host == "127.0.0.1" || host == "localhost";
        if scheme == "http" && is_localhost {
            // allowed for local test/dev
        } else {
            return Err(SettingsError::InvalidCatalogConfig(format!(
                "insecure {field_name} scheme '{scheme}': must be https (http only permitted for 127.0.0.1/localhost)"
            )));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SettingsError::InvalidCatalogConfig(format!(
            "{field_name} must not contain embedded user/password credentials"
        )));
    }

    Ok(())
}

impl AsRef<str> for ProviderKeyEntry {
    fn as_ref(&self) -> &str {
        match self {
            Self::Key(value) => value,
            Self::Config(config) => &config.api_key,
        }
    }
}

impl ProviderKeyEntry {
    pub fn retry_for_key(&self, key: &str) -> Option<Option<i64>> {
        match self {
            Self::Key(_) => None,
            Self::Config(config) => {
                let matches = self.matches_key(key);
                matches.then(|| {
                    crate::account::request_retry_override(&serde_json::Value::Object(
                        config.metadata.clone(),
                    ))
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_claude_api_custom_models_move_onto_claude() {
        let raw = r#"
model-catalog:
  custom-models:
  - id: claude-opus-5-6-api
    owned_by: claude-api
    bindings:
      claude-api:
        provider_id: claude-api
        policy: closed
        source: local_override
        upstream_model_id: claude-opus-5-6
        priority: 100
    metadata:
      context_limit: '400000'
      thinking.claude-api: '{"levels":["low","high"]}'
  - id: cursor/claude-opus-5.5
    owned_by: cursor
    bindings:
      cursor:
        provider_id: cursor
        policy: closed
        source: local_override
"#;
        let mut settings = Settings::from_yaml(raw).expect("parses");
        assert!(settings.has_legacy_claude_api_custom_models());

        assert!(settings.retarget_legacy_claude_api_custom_models());

        let models = &settings.model_catalog.as_ref().unwrap().custom_models;
        let api = &models[0];
        let claude = mahoquot_registry::ProviderId::claude();
        assert_eq!(api.owned_by, "anthropic");
        assert_eq!(api.bindings.keys().collect::<Vec<_>>(), vec![&claude]);
        let binding = &api.bindings[&claude];
        assert_eq!(binding.provider_id, claude);
        assert_eq!(
            binding.upstream_model_id.as_deref(),
            Some("claude-opus-5-6")
        );
        assert_eq!(binding.priority, 100);
        assert_eq!(
            api.metadata.get("thinking.claude").map(String::as_str),
            Some(r#"{"levels":["low","high"]}"#)
        );
        assert!(!api.metadata.contains_key("thinking.claude-api"));
        assert_eq!(
            api.metadata.get("context_limit").map(String::as_str),
            Some("400000")
        );
        assert_eq!(models[1].owned_by, "cursor");
        assert!(!settings.has_legacy_claude_api_custom_models());
        assert!(!settings.retarget_legacy_claude_api_custom_models());
    }

    #[test]
    fn unknown_upstream_keys_survive_a_round_trip() {
        // given a config carrying keys this build does not model
        let raw =
            "port: 9999\nauth-dir: /tmp/a\nclaude-api-key:\n  - sk-test\ntls:\n  enable: true\n";
        // when it is parsed and re-rendered
        let settings = Settings::from_yaml(raw).expect("parses");
        let rendered = settings.to_yaml().expect("renders");
        // then the unmodelled keys are still present
        assert!(rendered.contains("claude-api-key"), "{rendered}");
        assert!(rendered.contains("tls"), "{rendered}");
        // and the modelled ones round-trip by value
        assert_eq!(settings.port, 9999);
        assert_eq!(settings.auth_dir, "/tmp/a");
    }

    #[test]
    fn omo_profile_round_trips_beside_unmodelled_keys() {
        // given a config with an omo profile and a key this build does not model
        let raw = concat!(
            "port: 9999\n",
            "tls:\n  enable: true\n",
            "omo-profile-unmodelled-probe: kept\n",
            "omo-profile:\n",
            "  revision: 3\n",
            "  updated-at: 1700000000\n",
            "  compat:\n    sendSessionAffinityHeaders: true\n",
            "  models:\n    - id: glm-5.3-flash\n      contextWindow: 200000\n",
            "  remove:\n    - old-model\n",
        );
        // when it is parsed and re-rendered
        let settings = Settings::from_yaml(raw).expect("parses");
        let profile = settings.omo_profile.clone().expect("profile parsed");
        assert_eq!(profile.revision, 3);
        assert_eq!(profile.updated_at, 1_700_000_000);
        assert_eq!(profile.compat["sendSessionAffinityHeaders"], true);
        assert_eq!(profile.models[0]["id"], "glm-5.3-flash");
        assert_eq!(profile.remove, vec!["old-model".to_string()]);
        let reparsed =
            Settings::from_yaml(&settings.to_yaml().expect("renders")).expect("reparses");
        // then the profile and the unmodelled key both survive
        assert_eq!(reparsed.omo_profile, settings.omo_profile);
        assert!(reparsed.extra.contains_key("omo-profile-unmodelled-probe"));
        assert!(reparsed.tls.extra.contains_key("enable"));
        // and an unset profile stays out of the rendered document
        let bare = Settings::default().to_yaml().expect("renders");
        assert!(!bare.contains("omo-profile"), "{bare}");
    }

    #[test]
    fn upstream_yaml_key_names_are_kebab_case() {
        // given a config written with upstream's key spelling
        let raw = concat!(
            "logging-to-file: true\n",
            "logs-max-total-size-mb: 42\n",
            "request-retry: 7\n",
            "max-retry-credentials: 5\n",
            "force-model-prefix: true\n",
            "remote-management:\n  allow-remote: true\n  secret-key: shh\n",
        );
        // when parsed
        let settings = Settings::from_yaml(raw).expect("parses");
        // then every field binds
        assert!(settings.logging_to_file);
        assert_eq!(settings.logs_max_total_size_mb, 42);
        assert_eq!(settings.request_retry, 7);
        assert_eq!(settings.max_retry_credentials, 5);
        assert!(settings.force_model_prefix);
        assert!(settings.remote_management.allow_remote);
        assert_eq!(settings.remote_management.secret_key, "shh");
    }

    #[test]
    fn an_empty_document_yields_defaults() {
        // given an empty config file
        let settings = Settings::from_yaml("   \n").expect("parses");
        // then defaults apply rather than an error
        assert_eq!(settings.port, default_port());
        assert_eq!(settings.max_retry_credentials, default_max_retry());
        assert!(settings.quota_exceeded.switch_project);
    }

    #[test]
    fn persist_then_load_round_trips() {
        // given a settings document persisted to a temp dir
        let dir = std::env::temp_dir().join(format!("mahoquot-settings-{}", std::process::id()));
        let path = dir.join("config.yaml");
        let settings = Settings {
            port: 18899,
            remote_management: RemoteManagement {
                secret_key: "abc".to_string(),
                ..RemoteManagement::default()
            },
            ..Settings::default()
        };
        settings.persist(&path).expect("persists");
        // when reloaded from disk
        let loaded = Settings::load(&path).expect("loads");
        // then it matches what was written
        assert_eq!(loaded.port, 18899);
        assert_eq!(loaded.remote_management.secret_key, "abc");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn persist_leaves_no_temp_file_behind() {
        // given a persisted config
        let dir =
            std::env::temp_dir().join(format!("mahoquot-settings-tmp-{}", std::process::id()));
        let path = dir.join("config.yaml");
        Settings::default().persist(&path).expect("persists");
        // when the directory is listed
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("readable")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "config.yaml")
            .collect();
        // then only the final file remains
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn codex_credit_allowlist_persists_and_defaults_off() {
        let default_settings = Settings::default();
        assert!(default_settings.credit_codex_account_ids.is_empty());
        assert!(!default_settings.is_codex_account_credit_enabled("codex-1"));

        // Single account enable
        let mut s = default_settings.clone();
        s.set_codex_account_credit_use("codex-1".to_string(), true);
        assert!(s.is_codex_account_credit_enabled("codex-1"));
        assert!(!s.is_codex_account_credit_enabled("codex-2"));

        // Global enable for existing accounts
        let existing = vec!["codex-1".to_string(), "codex-2".to_string()];
        s.set_all_codex_accounts_credit_use(&existing, true);
        assert!(s.is_codex_account_credit_enabled("codex-1"));
        assert!(s.is_codex_account_credit_enabled("codex-2"));
        // New account added later is OFF by default
        assert!(!s.is_codex_account_credit_enabled("codex-3"));

        // Global disable clears list
        s.set_all_codex_accounts_credit_use(&existing, false);
        assert!(s.credit_codex_account_ids.is_empty());
        assert!(!s.is_codex_account_credit_enabled("codex-1"));

        // YAML serialization round-trips
        s.set_codex_account_credit_use("codex-a".to_string(), true);
        let yaml = s.to_yaml().expect("yaml");
        assert!(yaml.contains("credit-codex-account-ids:"), "{yaml}");
        assert!(yaml.contains("codex-a"), "{yaml}");

        let reloaded = Settings::from_yaml(&yaml).expect("from_yaml");
        assert!(reloaded.is_codex_account_credit_enabled("codex-a"));
        assert!(!reloaded.is_codex_account_credit_enabled("codex-b"));

        // Also accepts camelCase alias from OpenCodex
        let camel = "creditCodexAccountIds:\n  - codex-camel\n";
        let loaded_camel = Settings::from_yaml(camel).expect("from camelCase");
        assert!(loaded_camel.is_codex_account_credit_enabled("codex-camel"));
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeRouteMode {
    /// Today's order: no preference between OAuth and API-key members.
    #[default]
    OauthFirst,
    /// API-key members are tried before OAuth members.
    ApiKeyFirst,
    /// OAuth members never receive a request.
    ApiKeyOnly,
}

impl ClaudeRouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OauthFirst => "oauth_first",
            Self::ApiKeyFirst => "api_key_first",
            Self::ApiKeyOnly => "api_key_only",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuspectedAccount {
    pub reason: String,
    #[serde(rename = "at-unix")]
    pub at_unix: i64,
}
