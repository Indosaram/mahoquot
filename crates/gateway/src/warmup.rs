use crate::{
    account::{AccountMember, ProviderAccount},
    state::AppState,
};
use futures::{
    future::{BoxFuture, Shared},
    FutureExt, StreamExt,
};
use mahoquot_types::{Health, PoolMember};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};
const LIMIT: usize = 4;
const PROBE_LOG_WINDOW_SECS: i64 = 24 * 3600;
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct WarmupResult {
    pub id: String,
    pub provider: String,
    pub ok: bool,
    pub status: u16,
    pub latency_ms: u64,
    pub probed_model: Option<String>,
    pub stream_validated: bool,
    pub detail: Option<String>,
}
type Flight = Shared<BoxFuture<'static, WarmupResult>>;
/// Last attempt time, the model that was probed, and its result.
type WarmupHistoryEntry = (tokio::time::Instant, i64, Option<WarmupResult>);
/// Pool account ids the runner last reconciled as live. Kept beside the probe
/// history so the allowlist check and the insert share one lock acquisition and
/// a delete can never be interleaved between them.
type ActiveIds = BTreeSet<String>;
/// Live-id allowlist, probe history and in-flight probes, guarded by a single
/// mutex so a membership check, a flight insertion and a prune can never be
/// interleaved. `active` is `None` until `retain_accounts` activates membership,
/// so a standalone runner keeps recording probes until the pool is explicit.
struct WarmupInner {
    active: Option<ActiveIds>,
    entries: HashMap<String, WarmupHistoryEntry>,
    probe_log: HashMap<String, std::collections::VecDeque<i64>>,
    flights: HashMap<String, FlightEntry>,
    /// Monotonic tag handed to each new flight so a stale completion can never
    /// remove a flight registered after a prune (or a prune + re-add).
    flight_generation: u64,
}

/// One in-flight probe plus the generation that registered it.
struct FlightEntry {
    generation: u64,
    flight: Flight,
}

impl WarmupInner {
    fn admits(&self, id: &str) -> bool {
        self.active
            .as_ref()
            .is_none_or(|active| active.contains(id))
    }
}

