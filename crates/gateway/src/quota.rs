use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::account::{AccountMember, ProviderKind};
use crate::state::AppState;
use crate::usage::{
    parse_analytics_cost_page, parse_cedar_ember_status, parse_clinepass_usage_summary,
    parse_cursor_usage_summary, parse_inferx_balance, parse_kiro_usage_summary,
    parse_xai_billing_credits, CedarEmberGrant, CedarEmberStatus, ResetCredit, WhamResetCreditList,
    WhamUsage,
};

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CODEX_RESET_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
/// The reset endpoint is a write and rejects clients that don't look like the
/// official CLI, so requests mirror the Codex CLI user agent.
const CODEX_USER_AGENT: &str = "codex_cli_rs/0.76.0 (Debian 13.0.0; x86_64) WindowsTerminal";
const CLAUDE_API_BASE: &str = "https://api.anthropic.com";
/// Base for the Claude account's own OAuth verbs (profile, usage, reset claim).
///
/// Honors the same per-account overrides the usage poller uses, so these verbs
/// can be exercised against a local mock instead of the live upstream.
fn claude_api_base(member: &AccountMember) -> &str {
    member
        .usage_override
        .as_deref()
        .or(member.upstream_override.as_deref())
        .unwrap_or(CLAUDE_API_BASE)
        .trim_end_matches('/')
}
const CLAUDE_USAGE_PATH: &str = "/api/oauth/usage";
const CLAUDE_PROFILE_PATH: &str = "/api/oauth/profile";
/// Reset claims are posted per organization, so the account's own org uuid has
/// to be read from the profile rather than assumed.
const CLAUDE_RESET_PATH: &str = "/api/organizations";
/// The reset offer is surface-gated: the usage endpoint answers an empty
/// `cedar_ember` block unless the caller looks like Claude Code, and the claim
/// verb rejects anything else outright. Both therefore carry the CLI profile.
fn claude_cli_user_agent() -> String {
    crate::claude_wire::user_agent("cli")
}
/// Program id the CLI sends when spending a reset grant.
const CLAUDE_RESET_PROGRAM: &str = "cedar_ember";
const CURSOR_USAGE_URL: &str = "https://api2.cursor.sh/auth/usage-summary";
/// ClinePass subscription quota. The account's own API key is the bearer
/// credential; there is no local login file to read and no OAuth to refresh.
const CLINEPASS_USAGE_URL: &str = "https://api.cline.bot/api/v1/users/me/plan/usage-limits";
/// SuperGrok weekly credit pool, as shown by the Grok CLI's usage view.
const XAI_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
/// Undocumented and version-dated: the endpoint is gated on this exact beta
/// header, and a new date means the payload can change without notice.
const CLAUDE_OAUTH_BETA: &str = "oauth-2025-04-20";

/// Hidden relay-usage feature: the /v1/usage/self cumulative-counter endpoint
/// only exists on the nekos/ccapi relay targets, so the poller filters on the
/// account's target API, not on the key material. Generic API-key accounts
/// never enter this path (no settings, no UI trace), and static-key chat
/// routing is unaffected.
const RELAY_USAGE_HOST_MARKERS: [&str; 2] = ["nekos", "ccapi"];

/// The relay's `/v1/usage/self` endpoint is only published on the nekos front
/// door. The ccapi front door proxies chat traffic for the very same accounts
/// but answers 404 there, so an account registered against ccapi has to read
/// its quota from here with the same static key. Chat routing is untouched:
/// this base is only ever used for usage polling.
const RELAY_USAGE_FALLBACK_BASE: &str = "https://claude.nekos.me";

/// After a 429 from a usage endpoint, skip that account's usage polls for this
/// long. Anthropic's OAuth usage endpoint throttles hard and sends no
/// Retry-After, so re-polling every cycle keeps the throttle hot and an
/// account that has never observed a snapshot would never get one.
const USAGE_RATE_LIMIT_BACKOFF_SECS: i64 = 900;

/// Leading `limit` bytes of an upstream message, cut on a character boundary.
/// Upstream bodies are arbitrary UTF-8, so a raw byte slice panics whenever a
/// multi-byte character straddles the cut.
fn snippet(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let end = (0..=limit)
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0);
    &text[..end]
}

fn poll_allowed(now_unix: i64, backoff_until_unix: Option<i64>) -> bool {
    backoff_until_unix.is_none_or(|until| now_unix >= until)
}

fn relay_usage_target(key: Option<String>, base: Option<&str>) -> Option<String> {
    let key = key?;
    let base = base?;
    RELAY_USAGE_HOST_MARKERS
        .iter()
        .any(|marker| base.contains(marker))
        .then_some(key)
}

fn relay_usage_key(member: &AccountMember) -> Option<String> {
    relay_usage_target(member.relay_api_key(), member.upstream_override.as_deref())
}

/// Usage bases to try in order: the pinned usage front door, then the account's
/// chat target, then the known relay usage front door. Only a 404 advances to
/// the next candidate, so a relay that does publish the endpoint is never
/// silently re-pointed at another host.
fn relay_usage_bases(usage_override: Option<&str>, upstream_override: Option<&str>) -> Vec<String> {
    let mut bases: Vec<String> = Vec::new();
    for candidate in [
        usage_override,
        upstream_override,
        Some(RELAY_USAGE_FALLBACK_BASE),
    ] {
        let Some(base) = candidate else { continue };
        let base = base.trim().trim_end_matches('/');
        if base.is_empty() || bases.iter().any(|known| known == base) {
            continue;
        }
        bases.push(base.to_string());
    }
    bases
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Usage-poll backoff deadlines plus the live-id allowlist, under one guard so a
/// membership change and the write it guards can never be interleaved.
///
/// `active` is `None` until [`Self::retain_accounts`] activates membership, so a
/// standalone state accepts every backoff write until the pool is explicit. Once
/// activated, a poll that was already in flight when its account was deleted can
/// no longer recreate the entry.
#[derive(Debug, Default)]
pub struct UsagePollBackoff {
    active: Option<BTreeSet<String>>,
    entries: HashMap<String, i64>,
}

impl UsagePollBackoff {
    /// The recorded deadline, or `None` when the account holds no backoff.
    pub fn get(&self, account: &str) -> Option<i64> {
        self.entries.get(account).copied()
    }

    /// Records a backoff deadline. Returns `false`, dropping it, once the
    /// allowlist is activated and the account has left the pool; the membership
    /// check and the insert share this one guard.
    pub fn set(&mut self, account: &str, until_unix: i64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|active| !active.contains(account))
        {
            return false;
        }
        self.entries.insert(account.to_string(), until_unix);
        true
    }

    /// Drops one account's deadline (a later poll succeeded again).
    pub fn clear(&mut self, account: &str) {
        self.entries.remove(account);
    }

    /// Publishes the live-id allowlist and drops the deadlines of accounts that
    /// left the pool, all under one guard. This is the membership activation
    /// point; returns the number of deadlines dropped.
    pub fn retain_accounts(&mut self, active: &BTreeSet<String>) -> usize {
        self.active = Some(active.clone());
        let before = self.entries.len();
        self.entries.retain(|account, _| active.contains(account));
        before - self.entries.len()
    }

    /// Account ids that currently hold a deadline (diagnostic).
    pub fn tracked_accounts(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }
}

fn poll_backoff_until(state: &AppState, account: &str) -> Option<i64> {
    state
        .usage_poll_backoff
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(account)
        .copied()
}

fn set_poll_backoff(state: &AppState, account: &str, until_unix: i64) -> bool {
    state
        .usage_poll_backoff
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set(account, until_unix)
}

fn clear_poll_backoff(state: &AppState, account: &str) {
    state
        .usage_poll_backoff
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(account);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetAttemptPolicy {
    Success,
    RefreshAndRetry,
    Unauthorized,
    NoCredit,
    /// The upstream throttled the verb. Distinct from `NoCredit`: the grant may
    /// still be there, so reporting it as an empty bank would tell the caller to
    /// stop retrying over a condition that clears by itself.
    RateLimited,
    Upstream,
}

/// Classify one upstream reset response without coupling retry policy to I/O.
pub fn reset_attempt_policy(
    status: reqwest::StatusCode,
    already_refreshed: bool,
    body: &str,
) -> ResetAttemptPolicy {
    if status.is_success() {
        return ResetAttemptPolicy::Success;
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return if already_refreshed {
            ResetAttemptPolicy::Unauthorized
        } else {
            ResetAttemptPolicy::RefreshAndRetry
        };
    }
    let detail = body.to_ascii_lowercase();
    if detail.contains("credit")
        && (detail.contains("no ")
            || detail.contains("zero")
            || detail.contains("exhaust")
            || detail.contains("available_count\":0"))
    {
        return ResetAttemptPolicy::NoCredit;
    }
    ResetAttemptPolicy::Upstream
}

/// A reset retry must retain the first request id rather than minting another.
pub fn retain_redeem_request_id(existing: &str, generated: &str) -> String {
    if existing.is_empty() {
        generated.to_string()
    } else {
        existing.to_string()
    }
}

#[derive(Debug, PartialEq)]
pub enum QuotaError {
    Unsupported,
    Unauthorized,
    NoCredit,
    Network(String),
    /// The usage endpoint answered 429: a stale read, not a quota fact. The
    /// caller backs off instead of surfacing it as a poll failure.
    RateLimited,
    /// An upstream endpoint answered 429 with additional diagnostic detail.
    RateLimitedDetail(String),
    /// The upstream understood the spend request and refused it on its own
    /// terms (not limited yet, offer ineligible). Distinct from `Upstream`,
    /// which means the call itself was broken.
    Rejected(String),
    Upstream(String),
}

impl std::fmt::Display for QuotaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuotaError::Unsupported => write!(f, "provider does not support reset credits"),
            QuotaError::Unauthorized => write!(f, "account rejected the credentials after refresh"),
            QuotaError::NoCredit => write!(f, "no reset credits available"),
            QuotaError::Network(m) => write!(f, "reset network error: {m}"),
            QuotaError::RateLimited => write!(f, "usage endpoint rate limited"),
            QuotaError::RateLimitedDetail(m) => write!(f, "{m}"),
            QuotaError::Rejected(m) => write!(f, "{m}"),
            QuotaError::Upstream(m) => write!(f, "{m}"),
        }
    }
}

fn codex_account_id(member: &AccountMember) -> String {
    let guard = member
        .inner
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match &*guard {
        crate::account::ProviderAccount::Codex(a) => a.account_id.clone(),
        _ => String::new(),
    }
}

/// Poll one account's quota and store it. Returns `Unsupported` only for
/// providers that genuinely publish no quota API.
pub async fn refresh_account_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    if !poll_allowed(now_unix(), poll_backoff_until(state, &member.id)) {
        return Ok(());
    }
    let outcome = refresh_account_usage_inner(state, member).await;
    match outcome {
        Ok(()) => {
            clear_poll_backoff(state, &member.id);
            Ok(())
        }
        Err(QuotaError::RateLimited | QuotaError::RateLimitedDetail(_)) => {
            set_poll_backoff(
                state,
                &member.id,
                now_unix() + USAGE_RATE_LIMIT_BACKOFF_SECS,
            );
            member.record_quota_refresh_failure_with_status("Rate limited (429)", "rate_limited");
            tracing::debug!(account = %member.id, "usage poll rate limited; backing off");
            Ok(())
        }
        Err(error) => {
            if error != QuotaError::Unsupported {
                member.record_quota_refresh_failure(&error.to_string());
            }
            Err(error)
        }
    }
}