pub struct WarmupRunner {
    inner: Mutex<WarmupInner>,
    limit: tokio::sync::Semaphore,
}
impl Default for WarmupRunner {
    fn default() -> Self {
        Self {
            inner: Mutex::new(WarmupInner {
                active: None,
                entries: HashMap::new(),
                probe_log: HashMap::new(),
                flights: HashMap::new(),
                flight_generation: 0,
            }),
            limit: tokio::sync::Semaphore::new(LIMIT),
        }
    }
}
impl WarmupRunner {
    /// Replaces the allowlist and prunes the probe history and the in-flight
    /// probes of ids the pool no longer holds, all under one guard. Returns the
    /// number of history and flight entries pruned.
    pub fn retain_accounts(&self, active: &ActiveIds) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.active = Some(active.clone());
        let before_history = inner.entries.len();
        inner.entries.retain(|id, _| active.contains(id));
        inner.probe_log.retain(|id, _| active.contains(id));
        let before_flights = inner.flights.len();
        inner.flights.retain(|id, _| active.contains(id));
        (before_history - inner.entries.len()) + (before_flights - inner.flights.len())
    }
    /// Inserts a probe record. Once `retain_accounts` has activated the live-id
    /// allowlist a record for a departed account is dropped; before activation a
    /// standalone runner accepts every writer. The membership check and the
    /// insert share one lock acquisition. Returns false when dropped.
    pub fn record_probe(&self, id: &str, record: WarmupHistoryEntry) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !inner.admits(id) {
            return false;
        }
        let at_unix = record.1;
        let log = inner.probe_log.entry(id.to_string()).or_default();
        log.push_back(at_unix);
        while log
            .front()
            .is_some_and(|t| *t <= at_unix - PROBE_LOG_WINDOW_SECS)
        {
            log.pop_front();
        }
        inner.entries.insert(id.to_string(), record);
        true
    }
    /// Probes sent for `id` in the 24 hours before `now_unix`.
    pub fn probes_last_24h(&self, id: &str, now_unix: i64) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.probe_log.get(id).map_or(0, |log| {
            log.iter()
                .filter(|t| **t > now_unix - PROBE_LOG_WINDOW_SECS)
                .count()
        })
    }
    /// Removes the flight registered under `id`, but only while it is still the
    /// exact generation its creator published. A prune (or a prune followed by a
    /// re-add) between the spawn and its completion leaves the newer flight in
    /// place instead of deleting it from under its caller.
    fn finish_flight(&self, id: &str, generation: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner
            .flights
            .get(id)
            .is_some_and(|entry| entry.generation == generation)
        {
            inner.flights.remove(id);
        }
    }
    /// Live ids that currently hold a probe record, sorted for determinism.
    pub fn tracked_accounts(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut ids: Vec<String> = inner.entries.keys().cloned().collect();
        ids.sort();
        ids
    }
}
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
fn result(m: &AccountMember, detail: &str) -> WarmupResult {
    WarmupResult {
        id: m.id.to_string(),
        provider: m.provider_name(),
        ok: false,
        status: 0,
        latency_ms: 0,
        probed_model: None,
        stream_validated: false,
        detail: Some(detail.into()),
    }
}
fn supported(m: &AccountMember) -> bool {
    match m.provider_name().as_str() {
        "codex" | "antigravity" | "cline" => true,
        // Only OAuth subscription accounts have a 5h window to prime; a static
        // relay key (nekos/ccapi) bills per call and has no window.
        "claude" => m.relay_api_key().is_none(),
        _ => false,
    }
}
pub fn available_models(state: &AppState, m: &AccountMember) -> Vec<String> {
    if !supported(m) {
        return vec![];
    }
    let provider = m.provider_name();
    let pool = state.pool.load();
    pool.registry
        .models()
        .iter()
        .filter(|(id, desc)| {
            let is_provider_match = desc.bindings.iter().any(|(p, binding)| {
                p.as_str() == provider
                    && (binding.capabilities.is_empty()
                        || binding
                            .capabilities
                            .contains(&mahoquot_registry::ModelCapability::Chat))
            }) || (provider == "cline"
                && (id.as_str().contains("gemini")
                    || id.as_str().contains("deepseek")
                    || id.as_str().contains("glm")));
            // The Claude 5h window is account-wide, so the cheapest model
            // primes it as well as any other.
            let is_provider_match = is_provider_match
                && (provider != "claude" || id.as_str().starts_with("claude-haiku"));

            // The live registry decides membership; the account only narrows
            // it to what it has actually been observed to serve.
            is_provider_match && m.supports_model_in(&pool.registry, id.as_str())
        })
        .map(|(id, _)| id.as_str().to_owned())
        .collect()
}
fn policy(
    state: &AppState,
    m: &AccountMember,
) -> crate::management::settings::EffectiveWarmupPolicy {
    state
        .settings
        .current()
        .warmup
        .effective_account_policy(&m.provider_name(), &m.id)
}
fn eligibility(state: &AppState, m: &AccountMember, model: &str) -> Option<&'static str> {
    if m.active_requests.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        return Some("account_active");
    }
    if m.provider_name() == "claude" {
        let settings = state.settings.current();
        if settings.claude_suspected_accounts.contains_key(&m.id) {
            return Some("suspected");
        }
        if crate::claude_quota_reserve::is_held_by_reserve(
            m,
            &settings.claude_quota_reserves,
            now(),
        ) {
            return Some("quota_reserved");
        }
    }
    if m.is_manually_disabled() {
        return Some("disabled");
    }
    let health = m.health();
    let group_derived = matches!(health, Health::Cooldown { until_unix_ms } if m.provider_name() == "antigravity" && m.group_cooldowns.read().unwrap_or_else(|p|p.into_inner()).values().any(|deadline| *deadline == until_unix_ms));
    if !health.is_available(now() * 1000) && !group_derived {
        return Some("account_unavailable");
    }
    if !state.scheduler.permits(&m.id) {
        return Some("scheduler_disabled");
    }
    if !m.group_available(model, now() * 1000)
        || m.group_cooldowns
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(model)
            .is_some_and(|until| *until > now() * 1000)
    {
        return Some("cooldown_model_quota");
    }
    let usage = m.usage_snapshot();
    if usage.groups.iter().flat_map(|g| &g.buckets).any(|b| {
        b.bucket_id.as_deref() == Some(model)
            && b.used_percent.unwrap_or(0.0) >= 100.0
            && b.reset_at_unix.unwrap_or(0) > now()
    }) {
        return Some("cooldown_model_quota");
    }
    if m.provider_name() == "codex" {
        if usage.is_codex_hard_limit_reached() {
            return Some("codex_hard_spend_limit_reached");
        }
        let credit_enabled = state
            .settings
            .current()
            .is_codex_account_credit_enabled(&m.id);
        if !credit_enabled && usage.is_codex_included_quota_exhausted(Some(model), now()) {
            return Some("credits_off_quota_exhausted");
        }
    }
    if m.access_token().is_empty() {
        return Some("no_access_token");
    }
    None
}
/// Check whether the account's quota reset window for `model` is currently active (ticking down).
/// Returns `(is_active, reset_at_unix)`.
pub fn is_quota_window_active(
    m: &AccountMember,
    model: &str,
    now_unix: i64,
) -> (bool, Option<i64>) {
    let usage = m.usage_snapshot();
    let provider = m.provider_name();
    if provider == "antigravity" {
        let group_id = m.quota_group_for(model).unwrap_or("gemini");
        for g in &usage.groups {
            for b in &g.buckets {
                let is_matching_bucket = b
                    .bucket_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(group_id))
                    || b.display_name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains(group_id));
                let is_session_window = b.window.as_deref() == Some("5h")
                    || b.bucket_id.as_deref().is_some_and(|id| id.contains("5h"));
                if is_matching_bucket && is_session_window {
                    let reset_at = b.reset_at_unix.unwrap_or(0);
                    if reset_at > now_unix {
                        return (true, Some(reset_at));
                    }
                }
            }
        }
        (false, None)
    } else if provider == "codex" {
        let reset_at = usage.primary.reset_at_unix.unwrap_or(0);
        if reset_at > now_unix {
            (true, Some(reset_at))
        } else {
            (false, None)
        }
    } else if provider == "cline" {
        let group = m.quota_group_for(model).unwrap_or(model);
        if let Some(until) = m
            .group_cooldowns
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(group)
        {
            if *until > now_unix * 1000 {
                return (true, Some(*until / 1000));
            }
        }
        if let Some(tracker) = m.cline_trackers().existing(model) {
            let reset_at = tracker.estimated_reset_unix();
            if reset_at > now_unix {
                return (true, Some(reset_at));
            }
        }
        for g in &usage.groups {
            for b in &g.buckets {
                if b.bucket_id.as_deref() == Some(model) {
                    let reset_at = b.reset_at_unix.unwrap_or(0);
                    if reset_at > now_unix {
                        return (true, Some(reset_at));
                    }
                }
            }
        }
        (false, None)
    } else {
        let reset_at = usage.primary.reset_at_unix.unwrap_or(0);
        if reset_at > now_unix {
            (true, Some(reset_at))
        } else {
            (false, None)
        }
    }
}
fn codex_display_window_active(
    usage: &crate::usage::AccountUsage,
    now_unix: i64,
) -> (bool, Option<i64>) {
    // Codex can return an untouched window with a fresh full-length reset on
    // every poll. A future reset alone is not evidence that the window began.
    let window = [&usage.primary, &usage.secondary]
        .into_iter()
        .find(|w| w.window_minutes.is_some_and(|minutes| minutes == 5 * 60));
    let Some(window) = window else {
        return (false, None);
    };
    let (Some(window_minutes), Some(reset_after_seconds), Some(reset_at)) = (
        window.window_minutes,
        window.reset_after_seconds,
        window.reset_at_unix,
    ) else {
        return (false, None);
    };
    let full_window_seconds = window_minutes.saturating_mul(60);
    if reset_at > now_unix && reset_after_seconds < full_window_seconds {
        (true, Some(reset_at))
    } else {
        (false, None)
    }
}
pub fn resolve_window_state(
    state: &AppState,
    m: &AccountMember,
    model: &str,
    now_unix: i64,
) -> (bool, Option<i64>) {
    let (active, reset_at) = is_quota_window_active(m, model, now_unix);
    if active {
        return (true, reset_at);
    }
    // If upstream does not report a live quota reset timestamp (e.g. Cline or unpolled providers),
    // but a warmup probe succeeded recently, recognize the account as primed for 5 hours (18,000s).
    let history = state.warmup.inner.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, attempt_unix, Some(res))) = history.entries.get(&m.id) {
        if res.ok {
            let window_duration = 5 * 3600; // 5-hour sliding window
            let expiry = attempt_unix + window_duration;
            if expiry > now_unix {
                return (true, Some(expiry));
            }
        }
    }
    (false, None)
}
fn select_model(state: &AppState, m: &AccountMember) -> Result<String, &'static str> {
    let models = available_models(state, m);
    let selected = policy(state, m).model.or_else(|| {
        models
            .iter()
            .find(|id| {
                let (active, _) = is_quota_window_active(m, id, now());
                !active && eligibility(state, m, id).is_none()
            })
            .cloned()
            .or_else(|| models.first().cloned())
    });
    let Some(model) = selected.filter(|s| models.contains(s)) else {
        return Err("model_unavailable");
    };
    if let Some(reason) = eligibility(state, m, &model) {
        return Err(reason);
    }
    Ok(model)
}
fn due_with_model(
    state: &AppState,
    m: &AccountMember,
    model: &str,
    time: tokio::time::Instant,
) -> bool {
    let recent = state
        .warmup
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entries
        .get(&m.id)
        .is_some_and(|(at, _, _)| time.duration_since(*at) < Duration::from_secs(60));
    if recent {
        return false;
    }
    let (window_active, _) = resolve_window_state(state, m, model, now());
    !window_active
}
fn due(state: &AppState, m: &AccountMember) -> bool {
    due_at(state, m, tokio::time::Instant::now())
}
fn due_at(state: &AppState, m: &AccountMember, time: tokio::time::Instant) -> bool {
    let p = policy(state, m);
    if !p.enabled {
        return false;
    }
    if m.active_requests.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        return false;
    }
    let Ok(model) = select_model(state, m) else {
        return false;
    };
    due_with_model(state, m, &model, time)
}
type WarmupRequest = (String, Value, Vec<(String, String)>);
fn warmup_request(m: &AccountMember, model: &str) -> Option<WarmupRequest> {
    let mut headers = m.build_upstream_headers();
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
    let guard = m.inner.read().unwrap_or_else(|p| p.into_inner());
    match &*guard {
        ProviderAccount::Codex(a) => {
            headers.extend([
                ("OpenAI-Beta".into(), "responses=experimental".into()),
                ("originator".into(), "codex_cli_rs".into()),
            ]);
            if !a.account_id.is_empty() {
                headers.push(("chatgpt-account-id".into(), a.account_id.clone()));
            }
            Some((
                crate::url::build_target_url(
                    m.upstream_override.as_deref(),
                    "/backend-api/codex/responses",
                ),
                json!({"model":model,"instructions":"","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"."}]}],"stream":true,"store":false}),
                headers,
            ))
        }
        ProviderAccount::Antigravity(a) => Some((
            crate::url::build_antigravity_url(m.upstream_override.as_deref()),
            json!({"project":a.project_id,"model":model,"request":{"contents":[{"role":"user","parts":[{"text":"."}]}],"generationConfig":{"maxOutputTokens":1}}}),
            headers,
        )),
        ProviderAccount::Generic(a) if a.provider == "cline" => Some((
            crate::url::join_provider_path(
                m.upstream_override.as_deref().unwrap_or(&a.base_url),
                "/v1/chat/completions",
            ),
            json!({"model":model,"messages":[{"role":"user","content":"."}],"stream":true,"max_tokens":1}),
            headers,
        )),
        // Subscription OAuth only: `supported` excludes static relay keys.
        ProviderAccount::Claude(_) => Some((
            crate::url::build_provider_url(
                crate::account::ProviderKind::Claude,
                m.upstream_override.as_deref(),
                mahoquot_providers::claude::CLAUDE_MESSAGES_PATH,
            ),
            json!({
                "model": model,
                "max_tokens": 1,
                "stream": true,
                "system": [{"type":"text","text":crate::compat::claude::CLAUDE_CODE_SYSTEM_INSTRUCTION}],
                "messages": [{"role":"user","content":"."}]
            }),
            headers,
        )),
        _ => None,
    }
}
fn validate(body: &[u8], provider: &str) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let mut content = false;
    let mut terminal = false;
    let mut error = false;
    let mut frame = |v: Value| {
        if v.get("error").is_some()
            || matches!(
                v["type"].as_str(),
                Some("error" | "response.failed" | "response.incomplete")
            )
        {
            error = true;
        }
        match provider {
            "codex" => {
                if matches!(
                    v["type"].as_str(),
                    Some("response.output_text.delta" | "response.text.delta")
                ) {
                    content |= v["delta"].as_str().is_some_and(|s| !s.is_empty());
                }
                terminal |=
                    v["type"] == "response.completed" && v["response"]["status"] == "completed";
            }
            "cline" => {
                let delta = &v["choices"][0]["delta"];
                content |= delta["content"].as_str().is_some_and(|s| !s.is_empty())
                    || delta["reasoning"].as_str().is_some_and(|s| !s.is_empty())
                    || delta["reasoning_content"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty());
                terminal |= matches!(
                    v["choices"][0]["finish_reason"].as_str(),
                    Some("stop" | "length")
                );
            }
            "claude" => {
                // One output token may be whitespace-only, so a counted output
                // token is as good as visible text.
                content |= v["delta"]["text"].as_str().is_some_and(|s| !s.is_empty())
                    || v["usage"]["output_tokens"].as_u64().is_some_and(|n| n > 0);
                terminal |= v["type"] == "message_stop";
            }
            "antigravity" => {
                let v = v.get("response").unwrap_or(&v);
                content |= v["candidates"][0]["content"]["parts"]
                    .as_array()
                    .is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p["text"].as_str().is_some_and(|s| !s.is_empty()))
                    });
                terminal |= matches!(
                    v["candidates"][0]["finishReason"].as_str(),
                    Some("STOP" | "MAX_TOKENS")
                );
            }
            _ => error = true,
        }
    };
    if text.trim_start().starts_with('{') {
        if provider != "antigravity" {
            return false;
        }
        match serde_json::from_str(text) {
            Ok(v) => frame(v),
            Err(_) => return false,
        }
    } else {
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                if data.trim() == "[DONE]" {
                    continue;
                }
                match serde_json::from_str(data.trim()) {
                    Ok(v) => frame(v),
                    Err(_) => return false,
                }
            }
        }
    }
    content && terminal && !error
}
async fn execute(state: &Arc<AppState>, id: &str, automatic: bool) -> WarmupResult {
    let shutdown = state.shutdown.notified();
    tokio::pin!(shutdown);
    shutdown.as_mut().enable();
    let _permit = tokio::select! {
        biased;
        _ = &mut shutdown => return WarmupResult { id:id.into(),provider:String::new(),ok:false,status:0,latency_ms:0,probed_model:None,stream_validated:false,detail:Some("shutdown".into()) },
        permit = state.warmup.limit.acquire() => permit.unwrap(),
    };
    let Some(m) = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.id == id)
        .cloned()
    else {
        return WarmupResult {
            id: id.into(),
            provider: String::new(),
            ok: false,
            status: 0,
            latency_ms: 0,
            probed_model: None,
            stream_validated: false,
            detail: Some("account_not_found".into()),
        };
    };
    if !supported(&m) {
        return result(&m, "unsupported");
    }
    if automatic
        && (!policy(state, &m).enabled
            || m.active_requests.load(std::sync::atomic::Ordering::Relaxed) != 0)
    {
        return result(&m, "not_due");
    }
    let model = match select_model(state, &m) {
        Ok(model) => model,
        Err(reason) => return result(&m, if automatic { "not_due" } else { reason }),
    };
    if automatic && !due_with_model(state, &m, &model, tokio::time::Instant::now()) {
        return result(&m, "not_due");
    }
    {
        let previous = state
            .warmup
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries
            .get(id)
            .and_then(|(_, _, r)| r.clone());
        state
            .warmup
            .record_probe(id, (tokio::time::Instant::now(), now(), previous));
    }
    let start = tokio::time::Instant::now();
    let mut out = result(&m, "timeout");
    out.probed_model = Some(model.clone());
    let operation = async {
        let upstream_model = state
            .pool
            .load()
            .registry
            .models()
            .iter()
            .find(|(id, _)| id.as_str() == model)
            .and_then(|(id, desc)| {
                desc.bindings
                    .iter()
                    .find(|(p, _)| p.as_str() == m.provider_name())
                    .map(|(_, b)| b.effective_upstream_id(id).to_owned())
            })
            .unwrap_or_else(|| model.clone());
        let (url, body, headers) = warmup_request(&m, &upstream_model).unwrap();
        let client = match state.try_client_for_member(&m) {
            Ok(client) => client,
            Err(error) => return Err(format!("proxy client construction failed: {error}")),
        };
        let send = |token: String| {
            let mut req = client.post(&url).bearer_auth(token).json(&body);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            req.send()
        };
        let token = m.access_token();
        let mut resp = send(token.clone()).await.map_err(|e| e.to_string())?;
        if resp.status().as_u16() == 401 {
            if let Err(error) = state.refresh_member(&m, Some(&token)).await {
                if error.is_auth_failure() {
                    m.set_health(Health::AuthFailed);
                }
                return Ok((401, false));
            }
            resp = send(m.access_token()).await.map_err(|e| e.to_string())?;
        }
        let status = resp.status().as_u16();
        let header_deadline =
            crate::relay::cooldown_deadline_from_headers(resp.headers(), now() * 1000);
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err("response_too_large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if status == 429 {
            if m.provider_name() == "cline" {
                if let Some((cap_model, secs)) = crate::relay::parse_cline_cap_error(&bytes) {
                    let tracker = m.cline_trackers().for_model(&cap_model);
                    let reset_at =
                        crate::relay::resolve_cline_deadline(Some(tracker.as_ref()), now(), secs);
                    crate::relay::record_cline_quota_bucket(
                        &m,
                        &cap_model,
                        reset_at - now(),
                        now(),
                        100.0,
                    );
                    tracker.on_cap_429(reset_at);
                }
            }
            let (quota_model, deadline) = crate::relay::parse_cline_cap_error(&bytes)
                .filter(|_| m.provider_name() == "cline")
                .map(|(id, secs)| {
                    let tracker = m.cline_trackers().for_model(&id);
                    let reset_at =
                        crate::relay::resolve_cline_deadline(Some(tracker.as_ref()), now(), secs);
                    (id, reset_at * 1000)
                })
                .unwrap_or((model.clone(), header_deadline));
            if !m.set_group_cooldown(&quota_model, deadline) {
                let mut health = m.health.write().unwrap_or_else(|p| p.into_inner());
                match *health {
                    Health::Available => {
                        *health = Health::Cooldown {
                            until_unix_ms: deadline,
                        }
                    }
                    Health::Cooldown { until_unix_ms } => {
                        *health = Health::Cooldown {
                            until_unix_ms: until_unix_ms.max(deadline),
                        }
                    }
                    Health::AuthFailed | Health::Disabled => {}
                }
            }
            // Routability is checked with the model warmup *asked for*, not
            // the name upstream echoed back. Cline's fallback group key is the
            // raw model string, so an upstream date suffix benched a key
            // `group_available` never reads and the probe kept re-selecting the
            // same exhausted account. Bench the requested key as well.
            if quota_model != *model {
                let _ = m.set_group_cooldown(&model, deadline);
            }
        }
        if status == 401 {
            m.set_health(Health::AuthFailed);
        }
        Ok::<_, String>((
            status,
            (200..300).contains(&status) && validate(&bytes, &m.provider_name()),
        ))
    };
    let completion = tokio::select! {
        biased;
        _ = &mut shutdown => Ok(Err("shutdown".into())),
        result = tokio::time::timeout(Duration::from_secs(30), operation) => result,
    };
    match completion {
        Ok(Ok((status, valid))) => {
            out.status = status;
            out.ok = valid;
            out.stream_validated = valid;
            out.detail = (!valid).then(|| "invalid_upstream_response".into());
            // A successful probe is the account's first use of its 24h
            // daily-cap window: anchor the reset estimate at warmup time.
            if valid && m.provider_name() == "cline" {
                m.cline_trackers().for_model(&model).anchor_window(now());
            }
        }
        Ok(Err(e)) => out.detail = Some(e),
        Err(_) => {}
    }
    out.latency_ms = start.elapsed().as_millis() as u64;
    if let Some(record) = state
        .warmup
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entries
        .get_mut(id)
    {
        record.2 = Some(out.clone());
    }
    if out.ok {
        let state_clone = state.clone();
        let m_clone = m.clone();
        tokio::spawn(async move {
            let _ = crate::quota::refresh_account_usage(&state_clone, &m_clone).await;
        });
    }
    out
}
async fn run(state: &Arc<AppState>, m: &Arc<AccountMember>, automatic: bool) -> WarmupResult {
    let future = {
        let mut inner = state.warmup.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Membership and the flight map share one guard: an account the pool has
        // already dropped can never be handed a fresh flight by a caller that
        // still holds the stale member.
        if !inner.admits(&m.id) {
            return result(m, "account_removed");
        }
        if let Some(entry) = inner.flights.get(&m.id) {
            if automatic {
                return result(m, "in_flight");
            }
            entry.flight.clone()
        } else {
            let state = state.clone();
            let id = m.id.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let fallback = result(m, "worker_failed");
            let f = async move { rx.await.unwrap_or(fallback) }.boxed().shared();
            inner.flight_generation = inner.flight_generation.wrapping_add(1);
            let generation = inner.flight_generation;
            inner.flights.insert(
                id.clone(),
                FlightEntry {
                    generation,
                    flight: f.clone(),
                },
            );
            tokio::spawn(async move {
                let out = execute(&state, &id, automatic).await;
                // Retire this flight before publishing the result, so the map is
                // already clean when the caller wakes and a stale completion can
                // never delete a newer same-id flight.
                state.warmup.finish_flight(&id, generation);
                let _ = tx.send(out);
            });
            f
        }
    };
    future.await
}
pub async fn warm_account(state: &Arc<AppState>, member: &Arc<AccountMember>) -> WarmupResult {
    run(state, member, false).await
}
pub async fn warm_all(state: &Arc<AppState>) -> Vec<WarmupResult> {
    let members = state.pool.load().members.clone();
    let mut out: Vec<_> = futures::stream::iter(members.into_iter().map(|m| {
        let state = state.clone();
        async move { warm_account(&state, &m).await }
    }))
    .buffer_unordered(LIMIT)
    .collect()
    .await;
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}
pub fn spawn_warmup_loop(state: Arc<AppState>, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { _ = state.shutdown.notified() => break, _ = ticker.tick() => {} }
            let members = state.pool.load().members.clone();
            let members: Vec<_> = members.into_iter().filter(|m| due(&state, m)).collect();
            let batch = futures::stream::iter(members.into_iter().map(|m| {
                let state = state.clone();
                async move { run(&state, &m, true).await }
            }))
            .buffer_unordered(LIMIT)
            .collect::<Vec<_>>();
            tokio::select! { _ = state.shutdown.notified() => break, _ = batch => {} }
        }
    })
}
pub fn status(state: &AppState) -> Value {
    let mut accounts = serde_json::Map::new();
    let current_now = now();
    for m in &state.pool.load().members {
        let p = policy(state, m);
        let models = available_models(state, m);
        let model = p.model.as_ref().or_else(|| models.first());
        let (window_active, reset_at) = model
            .map(|m_name| {
                if m.provider_name() == "codex" {
                    codex_display_window_active(&m.usage_snapshot(), current_now)
                } else {
                    resolve_window_state(state, m, m_name, current_now)
                }
            })
            .unwrap_or((false, None));
        let skip = if !supported(m) {
            Some("unsupported")
        } else if !model.is_some_and(|m| models.contains(m)) {
            Some("model_unavailable")
        } else if let Some(reason) = eligibility(state, m, model.unwrap()) {
            Some(reason)
        } else if window_active {
            Some("window_active")
        } else {
            None
        };
        let history = state.warmup.inner.lock().unwrap_or_else(|p| p.into_inner());
        let last = history.entries.get(&m.id);
        let next_due = if p.enabled {
            if skip == Some("window_active") {
                reset_at
            } else if skip.is_none() {
                Some(current_now)
            } else {
                None
            }
        } else {
            None
        };
        let source = match state.settings.current().warmup.accounts.get(&m.id) {
            Some(crate::management::settings::WarmupAccountPolicy::Custom { .. }) => "custom",
            Some(crate::management::settings::WarmupAccountPolicy::Off) => "off",
            _ => "inherit",
        };
        accounts.insert(
            m.id.clone(),
            json!({
                "source": source,
                "effective": p,
                "capability": if supported(m) { "supported" } else { "unsupported" },
                "available_models": models,
                "last_result": last.and_then(|(_, _, r)| r.as_ref()),
                "last_attempt_at": last.map(|(_, at, _)| at),
                "next_due_at": next_due,
                "window_active": window_active,
                "window_reset_at": reset_at,
                "skip_reason": skip
            }),
        );
    }
    json!({ "accounts": accounts })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_counts_expire_and_follow_membership() {
        let runner = WarmupRunner::default();
        let at = tokio::time::Instant::now();
        assert!(runner.record_probe("live", (at, 100_000, None)));
        assert!(runner.record_probe("live", (at, 100_001, None)));
        assert_eq!(runner.probes_last_24h("live", 100_002), 2);
        assert_eq!(runner.probes_last_24h("live", 186_400), 1);
        assert_eq!(runner.probes_last_24h("live", 186_401), 0);
        runner.retain_accounts(&ActiveIds::new());
        assert_eq!(runner.probes_last_24h("live", 100_002), 0);
        assert!(!runner.record_probe("live", (at, 100_003, None)));
    }

    #[test]
    fn codex_display_requires_evidence_of_a_started_five_hour_window() {
        let now = 1_800_000_000;
        let moving_full_window = crate::usage::QuotaWindow {
            used_percent: Some(0.0),
            window_minutes: Some(300),
            reset_after_seconds: Some(18_000),
            reset_at_unix: Some(now + 18_000),
            ..Default::default()
        };
        assert_eq!(
            codex_display_window_active(
                &crate::usage::AccountUsage {
                    primary: moving_full_window,
                    ..Default::default()
                },
                now,
            ),
            (false, None)
        );

        let weekly_only = crate::usage::AccountUsage {
            primary: crate::usage::QuotaWindow {
                used_percent: Some(25.0),
                window_minutes: Some(10_080),
                reset_after_seconds: Some(604_800),
                reset_at_unix: Some(now + 604_800),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            codex_display_window_active(&weekly_only, now),
            (false, None)
        );

        let active_five_hour = crate::usage::AccountUsage {
            primary: crate::usage::QuotaWindow {
                used_percent: Some(0.0),
                window_minutes: Some(300),
                reset_after_seconds: Some(17_999),
                reset_at_unix: Some(now + 17_999),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            codex_display_window_active(&active_five_hour, now),
            (true, Some(now + 17_999))
        );
    }
    #[test]
    fn codex_warmup_omits_parameters_the_upstream_rejects() {
        let member =
            AccountMember::for_test(ProviderAccount::Codex(mahoquot_providers::CodexAccount {
                account_id: "acct".into(),
                ..Default::default()
            }));
        let (_, body, headers) = warmup_request(&member, "discovered-model").unwrap();
        assert_eq!(body["model"], "discovered-model");
        assert!(body.get("max_output_tokens").is_none());
        assert!(headers
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "acct"));
    }
    #[test]
    fn antigravity_warmup_caps_output_to_one_token() {
        let member = AccountMember::for_test(ProviderAccount::Antigravity(
            mahoquot_providers::AntigravityAccount {
                project_id: "proj".into(),
                ..Default::default()
            },
        ));
        let (url, body, _) = warmup_request(&member, "discovered-model").unwrap();
        assert!(url.contains("streamGenerateContent"));
        assert_eq!(body["request"]["generationConfig"]["maxOutputTokens"], 1);
        assert_eq!(body["project"], "proj");
    }
    #[test]
    fn every_provider_has_a_warmup_path() {
        for account in [
            ProviderAccount::Codex(Default::default()),
            ProviderAccount::Antigravity(Default::default()),
        ] {
            assert!(
                warmup_request(&AccountMember::for_test(account), "discovered-model").is_some()
            );
        }
    }
    #[test]
    fn claude_warmup_sends_one_token_haiku_to_subscription_accounts_only() {
        let oauth = AccountMember::for_test(ProviderAccount::Claude(Default::default()));
        assert!(supported(&oauth));
        let (url, body, headers) = warmup_request(&oauth, "claude-haiku-5-5").unwrap();
        assert!(url.ends_with("/v1/messages"));
        assert_eq!(body["max_tokens"], 1);
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert!(headers.iter().any(|(k, _)| k == "anthropic-beta"));
        assert!(!headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));

        let relay =
            AccountMember::for_test(ProviderAccount::Claude(mahoquot_providers::ClaudeAccount {
                api_key: Some("relay-key".into()),
                ..Default::default()
            }));
        assert!(!supported(&relay));

        let one_token = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        assert!(validate(one_token, "claude"));
        let spent = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}\n\n";
        assert!(!validate(spent, "claude"));
    }
    #[test]
    fn warmup_done_only_is_not_success() {
        assert!(!validate(b"data: [DONE]\n\n", "codex"));
        assert!(!validate(b"", "codex"));
    }
    #[tokio::test]
    async fn warmup_idle_interval_and_global_limit() {
        let dir = std::env::temp_dir().join(format!("warmup-clock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(
            AppState::new(&crate::config::GatewayConfig {
                auth_dir: dir.clone(),
                config_path: dir.join("config.yaml"),
                ..Default::default()
            })
            .unwrap(),
        );
        let member = Arc::new(AccountMember::for_test(ProviderAccount::Codex(
            mahoquot_providers::CodexAccount {
                access_token: "mock".into(),
                ..Default::default()
            },
        )));
        assert!(!due(&state, &member));
        let ag = AccountMember::for_test(ProviderAccount::Antigravity(
            mahoquot_providers::AntigravityAccount {
                access_token: "mock".into(),
                ..Default::default()
            },
        ));
        let deadline = (now() + 3600) * 1000;
        ag.set_group_cooldown("gemini-test", deadline);
        ag.set_health(Health::Cooldown {
            until_unix_ms: deadline,
        });
        assert_eq!(
            eligibility(&state, &ag, "gemini-test"),
            Some("cooldown_model_quota")
        );
        assert_eq!(eligibility(&state, &ag, "claude-test"), None);
        ag.set_health(Health::AuthFailed);
        assert_eq!(
            eligibility(&state, &ag, "claude-test"),
            Some("account_unavailable")
        );
        ag.set_health(Health::Cooldown {
            until_unix_ms: deadline + 1000,
        });
        assert_eq!(
            eligibility(&state, &ag, "claude-test"),
            Some("account_unavailable")
        );
        state
            .settings
            .mutate(|s| {
                s.warmup.providers.insert(
                    "codex".into(),
                    crate::management::settings::WarmupProviderPolicy {
                        enabled: true,
                        idle_secs: 10,
                        min_interval_secs: 20,
                        model: None,
                    },
                );
            })
            .unwrap();
        // Window is inactive (unprimed) -> due_at is true
        let start = tokio::time::Instant::now();
        assert!(due_at(&state, &member, start));

        // When a probe was attempted very recently (< 60s), due_at is false to avoid spam
        state.warmup.inner.lock().unwrap().entries.insert(
            member.id.clone(),
            (start, now(), Some(result(&member, "failed"))),
        );
        assert!(!due_at(&state, &member, start + Duration::from_secs(10)));
        assert!(due_at(&state, &member, start + Duration::from_secs(61)));

        // Active request in flight -> not due
        let activity = member.begin_activity();
        assert!(!due_at(&state, &member, start + Duration::from_secs(61)));
        drop(activity);

        // When window is active (ticking down) -> not due, and is_quota_window_active reports true
        member.set_usage(crate::usage::AccountUsage {
            primary: crate::usage::QuotaWindow {
                reset_at_unix: Some(now() + 18000),
                used_percent: Some(1.0),
                window_minutes: Some(300),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(!due_at(&state, &member, start + Duration::from_secs(61)));
        let (active, reset_at) = is_quota_window_active(&member, "gpt-5.6-sol", now());
        assert!(active);
        assert_eq!(reset_at, Some(now() + 18000));

        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn warmup_valid_completion_and_late_error() {
        let good = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        assert!(validate(good, "codex"));
        let mut bad = good.to_vec();
        bad.extend_from_slice(b"data: {\"error\":{\"message\":\"failed\"}}\n\n");
        assert!(!validate(&bad, "codex"));
    }
    #[test]
    fn warmup_provider_protocols() {
        assert!(validate(
            br#"{"candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]}"#,
            "antigravity"
        ));
        assert!(validate(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n","cline"));
        assert!(validate(b"data: {\"choices\":[{\"delta\":{\"content\":\"\",\"reasoning\":\"Thinking\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n","cline"));
    }
    #[test]
    fn antigravity_window_priming_group_isolation() {
        let ag = AccountMember::for_test(ProviderAccount::Antigravity(
            mahoquot_providers::AntigravityAccount {
                access_token: "mock".into(),
                ..Default::default()
            },
        ));
        let current = now();
        // Initially empty usage -> inactive, ready to prime
        let (active_gemini, _) = is_quota_window_active(&ag, "gemini-3.7-flash-high", current);
        let (active_claude, _) = is_quota_window_active(&ag, "claude-3-5-sonnet", current);
        assert!(!active_gemini);
        assert!(!active_claude);

        // Gemini 5h window is active (counting down to reset in 5 hours)
        // while Claude/3p window is untouched (0% consumed)
        ag.set_usage(crate::usage::AccountUsage {
            groups: vec![
                crate::usage::QuotaGroup {
                    display_name: Some("Gemini Models".into()),
                    models: None,
                    buckets: vec![crate::usage::QuotaBucket {
                        bucket_id: Some("gemini-5h".into()),
                        display_name: Some("Five Hour Limit".into()),
                        window: Some("5h".into()),
                        used_percent: Some(15.0),
                        reset_at_unix: Some(current + 18000),
                    }],
                },
                crate::usage::QuotaGroup {
                    display_name: Some("Claude and GPT models".into()),
                    models: None,
                    buckets: vec![crate::usage::QuotaBucket {
                        bucket_id: Some("3p-5h".into()),
                        display_name: Some("Five Hour Limit".into()),
                        window: Some("5h".into()),
                        used_percent: Some(0.0),
                        reset_at_unix: Some(current - 100), // past reset
                    }],
                },
            ],
            ..Default::default()
        });

        // Gemini window is recognized as active
        let (active_gemini, reset_gemini) =
            is_quota_window_active(&ag, "gemini-3.7-flash-high", current);
        assert!(active_gemini);
        assert_eq!(reset_gemini, Some(current + 18000));

        // Claude window is recognized as inactive (can be primed separately!)
        let (active_claude, reset_claude) =
            is_quota_window_active(&ag, "claude-3-5-sonnet", current);
        assert!(!active_claude);
        assert_eq!(reset_claude, None);
    }

    #[test]
    fn cline_window_priming_and_unprimed_selection() {
        let dir = std::env::temp_dir().join(format!("warmup-cline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _state = Arc::new(
            AppState::new(&crate::config::GatewayConfig {
                auth_dir: dir.clone(),
                config_path: dir.join("config.yaml"),
                ..Default::default()
            })
            .unwrap(),
        );

        let cline =
            AccountMember::for_test(ProviderAccount::Generic(crate::account::GenericAccount {
                provider: "cline".into(),
                models: vec![
                    "cline-free/gemini-3.8-flash".into(),
                    "cline-free/deepseek-v4.1-flash".into(),
                ],
                ..Default::default()
            }));

        let current = now();
        let (active_gemini, _) =
            is_quota_window_active(&cline, "cline-free/gemini-3.8-flash", current);
        let (active_deepseek, _) =
            is_quota_window_active(&cline, "cline-free/deepseek-v4.1-flash", current);
        assert!(!active_gemini);
        assert!(!active_deepseek);

        // When Gemini window is anchored/active, but DeepSeek is still unanchored
        cline
            .cline_trackers()
            .for_model("cline-free/gemini-3.8-flash")
            .anchor_window(current);
        let (active_gemini, reset_gemini) =
            is_quota_window_active(&cline, "cline-free/gemini-3.8-flash", current);
        let (active_deepseek, reset_deepseek) =
            is_quota_window_active(&cline, "cline-free/deepseek-v4.1-flash", current);
        assert!(active_gemini);
        assert_eq!(reset_gemini, Some(current + 86400));
        assert!(!active_deepseek);
        assert_eq!(reset_deepseek, None);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_warmup_eligibility_credit_gating_and_hard_limit() {
        let dir = std::env::temp_dir().join(format!("warmup-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let dis_json = serde_json::json!({
            "identity_slug": "codex-disabled",
            "type": "plus",
            "account_id": "codex-disabled-acc",
            "access_token": "mock-token",
            "email": "disabled@example.com",
            "expired": "2099-01-01T00:00:00Z",
            "id_token": "fake_idt",
            "last_refresh": "2026-08-27T00:00:00Z",
            "refresh_token": "fake_rt",
            "disabled": true
        });
        std::fs::write(dir.join("codex-disabled.json"), dis_json.to_string()).unwrap();

        let state = Arc::new(
            AppState::new(&crate::config::GatewayConfig {
                auth_dir: dir.clone(),
                config_path: dir.join("config.yaml"),
                ..Default::default()
            })
            .unwrap(),
        );

        let codex =
            AccountMember::for_test(ProviderAccount::Codex(mahoquot_providers::CodexAccount {
                access_token: "mock-token".into(),
                account_id: "codex-test-acc".into(),
                ..Default::default()
            }));

        let current = now();
        let exhausted_usage = crate::usage::AccountUsage {
            primary: crate::usage::QuotaWindow {
                used_percent: Some(100.0),
                reset_at_unix: Some(current + 3600),
                window_minutes: Some(300),
                ..Default::default()
            },
            credits_balance: Some(50.0),
            has_credits: Some(true),
            ..Default::default()
        };
        codex.set_usage(exhausted_usage);

        assert!(!state
            .settings
            .current()
            .is_codex_account_credit_enabled(&codex.id));
        let reason = eligibility(&state, &codex, "codex");
        assert_eq!(reason, Some("credits_off_quota_exhausted"));

        state
            .settings
            .mutate(|settings| {
                settings.set_codex_account_credit_use(codex.id.clone(), true);
            })
            .unwrap();
        assert!(state
            .settings
            .current()
            .is_codex_account_credit_enabled(&codex.id));
        let reason = eligibility(&state, &codex, "codex");
        assert_eq!(reason, None);

        let mut hard_limit_usage = codex.usage_snapshot();
        hard_limit_usage.overage_limit_reached = Some(true);
        codex.set_usage(hard_limit_usage);
        assert!(codex.usage_snapshot().is_codex_hard_limit_reached());
        let reason = eligibility(&state, &codex, "codex");
        assert_eq!(reason, Some("codex_hard_spend_limit_reached"));

        let disabled_codex = state
            .find_member("codex-disabled")
            .expect("disabled member loaded");
        assert!(disabled_codex.is_manually_disabled());
        state
            .settings
            .mutate(|settings| {
                settings.set_codex_account_credit_use(disabled_codex.id.clone(), true);
            })
            .unwrap();
        let reason = eligibility(&state, &disabled_codex, "codex");
        assert_eq!(
            reason,
            Some("disabled"),
            "real auth field disabled: true outranks credit opt-in"
        );

        codex.set_health(Health::Cooldown {
            until_unix_ms: (current + 1000) * 1000,
        });
        let reason = eligibility(&state, &codex, "codex");
        assert_eq!(
            reason,
            Some("account_unavailable"),
            "cooldown outranks credit opt-in"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn warmup_record_probe_skips_a_removed_account() {
        let runner = WarmupRunner::default();
        let mut active = ActiveIds::new();
        active.insert("live".to_string());
        assert_eq!(runner.retain_accounts(&active), 0);

        let start = tokio::time::Instant::now();
        let record = |at: tokio::time::Instant| (at, now(), None::<WarmupResult>);
        assert!(runner.record_probe("live", record(start)));
        assert!(!runner.record_probe("gone", record(start)));
        assert_eq!(runner.tracked_accounts(), vec!["live".to_string()]);

        // Reconciling away the account drops its record, after which it can no
        // longer be written: an in-flight probe cannot resurrect deleted state.
        assert_eq!(runner.retain_accounts(&ActiveIds::new()), 1);
        assert!(!runner.record_probe("live", record(start)));
        assert!(runner.tracked_accounts().is_empty());
    }

    #[test]
    fn warmup_standalone_runner_records_before_activation() {
        // Before any `retain_accounts`, membership is not explicit: the warmup
        // loop's own probe recording must keep working unchanged.
        let runner = WarmupRunner::default();
        let start = tokio::time::Instant::now();
        runner.record_probe("acc", (start, now(), None));
        assert_eq!(
            runner.tracked_accounts(),
            vec!["acc".to_string()],
            "a runner whose allowlist has not been activated must accept probes"
        );
    }

    fn warmup_state() -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("warmup-flights-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(
            AppState::new(&crate::config::GatewayConfig {
                auth_dir: dir.clone(),
                config_path: dir.join("config.yaml"),
                ..Default::default()
            })
            .unwrap(),
        );
        (state, dir)
    }

    fn codex_member() -> Arc<AccountMember> {
        Arc::new(AccountMember::for_test(ProviderAccount::Codex(
            mahoquot_providers::CodexAccount {
                access_token: "mock".into(),
                ..Default::default()
            },
        )))
    }

    #[tokio::test]
    async fn warmup_run_refuses_a_removed_account_instead_of_probing_it() {
        let (state, dir) = warmup_state();
        let member = codex_member();
        // The pool no longer holds this account.
        let active: ActiveIds = ["some-other-live-account".to_string()]
            .into_iter()
            .collect();
        assert_eq!(state.warmup.retain_accounts(&active), 0);

        let out = warm_account(&state, &member).await;

        // Public surface only: pre-fix this created a flight and returned
        // account_not_found, so the refusal is observable without touching the
        // internal guard.
        assert_eq!(
            out.detail.as_deref(),
            Some("account_removed"),
            "a caller holding a removed member must be refused, not probed"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn warmup_run_does_not_register_a_flight_for_a_removed_account() {
        let (state, dir) = warmup_state();
        let member = codex_member();
        let active: ActiveIds = ["some-other-live-account".to_string()]
            .into_iter()
            .collect();
        assert_eq!(state.warmup.retain_accounts(&active), 0);

        let _ = warm_account(&state, &member).await;

        assert!(
            state.warmup.inner.lock().unwrap().flights.is_empty(),
            "an account the pool dropped must not be handed a fresh flight"
        );
        assert!(state.warmup.inner.lock().unwrap().entries.is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn warmup_run_registers_and_retires_a_flight_on_the_real_path() {
        let (state, dir) = warmup_state();
        let member = codex_member();
        let active: ActiveIds = [member.id.clone()].into_iter().collect();
        assert_eq!(state.warmup.retain_accounts(&active), 0);

        // The member is not in this state's pool, so `execute` returns without
        // any upstream call -- but the flight is registered and retired for real.
        let out = warm_account(&state, &member).await;

        assert_eq!(out.detail.as_deref(), Some("account_not_found"));
        assert!(
            state.warmup.inner.lock().unwrap().flights.is_empty(),
            "a completed probe must retire its own flight before publishing"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn warmup_finish_flight_keeps_a_newer_generation() {
        let runner = WarmupRunner::default();
        let member = codex_member();
        let fallback = result(&member, "unused");
        let flight = || -> Flight {
            let f = fallback.clone();
            futures::FutureExt::shared(futures::FutureExt::boxed(async move { f }))
        };

        {
            let mut inner = runner.inner.lock().unwrap();
            inner.flights.insert(
                member.id.clone(),
                FlightEntry {
                    generation: 1,
                    flight: flight(),
                },
            );
        }
        // A completion of the registered generation retires its own flight.
        runner.finish_flight(&member.id, 1);
        assert!(runner.inner.lock().unwrap().flights.is_empty());

        // A prune + re-add published generation 2; the stale generation-1
        // completion must leave it in place.
        {
            let mut inner = runner.inner.lock().unwrap();
            inner.flights.insert(
                member.id.clone(),
                FlightEntry {
                    generation: 2,
                    flight: flight(),
                },
            );
        }
        runner.finish_flight(&member.id, 1);
        assert_eq!(
            runner.inner.lock().unwrap().flights.len(),
            1,
            "a stale completion must not delete a newer same-id flight"
        );
        runner.finish_flight(&member.id, 2);
        assert!(runner.inner.lock().unwrap().flights.is_empty());
    }
}