async fn refresh_account_usage_inner(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    if member.is_claude_api_key() {
        let billing = member.org_billing.as_ref().ok_or(QuotaError::Unsupported)?;
        return refresh_org_billing_balance(state, member, billing).await;
    }
    match member.kind() {
        ProviderKind::Codex => refresh_codex_usage(state, member).await,
        ProviderKind::Antigravity => refresh_antigravity_usage(state, member).await,
        ProviderKind::Claude => refresh_claude_usage(state, member).await,
        ProviderKind::Cursor => {
            let url = member
                .upstream_override
                .as_deref()
                .map(|base| format!("{}/auth/usage-summary", base.trim_end_matches('/')))
                .unwrap_or_else(|| CURSOR_USAGE_URL.to_string());
            let client = state.try_client_for_member(member).map_err(|error| {
                QuotaError::Upstream(format!("proxy client construction failed: {error}"))
            })?;
            refresh_json_usage(member, &client, &url, parse_cursor_usage_summary).await
        }
        ProviderKind::Kiro => {
            let region = member
                .kiro_region()
                .unwrap_or_else(|| mahoquot_providers::KIRO_DEFAULT_REGION.to_string());
            let profile_arn = member.kiro_profile_arn();
            let url = mahoquot_providers::kiro_usage_url(
                member.upstream_override.as_deref(),
                &region,
                profile_arn.as_deref(),
            );
            let pooled_url = mahoquot_providers::kiro_pooled_usage_url(
                member.upstream_override.as_deref(),
                &region,
                profile_arn.as_deref(),
            );
            let client = state.try_client_for_member(member).map_err(|error| {
                QuotaError::Upstream(format!("proxy client construction failed: {error}"))
            })?;
            refresh_kiro_usage(member, &client, &url, pooled_url.as_deref()).await
        }
        ProviderKind::Vertex => Err(QuotaError::Unsupported),
        ProviderKind::OpenCode => Ok(()),
        ProviderKind::Devin => Err(QuotaError::Unsupported),
        ProviderKind::Generic => refresh_generic_usage(state, member).await,
    }
}

/// Generic accounts expose no per-provider quota API, except hardcoded
/// adapters: Z.AI / Zhipu coding-plan keys (`/api/monitor/usage/quota/limit`),
/// ClinePass, InferX, and xAI. Everything else stays Unsupported so the UI
/// renders "unknown" instead of a fake 0%.
fn coding_plan_quota_url(provider: &str, base: &str) -> Option<String> {
    let origin = coding_plan_origin(base)
        .or_else(|| coding_plan_default_origin(provider).map(str::to_string))?;
    Some(format!("{origin}/api/monitor/usage/quota/limit"))
}

fn coding_plan_origin(base: &str) -> Option<String> {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "api.z.ai" || host == "open.bigmodel.cn" {
        return Some(format!("{}://{host}", url.scheme()));
    }
    None
}

fn coding_plan_default_origin(provider: &str) -> Option<&'static str> {
    match provider.to_ascii_lowercase().as_str() {
        "zai" | "glm" => Some("https://api.z.ai"),
        "zhipu-bigmodel" | "zhipu-bigmodel-coding" => Some("https://open.bigmodel.cn"),
        _ => None,
    }
}

/// Generic accounts expose no per-provider quota API, except the adapters
/// above. Authentication is the account's own API key.
async fn refresh_generic_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    let (provider, models) = match member.generic_models() {
        Some(profile) => profile,
        None => return Err(QuotaError::Unsupported),
    };
    if provider.eq_ignore_ascii_case("ai-studio") {
        return refresh_aistudio2api_usage(state, member).await;
    }
    // InferX is a prepaid wallet rather than a subscription, so its balance is
    // the only quantity the upstream reports.
    if provider.eq_ignore_ascii_case("inferx") {
        let base = member
            .upstream_override
            .clone()
            .or_else(|| member.generic_base_url())
            .unwrap_or_default();
        if base.trim().is_empty() {
            return Err(QuotaError::Unsupported);
        }
        let url = format!("{}/balance", base.trim_end_matches('/'));
        let client = state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?;
        return refresh_json_usage(member, &client, &url, |body, now| {
            parse_inferx_balance(body, now).unwrap_or_default()
        })
        .await;
    }

    // xAI OAuth (SuperGrok / X Premium) accounts share one weekly pool across
    // Grok Chat, Build and the CLI; the Grok CLI's own usage view reads it from
    // the CLI chat proxy with the same OAuth bearer the relay uses.
    if provider.eq_ignore_ascii_case("xai") {
        // Billing never refreshes the OAuth grant. Swallowing a failed refresh
        // made an expired access token look like a permanent rejection.
        let url = member
            .usage_override
            .as_deref()
            .map(|base| format!("{}/v1/billing?format=credits", base.trim_end_matches('/')))
            .unwrap_or_else(|| XAI_USAGE_URL.to_string());
        let client = state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?;
        if state.auth_refresh_enabled && member.is_expired(now_unix()) {
            state
                .refresh_member(member, None)
                .await
                .map_err(|error| QuotaError::Upstream(format!("refresh failed: {error}")))?;
        }
        let used = member.access_token();
        let parse = |body: &serde_json::Value, now: i64| {
            parse_xai_billing_credits(body, now).unwrap_or_default()
        };
        let first = refresh_json_usage(member, &client, &url, parse).await;
        if state.auth_refresh_enabled && first.as_ref().is_err_and(credential_rejection) {
            state
                .refresh_member(member, Some(&used))
                .await
                .map_err(|error| QuotaError::Upstream(format!("refresh failed: {error}")))?;
            return refresh_json_usage(member, &client, &url, parse).await;
        }
        return first;
    }

    let quota_base = member
        .usage_override
        .clone()
        .or_else(|| member.upstream_override.clone())
        .or_else(|| member.generic_base_url())
        .unwrap_or_default();
    if let Some(url) = coding_plan_quota_url(&provider, &quota_base) {
        let client = state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?;
        return refresh_json_usage(member, &client, &url, crate::usage::parse_coding_plan_quota)
            .await;
    }

    let is_clinepass = provider.eq_ignore_ascii_case("cline-pass")
        || models
            .iter()
            .any(|model: &String| model.to_ascii_lowercase().starts_with("cline-pass/"));
    if !is_clinepass {
        return Err(QuotaError::Unsupported);
    }
    let base: String = member
        .usage_override
        .clone()
        .or_else(|| member.upstream_override.clone())
        .or_else(|| member.generic_base_url())
        .unwrap_or_default();
    let url = if base.trim_end_matches('/').ends_with("api.cline.bot/api/v1") {
        CLINEPASS_USAGE_URL.to_string()
    } else {
        return Err(QuotaError::Unsupported);
    };
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    refresh_json_usage(member, &client, &url, |body, now| {
        parse_clinepass_usage_summary(body, now).unwrap_or_default()
    })
    .await
}

fn aistudio_quota_caps_path(state: &AppState) -> std::path::PathBuf {
    if let Ok(raw) = std::env::var("AISTUDIO2API_QUOTA_CAPS_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return std::path::PathBuf::from(trimmed);
        }
    }
    let usage_path = state.usage_state.path();
    if let Some(parent) = usage_path.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("auth") {
            if let Some(grand) = parent.parent() {
                return grand.join("aistudio-quota-caps.json");
            }
        }
        return parent.join("aistudio-quota-caps.json");
    }
    std::path::PathBuf::from("aistudio-quota-caps.json")
}

fn aistudio2api_origin(base: &str) -> Option<String> {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let path = parsed.path().trim_end_matches('/');
    let stripped_path = path.strip_suffix("/v1").unwrap_or(path);
    let mut out = format!("{}://{}", parsed.scheme(), parsed.host_str()?);
    if let Some(port) = parsed.port() {
        out.push_str(&format!(":{port}"));
    }
    if !stripped_path.is_empty() && stripped_path != "/" {
        out.push_str(stripped_path);
    }
    Some(out)
}

fn is_loopback_origin(origin: &str) -> bool {
    reqwest::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1" || h == "[::1]")
}

async fn aistudio2api_get_json(
    client: &reqwest::Client,
    url: &str,
    cookie_header: Option<&str>,
) -> Result<serde_json::Value, QuotaError> {
    let mut req = client.get(url);
    if let Some(cookie) = cookie_header {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    let resp = req
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        let body = resp.text().await.unwrap_or_default();
        return Err(rejected_usage_error(status, &body));
    }
    if !status.is_success() {
        return Err(QuotaError::Upstream(format!(
            "aistudio2api endpoint {url} returned {status}"
        )));
    }
    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))
}

async fn refresh_aistudio2api_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    let base = member
        .usage_override
        .clone()
        .or_else(|| member.upstream_override.clone())
        .or_else(|| member.generic_base_url())
        .unwrap_or_default();
    let Some(origin) = aistudio2api_origin(&base) else {
        return Err(QuotaError::Unsupported);
    };
    let client = if is_loopback_origin(&origin) {
        state.direct_client()
    } else {
        state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?
    };

    let admin_password = std::env::var("AISTUDIO2API_ADMIN_PASSWORD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cookie_header = if let Some(password) = admin_password {
        let username = std::env::var("AISTUDIO2API_ADMIN_USERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "admin".to_string());
        let login_resp = client
            .post(format!("{origin}/api/auth/login"))
            .json(&serde_json::json!({ "username": username, "password": password }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| QuotaError::Upstream(format!("aistudio2api login failed: {e}")))?;
        if login_resp.status() == reqwest::StatusCode::UNAUTHORIZED
            || login_resp.status() == reqwest::StatusCode::FORBIDDEN
        {
            let body = login_resp.text().await.unwrap_or_default();
            return Err(rejected_usage_error(
                reqwest::StatusCode::UNAUTHORIZED,
                &body,
            ));
        }
        let cookies: Vec<String> = login_resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| s.split(';').next().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if cookies.is_empty() {
            None
        } else {
            Some(cookies.join("; "))
        }
    } else {
        None
    };

    let now_unix = now_unix();
    let accounts_url = format!("{origin}/api/accounts");
    let cooldowns_url = format!("{origin}/api/cooldowns");
    let (accounts_res, cooldowns_res) = tokio::join!(
        aistudio2api_get_json(&client, &accounts_url, cookie_header.as_deref()),
        aistudio2api_get_json(&client, &cooldowns_url, cookie_header.as_deref()),
    );
    let accounts_json = accounts_res?;
    let cooldowns_json = cooldowns_res.unwrap_or_else(|_| serde_json::json!({ "cooldowns": [] }));

    let from_rfc3339 = crate::usage::current_pacific_quota_day_start_rfc3339(now_unix);
    let to_rfc3339 = chrono::DateTime::<chrono::Utc>::from_timestamp(now_unix, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default();
    let pairs_url = format!("{origin}/api/usage/pairs?from={from_rfc3339}&to={to_rfc3339}");
    let pairs_json = aistudio2api_get_json(&client, &pairs_url, cookie_header.as_deref())
        .await
        .ok();

    let caps_path = aistudio_quota_caps_path(state);
    let (mut caps, seeded) = crate::usage::AiStudioQuotaCaps::load_or_seed(&caps_path);
    let (usage, changed) = crate::usage::parse_aistudio2api_quota_with_caps(
        &accounts_json,
        &cooldowns_json,
        pairs_json.as_ref(),
        &mut caps,
        now_unix,
    );
    if seeded || changed {
        let caps_to_save = caps;
        let save_path = caps_path;
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = caps_to_save.save_atomic(&save_path) {
                tracing::warn!(path = %save_path.display(), %error, "failed to save aistudio quota caps");
            }
        })
        .await;
    }
    if usage.observed_at_unix.is_none() {
        return Err(QuotaError::Upstream(
            "aistudio2api returned no accounts".to_string(),
        ));
    }
    member.set_usage(usage);
    Ok(())
}

const ANTHROPIC_API_ORIGIN: &str = "https://api.anthropic.com";
const ANTHROPIC_ANALYTICS_BETA: &str = "analytics-usage-cost-2026-08-24";

/// Prepaid balance of the Console organization that owns a Claude API key.
///
/// The analytics cost endpoint totals spend over whole UTC hours and only
/// publishes an hour once it has ended, so the balance is the recorded Console
/// reading minus the spend from the first hour after the reading up to the last
/// finished hour. Starting after the reading keeps spend the Console already
/// deducted from being subtracted twice; the estimate only ever runs high, by
/// the partial hours at either end.
async fn refresh_org_billing_balance(
    state: &AppState,
    member: &Arc<AccountMember>,
    billing: &crate::account::OrgBillingSource,
) -> Result<(), QuotaError> {
    let now = now_unix();
    let start =
        billing.baseline_at_unix + (3600 - billing.baseline_at_unix.rem_euclid(3600)) % 3600;
    let end = now - now.rem_euclid(3600);
    let mut spent_cents = 0.0;
    if end > start {
        let base = member
            .usage_override
            .as_deref()
            .unwrap_or(ANTHROPIC_API_ORIGIN)
            .trim_end_matches('/');
        let client = state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?;
        let hour = |unix: i64| {
            chrono::DateTime::from_timestamp(unix, 0)
                .map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                .unwrap_or_default()
        };
        let (starting_at, ending_at) = (hour(start), hour(end));
        let mut page: Option<String> = None;
        loop {
            let mut params = vec![
                ("starting_at", starting_at.as_str()),
                ("ending_at", ending_at.as_str()),
            ];
            if let Some(cursor) = page.as_deref() {
                params.push(("page", cursor));
            }
            let url = reqwest::Url::parse_with_params(
                &format!("{base}/v1/organizations/analytics/cost"),
                &params,
            )
            .map_err(|error| QuotaError::Upstream(format!("cost url: {error}")))?;
            let response = client
                .get(url)
                .header("x-api-key", &billing.admin_key)
                .header("anthropic-version", "2023-06-01")
                .header("anthropic-beta", ANTHROPIC_ANALYTICS_BETA)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|error| QuotaError::Upstream(error.to_string()))?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                let body = response.text().await.unwrap_or_default();
                return Err(rejected_usage_error(status, &body));
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(QuotaError::RateLimited);
            }
            if !status.is_success() {
                return Err(QuotaError::Upstream(format!(
                    "cost endpoint returned {status}"
                )));
            }
            let body = response
                .json::<serde_json::Value>()
                .await
                .map_err(|error| QuotaError::Upstream(error.to_string()))?;
            let (cents, next) = parse_analytics_cost_page(&body)
                .ok_or_else(|| QuotaError::Upstream("cost payload had no total".to_string()))?;
            spent_cents += cents;
            match next {
                Some(cursor) => page = Some(cursor),
                None => break,
            }
        }
    }
    let balance = ((billing.baseline_usd - spent_cents / 100.0).max(0.0) * 100.0).round() / 100.0;
    member.set_usage(crate::usage::AccountUsage {
        credits_balance: Some(balance),
        has_credits: Some(balance > 0.0),
        observed_at_unix: Some(now),
        refreshed_at_unix: Some(now),
        refresh_status: Some("ok".to_string()),
        ..Default::default()
    });
    Ok(())
}

/// A 401/403 from a usage endpoint, keeping the provider's own reason. The
/// generic text hid causes the operator acts on differently, such as an xAI
/// account blocked for exhausted credits versus a revoked login.
fn rejected_usage_error(status: reqwest::StatusCode, body: &str) -> QuotaError {
    let reason = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.as_str().or_else(|| error.get("message")?.as_str()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.trim().chars().take(200).collect());
    if reason.is_empty() {
        QuotaError::Unauthorized
    } else {
        QuotaError::Upstream(format!("credentials rejected ({status}): {reason}"))
    }
}

fn credential_rejection(error: &QuotaError) -> bool {
    match error {
        QuotaError::Unauthorized => true,
        QuotaError::Upstream(message) => message.starts_with("credentials rejected"),
        _ => false,
    }
}

async fn fetch_usage_json(
    member: &Arc<AccountMember>,
    client: &reqwest::Client,
    url: &str,
) -> Result<serde_json::Value, QuotaError> {
    let mut request = client.get(url);
    let headers = if member.kind() == ProviderKind::Kiro {
        member.build_kiro_control_plane_headers()
    } else {
        member.build_upstream_headers()
    };
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| QuotaError::Upstream(error.to_string()))?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        let body = response.text().await.unwrap_or_default();
        return Err(rejected_usage_error(status, &body));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(QuotaError::RateLimited);
    }
    if !status.is_success() {
        return Err(QuotaError::Upstream(format!(
            "quota endpoint returned {status}"
        )));
    }
    response
        .json::<serde_json::Value>()
        .await
        .map_err(|error| QuotaError::Upstream(error.to_string()))
}

fn kiro_payload_needs_pooled_fallback(body: &serde_json::Value) -> bool {
    let sub_type = body
        .pointer("/subscriptionInfo/type")
        .and_then(|v| v.as_str());
    let is_pool = matches!(sub_type, Some("CREDIT_POOL") | Some("KIRO_POOLING_SEAT"));
    if !is_pool {
        return false;
    }
    let has_pooled = body
        .get("usageBreakdownList")
        .or_else(|| body.get("usage_breakdown_list"))
        .and_then(|v| v.as_array())
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("dimensionType")
                    .and_then(|v| v.as_str())
                    .is_some_and(|dim| dim.eq_ignore_ascii_case("POOLED"))
            })
        });
    !has_pooled
}

async fn refresh_kiro_usage(
    member: &Arc<AccountMember>,
    client: &reqwest::Client,
    url: &str,
    pooled_url: Option<&str>,
) -> Result<(), QuotaError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let mut body = fetch_usage_json(member, client, url).await?;
    if kiro_payload_needs_pooled_fallback(&body) {
        if let Some(fallback_url) = pooled_url {
            if let Ok(pooled_body) = fetch_usage_json(member, client, fallback_url).await {
                if !kiro_payload_needs_pooled_fallback(&pooled_body)
                    && pooled_body
                        .get("usageBreakdownList")
                        .and_then(|v| v.as_array())
                        .is_some_and(|items| !items.is_empty())
                {
                    body = pooled_body;
                }
            }
        }
    }
    let mut usage = parse_kiro_usage_summary(&body, now_unix);
    if usage.observed_at_unix.is_none() {
        return Err(QuotaError::Upstream(
            "quota payload had no usage".to_string(),
        ));
    }
    usage.refreshed_at_unix = Some(now_unix);
    usage.refresh_status = Some("ok".to_string());
    usage.last_refresh_error = None;
    let kiro_recovered = usage.has_available_kiro_credits();
    member.set_usage(usage);
    if kiro_recovered {
        member.clear_model_cooldowns();
    }
    Ok(())
}

async fn refresh_json_usage(
    member: &Arc<AccountMember>,
    client: &reqwest::Client,
    url: &str,
    parser: fn(&serde_json::Value, i64) -> crate::usage::AccountUsage,
) -> Result<(), QuotaError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let body = fetch_usage_json(member, client, url).await?;
    let mut usage = parser(&body, now_unix);
    if usage.observed_at_unix.is_none() {
        return Err(QuotaError::Upstream(
            "quota payload had no usage".to_string(),
        ));
    }
    usage.refreshed_at_unix = Some(now_unix);
    usage.refresh_status = Some("ok".to_string());
    usage.last_refresh_error = None;
    let kiro_recovered = member.kind() == ProviderKind::Kiro && usage.has_available_kiro_credits();
    member.set_usage(usage);
    if kiro_recovered {
        member.clear_model_cooldowns();
    }
    Ok(())
}

/// Claude subscription quota, polled rather than scraped off relayed responses.
///
/// The relay only sees `anthropic-ratelimit-unified-*` when traffic actually
/// flows through this gateway, which leaves an idle account permanently blank;
/// this endpoint is what Claude Code's own usage display reads.
async fn refresh_claude_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    if state.auth_refresh_enabled && member.is_expired(now_unix()) {
        if member.is_grant_rejected() {
            state
                .claude_auto_reauth
                .trigger_from_ref(member, "quota_refresh_expired_grant");
            return Err(QuotaError::Upstream(
                "refresh grant rejected; re-authentication required".into(),
            ));
        }
        match state.refresh_member(member, None).await {
            Ok(_) => {}
            Err(err) => {
                if err.is_grant_rejection() {
                    member.mark_grant_rejected();
                    member.set_health(mahoquot_types::Health::AuthFailed);
                    state
                        .claude_auto_reauth
                        .trigger_from_ref(member, "quota_refresh");
                    return Err(QuotaError::Upstream(format!("refresh failed: {err}")));
                }
            }
        }
    }
    let used = member.access_token();
    match try_claude_usage(state, member).await {
        Err(QuotaError::Unauthorized) if state.auth_refresh_enabled => {
            if member.is_grant_rejected() {
                member.set_health(mahoquot_types::Health::AuthFailed);
                state
                    .claude_auto_reauth
                    .trigger_from_ref(member, "quota_refresh_401_grant_rejected");
                return Err(QuotaError::Upstream(
                    "refresh grant rejected; re-authentication required".into(),
                ));
            }
            if let Err(err) = state.refresh_member(member, Some(&used)).await {
                if err.is_grant_rejection() {
                    member.mark_grant_rejected();
                    member.set_health(mahoquot_types::Health::AuthFailed);
                    state
                        .claude_auto_reauth
                        .trigger_from_ref(member, "quota_refresh");
                }
                return Err(QuotaError::Upstream(format!("refresh failed: {err}")));
            }
            try_claude_usage(state, member).await
        }
        other => other,
    }
}

async fn try_claude_usage(state: &AppState, member: &Arc<AccountMember>) -> Result<(), QuotaError> {
    // Relay deployments authenticate with a static key and publish cumulative
    // counters from /v1/usage/self instead of subscription windows. Gated on
    // the account's target API so generic API keys stay untouched.
    if let Some(key) = relay_usage_key(member) {
        // Poll the usage front door when one is pinned; chat still uses the
        // upstream_override target.
        let bases = relay_usage_bases(
            member.usage_override.as_deref(),
            member.upstream_override.as_deref(),
        );
        if bases.is_empty() {
            return Err(QuotaError::Upstream(
                "relay account has no upstream_override".into(),
            ));
        }
        let client = state.try_client_for_member(member).map_err(|error| {
            QuotaError::Upstream(format!("proxy client construction failed: {error}"))
        })?;
        let mut last_missing: Option<String> = None;
        for base in bases {
            let resp = client
                .get(format!("{base}/v1/usage/self"))
                .header("x-api-key", key.clone())
                .header("anthropic-version", "2023-06-01")
                .header("Accept", "application/json")
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| QuotaError::Upstream(e.to_string()))?;
            let status = resp.status();
            // Only a missing endpoint advances to the next candidate: an auth or
            // throttle answer is a fact about this key, not about the host.
            if status == reqwest::StatusCode::NOT_FOUND {
                last_missing = Some(format!("usage http {status} at {base}"));
                continue;
            }
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(QuotaError::Unauthorized);
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(QuotaError::RateLimited);
            }
            if !status.is_success() {
                return Err(QuotaError::Upstream(format!("usage http {status}")));
            }
            let payload: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| QuotaError::Upstream(e.to_string()))?;
            let totals = crate::usage::parse_relay_usage(&payload).ok_or_else(|| {
                QuotaError::Upstream("usage payload had no cumulative counters".into())
            })?;
            let now = now_unix();
            let usage_samples = state.usage_samples.clone();
            let member_id = member.id.clone();
            let sample = crate::usage::UsageSample {
                unix: now,
                requests: totals.requests,
                tokens: totals.tokens,
                cost_usd: totals.total_cost_usd,
            };
            let windows = tokio::task::spawn_blocking(move || {
                usage_samples.push_and_deltas(&member_id, sample)
            })
            .await
            .map_err(|e| QuotaError::Upstream(e.to_string()))?;
            let mut usage =
                crate::usage::parse_relay_account_usage_with_deltas(&payload, totals, windows, now);
            // Without these, `set_usage` inherits the previous failure's status
            // and error text, so one transient send error stays on screen forever.
            usage.refreshed_at_unix = Some(now);
            usage.refresh_status = Some("ok".to_string());
            usage.last_refresh_error = None;
            member.set_usage(usage);
            return Ok(());
        }
        return Err(QuotaError::Upstream(
            last_missing.unwrap_or_else(|| "relay usage endpoint not found".into()),
        ));
    }
    let token = member.access_token();
    if token.is_empty() {
        return Err(QuotaError::Unauthorized);
    }
    let base = member
        .usage_override
        .as_deref()
        .or(member.upstream_override.as_deref())
        .unwrap_or(CLAUDE_API_BASE)
        .trim_end_matches('/');

    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let resp = client
        .get(format!("{base}{CLAUDE_USAGE_PATH}?cedar_ember=1"))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", CLAUDE_OAUTH_BETA)
        .header("Accept", "application/json")
        .header("user-agent", claude_cli_user_agent())
        .header("x-app", "cli")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(QuotaError::Unauthorized);
    }
    // Anthropic throttles this endpoint hard and gives no Retry-After. A 429 is
    // a stale read, not a quota fact, so the previous snapshot is left alone
    // and the account backs off instead of keeping the throttle hot.
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(QuotaError::RateLimited);
    }
    if !status.is_success() {
        return Err(QuotaError::Upstream(format!("usage http {status}")));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    let mut parsed = crate::usage::parse_claude_usage_summary(&body, now_unix());
    if parsed.observed_at_unix.is_none() {
        return Err(QuotaError::Upstream("usage payload had no windows".into()));
    }
    parsed.refreshed_at_unix = Some(now_unix());
    parsed.refresh_status = Some("ok".to_string());
    parsed.last_refresh_error = None;
    let previous_weekly_reset = member.usage_snapshot().secondary.reset_at_unix;
    let next_weekly_reset = parsed.secondary.reset_at_unix;
    member.set_claude_reset_offer(parse_cedar_ember_status(&body));
    member.set_usage(parsed);
    if previous_weekly_reset != next_weekly_reset {
        state.claude_reset_order.invalidate();
    }
    Ok(())
}

/// Antigravity's per-model-group quota.
///
/// Body is `{"project": <project_id>}`; the response carries a
/// `remainingFraction` per bucket which `parse_antigravity_quota_summary`
/// converts to the consumed orientation used everywhere else.
async fn refresh_antigravity_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    // Mirrors the relay's auth handling: refresh a known-expired token up
    // front, then retry once if the quota verb still answers 401.
    if state.auth_refresh_enabled && member.is_expired(now_unix()) {
        let _ = state.refresh_member(member, None).await;
    }
    // Capture the token actually used, so a 401 retry can present it and force
    // a refresh; `refresh_member(_, None)` is a no-op unless the clock already
    // says expired, which is exactly the case a 401 contradicts.
    let used = member.access_token();
    match try_antigravity_quota(state, member).await {
        Err(QuotaError::Unauthorized) if state.auth_refresh_enabled => {
            let refreshed = state
                .refresh_member(member, Some(&used))
                .await
                .map_err(|e| QuotaError::Upstream(format!("refresh failed: {e}")))?;
            tracing::debug!(account = %member.id, refreshed, "quota 401 retry");
            try_antigravity_quota(state, member).await
        }
        other => other,
    }
}

async fn try_antigravity_quota(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    let token = member.access_token();
    if token.is_empty() {
        return Err(QuotaError::Unauthorized);
    }
    let project = {
        let guard = member
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            crate::account::ProviderAccount::Antigravity(a) => a.project_id.clone(),
            _ => return Err(QuotaError::Unsupported),
        }
    };

    let override_base = member
        .usage_override
        .as_deref()
        .or(member.upstream_override.as_deref());
    let quota_base = override_base.unwrap_or(mahoquot_providers::ANTIGRAVITY_UPSTREAM_BASE);
    let url = mahoquot_providers::antigravity_quota_summary_url(quota_base);

    let previous_availability = member
        .usage
        .read()
        .ok()
        .and_then(|u| u.model_availability.clone());

    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", mahoquot_providers::ANTIGRAVITY_USER_AGENT)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "project": project }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        // Carry the upstream message: Antigravity distinguishes a throttle from
        // an unlicensed project only in the body, and both arrive as 4xx.
        let detail = resp.text().await.unwrap_or_default();
        let detail = detail.replace('\n', " ");
        let detail = detail.trim();
        // cloudcode-pa gates this verb on the Antigravity client User-Agent and
        // answers 403 "You do not have a valid license of this product" when it
        // is absent. That is a client-identification failure, not a credential
        // or licensing one, so it is surfaced separately from Unauthorized.
        if status == reqwest::StatusCode::FORBIDDEN && detail.contains("valid license") {
            return Err(QuotaError::Upstream("quota rejected client (403)".into()));
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            tracing::debug!(%status, detail = %snippet(detail, 240), "antigravity quota rejected");
            return Err(QuotaError::Unauthorized);
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(QuotaError::RateLimited);
        }
        return Err(QuotaError::Upstream(format!(
            "quota http {status}: {}",
            snippet(detail, 160)
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    let mut usage = crate::usage::parse_antigravity_quota_summary(&body, now_unix());

    // Fetch plan tier (loadCodeAssist) and dynamic model discovery
    // (fetchAvailableModels) concurrently once retrieveUserQuotaSummary
    // has validated the token.
    let load_base = override_base.unwrap_or(mahoquot_providers::ANTIGRAVITY_LOAD_BASE);
    let load_url = format!(
        "{}/v1internal:loadCodeAssist",
        load_base.trim_end_matches('/')
    );
    let models_base = override_base.unwrap_or(mahoquot_providers::ANTIGRAVITY_UPSTREAM_BASE);
    let models_url = format!(
        "{}/v1internal:fetchAvailableModels",
        models_base.trim_end_matches('/')
    );
    let load_fut = async {
        let resp = client
            .post(&load_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("User-Agent", mahoquot_providers::ANTIGRAVITY_USER_AGENT)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({}))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<serde_json::Value>().await.ok()
    };
    let models_fut = async {
        let resp = client
            .post(&models_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("User-Agent", mahoquot_providers::ANTIGRAVITY_USER_AGENT)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({ "project": &project }))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<serde_json::Value>().await.ok()
    };
    let (load_data, models_data) = tokio::join!(load_fut, models_fut);

    if let Some(load_data) = load_data {
        let paid = load_data.get("paidTier");
        let tid = paid
            .and_then(|p| p.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let tname = paid
            .and_then(|p| p.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tid.contains("ultra") || tname.to_lowercase().contains("ultra") {
            usage.plan_type = Some("Ultra".to_string());
        } else if tid.contains("pro") || tname.to_lowercase().contains("pro") {
            usage.plan_type = Some("Pro".to_string());
        } else if !tname.is_empty() {
            usage.plan_type = Some(tname.to_string());
        } else {
            let curr = load_data.get("currentTier");
            let cid = curr
                .and_then(|c| c.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let cname = curr
                .and_then(|c| c.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if cid.contains("ultra") || cname.to_lowercase().contains("ultra") {
                usage.plan_type = Some("Ultra".to_string());
            } else if cid.contains("pro") || cname.to_lowercase().contains("pro") {
                usage.plan_type = Some("Pro".to_string());
            } else if cid == "free-tier" {
                usage.plan_type = Some("Free".to_string());
            }
        }
    }

    usage.model_availability = previous_availability.clone();
    if let Some(models_data) = models_data {
        let mut models_map = std::collections::BTreeMap::new();
        if let Some(models_obj) = models_data.get("models").and_then(|v| v.as_object()) {
            for (model_id, details) in models_obj {
                // Upstream advertises variants the account is not entitled to
                // with a `-disabled` suffix; requests to them answer 404, so
                // they must never reach the published catalog.
                if crate::usage::is_disabled_variant_id(model_id) {
                    continue;
                }
                let text = |key: &str| {
                    details
                        .get(key)
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                };
                models_map.insert(
                    model_id.clone(),
                    crate::usage::ModelAvailability {
                        available: Some(true),
                        available_at: None,
                        credits_would_enable: None,
                        // `ModelDetails.model` is the enum the client
                        // echoes in `labels.model_enum`. Keeping it
                        // keyed by the variant id is what makes the
                        // lookup variant-accurate.
                        model_enum: text("model"),
                        api_provider: text("apiProvider"),
                        model_provider: text("modelProvider"),
                        display_name: text("displayName"),
                    },
                );
            }
            usage.model_availability = Some(models_map);
        }
    }

    let availability_changed = usage.model_availability != previous_availability;
    usage.refreshed_at_unix = Some(now_unix());
    usage.refresh_status = Some("ok".to_string());
    usage.last_refresh_error = None;
    member.set_usage(usage);

    if availability_changed {
        let runtime = Arc::clone(&state.runtime);
        tokio::task::spawn_blocking(move || runtime.trigger_coalesced_refresh())
            .await
            .map_err(|error| {
                QuotaError::Upstream(format!("model catalog publication failed: {error}"))
            })?
            .map_err(|error| {
                QuotaError::Upstream(format!("model catalog publication failed: {error}"))
            })?;
    }
    Ok(())
}

async fn refresh_codex_usage(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    let token = member.access_token();
    if token.is_empty() {
        return Err(QuotaError::Unauthorized);
    }
    let account_id = codex_account_id(member);

    let usage_url = member
        .upstream_override
        .as_deref()
        .map(|base| format!("{}/backend-api/wham/usage", base.trim_end_matches('/')))
        .unwrap_or_else(|| CODEX_USAGE_URL.to_string());
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let mut req = client
        .get(usage_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", CODEX_USER_AGENT)
        .timeout(Duration::from_secs(20));
    if !account_id.is_empty() {
        req = req.header("ChatGPT-Account-Id", &account_id);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    let status = resp.status();
    if let Some(error) = codex_usage_status_error(status) {
        return Err(error);
    }
    if !status.is_success() {
        return Err(QuotaError::Upstream(format!("usage http {status}")));
    }
    let parsed: WhamUsage = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    let now = now_unix();
    let mut usage = parsed.into_account_usage(now);
    usage.refreshed_at_unix = Some(now);
    usage.refresh_status = Some("ok".to_string());
    usage.last_refresh_error = None;
    if usage.reset_credits_available.unwrap_or(0) > 0 {
        // Enrichment only: an account with credits still has a valid quota
        // snapshot when the expiry endpoint is unreachable, so a failure here
        // costs the per-credit detail and nothing else.
        usage.reset_credits = fetch_codex_reset_credits(state, member, &token, &account_id, now)
            .await
            .unwrap_or_default();
    }
    member.set_usage(usage);
    if member.release_codex_cooldown_if_quota_free(now) {
        tracing::info!(account = %member.id, "codex quota available again; cooldown lifted");
    }
    Ok(())
}

fn codex_usage_status_error(status: reqwest::StatusCode) -> Option<QuotaError> {
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Some(QuotaError::Unauthorized)
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Some(QuotaError::RateLimited),
        _ => None,
    }
}

/// Read each banked reset credit's grant and expiry.
///
/// `wham/usage` carries only the count, and a credit lapses ~30 days after it
/// is granted, so the expiry is the difference between "you have 2 resets" and
/// "use one this week or lose it".
async fn fetch_codex_reset_credits(
    state: &AppState,
    member: &Arc<AccountMember>,
    token: &str,
    account_id: &str,
    now_unix: i64,
) -> Result<Vec<ResetCredit>, QuotaError> {
    let url = member
        .upstream_override
        .as_deref()
        .map(|base| {
            format!(
                "{}/backend-api/wham/rate-limit-reset-credits",
                base.trim_end_matches('/')
            )
        })
        .unwrap_or_else(|| CODEX_RESET_CREDITS_URL.to_string());
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let mut req = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", CODEX_USER_AGENT)
        .timeout(Duration::from_secs(20));
    if !account_id.is_empty() {
        req = req.header("ChatGPT-Account-Id", account_id);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(QuotaError::Upstream(format!(
            "reset credits http {}",
            resp.status()
        )));
    }
    let parsed: WhamResetCreditList = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(e.to_string()))?;
    Ok(parsed.into_available(now_unix))
}

async fn try_consume_reset_credit(
    state: &AppState,
    member: &Arc<AccountMember>,
    redeem_id: &str,
) -> Result<(reqwest::StatusCode, String), QuotaError> {
    let token = member.access_token();
    if token.is_empty() {
        return Err(QuotaError::Unauthorized);
    }
    let account_id = codex_account_id(member);
    let reset_url = member
        .upstream_override
        .as_deref()
        .map(|base| {
            format!(
                "{}/backend-api/wham/rate-limit-reset-credits/consume",
                base.trim_end_matches('/')
            )
        })
        .unwrap_or_else(|| CODEX_RESET_URL.to_string());
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let mut req = client
        .post(reset_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", CODEX_USER_AGENT)
        .timeout(Duration::from_secs(20));
    if !account_id.is_empty() {
        req = req.header("Chatgpt-Account-Id", &account_id);
    }
    let resp = req
        .json(&serde_json::json!({ "redeem_request_id": redeem_id }))
        .send()
        .await
        .map_err(|e| QuotaError::Network(e.to_string()))?;
    let status = resp.status();
    let body = if status.is_success() {
        String::new()
    } else {
        resp.text().await.unwrap_or_default()
    };
    Ok((status, body))
}

fn reset_upstream_error(status: reqwest::StatusCode, body: &str) -> QuotaError {
    let snippet: String = body.trim().chars().take(200).collect();
    QuotaError::Upstream(if snippet.is_empty() {
        format!("reset http {status}")
    } else {
        format!("reset http {status}: {snippet}")
    })
}

/// Spend one reset credit to force-clear the account's 5h window.
pub async fn consume_reset_credit(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    consume_reset_credit_with_grant(state, member, None).await
}

/// Spend a reset credit, optionally targeting a specific provider grant id
/// (supported by Anthropic Claude `cedar_ember` offers).
pub async fn consume_reset_credit_with_grant(
    state: &AppState,
    member: &Arc<AccountMember>,
    grant_id: Option<&str>,
) -> Result<(), QuotaError> {
    let normalized_grant_id = grant_id
        .map(str::trim)
        .filter(|id| !id.is_empty());
    match member.kind() {
        ProviderKind::Codex => consume_codex_reset_credit(state, member).await,
        ProviderKind::Claude => {
            consume_claude_reset_credit(state, member, normalized_grant_id).await
        }
        _ => Err(QuotaError::Unsupported),
    }
}

async fn consume_codex_reset_credit(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<(), QuotaError> {
    if member.usage_snapshot().reset_credits_available == Some(0) {
        return Err(QuotaError::NoCredit);
    }
    if member.access_token().is_empty() {
        return Err(QuotaError::Unauthorized);
    }
    if state.auth_refresh_enabled && member.is_expired(now_unix()) {
        state
            .refresh_member(member, None)
            .await
            .map_err(|e| QuotaError::Upstream(format!("reset token refresh failed: {e}")))?;
    }

    let redeem_id = uuid_v4();
    let used_token = member.access_token();
    let (status, body) = try_consume_reset_credit(state, member, &redeem_id).await?;
    match reset_attempt_policy(status, false, &body) {
        ResetAttemptPolicy::Success => {}
        ResetAttemptPolicy::RefreshAndRetry if state.auth_refresh_enabled => {
            state
                .refresh_member(member, Some(&used_token))
                .await
                .map_err(|e| QuotaError::Upstream(format!("reset token refresh failed: {e}")))?;
            let retry_id = retain_redeem_request_id(&redeem_id, &uuid_v4());
            let (retry_status, retry_body) =
                try_consume_reset_credit(state, member, &retry_id).await?;
            match reset_attempt_policy(retry_status, true, &retry_body) {
                ResetAttemptPolicy::Success => {}
                ResetAttemptPolicy::Unauthorized | ResetAttemptPolicy::RefreshAndRetry => {
                    return Err(QuotaError::Unauthorized)
                }
                ResetAttemptPolicy::NoCredit => return Err(QuotaError::NoCredit),
                ResetAttemptPolicy::RateLimited => return Err(QuotaError::RateLimited),
                ResetAttemptPolicy::Upstream => {
                    return Err(reset_upstream_error(retry_status, &retry_body))
                }
            }
        }
        ResetAttemptPolicy::RefreshAndRetry | ResetAttemptPolicy::Unauthorized => {
            return Err(QuotaError::Unauthorized)
        }
        ResetAttemptPolicy::NoCredit => return Err(QuotaError::NoCredit),
        ResetAttemptPolicy::RateLimited => return Err(QuotaError::RateLimited),
        ResetAttemptPolicy::Upstream => return Err(reset_upstream_error(status, &body)),
    }
    let _ = refresh_account_usage(state, member).await;
    Ok(())
}

/// Spend one of Anthropic's own reset grants ("cedar_ember") on a Claude
/// OAuth account.
///
/// Uses cached organization uuid and the latest `cedar_ember` offer captured by
/// normal usage polling so spending a credit does not hammer Anthropic's
/// heavily throttled `/api/oauth/usage?cedar_ember=1` or `/api/oauth/profile`
/// endpoints on every click. If an auto-selected cached grant is rejected as
/// stale (`already_used`/`cooldown`), the cache is invalidated and one live
/// offer fetch is attempted.
async fn consume_claude_reset_credit(
    state: &AppState,
    member: &Arc<AccountMember>,
    requested_grant_id: Option<&str>,
) -> Result<(), QuotaError> {
    // Resets are an Anthropic OAuth grant. A relay account carries a static
    // key and no token pair, so there is nothing to spend and nothing to ask.
    if member.relay_api_key().is_some() || member.access_token().is_empty() {
        return Err(QuotaError::Unsupported);
    }
    if member.usage_snapshot().reset_credits_available == Some(0) {
        return Err(QuotaError::NoCredit);
    }
    if state.auth_refresh_enabled && member.is_expired(now_unix()) {
        state
            .refresh_member(member, None)
            .await
            .map_err(|e| QuotaError::Upstream(format!("reset token refresh failed: {e}")))?;
    }
    let used_token = member.access_token();
    let spent_grant_id = match claim_claude_reset_grant(state, member, requested_grant_id).await {
        Err(QuotaError::Unauthorized) if state.auth_refresh_enabled => {
            state
                .refresh_member(member, Some(&used_token))
                .await
                .map_err(|e| QuotaError::Upstream(format!("reset token refresh failed: {e}")))?;
            claim_claude_reset_grant(state, member, requested_grant_id).await?
        }
        other => other?,
    };
    member.record_spent_reset_credit(Some(&spent_grant_id));
    let _ = refresh_account_usage(state, member).await;
    Ok(())
}

/// One claim attempt: resolve the org (cached), pick a spendable grant (explicit
/// or cached offer, fetching live only on cache miss), and post it.
async fn claim_claude_reset_grant(
    state: &AppState,
    member: &Arc<AccountMember>,
    requested_grant_id: Option<&str>,
) -> Result<String, QuotaError> {
    let organization = match member.claude_organization_uuid() {
        Some(cached) => cached,
        None => {
            let fetched = claude_organization_uuid(state, member).await?;
            member.set_claude_organization_uuid(Some(fetched.clone()));
            fetched
        }
    };

    let (grant_id, used_cached_offer) = if let Some(explicit) = requested_grant_id {
        (explicit.to_string(), false)
    } else if let Some(cached_offer) = member.claude_reset_offer() {
        if let Some(id) = select_claude_grant(&cached_offer) {
            (id, true)
        } else {
            let live_offer = claude_reset_offer(state, member).await?;
            member.set_claude_reset_offer(Some(live_offer.clone()));
            let id = select_claude_grant(&live_offer).ok_or(QuotaError::NoCredit)?;
            (id, false)
        }
    } else {
        let live_offer = claude_reset_offer(state, member).await?;
        member.set_claude_reset_offer(Some(live_offer.clone()));
        let id = select_claude_grant(&live_offer).ok_or(QuotaError::NoCredit)?;
        (id, false)
    };

    let request_id = uuid_v4();
    let (code, body) =
        try_claim_claude_reset(state, member, &organization, &grant_id, &request_id).await?;
    match claude_claim_outcome(code, &body) {
        ResetAttemptPolicy::Success => {
            member.set_claude_reset_offer(None);
            Ok(grant_id)
        }
        ResetAttemptPolicy::RefreshAndRetry | ResetAttemptPolicy::Unauthorized => {
            Err(QuotaError::Unauthorized)
        }
        ResetAttemptPolicy::NoCredit => {
            member.set_claude_reset_offer(None);
            if used_cached_offer {
                let fresh_offer = claude_reset_offer(state, member).await?;
                member.set_claude_reset_offer(Some(fresh_offer.clone()));
                if let Some(fresh_grant_id) =
                    select_claude_grant(&fresh_offer).filter(|id| id != &grant_id)
                {
                    let retry_request_id = uuid_v4();
                    let (retry_code, retry_body) = try_claim_claude_reset(
                        state,
                        member,
                        &organization,
                        &fresh_grant_id,
                        &retry_request_id,
                    )
                    .await?;
                    return match claude_claim_outcome(retry_code, &retry_body) {
                        ResetAttemptPolicy::Success => {
                            member.set_claude_reset_offer(None);
                            Ok(fresh_grant_id)
                        }
                        ResetAttemptPolicy::RefreshAndRetry | ResetAttemptPolicy::Unauthorized => {
                            Err(QuotaError::Unauthorized)
                        }
                        ResetAttemptPolicy::NoCredit => Err(QuotaError::NoCredit),
                        ResetAttemptPolicy::RateLimited => {
                            Err(claude_rate_limited_error("claude reset", &retry_body))
                        }
                        ResetAttemptPolicy::Upstream => {
                            Err(claude_claim_rejection(retry_code, &retry_body))
                        }
                    };
                }
            }
            Err(QuotaError::NoCredit)
        }
        ResetAttemptPolicy::RateLimited => Err(claude_rate_limited_error("claude reset", &body)),
        ResetAttemptPolicy::Upstream => Err(claude_claim_rejection(code, &body)),
    }
}

fn claude_rate_limited_error(source: &str, body: &str) -> QuotaError {
    let snippet: String = body.trim().chars().take(200).collect();
    if snippet.is_empty() {
        QuotaError::RateLimited
    } else {
        QuotaError::RateLimitedDetail(format!("{source} rate limited (429): {snippet}"))
    }
}

/// \`GET /api/oauth/profile\` -> \`organization.uuid\`.
///
/// The claim is posted per organization and the auth file stores only the
/// account id, so this is the sole authoritative source.
async fn claude_organization_uuid(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<String, QuotaError> {
    let token = member.access_token();
    let base = claude_api_base(member);
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let resp = client
        .get(format!("{base}{CLAUDE_PROFILE_PATH}"))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", CLAUDE_OAUTH_BETA)
        .header("user-agent", claude_cli_user_agent())
        .header("x-app", "cli")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| QuotaError::Network(e.to_string()))?;
    match resp.status() {
        status if status.is_success() => {}
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            return Err(QuotaError::Unauthorized)
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => {
            let body = resp.text().await.unwrap_or_default();
            return Err(claude_rate_limited_error("claude profile", &body));
        }
        status => {
            return Err(QuotaError::Upstream(format!(
                "claude profile http {status}"
            )))
        }
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(format!("claude profile unreadable: {e}")))?;
    body.get("organization")
        .and_then(|org| org.get("uuid"))
        .and_then(serde_json::Value::as_str)
        .filter(|uuid| !uuid.is_empty())
        .map(str::to_string)
        .ok_or_else(|| QuotaError::Upstream("claude profile carried no organization uuid".into()))
}

/// The account's current reset offer, read with the CLI profile so the block
/// is actually populated.
async fn claude_reset_offer(
    state: &AppState,
    member: &Arc<AccountMember>,
) -> Result<CedarEmberStatus, QuotaError> {
    let token = member.access_token();
    let base = claude_api_base(member);
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let resp = client
        .get(format!("{base}{CLAUDE_USAGE_PATH}?cedar_ember=1"))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", CLAUDE_OAUTH_BETA)
        .header("user-agent", claude_cli_user_agent())
        .header("x-app", "cli")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| QuotaError::Network(e.to_string()))?;
    match resp.status() {
        status if status.is_success() => {}
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            return Err(QuotaError::Unauthorized)
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => {
            set_poll_backoff(
                state,
                &member.id,
                now_unix() + USAGE_RATE_LIMIT_BACKOFF_SECS,
            );
            let body = resp.text().await.unwrap_or_default();
            return Err(claude_rate_limited_error("claude usage", &body));
        }
        status => return Err(QuotaError::Upstream(format!("claude usage http {status}"))),
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| QuotaError::Upstream(format!("claude usage unreadable: {e}")))?;
    parse_cedar_ember_status(&body)
        .ok_or_else(|| QuotaError::Upstream("claude reset offer missing".into()))
}

/// The grant to spend: the one Anthropic names as next, else any that still
/// has uses left. Paused grants are never claimed.
pub fn select_claude_grant(status: &CedarEmberStatus) -> Option<String> {
    if status.eligible != Some(true) {
        return None;
    }
    let spendable =
        |grant: &&CedarEmberGrant| grant.paused != Some(true) && grant.resets_left.unwrap_or(0) > 0;
    if let Some(id) = status.next_grant_id.as_deref() {
        if status
            .grants
            .iter()
            .filter(spendable)
            .any(|grant| grant.id.as_deref() == Some(id))
        {
            return Some(id.to_string());
        }
    }
    status
        .grants
        .iter()
        .filter(spendable)
        .filter_map(|grant| grant.id.clone())
        .next()
}

/// Anthropic rejects a malformed id outright, so the claim is validated here
/// instead of spending a request the upstream will refuse.
pub fn claude_grant_id_is_well_formed(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

async fn try_claim_claude_reset(
    state: &AppState,
    member: &Arc<AccountMember>,
    organization: &str,
    grant_id: &str,
    request_id: &str,
) -> Result<(reqwest::StatusCode, String), QuotaError> {
    if !claude_grant_id_is_well_formed(grant_id) {
        return Err(QuotaError::NoCredit);
    }
    let token = member.access_token();
    let base = claude_api_base(member);
    let client = state.try_client_for_member(member).map_err(|error| {
        QuotaError::Upstream(format!("proxy client construction failed: {error}"))
    })?;
    let resp = client
        .post(format!(
            "{base}{CLAUDE_RESET_PATH}/{organization}/reset_rate_limits"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", CLAUDE_OAUTH_BETA)
        .header("Content-Type", "application/json")
        .header("user-agent", claude_cli_user_agent())
        .header("x-app", "cli")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(25))
        .json(&serde_json::json!({
            "program": CLAUDE_RESET_PROGRAM,
            "grant_id": grant_id,
            "request_id": request_id,
        }))
        .send()
        .await
        .map_err(|e| QuotaError::Network(e.to_string()))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

/// Classify a claim response.
///
/// The verb answers 200 with a \`result\` verdict even when nothing was spent, so
/// a plain success check would report a reset that never happened.
pub fn claude_claim_outcome(status: reqwest::StatusCode, body: &str) -> ResetAttemptPolicy {
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return ResetAttemptPolicy::Unauthorized;
    }
    // A throttle says nothing about how many grants are left, so it must not be
    // folded into `NoCredit` (which becomes a 409 "no resets" answer).
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return ResetAttemptPolicy::RateLimited;
    }
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    match parsed
        .as_ref()
        .and_then(|v| v.get("result"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
    {
        "reset" => ResetAttemptPolicy::Success,
        "already_used" | "cooldown" => ResetAttemptPolicy::NoCredit,
        _ => ResetAttemptPolicy::Upstream,
    }
}

fn claude_claim_rejection(status: reqwest::StatusCode, body: &str) -> QuotaError {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let result = parsed
        .get("result")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("error");
    let reason = parsed
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    QuotaError::Rejected(if reason.is_empty() {
        format!("claude reset refused: {result} (http {status})")
    } else {
        format!("claude reset refused: {result}: {reason} (http {status})")
    })
}

pub fn reset_error_status(error: &QuotaError) -> reqwest::StatusCode {
    match error {
        QuotaError::Unsupported => reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        QuotaError::Unauthorized => reqwest::StatusCode::UNAUTHORIZED,
        QuotaError::NoCredit | QuotaError::Rejected(_) => reqwest::StatusCode::CONFLICT,
        QuotaError::RateLimited | QuotaError::RateLimitedDetail(_) => {
            reqwest::StatusCode::TOO_MANY_REQUESTS
        }
        QuotaError::Network(_) | QuotaError::Upstream(_) => reqwest::StatusCode::BAD_GATEWAY,
    }
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub async fn refresh_all_usage(state: &Arc<AppState>) {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(8));
    let mut tasks = Vec::new();
    for m in state.pool.load().members.clone() {
        if mahoquot_types::PoolMember::health(m.as_ref()) == mahoquot_types::Health::Disabled {
            continue;
        }
        let state = Arc::clone(state);
        let semaphore = Arc::clone(&semaphore);
        tasks.push(tokio::spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            // Logged rather than discarded: a silently failing quota poll is
            // indistinguishable from a provider that reports no quota.
            let result = refresh_account_usage(&state, &m).await;
            // The same account failing the same way every poll is one
            // condition, not one event per cycle. Only a change of outcome is
            // logged, so a transient provider gap cannot bury the log and a
            // recovery is still visible.
            let fingerprint = match &result {
                Ok(()) | Err(QuotaError::Unsupported) => None,
                Err(e) => Some(format!("{}: {e}", m.kind().as_str())),
            };
            let previous = {
                let mut failures = state
                    .quota_poll_failures
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                match &fingerprint {
                    Some(fp) => failures.insert(m.id.clone(), fp.clone()),
                    None => failures.remove(&m.id),
                }
            };
            if let (Err(e), Some(fp)) = (&result, fingerprint.as_deref()) {
                if previous.as_deref() != Some(fp) {
                    tracing::warn!(
                        account = %m.id,
                        provider = ?m.kind(),
                        error = %e,
                        "quota refresh failed"
                    );
                }
            } else if result.is_ok() && previous.is_some_and(|p| !p.is_empty()) {
                tracing::info!(account = %m.id, provider = ?m.kind(), "quota refresh recovered");
            }
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
    // Persist the settled snapshots so the next gateway restart restores the
    // console cards immediately instead of waiting for the first poll cycle.
    let mut snapshots = std::collections::BTreeMap::new();
    for m in state.pool.load().members.iter() {
        snapshots.insert(m.id.clone(), m.usage_snapshot());
    }
    let state = Arc::clone(state);
    let saved_at = now_unix();
    let _ = tokio::task::spawn_blocking(move || state.usage_state.save(&snapshots, saved_at)).await;
}

/// Owns the usage poller task so shutdown cancels it instead of detaching it.
pub struct UsagePollerHandle {
    stop: Arc<tokio::sync::Notify>,
    join: tokio::task::JoinHandle<()>,
}

impl UsagePollerHandle {
    /// Signals the loop to stop, then aborts the task and awaits the join under
    /// a bounded wait. `abort` is what actually cancels an in-flight refresh;
    /// the timeout only bounds the await, so a shutdown during a long upstream
    /// poll never holds the process open.
    pub async fn shutdown(self) {
        self.stop.notify_one();
        self.join.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.join).await;
    }
}

pub fn spawn_usage_poller(state: Arc<AppState>, every: Duration) -> UsagePollerHandle {
    let stop = Arc::new(tokio::sync::Notify::new());
    let stop_signal = Arc::clone(&stop);
    let join = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = stop_signal.notified() => break,
            }
            // While Home coordinates this node it owns credential state and
            // quota (Task 32), so local accounts are not polled upstream. A
            // configured Home client counts even before its first sync, so the
            // immediate first tick does not race the initial Home handshake.
            if crate::home::get_active_home_client().is_some_and(|home| home.enabled()) {
                continue;
            }
            // The refresh itself is cancellable: a shutdown during a long poll
            // must not hold the process open for the whole upstream timeout.
            tokio::select! {
                _ = refresh_all_usage(&state) => {}
                _ = stop_signal.notified() => break,
            }
        }
    });
    UsagePollerHandle { stop, join }
}

/// Publishes the live-id allowlist into the poll-backoff store and drops the
/// deadlines of accounts that left the pool, both under the store's own guard.
/// This is the backoff store's membership activation point: from here on a late
/// poll for a deleted account is refused instead of recreating its entry.
pub fn retain_poll_backoff(state: &AppState, active: &BTreeSet<String>) -> usize {
    state.usage_poll_backoff.retain_accounts(active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_quota_reset_restores_only_the_due_model() {
        use crate::account::{AccountMember, GenericAccount, ProviderAccount};
        use mahoquot_types::{Health, PoolMember};

        let member = AccountMember::for_test(ProviderAccount::Generic(GenericAccount {
            identity_slug: "quota-reset".into(),
            provider: "claude".into(),
            adapter: "anthropic".into(),
            models: vec!["claude-sonnet-4-6".into(), "claude-haiku-4-5".into()],
            ..Default::default()
        }));
        let affected = "claude-sonnet-4-6";
        let other = "claude-haiku-4-5";
        let now = 1_000_000;
        let reset = now + 60_000;
        assert!(member.group_available(affected, now));
        member.set_model_cooldown(affected, reset);
        assert!(!member.group_available(affected, now));
        assert!(!member.group_available(affected, reset - 1));
        assert!(member.group_available(other, reset - 1));
        assert_eq!(member.earliest_group_cooldown_ms(now), Some(reset));
        assert!(member.group_available(affected, reset));
        assert!(member.group_available(affected, reset + 1));
        assert_eq!(member.earliest_group_cooldown_ms(reset), None);
        assert_eq!(member.health(), Health::Available);

        // Expiration is model-specific, not an account-wide clear operation.
        member.set_model_cooldown(other, reset + 60_000);
        assert!(member.group_available(affected, reset));
        assert!(!member.group_available(other, reset));
        assert_eq!(
            member.earliest_group_cooldown_ms(reset),
            Some(reset + 60_000)
        );
    }

    #[test]
    fn redeem_ids_are_v4_shaped_and_unique() {
        let a = uuid_v4();
        let b = uuid_v4();
        assert_eq!(a.len(), 36);
        assert_eq!(a.as_bytes()[14], b'4');
        assert!(matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert_ne!(a, b);
    }

    #[test]
    fn codex_usage_429_is_rate_limited() {
        assert!(matches!(
            codex_usage_status_error(reqwest::StatusCode::TOO_MANY_REQUESTS),
            Some(QuotaError::RateLimited)
        ));
    }

    #[test]
    fn rejected_usage_keeps_the_provider_reason() {
        // xAI blocks an out-of-credit account with 403; the reason, not a
        // generic credential failure, is what the operator has to act on.
        let error = rejected_usage_error(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"code":"personal-team-blocked:spending-limit","error":"You have run out of credits"}"#,
        );
        assert_eq!(
            error.to_string(),
            "credentials rejected (403 Forbidden): You have run out of credits"
        );
        let nested = rejected_usage_error(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"token revoked"}}"#,
        );
        assert_eq!(
            nested.to_string(),
            "credentials rejected (401 Unauthorized): token revoked"
        );
        assert_eq!(
            rejected_usage_error(reqwest::StatusCode::UNAUTHORIZED, "  "),
            QuotaError::Unauthorized
        );
    }

    #[tokio::test]
    async fn quota_consumer_does_not_dial_direct_after_proxy_build_failure() {
        struct TempAuthDir(std::path::PathBuf);
        impl Drop for TempAuthDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        // Ephemeral, not a fixed fixture port: a hardcoded port makes two
        // concurrent runs of this binary fail with AddrInUse instead of
        // exercising the proxy-failure path this test is about.
        let upstream = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("mock upstream bind");
        let upstream_port = upstream.local_addr().expect("mock upstream addr").port();
        let upstream_url = format!("http://127.0.0.1:{upstream_port}");
        let dir = std::env::temp_dir().join(format!("mahoquot-quota-proxy-{}", uuid_v4()));
        std::fs::create_dir_all(&dir).expect("create auth dir");
        let _auth_dir = TempAuthDir(dir.clone());
        let credential = serde_json::json!({
            "type": "generic",
            "identity_slug": "inferx-proxy-failure",
            "provider": "inferx",
            "label": "InferX",
            "adapter": "openai-chat",
            "base_url": upstream_url,
            "upstream_override": upstream_url,
            "api_key": "fixture-key",
            "models": ["inferx/test"],
            "proxy_url": "ftp://invalid-proxy",
        });
        std::fs::write(
            dir.join("generic-inferx.json"),
            serde_json::to_vec(&credential).expect("serialize credential"),
        )
        .expect("write credential");
        let config = crate::config::GatewayConfig {
            auth_dir: dir.clone(),
            config_path: dir.join("config.yaml"),
            ..crate::config::GatewayConfig::default()
        };
        let state = Arc::new(AppState::new(&config).expect("state"));
        let member = state.pool.load_full().members[0].clone();

        match tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = refresh_account_usage(&state, &member) => {
                    assert!(matches!(result, Err(QuotaError::Upstream(message)) if message.starts_with("proxy client construction failed:")));
                }
                accepted = upstream.accept() => {
                    let _ = accepted.expect("mock upstream accept");
                    panic!("quota consumer must not bypass the invalid proxy and dial direct");
                }
            }
        }).await {
            Ok(()) => {}
            Err(_) => panic!("quota consumer did not finish within its test deadline"),
        }
    }

    #[tokio::test]
    async fn org_billing_balance_subtracts_org_spend_since_the_baseline() {
        use axum::extract::{Query, State as AxumState};
        use axum::http::HeaderMap;
        use std::collections::HashMap as Map;

        type Seen = Arc<std::sync::Mutex<Vec<(Map<String, String>, String, String)>>>;
        async fn cost(
            AxumState(seen): AxumState<Seen>,
            headers: HeaderMap,
            Query(query): Query<Map<String, String>>,
        ) -> axum::Json<serde_json::Value> {
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            let first = !query.contains_key("page");
            seen.lock()
                .unwrap()
                .push((query, header("x-api-key"), header("anthropic-beta")));
            axum::Json(if first {
                serde_json::json!({"data": [{"cost": {"currency": "USD", "amount": "10000"}}],
                    "has_more": true, "next_page": "p2"})
            } else {
                serde_json::json!({"data": [{"cost": {"currency": "USD", "amount": "2550.4"}}],
                    "has_more": false, "next_page": null})
            })
        }

        struct TempAuthDir(std::path::PathBuf);
        impl Drop for TempAuthDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route("/v1/organizations/analytics/cost", axum::routing::get(cost))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("mock upstream bind");
        let mock = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = std::env::temp_dir().join(format!("mahoquot-org-billing-{}", uuid_v4()));
        std::fs::create_dir_all(&dir).expect("create auth dir");
        let _auth_dir = TempAuthDir(dir.clone());
        let credential = serde_json::json!({
            "type": "generic",
            "provider": "claude-api",
            "label": "key1",
            "adapter": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_key": "fixture-key",
            "models": ["claude-opus-5-6-api"],
            "usage_override": mock,
            "billing": {
                "admin_key": "fixture-admin",
                "baseline_usd": 443.47,
                "baseline_at": "2026-12-12T22:41:07+00:00"
            }
        });
        std::fs::write(
            dir.join("generic-anthropic-apikey-1.json"),
            serde_json::to_vec(&credential).expect("serialize credential"),
        )
        .expect("write credential");
        let config = crate::config::GatewayConfig {
            auth_dir: dir.clone(),
            config_path: dir.join("config.yaml"),
            ..crate::config::GatewayConfig::default()
        };
        let state = Arc::new(AppState::new(&config).expect("state"));
        let member = state.pool.load_full().members[0].clone();

        assert_eq!(member.provider_name(), "claude");
        assert_eq!(member.auth_kind(), Some("api_key"));
        refresh_account_usage(&state, &member)
            .await
            .expect("org billing refresh");
        server.abort();

        let usage = member.usage.read().unwrap().clone();
        // 443.47 - (10000 + 2550.4) cents = 317.966, shown to the cent.
        assert_eq!(usage.credits_balance, Some(317.97));
        assert_eq!(usage.has_credits, Some(true));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "both cost pages are read");
        let (query, admin_key, beta) = &seen[0];
        // The org's spend is read with its Admin key, never the inference key,
        // from the first whole hour after the Console reading.
        assert_eq!(admin_key, "fixture-admin");
        assert_eq!(beta, ANTHROPIC_ANALYTICS_BETA);
        assert_eq!(
            query.get("starting_at").map(String::as_str),
            Some("2026-12-12T23:00:00Z")
        );
        assert!(query
            .get("ending_at")
            .is_some_and(|end| end.ends_with(":00:00Z")));
        assert_eq!(seen[1].0.get("page").map(String::as_str), Some("p2"));
    }

    #[test]
    fn org_billing_requires_every_field() {
        let full = serde_json::json!({"billing": {
            "admin_key": "k", "baseline_usd": 1.5, "baseline_at": "2026-12-13T00:00:00Z"}});
        let parsed = crate::account::org_billing_source(&full).expect("billing");
        assert_eq!(parsed.baseline_at_unix, 1_797_120_000);
        for broken in [
            serde_json::json!({"billing": {"admin_key": "", "baseline_usd": 1.5, "baseline_at": "2026-12-13T00:00:00Z"}}),
            serde_json::json!({"billing": {"admin_key": "k", "baseline_usd": -1, "baseline_at": "2026-12-13T00:00:00Z"}}),
            serde_json::json!({"billing": {"admin_key": "k", "baseline_usd": 1.5, "baseline_at": "yesterday"}}),
        ] {
            assert!(crate::account::org_billing_source(&broken).is_none());
        }
    }

    #[test]
    fn upstream_snippets_cut_on_char_boundaries() {
        // An upstream error body is arbitrary UTF-8. Slicing it at a raw byte
        // offset panics when a multi-byte character straddles the cut, and the
        // quota poller swallows the JoinError, so every later poll re-panics.
        // 3 bytes each, so byte 160 lands inside a character (240 does not:
        // it is a multiple of 3, which is exactly why the fixture must be
        // checked rather than assumed).
        let multibyte = "\u{20ac}".repeat(200);
        assert!(!multibyte.is_char_boundary(160));
        for limit in [160usize, 241] {
            let cut = snippet(&multibyte, limit);
            assert!(cut.len() <= limit, "snippet exceeded its limit");
            assert!(multibyte.starts_with(cut), "snippet is not a prefix");
        }
        assert_eq!(snippet("short", 160), "short");
        assert_eq!(snippet("", 160), "");
    }

    #[test]
    fn usage_poll_backoff_gates_by_unix_time() {
        assert!(poll_allowed(100, None));
        assert!(poll_allowed(900, Some(900)));
        assert!(!poll_allowed(899, Some(900)));
    }

    #[test]
    fn relay_usage_polling_filters_on_the_target_api_not_the_key() {
        // then only nekos/ccapi relay targets unlock the usage/self path,
        // regardless of what the key material looks like
        assert_eq!(
            relay_usage_target(
                Some("sk-clb-anything".into()),
                Some("https://claude.nekos.me")
            )
            .as_deref(),
            Some("sk-clb-anything")
        );
        assert!(
            relay_usage_target(Some("k1".into()), Some("https://api.ccapi.example.com")).is_some()
        );
        // a generic API target never unlocks, whatever the key prefix
        assert_eq!(
            relay_usage_target(
                Some("nekos-prefixed-key".into()),
                Some("https://api.anthropic.com")
            ),
            None
        );
        // no target API or no static key means no polling either
        assert_eq!(relay_usage_target(Some("k".into()), None), None);
        assert_eq!(
            relay_usage_target(None, Some("https://claude.nekos.me")),
            None
        );
    }

    #[test]
    fn relay_usage_bases_fall_back_to_the_host_that_serves_usage_self() {
        // given a ccapi-registered account with no pinned usage front door:
        // ccapi answers 404 on /v1/usage/self, so the known nekos front door
        // has to be tried before the poll can be called a failure
        assert_eq!(
            relay_usage_bases(None, Some("https://ccapi.labs.mengmota.com/anthropic")),
            vec![
                "https://ccapi.labs.mengmota.com/anthropic".to_string(),
                RELAY_USAGE_FALLBACK_BASE.to_string(),
            ]
        );
        // a pinned usage override keeps first place
        assert_eq!(
            relay_usage_bases(
                Some("https://claude.nekos.me"),
                Some("https://ccapi.labs.mengmota.com/anthropic")
            ),
            vec![
                "https://claude.nekos.me".to_string(),
                "https://ccapi.labs.mengmota.com/anthropic".to_string(),
            ]
        );
        // a nekos-targeted account never repeats the same host twice
        assert_eq!(
            relay_usage_bases(None, Some("https://claude.nekos.me/")),
            vec!["https://claude.nekos.me".to_string()]
        );
        // no configured base still leaves the known front door to try
        assert_eq!(
            relay_usage_bases(None, None),
            vec![RELAY_USAGE_FALLBACK_BASE.to_string()]
        );
    }

    fn temp_poller_state() -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("mahoquot-quota-poller-{}", uuid_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config = crate::config::GatewayConfig {
            auth_dir: dir.clone(),
            config_path: dir.join("config.yaml"),
            ..crate::config::GatewayConfig::default()
        };
        let state = Arc::new(AppState::new(&config).expect("state"));
        (state, dir)
    }

    #[tokio::test]
    async fn usage_poller_shutdown_stops_the_worker() {
        let (state, dir) = temp_poller_state();
        let handle = spawn_usage_poller(state, Duration::from_secs(3600));
        tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
            .await
            .expect("shutdown must complete");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn usage_poller_shutdown_aborts_a_worker_that_never_yields() {
        // The worker is parked forever; abort (not a bare await) is what makes
        // shutdown return, so a stuck upstream poll cannot block teardown.
        let stop = Arc::new(tokio::sync::Notify::new());
        let join = tokio::spawn(async { futures::future::pending::<()>().await });
        let handle = UsagePollerHandle { stop, join };
        tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
            .await
            .expect("a pending worker must be aborted, not awaited forever");
    }

    #[test]
    fn usage_poll_backoff_rejects_a_late_write_for_a_removed_account() {
        let mut backoff = UsagePollBackoff::default();
        // Before activation a standalone store accepts every write.
        assert!(backoff.set("acc", 9_999));
        assert_eq!(backoff.get("acc"), Some(9_999));

        let active: BTreeSet<String> = ["other".to_string()].into_iter().collect();
        assert_eq!(backoff.retain_accounts(&active), 1);
        assert_eq!(backoff.get("acc"), None);

        // A poll that was in flight when the account was deleted must not
        // recreate its backoff entry.
        assert!(!backoff.set("acc", 9_999));
        assert_eq!(backoff.get("acc"), None);
        assert!(backoff.tracked_accounts().is_empty());

        // A live account is still accepted, and a success clears the entry.
        assert!(backoff.set("other", 1_000));
        assert_eq!(backoff.get("other"), Some(1_000));
        backoff.clear("other");
        assert_eq!(backoff.get("other"), None);
        backoff.retain_accounts(&["acc".to_string()].into_iter().collect());
        assert!(backoff.set("acc", 1));
    }

    #[test]
    fn retain_poll_backoff_gates_later_writes_through_the_state_field() {
        let (state, dir) = temp_poller_state();
        let active: BTreeSet<String> = ["live".to_string()].into_iter().collect();
        assert_eq!(retain_poll_backoff(&state, &active), 0);

        assert!(set_poll_backoff(&state, "live", 5));
        assert!(
            !set_poll_backoff(&state, "gone", 5),
            "a late poll for a removed account must be refused"
        );
        assert_eq!(poll_backoff_until(&state, "live"), Some(5));
        assert_eq!(poll_backoff_until(&state, "gone"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retain_poll_backoff_drops_removed_accounts() {
        let (state, dir) = temp_poller_state();
        retain_poll_backoff(
            &state,
            &["gone".to_string(), "live".to_string()]
                .into_iter()
                .collect(),
        );
        assert!(set_poll_backoff(&state, "gone", 9_999));
        assert!(set_poll_backoff(&state, "live", 9_999));

        let active: std::collections::BTreeSet<String> = ["live".to_string()].into_iter().collect();
        assert_eq!(retain_poll_backoff(&state, &active), 1);
        assert_eq!(poll_backoff_until(&state, "gone"), None);
        assert_eq!(poll_backoff_until(&state, "live"), Some(9_999));
        assert!(
            !set_poll_backoff(&state, "gone", 4_200),
            "the pruned deadline must not be recreated by a late poll"
        );
        assert_eq!(poll_backoff_until(&state, "gone"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn xai_credential_rejection_is_retried_as_a_refresh_not_a_permanent_block() {
        assert!(credential_rejection(&QuotaError::Unauthorized));
        assert!(credential_rejection(&QuotaError::Upstream(
            "credentials rejected (401): Invalid or expired credentials".into()
        )));
        assert!(!credential_rejection(&QuotaError::Upstream(
            "quota endpoint returned 500".into()
        )));
        assert!(!credential_rejection(&QuotaError::RateLimited));
    }

    #[test]
    fn aistudio2api_origin_strips_v1_suffix_cleanly() {
        assert_eq!(
            aistudio2api_origin("http://127.0.0.1:2048/v1").as_deref(),
            Some("http://127.0.0.1:2048")
        );
        assert_eq!(
            aistudio2api_origin("http://127.0.0.1:2048/").as_deref(),
            Some("http://127.0.0.1:2048")
        );
        assert!(aistudio2api_origin("").is_none());
    }

    #[test]
    fn coding_plan_quota_url_follows_the_account_origin() {
        assert_eq!(
            coding_plan_quota_url(
                "zhipu-bigmodel-coding",
                "https://open.bigmodel.cn/api/coding/paas/v4"
            )
            .as_deref(),
            Some("https://open.bigmodel.cn/api/monitor/usage/quota/limit")
        );
        assert_eq!(
            coding_plan_quota_url("zai", "").as_deref(),
            Some("https://api.z.ai/api/monitor/usage/quota/limit")
        );
        assert!(coding_plan_quota_url("openrouter", "https://openrouter.ai/api/v1").is_none());
    }

    #[tokio::test]
    async fn claude_quota_grant_rejection_triggers_auto_reauth_without_duplicate_refresh() {
        use axum::extract::State as AxumState;
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use mahoquot_types::PoolMember;
        use serde_json::{json, Value};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let temp_dir =
            std::env::temp_dir().join(format!("mahoquot-quota-reauth-test-{}", uuid_v4()));
        let auth_dir = temp_dir.join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();

        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let exchange_hits = Arc::new(AtomicUsize::new(0));
        let usage_hits = Arc::new(AtomicUsize::new(0));
        let srv_state = (
            Arc::clone(&refresh_hits),
            Arc::clone(&exchange_hits),
            Arc::clone(&usage_hits),
        );

        let app = Router::new()
            .route(
                "/v1/oauth/token",
                post(
                    |AxumState((refreshes, exchanges, _)): AxumState<(
                        Arc<AtomicUsize>,
                        Arc<AtomicUsize>,
                        Arc<AtomicUsize>,
                    )>,
                     Json(body): Json<Value>| async move {
                        match body["grant_type"].as_str() {
                            Some("refresh_token") => {
                                refreshes.fetch_add(1, Ordering::SeqCst);
                                (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({
                                        "error": "invalid_grant",
                                        "error_description": "Refresh token not found or invalid"
                                    })),
                                )
                            }
                            Some("authorization_code") => {
                                exchanges.fetch_add(1, Ordering::SeqCst);
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "access_token": "sk-ant-oat01-fresh-via-quota",
                                        "refresh_token": "sk-ant-ort01-fresh-via-quota",
                                        "expires_in": 28800,
                                        "account": {
                                            "email_address": "jamie@mahobrowser.com",
                                            "uuid": "acct-jamie"
                                        }
                                    })),
                                )
                            }
                            other => panic!("unexpected grant_type: {other:?}"),
                        }
                    },
                ),
            )
            .route(
                "/api/oauth/usage",
                get(
                    |axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
                     AxumState((_, _, usages)): AxumState<(
                        Arc<AtomicUsize>,
                        Arc<AtomicUsize>,
                        Arc<AtomicUsize>,
                    )>| async move {
                        assert_eq!(
                            uri.path(),
                            "/api/oauth/usage",
                            "unexpected doubled usage path"
                        );
                        usages.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "five_hour": { "utilization": 12.0, "resets_at": "2099-01-01T00:00:00Z" },
                            "seven_day": { "utilization": 25.0, "resets_at": "2099-01-07T00:00:00Z" }
                        }))
                    },
                ),
            )
            .with_state(srv_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let active_cred = json!({
            "type": "claude",
            "access_token": "sk-ant-oat01-dead",
            "refresh_token": "sk-ant-ort01-dead",
            "email": "jamie@mahobrowser.com",
            "expired": "2020-01-01T00:00:00Z",
            "account_id": "acct-jamie",
            "identity_slug": "",
            "disabled": false,
            "usage_override": format!("http://{addr}")
        });
        std::fs::write(
            auth_dir.join("claude-jamie_mahobrowser.com.json"),
            serde_json::to_string_pretty(&active_cred).unwrap(),
        )
        .unwrap();

        let disabled_cred = json!({
            "type": "claude",
            "access_token": "sk-ant-oat01-disabled",
            "refresh_token": "sk-ant-ort01-disabled",
            "email": "riley@mahobrowser.com",
            "expired": "2020-01-01T00:00:00Z",
            "account_id": "acct-riley",
            "identity_slug": "",
            "disabled": true,
            "usage_override": format!("http://{addr}")
        });
        std::fs::write(
            auth_dir.join("claude-riley_mahobrowser.com.json"),
            serde_json::to_string_pretty(&disabled_cred).unwrap(),
        )
        .unwrap();

        let helper = temp_dir.join("reauth-helper.sh");
        std::fs::write(
            &helper,
            "#!/bin/sh\nprintf '{\"code\":\"quota-code\",\"state\":\"%s\"}\\n' \"$MAHOQUOT_REAUTH_STATE\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&helper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&helper, perms).unwrap();
        }

        let config = crate::config::GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: temp_dir.join("config.yaml"),
            auth_refresh_enabled: true,
            refresh_url: format!("http://{addr}/v1/oauth/token"),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(&config).unwrap());
        state.attach_self();
        state.claude_auto_reauth.set_config(
            crate::claude_auto_reauth::ClaudeAutoReauthConfig {
                command: vec![helper.to_string_lossy().to_string()],
                timeout: Duration::from_secs(15),
                cooldown: Duration::from_secs(60),
                rate_limit_cooldown: Duration::from_secs(120),
                max_daily_attempts: 4,
                max_concurrency: 1,
                auth_url_override: Some(format!("http://{addr}/oauth/authorize")),
                token_url_override: Some(format!("http://{addr}/v1/oauth/token")),
                local_gateway_url: None,
            },
        );

        refresh_all_usage(&state).await;
        state.claude_auto_reauth.wait_idle().await;
        server.abort();

        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);
        assert_eq!(exchange_hits.load(Ordering::SeqCst), 1);
        assert_eq!(usage_hits.load(Ordering::SeqCst), 1);

        let members = state.pool.load().members.clone();
        let jamie = members
            .iter()
            .find(|m| m.email().as_deref() == Some("jamie@mahobrowser.com"))
            .unwrap();
        assert_eq!(jamie.access_token(), "sk-ant-oat01-fresh-via-quota");
        assert_eq!(jamie.health(), mahoquot_types::Health::Available);
        assert!(!jamie.is_grant_rejected());

        let riley = members
            .iter()
            .find(|m| m.email().as_deref() == Some("riley@mahobrowser.com"))
            .unwrap();
        assert_eq!(riley.health(), mahoquot_types::Health::Disabled);
        assert_eq!(riley.access_token(), "sk-ant-oat01-disabled");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_poll_allowed_backoff_contract() {
        let now: i64 = kani::any();
        let has_backoff: bool = kani::any();
        let until: i64 = kani::any();
        let backoff = if has_backoff { Some(until) } else { None };
        let allowed = poll_allowed(now, backoff);
        if has_backoff && now < until {
            assert!(!allowed);
        }
        if !has_backoff || now >= until {
            assert!(allowed);
        }
    }
}
