// allow: SIZE_OK — single-loop failover relay state machine with auth refresh, retry, and in-flight tracking

use std::hash::Hasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt;
use mahoquot_registry::{ModelCapability, ProviderBinding, ProviderId};
use mahoquot_types::{Health, Outcome, PoolMember, SessionHint};

use crate::account::AccountMember;
use crate::compat;
use crate::state::AppState;
use crate::usage::{parse_claude_headers, parse_codex_headers};

fn account_retry_limit(member: &AccountMember, global_retry: i64) -> usize {
    member
        .request_retry_override()
        .unwrap_or(global_retry.max(0))
        .max(0) as usize
}

/// How many times a degenerate generation is retried on the account that
/// produced it before the walk spends a peer. The failure is nondeterministic,
/// so an in-place retry is cheap and preserves that account's prompt cache;
/// three attempts clears the observed rate without stalling the request.
const GEMINI_IN_PLACE_RETRY_LIMIT: usize = 3;

/// How many times an empty upstream turn is retried on the account that
/// produced it before the walk spends a peer. An HTTP 200 stream that ends
/// without text or tool calls is the upstream's transient truncation, not a
/// credential fault: the observed rate clears in place, and the account's
/// prompt cache still serves the retry.
const EMPTY_TURN_IN_PLACE_RETRY_LIMIT: usize = 3;

/// Total wall-clock the in-place empty-turn retry may spend before the walk
/// falls back to a peer. Each retry waits out the upstream's preflight
/// silence again, so without a bound a stall-on-empty account could hold the
/// client for retries × preflight; a stalled peer must not cost more than a
/// few seconds over one preflight window.
const EMPTY_TURN_IN_PLACE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether a failed attempt should be retried on the same account.
///
/// A degenerate generation is the model failing to emit a callable tool
/// request. It is not a transport or credential fault, and it does not follow
/// the account: retrying in place routinely succeeds while the credential's
/// prompt cache is still warm, whereas walking the pool spends a healthy peer
/// and changes nothing about the cause. Every other failure keeps the normal
/// failover behaviour.
fn retries_in_place(failure: &str, retries_used: usize) -> bool {
    compat::gemini_retry_reason(failure).is_some() && retries_used < GEMINI_IN_PLACE_RETRY_LIMIT
}

/// Marks an empty upstream turn the relay should retry on the same account.
///
/// The marker is one prefix on the stream-open failure string so the walk can
/// tell this transient truncation apart from every other pre-commit failure
/// without parsing prose. `compat::open_codex_stream` emits it when an HTTP
/// 200 stream ends without text or tool calls.
const EMPTY_TURN_RETRY_MARKER: &str = "empty_response: ";

/// Whether an empty-turn failure may still be retried in place.
fn empty_turn_retries_in_place(
    failure: &str,
    retries_used: usize,
    elapsed: std::time::Duration,
) -> bool {
    failure.starts_with(EMPTY_TURN_RETRY_MARKER)
        && retries_used < EMPTY_TURN_IN_PLACE_RETRY_LIMIT
        && elapsed < EMPTY_TURN_IN_PLACE_BUDGET
}

#[cfg(test)]
mod empty_turn_retry_tests {
    use super::{
        empty_turn_retries_in_place, EMPTY_TURN_IN_PLACE_BUDGET,
        EMPTY_TURN_IN_PLACE_RETRY_LIMIT,
    };

    #[test]
    fn empty_turn_marker_retries_in_place_until_the_budget_is_spent() {
        let failure =
            "empty_response: upstream stream ended without text or tool calls".to_string();
        let fresh = std::time::Duration::ZERO;
        for used in 0..EMPTY_TURN_IN_PLACE_RETRY_LIMIT {
            assert!(empty_turn_retries_in_place(&failure, used, fresh), "attempt {used}");
        }
        assert!(!empty_turn_retries_in_place(
            &failure,
            EMPTY_TURN_IN_PLACE_RETRY_LIMIT,
            fresh
        ));
        // A stalled account must not hold the client past the retry budget.
        assert!(!empty_turn_retries_in_place(&failure, 0, EMPTY_TURN_IN_PLACE_BUDGET));
        // A different pre-commit failure keeps the normal failover behaviour.
        assert!(!empty_turn_retries_in_place(
            "upstream SSE ended before delivering any event",
            0,
            fresh
        ));
    }
}

fn retry_round_allows(member: &AccountMember, round: usize, global_retry: i64) -> bool {
    round == 0 || account_retry_limit(member, global_retry) >= round
}

fn retry_status(status: u16) -> bool {
    matches!(status, 403 | 408 | 429 | 500 | 502 | 503 | 504)
}

fn retry_round_wait_ms(
    deadlines_ms: impl IntoIterator<Item = i64>,
    now_ms: i64,
    max_interval_secs: i64,
) -> Option<u64> {
    let max_wait_ms = u64::try_from(max_interval_secs.max(0))
        .ok()?
        .saturating_mul(1000);
    deadlines_ms
        .into_iter()
        .map(|deadline| u64::try_from(deadline.saturating_sub(now_ms).max(0)).unwrap_or(0))
        .filter(|wait| *wait <= max_wait_ms)
        .min()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelayMode {
    Native,
    OpenAiCompat,
    Anthropic,
    GeminiNative,
    /// Same upstream request as `OpenAiCompat`; only the reply envelope differs.
    LegacyCompletions,
    /// Non-streaming Gemini token count; the upstream reply is passed through
    /// verbatim so its `promptTokensDetails` reach the client unmodified.
    GeminiCountTokens,
    /// Image generation is relayed without chat translation after a binding
    /// capability gate selects a provider-specific image binding.
    Image,
    /// OpenAI Responses API surface.
    Responses,
}

pub(crate) async fn send_interactions(
    state: &AppState,
    member: &Arc<AccountMember>,
    url: &str,
    wire: &serde_json::Value,
) -> Result<reqwest::Response, String> {
    let client = state
        .try_client_for_member(member)
        .map_err(|error| error.to_string())?;
    let body = Bytes::from(serde_json::to_vec(wire).map_err(|error| error.to_string())?);
    let settings = state.settings.current();
    let retries = account_retry_limit(member, settings.request_retry);
    let mut attempt = 0usize;
    let mut refreshed = false;
    loop {
        let token = member.access_token();
        let mut request = client.post(url).body(body.clone());
        for (name, value) in member.build_upstream_headers() {
            request = request.header(name, value);
        }
        request = request.header(header::CONTENT_TYPE, "application/json");
        let response = request.send().await;
        match response {
            Ok(response)
                if response.status() == StatusCode::UNAUTHORIZED
                    && state.auth_refresh_enabled
                    && !refreshed =>
            {
                refreshed = true;
                drop(response);
                state
                    .refresh_member(member, Some(&token))
                    .await
                    .map_err(|error| error.to_string())?;
                continue;
            }
            Ok(response) if retry_status(response.status().as_u16()) && attempt < retries => {
                let wait = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                let max_wait = u64::try_from(settings.max_retry_interval.max(0)).unwrap_or(0);
                if wait > max_wait {
                    return Ok(response);
                }
                drop(response);
                attempt = attempt.saturating_add(1);
                if wait > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                }
            }
            Ok(response) => return Ok(response),
            Err(error) if attempt < retries => {
                tracing::debug!(%error, "Interactions pre-commit transport retry");
                attempt = attempt.saturating_add(1);
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Token usage reported by an Interactions JSON body, read from its
/// `interaction` wrapper when present and from the top level otherwise.
pub fn parse_interactions_usage(json: &[u8]) -> Option<crate::usage::ResponseTokenUsage> {
    let value = serde_json::from_slice::<serde_json::Value>(json).ok()?;
    let interaction = value.get("interaction").unwrap_or(&value);
    let usage = interaction.get("usage")?;
    let cached = usage
        .get("cached_tokens")
        .or_else(|| usage.get("total_cached_tokens"))
        .and_then(serde_json::Value::as_u64);
    Some(crate::usage::ResponseTokenUsage {
        input_tokens: usage
            .get("input_tokens")
            .or_else(|| usage.get("total_input_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("output_tokens")
            .or_else(|| usage.get("total_output_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        cached_input_tokens: cached.unwrap_or(0),
        cached_input_tokens_known: cached.is_some(),
        reasoning_tokens: usage
            .get("reasoning_tokens")
            .or_else(|| usage.get("total_thought_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        ..Default::default()
    })
}

/// Token usage reported by one Interactions SSE frame. Nearly every frame is a
/// delta without usage, so only frames that can hold the key are parsed.
pub fn interactions_frame_usage(frame: &[u8]) -> Option<crate::usage::ResponseTokenUsage> {
    if may_contain_usage_key(frame) {
        parse_interactions_usage(frame)
    } else {
        None
    }
}

/// Whether raw JSON can hold a `usage` key. The key is either written literally
/// or has a letter escaped, and ASCII lowercase escapes all start with `\u006`
/// or `\u007`. False positives only cost a parse.
fn may_contain_usage_key(json: &[u8]) -> bool {
    json.iter().enumerate().any(|(at, byte)| match byte {
        b'"' => json[at..].starts_with(b"\"usage\""),
        b'\\' => json[at..].starts_with(b"\\u006") || json[at..].starts_with(b"\\u007"),
        _ => false,
    })
}

#[allow(clippy::too_many_arguments)] // Keep the stable relay call contract unchanged.
pub(crate) fn count_interactions_response(
    state: Arc<AppState>,
    member: Arc<AccountMember>,
    auth: &crate::inbound::ResolvedAuth,
    headers: &HeaderMap,
    model: String,
    bytes_in: usize,
    started: std::time::Instant,
    activity: crate::account::AccountActivity,
    response: Response,
) -> Response {
    let status = response.status().as_u16();
    let (parts, body) = response.into_parts();
    let capture = Arc::new(std::sync::Mutex::new(None));
    let usage_capture = Arc::clone(&capture);
    let is_sse = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("event-stream"));
    let observed = futures::stream::unfold(
        (
            body.into_data_stream(),
            compat::events::SseParser::default(),
            Vec::new(),
        ),
        move |(mut source, mut parser, mut json_body)| {
            let capture = Arc::clone(&usage_capture);
            let record_usage = move |usage: Option<crate::usage::ResponseTokenUsage>| {
                if usage.is_some() {
                    *capture.lock().unwrap_or_else(|p| p.into_inner()) = usage;
                }
            };
            async move {
                let Some(next) = source.next().await else {
                    if !is_sse && !json_body.is_empty() {
                        record_usage(parse_interactions_usage(&json_body));
                    }
                    return None;
                };
                if let Ok(bytes) = &next {
                    if is_sse {
                        let mut frames = Vec::new();
                        if let Err(error) = parser.push_raw_data(bytes, &mut frames) {
                            return Some((
                                Err(axum::Error::new(std::io::Error::other(error.message()))),
                                (source, parser, json_body),
                            ));
                        }
                        for frame in frames {
                            record_usage(interactions_frame_usage(&frame));
                        }
                    } else {
                        if json_body.len().saturating_add(bytes.len()) > 32 * 1024 * 1024 {
                            return Some((
                                Err(axum::Error::new(std::io::Error::other(
                                    "Interactions JSON exceeds limit",
                                ))),
                                (source, parser, json_body),
                            ));
                        }
                        json_body.extend_from_slice(bytes);
                    }
                }
                Some((next, (source, parser, json_body)))
            }
        },
    );
    let key_identifier = auth.key_identifier.clone();
    let scoped_entry = key_identifier
        .as_ref()
        .and_then(|key| state.scoped_keys.get(key));
    let in_flight = state.monitor.track_in_flight();
    let outcome = StreamedOutcome {
        _activity: activity,
        state: Arc::clone(&state),
        credential_token: member.access_token(),
        provider: member.provider_name(),
        member,
        event_id: uuid::Uuid::new_v4().to_string(),
        occurred_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| i64::try_from(time.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0),
        model: Some(model),
        key_identifier,
        session: headers
            .get("x-session-id")
            .and_then(|value| value.to_str().ok())
            .map(session_digest),
        scoped_entry,
        upstream_capture: Some(capture),
        devin_outcome: None,
        status,
        started,
        bytes_in,
        fast: false,
    };
    Response::from_parts(
        parts,
        Body::from_stream(CountedStream::new(
            Body::from_stream(observed),
            outcome,
            in_flight,
            state.plugins.clone(),
        )),
    )
}

/// Upstream rejections that mean "this model does not exist", as opposed to a
/// transient failure or a quota condition that will clear.
fn is_unknown_model_rejection(status: StatusCode, body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    // A bare 404 can also be a wrong path on a misconfigured base URL; only a
    // 404 that talks about the model says the model is what is missing.
    (status == StatusCode::NOT_FOUND && lower.contains("model"))
        || (lower.contains("not_found_error") || lower.contains("model_not_found"))
        || (lower.contains("is unavailable") && lower.contains("model"))
        // Zhipu answers an unknown id with its own code and a Chinese message.
        || lower.contains("\"code\":\"1211\"")
        || lower.contains("模型不存在")
}

/// Every name a request for this model could arrive under: as sent, without a
/// thinking suffix, without a vendor prefix, and the id sent upstream. Routing
/// compares the requested, canonical and upstream ids against the exclusion,
/// so all of them are recorded.
fn rejection_keys(requested: Option<&str>, upstream: Option<&str>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        let id = id.trim();
        if !id.is_empty() && !keys.iter().any(|k| k == id) {
            keys.push(id.to_string());
        }
    };
    if let Some(requested) = requested {
        push(requested);
        let base = compat::request::parse_model_suffix(requested)
            .map(|(base, _)| base)
            .unwrap_or(requested);
        push(base);
        push(parse_model_prefix(base).1);
    }
    if let Some(upstream) = upstream {
        push(upstream);
    }
    keys
}

/// Excludes `member` from a model its upstream says does not exist, and
/// persists that, so the model leaves every advertised list once no account is
/// left to serve it and stays out across restarts.
pub(crate) fn record_unknown_model(
    state: &AppState,
    member: &AccountMember,
    requested: Option<&str>,
    upstream: Option<&str>,
    status: StatusCode,
    body: &[u8],
) {
    if !is_unknown_model_rejection(status, body) {
        return;
    }
    let keys = rejection_keys(requested, upstream);
    if keys.is_empty() {
        return;
    }
    for key in &keys {
        member.mark_model_unsupported(key);
    }
    state.model_restrictions.store(true, Ordering::Relaxed);
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let added = state.model_rejections.record(member.id(), &keys, now_unix);
    if !added.is_empty() {
        tracing::info!(
            account = member.id(),
            models = ?added,
            status = status.as_u16(),
            "upstream does not know this model; excluding the account for it"
        );
    }
}

/// Re-admits accounts whose model rejection has aged out, so a model the
/// provider brought back is routed and advertised again.
pub(crate) fn expire_model_rejections(state: &AppState, now_unix: i64) {
    let expired = state.model_rejections.expire(now_unix);
    if expired.is_empty() {
        return;
    }
    let pool = state.pool.load();
    for (account, model) in &expired {
        if let Some(member) = pool.members.iter().find(|m| m.id() == account) {
            member.unmark_model_unsupported(model);
        }
    }
    tracing::info!(
        count = expired.len(),
        "model rejections expired; accounts re-admitted"
    );
}

/// How long an account that failed to open a connection is benched. Long
/// enough to stop burning a failover slot on every request, short enough that a
/// transient network blip heals without operator action.
const TRANSPORT_UNREACHABLE_COOLDOWN_MS: i64 = 60_000;

/// Ceiling for the escalating unreachable bench. A host whose DNS record is
/// gone never recovers on its own, so the account must stop being retried
/// rather than cost a failover slot on every request forever.
const TRANSPORT_UNREACHABLE_MAX_COOLDOWN_MS: i64 = 30 * 60_000;

/// Unreachable bench length grows with the consecutive transport-failure run.
/// Each failure doubles it from the base, so a one-off network blip costs a
/// minute while a dead endpoint stops consuming failover slots. `record_ok`
/// clears the run, so a recovered host returns to service immediately.
fn transport_unreachable_cooldown_ms(member: &AccountMember) -> i64 {
    let run = member.fail_streak.load(Ordering::Relaxed).max(1);
    let factor = 1i64 << run.min(5);
    TRANSPORT_UNREACHABLE_COOLDOWN_MS
        .saturating_mul(factor)
        .min(TRANSPORT_UNREACHABLE_MAX_COOLDOWN_MS)
}

struct FinalFailure {
    status: StatusCode,
    content_type: Option<String>,
    body: Bytes,
}

const MAX_BUFFERED_UPSTREAM_BYTES: usize = 32 * 1024 * 1024;

async fn bounded_response_bytes(resp: reqwest::Response) -> Result<Bytes, String> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        if chunk.len() > MAX_BUFFERED_UPSTREAM_BYTES.saturating_sub(body.len()) {
            return Err("upstream response exceeds buffered byte limit".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

fn buffered_failure_response(message: &str) -> reqwest::Response {
    rebuild_plan_response(
        StatusCode::BAD_GATEWAY,
        &HeaderMap::new(),
        serde_json::json!({"error":{"type":"upstream_error","message":message}})
            .to_string()
            .as_bytes(),
    )
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub fn subscribe_finalizer(
    state: &AppState,
    account_or_event: &str,
) -> tokio::sync::mpsc::Receiver<()> {
    state.subscribe_finalizer(account_or_event)
}

fn reasoning_stream_hold(headers: &HeaderMap) -> std::time::Duration {
    if headers.contains_key("x-test-preflight-deadline-ms") {
        get_preflight_deadline(headers)
    } else {
        std::time::Duration::from_secs(180)
    }
}

fn get_preflight_deadline(headers: &HeaderMap) -> std::time::Duration {
    let ms = headers
        .get("x-test-preflight-deadline-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ms| ms.clamp(1, 600_000))
        .unwrap_or(10_000);
    std::time::Duration::from_millis(ms)
}

struct StreamedOutcome {
    _activity: crate::account::AccountActivity,
    state: Arc<AppState>,
    member: Arc<AccountMember>,
    credential_token: String,
    event_id: String,
    occurred_at_ms: i64,
    provider: String,
    model: Option<String>,
    key_identifier: Option<String>,
    session: Option<String>,
    scoped_entry: Option<Arc<crate::state::ScopedKeyEntry>>,
    upstream_capture: Option<Arc<std::sync::Mutex<Option<crate::usage::ResponseTokenUsage>>>>,
    devin_outcome: Option<Arc<std::sync::Mutex<Option<compat::devin::DevinOutcome>>>>,
    status: u16,
    started: std::time::Instant,
    bytes_in: usize,
    fast: bool,
}

/// Shared state of a counting body: byte counter, bounded head/tail windows
/// for usage parsing, and the pending record — all under one mutex, finalized
/// exactly once at end of stream or on early drop.
struct StreamCapture {
    bytes_out: u64,
    head_tail: crate::usage::HeadTailCapture,
    outcome: Option<StreamedOutcome>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    Eof,
    TransportError,
    Cancelled,
}

impl StreamCapture {
    fn observe(&mut self, data: &[u8]) {
        self.bytes_out += data.len() as u64;
        self.head_tail.push(data);
    }

    /// Spawn the deferred record exactly once; safe to call from `Drop`.
    fn finalize(&mut self, end: StreamEnd) {
        let Some(outcome) = self.outcome.take() else {
            return;
        };
        let token_usage = outcome
            .upstream_capture
            .as_ref()
            .and_then(|capture| {
                *capture
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            })
            .or_else(|| {
                let (head, tail) = self.head_tail.parts();
                crate::usage::extract_response_token_usage(head, tail)
            });
        let tokens = token_usage.map(crate::usage::ResponseTokenUsage::total_tokens);
        let bytes_out = self.bytes_out;
        let state = Arc::clone(&outcome.state);

        let mut success = end == StreamEnd::Eof && outcome.status < 400;
        let mut status = outcome.status;

        if status < 400 {
            status = match end {
                StreamEnd::Eof => status,
                StreamEnd::TransportError => 502,
                StreamEnd::Cancelled => 499,
            };
        }

        // A locally rendered stream that ended on an error frame (an upstream
        // truncated before its finish reason, a mid-stream failure) delivered
        // a failed request even though the HTTP status was already 200.
        if outcome.provider != "devin" && stream_ended_with_error(self.head_tail.parts().1) {
            success = false;
            status = 502;
        }

        if outcome.provider != "devin" {
            if success {
                outcome.member.record_ok();
                state.metrics.served.fetch_add(1, Ordering::Relaxed);
                state.monitor.clear_error(outcome.member.id());
                state
                    .scheduler
                    .record_success(outcome.member.id(), &state.pool.load().members);
                state.router.feedback(outcome.member.id(), Outcome::Success);
            } else {
                outcome.member.record_fail();
            }
        }

        if outcome.provider == "devin" {
            // Defect 1: Default to failure unless verified EOF terminal success!
            success = false;
            let mut terminal_success = false;
            let mut connect_error = None;

            // Find matching member in current pool ONLY IF it has the exact same credential and runtime identity!
            // (Preserves same-credential mutable runtime identity across catalog generations,
            // while rotated credentials are never contaminated).
            let current_pool_member = state
                .pool
                .load()
                .members
                .iter()
                .find(|m| {
                    m.id() == outcome.member.id()
                        && m.access_token() == outcome.credential_token
                        && (Arc::ptr_eq(&outcome.member, m)
                            || outcome.member.shares_runtime_identity(m))
                })
                .cloned();

            if let Some(cell) = outcome.devin_outcome.as_ref() {
                let guard = cell.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(devin) = guard.as_ref() {
                    if let Some(ref code) = devin.error_code {
                        connect_error = Some((code.clone(), devin.error_message.clone()));
                    } else if devin.terminated {
                        terminal_success = true;
                    }
                }
            }

            if terminal_success && end == StreamEnd::Eof {
                success = true;
                outcome.member.record_ok();
                if let Some(ref current) = current_pool_member {
                    if !Arc::ptr_eq(&outcome.member.ok_count, &current.ok_count) {
                        current.record_ok();
                    }
                    state.monitor.clear_error(current.id());
                    state
                        .scheduler
                        .record_success(current.id(), &state.pool.load().members);
                    state.router.feedback(current.id(), Outcome::Success);
                }
                state.metrics.served.fetch_add(1, Ordering::Relaxed);
            } else if let Some((code, _msg)) = connect_error {
                // Connect error in EndStream: fail exactly once, preserve status and
                // health. No persistent error banner: transport-class failures show
                // up via the bench/cooldown state, the request log, and counters.
                status = connect_code_to_http_status(&code).as_u16();
                outcome.member.record_fail();
                if let Some(ref current) = current_pool_member {
                    if !Arc::ptr_eq(&outcome.member.fail_count, &current.fail_count) {
                        current.record_fail();
                    }
                    if code == "resource_exhausted" {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                            .unwrap_or(0);
                        let until = cooldown_deadline_ms(now_ms, 300);
                        bench_exhausted_quota(
                            current,
                            outcome.model.as_deref(),
                            until,
                            crate::account::BenchKind::RateLimited,
                        );
                    } else if code == "unauthenticated" {
                        current.set_health(Health::AuthFailed);
                    }
                }
                if code == "resource_exhausted" {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                        .unwrap_or(0);
                    let until = cooldown_deadline_ms(now_ms, 300);
                    bench_exhausted_quota(
                        &outcome.member,
                        outcome.model.as_deref(),
                        until,
                        crate::account::BenchKind::RateLimited,
                    );
                } else if code == "unauthenticated" {
                    outcome.member.set_health(Health::AuthFailed);
                }
            } else {
                // Client cancellation / premature disconnect / incomplete stream.
                // Client-driven cancellations are routine agent behavior, not an
                // account fault — no persistent error banner.
                outcome.member.record_fail();
                if let Some(ref current) = current_pool_member {
                    if !Arc::ptr_eq(&outcome.member.fail_count, &current.fail_count) {
                        current.record_fail();
                    }
                }
                if status == 200 {
                    status = 499;
                }
            }
        }

        if let Some(lease) = &outcome.member.home_lease {
            lease.release();
        }

        // An HTTP error response (status >= 400) that streamed through the
        // shared finalizer is a failed request, not a success.
        if status >= 400 {
            success = false;
        }

        observe_stream_account(&outcome, "finalized", Some(status));

        // The guard's `Drop` balances the in-flight counter exactly once, so a
        // panic in the recording (or a future dropped before its first poll)
        // cannot strand the increment and wedge every later quiescence wait.
        let recording_guard = state.begin_outcome_recording();
        tokio::spawn(async move {
            let _recording_guard = recording_guard;
            let record = OutcomeRecord {
                event_id: &outcome.event_id,
                occurred_at_ms: outcome.occurred_at_ms,
                provider: outcome.provider.clone(),
                account: Some(outcome.member.id()),
                model: outcome.model.as_deref(),
                key_identifier: outcome.key_identifier.as_deref(),
                session: outcome.session.as_deref(),
                scoped_entry: outcome.scoped_entry.as_deref(),
                status,
                success,
                elapsed_ms: outcome.started.elapsed().as_millis() as u64,
                bytes_in: outcome.bytes_in,
                bytes_out,
                tokens,
                fast: outcome.fast,
                token_usage,
            };
            record_request_outcome(&state, record).await;
            state.notify_finalizer(Some(outcome.member.id()), &outcome.event_id);
            tracing::info!(
                "cancel_observation={}",
                serde_json::json!({
                    "event": "recorded", "request_id": outcome.event_id
                })
            );
        });
    }
}

fn stream_ended_with_error(tail: &[u8]) -> bool {
    let text = String::from_utf8_lossy(tail);
    text.lines()
        .rev()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .any(|value| {
            value.get("error").is_some_and(|e| !e.is_null())
                || matches!(
                    value["type"].as_str(),
                    Some("response.failed" | "response.incomplete")
                )
        })
}

type SharedCapture = Arc<std::sync::Mutex<StreamCapture>>;

// No credentials, headers, prompts or response content in lifecycle observations.
fn observe_stream_account(outcome: &StreamedOutcome, event: &str, status: Option<u16>) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let health = outcome.member.health();
    tracing::info!(
        "cancel_observation={}",
        serde_json::json!({
            "event": event, "request_id": outcome.event_id,
            "account": outcome.member.id(), "model": outcome.model,
            "health": format!("{health:?}"),
            "group_cooldown_ms": outcome.member.earliest_group_cooldown_ms(now_ms),
            "eligible": health.is_available(now_ms) && outcome.model.as_deref()
                .is_none_or(|model| outcome.member.group_available(model, now_ms)),
            "status": status,
        })
    );
}

fn with_capture(shared: &SharedCapture, f: impl FnOnce(&mut StreamCapture)) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard);
}

/// Stream wrapper over the success response body: counts delivered bytes,
/// captures head/tail windows for usage parsing, and spawns the request
/// record at end of stream. Chunks pass through untouched — nothing is
/// buffered beyond the bounded capture windows.
struct CountedStream {
    inner: http_body_util::BodyStream<Body>,
    shared: SharedCapture,
    in_flight: Option<crate::monitor::InFlightGuard>,
    plugins: Option<Arc<crate::plugins::loader::PluginHost>>,
    stream_request_id: String,
    stream_chunk_index: i64,
}

impl CountedStream {
    fn new(
        body: Body,
        outcome: StreamedOutcome,
        in_flight: crate::monitor::InFlightGuard,
        plugins: Option<Arc<crate::plugins::loader::PluginHost>>,
    ) -> Self {
        let stream_request_id = outcome.event_id.clone();
        observe_stream_account(&outcome, "stream-open", None);
        Self {
            in_flight: Some(in_flight),
            inner: http_body_util::BodyStream::new(body),
            shared: SharedCapture::new(std::sync::Mutex::new(StreamCapture {
                bytes_out: 0,
                head_tail: crate::usage::HeadTailCapture::new(),
                outcome: Some(outcome),
            })),
            plugins,
            stream_request_id,
            stream_chunk_index: 0,
        }
    }

    fn release_guard(&mut self) {
        if let Some(guard) = self.in_flight.take() {
            drop(guard);
            tracing::info!(
                "cancel_observation={}",
                serde_json::json!({
                    "event": "guard-release", "request_id": self.stream_request_id
                })
            );
        }
    }
}

impl Drop for CountedStream {
    fn drop(&mut self) {
        self.release_guard();
        with_capture(&self.shared, |capture| {
            capture.finalize(StreamEnd::Cancelled)
        });
    }
}

impl futures::Stream for CountedStream {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        loop {
            match std::task::ready!(std::pin::Pin::new(&mut self.inner).poll_next(cx)) {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        let mut chunk_bytes = data.clone();
                        if let Some(plugins) = self.plugins.as_ref().filter(|p| !p.is_empty()) {
                            let hooks =
                                crate::plugins::hooks::PluginHookRegistry::new(plugins.clone());
                            let chunk_idx = self.stream_chunk_index;
                            self.stream_chunk_index += 1;
                            let res = hooks.intercept_stream_chunk(
                                crate::plugins::hooks::StreamChunkInterceptRequest {
                                    request_id: self.stream_request_id.clone(),
                                    source_format: String::new(),
                                    model: String::new(),
                                    requested_model: String::new(),
                                    request_headers: std::collections::HashMap::new(),
                                    response_headers: std::collections::HashMap::new(),
                                    original_request: Vec::new(),
                                    request_body: Vec::new(),
                                    body: chunk_bytes.to_vec(),
                                    history_chunks: Vec::new(),
                                    chunk_index: chunk_idx,
                                    metadata: std::collections::HashMap::new(),
                                },
                            );
                            if res.drop_chunk {
                                continue;
                            }
                            if !res.body.is_empty() {
                                chunk_bytes = Bytes::from(res.body);
                            }
                        }
                        with_capture(&self.shared, |capture| capture.observe(&chunk_bytes));
                        return std::task::Poll::Ready(Some(Ok(chunk_bytes)));
                    }
                }
                Some(Err(error)) => {
                    self.release_guard();
                    with_capture(&self.shared, |capture| {
                        capture.finalize(StreamEnd::TransportError)
                    });
                    return std::task::Poll::Ready(Some(Err(error)));
                }
                None => {
                    self.release_guard();
                    with_capture(&self.shared, |capture| capture.finalize(StreamEnd::Eof));
                    return std::task::Poll::Ready(None);
                }
            }
        }
    }
}

/// Fields of one finalized request record, handed to `record_request_outcome`
/// by the synchronous error paths and the streamed-success finalizer alike.
struct OutcomeRecord<'a> {
    event_id: &'a str,
    occurred_at_ms: i64,
    provider: String,
    account: Option<&'a str>,
    model: Option<&'a str>,
    key_identifier: Option<&'a str>,
    session: Option<&'a str>,
    scoped_entry: Option<&'a crate::state::ScopedKeyEntry>,
    status: u16,
    success: bool,
    elapsed_ms: u64,
    bytes_in: usize,
    bytes_out: u64,
    tokens: Option<u64>,
    /// Whether this request left for the upstream carrying the priority service
    /// tier, i.e. whether the caller's fast-mode switch applied to it.
    fast: bool,
    token_usage: Option<crate::usage::ResponseTokenUsage>,
}

async fn record_request_outcome(state: &AppState, record: OutcomeRecord<'_>) {
    let timestamp = now_unix_secs();
    // The tier is injected into the codex wire document, which only a codex
    // member sends: the OpenAI-chat, Antigravity, Claude, and Devin adapters
    // re-derive their own body from the caller's original, so a plan the
    // injector rewrote is not by itself proof that the request left fast.
    let fast = record.fast && record.provider == "codex";
    let token_usage = record.token_usage.unwrap_or_default();
    let tokens_reported = record.token_usage.is_some();
    let total_tokens = token_usage.total_tokens();
    if total_tokens > 0 {
        if let Some(entry) = record.scoped_entry {
            let charged = entry.consume(total_tokens);
            // The atomic is authoritative while the process lives; mirroring it
            // into the settings document is what makes a restart resume from
            // the spent balance instead of handing the allowance back.
            persist_scoped_usage(state, &entry.key.id, charged).await;
        }
    }
    state.history.enqueue(crate::request_history::UsageEvent {
        event_id: record.event_id.to_string(),
        occurred_at_ms: record.occurred_at_ms,
        account_identifier: record.account.unwrap_or("unknown").to_string(),
        provider: record.provider.clone(),
        model: record.model.unwrap_or("unknown").to_string(),
        key_identifier: record.key_identifier.map(ToString::to_string),
        session_identifier: record.session.map(ToString::to_string),
        status_code: record.status,
        succeeded: record.success,
        input_tokens: token_usage.input_tokens,
        output_tokens: token_usage.output_tokens,
        cached_input_tokens: token_usage.cached_input_tokens,
        cached_input_tokens_known: token_usage.cached_input_tokens_known,
        cache_write_tokens: token_usage.cache_write_tokens,
        cache_write_tokens_known: token_usage.cache_write_tokens_known,
        reasoning_tokens: token_usage.reasoning_tokens,
        total_tokens: token_usage.total_tokens(),
        latency_ms: record.elapsed_ms,
        fast,
        tokens_reported,
    });
    state.telemetry.record_with_account(
        timestamp,
        &record.provider,
        record.account,
        record.success,
    );
    if let (Some(account), Some(token_usage)) = (record.account, record.token_usage) {
        state.telemetry.record_tokens(
            timestamp,
            &record.provider,
            account,
            token_usage.input_tokens,
            token_usage.output_tokens,
        );
    }
    let mut entry = serde_json::json!({
        "kind": "request",
        "event-id": record.event_id,
        "timestamp": timestamp,
        "provider": record.provider.as_str(),
        "account": record.account,
        "model": record.model.unwrap_or(""),
        "status": record.status,
        "success": record.success,
        "latency-ms": record.elapsed_ms,
        "bytes-in": record.bytes_in,
        "bytes-out": record.bytes_out,
        "tokens": record.tokens,
    });
    // In observed test samples the upstream echoed `auto`/`default`, so this marker
    // records that the request left carrying the fast/priority tier (pre-response
    // request configuration, not served-tier proof).
    if fast {
        entry["fast"] = serde_json::Value::Bool(true);
    }
    let line = entry.to_string();
    // The live tail is always fed; file persistence is the only gated part.
    state.log_tail.push(line.clone());
    // A Home-coordinated node mirrors each request record to Home's
    // `request-log` queue (Task 32). Off the async executor: RESP is blocking.
    if let Some(home) = state.home_client() {
        if home.enabled() && !home.dispatch_fenced() {
            let payload = line.clone().into_bytes();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = home.rpush_request_log(&payload) {
                    tracing::warn!(%error, "failed to push request log to Home");
                }
            });
        }
    }
    track_cline_daily_usage(state, &record, timestamp);
    let settings = state.settings.current();
    if !settings.logging_to_file {
        return;
    }
    let settings = (*settings).clone();
    let log_guard = state.begin_outcome_recording();
    tokio::task::spawn_blocking(move || {
        let _guard = log_guard;
        crate::management::observability::append_log_line(&settings, &line);
    });
}

/// Cline daily-budget tracking: count served tokens and surface the running
/// estimate in the account's quota bucket.
///
/// Display only. The 24h budget is the gateway's own guess at an allowance it
/// does not meter and upstream never confirms, so it must not withhold an
/// account from routing: benching on an estimate throws away real capacity and
/// turns a healthy account into a 503. Exhaustion is upstream's call, made
/// through the cap 429 that `record_cooldown` benches on.
fn track_cline_daily_usage(state: &AppState, record: &OutcomeRecord<'_>, timestamp: i64) {
    if record.status != 200 {
        return;
    }
    let Some(usage) = record.token_usage else {
        return;
    };
    let Some(account) = record.account else {
        return;
    };
    let pool = state.pool.load();
    let Some(member) = pool.members.iter().find(|m| m.id() == account).cloned() else {
        return;
    };
    drop(pool);
    if member.provider_name() != "cline" {
        return;
    }
    let Some(model) = record.model else {
        return;
    };
    let tracker = member.cline_trackers().for_model(model);
    tracker.observe(usage.total_tokens(), timestamp);
    let reset_unix = tracker.estimated_reset_unix();
    if reset_unix <= timestamp {
        return;
    }
    // 100% is reserved for an upstream-confirmed cap: `record_cooldown` passes
    // it literally on a cap 429, and every UI surface reads it as real
    // exhaustion. An estimate that ran past the reference budget must stay
    // below that mark, or a still-routable account renders as benched.
    let percent = tracker.used_percent().unwrap_or(0.0).min(99.9);
    record_cline_quota_bucket(&member, model, reset_unix - timestamp, timestamp, percent);
}

/// Mirror a scoped key's live token counter into the settings document.
///
/// Skipped when the persisted value already covers the charge, so a burst of
/// zero-token or already-recorded outcomes does not turn into a disk write.
async fn persist_scoped_usage(state: &AppState, identifier: &str, charged: u64) {
    let already_persisted = state
        .settings
        .current()
        .scoped_api_keys
        .iter()
        .find(|key| key.id == identifier)
        .map(|key| key.token_used);
    match already_persisted {
        Some(persisted) if persisted >= charged => return,
        Some(_) => {}
        None => return,
    }

    let identifier = identifier.to_string();
    let settings = Arc::clone(&state.settings);
    let result =
        tokio::task::spawn_blocking(move || settings.record_scoped_key_usage(&identifier, charged))
            .await;
    match result {
        Ok(Err(err)) => tracing::warn!("failed to persist scoped key usage: {err}"),
        Err(err) => tracing::warn!("scoped key usage persistence task failed: {err}"),
        Ok(Ok(_)) => {}
    }
}

struct RelayPlan {
    upstream_path: String,
    body: Bytes,
    /// Client-requested model. This stays unchanged for external response
    /// rewriting; routing and upstream translation use `ResolvedRoute`.
    model: Option<String>,
    mode: RelayMode,
    client_stream: bool,
    include_usage: bool,
    openai_body: Option<serde_json::Value>,
    original_body: Bytes,
}

impl RelayPlan {
    fn parsed_original_body(&self) -> Option<&serde_json::Value> {
        matches!(
            self.mode,
            RelayMode::OpenAiCompat | RelayMode::LegacyCompletions
        )
        .then(|| self.openai_body.as_ref())
        .flatten()
    }
}

struct UpstreamTarget {
    url: String,
    body: Bytes,
    protocol: compat::Protocol,
    headers: Option<Vec<(String, String)>>,
    replay: Option<compat::signature_ledger::ReplayScope>,
}

struct UpstreamExchange {
    response: reqwest::Response,
    cursor_reply: Option<tokio::sync::mpsc::Sender<Bytes>>,
}

#[derive(Clone, Debug)]
struct ResolvedProviderClass {
    binding: ProviderBinding,
    upstream_model: String,
}

#[derive(Clone, Debug)]
struct ResolvedRoute {
    canonical_model: String,
    #[allow(dead_code)]
    capabilities: std::collections::BTreeSet<ModelCapability>,
    provider_classes: Vec<ResolvedProviderClass>,
}

/// Text carried by a Responses content value: either a bare string or an
/// array of typed text parts. Non-text parts (images, files) are dropped here
/// because only system text is being hoisted out of `input`.
fn responses_content_text(content: Option<&serde_json::Value>) -> Option<String> {
    match content? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(parts) => {
            let joined = parts
                .iter()
                .filter(|part| {
                    matches!(
                        part.get("type").and_then(serde_json::Value::as_str),
                        Some("input_text" | "output_text" | "text")
                    )
                })
                .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// Shape a public Responses request for the strict Codex backend.
///
/// The public surface accepts envelope fields the Codex endpoint rejects, and
/// Codex only reads a structured `input` array whose system text belongs in
/// top-level `instructions`. Function calls, encrypted reasoning and every
/// other item pass through byte-for-byte: this is a sanitizer, not a rebuild.
fn normalize_native_codex_responses(body: &Bytes) -> Result<Bytes, String> {
    let Ok(mut document) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Ok(body.clone());
    };
    let Some(object) = document.as_object_mut() else {
        return Ok(body.clone());
    };
    // Verified rejections: the Codex backend answers `Unsupported parameter`
    // for these public-Responses envelope fields. Keyed prompt caching,
    // streaming and no-store are the values it requires.
    object.remove("metadata");
    object.remove("truncation");
    object.remove("max_output_tokens");
    object.insert("stream".into(), serde_json::Value::Bool(true));
    object.insert("store".into(), serde_json::Value::Bool(false));

    let Some(input) = object.remove("input") else {
        return Ok(Bytes::from(document.to_string()));
    };
    let items = match input {
        serde_json::Value::String(text) => vec![serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })],
        serde_json::Value::Array(items) => items,
        other => {
            object.insert("input".into(), other);
            return Ok(Bytes::from(document.to_string()));
        }
    };

    let mut system_text = Vec::new();
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        let is_message = matches!(
            item.get("type").and_then(serde_json::Value::as_str),
            None | Some("message")
        );
        if is_message
            && matches!(
                item.get("role").and_then(serde_json::Value::as_str),
                Some("system" | "developer")
            )
        {
            if let Some(text) = responses_content_text(item.get("content")) {
                if !text.trim().is_empty() {
                    system_text.push(text);
                }
            }
            continue;
        }
        kept.push(item);
    }
    if !system_text.is_empty() {
        let hoisted = system_text.join("\n\n");
        let merged = match object
            .get("instructions")
            .and_then(serde_json::Value::as_str)
            .filter(|existing| !existing.trim().is_empty())
        {
            Some(existing) => format!("{hoisted}\n\n{existing}"),
            None => hoisted,
        };
        object.insert("instructions".into(), serde_json::Value::String(merged));
    }
    object.insert("input".into(), serde_json::Value::Array(kept));
    Ok(Bytes::from(document.to_string()))
}

fn normalize_developer_role(value: &mut serde_json::Value) {
    if let Some(messages) = value.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for msg in messages {
            if let Some(msg_obj) = msg.as_object_mut() {
                if msg_obj.get("role").and_then(|r| r.as_str()) == Some("developer") {
                    msg_obj.insert(
                        "role".to_string(),
                        serde_json::Value::String("system".to_string()),
                    );
                }
            }
        }
    }
}

fn body_with_model(body: &Bytes, model: &str) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.clone();
    };
    let Some(object) = value.as_object_mut() else {
        return body.clone();
    };
    object.insert(
        "model".to_string(),
        serde_json::Value::String(model.to_string()),
    );
    normalize_developer_role(&mut value);
    Bytes::from(value.to_string())
}

fn parse_body_with_model(body: &Bytes, model: &str) -> (serde_json::Value, String) {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (serde_json::json!({}), String::new());
    };
    let requested = value
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "model".to_string(),
            serde_json::Value::String(model.to_string()),
        );
        normalize_developer_role(&mut value);
    }
    (value, requested)
}

/// `[1m]` on a model id is the client's request for the 1M-token context
/// window (Claude Code's convention), not part of any provider's model name.
/// Generic accounts may list `glm-5.3[1m]` so clients can pick that window, but
/// the upstream only knows `glm-5.3` and answers the bracketed id with "model
/// does not exist" (Zhipu code 1211).
fn strip_context_window_marker(model: &str) -> &str {
    let trimmed = model.trim_end();
    let len = trimmed.len();
    if len > 4
        && trimmed.is_char_boundary(len - 4)
        && trimmed[len - 4..].eq_ignore_ascii_case("[1m]")
    {
        trimmed[..len - 4].trim_end()
    } else {
        model
    }
}

fn openai_body_with_model(plan: &RelayPlan, model: &str) -> Option<serde_json::Value> {
    let mut body = plan.openai_body.clone()?;
    // Internal translation markers never leave the gateway. A mid-conversation
    // effort update is folded back into the ordinary `reasoning.effort` field:
    // providers consuming this body have no `configuration_update` item, and
    // their effort settings live outside the prompt prefix anyway.
    let mut effort_update: Option<String> = None;
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        messages.retain(|message| {
            if let Some(effort) = message
                .get("x_effort_update")
                .and_then(serde_json::Value::as_str)
            {
                effort_update = Some(effort.to_string());
                return false;
            }
            true
        });
        for message in messages {
            if let Some(object) = message.as_object_mut() {
                object.remove("x_anthropic_tool_result");
            }
        }
    }
    if let Some(effort) = effort_update {
        if let Some(object) = body.as_object_mut() {
            object.insert(
                "reasoning".to_string(),
                serde_json::json!({"effort": effort}),
            );
        }
    }
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "model".to_string(),
            serde_json::Value::String(model.to_string()),
        );
    }
    normalize_developer_role(&mut body);
    Some(body)
}

/// The OpenAI-shaped body for a Claude upstream: a thinking suffix the client
/// put on its model (`claude-x(2048)`) is an option, not part of the model id,
/// so it is kept on the upstream model for the Anthropic translation to
/// resolve (Task 5).
fn openai_body_with_model_keep_suffix(plan: &RelayPlan, model: &str) -> Option<serde_json::Value> {
    let suffix = plan
        .openai_body
        .as_ref()?
        .get("model")
        .and_then(serde_json::Value::as_str)
        .and_then(|requested| compat::request::parse_model_suffix(requested).ok())
        .and_then(|(_, suffix)| suffix.map(str::to_string));
    match suffix {
        Some(suffix)
            if compat::request::parse_model_suffix(model).is_ok_and(|(_, s)| s.is_none()) =>
        {
            anthropic_openai_body(plan, &format!("{model}({suffix})"))
        }
        _ => anthropic_openai_body(plan, model),
    }
}

/// The OpenAI-shaped body for a Claude upstream. Unlike the general helper this
/// keeps the mid-conversation effort marker: `openai_to_anthropic` turns it into
/// the beta-gated `role: "system"` effort message that preserves the cache.
fn anthropic_openai_body(plan: &RelayPlan, model: &str) -> Option<serde_json::Value> {
    let mut body = plan.openai_body.clone()?;
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for message in messages {
            if let Some(object) = message.as_object_mut() {
                object.remove("x_anthropic_tool_result");
            }
        }
    }
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "model".to_string(),
            serde_json::Value::String(model.to_string()),
        );
    }
    normalize_developer_role(&mut body);
    Some(body)
}

/// Stable CLIProxyAPI-compatible session id: `-` + a 63-bit suffix of
/// SHA-256 over the caller-provided affinity identity, never the raw header.
/// The same value labels a history row, so a row and the signature ledger
/// entry it produced (keyed on model + this id) can be joined.
fn session_digest(identity: &str) -> String {
    let digest = crate::request_history::sha256(identity.as_bytes());
    let mut value = u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    value &= 0x7FFF_FFFF_FFFF_FFFF;
    format!("-{value}")
}

fn first_user_text_in_entries(entries: &[serde_json::Value]) -> Option<String> {
    for msg in entries {
        if msg.get("role").and_then(|r| r.as_str()) == Some("user") {
            if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            } else if let Some(parts) = msg.get("content").and_then(|c| c.as_array()) {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Antigravity replay identity for a caller that sends no session header: the
/// first user text of the request. This mirrors CLIProxyAPI's
/// `generateStableSessionID` and OpenCodex's fallback anchor; the value is
/// hashed before it reaches the wire, so the text itself never leaves.
fn body_session_anchor(body: &serde_json::Value) -> Option<String> {
    if let Some(messages) = body.get("messages").and_then(serde_json::Value::as_array) {
        if let Some(text) = first_user_text_in_entries(messages) {
            return Some(format!("body-{text}"));
        }
    }
    if let Some(input) = body.get("input").and_then(serde_json::Value::as_array) {
        if let Some(text) = first_user_text_in_entries(input) {
            return Some(format!("body-{text}"));
        }
    }
    None
}

/// A Claude OAuth account whose messages go to api.anthropic.com itself gets
/// the full Claude Code wire profile; relays (ccapi) keep the legacy shape.
fn is_direct_claude_oauth(member: &AccountMember, state: &AppState) -> bool {
    member.kind() == crate::account::ProviderKind::Claude
        && member.relay_api_key().is_none()
        && !state.settings.current().disable_claude_cloak_mode
        && crate::claude_wire::is_direct_base(member.upstream_override.as_deref())
}

fn is_claude_member(member: &AccountMember) -> bool {
    member.kind() == crate::account::ProviderKind::Claude && !member.is_nekos_relay()
}

/// Record the denial on the account. Enforcement (or a second plain denial
/// inside the window) adds the account to the persisted suspected list, which
/// only an operator clears.
async fn handle_claude_denial(
    state: &AppState,
    member: &AccountMember,
    status: u16,
    message: &str,
    denial: crate::claude_denial::Denial,
) {
    member.record_fail();
    let now = now_unix_secs();
    let promote = match denial {
        crate::claude_denial::Denial::Enforcement => true,
        crate::claude_denial::Denial::Denied => state.claude_denials.record(member.id(), now),
        crate::claude_denial::Denial::Other => false,
    };
    if !promote {
        state
            .monitor
            .record_error(member.id(), status, "claude permission denial");
        return;
    }
    let reason = crate::claude_denial::enforcement_reason(status, message);
    state.monitor.record_error(
        member.id(),
        status,
        &format!("suspected enforcement: {reason}"),
    );
    tracing::warn!(account = %member.id(), %reason, "claude account benched as suspected");
    state.claude_quarantine.insert(member.id());
    let account = member.id().to_string();
    let settings = Arc::clone(&state.settings);
    let result = tokio::task::spawn_blocking(move || {
        settings.mutate(|document| {
            document.claude_suspected_accounts.insert(
                account,
                crate::management::settings::SuspectedAccount {
                    reason,
                    at_unix: now,
                },
            );
        })
    })
    .await;
    match result {
        Ok(Err(err)) => tracing::warn!("failed to persist suspected claude account: {err}"),
        Err(err) => tracing::warn!("suspected claude account persistence task failed: {err}"),
        Ok(Ok(_)) => {}
    }
}

// The relay resolves routing from these eight independent inputs; bundling
// them into a struct would only move the same data behind one more layer.
#[allow(clippy::too_many_arguments)]
fn resolve_target(
    pool: &crate::state::PoolSnapshot,
    member: &AccountMember,
    selected_token: &str,
    plan: &RelayPlan,
    upstream_model: &str,
    session_affinity: Option<&str>,
    body_affinity: &mut LazyBodyAffinity,
    state: &AppState,
    client_headers: &HeaderMap,
    refusal_nudge: bool,
) -> Result<UpstreamTarget, String> {
    // Generic accounts keep the host on base_url. upstream_override is only a
    // redirect; ignoring base_url posts xAI chat at a relative path and never
    // reaches api.x.ai.
    let stored_base = member.generic_base_url();
    let upstream = crate::url::account_upstream_base(
        member.upstream_override.as_deref(),
        stored_base.as_deref(),
    );
    if is_direct_claude_oauth(member, state) {
        let mut anthropic_val: serde_json::Value = if plan.mode == RelayMode::Anthropic {
            let (mut value, requested) = parse_body_with_model(&plan.original_body, upstream_model);
            // A thinking suffix on the client's model (claude-x(2048)) is
            // resolved exactly as on the translated paths (Task 5).
            compat::claude::apply_native_thinking_suffix(&requested, upstream_model, &mut value)?;
            value
        } else {
            let openai =
                openai_body_with_model_keep_suffix(plan, upstream_model).ok_or_else(|| {
                    "Anthropic provider requires an OpenAI-shaped request".to_string()
                })?;
            compat::claude::openai_to_anthropic(&openai)?
        };
        if refusal_nudge {
            compat::claude::append_refusal_nudge(&mut anthropic_val);
        }
        // The wire profile only rewrites breakpoints the caller already sent;
        // a request without any would re-bill the whole conversation every
        // turn, so mark the last message as the relay paths do.
        compat::claude::apply_prompt_cache_breakpoints(&mut anthropic_val);

        let account_uuid = member.account_id().unwrap_or_default();
        let wire_affinity = affinity_header(client_headers, true).or_else(|| {
            body_affinity
                .get(&plan.original_body, plan.parsed_original_body())
                .and_then(BodyAffinity::explicit_id)
                .map(str::to_string)
        });
        let mut wire = crate::claude_wire::build_with_headers(
            anthropic_val,
            &crate::claude_wire::Identity {
                account_key: member.id(),
                account_uuid: &account_uuid,
                session_affinity: wire_affinity.as_deref(),
                device_id: member.claude_device_id(),
                chain: Some(&state.claude_turn_chain),
            },
            Some(client_headers),
            crate::claude_wire::is_subagent(client_headers),
        )?;
        if plan.mode == RelayMode::Anthropic {
            crate::claude_wire::preserve_native_bytes(&mut wire, &plan.original_body)?;
        }
        let mut headers = wire.headers;
        if let Some(auth) = headers.iter_mut().find(|(k, _)| k == "authorization") {
            auth.1 = format!("Bearer {}", selected_token);
        }
        return Ok(UpstreamTarget {
            url: crate::claude_wire::messages_url(member.upstream_override.as_deref()),
            body: Bytes::from(wire.body),
            protocol: compat::Protocol::Anthropic,
            headers: Some(headers),
            replay: None,
        });
    }

    if plan.mode == RelayMode::Image {
        let base = upstream.unwrap_or_default();
        return Ok(UpstreamTarget {
            url: crate::url::join_provider_path(base, &plan.upstream_path),
            body: body_with_model(&plan.original_body, upstream_model),
            protocol: compat::Protocol::Codex,
            headers: None,
            replay: None,
        });
    }

    if plan.mode == RelayMode::GeminiCountTokens {
        if member.kind() != crate::account::ProviderKind::Antigravity {
            return Err("gemini-native requests need an antigravity account".to_string());
        }
        let mut gemini: serde_json::Value = serde_json::from_slice(&plan.body)
            .map_err(|e| format!("invalid gemini request: {e}"))?;
        // Probed against cloudcode-pa v1internal:countTokens: it accepts only
        // {"request": GenerateContentRequest}. A bare body, a
        // "generateContentRequest" key, or a sibling model/project field are
        // all rejected as unknown fields.
        if let Some(obj) = gemini.as_object_mut() {
            obj.remove("model");
            obj.remove("stream");
        }
        let wrapped = serde_json::json!({ "request": gemini });
        return Ok(UpstreamTarget {
            url: crate::url::build_antigravity_count_tokens_url(upstream),
            body: Bytes::from(wrapped.to_string()),
            protocol: compat::Protocol::Antigravity,
            headers: None,
            replay: None,
        });
    }

    if plan.mode == RelayMode::GeminiNative {
        if member.kind() == crate::account::ProviderKind::Devin {
            let openai_body = openai_body_with_model(plan, upstream_model)
                .ok_or_else(|| "Devin requires an OpenAI-shaped request".to_string())?;
            let token = selected_token.to_string();
            let chat_model_uid = upstream_model
                .strip_prefix("devin/")
                .unwrap_or(upstream_model)
                .to_string();
            let supports_vision = pool.devin_model_supports_vision(member.id(), &chat_model_uid);
            let params = compat::devin::DevinRequestParams {
                token: token.clone(),
                chat_model_uid,
                supports_vision,
                trajectory_id: uuid::Uuid::new_v4().to_string(),
                cascade_id: uuid::Uuid::new_v4().to_string(),
                execution_id: uuid::Uuid::new_v4().to_string(),
                fingerprint: "0123456789abcdef0123456789abcdef".to_string(),
            };
            let mut id_counter = 0u64;
            let mut new_id = || {
                id_counter += 1;
                format!("{}-{}", uuid::Uuid::new_v4(), id_counter)
            };
            let wire = compat::devin::build_chat_request(&openai_body, &params, &mut new_id)
                .map_err(|e| format!("failed to build Devin request: {e}"))?;
            let framed = compat::devin::frame_data(&wire);
            let url = crate::url::build_provider_url(
                member.kind(),
                upstream,
                "/exa.api_server_pb.ApiServerService/GetChatMessage",
            );
            return Ok(UpstreamTarget {
                url,
                body: Bytes::from(framed),
                protocol: compat::Protocol::Devin,
                headers: Some(vec![
                    (
                        "authorization".to_string(),
                        compat::devin::authorization_header(&token),
                    ),
                    (
                        "content-type".to_string(),
                        compat::devin::STREAM_CONTENT_TYPE.to_string(),
                    ),
                    ("connect-protocol-version".to_string(), "1".to_string()),
                ]),
                replay: None,
            });
        }

        // The client already speaks Gemini, so only the envelope is added.
        if member.kind() != crate::account::ProviderKind::Antigravity {
            return Err("gemini-native requests need an antigravity or devin account".to_string());
        }
        let project = member
            .project_id()
            .ok_or_else(|| "antigravity account missing project_id".to_string())?;
        let gemini: serde_json::Value = serde_json::from_slice(&plan.body)
            .map_err(|e| format!("invalid gemini request: {e}"))?;
        let model = upstream_model.to_string();
        let session_id = session_affinity.map(session_digest);
        let mut inner = gemini;
        if let Some(obj) = inner.as_object_mut() {
            obj.remove("model");
            obj.remove("stream");
            // Same stable cohort id the chat path sends, so a Gemini-speaking
            // client is not the one caller that looks session-less upstream.
            if let Some(session_id) = session_id.as_deref() {
                obj.insert("sessionId".to_string(), serde_json::json!(session_id));
            }
        }
        // Claude-ness follows the model identity; the step count is separate.
        let labels = crate::v1beta::labels_for(member, &model, model.starts_with("claude-"));
        let wrapped =
            crate::v1beta::wrap_for_antigravity_with_labels(&model, &project, &inner, &labels);
        return Ok(UpstreamTarget {
            url: crate::url::build_antigravity_url(upstream),
            body: Bytes::from(wrapped.to_string()),
            protocol: compat::Protocol::Antigravity,
            headers: None,
            // The client speaks Gemini and carries its own signatures in
            // it; the scope is here so the response still lands in the
            // ledger this session reads back from.
            replay: session_id
                .as_deref()
                .map(|session_id| state.signature_ledger.scope(upstream_model, session_id)),
        });
    }

    if member.kind() != crate::account::ProviderKind::Antigravity {
        if member.kind() == crate::account::ProviderKind::Devin {
            if matches!(plan.mode, RelayMode::Native) {
                return Err("Devin does not support native/responses relay mode yet".to_string());
            }
            let openai_body = openai_body_with_model(plan, upstream_model)
                .ok_or_else(|| "Devin requires an OpenAI-shaped request".to_string())?;
            let token = selected_token.to_string();
            let chat_model_uid = upstream_model
                .strip_prefix("devin/")
                .unwrap_or(upstream_model)
                .to_string();
            let supports_vision = pool.devin_model_supports_vision(member.id(), &chat_model_uid);
            let params = compat::devin::DevinRequestParams {
                token: token.clone(),
                chat_model_uid,
                supports_vision,
                trajectory_id: uuid::Uuid::new_v4().to_string(),
                cascade_id: uuid::Uuid::new_v4().to_string(),
                execution_id: uuid::Uuid::new_v4().to_string(),
                fingerprint: "0123456789abcdef0123456789abcdef".to_string(),
            };
            let mut id_counter = 0u64;
            let mut new_id = || {
                id_counter += 1;
                format!("{}-{}", uuid::Uuid::new_v4(), id_counter)
            };
            let wire = compat::devin::build_chat_request(&openai_body, &params, &mut new_id)
                .map_err(|e| format!("failed to build Devin request: {e}"))?;
            let framed = compat::devin::frame_data(&wire);
            let url = crate::url::build_provider_url(
                member.kind(),
                upstream,
                "/exa.api_server_pb.ApiServerService/GetChatMessage",
            );
            return Ok(UpstreamTarget {
                url,
                body: Bytes::from(framed),
                protocol: compat::Protocol::Devin,
                headers: Some(vec![
                    (
                        "authorization".to_string(),
                        compat::devin::authorization_header(&token),
                    ),
                    (
                        "content-type".to_string(),
                        compat::devin::STREAM_CONTENT_TYPE.to_string(),
                    ),
                    ("connect-protocol-version".to_string(), "1".to_string()),
                ]),
                replay: None,
            });
        }
        if member.kind() == crate::account::ProviderKind::Vertex {
            let openai = openai_body_with_model(plan, upstream_model)
                .ok_or_else(|| "Vertex requires an OpenAI-shaped request".to_string())?;
            let model = upstream_model;
            let project = member
                .project_id()
                .ok_or_else(|| "Vertex account missing project_id".to_string())?;
            let location = member
                .vertex_location()
                .unwrap_or_else(|| "us-central1".to_string());
            let action = if plan.client_stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            let path = format!(
                "/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:{action}"
            );
            // Vertex publishes per-location hosts; the global host rejects a
            // regional resource path.
            let url = match upstream {
                Some(base) => crate::url::join_provider_path(base, &path),
                None => format!("{}{path}", crate::url::vertex_base_url(&location)),
            };
            return Ok(UpstreamTarget {
                url,
                body: Bytes::from({
                    let mut gemini = compat::gemini::openai_to_gemini(&openai)?;
                    apply_vertex_thinking(plan, model, &mut gemini)?;
                    gemini.to_string()
                }),
                protocol: compat::Protocol::Antigravity,
                headers: None,
                replay: None,
            });
        }
        if member.kind() == crate::account::ProviderKind::Generic {
            let upstream_model = strip_context_window_marker(upstream_model);
            let adapter = member
                .generic_adapter()
                .unwrap_or_else(|| "openai-chat".to_string());
            if adapter == "meta" {
                let body = if matches!(plan.mode, RelayMode::Responses | RelayMode::Native) {
                    plan.original_body.to_vec()
                } else {
                    let openai = openai_body_with_model(plan, upstream_model)
                        .ok_or_else(|| "Meta requires an OpenAI-shaped request".to_string())?;
                    serde_json::to_vec(&openai).map_err(|error| error.to_string())?
                };
                let body = compat::meta::prepare_request(&body, upstream_model)
                    .map_err(|error| error.to_string())?;
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(member.kind(), upstream, "/responses"),
                    body: Bytes::from(body),
                    protocol: compat::Protocol::Codex,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "xai" {
                // Chat clients must stay on chat completions. plan.body for that
                // mode is a Codex translation, and api.x.ai rejects it on
                // /v1/responses. The response is relayed verbatim, so the
                // upstream wire has to match the client wire.
                let chat = matches!(
                    plan.mode,
                    RelayMode::OpenAiCompat | RelayMode::LegacyCompletions
                );
                let mut body = if chat {
                    let mut value =
                        serde_json::from_slice::<serde_json::Value>(&plan.original_body)
                            .map_err(|error| format!("invalid xAI request body: {error}"))?;
                    if let Some(object) = value.as_object_mut() {
                        object.insert(
                            "model".to_string(),
                            serde_json::Value::String(upstream_model.to_string()),
                        );
                        normalize_developer_role(&mut value);
                    }
                    value
                } else {
                    serde_json::from_slice::<serde_json::Value>(&plan.body)
                        .map_err(|error| format!("invalid xAI request body: {error}"))?
                };
                compat::xai::normalize_request(&mut body);
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(
                        member.kind(),
                        upstream,
                        if chat {
                            "/v1/chat/completions"
                        } else {
                            "/v1/responses"
                        },
                    ),
                    body: Bytes::from(body.to_string()),
                    protocol: compat::Protocol::Codex,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "kimi" {
                let format = match plan.mode {
                    RelayMode::Anthropic => compat::kimi::Format::Claude,
                    RelayMode::Responses | RelayMode::Native => compat::kimi::Format::Responses,
                    _ => compat::kimi::Format::OpenAi,
                };
                // Kimi speaks the client's own wire (Claude Messages or
                // Responses), so it gets the untranslated client body; only
                // chat clients go through the OpenAI-shaped body.
                let body = match format {
                    compat::kimi::Format::OpenAi => openai_body_with_model(plan, upstream_model)
                        .ok_or_else(|| "Kimi requires an OpenAI-shaped request".to_string())?,
                    _ => serde_json::from_slice::<serde_json::Value>(&plan.original_body)
                        .map_err(|error| format!("invalid Kimi request body: {error}"))?,
                };
                let body = compat::kimi::prepare_request(format, &body, upstream_model)?;
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(
                        member.kind(),
                        upstream,
                        &format!("/v1/{}", format.path()),
                    ),
                    body: Bytes::from(body.to_string()),
                    protocol: match format {
                        compat::kimi::Format::Claude => compat::Protocol::Anthropic,
                        _ => compat::Protocol::Codex,
                    },
                    headers: None,
                    replay: None,
                });
            }
            if plan.openai_body.is_none() {
                return Err("generic adapter requires OpenAI-compatible input".to_string());
            }
            let openai_body = || {
                openai_body_with_model(plan, upstream_model)
                    .ok_or_else(|| "generic adapter requires OpenAI-compatible input".to_string())
            };
            if adapter == "command-code" {
                let openai_body = openai_body()?;
                let session_id = session_affinity
                    .map(str::to_string)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                return Ok(UpstreamTarget {
                    url: crate::url::join_provider_path(
                        upstream.unwrap_or("https://api.commandcode.ai"),
                        "/alpha/generate",
                    ),
                    body: Bytes::from(
                        compat::command_code::openai_to_command_code(&openai_body)?.to_string(),
                    ),
                    protocol: compat::Protocol::CommandCode,
                    headers: Some(
                        compat::command_code::command_code_headers(selected_token, &session_id)
                            .into_iter()
                            .map(|(name, value)| (name.to_string(), value))
                            .collect(),
                    ),
                    replay: None,
                });
            }
            if adapter == "google" {
                let openai_body = openai_body()?;
                let model = openai_body
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "Google request missing model".to_string())?;
                let action = if plan.client_stream {
                    "streamGenerateContent?alt=sse"
                } else {
                    "generateContent"
                };
                let path = format!("/v1beta/models/{model}:{action}");
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(member.kind(), upstream, &path),
                    body: Bytes::from(compat::gemini::openai_to_gemini(&openai_body)?.to_string()),
                    protocol: compat::Protocol::Antigravity,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "google-ai-ultra" {
                let openai_body = openai_body()?;
                let model = openai_body
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "Google AI Ultra request missing model".to_string())?;
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(
                        member.kind(),
                        member.generic_base_url().as_deref(),
                        mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_INTERACTIONS_PATH,
                    ),
                    body: Bytes::from(
                        compat::google_ai_ultra::openai_to_interactions(&openai_body, model)?
                            .to_string(),
                    ),
                    protocol: compat::Protocol::Interactions,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "anthropic" {
                let openai_body = openai_body()?;
                // A plain Anthropic key bills an uncached prefix in full, and a
                // translated OpenAI request carries no breakpoint of its own:
                // without one every turn re-pays the whole conversation.
                let mut anthropic_val = compat::claude::openai_to_anthropic(&openai_body)?;
                compat::claude::apply_prompt_cache_breakpoints(&mut anthropic_val);
                compat::claude::drop_mismatched_thinking_blocks(&mut anthropic_val);
                return Ok(UpstreamTarget {
                    url: crate::url::build_provider_url(member.kind(), upstream, "/v1/messages"),
                    body: Bytes::from(
                        serde_json::to_vec(&anthropic_val).map_err(|error| error.to_string())?,
                    ),
                    protocol: compat::Protocol::Anthropic,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "mimo-free" {
                let endpoint = upstream.unwrap_or("").to_string();
                if !mahoquot_providers::is_mimo_endpoint(&endpoint) {
                    return Err(
                        "the mimo-free adapter only serves the canonical MiMo Free endpoint; use openai-chat for a custom one"
                            .to_string(),
                    );
                }
                let mut body = openai_body()?;
                compat::mimo::inject_system_marker(&mut body);
                return Ok(UpstreamTarget {
                    url: endpoint,
                    body: Bytes::from(body.to_string()),
                    protocol: compat::Protocol::Codex,
                    headers: None,
                    replay: None,
                });
            }
            if adapter == "openai-responses" || adapter == "azure-openai" {
                let url = crate::url::build_provider_url(member.kind(), upstream, "/v1/responses");
                // The catalog ships Azure's host as a {resource} template, so a
                // request against an unedited base URL must fail loudly here
                // rather than reach a nonexistent host.
                if url.contains('{') || url.contains('}') {
                    return Err(format!(
                        "{adapter} base URL still contains a placeholder: set your real resource URL"
                    ));
                }
                return Ok(UpstreamTarget {
                    url,
                    body: plan.body.clone(),
                    protocol: compat::Protocol::Codex,
                    headers: None,
                    replay: None,
                });
            }
            // A Responses request is not a chat request: forwarding the
            // client document verbatim would put `input` on a wire that only
            // reads `messages`. The translated body is the chat-shaped one.
            let chat_body = match plan.mode {
                RelayMode::Responses => plan
                    .openai_body
                    .clone()
                    .map(|mut body| {
                        normalize_developer_role(&mut body);
                        body["model"] = serde_json::Value::String(upstream_model.to_string());
                        Bytes::from(body.to_string())
                    })
                    .unwrap_or_else(|| body_with_model(&plan.original_body, upstream_model)),
                _ => body_with_model(&plan.original_body, upstream_model),
            };
            return Ok(UpstreamTarget {
                url: crate::url::build_provider_url(
                    member.kind(),
                    upstream,
                    "/v1/chat/completions",
                ),
                body: chat_body,
                // A chat upstream answers with choices[].delta, which the
                // Responses decoder does not understand.
                protocol: compat::Protocol::Chat,
                headers: None,
                replay: None,
            });
        }
        if member.kind() == crate::account::ProviderKind::Cursor {
            let openai = openai_body_with_model(plan, upstream_model)
                .ok_or_else(|| "Cursor requires an OpenAI-shaped request".to_string())?;
            return Ok(UpstreamTarget {
                url: crate::url::build_provider_url(
                    member.kind(),
                    upstream,
                    "/agent.v1.AgentService/Run",
                ),
                body: Bytes::from(compat::cursor::openai_to_cursor_connect(&openai)?),
                protocol: compat::Protocol::Cursor,
                headers: None,
                replay: None,
            });
        }
        if member.kind() == crate::account::ProviderKind::Kiro {
            let openai = openai_body_with_model(plan, upstream_model)
                .ok_or_else(|| "Kiro requires an OpenAI-shaped request".to_string())?;
            let region = member
                .kiro_region()
                .unwrap_or_else(|| mahoquot_providers::KIRO_DEFAULT_REGION.to_string());
            let profile_arn = member.kiro_profile_arn();
            if member.kiro_responses_flag_fallback() {
                return Ok(UpstreamTarget {
                    url: mahoquot_providers::kiro_responses_url(upstream, &region),
                    body: Bytes::from(
                        serde_json::to_vec(
                            &compat::kiro::openai_to_kiro_responses_with_profile_and_session(
                                &openai,
                                profile_arn.as_deref(),
                                session_affinity,
                            )?,
                        )
                        .map_err(|e| e.to_string())?,
                    ),
                    protocol: compat::Protocol::KiroResponses,
                    headers: Some(member.build_kiro_responses_headers(1)),
                    replay: None,
                });
            }
            return Ok(UpstreamTarget {
                url: mahoquot_providers::kiro_generate_url(upstream, &region),
                body: Bytes::from(
                    serde_json::to_vec(&compat::kiro::openai_to_kiro_with_profile_and_session(
                        &openai,
                        profile_arn.as_deref(),
                        session_affinity,
                    )?)
                    .map_err(|e| e.to_string())?,
                ),
                protocol: compat::Protocol::Kiro,
                headers: None,
                replay: None,
            });
        }
        if member.kind() == crate::account::ProviderKind::Claude {
            let mut anthropic_val: serde_json::Value = if plan.mode == RelayMode::Anthropic {
                let (mut value, requested) =
                    parse_body_with_model(&plan.original_body, upstream_model);
                // A thinking suffix on the client's model (claude-x(2048)) is
                // resolved exactly as on the translated paths (Task 5).
                compat::claude::apply_native_thinking_suffix(
                    &requested,
                    upstream_model,
                    &mut value,
                )?;
                value
            } else {
                let openai =
                    openai_body_with_model_keep_suffix(plan, upstream_model).ok_or_else(|| {
                        "Anthropic provider requires an OpenAI-shaped request".to_string()
                    })?;
                compat::claude::openai_to_anthropic(&openai)?
            };
            if refusal_nudge {
                compat::claude::append_refusal_nudge(&mut anthropic_val);
            }

            if member.kind() == crate::account::ProviderKind::Claude
                && !member.is_nekos_relay()
                && member.relay_api_key().is_some()
            {
                // An official Anthropic API key bills an uncached prefix in
                // full like a subscription does; only shared relays (nekos,
                // ccapi) cache on their own terms and are left as sent.
                compat::claude::apply_prompt_cache_breakpoints(&mut anthropic_val);
                compat::claude::drop_mismatched_thinking_blocks(&mut anthropic_val);
            }

            if member.kind() == crate::account::ProviderKind::Claude
                && !member.is_nekos_relay()
                && member.relay_api_key().is_none()
            {
                if !state.settings.current().disable_claude_cloak_mode {
                    compat::claude::ensure_claude_code_system_instruction(&mut anthropic_val);
                    compat::claude::apply_prompt_cache_breakpoints(&mut anthropic_val);
                }
                if let Some(metadata) = anthropic_val
                    .get_mut("metadata")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    metadata.remove("user_id");
                }
                if let Some(session) = session_affinity {
                    if let Some(found) = state.claude_prefix_watch.observe(session, &anthropic_val)
                    {
                        tracing::info!(
                            target: "claude_prefix",
                            session = %session_digest(session),
                            account = %member.id(),
                            model = upstream_model,
                            index = found.index,
                            section = found.section,
                            previous_blocks = found.previous_len,
                            current_blocks = found.current_len,
                            previous_kind = %found.previous_kind,
                            current_kind = %found.current_kind,
                            "claude prompt prefix changed between turns"
                        );
                    }
                }
            }

            // Anthropic answers a fifth cache_control breakpoint with HTTP 400.
            // Every Anthropic-shaped body built in THIS branch (subscription,
            // relay) leaves here, so the cap runs last: after the
            // path-specific placement above may have added its own markers. The
            // Generic anthropic adapter returns earlier and is capped by the
            // translator itself.
            compat::claude::enforce_cache_control_limit(
                &mut anthropic_val,
                compat::claude::MAX_CACHE_BREAKPOINTS,
            );
            let body = Bytes::from(serde_json::to_vec(&anthropic_val).map_err(|e| e.to_string())?);
            return Ok(UpstreamTarget {
                url: crate::url::build_provider_url(member.kind(), upstream, "/v1/messages"),
                body,
                protocol: compat::Protocol::Anthropic,
                headers: None,
                replay: None,
            });
        }
        let codex_body = if plan.model.as_deref() == Some(upstream_model)
            && (matches!(
                plan.mode,
                RelayMode::OpenAiCompat | RelayMode::LegacyCompletions | RelayMode::Anthropic
            ) || (plan.mode == RelayMode::Native
                && extract_raw_model_field(&plan.body).as_deref() == Some(upstream_model)
                && !contains_subslice(&plan.body, b"\"messages\"")))
        {
            plan.body.clone()
        } else {
            body_with_model(&plan.body, upstream_model)
        };
        return Ok(UpstreamTarget {
            url: crate::url::build_provider_url(member.kind(), upstream, &plan.upstream_path),
            body: codex_body,
            protocol: compat::Protocol::Codex,
            headers: None,
            replay: None,
        });
    }

    let openai_body = openai_body_with_model(plan, upstream_model)
        .ok_or_else(|| "antigravity requires an openai-shaped request".to_string())?;
    let project = member
        .project_id()
        .ok_or_else(|| "antigravity account missing project_id".to_string())?;
    let session_identity = session_affinity
        .map(str::to_string)
        .or_else(|| body_session_anchor(&openai_body));
    let replay = session_identity
        .filter(|_| member.kind() == crate::account::ProviderKind::Antigravity)
        .map(|identity| {
            state
                .signature_ledger
                .scope(upstream_model, &session_digest(&identity))
        });
    let translated = match &replay {
        Some(replay) => compat::openai_to_antigravity_with_replay(&openai_body, &project, replay)?,
        None => compat::openai_to_antigravity(&openai_body, &project)?,
    };
    // The enum and vendor flags describe the upstream model, so they are
    // looked up by the catalog key rather than derived from the name.
    let translated = crate::v1beta::apply_catalog_labels(
        translated,
        member,
        upstream_model,
        compat::gemini::openai_request_uses_claude(&openai_body),
    );

    Ok(UpstreamTarget {
        url: crate::url::build_antigravity_url(upstream),
        body: Bytes::from(translated.to_string()),
        protocol: compat::Protocol::Antigravity,
        headers: None,
        replay,
    })
}

#[derive(Debug)]
enum UpstreamSendError {
    Reqwest(reqwest::Error),
    DevinClient(crate::proxy_policy::DevinClientBuildError),
    ProxyClient(crate::proxy_policy::ProxyClientBuildError),
    CursorReply(String),
}

impl std::fmt::Display for UpstreamSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reqwest(e) => write!(f, "{e}"),
            Self::DevinClient(e) => write!(f, "{e}"),
            Self::ProxyClient(e) => write!(f, "{e}"),
            Self::CursorReply(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for UpstreamSendError {}

impl From<reqwest::Error> for UpstreamSendError {
    fn from(e: reqwest::Error) -> Self {
        Self::Reqwest(e)
    }
}

impl From<crate::proxy_policy::DevinClientBuildError> for UpstreamSendError {
    fn from(e: crate::proxy_policy::DevinClientBuildError) -> Self {
        Self::DevinClient(e)
    }
}

impl From<crate::proxy_policy::ProxyClientBuildError> for UpstreamSendError {
    fn from(e: crate::proxy_policy::ProxyClientBuildError) -> Self {
        Self::ProxyClient(e)
    }
}

impl UpstreamSendError {
    fn is_ambiguous(&self) -> bool {
        match self {
            Self::Reqwest(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            Self::DevinClient(_) => false,
            Self::ProxyClient(_) => false,
            Self::CursorReply(_) => false,
        }
    }

    /// True when no HTTP exchange happened because the connection itself could
    /// not be established (DNS failure, refused port, TLS handshake refused).
    fn is_connect(&self) -> bool {
        match self {
            Self::Reqwest(e) => e.is_connect(),
            Self::DevinClient(_) => false,
            Self::ProxyClient(_) => false,
            Self::CursorReply(_) => false,
        }
    }
}

fn uncloaked_claude_headers(
    member_headers: Vec<(String, String)>,
    client_headers: &HeaderMap,
) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = member_headers
        .into_iter()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "authorization" | "anthropic-version" | "content-type"
            )
        })
        .collect();
    kept.push(("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()));
    for (name, value) in client_headers {
        let name = name.as_str();
        if !(name == "user-agent" || name == "x-app" || name.starts_with("x-stainless-")) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            kept.push((name.to_string(), value.to_string()));
        }
    }
    kept
}

#[allow(clippy::too_many_arguments)]
async fn send_upstream(
    state: &AppState,
    target_url: &str,
    member: &AccountMember,
    headers: &HeaderMap,
    body_bytes: &Bytes,
    protocol: compat::Protocol,
    accept: Option<&str>,
    custom_headers: Option<&[(String, String)]>,
) -> Result<UpstreamExchange, UpstreamSendError> {
    let client = if member.kind() == crate::account::ProviderKind::Devin {
        state.try_devin_client_for_member(member)?
    } else {
        state.try_client_for_member(member)?
    };
    let mut req_builder = client.post(target_url);
    if protocol == compat::Protocol::Devin {
        req_builder = req_builder.version(reqwest::Version::HTTP_11);
    }
    let mut member_headers = if let Some(custom) = custom_headers {
        custom.to_vec()
    } else {
        member.build_upstream_headers()
    };

    // W4: with cloaking off a Claude OAuth request carries no gateway-chosen
    // identity: only auth, version, the OAuth beta, and whatever identity the
    // client itself sent.
    if custom_headers.is_none()
        && member.kind() == crate::account::ProviderKind::Claude
        && !member.is_nekos_relay()
        && member.relay_api_key().is_none()
        && state.settings.current().disable_claude_cloak_mode
    {
        member_headers = uncloaked_claude_headers(member_headers, headers);
    }

    let claude_direct = protocol == compat::Protocol::Anthropic
        && custom_headers.is_some()
        && is_direct_claude_oauth(member, state);
    // If client provided anthropic-beta headers, merge them with member headers
    // so client-requested beta features (e.g. prompt-caching, output-128k) are preserved.
    if let Some(client_beta) = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .filter(|_| !claude_direct)
    {
        if let Some((_, val)) = member_headers
            .iter_mut()
            .find(|(k, _)| k == "anthropic-beta")
        {
            let mut betas: Vec<String> = val.split(',').map(|s| s.trim().to_string()).collect();
            for part in client_beta.split(',') {
                let p = part.trim();
                if !p.is_empty() && !betas.iter().any(|b| b == p) {
                    betas.push(p.to_string());
                }
            }
            *val = betas.join(",");
        } else if member.kind() == crate::account::ProviderKind::Claude {
            member_headers.push(("anthropic-beta".to_string(), client_beta.to_string()));
        }
    }

    // The translated body may itself require a beta: a per-message
    // `output_config.effort` (the cache-preserving effort switch) is rejected
    // outright by Anthropic unless this header rides along, and the client
    // never sent it because the gateway synthesized the message.
    if protocol == compat::Protocol::Anthropic
        && !claude_direct
        && compat::claude::uses_mid_conversation_effort_bytes(body_bytes)
    {
        merge_beta_header(
            &mut member_headers,
            compat::claude::MID_CONVERSATION_EFFORT_BETA,
        );
    }
    if protocol == compat::Protocol::Anthropic
        && !claude_direct
        && compat::claude::uses_thinking_block_binding_bytes(body_bytes)
    {
        merge_beta_header(&mut member_headers, compat::claude::THINKING_BINDING_BETA);
    }

    // ChatGPT-backend prompt-cache affinity rides the session_id HEADER (codex
    // clients always send their session uuid; devlog 090 follow-up: body-level
    // prompt_cache_key alone still yielded cached_tokens:0). Synthesize a stable
    // per-session uuid from the same cache key for Codex-bound upstream requests.
    if member.kind() == crate::account::ProviderKind::Codex {
        if let Some(cache_key) = codex_session_cache_key(headers, body_bytes) {
            let session_uuid = uuid_from_hex(&cache_key);
            if !member_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("session_id"))
            {
                member_headers.push(("session_id".to_string(), session_uuid.clone()));
            }
            if !member_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("session-id"))
            {
                member_headers.push(("session-id".to_string(), session_uuid));
            }
        }
    }

    if protocol != compat::Protocol::CommandCode {
        strip_ingress_headers(&mut member_headers, headers);
    }
    let member_sets_content_type = member_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    let member_sets_accept = member_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept"));
    for (name, val) in member_headers {
        req_builder = req_builder.header(name, val);
    }
    if protocol == compat::Protocol::Devin {
        req_builder = req_builder.header(
            header::ACCEPT,
            accept.unwrap_or(compat::devin::STREAM_CONTENT_TYPE),
        );
    } else {
        if let Some(accept) = accept.filter(|_| !claude_direct && !member_sets_accept) {
            req_builder = req_builder.header(header::ACCEPT, accept);
        }
        // reqwest appends. x.ai's edge answers 415 when content-type is
        // repeated, so a member header that already carries it must win alone.
        if let Some(ct) = content_type_to_append(
            member_sets_content_type,
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            protocol,
        ) {
            req_builder = req_builder.header(header::CONTENT_TYPE, ct);
        }
    }
    let req_start = std::time::Instant::now();
    let (resp, cursor_reply) = if protocol == compat::Protocol::Cursor {
        let (tx, rx) =
            tokio::sync::mpsc::channel::<Bytes>(compat::cursor::CURSOR_REPLY_QUEUE_CAPACITY);
        // The initial request body is mandatory: a full (or closed) queue here
        // would mean the connection is already unusable, so surface it instead
        // of silently dropping the body.
        tx.try_send(body_bytes.clone()).map_err(|_| {
            UpstreamSendError::CursorReply(
                "cursor reply queue full before the request body".to_string(),
            )
        })?;
        let heartbeat_tx = tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
            interval.tick().await;
            loop {
                if heartbeat_tx.is_closed() {
                    break;
                }
                interval.tick().await;
                if heartbeat_tx.is_closed() {
                    break;
                }
                // Heartbeats stay droppable: a full queue means the upstream is
                // not reading, so stop emitting rather than grow the channel.
                if heartbeat_tx
                    .try_send(Bytes::from(compat::cursor::client_heartbeat_frame()))
                    .is_err()
                {
                    break;
                }
            }
        });
        let stream = futures::stream::unfold(
            rx,
            |mut rx: tokio::sync::mpsc::Receiver<Bytes>| async move {
                rx.recv()
                    .await
                    .map(|chunk| (Ok::<Bytes, std::io::Error>(chunk), rx))
            },
        );
        (
            req_builder
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await?,
            Some(tx),
        )
    } else {
        let request = req_builder.body(body_bytes.clone());
        let replay = if member.kind() == crate::account::ProviderKind::Generic
            && matches!(member.provider_name().as_str(), "b-ai" | "b.ai")
        {
            request.try_clone()
        } else {
            None
        };
        let mut response = request.send().await?;
        if let Some(replay) = replay {
            if response.status() == StatusCode::BAD_REQUEST {
                let status = response.status();
                let response_headers = response.headers().clone();
                let bytes = match bounded_response_bytes(response).await {
                    Ok(bytes) => bytes,
                    Err(message) => {
                        return Ok(UpstreamExchange {
                            response: buffered_failure_response(&message),
                            cursor_reply: None,
                        })
                    }
                };
                let retryable = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .is_some_and(|value| {
                        value["error"]["code"] == "400001"
                            && value["error"]["type"] == "gateway_error"
                            && value["error"]["message"] == "The request is invalid: read body failed. Please check the request body, required fields, and request format."
                    });
                response = if retryable {
                    replay.send().await?
                } else {
                    rebuild_plan_response(status, &response_headers, &bytes)
                };
            }
        }
        (response, None)
    };
    let elapsed_ms = req_start.elapsed().as_secs_f64() * 1000.0;
    state.monitor.record_ttft(member.id(), elapsed_ms);
    Ok(UpstreamExchange {
        response: resp,
        cursor_reply,
    })
}

/// Rebuild a reqwest response after its body was consumed. Hop-by-hop and
/// length headers are dropped: the new body (or reqwest itself) decides them.
fn rebuild_plan_response(
    status: reqwest::StatusCode,
    headers: &http::HeaderMap,
    body: &[u8],
) -> reqwest::Response {
    let mut builder = http::Response::builder().status(status);
    for (name, value) in headers.iter() {
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "content-encoding"
        ) {
            continue;
        }
        builder = builder.header(name, value);
    }
    reqwest::Response::from(
        builder
            .body(bytes::Bytes::copy_from_slice(body))
            .expect("rebuilt plan response is always a valid http response"),
    )
}

fn rebuild_response(failure: FinalFailure) -> reqwest::Response {
    let mut builder = http::Response::builder().status(failure.status);
    if let Some(content_type) = failure.content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    builder
        .body(failure.body)
        .map(reqwest::Response::from)
        .unwrap_or_else(|_| reqwest::Response::from(http::Response::new(Bytes::new())))
}

async fn extract_failure(resp: reqwest::Response, status_code: u16) -> FinalFailure {
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let body = match bounded_response_bytes(resp).await {
        Ok(body) => body,
        Err(message) => {
            return FinalFailure {
                status: StatusCode::BAD_GATEWAY,
                content_type: Some("application/json".to_string()),
                body: Bytes::from(serde_json::json!({"error":{"message":message}}).to_string()),
            }
        }
    };
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    FinalFailure {
        status,
        content_type,
        body,
    }
}

/// Upper bound on an upstream-supplied cooldown, so a hostile or broken
/// `Retry-After` cannot bench an account effectively forever.
const MAX_COOLDOWN_SECS: i64 = 86_400;

/// Cooldown for a Cline 402 `insufficient_credits`, in seconds.
///
/// A 402 reports a credit balance, not a timer: the body carries no reset and
/// the balance does not refill on any schedule. Bench until a daily reset and
/// two things break at once — a topped-up account stays blocked for the rest
/// of the day, and [`exhaustion_failure_response`] advertises a reset instant
/// that never arrives. A short backoff keeps the pool from being hammered on a
/// balance that cannot recover by waiting, while letting a manual top-up take
/// effect on the next attempt.
const CLINE_CREDIT_BACKOFF_SECS: i64 = 300;

/// Deadline a Cline 402 benches until: the upstream-reported reset when the
/// body carries one, otherwise the credit backoff.
pub(crate) fn cline_402_fallback(body: &[u8], requested_model: String) -> (String, i64) {
    parse_cline_cap_error(body).unwrap_or((requested_model, CLINE_CREDIT_BACKOFF_SECS))
}

/// Cooldown deadline for an upstream-supplied `Retry-After`, in unix ms.
///
/// The header is fully upstream-controlled, so the value is clamped in BOTH
/// directions: saturating arithmetic alone preserves sign, so a negative value
/// would put the deadline in the past and mean no cooldown at all.
fn cooldown_deadline_ms(now_ms: i64, retry_after_secs: i64) -> i64 {
    let bounded = retry_after_secs.clamp(0, MAX_COOLDOWN_SECS);
    now_ms.saturating_add(bounded.saturating_mul(1000))
}

/// Minimum spacing between exhaustion probes for one canonical model. A
/// probe forwards the live client request to benched accounts; without
/// spacing, a busy client would turn every refusal into an upstream attempt.
const QUOTA_PROBE_INTERVAL_SECS: i64 = 60;

/// True at most once per [`QUOTA_PROBE_INTERVAL_SECS`] per canonical model.
/// Records the probe time on true, so consecutive refusals stay cheap while
/// still letting one live request re-validate a bench whose recorded reset
/// outlived the upstream's own cooldown.
fn quota_probe_allowed(state: &AppState, canonical_model: Option<&str>) -> bool {
    let now = now_unix_secs();
    let key = canonical_model.unwrap_or_default().to_string();
    let mut probes = state.quota_probes.lock().unwrap_or_else(|p| p.into_inner());
    let last = probes.get(&key).copied().unwrap_or(i64::MIN);
    if now.saturating_sub(last) >= QUOTA_PROBE_INTERVAL_SECS {
        probes.insert(key, now);
        true
    } else {
        false
    }
}

/// The `tools` array of a Kiro wire body, serialized on its own.
///
/// `target_body_prefix` keeps only the first 4000 chars, and `conversationState`
/// occupies the front of a Kiro body, so tool schemas are exactly what gets cut
/// off - and a tool schema is the usual cause of a 400. Returns `None` when the
/// body has no tools, letting the caller skip the field.
fn kiro_tools_snippet(target_body: &[u8], limit: usize) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(target_body).ok()?;
    let tools = parsed.get("tools")?;
    if tools.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    Some(
        tools
            .to_string()
            .chars()
            .take(limit)
            .collect::<String>()
            .replace('\n', "\\n")
            .replace('\r', "\\r"),
    )
}

/// Parses a Retry-After header value in either RFC 9110 form: an integer
/// number of seconds, or an HTTP-date. The date form is honoured because an
/// upstream that sends it expects the account to return at that instant;
/// falling back to the fixed default would release it early (or bench it past
/// the stated window). Obsolete RFC 850 / asctime forms are accepted too,
/// since HTTP-date explicitly allows them.
fn parse_retry_after(value: &str, now_ms: i64) -> Option<i64> {
    if let Ok(secs) = value.parse::<i64>() {
        return Some(secs.max(0));
    }
    let deadline_ms = chrono::DateTime::parse_from_rfc2822(value)
        .map(|at| at.timestamp_millis())
        .or_else(|_| {
            // RFC 850 form. chrono's %y maps two-digit years into the
            // nearest century, which is enough for a cooldown deadline: the
            // MAX_COOLDOWN_SECS clamp bounds any century misread.
            chrono::NaiveDateTime::parse_from_str(value, "%A, %d-%b-%y %H:%M:%S GMT")
                .map(|at| at.and_utc().timestamp_millis())
        })
        .or_else(|_| {
            // asctime carries no zone; HTTP-date defines it as GMT.
            chrono::NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
                .map(|at| at.and_utc().timestamp_millis())
        })
        .ok()?;
    // Round up so a sub-second remainder does not shorten the stated delay.
    let delay_ms = deadline_ms.saturating_sub(now_ms);
    Some(delay_ms.max(0).saturating_add(999) / 1000)
}

pub fn cooldown_deadline_from_headers(headers: &reqwest::header::HeaderMap, now_ms: i64) -> i64 {
    let now_unix = now_ms / 1000;
    // Prefer an explicit Retry-After, then a reset timestamp the Codex quota
    // families report on the same responses (opencodex reset-derived cooldown
    // source), so the account returns exactly when its window frees instead of
    // sitting out a fixed 5-minute default.
    let retry_after_secs = headers
        .get("x-amzn-kiro-ratelimit-retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| (ms.ceil() as i64).saturating_add(999) / 1000)
        .or_else(|| {
            headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| parse_retry_after(v.trim(), now_ms))
        })
        .or_else(|| {
            headers
                .iter()
                .filter_map(|(name, value)| {
                    let lower = name.as_str().to_ascii_lowercase();
                    if !(lower.ends_with("-reset-at") || lower.ends_with("-reset-after-seconds")) {
                        return None;
                    }
                    let secs: i64 = value.to_str().ok()?.trim().parse().ok()?;
                    let delay = if lower.ends_with("-reset-after-seconds") {
                        secs
                    } else {
                        secs.saturating_sub(now_unix)
                    };
                    (delay > 0).then_some(delay)
                })
                .min()
        })
        .unwrap_or(300);
    cooldown_deadline_ms(now_ms, retry_after_secs)
}

/// Parses a Cline `INFERENCE_CAP_ERROR` 429 response:
/// `{"error":{"code":"INFERENCE_CAP_ERROR","message":"Error 429: Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 8h 48m"}}`
/// Returns `Some((model_slug, reset_seconds))`.
pub(crate) fn parse_cline_cap_error(body: &[u8]) -> Option<(String, i64)> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = value.get("error")?.get("message")?.as_str()?;
    let prefix = "Daily free limit reached on model ";
    let pos = message.find(prefix)?;
    let remainder = &message[pos + prefix.len()..];
    let try_again_prefix = ". Try again in ";
    let try_pos = remainder.find(try_again_prefix)?;
    let model = remainder[..try_pos].trim().to_string();
    if model.is_empty() {
        return None;
    }
    let time_str = remainder[try_pos + try_again_prefix.len()..].trim();

    let mut hours = 0i64;
    let mut mins = 0i64;
    for part in time_str.split_whitespace() {
        if let Some(h) = part.strip_suffix('h') {
            if let Ok(val) = h.parse::<i64>() {
                hours = val.clamp(0, 8760);
            }
        } else if let Some(m) = part.strip_suffix('m') {
            if let Ok(val) = m.parse::<i64>() {
                mins = val.clamp(0, 525600);
            }
        }
    }
    let total_secs = hours
        .saturating_mul(3600)
        .saturating_add(mins.saturating_mul(60))
        .clamp(0, MAX_COOLDOWN_SECS);
    Some((model, if total_secs > 0 { total_secs } else { 300 }))
}

/// Resolve the absolute deadline for a cline cap 429.
///
/// [`parse_cline_cap_error`] clamps at [`MAX_COOLDOWN_SECS`], so a full-day
/// reading is a ceiling, not a measurement: upstream said "24h or more".
/// Re-deriving `now + 86400` from such a reading on every repeat 429 walks the
/// deadline forward forever and lands every account's reset on the moment its
/// latest probe fired — which is exactly how the whole pool ended up showing
/// one batched reset time. A deadline already in force outranks that guess:
/// only a reading strictly below the ceiling, or a window with nothing recorded
/// yet, re-anchors it.
pub(crate) fn resolve_cline_deadline(
    tracker: Option<&crate::cline_usage::ClineDailyTracker>,
    now_secs: i64,
    reported_secs: i64,
) -> i64 {
    let candidate = now_secs.saturating_add(reported_secs);
    if reported_secs < MAX_COOLDOWN_SECS {
        return candidate;
    }
    let known = tracker
        .map(|tracker| tracker.estimated_reset_unix())
        .unwrap_or(0);
    if known > now_secs {
        known
    } else {
        candidate
    }
}

/// A 429 whose body says the account ran out of usage budget rather than
/// misbehaving — cline's daily free limit (`INFERENCE_CAP_ERROR`), credit
/// exhaustion, or a kiro quota payment error. Exhaustion is an expected state the
/// cooldown deadline already surfaces, so it must not be recorded as an
/// account error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KiroPaymentClassification {
    QuotaExhausted(crate::account::BenchKind),
    SeatUnavailable,
    ConversationLimit,
    Unclassified,
}

fn kiro_feature_wire_key(name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(mahoquot_providers::KIRO_FEATURE_CONFIG_SALT.as_bytes());
    hasher.update(name.as_bytes());
    hex::encode(hasher.finalize())
}

async fn fetch_kiro_responses_flag(state: &AppState, member: &AccountMember, now_ms: i64) -> bool {
    let region = member
        .kiro_region()
        .unwrap_or_else(|| mahoquot_providers::KIRO_DEFAULT_REGION.to_string());
    let url =
        mahoquot_providers::kiro_feature_config_url(member.upstream_override.as_deref(), &region);
    let Ok(client) = state.try_client_for_member(member) else {
        member.record_kiro_responses_flag_failure(now_ms);
        return member.kiro_responses_flag_fallback();
    };
    let mut req = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(5))
        .bearer_auth(member.access_token())
        .header("accept", "application/json")
        .header("user-agent", mahoquot_providers::kiro_cli_user_agent());
    if let Some(arn) = member
        .kiro_profile_arn()
        .filter(|value| !value.trim().is_empty())
    {
        req = req.header("x-amzn-kiro-profile-arn", arn);
    }
    if let Some(token_type) = member.kiro_token_type() {
        req = req.header("tokentype", token_type);
    }
    let Ok(resp) = req.send().await else {
        member.record_kiro_responses_flag_failure(now_ms);
        return member.kiro_responses_flag_fallback();
    };
    if !resp.status().is_success() {
        member.record_kiro_responses_flag_failure(now_ms);
        return member.kiro_responses_flag_fallback();
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        member.record_kiro_responses_flag_failure(now_ms);
        return member.kiro_responses_flag_fallback();
    };
    let key = kiro_feature_wire_key("create_response_api");
    let use_responses = body
        .get("configuration")
        .and_then(|cfg| cfg.get(&key))
        .and_then(serde_json::Value::as_str)
        == Some("create_response");
    member.record_kiro_responses_flag(use_responses, now_ms);
    use_responses
}

struct KiroFlagFlight {
    notify: Arc<tokio::sync::Notify>,
    completed: std::sync::atomic::AtomicBool,
}

type KiroFlagFlightMap = std::collections::HashMap<(usize, usize), Arc<KiroFlagFlight>>;

fn kiro_flag_inflight() -> &'static std::sync::Mutex<KiroFlagFlightMap> {
    static INFLIGHT: std::sync::OnceLock<std::sync::Mutex<KiroFlagFlightMap>> =
        std::sync::OnceLock::new();
    INFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

struct KiroFlagFlightGuard {
    key: (usize, usize),
    flight: Arc<KiroFlagFlight>,
}

impl Drop for KiroFlagFlightGuard {
    fn drop(&mut self) {
        let mut map = kiro_flag_inflight()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
        {
            map.remove(&self.key);
        }
        drop(map);
        self.flight.notify.notify_waiters();
    }
}

async fn ensure_kiro_responses_flag(state: &AppState, member: &AccountMember) -> bool {
    let now_ms_fn = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    };
    loop {
        let now_ms = now_ms_fn();
        if let Some(cached) = member.kiro_responses_flag_cached(now_ms) {
            return cached;
        }
        let flight_key = (
            state as *const AppState as usize,
            member as *const AccountMember as usize,
        );
        let waiter = {
            let mut map = kiro_flag_inflight()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = map.get(&flight_key) {
                Err((
                    Arc::clone(existing),
                    existing.notify.clone().notified_owned(),
                ))
            } else {
                let flight = Arc::new(KiroFlagFlight {
                    notify: Arc::new(tokio::sync::Notify::new()),
                    completed: std::sync::atomic::AtomicBool::new(false),
                });
                map.insert(flight_key, Arc::clone(&flight));
                Ok(KiroFlagFlightGuard {
                    key: flight_key,
                    flight,
                })
            }
        };
        match waiter {
            Ok(guard) => {
                let result = fetch_kiro_responses_flag(state, member, now_ms).await;
                guard.flight.completed.store(true, Ordering::Release);
                drop(guard);
                return result;
            }
            Err((flight, notified)) => {
                notified.await;
                if flight.completed.load(Ordering::Acquire) {
                    return member
                        .kiro_responses_flag_cached(now_ms_fn())
                        .unwrap_or_else(|| member.kiro_responses_flag_fallback());
                }
            }
        }
    }
}

static LAST_KIRO_VERSION_GATE_RECHECK_SECS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

fn maybe_refresh_kiro_version_on_gate(body: &[u8]) {
    let Ok(text) = std::str::from_utf8(body) else {
        return;
    };
    if !text.contains("FEATURE_NOT_SUPPORTED") {
        return;
    }
    let now = now_unix_secs();
    let prev = LAST_KIRO_VERSION_GATE_RECHECK_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) < 600 {
        return;
    }
    if LAST_KIRO_VERSION_GATE_RECHECK_SECS
        .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        let _ = mahoquot_providers::refresh_kiro_cli_version(&client).await;
    });
}

fn extract_kiro_error_reason(body: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    let raw = parsed
        .pointer("/cause/reason")
        .or_else(|| parsed.get("reason"))
        .or_else(|| parsed.pointer("/error/code"))
        .and_then(serde_json::Value::as_str)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("kiro:")
        .or_else(|| trimmed.strip_prefix("KIRO:"))
        .unwrap_or(trimmed);
    Some(stripped.to_ascii_uppercase())
}

fn extract_kiro_error_type(body: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    let raw = parsed
        .pointer("/error/type")
        .or_else(|| parsed.get("__type"))
        .or_else(|| parsed.pointer("/cause/name"))
        .or_else(|| parsed.get("name"))
        .and_then(serde_json::Value::as_str)?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
}

const MAX_KIRO_MONTHLY_BENCH_SECS: i64 = 31 * 24 * 60 * 60;

fn kiro_quota_bench_deadline_ms(member: &AccountMember, now_ms: i64) -> i64 {
    let now_unix = now_ms / 1000;
    let reset_unix = member.usage_exhausted_reset_at_unix(now_unix).or_else(|| {
        member
            .usage_snapshot_at(now_unix)
            .groups
            .iter()
            .flat_map(|group| group.buckets.iter())
            .filter(|bucket| bucket.used_percent.is_none())
            .filter_map(|bucket| bucket.reset_at_unix)
            .filter(|reset| *reset > now_unix)
            .min()
    });
    if let Some(reset_unix) = reset_unix {
        let delta = reset_unix.saturating_sub(now_unix);
        if delta > 0 {
            let bounded = delta.min(MAX_KIRO_MONTHLY_BENCH_SECS);
            return now_ms.saturating_add(bounded.saturating_mul(1000));
        }
    }
    now_ms.saturating_add(CLINE_CREDIT_BACKOFF_SECS.saturating_mul(1000))
}

fn parse_kiro_stream_http_error(reason: &str) -> Option<(u16, String)> {
    let rest = reason.strip_prefix("kiro_http_error:")?;
    let (status_str, raw_json) = rest.split_once(':')?;
    let status = status_str.parse::<u16>().ok()?;
    Some((status, raw_json.to_string()))
}

pub fn classify_kiro_payment_error(body: &[u8]) -> KiroPaymentClassification {
    match extract_kiro_error_reason(body).as_deref() {
        Some("MONTHLY_REQUEST_COUNT") => KiroPaymentClassification::QuotaExhausted(
            crate::account::BenchKind::MonthlyQuotaExhausted,
        ),
        Some(
            "HOURLY_REQUEST_COUNT"
            | "DAILY_REQUEST_COUNT"
            | "WEEKLY_REQUEST_COUNT"
            | "USAGE_LIMIT_REACHED",
        ) => KiroPaymentClassification::QuotaExhausted(crate::account::BenchKind::QuotaExhausted),
        Some(
            "OVERAGE_REQUEST_LIMIT_EXCEEDED" | "CREDIT_BALANCE_EXHAUSTED" | "INSUFFICIENT_QUOTA",
        ) => KiroPaymentClassification::QuotaExhausted(crate::account::BenchKind::OutOfCredit),
        Some("SEAT_UNAVAILABLE") => KiroPaymentClassification::SeatUnavailable,
        Some("CONVERSATION_LIMIT_EXCEEDED") => KiroPaymentClassification::ConversationLimit,
        Some(_) => KiroPaymentClassification::Unclassified,
        None => {
            if extract_kiro_error_type(body).as_deref() == Some("insufficient_quota") {
                KiroPaymentClassification::QuotaExhausted(crate::account::BenchKind::OutOfCredit)
            } else {
                KiroPaymentClassification::Unclassified
            }
        }
    }
}

fn kiro_body_retry_after_secs(body: &[u8]) -> Option<i64> {
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    let ms = parsed
        .get("retryAfterMilliseconds")
        .or_else(|| parsed.pointer("/error/retryAfterMilliseconds"))
        .and_then(serde_json::Value::as_f64)?;
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    Some(((ms.ceil() as i64).saturating_add(999) / 1000).clamp(1, MAX_COOLDOWN_SECS))
}

fn failure_is_limit_exhaustion(body: &[u8]) -> bool {
    if parse_cline_cap_error(body).is_some() || failure_is_insufficient_credits(body) {
        return true;
    }
    matches!(
        classify_kiro_payment_error(body),
        KiroPaymentClassification::QuotaExhausted(_)
    )
}

/// A 400 whose body says the request itself was too large for the upstream
/// (kiro answers `CONTENT_LENGTH_EXCEEDS_THRESHOLD`).
///
/// This is a property of the payload, not of the account that happened to
/// serve it: every peer would reject the same bytes. It must therefore bypass
/// account-fault accounting, or the pool slowly attributes one oversized
/// conversation to whichever account drew it. The body is still forwarded so
/// the client sees the real reason instead of a bare status code.
fn failure_is_request_too_large(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    text.contains("CONTENT_LENGTH_EXCEEDS_THRESHOLD")
        || text.contains("Input content length exceeds threshold")
        || text.contains("context_length_exceeded")
}

/// Upstream rejections that mean the account cannot pay: the request itself
/// is valid, so failing over is the only thing that can serve the client.
///
/// Two shapes are known. Cline answers 402 `insufficient_credits` when a
/// free-tier account's overflow is billed against an empty paid Credits
/// balance. Anthropic answers 400 `invalid_request_error` whose message says the
/// credit balance is too low; that arrives on a working account with a valid
/// key, so without this the first 400 would be returned to the client while
/// every peer stayed idle. Both are confirmed by upstream and scoped to the
/// account, so the caller can bench it exactly like a confirmed cap.
fn failure_is_insufficient_credits(body: &[u8]) -> bool {
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    // Providers put these fields at either level: Cline at the root, Anthropic
    // under `error`. Both are read, because the Anthropic root `type` is
    // `"error"` and a first-match lookup on the root would never see the
    // nested `invalid_request_error`.
    let envelope = [Some(&parsed), parsed.get("error")];
    let code = envelope
        .iter()
        .flatten()
        .find_map(|node| node.get("code").and_then(serde_json::Value::as_str));
    if code == Some("insufficient_credits") {
        return true;
    }
    let is_invalid_request = envelope.iter().flatten().any(|node| {
        node.get("type").and_then(serde_json::Value::as_str) == Some("invalid_request_error")
    });
    if !is_invalid_request {
        return false;
    }
    let names_the_balance = envelope
        .iter()
        .flatten()
        .filter_map(|node| node.get("message"))
        .filter_map(serde_json::Value::as_str)
        .any(|message| {
            message
                .to_ascii_lowercase()
                .contains("credit balance is too low")
        });
    names_the_balance
}

/// The stable bucket id for any Cline model: its bare slug under the
/// `cline-free/` namespace. Both historical ids came out of this shape, so
/// buckets recorded before display selection existed keep their identity.
pub(crate) fn canonical_cline_quota_model(model: &str) -> String {
    format!("cline-free/{}", crate::cline_usage::cline_quota_slug(model))
}

/// Updates the member's `AccountUsage` with a QuotaGroup bucket representing the Cline model limit.
pub fn record_cline_quota_bucket(
    member: &AccountMember,
    model: &str,
    reset_seconds: i64,
    now_unix: i64,
    used_percent: f64,
) {
    let canonical_model = canonical_cline_quota_model(model);
    let reset_at_unix = now_unix + reset_seconds;
    let mut usage = member.usage_snapshot();
    let group_name = "Cline Free Limits".to_string();
    let bucket_label = format!("{canonical_model} (Daily limit)");

    let group = match usage
        .groups
        .iter_mut()
        .find(|g| g.display_name.as_deref() == Some(&group_name))
    {
        Some(g) => g,
        None => {
            usage.groups.push(crate::usage::QuotaGroup {
                display_name: Some(group_name.clone()),
                models: Some("Cline Free Models".to_string()),
                buckets: Vec::new(),
            });
            usage.groups.last_mut().unwrap()
        }
    };

    // Deduplicate any non-canonical buckets for this model lane
    group.buckets.retain(|b| {
        if let Some(id) = b.bucket_id.as_deref() {
            if id != canonical_model && canonical_cline_quota_model(id) == canonical_model {
                return false;
            }
        }
        true
    });

    if let Some(bucket) = group
        .buckets
        .iter_mut()
        .find(|b| b.bucket_id.as_deref() == Some(canonical_model.as_str()))
    {
        bucket.used_percent = Some(used_percent);
        bucket.reset_at_unix = Some(reset_at_unix);
        bucket.display_name = Some(bucket_label);
    } else {
        group.buckets.push(crate::usage::QuotaBucket {
            bucket_id: Some(canonical_model.to_string()),
            display_name: Some(bucket_label),
            window: Some("Daily".to_string()),
            used_percent: Some(used_percent),
            reset_at_unix: Some(reset_at_unix),
        });
    }

    usage.observed_at_unix = Some(now_unix);
    member.set_usage(usage);
}

/// Claude's documented model/overage-scoped rejection: the unified status is
/// `rejected` because of the overage (or a single-model) claim while both the
/// shared 5h and 7d windows still allow traffic. Any other combination is not
/// provably model-scoped and keeps the existing account-wide bench.
fn claude_model_scoped_rejection(headers: &reqwest::header::HeaderMap) -> bool {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase())
    };
    let window_allows =
        |name: &str| get(name).is_some_and(|v| v == "allowed" || v == "allowed_warning");
    get("anthropic-ratelimit-unified-status").as_deref() == Some("rejected")
        && matches!(
            get("anthropic-ratelimit-unified-representative-claim").as_deref(),
            Some("overage" | "model")
        )
        && window_allows("anthropic-ratelimit-unified-5h-status")
        && window_allows("anthropic-ratelimit-unified-7d-status")
}

async fn record_cooldown(
    resp: reqwest::Response,
    member: &AccountMember,
    status_code: u16,
    model: Option<&str>,
    state: &AppState,
) -> FinalFailure {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    // Retry-After is upstream-controlled: clamp so a hostile or broken value
    // cannot overflow into a past (or panicking) cooldown deadline. Read the
    // headers before the body extraction consumes the response.
    let has_explicit_retry_header = resp.headers().contains_key(reqwest::header::RETRY_AFTER)
        || resp
            .headers()
            .contains_key("x-amzn-kiro-ratelimit-retry-after");
    let header_until_unix_ms = cooldown_deadline_from_headers(resp.headers(), now_ms);
    // Claude reports a model/overage-scoped rejection with the shared 5h/7d
    // windows still allowed: only the requested model is benched, the account
    // stays routable for its other models (Task 21). Unknown scope keeps the
    // existing account-wide behaviour.
    let claude_model_scoped = member.kind() == crate::account::ProviderKind::Claude
        && claude_model_scoped_rejection(resp.headers());
    let failure = extract_failure(resp, status_code).await;
    record_unknown_model(state, member, model, None, failure.status, &failure.body);
    if claude_model_scoped {
        if let Some(model) = model {
            member.set_model_cooldown(model, header_until_unix_ms);
            member.record_fail();
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            state.monitor.clear_error(member.id());
            return failure;
        }
    }
    // Record why this account is benched. Without it the exhaustion response
    // can only see a deadline, and a transient rate limit becomes
    // indistinguishable from a plan cap that has to run out.
    let bench_kind = if failure_is_insufficient_credits(&failure.body) {
        crate::account::BenchKind::OutOfCredit
    } else if failure_is_limit_exhaustion(&failure.body) {
        crate::account::BenchKind::QuotaExhausted
    } else {
        crate::account::BenchKind::RateLimited
    };

    let (effective_model, until_unix_ms) = if member.provider_name() == "cline" {
        if let Some((cap_model, reset_secs)) = parse_cline_cap_error(&failure.body) {
            let now_secs = now_ms / 1000;
            // A clamped full-day reading carries no precision, so it must not
            // re-anchor a deadline we already know: that is the drift that
            // slid every reset forward on each repeat 429.
            let tracker = member.cline_trackers().for_model(&cap_model);
            let reset_at = resolve_cline_deadline(Some(tracker.as_ref()), now_secs, reset_secs);
            let deadline_ms = reset_at.saturating_mul(1000);
            record_cline_quota_bucket(member, &cap_model, reset_at - now_secs, now_secs, 100.0);
            // Upstream named the exact reset: reconcile the 24h tracker so the
            // estimate is exact and the budget counts as consumed.
            tracker.on_cap_429(reset_at);
            persist_cline_cap_event(state, member, &cap_model, now_ms, reset_at, false);
            (Some(cap_model), deadline_ms)
        } else {
            (model.map(ToString::to_string), header_until_unix_ms)
        }
    } else if member.kind() == crate::account::ProviderKind::Kiro && !has_explicit_retry_header {
        let until = kiro_body_retry_after_secs(&failure.body)
            .map(|secs| cooldown_deadline_ms(now_ms, secs))
            .unwrap_or(header_until_unix_ms);
        (model.map(ToString::to_string), until)
    } else {
        (model.map(ToString::to_string), header_until_unix_ms)
    };

    // A cline cap must bench under both names it can be routed by: routing
    // checks the requested model, the 429 body names what upstream billed.
    // Every other path benches exactly the model it was called with.
    if member.provider_name() == "cline"
        && effective_model
            .as_deref()
            .is_some_and(|cap| Some(cap) != model)
    {
        if let Some(cap_model) = effective_model.as_deref() {
            bench_cline_cap(member, cap_model, model, until_unix_ms);
        }
    } else {
        bench_exhausted_quota(
            member,
            effective_model.as_deref().or(model),
            until_unix_ms,
            bench_kind,
        );
    }
    member.record_fail();
    state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
    // Rate limiting — exhaustion or not — is an expected operating state: the
    // bench already surfaces as a cooldown in every UI surface, so a
    // persistent error banner here would only paint quota-exhausted accounts
    // with noise. A stale banner from an older failure must not linger either.
    state.monitor.clear_error(member.id());
    failure
}

/// Bench an account that just hit an upstream rate limit.
///
/// Providers that meter model families separately (Antigravity bills Gemini and
/// third-party Claude/GPT models against distinct `gemini-*` / `3p-*` buckets)
/// bench only the family that actually ran out, so a Gemini limit no longer
/// makes the account's untouched Claude and GPT allowance unroutable. Providers
/// with a single pool keep the account-wide cooldown.
///
/// `kind` records *why* alongside the deadline, so the exhaustion response can
/// describe the real cause instead of calling every bench a plan cap.
fn bench_exhausted_quota(
    member: &AccountMember,
    model: Option<&str>,
    until_unix_ms: i64,
    kind: crate::account::BenchKind,
) {
    if let Some(model) = model {
        if member.set_group_cooldown(model, until_unix_ms) {
            member.set_group_bench_kind(model, kind);
            return;
        }
    }
    member.set_health(Health::Cooldown { until_unix_ms });
    member.set_account_bench_kind(kind);
}

fn bench_exhausted_quota_for_model(
    member: &AccountMember,
    model: Option<&str>,
    until_unix_ms: i64,
    kind: crate::account::BenchKind,
) {
    let Some(model) = model else {
        member.set_health(Health::Cooldown { until_unix_ms });
        member.set_account_bench_kind(kind);
        return;
    };
    if member.set_group_cooldown(model, until_unix_ms) {
        member.set_group_bench_kind(model, kind);
    } else {
        member.set_model_cooldown(model, until_unix_ms);
        member.set_model_bench_kind(model, kind);
    }
}

/// Redact a raw upstream error body for operator logs: bounded, single-line,
/// and stripped of any bearer material a provider might echo back.
fn loggable_upstream_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let snippet = text.chars().take(512).collect::<String>();
    let snippet = snippet.replace('\n', "\\n").replace('\r', "\\r");
    if let Some(pos) = snippet.to_lowercase().find("bearer ") {
        return format!("{}…[redacted]", &snippet[..pos]);
    }
    snippet
}

/// Bench a cline cap under **both** model names it can be routed by.
///
/// Routability is checked with the model the client asked for
/// ([`AccountMember::group_available`]), while the 429 body names the model
/// upstream actually billed. Cline's fallback group key is the raw model
/// string (`model_quota_group` only normalizes `glm-5.3-flash` and
/// `deepseek-v4.1-flash`), so a vendor date suffix such as
/// `deepseek-v4-flash-0731` benches a key routing never reads — the account
/// stays selectable and immediately earns another 429, which is what walked
/// every reset forward and batched the pool onto one timestamp.
fn bench_cline_cap(
    member: &AccountMember,
    cap_model: &str,
    requested_model: Option<&str>,
    until_unix_ms: i64,
) {
    bench_exhausted_quota(
        member,
        Some(cap_model),
        until_unix_ms,
        crate::account::BenchKind::QuotaExhausted,
    );
    if let Some(requested) = requested_model {
        if requested != cap_model {
            bench_exhausted_quota(
                member,
                Some(requested),
                until_unix_ms,
                crate::account::BenchKind::QuotaExhausted,
            );
        }
    }
}

/// Also label a cline bench as credit-driven, under both model names it can
/// be routed by.
///
/// [`bench_cline_cap`] decides when the account becomes selectable again;
/// this decides what the exhaustion response may claim about why. They stay
/// separate so a provider with no quota-group split simply skips the label
/// instead of needing a second bench.
fn label_credit_bench(
    member: &AccountMember,
    cap_model: &str,
    requested_model: Option<&str>,
    until_unix_ms: i64,
) {
    member.set_group_credit_bench(cap_model, until_unix_ms);
    // The credit label is the authoritative cause, so record it as the bench
    // reason too: that is what lets the response tell an operator to top up
    // instead of naming a reset that will never arrive.
    if !member.set_group_bench_kind(cap_model, crate::account::BenchKind::OutOfCredit) {
        member.set_account_bench_kind(crate::account::BenchKind::OutOfCredit);
    }
    if let Some(requested) = requested_model {
        if requested != cap_model {
            member.set_group_credit_bench(requested, until_unix_ms);
        }
    }
}

/// Persist an upstream-confirmed cap's exact reset so a restart can restore
/// the exhausted bucket without waiting for the next 429. Display-only: a
/// history failure must never affect routing.
/// Persist an upstream-confirmed cap's exact reset so a restart can restore
/// the exhausted bucket without waiting for the next 429. Display-only: a
/// history failure must never affect routing.
///
/// `credit_driven` records *why* the account was benched. Without it a
/// restart could only see the deadline, and the exhaustion response would
/// call an emptied credit balance "daily-exhausted".
fn persist_cline_cap_event(
    state: &AppState,
    member: &AccountMember,
    model: &str,
    now_ms: i64,
    reset_at_unix: i64,
    credit_driven: bool,
) {
    let event = crate::request_history::ClineCapEvent {
        account_identifier: member.id.clone(),
        model: model.to_string(),
        cap_at_ms: now_ms,
        reset_at_unix,
        credit_driven,
    };
    let Ok(store) = state.history.store() else {
        return;
    };
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        let _ = store.record_cline_cap(&event);
    });
}

fn content_type_of(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
}

/// Downstream SSE dialect of a raw passthrough. Only the terminal event is
/// inspected: the bytes themselves are copied unchanged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RawSseWire {
    Chat,
    Responses,
    Anthropic,
    Gemini,
}

/// Which terminal event a raw passthrough client waits for. A wire with no
/// known terminal (image, token count) is not inspected at all.
fn raw_sse_wire(plan: &RelayPlan) -> Option<RawSseWire> {
    match plan.mode {
        RelayMode::Native | RelayMode::Responses => Some(RawSseWire::Responses),
        RelayMode::GeminiNative => Some(RawSseWire::Gemini),
        RelayMode::Anthropic => Some(RawSseWire::Anthropic),
        RelayMode::OpenAiCompat | RelayMode::LegacyCompletions => Some(RawSseWire::Chat),
        RelayMode::Image | RelayMode::GeminiCountTokens => None,
    }
}

#[derive(Default)]
struct SseTerminalScan {
    /// Only inspection is buffered; the relay forwards the original chunks.
    carry: Vec<u8>,
    discarding_frame: bool,
    saw_terminal: bool,
}

impl SseTerminalScan {
    fn observe(&mut self, chunk: &[u8], wire: RawSseWire) {
        if self.saw_terminal {
            return;
        }
        // Oversized frames cannot prove completion. Discard through their
        // delimiter rather than mistaking a suffix for a fresh SSE frame.
        const MAX_FRAME_BYTES: usize = 64 * 1024;
        let mut rest = chunk;
        while !rest.is_empty() {
            let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
                if !self.discarding_frame
                    && self.carry.len().saturating_add(rest.len()) < MAX_FRAME_BYTES
                {
                    self.carry.extend_from_slice(rest);
                } else {
                    self.discarding_frame = true;
                    if rest.len() >= 3 {
                        self.carry.clear();
                        self.carry.extend_from_slice(&rest[rest.len() - 3..]);
                    } else {
                        if self.carry.len() > 3 {
                            let keep = self.carry.len() - 3;
                            self.carry.drain(..keep);
                        }
                        self.carry.extend_from_slice(rest);
                        if self.carry.len() > 3 {
                            let keep = self.carry.len() - 3;
                            self.carry.drain(..keep);
                        }
                    }
                }
                break;
            };
            let seg = &rest[..=nl];
            rest = &rest[nl + 1..];
            if !self.discarding_frame
                && self.carry.len().saturating_add(seg.len()) <= MAX_FRAME_BYTES
            {
                self.carry.extend_from_slice(seg);
                let delimiter = self.carry.ends_with(b"\n\n") || self.carry.ends_with(b"\r\n\r\n");
                if delimiter {
                    if Self::frame_is_terminal(&self.carry, wire) {
                        self.saw_terminal = true;
                        self.carry.clear();
                        return;
                    }
                    self.carry.clear();
                } else if self.carry.len() >= MAX_FRAME_BYTES {
                    self.discarding_frame = true;
                    let keep = self.carry.len().saturating_sub(3);
                    self.carry.drain(..keep);
                }
            } else {
                self.discarding_frame = true;
                if self.carry.len() > 3 {
                    let keep = self.carry.len() - 3;
                    self.carry.drain(..keep);
                }
                let tail_start = seg.len().saturating_sub(4);
                self.carry.extend_from_slice(&seg[tail_start..]);
                let delimiter = self.carry.ends_with(b"\n\n") || self.carry.ends_with(b"\r\n\r\n");
                if delimiter {
                    self.carry.clear();
                    self.discarding_frame = false;
                } else if self.carry.len() > 3 {
                    let keep = self.carry.len() - 3;
                    self.carry.drain(..keep);
                }
            }
        }
    }

    fn frame_is_terminal(frame: &[u8], wire: RawSseWire) -> bool {
        use serde_json::Value;

        let Ok(text) = std::str::from_utf8(frame) else {
            return false;
        };
        let mut event = None;
        let mut data = Vec::new();
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event = Some(value.strip_prefix(' ').unwrap_or(value));
            } else if let Some(value) = line.strip_prefix("data:") {
                data.push(value.strip_prefix(' ').unwrap_or(value));
            }
        }
        let is_done = data.len() == 1 && data[0] == "[DONE]";
        match wire {
            RawSseWire::Anthropic => {
                if let Some(ev) = event {
                    return ev == "message_stop";
                }
            }
            RawSseWire::Responses => {
                if is_done {
                    return true;
                }
                if let Some(ev) = event {
                    return matches!(ev, "response.completed" | "response.incomplete");
                }
            }
            RawSseWire::Chat => {
                if is_done {
                    return true;
                }
                if data
                    .iter()
                    .all(|line| !line.contains("finish_reason") && !line.contains("\\u"))
                {
                    return false;
                }
            }
            RawSseWire::Gemini => {
                if data
                    .iter()
                    .all(|line| !line.contains("finishReason") && !line.contains("\\u"))
                {
                    return false;
                }
            }
        }
        let data: std::borrow::Cow<'_, str> = match data.as_slice() {
            [] => std::borrow::Cow::Borrowed(""),
            [single] => std::borrow::Cow::Borrowed(single),
            many => std::borrow::Cow::Owned(many.join("\n")),
        };
        let value = serde_json::from_str::<Value>(&data).ok();
        let event_type = event.or_else(|| value.as_ref()?.get("type")?.as_str());
        match wire {
            // Some Codex-compatible upstreams end the stream with the chat
            // sentinel instead of a event; that is still an explicit terminator.
            RawSseWire::Responses => {
                matches!(
                    event_type,
                    Some("response.completed" | "response.incomplete")
                )
            }
            RawSseWire::Anthropic => event_type == Some("message_stop"),
            RawSseWire::Chat => value.as_ref().is_some_and(|value| {
                value.is_object()
                    && (value.get("finish_reason").is_some_and(Value::is_string)
                        || value
                            .get("choices")
                            .and_then(Value::as_array)
                            .is_some_and(|choices| {
                                choices.iter().any(|choice| {
                                    choice.get("finish_reason").is_some_and(Value::is_string)
                                })
                            }))
            }),
            RawSseWire::Gemini => value.as_ref().is_some_and(|value| {
                value
                    .get("candidates")
                    .and_then(Value::as_array)
                    .is_some_and(|candidates| {
                        candidates.iter().any(|candidate| {
                            candidate.get("finishReason").is_some_and(Value::is_string)
                        })
                    })
            }),
        }
    }
}

/// Copy a raw upstream body after proving it is a real event stream.
///
/// Two guarantees a direct copy lacks: an SSE response whose stream is already
/// empty fails here, before the client sees HTTP 200, so the dispatcher can
/// still fail over; and an SSE body that ends without its terminal event
/// becomes a transport error at the client instead of a clean success.
/// Non-SSE bodies keep their exact bytes.
async fn raw_stream_response(
    resp: reqwest::Response,
    status_code: u16,
    wire: Option<RawSseWire>,
    deadline: std::time::Duration,
) -> Result<Response, String> {
    let Some(wire) = wire else {
        return Ok(stream_response(resp, status_code));
    };
    if !content_type_of(&resp)
        .as_deref()
        .is_some_and(|ct| ct.trim_start().starts_with("text/event-stream"))
    {
        return Ok(stream_response(resp, status_code));
    }
    let mut upstream: compat::UpstreamStream = Box::pin(resp.bytes_stream());
    let first = match tokio::time::timeout(deadline, upstream.next()).await {
        Err(_) => return Err("upstream request timed out during preflight".to_string()),
        Ok(None) => return Err("upstream SSE ended before delivering any event".to_string()),
        Ok(Some(Err(error))) => return Err(error.to_string()),
        Ok(Some(Ok(first))) => first,
    };
    // The preflight chunk is replayed through `source` below, so it must be
    // observed there exactly once: scanning it here as well would duplicate
    // its prefix and corrupt a terminal frame split across the first chunks.
    let source = futures::stream::once(async { Ok::<Bytes, std::io::Error>(first) })
        .chain(upstream.map(|chunk| chunk.map_err(std::io::Error::other)));
    let observed = terminated_raw_stream(Box::pin(source), wire);
    Ok(Response::builder()
        .status(StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(observed))
        .unwrap_or_else(|_| {
            (StatusCode::INTERNAL_SERVER_ERROR, "failed to build body").into_response()
        }))
}

/// Wrap an upstream byte stream so a clean EOF is legitimate only after the
/// scanner proved a terminal SSE event. Each chunk is observed exactly once.
fn terminated_raw_stream<S>(
    source: S,
    wire: RawSseWire,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>>
where
    S: futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    futures::stream::unfold(
        (
            Box::pin(source),
            SseTerminalScan::default(),
            /* done */ false,
        ),
        move |(mut source, mut scan, mut done)| async move {
            match source.next().await {
                Some(Ok(chunk)) => {
                    scan.observe(&chunk, wire);
                    done |= scan.saw_terminal;
                    Some((Ok(chunk), (source, scan, done)))
                }
                Some(Err(error)) => Some((Err(error), (source, scan, done))),
                None if done => None,
                // A clean EOF is legitimate only after a terminal event.
                None => Some((
                    Err(std::io::Error::other(
                        "upstream SSE ended before a terminal event",
                    )),
                    (source, scan, true),
                )),
            }
        },
    )
}

/// Scans the leading bytes of an SSE stream for an upstream enforcement
/// error without touching what the client receives. Best effort: only
/// complete frames inside the first 64 KiB are classified.
#[derive(Debug, Default)]
struct SseFrameScanner {
    leading: Vec<u8>,
    seen: usize,
    done: bool,
}

impl SseFrameScanner {
    const LIMIT: usize = 64 * 1024;

    /// Feed one chunk. Returns the matching frame once, then stops scanning.
    fn push(&mut self, chunk: &[u8]) -> Option<String> {
        if self.done || self.seen >= Self::LIMIT {
            return None;
        }
        let take = chunk.len().min(Self::LIMIT - self.seen);
        self.leading.extend_from_slice(&chunk[..take]);
        self.seen += take;
        // Inspect complete SSE frames only; chunk boundaries are not frame
        // boundaries.
        while let Some((end, delimiter)) = self
            .leading
            .windows(2)
            .position(|w| w == b"\n\n")
            .map(|end| (end, 2))
            .into_iter()
            .chain(
                self.leading
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|end| (end, 4)),
            )
            .min_by_key(|(end, _)| *end)
        {
            let frame = String::from_utf8_lossy(&self.leading[..end]).into_owned();
            let matched = is_enforcement_event(&frame);
            self.leading.drain(..end + delimiter);
            if matched {
                self.done = true;
                self.leading.clear();
                return Some(frame);
            }
        }
        if self.seen >= Self::LIMIT {
            self.done = true;
            self.leading.clear();
        }
        None
    }
}

fn is_enforcement_event(frame: &str) -> bool {
    let error_event = frame.lines().any(|line| {
        line.strip_prefix("event:")
            .is_some_and(|event| event.trim() == "error")
    });
    if !error_event {
        return false;
    }
    let lowered = frame.to_ascii_lowercase();
    lowered.contains("permission_error")
        || lowered.contains("enforcement")
        || crate::claude_denial::is_enforcement_text(frame)
}

fn stream_response(resp: reqwest::Response, status_code: u16) -> Response {
    stream_response_observed(resp, status_code, None::<fn(String)>)
}

fn stream_response_observed(
    resp: reqwest::Response,
    status_code: u16,
    observe: Option<impl FnOnce(String) + Send + 'static>,
) -> Response {
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK);
    let mut res_builder = Response::builder().status(status);
    if let Some(ct) = resp.headers().get(reqwest::header::CONTENT_TYPE) {
        if let Ok(v) = HeaderValue::from_bytes(ct.as_bytes()) {
            res_builder = res_builder.header(header::CONTENT_TYPE, v);
        }
    }
    let mut observe = observe;
    let mut scanner = SseFrameScanner::default();
    let stream = resp.bytes_stream().inspect(move |chunk| {
        if observe.is_none() {
            return;
        }
        let Ok(chunk) = chunk else { return };
        if let Some(frame) = scanner.push(chunk) {
            if let Some(observe) = observe.take() {
                observe(frame);
            }
        }
    });
    res_builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| {
            (StatusCode::INTERNAL_SERVER_ERROR, "failed to build body").into_response()
        })
}

/// Watches the head of a relayed stream for a model substitution.
///
/// The passthrough branch relays upstream bytes unchanged, so the log line and
/// the history row would attribute the turn to the *requested* model even when
/// the upstream answered with another one. The scan is bounded to the head of
/// the stream and never delays a chunk: once the model is seen, or the budget
/// is spent, the tap stops inspecting and only forwards.
fn observe_served_model(
    body: Body,
    requested: String,
    account: String,
    provider: String,
    substitutions: Arc<AtomicU64>,
) -> Body {
    const OBSERVE_BUDGET: usize = 16 * 1024;
    let mut seen = 0usize;
    let mut decided = false;
    let mut head: Vec<u8> = Vec::new();
    let tapped = body.into_data_stream().map(move |chunk| {
        if !decided {
            if let Ok(bytes) = &chunk {
                if seen < OBSERVE_BUDGET {
                    let take = bytes.len().min(OBSERVE_BUDGET - seen);
                    head.extend_from_slice(&bytes[..take]);
                    seen += take;
                }
                let served = compat::served_codex_model(&head);
                if let Some(served) = served {
                    decided = true;
                    head.clear();
                    if served != requested {
                        substitutions.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            requested_model = %requested,
                            served_model = %served,
                            %account,
                            %provider,
                            "upstream served a different model than requested"
                        );
                    }
                } else if seen >= OBSERVE_BUDGET {
                    decided = true;
                    head.clear();
                }
            }
        }
        chunk
    });
    Body::from_stream(tapped)
}

fn body_response(status: StatusCode, content_type: Option<&str>, body: Bytes) -> Response {
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type {
        if let Ok(v) = HeaderValue::from_str(ct) {
            builder = builder.header(header::CONTENT_TYPE, v);
        }
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| (status, "error").into_response())
}

/// Human ETA in the same `13h 21m` shape upstream reports.
fn format_reset_eta(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3600;
    let mins = (total_secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Whether `member` is a plausible server of `model`.
///
/// Used to keep one provider's bench from being blamed on a model it cannot
/// serve at all: a Codex account in a five-minute cooldown says nothing about
/// whether a Gemini request can run.
fn member_may_serve_model(member: &AccountMember, model: &str) -> bool {
    member.quota_group_for(model).is_some() || member.supports_model(model)
}

/// Earliest future reset (unix secs) across the accounts that can serve
/// `canonical_model`: per-quota-group benches first, then account-wide
/// cooldowns. Returns None when no benched deadline lies ahead.
fn earliest_exhaustion_reset_unix_secs(
    pool: &crate::state::PoolSnapshot,
    canonical_model: Option<&str>,
) -> Option<i64> {
    let now = now_unix_secs();
    let mut earliest: Option<i64> = None;
    for member in &pool.members {
        if canonical_model.is_some_and(|model| !member_may_serve_model(member, model)) {
            continue;
        }
        for reset in [
            canonical_model.and_then(|model| member.group_reset_at_unix(model)),
            canonical_model.and_then(|model| member.model_reset_at_unix(model)),
            member.reset_at_unix(),
        ]
        .into_iter()
        .flatten()
        {
            if reset > now {
                earliest = Some(earliest.map_or(reset, |current| current.min(reset)));
            }
        }
    }
    earliest
}

/// Why the pool cannot serve `canonical_model` right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolBenchCause {
    /// Every benched account named a plan cap that has to run out.
    QuotaExhausted,
    /// Every benched account hit a monthly request or credit cap.
    MonthlyQuotaExhausted,
    /// Every benched account hit a transient rate limit.
    RateLimited,
    /// Every benched account is short of credit rather than out of time.
    OutOfCredit,
    /// The causes disagree, or a bench predates the recorded reason. The
    /// wording falls back to the one upstream confirms.
    Mixed,
}

/// Classify the benches that actually block `canonical_model`.
///
/// Only accounts that can serve the model are consulted, so one provider's
/// cooldown cannot decide what the response says about another's model. An
/// account with no recorded cause counts as both cap and transient, which
/// resolves to [`PoolBenchCause::Mixed`] and keeps the conservative wording
/// rather than inventing a claim upstream never made.
fn benched_pool_cause(
    pool: &crate::state::PoolSnapshot,
    canonical_model: Option<&str>,
) -> Option<PoolBenchCause> {
    let model = canonical_model?;
    let now = now_unix_secs();
    let now_ms = now.saturating_mul(1000);
    let mut saw_benched = false;
    let mut cap = false;
    let mut monthly_cap = false;
    let mut transient = false;
    let mut credit = false;
    for member in &pool.members {
        if !member_may_serve_model(member, model) {
            continue;
        }
        let group_benched = member
            .bench_reset_at_unix(model)
            .is_some_and(|reset| reset > now);
        let account_benched = matches!(
            member.health(),
            Health::Cooldown { until_unix_ms } if until_unix_ms > now_ms
        );
        if !group_benched && !account_benched {
            continue;
        }
        saw_benched = true;
        if member.group_credit_benched(model, now_ms) {
            credit = true;
            continue;
        }
        match member.bench_kind_for_model(model, now_ms) {
            Some(crate::account::BenchKind::OutOfCredit) => credit = true,
            Some(crate::account::BenchKind::QuotaExhausted) => cap = true,
            Some(crate::account::BenchKind::MonthlyQuotaExhausted) => monthly_cap = true,
            Some(crate::account::BenchKind::RateLimited) => transient = true,
            None => {
                cap = true;
                transient = true;
            }
        }
    }
    if !saw_benched {
        return None;
    }
    match (credit, cap, monthly_cap, transient) {
        (true, false, false, false) => Some(PoolBenchCause::OutOfCredit),
        (false, true, false, false) => Some(PoolBenchCause::QuotaExhausted),
        (false, false, true, false) => Some(PoolBenchCause::MonthlyQuotaExhausted),
        (false, false, false, true) => Some(PoolBenchCause::RateLimited),
        _ => Some(PoolBenchCause::Mixed),
    }
}

/// The 503 a client receives when every account that can serve the model is
/// benched on the same hard cap: carries Retry-After and the earliest reset
/// so agents can fall back immediately and retry on schedule.
fn exhaustion_failure_response(
    pool: &crate::state::PoolSnapshot,
    canonical_model: Option<&str>,
) -> Response {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let retry_after_secs = earliest_exhaustion_reset_unix_secs(pool, canonical_model)
        .map(|until_secs| ((until_secs * 1000 - now_ms) / 1000).max(0) as u64);
    let positive_retry_after = retry_after_secs.filter(|secs| *secs > 0);
    let eta = positive_retry_after.map(format_reset_eta);
    let model_text = canonical_model.unwrap_or("the requested model");
    let cause = benched_pool_cause(pool, canonical_model);
    let message = match cause {
        Some(PoolBenchCause::OutOfCredit) => match eta {
            Some(eta) => format!(
                "all pool accounts are out of credit for model '{model_text}'; add credits to resume, earliest retry in {eta}"
            ),
            None => format!(
                "all pool accounts are out of credit for model '{model_text}'; add credits to resume"
            ),
        },
        // A transient rate limit clears on its own, so the response must not
        // claim a daily cap that upstream never named.
        Some(PoolBenchCause::MonthlyQuotaExhausted) => match eta {
            Some(eta) => format!(
                "all pool accounts are monthly-exhausted for model '{model_text}'; earliest known quota reset in {eta}"
            ),
            None => format!("all pool accounts are monthly-exhausted for model '{model_text}'"),
        },
        Some(PoolBenchCause::RateLimited) => match eta {
            Some(eta) => format!(
                "every account that can serve model '{model_text}' is temporarily rate-limited; earliest retry in {eta}"
            ),
            None => format!(
                "every account that can serve model '{model_text}' is temporarily rate-limited"
            ),
        },
        _ => match eta {
            Some(eta) => format!(
                "all pool accounts are daily-exhausted for model '{model_text}'; earliest known quota reset in {eta}"
            ),
            None => format!("all pool accounts are daily-exhausted for model '{model_text}'"),
        },
    };
    let payload = serde_json::json!({
        "type": "error",
        "error": {
            "message": message,
            "type": "quota_exhausted",
            "code": "MODEL_QUOTA_EXHAUSTED",
            "retry_after_seconds": retry_after_secs,
        }
    });
    let mut builder = Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    if let Some(secs) = positive_retry_after {
        if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
            builder = builder.header(header::RETRY_AFTER, value);
        }
    }
    builder
        .body(Body::from(payload.to_string()))
        .unwrap_or_else(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "all pool accounts are unavailable for the requested model",
            )
                .into_response()
        })
}

/// Per-attempt native replay bookkeeping for xAI and Kimi.
enum NativeReplayCapture {
    Xai {
        store: Arc<std::sync::Mutex<compat::xai::ReasoningReplay>>,
        scope: compat::xai::ReplayScope,
    },
    Kimi {
        store: Arc<std::sync::Mutex<compat::kimi::ReplayCache>>,
        snapshot: compat::kimi::ReplaySnapshot,
    },
}

const NATIVE_REPLAY_CAPTURE_LIMIT: usize = 8 * 1024 * 1024;

fn replay_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn prepare_native_replay(
    state: &AppState,
    member: &AccountMember,
    protocol: compat::Protocol,
    upstream_model: &str,
    caller: Option<&str>,
    session: Option<&str>,
    body: &mut Bytes,
) -> Option<NativeReplayCapture> {
    if member.kind() != crate::account::ProviderKind::Generic {
        return None;
    }
    let adapter = member.generic_adapter()?;
    if adapter != "xai" && !(adapter == "kimi" && protocol == compat::Protocol::Anthropic) {
        return None;
    }
    // Unauthenticated local callers still get a stable, non-empty principal.
    let caller = caller.filter(|c| !c.trim().is_empty()).unwrap_or("local");
    let session = session?;
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let capture = match adapter.as_str() {
        "xai" => {
            let scope =
                compat::xai::ReplayScope::new(caller, member.id(), upstream_model, session)?;
            state
                .xai_replay
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .apply(&scope, &mut value, false, std::time::Instant::now());
            NativeReplayCapture::Xai {
                store: Arc::clone(&state.xai_replay),
                scope,
            }
        }
        "kimi" if protocol == compat::Protocol::Anthropic => {
            let scope =
                compat::kimi::ReplayScope::new(caller, member.id(), session, upstream_model)?;
            let snapshot = state
                .kimi_replay
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .prepare(scope, &mut value, replay_now_ms());
            NativeReplayCapture::Kimi {
                store: Arc::clone(&state.kimi_replay),
                snapshot,
            }
        }
        _ => return None,
    };
    if let Ok(encoded) = serde_json::to_vec(&value) {
        *body = Bytes::from(encoded);
    }
    Some(capture)
}

impl NativeReplayCapture {
    fn failed(self, status: u16) {
        if let Self::Kimi { store, snapshot } = self {
            store.lock().unwrap_or_else(|p| p.into_inner()).failed(
                &snapshot,
                status,
                replay_now_ms(),
            );
        }
    }

    /// Streams the response through unchanged while keeping a bounded copy;
    /// the completed turn is recorded once the body has been fully relayed.
    fn wrap(self, response: Response) -> Response {
        let (parts, body) = response.into_parts();
        let seen = Arc::new(std::sync::Mutex::new(Some(Vec::<u8>::new())));
        let tap = Arc::clone(&seen);
        let relayed = body.into_data_stream().inspect(move |chunk| {
            if let Ok(chunk) = chunk {
                let mut guard = tap.lock().unwrap_or_else(|p| p.into_inner());
                let overflow = guard
                    .as_ref()
                    .is_some_and(|buf| buf.len() + chunk.len() > NATIVE_REPLAY_CAPTURE_LIMIT);
                if overflow {
                    *guard = None;
                } else if let Some(buf) = guard.as_mut() {
                    buf.extend_from_slice(chunk);
                }
            }
        });
        let finish = futures::stream::once(async move {
            let captured = seen.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(bytes) = captured {
                self.complete(&bytes);
            }
            Ok::<Bytes, axum::Error>(Bytes::new())
        });
        Response::from_parts(parts, Body::from_stream(relayed.chain(finish)))
    }

    fn complete(self, bytes: &[u8]) {
        match self {
            Self::Xai { store, scope } => {
                if let Some(response) = final_responses_object(bytes) {
                    store
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .store_completed(scope, &response, std::time::Instant::now());
                }
            }
            Self::Kimi { store, snapshot } => {
                if let Some(message) = final_anthropic_message(bytes) {
                    store.lock().unwrap_or_else(|p| p.into_inner()).complete(
                        &snapshot,
                        &message,
                        replay_now_ms(),
                    );
                }
            }
        }
    }
}

fn sse_events(bytes: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

/// The completed Responses object from a JSON body or a `response.completed` SSE event.
fn final_responses_object(bytes: &[u8]) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
        return Some(value);
    }
    sse_events(bytes)
        .into_iter()
        .rev()
        .find(|event| event["type"] == "response.completed")
}

/// The final Anthropic message from a JSON body, or rebuilt from SSE blocks.
fn final_anthropic_message(bytes: &[u8]) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
        return Some(value);
    }
    let mut blocks: Vec<serde_json::Value> = Vec::new();
    let mut partial_json: std::collections::BTreeMap<usize, String> = Default::default();
    let mut stopped = false;
    for event in sse_events(bytes) {
        // Wire bytes do not bound a sparse upstream index's allocation.
        let index = event["index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < 1024);
        match event["type"].as_str() {
            Some("content_block_start") => {
                let index = index?;
                if blocks.len() <= index {
                    blocks.resize(index.checked_add(1)?, serde_json::Value::Null);
                }
                blocks[index] = event["content_block"].clone();
            }
            Some("content_block_delta") => {
                let block = blocks.get_mut(index?)?;
                let delta = &event["delta"];
                let append = |block: &mut serde_json::Value, key: &str, text: &str| {
                    if let Some(serde_json::Value::String(current)) = block.get_mut(key) {
                        current.push_str(text);
                    } else {
                        block[key] = serde_json::Value::String(text.to_string());
                    }
                };
                match delta["type"].as_str() {
                    Some("text_delta") => append(block, "text", delta["text"].as_str()?),
                    Some("thinking_delta") => {
                        append(block, "thinking", delta["thinking"].as_str()?)
                    }
                    Some("signature_delta") => {
                        block["signature"] = delta["signature"].clone();
                    }
                    Some("input_json_delta") => partial_json
                        .entry(index?)
                        .or_default()
                        .push_str(delta["partial_json"].as_str().unwrap_or_default()),
                    _ => {}
                }
            }
            Some("message_stop") => stopped = true,
            _ => {}
        }
    }
    if !stopped {
        return None;
    }
    for (index, raw) in partial_json {
        if let (Some(block), Ok(input)) = (blocks.get_mut(index), serde_json::from_str(&raw)) {
            block["input"] = input;
        }
    }
    Some(serde_json::json!({ "content": blocks }))
}

/// A buffered chat completion as a single Responses object: message text,
/// reasoning and function calls keep their ids (Task 9 non-stream path).
fn chat_completion_to_responses(
    chat: &serde_json::Value,
    model: &str,
    created: i64,
) -> serde_json::Value {
    let message = &chat["choices"][0]["message"];
    let mut output = Vec::new();
    if let Some(reasoning) = message["reasoning_content"]
        .as_str()
        .filter(|r| !r.is_empty())
    {
        output.push(serde_json::json!({
            "id": "rs_0", "type": "reasoning",
            "summary": [{"type": "summary_text", "text": reasoning}],
        }));
    }
    if let Some(text) = message["content"].as_str().filter(|t| !t.is_empty()) {
        output.push(serde_json::json!({
            "id": "msg_0", "type": "message", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        }));
    }
    for (index, call) in message["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        output.push(serde_json::json!({
            "id": format!("fc_{index}"), "type": "function_call", "status": "completed",
            "call_id": call["id"], "name": call["function"]["name"],
            "arguments": call["function"]["arguments"].as_str().unwrap_or("{}"),
        }));
    }
    let usage = &chat["usage"];
    serde_json::json!({
        "id": format!("resp_{}", chat["id"].as_str().unwrap_or("0")),
        "object": "response",
        "created_at": created,
        "status": "completed",
        "model": model,
        "output": output,
        "usage": {
            "input_tokens": usage["prompt_tokens"].as_u64().unwrap_or(0),
            "output_tokens": usage["completion_tokens"].as_u64().unwrap_or(0),
            "total_tokens": usage["total_tokens"].as_u64().unwrap_or(0),
        },
    })
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Whether the client request carries a document/file input part, in any of
/// the client wire shapes (OpenAI `file`, Anthropic `document`, Responses
/// `input_file`), including malformed file parts with no usable data.
fn request_carries_document(original_body: &[u8]) -> bool {
    if !contains_subslice(original_body, b"\"document\"")
        && !contains_subslice(original_body, b"\"file\"")
        && !contains_subslice(original_body, b"\"input_file\"")
        && !contains_subslice(original_body, b"\\u")
    {
        return false;
    }
    fn walk(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                matches!(
                    map.get("type").and_then(serde_json::Value::as_str),
                    Some("file" | "document" | "input_file")
                ) || map.values().any(walk)
            }
            serde_json::Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(original_body) else {
        return false;
    };
    ["messages", "input"]
        .iter()
        .filter_map(|key| body.get(*key))
        .any(walk)
}

/// Vertex thinking follows the catalog's `thinking.vertex` capability and the
/// client's suffix/effort exactly as the other translations do (Task 5): a
/// level-only model gets thinkingLevel, a budget model a clamped
/// thinkingBudget, and an option the model cannot take is a 400.
fn apply_vertex_thinking(
    plan: &RelayPlan,
    upstream_model: &str,
    gemini: &mut serde_json::Value,
) -> Result<(), String> {
    use compat::request::ThinkingMode;
    let Some(openai) = plan.openai_body.as_ref() else {
        return Ok(());
    };
    // Structured output: Gemini takes the JSON MIME type plus the schema
    // verbatim as responseJsonSchema (Task 5).
    match openai["response_format"]["type"].as_str() {
        Some("json_schema") => {
            if !gemini["generationConfig"].is_object() {
                gemini["generationConfig"] = serde_json::json!({});
            }
            gemini["generationConfig"]["responseMimeType"] = serde_json::json!("application/json");
            if let Some(schema) = openai["response_format"]["json_schema"].get("schema") {
                gemini["generationConfig"]["responseJsonSchema"] = schema.clone();
            }
        }
        Some("json_object") => {
            if !gemini["generationConfig"].is_object() {
                gemini["generationConfig"] = serde_json::json!({});
            }
            gemini["generationConfig"]["responseMimeType"] = serde_json::json!("application/json");
        }
        _ => {}
    }
    let requested = openai
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(upstream_model);
    let Some(mode) =
        compat::request::thinking_mode(requested, openai).map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let capability = compat::request::embedded_thinking_capability(upstream_model, "vertex")?;
    let mode = compat::request::target_thinking_mode(mode, &capability, false)?;
    let config = match mode {
        ThinkingMode::None => serde_json::json!({"thinkingBudget": 0}),
        ThinkingMode::Auto => serde_json::json!({"thinkingBudget": -1, "includeThoughts": true}),
        ThinkingMode::Budget(budget) => {
            serde_json::json!({"thinkingBudget": budget, "includeThoughts": true})
        }
        ThinkingMode::Level(level) => serde_json::json!({
            "thinkingLevel": level.to_ascii_uppercase(),
            "includeThoughts": true,
        }),
    };
    if !gemini["generationConfig"].is_object() {
        gemini["generationConfig"] = serde_json::json!({});
    }
    gemini["generationConfig"]["thinkingConfig"] = config;
    Ok(())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    let payload = serde_json::json!({
        "type": "error",
        "error": {"message": message, "type": "invalid_request_error"}
    });
    body_response(
        status,
        Some("application/json"),
        Bytes::from(payload.to_string()),
    )
}

#[cfg(test)]
mod tos_violation_tests {
    use super::is_antigravity_tos_violation;

    const BAN: &[u8] = br#"{"code":403,"message":"Your account has been suspended for a violation of the Terms of Service.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION","domain":"cloudcode-pa.googleapis.com"}]}"#;

    #[test]
    fn a_terms_ban_reason_is_recognized() {
        assert!(is_antigravity_tos_violation(403, BAN));
    }

    /// The marker is the signal, not one envelope shape: Google has returned it
    /// both inside `details[].reason` and at the top level, and a classifier that
    /// insisted on one path would silently let a banned account keep rotating.
    #[test]
    fn the_marker_counts_wherever_it_appears_in_the_body() {
        let top_level = br#"{"error":{"code":403,"reason":"TOS_VIOLATION"}}"#;
        assert!(is_antigravity_tos_violation(403, top_level));
    }

    /// A ban is only a ban on 403. A 200 body that happens to quote the marker
    /// (a model echoing it, a cached error page) must not disable an account.
    #[test]
    fn another_status_never_counts_as_a_ban() {
        assert!(!is_antigravity_tos_violation(200, BAN));
        assert!(!is_antigravity_tos_violation(401, BAN));
        assert!(!is_antigravity_tos_violation(429, BAN));
    }

    /// The neighbours of a ban must not be mistaken for one: these are the
    /// existing 403s whose whole point is that the account stays in rotation.
    #[test]
    fn ordinary_403s_are_not_bans() {
        let validation_required = br#"{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"VALIDATION_REQUIRED"}]}"#;
        let model_denial = br#"{"error":{"message":"model is not supported"}}"#;
        assert!(!is_antigravity_tos_violation(403, validation_required));
        assert!(!is_antigravity_tos_violation(403, model_denial));
    }
}

fn is_account_scoped_model_rejection(status_code: u16, body: &[u8]) -> bool {
    if status_code != 400 && status_code != 403 {
        return false;
    }
    let text = String::from_utf8_lossy(body);
    text.contains("is not supported when using Codex")
        || text.contains("model is not supported")
        || text.contains("INVALID_MODEL_ID")
        || text.contains("MONTHLY_REQUEST_COUNT")
}

/// Whether an upstream reply is a permanent Google terms-of-service ban.
///
/// Google answers an Antigravity account it has banned for terms abuse with a
/// 403 carrying the `TOS_VIOLATION` reason. The reason sits in `details[].reason`
/// on some endpoints and at the top level on others, and the envelope has
/// changed between rotations, so the marker itself is the signal rather than
/// one fixed path. Such a ban is neither a dead credential nor a quota
/// condition: it is account-wide and permanent, and every retry is another
/// violation of the same terms.
fn is_antigravity_tos_violation(status_code: u16, body: &[u8]) -> bool {
    status_code == 403 && String::from_utf8_lossy(body).contains("TOS_VIOLATION")
}

/// Take a permanently banned account out of rotation and make it stick.
///
/// Setting [`Health::Disabled`] drops the member from scheduling at once, and
/// writing `disabled` into the credential file keeps it out across the rescans
/// and restarts that would otherwise reload it as `Available` and put it
/// straight back into rotation. The disable is applied synchronously so the
/// account cannot be picked again, and the file write is awaited on the
/// blocking pool: one ban is rare enough that the extra millisecond before
/// failover is irrelevant, and persisting before we move on means the account
/// cannot be resurrected by a rescan that lands in between.
async fn retire_banned_account(state: &Arc<AppState>, member: &Arc<AccountMember>) {
    member.set_health(Health::Disabled);

    let state = Arc::clone(state);
    let member = Arc::clone(member);
    let _ = tokio::task::spawn_blocking(move || persist_banned_disable(&state, &member)).await;
}

/// Record `disabled: true` in a banned account's credential file.
///
/// Best effort: the in-memory disable has already stopped the traffic, so a
/// failed write is logged rather than propagated, and the next ban reply on the
/// next rescan retries it.
fn persist_banned_disable(state: &AppState, member: &AccountMember) {
    let _mutation = state.settings.composition_lock();
    let path = member.file_path.clone();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) => {
            tracing::warn!(
                account = member.id(),
                path = ?path,
                error = %error,
                "banned account stays disabled in memory only; credential unreadable"
            );
            return;
        }
    };
    let mut value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                account = member.id(),
                path = ?path,
                error = %error,
                "banned account stays disabled in memory only; credential malformed"
            );
            return;
        }
    };
    if !value.is_object() {
        tracing::warn!(
            account = member.id(),
            path = ?path,
            "banned account stays disabled in memory only; credential is not an object"
        );
        return;
    }
    value["disabled"] = serde_json::json!(true);
    let rendered = match serde_json::to_string_pretty(&value) {
        Ok(rendered) => rendered,
        Err(error) => {
            tracing::warn!(
                account = member.id(),
                error = %error,
                "banned account stays disabled in memory only; serialization failed"
            );
            return;
        }
    };
    if let Err(error) =
        crate::management::creds::persist_credential(state, &path, rendered.as_bytes())
    {
        tracing::warn!(
            account = member.id(),
            path = ?path,
            error = %error,
            "banned account stays disabled in memory only; credential write failed"
        );
        return;
    }
    tracing::warn!(
        account = member.id(),
        path = ?path,
        "banned account disabled on disk; it will not rejoin the pool on rescan"
    );
}

/// Rewrites a dash level suffix in the request body's `model` into the
/// parenthesised suffix the translator understands, leaving every other field
/// byte-identical.
///
/// Clients name level variants either way; only the parenthesised form carries
/// the level into upstream translation, so normalising here keeps routing and
/// thinking resolution in agreement. A name the registry already owns is left
/// alone: `gemini-4-hydrogen-high` is a model, not a level variant.
fn extract_raw_model_field(body: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct ModelField {
        model: Option<String>,
    }
    serde_json::from_slice::<ModelField>(body).ok()?.model
}

fn normalize_dash_level_model_name(
    model: &str,
    pool: &crate::state::PoolSnapshot,
) -> Option<String> {
    let (prefix, level) = split_dash_level(model)?;
    let (Ok(full_id), Ok(base_id)) = (
        mahoquot_registry::ModelId::new(model),
        mahoquot_registry::ModelId::new(prefix),
    ) else {
        return None;
    };
    if pool.registry.models().contains_key(&full_id)
        || !pool.registry.models().contains_key(&base_id)
    {
        return None;
    }
    Some(format!("{prefix}({level})"))
}

/// Rewrites a trailing `-thinking` into the parenthesised thinking suffix the
/// translator understands.
///
/// A catalog entry such as `claude-opus-4-5-20251101-thinking` names a variant
/// whose provider publishes only the base model, so passing the literal name
/// upstream answers 404 for a model that is in fact available. The rewrite
/// requires only that the base name is registered: the catalog registers these
/// variants itself, so a guard on the long form being absent would never fire.
/// The level carries a budget, because these providers reject `thinking.enabled`
/// without one and the plain "on" form would fail after the name resolved.
fn normalize_thinking_suffix_model_name(
    model: &str,
    pool: &crate::state::PoolSnapshot,
) -> Option<String> {
    let base = model.strip_suffix("-thinking")?;
    let (prefix, bare) = parse_model_prefix(base);
    if bare.is_empty() {
        return None;
    }
    let Ok(base_id) = mahoquot_registry::ModelId::new(bare) else {
        return None;
    };
    if !pool.registry.models().contains_key(&base_id) {
        return None;
    }
    Some(match prefix {
        Some(ModelPrefix::Anthropic) => format!("anthropic-{bare}(medium)"),
        Some(ModelPrefix::Nekos) => format!("nekos-{bare}(medium)"),
        None => format!("{bare}(medium)"),
    })
}

fn normalize_model_name_for_routing<'a>(
    model: &'a str,
    pool: &crate::state::PoolSnapshot,
) -> std::borrow::Cow<'a, str> {
    let after_dash = match normalize_dash_level_model_name(model, pool) {
        Some(rewritten) => std::borrow::Cow::Owned(rewritten),
        None => std::borrow::Cow::Borrowed(model),
    };
    match normalize_thinking_suffix_model_name(&after_dash, pool) {
        Some(rewritten) => std::borrow::Cow::Owned(rewritten),
        None => after_dash,
    }
}

fn normalize_request_model_suffix(body: Bytes, pool: &crate::state::PoolSnapshot) -> Bytes {
    let Some(model) = extract_raw_model_field(&body) else {
        return body;
    };
    let std::borrow::Cow::Owned(rewritten) = normalize_model_name_for_routing(&model, pool) else {
        return body;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    value["model"] = serde_json::Value::String(rewritten);
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

#[cfg(test)]
fn normalize_dash_level_model(body: Bytes, pool: &crate::state::PoolSnapshot) -> Bytes {
    let Some(model) = extract_raw_model_field(&body) else {
        return body;
    };
    let Some(rewritten) = normalize_dash_level_model_name(&model, pool) else {
        return body;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    value["model"] = serde_json::Value::String(rewritten);
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

/// The model name and level behind a dash level suffix, or `None` when the name
/// carries no level.
fn split_dash_level(model: &str) -> Option<(&str, &'static str)> {
    DASH_LEVELS.iter().find_map(|suffix| {
        let base = model.strip_suffix(suffix)?;
        let base = base.strip_suffix(')').is_none().then_some(base)?;
        (!base.is_empty()).then(|| (base, suffix.trim_start_matches('-')))
    })
}

#[derive(Debug)]
enum PlanError {
    Message(String),
    Responses(compat::responses::ResponsesError),
}

impl From<String> for PlanError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<compat::responses::ResponsesError> for PlanError {
    fn from(error: compat::responses::ResponsesError) -> Self {
        Self::Responses(error)
    }
}

fn validate_openai_compat_body(
    root: &serde_json::Value,
) -> Result<(String, bool, bool), compat::request::TranslateError> {
    use compat::request::{normalize_thinking_level, parse_model_suffix, TranslateError};
    use serde_json::Value;

    let obj = root.as_object().ok_or(TranslateError::Missing("body"))?;
    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or(TranslateError::Missing("model"))?;
    let (model, suffix_opt) = parse_model_suffix(raw_model)?;
    let model = model.to_string();
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = obj
        .get("stream_options")
        .and_then(|v| v.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(TranslateError::Missing("messages"))?;

    if let Some(suffix) = suffix_opt {
        normalize_thinking_level(suffix)?;
    } else if let Some(effort) = obj.get("reasoning_effort") {
        let effort_str = effort.as_str().ok_or_else(|| {
            TranslateError::UnsupportedThinking("reasoning_effort must be a string".to_string())
        })?;
        normalize_thinking_level(effort_str)?;
    } else if let Some(reasoning_val) = obj.get("reasoning") {
        let reasoning_obj = reasoning_val.as_object().ok_or_else(|| {
            TranslateError::UnsupportedThinking("reasoning must be an object".to_string())
        })?;
        if let Some(effort) = reasoning_obj.get("effort") {
            let effort_str = effort.as_str().ok_or_else(|| {
                TranslateError::UnsupportedThinking("reasoning.effort must be a string".to_string())
            })?;
            normalize_thinking_level(effort_str)?;
        }
    }

    if let Some(budget) = obj
        .get("thinking_budget")
        .or_else(|| obj.get("thinking").and_then(|t| t.get("budget_tokens")))
    {
        match budget.as_i64() {
            Some(-1) | Some(0) => {}
            Some(value) if value > 0 => {}
            _ => {
                return Err(TranslateError::UnsupportedThinking(
                    "invalid thinking budget".to_string(),
                ));
            }
        }
    }

    if !compat::request::supports_configuration_update(&model) {
        let mut last_update: Option<&str> = None;
        for msg in messages {
            if matches!(
                msg.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            ) {
                if let Some(effort) = msg.get("x_effort_update").and_then(Value::as_str) {
                    last_update = Some(effort);
                }
            }
        }
        if let Some(effort) = last_update {
            normalize_thinking_level(effort)?;
        }
    }

    if let Some(rf) = obj.get("response_format") {
        let rf_obj = rf.as_object().ok_or_else(|| {
            TranslateError::UnsupportedOption("response_format must be an object".into())
        })?;
        let rft = rf_obj.get("type").and_then(Value::as_str).ok_or_else(|| {
            TranslateError::UnsupportedOption("response_format must have a string 'type'".into())
        })?;
        match rft {
            "text" | "json_object" => {}
            "json_schema" => {
                if rf_obj
                    .get("json_schema")
                    .and_then(Value::as_object)
                    .is_none()
                {
                    return Err(TranslateError::UnsupportedOption(
                        "json_schema object is required for response_format json_schema".into(),
                    ));
                }
            }
            other => {
                return Err(TranslateError::UnsupportedOption(format!(
                    "unsupported response_format type: '{other}'"
                )));
            }
        }
    }

    Ok((model, stream, include_usage))
}

fn build_plan(
    mode: RelayMode,
    req_path: &str,
    body_bytes: Bytes,
    _prompt_cache_key: Option<&str>,
) -> Result<RelayPlan, PlanError> {
    match mode {
        RelayMode::Native => {
            // The native Responses passthrough targets the strict Codex
            // backend, which rejects public-Responses envelope fields that
            // other providers accept. Compact and alpha/search are different
            // endpoints and keep the client document verbatim.
            let body = if req_path == crate::cp_routes::CODEX_RESPONSES_PATH {
                normalize_native_codex_responses(&body_bytes)?
            } else {
                body_bytes.clone()
            };
            Ok(RelayPlan {
                upstream_path: req_path.to_string(),
                model: compat::extract_model(&body),
                body,
                mode,
                client_stream: true,
                include_usage: false,
                openai_body: None,
                original_body: body_bytes.clone(),
            })
        }
        RelayMode::GeminiCountTokens | RelayMode::Image => Ok(RelayPlan {
            upstream_path: req_path.to_string(),
            model: compat::extract_model(&body_bytes),
            body: body_bytes.clone(),
            mode,
            client_stream: false,
            include_usage: false,
            openai_body: None,
            original_body: body_bytes.clone(),
        }),
        RelayMode::Anthropic => {
            #[derive(serde::Deserialize)]
            struct AnthropicHead {
                model: Option<String>,
                messages: Option<Vec<serde::de::IgnoredAny>>,
                stream: Option<bool>,
            }
            let head: AnthropicHead = serde_json::from_slice(&body_bytes)
                .map_err(|e| format!("invalid anthropic request: {e}"))?;
            let raw_model = head.model.ok_or_else(|| "missing model".to_string())?;
            if head.messages.is_none() {
                return Err(PlanError::Message("missing messages".to_string()));
            }
            let (model, _) =
                compat::request::parse_model_suffix(&raw_model).map_err(|e| e.to_string())?;
            Ok(RelayPlan {
                upstream_path: compat::CODEX_PATH.to_string(),
                body: Bytes::new(),
                model: Some(model.to_string()),
                mode,
                client_stream: head.stream.unwrap_or(false),
                include_usage: false,
                openai_body: None,
                original_body: body_bytes,
            })
        }
        RelayMode::GeminiNative => {
            let gemini: serde_json::Value = serde_json::from_slice(&body_bytes)
                .map_err(|e| format!("invalid gemini request: {e}"))?;
            let stream = gemini
                .get("stream")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let model = compat::extract_model(&body_bytes);
            let openai_body = model
                .as_deref()
                .and_then(|m| compat::gemini::gemini_to_openai(&gemini, m).ok());
            Ok(RelayPlan {
                upstream_path: req_path.to_string(),
                model,
                body: body_bytes.clone(),
                mode,
                client_stream: stream,
                include_usage: false,
                openai_body,
                original_body: body_bytes.clone(),
            })
        }
        RelayMode::Responses => {
            let responses_req: serde_json::Value = serde_json::from_slice(&body_bytes)
                .map_err(|e| format!("invalid responses request: {e}"))?;
            let stream = responses_req
                .get("stream")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let openai = compat::responses::responses_to_openai(&responses_req)?;
            let model = responses_req
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(|m| {
                    compat::request::parse_model_suffix(m)
                        .map(|(base, _)| base.to_string())
                        .unwrap_or_else(|_| m.to_string())
                });
            Ok(RelayPlan {
                upstream_path: req_path.to_string(),
                model,
                body: body_bytes.clone(),
                mode,
                client_stream: stream,
                include_usage: false,
                openai_body: Some(openai),
                original_body: body_bytes.clone(),
            })
        }
        RelayMode::OpenAiCompat | RelayMode::LegacyCompletions => {
            let root: serde_json::Value = serde_json::from_slice(&body_bytes)
                .map_err(|e| compat::request::TranslateError::Json(e.to_string()).to_string())?;
            let (model, stream, include_usage) =
                validate_openai_compat_body(&root).map_err(|e| e.to_string())?;
            Ok(RelayPlan {
                upstream_path: compat::CODEX_PATH.to_string(),
                body: Bytes::new(),
                model: Some(model),
                mode,
                client_stream: stream,
                include_usage,
                openai_body: Some(root),
                original_body: body_bytes,
            })
        }
    }
}

fn member_needs_codex_body(member: &AccountMember) -> bool {
    match member.kind() {
        crate::account::ProviderKind::Codex | crate::account::ProviderKind::OpenCode => true,
        crate::account::ProviderKind::Generic => matches!(
            member.generic_adapter().as_deref(),
            Some("openai-responses" | "azure-openai")
        ),
        _ => false,
    }
}

fn materialize_codex_plan(
    upstream_path: &str,
    original_body: &Bytes,
    body: &mut Bytes,
    prompt_cache_key: Option<&str>,
    codex_fast_mode: bool,
) -> Result<bool, String> {
    let translated = compat::openai_to_codex_with_cache_key(original_body, prompt_cache_key)
        .map_err(|e| e.to_string())?;
    *body = Bytes::from(translated.body);
    Ok(codex_fast_mode && apply_codex_fast_mode_body(upstream_path, body))
}

/// Proxy-wide ChatGPT fast mode.
///
/// Injected here rather than inside the compatibility translators: the native
/// `/v1/responses` passthrough assembles no body of its own, and the translated
/// chat-completions and Anthropic paths deliberately rebuild the upstream
/// document from an allow list, which is why a client-sent tier never survives
/// them. Both land on `CODEX_PATH`, so one post-build step covers every
/// codex-bound request.
///
/// Only the Responses surface accepts this field — `/responses/compact` and
/// `/alpha/search` are different upstream paths and stay untouched.
fn apply_codex_fast_mode_body(upstream_path: &str, body: &mut Bytes) -> bool {
    if upstream_path != compat::CODEX_PATH {
        return false;
    }
    let Ok(mut document) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let Some(object) = document.as_object_mut() else {
        return false;
    };
    object.insert(
        "service_tier".to_string(),
        serde_json::Value::String("priority".to_string()),
    );
    let Ok(encoded) = serde_json::to_vec(&document) else {
        return false;
    };
    *body = Bytes::from(encoded);
    true
}

fn apply_codex_fast_mode(plan: &mut RelayPlan) -> bool {
    apply_codex_fast_mode_body(&plan.upstream_path, &mut plan.body)
}

#[allow(clippy::too_many_arguments)]
fn materialize_anthropic_plan(
    mode: RelayMode,
    upstream_path: &str,
    original_body: &Bytes,
    body: &mut Bytes,
    client_stream: &mut bool,
    include_usage: &mut bool,
    openai_body: &mut Option<serde_json::Value>,
    prompt_cache_key: Option<&str>,
    codex_fast_mode: bool,
) -> Result<bool, String> {
    if mode != RelayMode::Anthropic || openai_body.is_some() {
        return Ok(false);
    }
    let anthropic: serde_json::Value = serde_json::from_slice(original_body)
        .map_err(|e| format!("invalid anthropic request: {e}"))?;
    let openai = compat::anthropic_to_openai(&anthropic)?;
    let openai_bytes = Bytes::from(openai.to_string());
    let translated = compat::openai_to_codex_with_cache_key(&openai_bytes, prompt_cache_key)
        .map_err(|e| e.to_string())?;
    *body = Bytes::from(translated.body);
    *client_stream = translated.stream;
    *include_usage = translated.include_usage;
    *openai_body = Some(openai);
    Ok(codex_fast_mode && apply_codex_fast_mode_body(upstream_path, body))
}

fn reply_shape(mode: RelayMode) -> compat::ReplyShape {
    match mode {
        RelayMode::GeminiNative => compat::ReplyShape::Gemini,
        RelayMode::LegacyCompletions => compat::ReplyShape::TextCompletion,
        RelayMode::Responses => compat::ReplyShape::Responses,
        _ => compat::ReplyShape::Chat,
    }
}

fn member_matches_api_key_binding(
    member: &AccountMember,
    binding: Option<&crate::management::settings::ApiKeyBinding>,
) -> bool {
    let Some(binding) = binding else {
        return true;
    };
    binding
        .account
        .as_deref()
        .is_none_or(|account| member.id() == account)
        && binding
            .provider
            .as_deref()
            .is_none_or(|provider| member.provider_name() == provider)
}

fn member_provider_id(member: &AccountMember) -> Option<ProviderId> {
    let id = match member.kind() {
        crate::account::ProviderKind::Codex => ProviderId::codex(),
        crate::account::ProviderKind::Antigravity => ProviderId::antigravity(),
        crate::account::ProviderKind::Claude => ProviderId::claude(),
        crate::account::ProviderKind::Cursor => ProviderId::cursor(),
        crate::account::ProviderKind::Kiro => ProviderId::kiro(),
        crate::account::ProviderKind::Vertex => ProviderId::vertex(),
        crate::account::ProviderKind::Devin => ProviderId::devin(),
        crate::account::ProviderKind::OpenCode => ProviderId::opencode(),
        crate::account::ProviderKind::Generic => {
            ProviderId::canonical(member.provider_name()).ok()?
        }
    };
    Some(id)
}

fn account_declares_binding_model(
    pool: &crate::state::PoolSnapshot,
    member: &AccountMember,
    requested_model: &str,
    canonical_model: &str,
    provider: &ResolvedProviderClass,
) -> bool {
    if !member.permits_claude_lane(canonical_model) {
        return false;
    }
    let unsupported = member
        .unsupported_models
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !unsupported.is_empty() {
        // An exclusion recorded for the base model covers every thinking level of
        // it: the level is an option, not a different model upstream.
        let base = |id: &str| -> String {
            compat::request::parse_model_suffix(id)
                .map(|(base, _)| base.to_string())
                .unwrap_or_else(|_| id.to_string())
        };
        let candidates = [
            requested_model.to_string(),
            canonical_model.to_string(),
            provider.upstream_model.clone(),
            base(requested_model),
            base(canonical_model),
            base(&provider.upstream_model),
        ];
        if unsupported
            .iter()
            .any(|model| candidates.iter().any(|candidate| candidate == model))
        {
            return false;
        }
    }
    drop(unsupported);

    if member.kind() == crate::account::ProviderKind::Devin {
        return pool.is_devin_model_eligible(member.id(), requested_model)
            || pool.is_devin_model_eligible(member.id(), canonical_model)
            || pool.is_devin_model_eligible(member.id(), &provider.upstream_model);
    }

    if member.kind() == crate::account::ProviderKind::Antigravity {
        if pool
            .account_permissions(member.id())
            .is_some_and(|p| p.antigravity_models.is_none())
        {
            return provider.binding.source != mahoquot_registry::CatalogSource::Discovered;
        }
        return pool.is_antigravity_model_eligible(member.id(), &provider.upstream_model);
    }

    member.generic_supports_any_model(&[requested_model, canonical_model, &provider.upstream_model])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPrefix {
    Anthropic,
    Nekos,
}

pub fn parse_model_prefix(model: &str) -> (Option<ModelPrefix>, &str) {
    if let Some(stripped) = model
        .strip_prefix("anthropic-")
        .or_else(|| model.strip_prefix("anthropic/"))
    {
        (Some(ModelPrefix::Anthropic), stripped)
    } else if let Some(stripped) = model
        .strip_prefix("nekos-")
        .or_else(|| model.strip_prefix("nekos/"))
    {
        (Some(ModelPrefix::Nekos), stripped)
    } else {
        (None, model)
    }
}

/// Thinking levels a client may append with a dash instead of the parenthesised
/// suffix the translator understands, longest first so `-extra-low` wins over
/// `-low`.
const DASH_LEVELS: [&str; 5] = ["-extra-low", "-xhigh", "-medium", "-high", "-low"];

/// The registered model behind a dash level suffix, or `None` when the name is
/// not a level variant.
///
/// The registry wins: models that genuinely end in a level word
/// (`gemini-4-hydrogen-high`) are already registered under that exact id and
/// never reach here, so only real level variants are rewritten.
fn dash_level_base<'a>(pool: &crate::state::PoolSnapshot, model: &'a str) -> Option<&'a str> {
    DASH_LEVELS.iter().find_map(|suffix| {
        let base = model.strip_suffix(suffix)?;
        let id = mahoquot_registry::ModelId::new(base).ok()?;
        pool.registry.models().contains_key(&id).then_some(base)
    })
}

pub(crate) fn resolve_model(
    pool: &crate::state::PoolSnapshot,
    requested_model: &str,
) -> Result<mahoquot_registry::ResolvedModel, mahoquot_registry::RegistryError> {
    let (_, base_model) = parse_model_prefix(requested_model);
    let base_id = mahoquot_registry::ModelId::new(base_model)?;
    if pool.registry.aliases().contains_key(&base_id) {
        return pool.registry.resolve(base_model);
    }
    let resolved_model_id = if pool.registry.models().contains_key(&base_id) {
        base_model
    } else if let Some(base) = dash_level_base(pool, base_model) {
        base
    } else if base_model.starts_with("claude-") {
        let mut dated_models = pool.registry.models().keys().filter(|id| {
            id.as_str()
                .strip_prefix(base_model)
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        });
        match (dated_models.next(), dated_models.next()) {
            (Some(target), None) => target.as_str(),
            _ => base_model,
        }
    } else {
        base_model
    };
    let canonical_id = mahoquot_registry::ModelId::new(resolved_model_id)?;
    if pool
        .registry
        .exclusions()
        .contains(&mahoquot_registry::ModelExclusionRule {
            model_id: canonical_id.clone(),
            provider_id: None,
        })
    {
        return Err(mahoquot_registry::RegistryError::ModelExcluded {
            model_id: canonical_id,
        });
    }
    if resolved_model_id.starts_with("claude-")
        && !pool.registry.models().contains_key(&canonical_id)
    {
        if pool
            .registry
            .exclusions()
            .contains(&mahoquot_registry::ModelExclusionRule {
                model_id: canonical_id.clone(),
                provider_id: Some(ProviderId::claude()),
            })
        {
            return Err(mahoquot_registry::RegistryError::UnknownModel(canonical_id));
        }
        Ok(mahoquot_registry::ResolvedModel {
            canonical_id,
            descriptor: None,
            eligible_bindings: vec![mahoquot_registry::ProviderBinding::new(
                mahoquot_registry::ProviderId::claude(),
                mahoquot_registry::ProviderPolicy::Closed,
                mahoquot_registry::CatalogSource::EmbeddedFallback,
            )],
            effective_capabilities: std::collections::BTreeSet::new(),
            source: mahoquot_registry::CatalogSource::EmbeddedFallback,
        })
    } else {
        pool.registry.resolve(resolved_model_id)
    }
}

fn resolve_route(
    pool: &crate::state::PoolSnapshot,
    requested_model: Option<&str>,
    required_capability: Option<ModelCapability>,
) -> Result<Option<ResolvedRoute>, mahoquot_registry::RegistryError> {
    let Some(requested_model) = requested_model else {
        return Ok(None);
    };
    let resolved = resolve_model(pool, requested_model)?;
    let provider_classes = resolved
        .eligible_bindings
        .into_iter()
        .filter(|binding| {
            required_capability
                .as_ref()
                .is_none_or(|capability| binding.capabilities.contains(capability))
        })
        .filter_map(|binding| {
            let loaded = pool
                .members
                .iter()
                .any(|member| member_provider_id(member).as_ref() == Some(&binding.provider_id));
            loaded.then(|| ResolvedProviderClass {
                upstream_model: binding
                    .effective_upstream_id(&resolved.canonical_id)
                    .to_string(),
                binding,
            })
        })
        .collect();

    Ok(Some(ResolvedRoute {
        canonical_model: resolved.canonical_id.to_string(),
        capabilities: resolved.effective_capabilities,
        provider_classes,
    }))
}

fn claude_account_permitted(member: &AccountMember, state: &AppState) -> bool {
    if !is_claude_member(member) {
        return true;
    }
    let settings = state.settings.current();
    if settings.claude_suspected_accounts.contains_key(member.id())
        || state.claude_quarantine.contains(member.id())
        || state.claude_egress_invalid(member)
    {
        return false;
    }
    if member.relay_api_key().is_some() {
        return !state
            .claude_budgets
            .is_over(&settings.claude_api_key_budgets, member.id());
    }
    settings.claude_route_mode != crate::management::settings::ClaudeRouteMode::ApiKeyOnly
}

fn is_claude_oauth(member: &AccountMember) -> bool {
    member.kind() == crate::account::ProviderKind::Claude
        && !member.is_nekos_relay()
        && member.relay_api_key().is_none()
}

fn claude_quota_unavailable(member: &AccountMember, state: &AppState, now_unix: i64) -> bool {
    member.kind() == crate::account::ProviderKind::Claude
        && (member
            .usage_snapshot()
            .is_claude_included_quota_exhausted(now_unix)
            || crate::claude_quota_reserve::is_held_by_reserve(
                member,
                &state.settings.current().claude_quota_reserves,
                now_unix,
            ))
}

/// A Claude bound cooldown at most this long holds the session (429) rather
/// than moving it to an account without its prompt cache.
const BOUND_COOLDOWN_HOLD_MS: i64 = 120_000;

fn route_serves_claude(route: Option<&ResolvedRoute>) -> bool {
    route.is_none_or(|route| {
        !route.canonical_model.ends_with("-api")
            && route
                .provider_classes
                .iter()
                .any(|p| p.binding.provider_id == mahoquot_registry::ProviderId::claude())
    })
}

enum BoundMember {
    Eligible,
    ShortCooldown { retry_after_secs: i64 },
    Unusable,
}

/// Where the durable binding stands for this request. The bound account must
/// be a Claude OAuth member that passes this request's model and key scope;
/// a plain-429 cooldown ending within two minutes holds the session.
#[allow(clippy::too_many_arguments)]
fn bound_member_state(
    pool: &crate::state::PoolSnapshot,
    route: Option<&ResolvedRoute>,
    requested_model: Option<&str>,
    bound_id: &str,
    eligible: &[usize],
    api_key_binding: Option<&crate::management::settings::ApiKeyBinding>,
    scoped_key: Option<&crate::management::settings::ScopedApiKey>,
    state: &AppState,
    now_ms: i64,
) -> BoundMember {
    let Some(index) = pool.members.iter().position(|m| m.id() == bound_id) else {
        return BoundMember::Unusable;
    };
    let member = &pool.members[index];
    if !is_claude_oauth(member) {
        return BoundMember::Unusable;
    }
    if eligible.contains(&index) {
        return BoundMember::Eligible;
    }
    let Health::Cooldown { until_unix_ms } = member.health() else {
        return BoundMember::Unusable;
    };
    let remaining_ms = until_unix_ms - now_ms;
    if remaining_ms <= 0 || remaining_ms > BOUND_COOLDOWN_HOLD_MS {
        return BoundMember::Unusable;
    }
    // Same request filters, health aside: the binding counts only if the
    // account would serve this request once its cooldown ends.
    if !member_matches_api_key_binding(member, api_key_binding)
        || !crate::models_route::member_matches_scope(member, scoped_key)
        || !claude_account_permitted(member, state)
        || claude_quota_unavailable(member, state, now_ms / 1000)
    {
        return BoundMember::Unusable;
    }
    if let Some(route) = route {
        let model = requested_model.unwrap_or(&route.canonical_model);
        let declared = route.provider_classes.iter().any(|provider| {
            member_provider_id(member).as_ref() == Some(&provider.binding.provider_id)
                && account_declares_binding_model(
                    pool,
                    member,
                    model,
                    &route.canonical_model,
                    provider,
                )
        });
        if !declared || !member.group_available(&route.canonical_model, until_unix_ms) {
            return BoundMember::Unusable;
        }
    }
    BoundMember::ShortCooldown {
        retry_after_secs: (remaining_ms + 999) / 1000,
    }
}

fn eligible_indices(
    pool: &crate::state::PoolSnapshot,
    route: Option<&ResolvedRoute>,
    requested_model: Option<&str>,
    now_ms: i64,
    api_key_binding: Option<&crate::management::settings::ApiKeyBinding>,
    scoped_key: Option<&crate::management::settings::ScopedApiKey>,
    state: &AppState,
) -> Vec<usize> {
    let scheduler = state.scheduler.snapshot();
    let scheduler_fail_open = scheduler.enabled && scheduler.fail_open;
    let Some(route) = route else {
        let now_unix = now_ms / 1000;
        return pool
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| claude_account_permitted(member, state))
            .filter(|(_, member)| member.health().is_available(now_ms))
            .filter(|(_, member)| state.scheduler.permits(member.id()))
            .filter(|(_, member)| member_matches_api_key_binding(member, api_key_binding))
            .filter(|(_, member)| crate::models_route::member_matches_scope(member, scoped_key))
            .filter(|(_, member)| {
                if member.kind() == crate::account::ProviderKind::Codex {
                    let usage = member.usage_snapshot();
                    if usage.is_codex_hard_limit_reached() {
                        return false;
                    }
                    let credit_enabled = state
                        .settings
                        .current()
                        .is_codex_account_credit_enabled(member.id());
                    if !credit_enabled
                        && !scheduler_fail_open
                        && usage.is_codex_included_quota_exhausted(None, now_unix)
                    {
                        return false;
                    }
                }
                // A spent Claude subscription answers a streaming request with
                // `200 OK` plus an SSE `error` frame, so the 429 path below
                // never sees it. Eligibility is the last point at which the
                // pool can still route around the account.
                if claude_quota_unavailable(member, state, now_unix) {
                    return false;
                }
                true
            })
            .map(|(index, _)| index)
            .collect();
    };
    let requested_model = requested_model.unwrap_or(&route.canonical_model);
    let (prefix, _) = parse_model_prefix(requested_model);
    let canonical_model = route.canonical_model.as_str();
    // Candidates are ranked by their provider class's registry priority, stably,
    // so equal priorities keep pool order.
    //
    // This restores the pre-`37a32a4` ordering, where the priority-sorted
    // `route.provider_classes` walk decided which binding came first. Note the
    // scope: the order decides selection for FillFirst (first eligible wins, so
    // the top-priority binding always takes the request) and it breaks sequence
    // ties for StrictRoundRobin. Under round-robin a second session can still
    // land on a lower-priority account that has not been served yet — priority
    // orders the candidate list, it does not override the rotation. That is the
    // same behaviour the pre-regression code had.
    let mut ranked: Vec<(usize, i32)> = Vec::new();
    for (index, member) in pool.members.iter().enumerate() {
        if !claude_account_permitted(member, state) {
            continue;
        }
        if !member.health().is_available(now_ms) {
            continue;
        }
        if !state.scheduler.permits(member.id()) {
            continue;
        }
        if !member_matches_api_key_binding(member, api_key_binding) {
            continue;
        }
        if !crate::models_route::member_matches_scope(member, scoped_key) {
            continue;
        }
        if member.kind() == crate::account::ProviderKind::Codex {
            let usage = member.usage_snapshot();
            if usage.is_codex_hard_limit_reached() {
                continue;
            }
            let credit_enabled = state
                .settings
                .current()
                .is_codex_account_credit_enabled(member.id());
            if !credit_enabled
                && !scheduler_fail_open
                && usage.is_codex_included_quota_exhausted(Some(canonical_model), now_ms / 1000)
            {
                continue;
            }
        }
        // A spent Claude subscription answers a streaming request with
        // `200 OK` plus an SSE `error` frame, so the 429 path never sees it.
        if claude_quota_unavailable(member, state, now_ms / 1000) {
            continue;
        }
        match prefix {
            Some(ModelPrefix::Anthropic) => {
                if member.kind() != crate::account::ProviderKind::Claude || member.is_nekos_relay()
                {
                    continue;
                }
            }
            Some(ModelPrefix::Nekos) => {
                if member.kind() != crate::account::ProviderKind::Claude || !member.is_nekos_relay()
                {
                    continue;
                }
            }
            // A bare `claude-*` id is the subscription lane: the nekos/ccapi relay
            // is reachable only through the explicit `nekos-` prefix.
            None => {
                if member.kind() == crate::account::ProviderKind::Claude && member.is_nekos_relay()
                {
                    continue;
                }
            }
        }
        // A quota group benched by its own 429 (Antigravity gemini vs 3p)
        // excludes only the models that bill against it.
        if !member.group_available(canonical_model, now_ms) {
            continue;
        }
        let Some(provider) = route.provider_classes.iter().find(|provider| {
            member_provider_id(member).as_ref() == Some(&provider.binding.provider_id)
        }) else {
            continue;
        };
        if !account_declares_binding_model(
            pool,
            member,
            requested_model,
            &route.canonical_model,
            provider,
        ) {
            continue;
        }
        ranked.push((index, provider.binding.priority));
    }
    // Stable: equal priorities retain pool order.
    ranked.sort_by_key(|item| std::cmp::Reverse(item.1));
    let mut ordered: Vec<usize> = ranked.into_iter().map(|(index, _)| index).collect();
    let settings = state.settings.current();
    if settings.claude_route_mode
        == crate::management::settings::ClaudeRouteMode::ApiKeyFirst
    {
        prefer_claude_api_keys(&mut ordered, &pool.members);
    }
    let ranks = state.claude_reset_order.ranks(&pool.members, now_ms / 1000);
    crate::claude_reset_order::reorder_claude_slots_with_reserves(
        &mut ordered,
        &pool.members,
        &ranks,
        &settings.claude_quota_reserves,
        now_ms / 1000,
    );
    ordered
}

fn is_claude_api_key(member: &AccountMember) -> bool {
    member.kind() == crate::account::ProviderKind::Claude
        && !member.is_nekos_relay()
        && member.relay_api_key().is_some()
}

/// Within the slots Claude members occupy, move API-key members ahead of
/// OAuth members, stable inside each group. Other providers keep their slots.
fn prefer_claude_api_keys(ordered: &mut [usize], members: &[Arc<AccountMember>]) {
    let slots: Vec<usize> = ordered
        .iter()
        .enumerate()
        .filter(|(_, index)| {
            members
                .get(**index)
                .is_some_and(|m| is_claude_oauth(m) || is_claude_api_key(m))
        })
        .map(|(slot, _)| slot)
        .collect();
    let mut claude: Vec<usize> = slots.iter().map(|slot| ordered[*slot]).collect();
    claude.sort_by_key(|index| !is_claude_api_key(&members[*index]));
    for (slot, index) in slots.into_iter().zip(claude) {
        ordered[slot] = index;
    }
}

/// The model name a request for `model` is routed under, after the same
/// dash-level and `-thinking` rewrites `handle_relay` applies to the body.
fn routed_model_name(pool: &crate::state::PoolSnapshot, model: &str) -> String {
    normalize_model_name_for_routing(model, pool).into_owned()
}

pub(crate) fn eligible_account_ids_for_model(
    state: &AppState,
    model: &str,
    now_ms: i64,
) -> Vec<String> {
    let pool = state.pool.load_full();
    // Judge the name the relay will actually route: a dash level or a
    // `-thinking` variant is rewritten to its base before routing, and an
    // account excluded for the base must not keep the variant advertised.
    // The level is an option, not part of the model an account serves.
    let routed = routed_model_name(&pool, model);
    let model = compat::request::parse_model_suffix(&routed)
        .map(|(base, _)| base)
        .unwrap_or(routed.as_str());
    let Ok(Some(route)) = resolve_route(&pool, Some(model), None) else {
        return Vec::new();
    };
    eligible_indices(&pool, Some(&route), Some(model), now_ms, None, None, state)
        .into_iter()
        .filter_map(|index| pool.members.get(index).map(|member| member.id.clone()))
        .collect()
}

pub(crate) fn filter_eligible_models(
    state: &AppState,
    pool: &crate::state::PoolSnapshot,
    models: &mut Vec<crate::models_route::ModelEntry>,
    removed: &std::collections::HashSet<String>,
    now_ms: i64,
) {
    let now_unix = now_ms / 1000;
    let settings = state.settings.current();
    let scheduler = state.scheduler.snapshot();
    let scheduler_fail_open = scheduler.enabled && scheduler.fail_open;

    struct ModelCheckCandidate<'a> {
        member: &'a AccountMember,
        provider_id: Option<ProviderId>,
        is_claude: bool,
        is_nekos_relay: bool,
        codex_usage: Option<crate::usage::AccountUsage>,
    }

    let candidates: Vec<ModelCheckCandidate<'_>> = pool
        .members
        .iter()
        .filter_map(|member| {
            if !claude_account_permitted(member, state)
                || !member.health().is_available(now_ms)
                || !state.scheduler.permits(member.id())
            {
                return None;
            }
            let kind = member.kind();
            let codex_usage = if kind == crate::account::ProviderKind::Codex {
                let usage = member.usage_snapshot();
                if usage.is_codex_hard_limit_reached() {
                    return None;
                }
                let credit_enabled = settings.is_codex_account_credit_enabled(member.id());
                (!credit_enabled && !scheduler_fail_open).then_some(usage)
            } else {
                None
            };
            let is_claude = kind == crate::account::ProviderKind::Claude;
            if is_claude
                && (member
                    .usage_snapshot()
                    .is_claude_included_quota_exhausted(now_unix)
                    || crate::claude_quota_reserve::is_held_by_reserve(
                        member,
                        &settings.claude_quota_reserves,
                        now_unix,
                    ))
            {
                return None;
            }
            Some(ModelCheckCandidate {
                member: member.as_ref(),
                provider_id: member_provider_id(member),
                is_claude,
                is_nekos_relay: is_claude && member.is_nekos_relay(),
                codex_usage,
            })
        })
        .collect();

    models.retain(|entry| {
        if removed.contains(&entry.id) || candidates.is_empty() {
            return false;
        }
        let routed = normalize_model_name_for_routing(&entry.id, pool);
        let model = compat::request::parse_model_suffix(&routed)
            .map(|(base, _)| base)
            .unwrap_or(routed.as_ref());
        let Ok(Some(route)) = resolve_route(pool, Some(model), None) else {
            return false;
        };
        let (prefix, _) = parse_model_prefix(model);
        let canonical_model = route.canonical_model.as_str();
        candidates.iter().any(|cand| {
            if let Some(ref usage) = cand.codex_usage {
                if usage.is_codex_included_quota_exhausted(Some(canonical_model), now_unix) {
                    return false;
                }
            }
            match prefix {
                Some(ModelPrefix::Anthropic) => {
                    if !cand.is_claude || cand.is_nekos_relay {
                        return false;
                    }
                }
                Some(ModelPrefix::Nekos) => {
                    if !cand.is_claude || !cand.is_nekos_relay {
                        return false;
                    }
                }
                None => {
                    if cand.is_claude && cand.is_nekos_relay {
                        return false;
                    }
                }
            }
            if !cand.member.group_available(canonical_model, now_ms) {
                return false;
            }
            let Some(provider) = route
                .provider_classes
                .iter()
                .find(|provider| cand.provider_id.as_ref() == Some(&provider.binding.provider_id))
            else {
                return false;
            };
            account_declares_binding_model(pool, cand.member, model, canonical_model, provider)
        })
    });
}

fn select_index(
    state: &AppState,
    pool: &crate::state::PoolSnapshot,
    hint: &SessionHint,
    eligible: &[usize],
    exclude: &[usize],
) -> Option<usize> {
    let bound_member_provider = hint
        .affinity_key
        .as_deref()
        .and_then(|key| state.router.bound_affinity_member(key))
        .and_then(|bound_id| {
            eligible
                .iter()
                .copied()
                .find(|&idx| {
                    !exclude.contains(&idx)
                        && pool.members.get(idx).map(|m| m.id()) == Some(&bound_id)
                })
                .and_then(|idx| member_provider_id(pool.members.get(idx)?))
        });

    if bound_member_provider.is_none() {
        let mut candidates: Vec<Arc<dyn PoolMember>> = Vec::with_capacity(eligible.len());
        let mut origin: Vec<usize> = Vec::with_capacity(eligible.len());
        for &index in eligible {
            if exclude.contains(&index) {
                continue;
            }
            let member = pool.members.get(index)?;
            candidates.push(member.clone());
            origin.push(index);
        }
        return state
            .router
            .select(&candidates, hint)
            .and_then(|idx| origin.get(idx).copied());
    }

    // If there is an active session affinity key pointing to an eligible, non-excluded
    // member, select that member's provider group first so session affinity survives across turns.
    let target_provider = bound_member_provider.or_else(|| {
        let first_index = eligible
            .iter()
            .copied()
            .find(|index| !exclude.contains(index))?;
        member_provider_id(pool.members.get(first_index)?)
    })?;

    let mut candidates: Vec<Arc<dyn PoolMember>> = Vec::with_capacity(eligible.len());
    let mut origin: Vec<usize> = Vec::with_capacity(eligible.len());
    for &index in eligible {
        if exclude.contains(&index) {
            continue;
        }
        let member = pool.members.get(index)?;
        if member_provider_id(member).as_ref() != Some(&target_provider) {
            continue;
        }
        candidates.push(member.clone());
        origin.push(index);
    }
    state
        .router
        .select(&candidates, hint)
        .and_then(|idx| origin.get(idx).copied())
}

fn provider_for_member<'a>(
    route: &'a ResolvedRoute,
    member: &AccountMember,
) -> Option<&'a ResolvedProviderClass> {
    let provider_id = member_provider_id(member)?;
    route
        .provider_classes
        .iter()
        .find(|provider| provider.binding.provider_id == provider_id)
}

/// Codex and Claude both report quota state on every response, under different
/// header families; antigravity sends none on the relay path and is polled
/// separately, so its accounts stay "unknown" rather than being reported as
/// having full quota.
pub(crate) fn usage_header_prefix(kind: crate::account::ProviderKind) -> Option<&'static str> {
    match kind {
        crate::account::ProviderKind::Codex => Some("x-codex-"),
        crate::account::ProviderKind::Claude => Some("anthropic-ratelimit-"),
        _ => None,
    }
}

fn capture_usage(member: &AccountMember, headers: &HeaderMap) {
    let Some(prefix) = usage_header_prefix(member.kind()) else {
        return;
    };
    let map: std::collections::HashMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            let name = k.as_str();
            if !name.starts_with(prefix) {
                return None;
            }
            Some((name.to_string(), v.to_str().ok()?.to_string()))
        })
        .collect();
    if map.is_empty() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let usage = match member.kind() {
        crate::account::ProviderKind::Claude => parse_claude_headers(&map, now),
        crate::account::ProviderKind::Devin => crate::usage::AccountUsage::default(),
        crate::account::ProviderKind::OpenCode => crate::usage::AccountUsage::default(),
        _ => parse_codex_headers(&map, now),
    };
    if usage.observed_at_unix.is_some() {
        member.update_usage_from_headers(usage);
    }
}

#[cfg(test)]
mod cline_deadline_tests {
    use super::{
        bench_cline_cap, cline_402_fallback, resolve_cline_deadline, CLINE_CREDIT_BACKOFF_SECS,
        MAX_COOLDOWN_SECS,
    };
    use crate::cline_usage::{ClineDailyTracker, DAY_SECS};

    /// Upstream's billed name differs from what the client asked for: the
    /// trailing date suffix used to resolve to a second group key, so the bench
    /// landed where routing never looked and the account was re-selected on the
    /// very next request. Both spellings must now share one key.
    #[test]
    fn a_cap_benches_the_requested_model_not_just_upstreams_name() {
        let requested = "deepseek/deepseek-v4-flash";
        let billed = "deepseek/deepseek-v4-flash-0731";
        // The dated id upstream echoes back must not create a second key.
        assert_eq!(
            crate::account::model_quota_group("cline", requested),
            crate::account::model_quota_group("cline", billed),
            "a dated upstream id must share the requested model's group"
        );
        // Display state never gates the *bench*: a persisted cap must be
        // restorable for every model, tracked or not.

        let state = cline_state("cap-key-mismatch");
        let pool = state.pool.load_full();
        let member = pool.members[0].clone();
        assert_eq!(member.provider_name(), "cline");

        let now_ms = 1_900_000_000_000_i64;
        let deadline_ms = now_ms + 3_600_000; // an hour out: still in force
        bench_cline_cap(&member, billed, Some(requested), deadline_ms);

        // Routing asks about the requested name: it must be benched.
        assert!(
            !member.group_available(requested, now_ms),
            "routing must not select a cap-benched account"
        );
        // ...and upstream's own name stays benched too.
        assert!(!member.group_available(billed, now_ms));
        // The sibling lane is untouched: only the exhausted family benches.
        assert!(member.group_available("cline-free/deepseek-v4.1-flash", now_ms));
    }

    fn cline_state(tag: &str) -> crate::state::AppState {
        let auth_dir = std::env::temp_dir().join(format!(
            "mahoquot-cline-cap-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        let cred = serde_json::json!({
            "type": "generic",
            "identity_slug": "cline-account",
            "provider": "cline",
            "label": "Cline",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture-cline",
        })
        .to_string();
        std::fs::write(auth_dir.join("generic-cline.json"), cred).expect("write cline");
        let config = crate::config::GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..crate::config::GatewayConfig::default()
        };
        crate::state::AppState::new(&config).expect("state")
    }

    // Far enough ahead that every deadline below is still in the future when
    // the suite runs, so `estimated_reset_unix` reports the override.
    const NOW: i64 = 1_900_000_000;

    #[test]
    fn clamped_reading_never_walks_a_known_deadline_forward() {
        let now = NOW;
        let tracker = ClineDailyTracker::with_config(1);
        // First observation anchors the window: nothing is known yet.
        let anchor = resolve_cline_deadline(Some(&tracker), now, MAX_COOLDOWN_SECS);
        assert_eq!(anchor, now + MAX_COOLDOWN_SECS);
        tracker.on_cap_429(anchor);

        // Repeats must hold the anchored deadline instead of re-deriving
        // `now + 24h` from the ceiling, which is what slid every account's
        // reset forward and batched the whole pool onto one timestamp.
        for offset in [60_i64, 300, 900, 3_600] {
            assert_eq!(
                resolve_cline_deadline(Some(&tracker), now + offset, MAX_COOLDOWN_SECS),
                anchor,
                "repeat at +{offset}s must not move the deadline"
            );
        }
    }

    #[test]
    fn precise_reading_still_reanchors() {
        let now = NOW;
        let tracker = ClineDailyTracker::with_config(1);
        tracker.on_cap_429(now + DAY_SECS);

        // A real measurement below the ceiling is information, not a guess:
        // it must win over the stale anchor (upstream shortened the window).
        assert_eq!(
            resolve_cline_deadline(Some(&tracker), now, MAX_COOLDOWN_SECS - 1),
            now + MAX_COOLDOWN_SECS - 1
        );
    }

    #[test]
    fn expired_deadline_reanchors_from_now() {
        let now = NOW;
        let tracker = ClineDailyTracker::with_config(1);
        // Anchor a window that has already lapsed: its reset is in the past,
        // so there is no live deadline to preserve.
        tracker.anchor_window(now - DAY_SECS - 100);
        assert!(tracker.estimated_reset_unix() < now);

        assert_eq!(
            resolve_cline_deadline(Some(&tracker), now, MAX_COOLDOWN_SECS),
            now + MAX_COOLDOWN_SECS
        );
        // No tracker at all behaves the same way.
        assert_eq!(
            resolve_cline_deadline(None, now, MAX_COOLDOWN_SECS),
            now + MAX_COOLDOWN_SECS
        );
    }

    #[test]
    fn a_402_without_a_reset_benches_for_the_credit_backoff() {
        let body = br#"{"error":{"code":"insufficient_credits","message":"Insufficient balance. Your Cline Credits balance is $-0.01","current_balance":-0.006066,"total_spent":0,"total_promotions":0}}"#;
        let (model, secs) = cline_402_fallback(body, "z-ai/glm-5.3-flash".to_string());

        assert_eq!(model, "z-ai/glm-5.3-flash");
        assert_eq!(secs, CLINE_CREDIT_BACKOFF_SECS);
        assert!(
            secs < DAY_SECS,
            "a credit balance does not refill daily, so it must not be benched for a day"
        );
    }

    #[test]
    fn a_stale_daily_reset_does_not_extend_a_402_backoff() {
        let now = NOW;
        let body = br#"{"error":{"code":"insufficient_credits","message":"Insufficient balance"}}"#;
        let (model, secs) = cline_402_fallback(body, "z-ai/glm-5.3-flash".to_string());

        let tracker = ClineDailyTracker::with_config(1);
        tracker.on_cap_429(now + DAY_SECS);

        assert_eq!(
            resolve_cline_deadline(Some(&tracker), now, secs),
            now + CLINE_CREDIT_BACKOFF_SECS,
            "a leftover daily override must not stretch the backoff back out to a day"
        );
        assert_eq!(model, "z-ai/glm-5.3-flash");
    }

    #[test]
    fn an_upstream_daily_limit_still_reports_its_own_reset() {
        let body = br#"{"error":{"message":"Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 6h 30m"}}"#;
        let (_, secs) = cline_402_fallback(body, "z-ai/glm-5.3-flash".to_string());

        assert_eq!(secs, 6 * 3600 + 30 * 60);
    }
}

#[cfg(test)]
mod usage_capture_tests {

    #[test]
    fn cooldown_deadline_clamps_hostile_retry_after() {
        use super::{cooldown_deadline_ms, MAX_COOLDOWN_SECS};
        let now = 1_000_000_i64;
        // A negative header must not put the deadline in the past: that would
        // mean no cooldown at all, since Health::Cooldown compares
        // until_unix_ms <= now (types/src/lib.rs:28).
        assert_eq!(cooldown_deadline_ms(now, -1), now);
        assert_eq!(cooldown_deadline_ms(now, i64::MIN), now);
        // An absurd header must not bench the account effectively forever.
        assert_eq!(
            cooldown_deadline_ms(now, i64::MAX),
            now + MAX_COOLDOWN_SECS * 1000
        );
        // Ordinary values pass through.
        assert_eq!(cooldown_deadline_ms(now, 300), now + 300_000);
        assert_eq!(cooldown_deadline_ms(now, 0), now);
    }

    #[test]
    fn cooldown_retry_after_http_date_precedes_reset() {
        use super::parse_retry_after;
        // 2026-01-01T00:00:00Z; +10min in the three obsolete/current forms a
        // Retry-After date may take.
        let now_ms = 1_767_225_600_000_i64;
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 00:10:00 GMT", now_ms),
            Some(600)
        );
        assert_eq!(
            parse_retry_after("Thursday, 01-Jan-26 00:10:00 GMT", now_ms),
            Some(600)
        );
        assert_eq!(
            parse_retry_after("Thu Jan  1 00:10:00 2026", now_ms),
            Some(600)
        );
        // Integer seconds keep their existing meaning, and a past date means
        // no delay rather than a negative one.
        assert_eq!(parse_retry_after("120", now_ms), Some(120));
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 00:00:00 GMT", now_ms),
            Some(0)
        );
        // Garbage still falls through to the reset/default path.
        assert_eq!(parse_retry_after("soon", now_ms), None);
    }

    use super::usage_header_prefix;
    use crate::account::ProviderKind;

    #[test]
    fn claude_responses_are_scanned_for_subscription_quota_headers() {
        assert_eq!(
            usage_header_prefix(ProviderKind::Claude),
            Some("anthropic-ratelimit-")
        );
        assert_eq!(usage_header_prefix(ProviderKind::Codex), Some("x-codex-"));
        assert_eq!(usage_header_prefix(ProviderKind::Antigravity), None);
    }

    #[test]
    fn gated_frame_usage_matches_a_full_parse() {
        use super::{interactions_frame_usage, parse_interactions_usage};
        // (frame, expected input tokens; None when the frame reports no usage)
        let cases: [(&[u8], Option<u64>); 14] = [
            (
                br#"{"interaction":{"usage":{"input_tokens":7,"output_tokens":3}}}"#,
                Some(7),
            ),
            (br#"{"usage" : {"total_input_tokens":8}}"#, Some(8)),
            (br#"{"usage":null}"#, Some(0)),
            // The wrapper wins even when only the top level has usage.
            (br#"{"interaction":{},"usage":{"input_tokens":9}}"#, None),
            // JSON may escape any letter of the key, in either hex case.
            (br#"{"\u0075sage":{"input_tokens":11}}"#, Some(11)),
            (br#"{"usa\u0067e":{"input_tokens":12}}"#, Some(12)),
            (
                br#"{"\u0069nteraction":{"u\u0073\u0061g\u0065":{"input_tokens":13}}}"#,
                Some(13),
            ),
            // "usage" as generated text, not as a key.
            (br#"{"delta":{"type":"text","text":"usage"}}"#, None),
            (
                br#"{"delta":{"type":"text","text":"{\"usage\":{\"input_tokens\":5}}"}}"#,
                None,
            ),
            (br#"{"delta":{"usage":{"input_tokens":5}}}"#, None),
            (br#"{"delta":{"type":"text","text":"hi"}}"#, None),
            // Malformed frames are skipped.
            (br#"{"interaction":{"usage":{"input_tokens":7}"#, None),
            (br#"{"usage"#, None),
            (b"[DONE]", None),
        ];
        for (frame, expected) in cases {
            let name = String::from_utf8_lossy(frame);
            let gated = interactions_frame_usage(frame);
            assert_eq!(gated, parse_interactions_usage(frame), "{name}");
            assert_eq!(gated.map(|usage| usage.input_tokens), expected, "{name}");
        }
    }
}

async fn collect_antigravity_once(
    first: Bytes,
    stream: compat::UpstreamStream,
    session: compat::ProtocolSession,
    model: String,
    created: i64,
    shape: compat::ReplyShape,
) -> Result<serde_json::Value, String> {
    let mut decoder = match session.replay.clone() {
        Some(replay) => compat::gemini::GeminiDecoder::with_replay(replay),
        None => compat::gemini::GeminiDecoder::new(),
    };
    if let Some(names) = session.gemini_tool_names.clone() {
        decoder = decoder.with_tool_names(names);
    }
    let mut aggregator = compat::render::Aggregator::new(model.clone(), created);
    if let Some(replay) = session.replay {
        aggregator = aggregator.with_replay(replay);
    }
    let mut parser = compat::events::SseParser::default();
    let source = futures::stream::once(async { Ok(first) }).chain(stream);
    futures::pin_mut!(source);
    let mut total = 0usize;
    let mut usage = None;
    let mut signature = None;
    loop {
        let mut frames = Vec::new();
        let eof = match source.next().await {
            Some(chunk) => {
                let chunk = chunk.map_err(|error| error.to_string())?;
                if chunk.len() > MAX_BUFFERED_UPSTREAM_BYTES.saturating_sub(total) {
                    return Err("upstream response exceeds buffered byte limit".to_string());
                }
                total += chunk.len();
                parser
                    .push_raw_data(&chunk, &mut frames)
                    .map_err(|e| e.message().to_string())?;
                false
            }
            None => {
                parser
                    .finish_raw_data(&mut frames)
                    .map_err(|e| e.message().to_string())?;
                true
            }
        };
        let mut events = Vec::new();
        for frame in frames {
            decoder.decode(&frame, &mut events);
        }
        if eof {
            decoder.finish(&mut events);
        }
        for event in events {
            match &event {
                compat::events::CodexEvent::Failed { message } => return Err(message.clone()),
                compat::events::CodexEvent::Completed { usage: value } => usage = value.clone(),
                compat::events::CodexEvent::ReasoningSignature(value) => {
                    signature = Some(value.clone())
                }
                _ => {}
            }
            aggregator.push(event);
        }
        if eof {
            break;
        }
    }
    match shape {
        compat::ReplyShape::Chat => Ok(aggregator.into_completion()),
        compat::ReplyShape::TextCompletion => Ok(aggregator.into_text_completion()),
        compat::ReplyShape::Gemini => aggregator.into_gemini(),
        compat::ReplyShape::Responses => aggregator.into_responses(),
        compat::ReplyShape::Anthropic => {
            let chat = aggregator.into_completion();
            let message = &chat["choices"][0]["message"];
            let tools = message["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|tool| {
                    (
                        tool["id"].as_str().unwrap_or_default().to_string(),
                        tool["function"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        tool["function"]["arguments"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
                .collect::<Vec<_>>();
            Ok(compat::claude::messages_payload_full(
                &format!("msg_{created}"),
                &model,
                message["content"].as_str().unwrap_or_default(),
                &tools,
                chat["choices"][0]["finish_reason"]
                    .as_str()
                    .unwrap_or("stop"),
                usage.as_ref(),
                message["reasoning_content"].as_str(),
                signature.as_deref(),
            ))
        }
    }
}

pub fn connect_code_to_http_status(code: &str) -> StatusCode {
    match code {
        "canceled" => StatusCode::REQUEST_TIMEOUT,
        "invalid_argument" | "failed_precondition" | "out_of_range" => StatusCode::BAD_REQUEST,
        "deadline_exceeded" => StatusCode::GATEWAY_TIMEOUT,
        "not_found" => StatusCode::NOT_FOUND,
        "already_exists" | "aborted" => StatusCode::CONFLICT,
        "permission_denied" => StatusCode::FORBIDDEN,
        "resource_exhausted" => StatusCode::TOO_MANY_REQUESTS,
        "unimplemented" => StatusCode::NOT_IMPLEMENTED,
        "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "unauthenticated" => StatusCode::UNAUTHORIZED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn acquire_devin_first_frame(
    resp: reqwest::Response,
) -> Result<(Bytes, compat::UpstreamStream), String> {
    use futures::StreamExt;
    let mut stream: compat::UpstreamStream = Box::pin(resp.bytes_stream());

    // 1. Read chunks until we have at least 5 bytes for the Connect header.
    let mut header_buf = [0u8; 5];
    let mut header_len = 0;
    let mut first_chunk_rem: Option<Bytes> = None;

    while header_len < 5 {
        let chunk = match stream.next().await {
            Some(Ok(c)) => c,
            Some(Err(_)) => return Err("upstream connection error during preflight".to_string()),
            None => {
                return Err(
                    "connect stream ended with truncated header during preflight".to_string(),
                )
            }
        };

        if chunk.is_empty() {
            continue;
        }

        let needed = 5 - header_len;
        if chunk.len() >= needed {
            header_buf[header_len..5].copy_from_slice(&chunk[..needed]);
            let rem = chunk.slice(needed..);
            if !rem.is_empty() {
                first_chunk_rem = Some(rem);
            }
            break;
        } else {
            header_buf[header_len..header_len + chunk.len()].copy_from_slice(&chunk);
            header_len += chunk.len();
        }
    }

    let flags = header_buf[0];
    let payload_len = u32::from_be_bytes(header_buf[1..5].try_into().unwrap()) as usize;
    if payload_len > compat::devin::MAX_FRAME_SIZE {
        return Err(format!(
            "connect frame too large: {payload_len} bytes > {}",
            compat::devin::MAX_FRAME_SIZE
        ));
    }

    let required_frame_len = 5 + payload_len;

    // Buffer ONLY the first declared frame; preserve remainder as Bytes slices zero-copy
    let (first_frame_bytes, stream) = match first_chunk_rem {
        Some(rem) if rem.len() >= payload_len => {
            let mut frame_buf = bytes::BytesMut::with_capacity(required_frame_len);
            frame_buf.extend_from_slice(&header_buf);
            frame_buf.extend_from_slice(&rem[..payload_len]);
            let trailing = rem.slice(payload_len..);
            let s: compat::UpstreamStream = if trailing.is_empty() {
                stream
            } else {
                Box::pin(futures::stream::once(async move { Ok(trailing) }).chain(stream))
            };
            (frame_buf.freeze(), s)
        }
        Some(rem) => {
            let mut frame_buf = bytes::BytesMut::with_capacity(required_frame_len);
            frame_buf.extend_from_slice(&header_buf);
            frame_buf.extend_from_slice(&rem);
            let mut s = stream;
            while frame_buf.len() < required_frame_len {
                let chunk = match s.next().await {
                    Some(Ok(c)) => c,
                    Some(Err(_)) => {
                        return Err("upstream connection error during preflight".to_string())
                    }
                    None => {
                        return Err("connect stream ended with truncated frame during preflight"
                            .to_string())
                    }
                };
                let needed = required_frame_len - frame_buf.len();
                if chunk.len() <= needed {
                    frame_buf.extend_from_slice(&chunk);
                } else {
                    frame_buf.extend_from_slice(&chunk[..needed]);
                    let trailing = chunk.slice(needed..);
                    s = Box::pin(futures::stream::once(async move { Ok(trailing) }).chain(s));
                    break;
                }
            }
            (frame_buf.freeze(), s)
        }
        None => {
            let mut frame_buf = bytes::BytesMut::with_capacity(required_frame_len);
            frame_buf.extend_from_slice(&header_buf);
            let mut s = stream;
            while frame_buf.len() < required_frame_len {
                let chunk = match s.next().await {
                    Some(Ok(c)) => c,
                    Some(Err(_)) => {
                        return Err("upstream connection error during preflight".to_string())
                    }
                    None => {
                        return Err("connect stream ended with truncated frame during preflight"
                            .to_string())
                    }
                };
                let needed = required_frame_len - frame_buf.len();
                if chunk.len() <= needed {
                    frame_buf.extend_from_slice(&chunk);
                } else {
                    frame_buf.extend_from_slice(&chunk[..needed]);
                    let trailing = chunk.slice(needed..);
                    s = Box::pin(futures::stream::once(async move { Ok(trailing) }).chain(s));
                    break;
                }
            }
            (frame_buf.freeze(), s)
        }
    };

    // Validate the first frame using the accepted DevinDecoder
    let mut decoder = compat::devin::DevinDecoder::new();
    let mut events = Vec::new();
    decoder.decode(&first_frame_bytes, &mut events);

    if flags == 2 {
        // First frame is terminal EndStream: decode finish to capture error or completion
        decoder.finish(&mut events);
        if let Some(ref code) = decoder.outcome().error_code {
            let desc = decoder
                .outcome()
                .error_message
                .as_deref()
                .unwrap_or("upstream error");
            return Err(format!("{code}: {desc}"));
        }
    }

    for event in &events {
        if let compat::events::CodexEvent::Failed { message } = event {
            return Err(message.clone());
        }
    }

    Ok((first_frame_bytes, stream))
}

/// Whether a buffered Messages reply carries anything the client would see: a
/// non-empty text block or a tool call.
fn anthropic_json_has_output(value: &serde_json::Value) -> bool {
    value["content"].as_array().is_some_and(|blocks| {
        blocks.iter().any(|block| match block["type"].as_str() {
            Some("text") => block["text"].as_str().is_some_and(|t| !t.is_empty()),
            Some("tool_use") => true,
            _ => false,
        })
    })
}

#[allow(clippy::too_many_arguments)]
async fn finish_success(
    state: &Arc<AppState>,
    member: &Arc<AccountMember>,
    plan: &RelayPlan,
    headers: &HeaderMap,
    resp: reqwest::Response,
    status_code: u16,
    created: i64,
    session: compat::ProtocolSession,
    upstream_body: &Bytes,
    retry_refusal: bool,
) -> Result<Response, String> {
    let protocol = session.protocol;
    let content_type = content_type_of(&resp);
    // Claude Code names the previous response of a session in its next
    // request, so the direct wire remembers which one answered this turn.
    let chain_session = (protocol == compat::Protocol::Anthropic
        && is_direct_claude_oauth(member, state))
    .then(|| crate::claude_wire::wire_session_id(upstream_body))
    .flatten();
    let chain_request_id = chain_session
        .as_ref()
        .and_then(|_| resp.headers().get("request-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let record_turn = |message_id: Option<String>| {
        if let Some(session_id) = &chain_session {
            state.claude_turn_chain.record(
                session_id,
                crate::claude_wire::PreviousTurn {
                    request_id: chain_request_id.clone(),
                    message_id,
                },
            );
        }
    };
    // bytes sent so the flagged part can be found afterwards.
    let refusal_capture = (protocol == compat::Protocol::Anthropic)
        .then(|| state.settings.current())
        .filter(|settings| settings.logging_to_file)
        .map(|settings| {
            compat::refusal_capture::RefusalCapture::new(
                std::path::PathBuf::from(&settings.auth_dir)
                    .join("logs")
                    .join("refusals"),
                member.id().to_string(),
                plan.model.clone().unwrap_or_default(),
                upstream_body.clone(),
            )
        });
    if protocol == compat::Protocol::Devin {
        let is_valid_ct = content_type
            .as_deref()
            .map(|ct| {
                ct.split(';').next().unwrap_or("").trim() == compat::devin::STREAM_CONTENT_TYPE
            })
            .unwrap_or(false);
        if !is_valid_ct {
            let actual = content_type.as_deref().unwrap_or("missing");
            return Err(format!(
                "invalid content-type for Devin Connect stream: expected {}, got {}",
                compat::devin::STREAM_CONTENT_TYPE,
                actual
            ));
        }
    } else {
        capture_usage(member, resp.headers());
    }

    // Generic accounts relay verbatim only when the upstream speaks the same
    // wire as the client. The google, anthropic, and google-ai-ultra adapters do
    // not, so they fall through to the conversion branches below.
    if member.kind() == crate::account::ProviderKind::Generic
        && !matches!(
            member.generic_adapter().as_deref(),
            Some("google")
                | Some("anthropic")
                | Some("command-code")
                | Some("google-ai-ultra")
        )
        // A Responses client cannot consume a chat-shaped passthrough; the
        // translated renderer below owns that shape conversion.
        && plan.mode != RelayMode::Responses
    {
        if content_type
            .as_deref()
            .is_some_and(|ct| ct.trim_start().starts_with("text/html"))
        {
            return Err("upstream returned html instead of an api response".to_string());
        }
        let passthrough = raw_stream_response(
            resp,
            status_code,
            raw_sse_wire(plan),
            get_preflight_deadline(headers),
        )
        .await?;
        // The bytes are relayed unchanged, so nothing downstream would notice a
        // substituted model; tap the head of the stream to record it.
        let requested = plan
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .unwrap_or_default();
        if requested.is_empty() {
            return Ok(passthrough);
        }
        let (parts, body) = passthrough.into_parts();
        let body = observe_served_model(
            body,
            requested,
            member.id().to_string(),
            member.provider_name(),
            Arc::clone(&state.metrics.served_model_substitutions),
        );
        return Ok(Response::from_parts(parts, body));
    }

    if matches!(
        plan.mode,
        RelayMode::Native | RelayMode::Image | RelayMode::GeminiCountTokens
    ) {
        if member.kind() == crate::account::ProviderKind::Devin {
            return Err("Devin does not support native/responses relay mode yet".to_string());
        }
        if content_type
            .as_deref()
            .is_some_and(|ct| ct.trim_start().starts_with("text/html"))
        {
            return Err("upstream returned html instead of an api response".to_string());
        }
        return raw_stream_response(
            resp,
            status_code,
            raw_sse_wire(plan),
            get_preflight_deadline(headers),
        )
        .await;
    }

    if content_type
        .as_deref()
        .is_some_and(|ct| ct.trim_start().starts_with("text/html"))
    {
        return Err("upstream body is not an event stream: html response".to_string());
    }

    // Native direct-Claude traffic owns its wire bytes, including future SSE
    // events and fields. Keep the empty-stream hold for translated paths.
    if plan.mode == RelayMode::Anthropic
        && plan.client_stream
        && protocol == compat::Protocol::Anthropic
        && is_direct_claude_oauth(member, state)
    {
        record_turn(None);
        let state = Arc::clone(state);
        let member = Arc::clone(member);
        let runtime = tokio::runtime::Handle::current();
        return Ok(stream_response_observed(
            resp,
            status_code,
            Some(move |message: String| {
                let denial = crate::claude_denial::classify(403, &message);
                let denial = if message.to_ascii_lowercase().contains("enforcement") {
                    crate::claude_denial::Denial::Enforcement
                } else {
                    denial
                };
                runtime.spawn(async move {
                    handle_claude_denial(&state, &member, 403, &message, denial).await;
                });
            }),
        ));
    }

    // A chat upstream answers a buffered Responses call with one chat
    // completion object, so it needs the same shape conversion the streaming
    // decoder performs frame by frame.
    if !plan.client_stream
        && protocol == compat::Protocol::Chat
        && content_type
            .as_deref()
            .is_some_and(|ct| ct.starts_with("application/json"))
    {
        let raw = bounded_response_bytes(resp).await?;
        let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let model = plan.model.clone().unwrap_or_default();
        let output = match plan.mode {
            RelayMode::Responses => chat_completion_to_responses(&value, &model, created),
            _ => value,
        };
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        return Ok(body_response(
            StatusCode::OK,
            Some("application/json"),
            Bytes::from(output.to_string()),
        ));
    }

    if !plan.client_stream
        && protocol == compat::Protocol::Anthropic
        && content_type
            .as_deref()
            .is_some_and(|ct| ct.starts_with("application/json"))
    {
        let raw = bounded_response_bytes(resp).await?;
        let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if let Some(capture) = &refusal_capture {
            capture.check_json(&value);
        }
        if retry_refusal && value["stop_reason"] == "refusal" && !anthropic_json_has_output(&value)
        {
            return Err(compat::refusal_retry_failure(
                compat::refusal_stop_details(&value).as_ref(),
            ));
        }
        record_turn(value["id"].as_str().map(str::to_string));
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        let output = if plan.mode == RelayMode::Anthropic {
            value
        } else if plan.mode == RelayMode::Responses {
            // A buffered Messages reply re-rendered as one Responses object.
            let chat = compat::claude::anthropic_json_to_openai(
                &value,
                &plan.model.clone().unwrap_or_default(),
                created,
            );
            chat_completion_to_responses(&chat, &plan.model.clone().unwrap_or_default(), created)
        } else {
            compat::claude::anthropic_json_to_openai(
                &value,
                &plan.model.clone().unwrap_or_default(),
                created,
            )
        };
        return Ok(body_response(
            StatusCode::OK,
            Some("application/json"),
            Bytes::from(output.to_string()),
        ));
    }

    if !plan.client_stream
        && (member.kind() == crate::account::ProviderKind::Vertex
            || (member.kind() == crate::account::ProviderKind::Generic
                && member.generic_adapter().as_deref() == Some("google")))
        && content_type
            .as_deref()
            .is_some_and(|ct| ct.starts_with("application/json"))
    {
        let raw = bounded_response_bytes(resp).await?;
        let value: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|error| error.to_string())?;
        let mut output = match plan.openai_body.as_ref() {
            Some(body) => compat::gemini::gemini_json_to_openai_with_tool_names(
                &value,
                &plan.model.clone().unwrap_or_default(),
                created,
                None,
                &compat::gemini::GeminiToolNames::from_body(body),
            ),
            None => compat::gemini::gemini_json_to_openai(
                &value,
                &plan.model.clone().unwrap_or_default(),
                created,
            ),
        };
        if plan.mode == RelayMode::Responses {
            output = chat_completion_to_responses(
                &output,
                &plan.model.clone().unwrap_or_default(),
                created,
            );
        }
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        return Ok(body_response(
            StatusCode::OK,
            Some("application/json"),
            Bytes::from(output.to_string()),
        ));
    }

    let (first, stream) = if protocol == compat::Protocol::Devin {
        tokio::time::timeout(
            get_preflight_deadline(headers),
            acquire_devin_first_frame(resp),
        )
        .await
        .map_err(|_| "upstream request timed out during preflight".to_string())??
    } else if protocol == compat::Protocol::KiroResponses {
        compat::open_kiro_responses_stream(resp, get_preflight_deadline(headers)).await?
    } else if protocol == compat::Protocol::Anthropic {
        // The hold now spans leading thinking, which routinely outlasts the
        // generic preflight window; give it room so an empty finish is still
        // caught before the first byte is committed.
        let (first, stream) = match compat::open_anthropic_stream(
            resp,
            reasoning_stream_hold(headers),
            retry_refusal,
        )
        .await
        {
            Ok(opened) => opened,
            Err(reason) => {
                // The retried turn never reaches the client, so this is the
                // only chance to keep what the classifier stopped.
                if let (Some(capture), Some(details)) =
                    (&refusal_capture, compat::refusal_retry_reason(&reason))
                {
                    capture.record(serde_json::from_str(details).ok());
                }
                return Err(reason);
            }
        };
        record_turn(crate::claude_wire::sse_message_id(&first));
        match &refusal_capture {
            Some(capture) => {
                let stream = capture.tap(&first, stream);
                (first, stream)
            }
            None => (first, stream),
        }
    } else if protocol == compat::Protocol::Codex && plan.client_stream {
        // Codex-family upstreams can answer 200 with a well-formed stream that
        // carries a role prelude, reasoning, and a terminal event but no text
        // and no tool call. Holding the preamble lets that turn fail over
        // instead of reaching the client as an empty response it must retry.
        compat::open_codex_stream(resp, reasoning_stream_hold(headers)).await?
    } else if protocol == compat::Protocol::Antigravity && plan.client_stream {
        // A degenerate generation surfaces as the `finishReason` of an HTTP 200
        // stream that carries no output. Relaying that verbatim spends the
        // request's only failover — the relay contract forbids retrying after
        // the first byte — so the client sees a terminal error on a turn another
        // account could have served. Hold the preamble and fail over instead.
        //
        // The preflight window, not the reasoning hold: the failure arrives
        // with the turn's first bytes, while a legitimately slow turn must not
        // sit silent behind a three-minute gate.
        compat::open_gemini_stream(resp, get_preflight_deadline(headers)).await?
    } else {
        compat::open_stream(resp, protocol).await?
    };
    // The upstream envelope is authoritative for the model that actually ran.
    // Codex can answer a request for one id with another (its safety-buffering
    // path serves a faster surface and announces it in `response.model`);
    // re-labelling those frames with the requested id would hide that from the
    // client. Fall back to the requested id when the preamble names none.
    let model = if protocol == compat::Protocol::Codex {
        compat::served_codex_model(&first)
    } else {
        None
    }
    .unwrap_or_else(|| plan.model.clone().unwrap_or_default());

    if protocol == compat::Protocol::Antigravity && !plan.client_stream {
        let completion = collect_antigravity_once(
            first,
            stream,
            session,
            model,
            created,
            if plan.mode == RelayMode::Anthropic {
                compat::ReplyShape::Anthropic
            } else {
                reply_shape(plan.mode)
            },
        )
        .await?;
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        return Ok(body_response(
            StatusCode::OK,
            Some("application/json"),
            Bytes::from(completion.to_string()),
        ));
    }

    if plan.mode == RelayMode::Anthropic && plan.client_stream {
        let devin_outcome =
            (protocol == compat::Protocol::Devin).then(|| Arc::new(std::sync::Mutex::new(None)));
        let upstream_capture = Arc::new(std::sync::Mutex::new(None));
        let body = compat::streaming_body(compat::StreamingBodyParams {
            first,
            upstream: stream,
            model,
            created,
            include_usage: false,
            shape: compat::ReplyShape::Anthropic,
            session,
            upstream_capture: Some(Arc::clone(&upstream_capture)),
            devin_outcome: devin_outcome.as_ref().map(Arc::clone),
        });
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap_or_else(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "failed to build body").into_response()
            });
        response.extensions_mut().insert(upstream_capture);
        if let Some(cell) = devin_outcome {
            response.extensions_mut().insert(cell);
        }
        return Ok(response);
    }

    if plan.mode == RelayMode::Anthropic {
        let (raw, upstream_usage, devin_outcome) =
            compat::collect_stream_with_replies(first, stream, session).await?;
        if protocol == compat::Protocol::Devin {
            if let Some(devin) = devin_outcome {
                if let Some(code) = devin.error_code {
                    return Err(format!(
                        "{code}: {}",
                        devin
                            .error_message
                            .as_deref()
                            .unwrap_or("unknown upstream error")
                    ));
                }
                if !devin.terminated {
                    return Err("connect stream ended without EndStream frame".to_string());
                }
            }
        }
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        let mut response =
            compat::anthropic_response(&raw, &model, created, protocol, plan.client_stream);
        if let Some(usage) = upstream_usage {
            response
                .extensions_mut()
                .insert(Arc::new(std::sync::Mutex::new(Some(usage))));
        }
        return Ok(response);
    }

    if plan.client_stream {
        let devin_outcome =
            (protocol == compat::Protocol::Devin).then(|| Arc::new(std::sync::Mutex::new(None)));
        let upstream_capture = Arc::new(std::sync::Mutex::new(None));
        let body = compat::streaming_body(compat::StreamingBodyParams {
            first,
            upstream: stream,
            model,
            created,
            include_usage: plan.include_usage,
            shape: reply_shape(plan.mode),
            session,
            upstream_capture: Some(Arc::clone(&upstream_capture)),
            devin_outcome: devin_outcome.as_ref().map(Arc::clone),
        });
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap_or_else(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "failed to build body").into_response()
            });
        response.extensions_mut().insert(upstream_capture);
        if let Some(cell) = devin_outcome {
            response.extensions_mut().insert(cell);
        }
        return Ok(response);
    }

    let (raw, upstream_usage, devin_outcome) =
        compat::collect_stream_with_replies(first, stream, session).await?;
    if protocol == compat::Protocol::Devin {
        if let Some(devin) = devin_outcome {
            if let Some(code) = devin.error_code {
                return Err(format!(
                    "{code}: {}",
                    devin
                        .error_message
                        .as_deref()
                        .unwrap_or("unknown upstream error")
                ));
            }
            if !devin.terminated {
                return Err("connect stream ended without EndStream frame".to_string());
            }
        }
    }
    let completion = compat::aggregate(&raw, model, created, protocol, reply_shape(plan.mode))?;
    if protocol == compat::Protocol::Devin {
        let current_pool_member = state
            .pool
            .load()
            .members
            .iter()
            .find(|m| {
                m.id() == member.id()
                    && m.access_token() == member.access_token()
                    && member.shares_runtime_identity(m)
            })
            .cloned();

        member.record_ok();
        if let Some(ref current) = current_pool_member {
            if !Arc::ptr_eq(&member.ok_count, &current.ok_count) {
                current.record_ok();
            }
            state.monitor.clear_error(current.id());
            state
                .scheduler
                .record_success(current.id(), &state.pool.load().members);
            state.router.feedback(current.id(), Outcome::Success);
        }
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
    } else {
        member.record_ok();
        state.metrics.served.fetch_add(1, Ordering::Relaxed);
        state.router.feedback(member.id(), Outcome::Success);
        state.monitor.clear_error(member.id());
        state
            .scheduler
            .record_success(member.id(), &state.pool.load().members);
    }
    let mut response = body_response(
        StatusCode::OK,
        Some("application/json"),
        Bytes::from(completion.to_string()),
    );
    if let Some(usage) = upstream_usage {
        response
            .extensions_mut()
            .insert(Arc::new(std::sync::Mutex::new(Some(usage))));
    }
    response.extensions_mut().insert(SuccessRecorded);
    Ok(response)
}

#[derive(Clone, Copy)]
struct SuccessRecorded;

/// Identify the conversation a request belongs to, so successive turns keep
/// landing on the same upstream account. Codex and Anthropic clients both send a
/// stable per-session id; without one the request routes by plain round-robin.
/// Stable per-session prompt cache key for Codex-bound translations. OpenAI
/// routes implicit prompt caching by `prompt_cache_key`; without it every turn
/// re-bills the full prompt even when pinned to the same account (observed
/// live on 2026-09-21: astra/sol turns missing back-to-back at 5-10s gaps).
/// Identity mirrors routing affinity — session header first, then the
/// conversation-stable body identity — but deliberately EXCLUDES the
/// body-prefix fallback whose 2 KiB head hash collides across sessions
/// sharing a system prompt head: herding them into one cache key would route
/// every session into the same cache shard and recreate the thrash this
/// field prevents. Rendered as the first 32 hex chars of SHA-256 (bounded
/// length/charset), matching opencodex's key derivation.
fn prompt_cache_key_from_identity(identity: &str) -> String {
    let digest = crate::request_history::sha256(identity.as_bytes());
    let mut key = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

fn prompt_cache_key_for_cached(
    headers: &HeaderMap,
    original_body: &[u8],
    parsed_original: Option<&serde_json::Value>,
    body_affinity: &mut LazyBodyAffinity,
) -> Option<String> {
    let identity = affinity_key(headers).or_else(|| {
        body_affinity
            .get(original_body, parsed_original)
            .map(BodyAffinity::to_affinity_key)
    })?;
    Some(prompt_cache_key_from_identity(&identity))
}

fn prompt_cache_key_for(headers: &HeaderMap, original_body: &[u8]) -> Option<String> {
    let identity = affinity_key(headers).or_else(|| body_affinity_key(original_body))?;
    Some(prompt_cache_key_from_identity(&identity))
}

/// Format a 32-hex cache key as a uuid-shaped session id (version/variant nibbles forced).
/// Mirrors opencodex `uuidFromHex` (devlog 090).
pub fn uuid_from_hex(hex32: &str) -> String {
    let mut h = String::with_capacity(32);
    for c in hex32.chars() {
        if c.is_ascii_hexdigit() {
            h.push(c.to_ascii_lowercase());
            if h.len() == 32 {
                break;
            }
        }
    }
    while h.len() < 32 {
        h.push('0');
    }
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

fn codex_session_cache_key(headers: &HeaderMap, body_bytes: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct CacheKeyOnly {
        #[serde(default)]
        prompt_cache_key: Option<String>,
    }
    if let Ok(parsed) = serde_json::from_slice::<CacheKeyOnly>(body_bytes) {
        if let Some(key) = parsed.prompt_cache_key {
            let key = key.trim();
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    prompt_cache_key_for(headers, body_bytes)
}

const INGRESS_ROUTING_HEADERS: [&str; 12] = [
    "x-session-id",
    "x-parent-session-id",
    "x-session-affinity",
    "x-client-request-id",
    "x-claude-code-session-id",
    "session_id",
    "session-id",
    "thread-id",
    "x-codex-parent-thread-id",
    "conversation_id",
    "x-conversation-id",
    "anthropic-client-session",
];

/// One content-type to add, or none when the member headers already have one.
///
/// `RequestBuilder::header` appends. x.ai's edge returns 415 `Expected request
/// with Content-Type: application/json` when the same header is sent twice,
/// even if both values are `application/json`.
fn content_type_to_append(
    member_sets_content_type: bool,
    client_content_type: Option<&str>,
    protocol: compat::Protocol,
) -> Option<&str> {
    if member_sets_content_type
        || protocol == compat::Protocol::Cursor
        || protocol == compat::Protocol::Devin
    {
        return None;
    }
    Some(
        client_content_type
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("application/json"),
    )
}

#[cfg(test)]
mod content_type_append_tests {
    use super::content_type_to_append;
    use crate::compat::Protocol;

    #[test]
    fn member_content_type_is_not_duplicated() {
        assert_eq!(
            content_type_to_append(true, Some("application/json"), Protocol::Codex),
            None
        );
    }

    #[test]
    fn missing_content_type_defaults_to_json() {
        assert_eq!(
            content_type_to_append(false, None, Protocol::Codex),
            Some("application/json")
        );
        assert_eq!(
            content_type_to_append(false, Some("text/plain"), Protocol::Codex),
            Some("text/plain")
        );
    }
}

/// Merges one beta flag into a header list, keeping the existing order.
fn merge_beta_header(headers: &mut Vec<(String, String)>, beta: &str) {
    match headers
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
    {
        Some((_, value)) => {
            if !value.split(',').any(|existing| existing.trim() == beta) {
                value.push(',');
                value.push_str(beta);
            }
        }
        None => headers.push(("anthropic-beta".to_string(), beta.to_string())),
    }
}

fn strip_ingress_headers(out: &mut Vec<(String, String)>, ingress: &HeaderMap) {
    out.retain(|(name, value)| {
        let forwarded_from_client = INGRESS_ROUTING_HEADERS
            .iter()
            .any(|header| header.eq_ignore_ascii_case(name))
            && ingress
                .get(name.as_str())
                .and_then(|sent| sent.to_str().ok())
                == Some(value.as_str());
        !forwarded_from_client
    });
}

/// Task 13 hierarchy affinity: explicit session identity, parent inheritance
/// and the opt-in LCP matcher for session-less conversations, plus the generic
/// prompt-cache-key derivation for opted-in openai-compatibility providers.
struct HierarchyContext {
    /// Router affinity scope for this conversation (caller/route/model scoped).
    affinity_scope: String,
    /// Session identity used for cache-key derivation.
    session: String,
    /// Member an established, still-valid binding or parent points at.
    preferred_member: Option<String>,
    explicit: bool,
    ttl_ms: i64,
    lcp: Option<(
        String,
        mahoquot_router::lcp::Prepared,
        mahoquot_router::lcp::Bounds,
    )>,
    lcp_binding: Option<mahoquot_router::lcp::Binding>,
}

const HIERARCHY_EXPLICIT_HEADERS: [&str; 6] = [
    "x-session-id",
    "x-claude-code-session-id",
    "session_id",
    "session-id",
    "x-session-affinity",
    "conversation_id",
];

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn hierarchy_digest(parts: &[&str]) -> String {
    let mut joined = String::new();
    for part in parts {
        joined.push_str(&part.len().to_string());
        joined.push(':');
        joined.push_str(part);
    }
    let digest = crate::request_history::sha256(joined.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Canonical turn identities (role + content incl. tool results) including
/// the turn being asked now, plus the stable system environment. Siblings that
/// share a prefix therefore diverge on their own last turn.
fn hierarchy_turns(body: &serde_json::Value) -> (Vec<String>, String) {
    let mut environment = String::new();
    let mut turns = Vec::new();
    let mut push = |role: &str, content: &serde_json::Value| {
        turns.push(hierarchy_digest(&[role, &content.to_string()]));
    };
    if let Some(system) = body.get("system") {
        environment = system.to_string();
    }
    if let Some(instructions) = body.get("instructions").and_then(|v| v.as_str()) {
        environment = instructions.to_string();
    }
    let items = body
        .get("messages")
        .or_else(|| body.get("input"))
        .or_else(|| body.get("contents"))
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    for item in items {
        let role = item
            .get("role")
            .and_then(|r| r.as_str())
            .or_else(|| item.get("type").and_then(|t| t.as_str()))
            .unwrap_or("user");
        if role == "system" || role == "developer" {
            environment = item
                .get("content")
                .map(|c| c.to_string())
                .unwrap_or_default();
            continue;
        }
        let content = item
            .get("content")
            .or_else(|| item.get("parts"))
            .or_else(|| item.get("output"))
            .unwrap_or(&serde_json::Value::Null);
        push(role, content);
    }
    (turns, environment)
}

impl HierarchyContext {
    #[allow(clippy::too_many_arguments)]
    fn resolve(
        state: &AppState,
        routing: &crate::management::settings::RoutingSettings,
        headers: &HeaderMap,
        original_body: &[u8],
        parsed_original: Option<&serde_json::Value>,
        body_affinity: &mut LazyBodyAffinity,
        caller: Option<&str>,
        route: Option<&ResolvedRoute>,
        requested_model: Option<&str>,
    ) -> Option<Self> {
        if routing.session_affinity == Some(false) {
            return None;
        }
        let ttl_ms = routing.affinity_ttl_ms();
        let caller_scope = caller.unwrap_or("*");
        // Only a real identity is explicit: a session header or an explicit
        // body id. The first-user-message fallback is inference, not identity.
        let explicit = HIERARCHY_EXPLICIT_HEADERS
            .iter()
            .find_map(|name| header_value(headers, name))
            .map(str::to_string)
            .or_else(|| {
                body_affinity
                    .get(original_body, parsed_original)
                    .and_then(BodyAffinity::explicit_id)
                    .map(|id| format!("body-id-{id}"))
            });
        let scope_of = |session: &str| {
            scoped_affinity_key(Some(caller_scope), route, requested_model, session)
        };
        if let Some(session) = explicit {
            // Explicit identity wins and bypasses inference. An eligible
            // parent's binding is inherited only for a not-yet-bound child.
            let scope = scope_of(&session);
            let now = now_ms_wall();
            let bindings = state
                .session_bindings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let own = bindings
                .get(&scope)
                .filter(|(_, expires)| *expires > now)
                .map(|(member, _)| member.clone());
            let parent = header_value(headers, "x-parent-session-id")
                .or_else(|| header_value(headers, "x-codex-parent-thread-id"))
                .and_then(|parent| {
                    bindings
                        .get(&scope_of(parent))
                        .filter(|(_, expires)| *expires > now)
                        .map(|(member, _)| member.clone())
                });
            return Some(Self {
                affinity_scope: scope,
                session,
                preferred_member: own.or(parent),
                explicit: true,
                ttl_ms,
                lcp: None,
                lcp_binding: None,
            });
        }
        if !routing.session_affinity_lcp {
            return None;
        }
        // LCP requires an authenticated caller identity (a presented key),
        // never the shared keyless master/open-gateway principal.
        let caller = caller.filter(|c| *c != "master" && *c != "unrestricted")?;
        let owned_body;
        let body = match parsed_original {
            Some(value) => value,
            None => {
                owned_body = serde_json::from_slice::<serde_json::Value>(original_body).ok()?;
                &owned_body
            }
        };
        let (turns, environment) = hierarchy_turns(body);
        let model = route
            .map(|r| r.canonical_model.as_str())
            .or(requested_model)
            .unwrap_or("*");
        let namespace = scoped_affinity_key(Some(caller), route, Some(model), "lcp");
        let prepared = mahoquot_router::lcp::Prepared {
            tail: turns.iter().rev().take(32).rev().cloned().collect(),
            turns: {
                let mut with_env = vec![hierarchy_digest(&["environment", &environment])];
                with_env.extend(turns);
                with_env
            },
            environment,
            min_prefix: 1,
        };
        let bounds = routing.lcp_bounds();
        let now = now_ms_wall();
        let binding = state
            .lcp
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve(&namespace, &prepared, bounds, now, |prefix, parent| {
                let mut parts: Vec<&str> = vec![parent.unwrap_or("root")];
                parts.extend(prefix.iter().map(String::as_str));
                hierarchy_digest(&parts)
            })?;
        let preferred_member = (!binding.member.is_empty()).then(|| binding.member.clone());
        Some(Self {
            affinity_scope: scope_of(&binding.session),
            session: binding.session.clone(),
            preferred_member,
            explicit: false,
            ttl_ms,
            lcp: Some((namespace, prepared, bounds)),
            lcp_binding: Some(binding),
        })
    }

    /// An established healthy binding beats priority, but only within this
    /// request's eligible, not-yet-attempted candidates.
    fn preferred_index(
        &self,
        pool: &crate::state::PoolSnapshot,
        eligible: &[usize],
        attempted: &[usize],
        now_ms: i64,
    ) -> Option<usize> {
        let preferred = self.preferred_member.as_deref()?;
        eligible.iter().copied().find(|&idx| {
            !attempted.contains(&idx)
                && pool
                    .members
                    .get(idx)
                    .is_some_and(|m| m.id() == preferred && m.health().is_available(now_ms))
        })
    }

    fn bind(&mut self, state: &AppState, member: &str, now_ms: i64) {
        self.preferred_member = Some(member.to_string());
        let expires = now_ms.saturating_add(self.ttl_ms);
        if self.explicit {
            const MAX_SESSION_BINDINGS: usize = 65_536;
            let mut bindings = state
                .session_bindings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if bindings.len() >= MAX_SESSION_BINDINGS {
                bindings.retain(|_, (_, deadline)| *deadline > now_ms);
            }
            bindings.insert(self.affinity_scope.clone(), (member.to_string(), expires));
            while bindings.len() > MAX_SESSION_BINDINGS {
                let Some(key) = bindings.keys().next().cloned() else {
                    break;
                };
                bindings.remove(&key);
            }
        } else if let (Some((namespace, prepared, bounds)), Some(binding)) =
            (self.lcp.as_ref(), self.lcp_binding.as_ref())
        {
            let mut binding = binding.clone();
            binding.member = member.to_string();
            state.lcp.lock().unwrap_or_else(|p| p.into_inner()).bind(
                namespace,
                prepared.clone(),
                binding,
                *bounds,
                now_ms,
            );
        }
    }

    /// Generic support-prompt-cache-key: only for an openai-compatibility
    /// provider that opted in; an explicit nonempty client key wins.
    fn inject_generic_cache_key(
        &self,
        state: &AppState,
        member: &AccountMember,
        body: &Bytes,
        original_body: &[u8],
    ) -> Option<Bytes> {
        if member.kind() != crate::account::ProviderKind::Generic {
            return None;
        }
        let provider = member.provider_name();
        let settings = state.settings.current();
        let opted_in = settings
            .openai_compatibility
            .iter()
            .any(|entry| match entry {
                crate::management::settings::ProviderKeyEntry::Config(config) => {
                    config.metadata.get("name").and_then(|v| v.as_str()) == Some(provider.as_str())
                        && config
                            .metadata
                            .get("support-prompt-cache-key")
                            .and_then(|v| v.as_bool())
                            == Some(true)
                }
                _ => false,
            });
        if !opted_in {
            return None;
        }
        let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
        let object = value.as_object_mut()?;
        // Only a key the CLIENT sent is explicit and wins; a key a translation
        // derived from the legacy first-message fallback is replaced.
        let client_key = serde_json::from_slice::<serde_json::Value>(original_body)
            .ok()
            .and_then(|v| {
                v.get("prompt_cache_key")
                    .and_then(|k| k.as_str())
                    .map(str::to_string)
            })
            .filter(|k| !k.trim().is_empty());
        if let Some(key) = client_key {
            object.insert("prompt_cache_key".into(), serde_json::Value::String(key));
            return Some(Bytes::from(serde_json::to_vec(&value).ok()?));
        }
        // Provider-scoped UUIDv5 (OID namespace) of the session identity.
        let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, provider.as_bytes());
        let key = uuid::Uuid::new_v5(
            &namespace,
            format!("{}|{}", self.affinity_scope, self.session).as_bytes(),
        );
        object.insert(
            "prompt_cache_key".into(),
            serde_json::Value::String(key.to_string()),
        );
        Some(Bytes::from(serde_json::to_vec(&value).ok()?))
    }
}

fn now_ms_wall() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// The caller principal that scopes affinity, cache keys and replay (Task
/// 13): the presented key's stable identifier when there is one, otherwise
/// the identity kind, so a keyless master and an open gateway never share a
/// scope with a keyed caller.
fn auth_affinity_principal(
    auth: &crate::inbound::ResolvedAuth,
    key_identifier: Option<&str>,
) -> String {
    if let Some(key) = key_identifier.filter(|key| !key.trim().is_empty()) {
        return key.to_string();
    }
    match &auth.identity {
        crate::inbound::AuthIdentity::Unrestricted => "unrestricted".to_string(),
        crate::inbound::AuthIdentity::Master => "master".to_string(),
        crate::inbound::AuthIdentity::Scoped(scoped) => format!("scoped:{}", scoped.key_identifier),
    }
}

fn scoped_affinity_key(
    caller: Option<&str>,
    route: Option<&ResolvedRoute>,
    requested_model: Option<&str>,
    session: &str,
) -> String {
    let mut providers = route
        .into_iter()
        .flat_map(|route| route.provider_classes.iter())
        .map(|class| class.binding.provider_id.as_str())
        .collect::<Vec<_>>();
    providers.sort_unstable();
    providers.dedup();

    let model_group = if providers.is_empty() {
        route
            .map(|route| route.canonical_model.as_str())
            .or(requested_model)
            .unwrap_or("*")
            .to_string()
    } else {
        "*".to_string()
    };
    let fields = [
        caller.unwrap_or("*"),
        providers.first().copied().unwrap_or("*"),
        &model_group,
        session,
    ];
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for field in fields {
        hasher.write_u64(field.len() as u64);
        hasher.write(field.as_bytes());
    }
    let provider_set = providers.join("\u{1f}");
    hasher.write_u64(provider_set.len() as u64);
    hasher.write(provider_set.as_bytes());
    format!("affinity-v2-{:016x}", hasher.finish())
}

fn affinity_key(headers: &HeaderMap) -> Option<String> {
    affinity_header(headers, false)
}

/// The session header chain. `x-client-request-id` is a per-request id, so
/// binding on it pins nothing and fragments session-keyed caches (such as
/// Kiro's `kiro:conversation_id` and Claude's durable store).
fn affinity_header(headers: &HeaderMap, _claude_only: bool) -> Option<String> {
    for name in [
        "x-claude-code-session-id",
        "session_id",
        // Codex CLI sends the hyphenated form; opencodex binds pool affinity on
        // session-id + thread-id (and pins subagent fan-out to the parent thread).
        "session-id",
        "thread-id",
        "x-codex-parent-thread-id",
        "x-session-id",
        "x-session-affinity",
        "conversation_id",
        "x-conversation-id",
        "anthropic-client-session",
    ] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The session key chain used for routing (`affinity_key`, then the body
/// fallbacks), minus `x-client-request-id` on Claude-only routes.
fn routing_affinity_key(
    headers: &HeaderMap,
    body: &[u8],
    parsed_original: Option<&serde_json::Value>,
    claude_only: bool,
    body_affinity: &mut LazyBodyAffinity,
) -> Option<String> {
    affinity_header(headers, claude_only)
        .or_else(|| {
            body_affinity
                .get(body, parsed_original)
                .map(BodyAffinity::to_affinity_key)
        })
        .or_else(|| body_prefix_affinity_key(body))
}

/// Stable digest of the same chain for the durable Claude store. The
/// `DefaultHasher` keys are not stable across builds, so the body fallbacks are
/// re-hashed from their original bytes with FNV-1a.
fn durable_affinity_digest(
    headers: &HeaderMap,
    body: &[u8],
    parsed_original: Option<&serde_json::Value>,
    claude_only: bool,
    body_affinity: &mut LazyBodyAffinity,
) -> Option<u64> {
    use crate::affinity_store::digest;
    if let Some(value) = affinity_header(headers, claude_only) {
        return Some(digest("header", value.as_bytes()));
    }
    match body_affinity.get(body, parsed_original) {
        Some(BodyAffinity::Id(id)) => return Some(digest("body-id", id.as_bytes())),
        Some(BodyAffinity::FirstUser(text)) => return Some(digest("first-user", text.as_bytes())),
        None => {}
    }
    if body.len() < BODY_AFFINITY_MIN_BYTES {
        return None;
    }
    Some(digest(
        "body-prefix",
        &body[..body.len().min(BODY_AFFINITY_HEAD_BYTES)],
    ))
}

#[derive(Clone, Debug)]
enum BodyAffinity {
    /// An explicit conversation/thread/session id from the body.
    Id(String),
    /// The trimmed text of the first user message.
    FirstUser(String),
}

impl BodyAffinity {
    fn to_affinity_key(&self) -> String {
        match self {
            Self::Id(id) => format!("body-id-{id}"),
            Self::FirstUser(text) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                hasher.write(text.as_bytes());
                format!("body-first-user-{:016x}", hasher.finish())
            }
        }
    }

    fn explicit_id(&self) -> Option<&str> {
        match self {
            Self::Id(id) => Some(id.as_str()),
            Self::FirstUser(_) => None,
        }
    }
}

#[derive(Default)]
struct LazyBodyAffinity {
    cached: Option<Option<BodyAffinity>>,
}

impl LazyBodyAffinity {
    fn get(
        &mut self,
        body: &[u8],
        parsed_original: Option<&serde_json::Value>,
    ) -> Option<&BodyAffinity> {
        self.cached
            .get_or_insert_with(|| match parsed_original {
                Some(value) => body_affinity_material_from_value(value),
                None => body_affinity_material(body),
            })
            .as_ref()
    }
}

fn body_affinity_key(body: &[u8]) -> Option<String> {
    body_affinity_material(body).map(|material| material.to_affinity_key())
}

fn body_affinity_material(body: &[u8]) -> Option<BodyAffinity> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    body_affinity_material_from_value(&value)
}

fn body_affinity_material_from_value(value: &serde_json::Value) -> Option<BodyAffinity> {
    let obj = value.as_object()?;

    let extract_val = |v: &serde_json::Value| -> Option<String> {
        match v {
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    Some(trimmed.to_string())
                } else {
                    None
                }
            }
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    };

    for field in [
        "prompt_cache_key",
        "prompt-cache-key",
        "conversation_id",
        "conversation-id",
        "thread_id",
        "thread-id",
        "session_id",
        "session-id",
    ] {
        if let Some(v) = obj.get(field).and_then(extract_val) {
            return Some(BodyAffinity::Id(v));
        }
    }

    if let Some(metadata) = obj.get("metadata").and_then(|m| m.as_object()) {
        for field in [
            "thread_id",
            "thread-id",
            "conversation_id",
            "conversation-id",
            "session_id",
            "session-id",
        ] {
            if let Some(v) = metadata.get(field).and_then(extract_val) {
                return Some(BodyAffinity::Id(v));
            }
        }
    }

    if let Some(user) = obj.get("user").and_then(|v| v.as_str()) {
        let user = user.trim();
        if user.starts_with("session_") || user.starts_with("conv_") || user.starts_with("thread_")
        {
            return Some(BodyAffinity::Id(user.to_string()));
        }
    }

    // In chat completions or Responses requests, bind affinity on the first user
    // message content. Different sessions sharing an identical system prompt
    // prelude will have distinct first user turns, preventing pool-wide
    // account collision.
    if let Some(messages) = obj.get("messages").and_then(|m| m.as_array()) {
        if let Some(text) = first_user_text_in_entries(messages) {
            return Some(BodyAffinity::FirstUser(text));
        }
    }
    if let Some(input) = obj.get("input").and_then(|m| m.as_array()) {
        if let Some(text) = first_user_text_in_entries(input) {
            return Some(BodyAffinity::FirstUser(text));
        }
    }

    None
}

/// Bodies smaller than this get no body-derived affinity: prompts below the
/// roughly 1Ki-token prompt-cache floor gain nothing from prefix stickiness,
/// and leaving tiny probes on strict round-robin preserves load fairness.
const BODY_AFFINITY_MIN_BYTES: usize = 4096;

/// How much of the request body head feeds the affinity hash.
const BODY_AFFINITY_HEAD_BYTES: usize = 2048;

/// Fallback affinity for clients that send no session header: hash the stable
/// head of the request body, so successive turns of one conversation keep
/// landing on the account that already holds their provider-side prompt cache.
fn body_prefix_affinity_key(body: &[u8]) -> Option<String> {
    if body.len() < BODY_AFFINITY_MIN_BYTES {
        return None;
    }
    let head = &body[..body.len().min(BODY_AFFINITY_HEAD_BYTES)];
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(head);
    Some(format!("body-prefix-{:016x}", hasher.finish()))
}

pub async fn handle_relay(
    state: Arc<AppState>,
    auth: &crate::inbound::ResolvedAuth,
    mode: RelayMode,
    req_path: &str,
    headers: &HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let request_started = std::time::Instant::now();
    let event_id = uuid::Uuid::new_v4().to_string();
    // Private QA correlation only: never log an arbitrary caller header.
    if std::env::var("MAHOQUOT_QA_LOOPBACK_ONLY").as_deref() == Ok("1") {
        if let Some(observation_id) = headers
            .get("x-mahoquot-observation-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
        {
            tracing::info!(
                "history_observation={}",
                serde_json::json!({
                    "event": "request", "observation_id": observation_id.to_string(),
                    "event_id": event_id,
                })
            );
        }
    }
    let occurred_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let key_identifier = auth.key_identifier.clone();
    let scoped_key = auth.identity.scoped().cloned();
    let scoped_entry = scoped_key
        .as_ref()
        .and_then(|key| state.scoped_keys.get(&key.key_identifier));

    let plugins_host = state.plugin_host();
    if let Some(plugins) = plugins_host.as_ref().filter(|p| !p.is_empty()) {
        let hooks = crate::plugins::hooks::PluginHookRegistry::new(plugins.clone());
        let mut req_hdrs = std::collections::HashMap::new();
        for (k, v) in headers.iter() {
            if let Ok(v_str) = v.to_str() {
                req_hdrs
                    .entry(k.as_str().to_string())
                    .or_insert_with(Vec::new)
                    .push(v_str.to_string());
            }
        }
        let intercept_res =
            hooks.intercept_request_before_auth(crate::plugins::hooks::RequestInterceptRequest {
                request_id: event_id.clone(),
                trace_id: String::new(),
                source_format: match mode {
                    RelayMode::Native | RelayMode::Responses => "codex".to_string(),
                    RelayMode::Anthropic => "claude".to_string(),
                    RelayMode::GeminiNative => "gemini".to_string(),
                    _ => "openai".to_string(),
                },
                to_format: "openai".to_string(),
                model: String::new(),
                requested_model: String::new(),
                stream: false,
                headers: req_hdrs,
                body: body_bytes.to_vec(),
                metadata: std::collections::HashMap::new(),
            });
        if intercept_res.terminate {
            return (
                StatusCode::from_u16(intercept_res.status_code).unwrap_or(StatusCode::FORBIDDEN),
                Bytes::from(intercept_res.response_body),
            )
                .into_response();
        }
    }

    // 1. Quota check: if token budget is exhausted, reject with 429.
    if let Some(ref entry) = scoped_entry {
        if entry.is_exhausted() {
            let used = entry.token_used();
            let limit = entry.token_limit();
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                &format!("Token quota exceeded for this API key (used: {used}, limit: {limit})"),
            );
        }
    }

    let binding = state
        .settings
        .current()
        .api_key_bindings
        .iter()
        .find(|binding| Some(&binding.key_identifier) == key_identifier.as_ref())
        .cloned();
    let _in_flight = state.monitor.track_in_flight();
    tracing::info!(
        "cancel_observation={}",
        serde_json::json!({
            "event": "guard-acquire", "request_id": event_id
        })
    );
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let created = now_ms / 1000;

    let pool = state.pool.load_full();
    let body_bytes = normalize_request_model_suffix(body_bytes, &pool);
    let mut plan = match build_plan(mode, req_path, body_bytes, None) {
        Ok(plan) => plan,
        Err(PlanError::Message(message)) => return json_error(StatusCode::BAD_REQUEST, &message),
        Err(PlanError::Responses(err)) => {
            return (StatusCode::BAD_REQUEST, axum::Json(err.to_json_value())).into_response();
        }
    };
    let mut body_affinity = LazyBodyAffinity::default();
    let mut fast = state.settings.current().codex_fast_mode
        && !plan.body.is_empty()
        && apply_codex_fast_mode(&mut plan);

    // 2. Model check: if scoped key restricts allowed_models, enforce whitelist.
    if let Some(ref scoped) = scoped_key {
        let requested_model = plan.model.as_deref().unwrap_or_default();
        if !crate::models_route::allow_list_admits(&scoped.allowed_models, requested_model) {
            return json_error(
                StatusCode::FORBIDDEN,
                &format!("Model '{requested_model}' is not allowed for this API key"),
            );
        }
    }

    if let Some(requested_model) = plan.model.as_deref() {
        if state.aistudio.is_aistudio_model(requested_model) {
            let worker_id = state
                .aistudio
                .worker_for_model(requested_model, scoped_key.as_deref());
            let Some(worker_id) = worker_id else {
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "No connected AI Studio worker available for this model",
                );
            };
            if plan.mode == RelayMode::Anthropic && plan.openai_body.is_none() {
                let prompt_cache_key = prompt_cache_key_for_cached(
                    headers,
                    &plan.original_body,
                    None,
                    &mut body_affinity,
                );
                if let Err(message) = materialize_anthropic_plan(
                    plan.mode,
                    &plan.upstream_path,
                    &plan.original_body,
                    &mut plan.body,
                    &mut plan.client_stream,
                    &mut plan.include_usage,
                    &mut plan.openai_body,
                    prompt_cache_key.as_deref(),
                    false,
                ) {
                    return json_error(StatusCode::BAD_REQUEST, &message);
                }
            }

            let gemini_body = match plan.openai_body.as_ref() {
                Some(body) => match compat::gemini::openai_to_gemini(body) {
                    Ok(b) => serde_json::to_vec(&b).unwrap_or_else(|_| plan.body.to_vec()),
                    Err(e) => return json_error(StatusCode::BAD_REQUEST, &e),
                },
                None => plan.body.to_vec(),
            };

            let mut worker_headers = headers.clone();
            worker_headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );

            let method = "POST";
            let url = format!("/v1beta/models/{}:generateContent", requested_model);
            let mut token_usage = None;
            let response = async {
                match crate::aistudio::execute(
                    &state.aistudio,
                    &worker_id,
                    method,
                    &url,
                    worker_headers,
                    gemini_body,
                )
                .await
                {
                    Ok(upstream_resp) => {
                        let status = upstream_resp.status();
                        let (parts, body) = upstream_resp.into_parts();
                        let bytes =
                            match axum::body::to_bytes(body, MAX_BUFFERED_UPSTREAM_BYTES).await {
                                Ok(bytes) => bytes,
                                Err(e) => {
                                    return json_error(
                                        StatusCode::BAD_GATEWAY,
                                        &format!("AI Studio worker body failed: {e}"),
                                    )
                                }
                            };

                        if status == StatusCode::OK {
                            let response_body = if let Ok(gemini_json) =
                                serde_json::from_slice::<serde_json::Value>(&bytes)
                            {
                                let openai_json = compat::gemini::gemini_json_to_openai(
                                    &gemini_json,
                                    requested_model,
                                    created,
                                );
                                Bytes::from(
                                    serde_json::to_vec(&openai_json)
                                        .unwrap_or_else(|_| bytes.to_vec()),
                                )
                            } else {
                                bytes
                            };
                            token_usage = crate::usage::extract_response_token_usage(
                                &response_body,
                                &response_body,
                            );
                            Response::from_parts(parts, axum::body::Body::from(response_body))
                        } else {
                            Response::from_parts(parts, axum::body::Body::from(bytes))
                        }
                    }
                    Err(e) => json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!("AI Studio worker error: {e}"),
                    ),
                }
            }
            .await;
            let success = response.status().is_success();
            record_request_outcome(
                &state,
                OutcomeRecord {
                    event_id: &event_id,
                    occurred_at_ms,
                    provider: "aistudio".to_string(),
                    account: Some(&worker_id),
                    model: Some(requested_model),
                    key_identifier: key_identifier.as_deref(),
                    session: headers
                        .get("x-session-id")
                        .and_then(|v| v.to_str().ok())
                        .map(session_digest)
                        .as_deref(),
                    scoped_entry: scoped_entry.as_deref(),
                    status: response.status().as_u16(),
                    success,
                    elapsed_ms: request_started.elapsed().as_millis() as u64,
                    bytes_in: plan.original_body.len(),
                    bytes_out: http_body::Body::size_hint(response.body())
                        .exact()
                        .unwrap_or(0),
                    tokens: token_usage.map(crate::usage::ResponseTokenUsage::total_tokens),
                    fast: false,
                    token_usage,
                },
            )
            .await;
            if success {
                state.metrics.served.fetch_add(1, Ordering::Relaxed);
            }
            state.notify_finalizer(Some(&worker_id), &event_id);
            return response;
        }
    }

    // Reuse the immutable pool generation loaded above for resolution,
    // eligibility, account selection, and upstream model rewriting.
    // A Home dispatch that ended ambiguously fences this node (Task 32): no
    // further request may run locally or through Home, because Home may
    // already have issued the credential. Fail closed before any selection,
    // including the no-local-account early exit below.
    if let Some(home_client) = state.home_client() {
        if home_client.dispatch_fenced() {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Home dispatch is fenced after an ambiguous dispatch",
            );
        }
    }
    let required_capability = match plan.mode {
        RelayMode::Image => Some(ModelCapability::Image),
        RelayMode::GeminiCountTokens => Some(ModelCapability::CountTokens),
        _ => None,
    };
    let route = match resolve_route(&pool, plan.model.as_deref(), required_capability) {
        Ok(route) => route,
        Err(_) => {
            let model = plan.model.as_deref().unwrap_or_default();
            return body_response(
                StatusCode::BAD_REQUEST,
                Some("application/json"),
                Bytes::from(crate::capability::unknown_provider(model).to_string()),
            );
        }
    };
    let mut eligible = eligible_indices(
        &pool,
        route.as_ref(),
        plan.model.as_deref(),
        now_ms,
        binding.as_ref(),
        scoped_key.as_deref(),
        &state,
    );
    // W2: the durable Claude OAuth binding is consulted before the empty-pool
    // exits, so a bound account in a short cooldown answers 429 instead of
    // the request moving (and re-writing its prompt cache) elsewhere.
    let claude_only = route.as_ref().is_some_and(|route| {
        !route.provider_classes.is_empty()
            && route
                .provider_classes
                .iter()
                .all(|p| p.binding.provider_id == mahoquot_registry::ProviderId::claude())
    });
    let durable_key = (state.settings.current().claude_route_mode
        != crate::management::settings::ClaudeRouteMode::ApiKeyOnly
        && route_serves_claude(route.as_ref()))
    .then(|| {
        durable_affinity_digest(
            headers,
            &plan.original_body,
            plan.parsed_original_body(),
            claude_only,
            &mut body_affinity,
        )
    })
    .flatten();
    let mut durable_bound: Option<String> = None;
    if let Some(key) = durable_key {
        if let Some(bound_id) = state.claude_affinity.get(key, now_unix_secs()) {
            match bound_member_state(
                &pool,
                route.as_ref(),
                plan.model.as_deref(),
                &bound_id,
                &eligible,
                binding.as_ref(),
                scoped_key.as_deref(),
                &state,
                now_ms,
            ) {
                BoundMember::Eligible => {
                    if let Some(pos) = eligible
                        .iter()
                        .position(|&idx| pool.members.get(idx).is_some_and(|m| m.id() == bound_id))
                    {
                        let idx = eligible.remove(pos);
                        eligible.insert(0, idx);
                    }
                    durable_bound = Some(bound_id);
                }
                BoundMember::ShortCooldown { retry_after_secs } => {
                    let mut response = json_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        "the account serving this session is cooling down; retry shortly",
                    );
                    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                        response.headers_mut().insert(header::RETRY_AFTER, value);
                    }
                    return response;
                }
                BoundMember::Unusable => {}
            }
        }
    }
    let initial_eligible = eligible.clone();
    if eligible.is_empty() && scoped_key.is_some() {
        return json_error(
            StatusCode::FORBIDDEN,
            "no permitted accounts/providers available for this API key",
        );
    }
    let mut max_attempts = std::cmp::min(eligible.len(), state.max_failover);
    // While Home is authoritative it owns credential selection, so an empty
    // local pool is not a reason to refuse: dispatch through Home instead.
    let home_authoritative = crate::home::is_home_authoritative() && state.home_client().is_some();
    if max_attempts == 0 && home_authoritative {
        max_attempts = 1;
    }
    if max_attempts == 0 {
        let model = plan.model.as_deref().unwrap_or_default();
        if !pool.members.is_empty()
            && route
                .as_ref()
                .is_some_and(|route| route.provider_classes.is_empty())
        {
            return body_response(
                StatusCode::BAD_REQUEST,
                Some("application/json"),
                Bytes::from(crate::capability::unknown_provider(model).to_string()),
            );
        }
        let canonical_model = route
            .as_ref()
            .map(|r| r.canonical_model.as_str())
            .or(plan.model.as_deref())
            .map(str::to_string);
        if earliest_exhaustion_reset_unix_secs(&pool, canonical_model.as_deref()).is_some() {
            // Every account that can serve the model is benched on a recorded
            // reset. Upstream clears its own cooldowns dynamically, so the
            // recorded deadline can outlive the real limit, and a benched
            // account never sees the traffic that would clear it. Let one
            // request through per interval as a live probe: success releases
            // the bench via record_ok, failure re-benches through the normal
            // outcome path.
            if quota_probe_allowed(&state, canonical_model.as_deref()) {
                let probe_now_ms = now_unix_secs().saturating_mul(1000);
                for member in &pool.members {
                    member.clear_model_quota_bench(
                        canonical_model.as_deref().unwrap_or_default(),
                        probe_now_ms,
                    );
                }
                state.scheduler.reconcile(&pool.members);
                eligible = eligible_indices(
                    &pool,
                    route.as_ref(),
                    plan.model.as_deref(),
                    probe_now_ms,
                    binding.as_ref(),
                    scoped_key.as_deref(),
                    &state,
                );
                max_attempts = std::cmp::min(eligible.len(), state.max_failover);
                if max_attempts == 0 {
                    return exhaustion_failure_response(&pool, canonical_model.as_deref());
                }
            } else {
                return exhaustion_failure_response(&pool, canonical_model.as_deref());
            }
        }
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no available accounts for this model",
        );
    }

    let mut last_failure: Option<FinalFailure> = None;
    // Attribution follows the last account we ATTEMPTED, not the last one that
    // happened to answer with a buffered HTTP failure: transport and
    // proactive-refresh failures end an attempt without an HTTP response.
    let mut last_attempted: Option<(String, String)> = None;
    let affinity = routing_affinity_key(
        headers,
        &plan.original_body,
        plan.parsed_original_body(),
        claude_only,
        &mut body_affinity,
    );
    let affinity_session = affinity.as_deref().map(session_digest);
    let session = affinity_session.clone().or_else(|| {
        if let Some(value) = plan.parsed_original_body() {
            return body_session_anchor(value).map(|anchor| session_digest(&anchor));
        }
        let value: serde_json::Value = serde_json::from_slice(&plan.original_body).ok()?;
        body_session_anchor(&value).map(|anchor| session_digest(&anchor))
    });
    let routing_settings = state.settings.current().routing.clone();
    let affinity_principal = auth_affinity_principal(auth, key_identifier.as_deref());
    let mut hierarchy = HierarchyContext::resolve(
        &state,
        &routing_settings,
        headers,
        &plan.original_body,
        plan.parsed_original_body(),
        &mut body_affinity,
        Some(affinity_principal.as_str()),
        route.as_ref(),
        plan.model.as_deref(),
    );
    if let Some(bound) = durable_bound.as_ref() {
        if eligible.iter().any(|i| pool.members[*i].id() == bound) {
            if let Some(h) = hierarchy.as_mut() {
                h.preferred_member = Some(bound.clone());
            }
        }
    }
    let hint = SessionHint {
        affinity_key: if routing_settings.session_affinity == Some(false) {
            None
        } else if let Some(h) = hierarchy.as_ref() {
            // Hierarchy owns this conversation's binding (TTL-bounded); the
            // router's sequence-based affinity must not keep a binding alive
            // past its deadline, so only an established binding is passed on.
            h.preferred_member
                .as_ref()
                .map(|_| h.affinity_scope.clone())
        } else if routing_settings.session_affinity_lcp {
            // LCP enabled but nothing matched: cold selection in fill-first
            // order, no inferred first-message anchor.
            None
        } else {
            session.as_deref().map(|session| {
                scoped_affinity_key(
                    key_identifier.as_deref(),
                    route.as_ref(),
                    plan.model.as_deref(),
                    session,
                )
            })
        },
    };
    // Accounts already tried in this request. 5xx and transport failures leave
    // health untouched (per contract), so exclusion is what forces the next
    // attempt onto a distinct account even when session affinity binds the
    // router to the failing one.
    let mut attempted: Vec<usize> = Vec::new();
    let mut permission_denied_accounts: Vec<usize> = Vec::new();
    // Set when the next attempt must land on the account that just failed for a
    // cause unrelated to that account (a degenerate generation). Selecting by
    // affinity instead would spend a healthy peer and change nothing.
    let mut pinned_idx: Option<usize> = None;
    let mut gemini_in_place_retries = 0usize;
    let mut empty_turn_in_place_retries = 0usize;
    // Set once a pre-output refusal has been resent with the refusal note, so
    // the resend's own refusal reaches the client as the answer.
    let mut refusal_nudged = false;
    let mut retry_round = 0usize;
    let mut round_attempts = 0usize;
    let mut round_retryable = false;
    let scheduler = state.scheduler.snapshot();
    let scheduler_fail_open = scheduler.enabled && scheduler.fail_open;
    let settings = state.settings.current();
    let retry_limit = initial_eligible
        .iter()
        .filter_map(|&index| pool.members.get(index))
        .map(|member| account_retry_limit(member, settings.request_retry))
        .max()
        .unwrap_or(0);
    let round_credential_cap = if home_authoritative {
        1
    } else if settings.max_retry_credentials == 0 {
        eligible.len()
    } else {
        settings.max_retry_credentials.min(eligible.len())
    };
    let select_model = route
        .as_ref()
        .map(|r| r.canonical_model.as_str())
        .or(plan.model.as_deref());

    // The legacy failure budget applies when no extra rounds are configured.
    // Each round excludes attempted accounts and the round ceiling bounds
    // repetition. Cooldown waiting never changes the network timeout policy.
    let mut failover_budget = 0usize;
    let mut unclassified_kiro_payment = false;
    let mut carries_document: Option<bool> = None;
    loop {
        if (retry_limit == 0 && failover_budget >= max_attempts)
            || permission_denied_accounts.len() >= max_attempts
        {
            break;
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        // `eligible` was computed once, before this request attempted
        // anything. An account benched by an attempt earlier in this same walk,
        // or by a concurrent request, must not be chosen again: each repeat 429
        // stamps a brand-new 24h deadline over the one already recorded, which
        // is what pushed reset times forward and batched them.
        eligible = initial_eligible.clone();
        eligible.retain(|&idx| {
            if permission_denied_accounts.contains(&idx) {
                return false;
            }
            let Some(member) = pool.members.get(idx) else {
                return false;
            };
            if member.kind() == crate::account::ProviderKind::Codex {
                let usage = member.usage_snapshot();
                if usage.is_codex_hard_limit_reached() {
                    return false;
                }
                let credit_enabled = state
                    .settings
                    .current()
                    .is_codex_account_credit_enabled(member.id());
                if !credit_enabled
                    && !scheduler_fail_open
                    && usage.is_codex_included_quota_exhausted(select_model, now_ms / 1000)
                {
                    return false;
                }
            }
            // `eligible` was computed before this request attempted anything,
            // and a quota poll can land while the walk is still running. A
            // spent Claude account answers a streaming request with `200 OK`
            // plus an SSE error frame, which cannot be failed over, so re-check
            // it here the same way the initial selection does.
            if claude_quota_unavailable(member, &state, now_ms / 1000) {
                return false;
            }
            select_model.is_none_or(|model| member.group_available(model, now_ms))
                && member.health().is_available(now_ms)
                && retry_round_allows(member, retry_round, settings.request_retry)
        });
        let chosen_idx = match (round_attempts < round_credential_cap)
            .then(|| {
                if home_authoritative {
                    // Home picks the credential; the local index is unused.
                    Some(usize::MAX)
                } else if let Some(pinned) = pinned_idx.take().filter(|idx| eligible.contains(idx))
                {
                    // A cause unrelated to the account (a degenerate generation)
                    // must retry in place: affinity would spend a healthy peer
                    // and change nothing about the failure. The pin is one-shot:
                    // it steers exactly the next attempt, so any other outcome
                    // (an ineligible account, a different failure) resumes the
                    // normal walk instead of stranding the request on it.
                    Some(pinned)
                } else {
                    durable_bound
                        .as_ref()
                        .and_then(|bound| {
                            eligible
                                .iter()
                                .copied()
                                .find(|i| !attempted.contains(i) && pool.members[*i].id() == bound)
                        })
                        .or_else(|| {
                            hierarchy
                                .as_ref()
                                .and_then(|h| {
                                    h.preferred_index(&pool, &eligible, &attempted, now_ms)
                                })
                                .or_else(|| {
                                    select_index(&state, &pool, &hint, &eligible, &attempted)
                                })
                        })
                }
            })
            .flatten()
        {
            Some(idx) => idx,
            None => {
                if !round_retryable || retry_round >= retry_limit {
                    break;
                }
                let wait_deadlines = initial_eligible
                    .iter()
                    .filter(|index| !permission_denied_accounts.contains(index))
                    .filter_map(|&index| pool.members.get(index))
                    .filter(|member| {
                        retry_round_allows(member, retry_round + 1, settings.request_retry)
                    })
                    .filter(|member| state.scheduler.permits(member.id()))
                    .filter_map(|member| match member.health() {
                        Health::AuthFailed | Health::Disabled => None,
                        health => {
                            let account_deadline = match health {
                                Health::Cooldown { until_unix_ms } => until_unix_ms,
                                _ => now_ms,
                            };
                            Some(
                                account_deadline.max(
                                    member
                                        .bench_reset_at_unix(select_model.unwrap_or_default())
                                        .map(|unix_secs| unix_secs.saturating_mul(1000))
                                        .unwrap_or(now_ms),
                                ),
                            )
                        }
                    });
                let wait_now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                let wait_ms =
                    retry_round_wait_ms(wait_deadlines, wait_now_ms, settings.max_retry_interval);
                let Some(wait_ms) = wait_ms else {
                    break;
                };
                if wait_ms > 0 {
                    let jitter_cap = wait_ms.min(250);
                    let jitter = rand::Rng::gen_range(&mut rand::thread_rng(), 0..=jitter_cap);
                    tokio::time::sleep(std::time::Duration::from_millis(
                        wait_ms.saturating_add(jitter),
                    ))
                    .await;
                }
                retry_round += 1;
                round_attempts = 0;
                round_retryable = false;
                failover_budget = 0;
                attempted.clear();
                continue;
            }
        };
        let member = if crate::home::is_home_authoritative() {
            if let Some(ref home_client) = state.home_client() {
                if home_client.dispatch_fenced() {
                    return json_error(StatusCode::SERVICE_UNAVAILABLE, "Home dispatch is fenced");
                }
                let requested = plan.model.as_deref().unwrap_or_default();
                let home_client_owned = Arc::clone(home_client);
                let requested_owned = requested.to_string();
                let dispatched = tokio::task::spawn_blocking(move || {
                    home_client_owned.dispatch_member(&requested_owned)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|res| res.map_err(|e| e.to_string()));
                match dispatched {
                    Ok((mut m, _)) => {
                        let lease = crate::home::HomeLease::new(
                            home_client.clone(),
                            m.id().to_string(),
                            requested.to_string(),
                        );
                        m.home_lease = Some(lease);
                        Arc::new(m)
                    }
                    Err(e) => {
                        return json_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            &format!("Home dispatch error: {e}"),
                        );
                    }
                }
            } else {
                match pool.members.get(chosen_idx) {
                    Some(m) => m.clone(),
                    None => break,
                }
            }
        } else {
            match pool.members.get(chosen_idx) {
                Some(m) => m.clone(),
                None => break,
            }
        };
        let activity = member.begin_activity();
        round_retryable = false;
        attempted.push(chosen_idx);
        round_attempts += 1;
        last_attempted = Some((member.provider_name(), member.id().to_string()));

        let mut refreshed_this_account = false;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut member_at = member.access_token();

        if state.auth_refresh_enabled && member.is_expired(now_unix) {
            match state.refresh_member(&member, None).await {
                Ok(_) => {
                    refreshed_this_account = true;
                    member_at = member.access_token();
                }
                Err(e) => {
                    if e.is_grant_rejection() {
                        // The access token has already expired here, so there is
                        // no working credential left; bench and stop replaying.
                        member.mark_grant_rejected();
                        member.set_health(Health::AuthFailed);
                        state.monitor.record_error(
                            member.id(),
                            401,
                            &format!("refresh failed: {e}"),
                        );
                        state.claude_auto_reauth.trigger_with_arc(
                            &state,
                            &member,
                            "relay_pre_send",
                        );
                    }
                    member.record_fail();
                    state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                    failover_budget += 1;
                    continue;
                }
            }
        }

        if plan.mode == RelayMode::Anthropic
            && plan.openai_body.is_none()
            && member.kind() != crate::account::ProviderKind::Claude
        {
            let prompt_cache_key =
                prompt_cache_key_for_cached(headers, &plan.original_body, None, &mut body_affinity);
            match materialize_anthropic_plan(
                plan.mode,
                &plan.upstream_path,
                &plan.original_body,
                &mut plan.body,
                &mut plan.client_stream,
                &mut plan.include_usage,
                &mut plan.openai_body,
                prompt_cache_key.as_deref(),
                state.settings.current().codex_fast_mode,
            ) {
                Ok(applied_fast) => fast |= applied_fast,
                Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
            }
        }
        if matches!(
            plan.mode,
            RelayMode::OpenAiCompat | RelayMode::LegacyCompletions
        ) && plan.body.is_empty()
            && member_needs_codex_body(&member)
        {
            let prompt_cache_key = prompt_cache_key_for_cached(
                headers,
                &plan.original_body,
                plan.openai_body.as_ref(),
                &mut body_affinity,
            );
            match materialize_codex_plan(
                &plan.upstream_path,
                &plan.original_body,
                &mut plan.body,
                prompt_cache_key.as_deref(),
                state.settings.current().codex_fast_mode,
            ) {
                Ok(applied_fast) => fast |= applied_fast,
                Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
            }
        }

        let upstream_model = route
            .as_ref()
            .and_then(|route| provider_for_member(route, &member))
            .map(|provider| provider.upstream_model.as_str())
            .or(plan.model.as_deref())
            .unwrap_or_default();
        // Document/file inputs reach only a target that can carry them
        // (Claude Messages). Every other translation refuses them before any
        // upstream dial instead of silently dropping the bytes (Task 4).
        if member.kind() == crate::account::ProviderKind::Kiro {
            let _ = ensure_kiro_responses_flag(&state, &member).await;
        }
        let target_supports_documents = member.kind() == crate::account::ProviderKind::Claude
            || (member.kind() == crate::account::ProviderKind::Kiro
                && member.kiro_responses_flag_fallback());
        if !target_supports_documents
            && *carries_document
                .get_or_insert_with(|| request_carries_document(&plan.original_body))
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "target translation does not support document inputs",
            );
        }
        let target = match resolve_target(
            &pool,
            &member,
            &member_at,
            &plan,
            upstream_model,
            affinity.as_deref(),
            &mut body_affinity,
            state.as_ref(),
            headers,
            refusal_nudged,
        ) {
            Ok(t) => t,
            Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
        };

        let is_claude_direct_wire = target.protocol == compat::Protocol::Anthropic
            && target.headers.is_some()
            && is_direct_claude_oauth(&member, &state);
        let mut target_body = target.body;
        let mut target_body_mutated = false;
        if let Some(h) = hierarchy.as_ref() {
            if let Some(body) =
                h.inject_generic_cache_key(&state, &member, &target_body, &plan.original_body)
            {
                target_body = body;
                target_body_mutated = true;
            }
        }
        let mut target_url = target.url;
        let mut target_headers = target.headers;

        let payload_settings = &state.settings.current().payload.extra;
        if !payload_settings.is_empty() {
            if let Ok(mut json_val) = serde_json::from_slice::<serde_json::Value>(&target_body) {
                let orig_val: serde_json::Value =
                    serde_json::from_slice(&plan.original_body).unwrap_or(serde_json::Value::Null);
                let ctx = crate::relay_payload::PayloadRuleContext {
                    model: upstream_model,
                    requested_model: plan.model.as_deref().unwrap_or_default(),
                    protocol: target.protocol.as_str(),
                    from_protocol: match plan.mode {
                        RelayMode::Native | RelayMode::Responses => "codex",
                        RelayMode::Anthropic => "claude",
                        RelayMode::GeminiNative => "gemini",
                        _ => "openai",
                    },
                    headers,
                    original_body: &orig_val,
                };
                crate::relay_payload::apply_payload_rules(payload_settings, &mut json_val, &ctx);
                if let Ok(encoded) = serde_json::to_vec(&json_val) {
                    target_body = Bytes::from(encoded);
                    target_body_mutated = true;
                }
            }
        }

        // Provider-native reasoning replay (Tasks 16/17): restore the signed
        // reasoning this caller/account/model/session last received, and
        // capture the completed turn from the response below.
        let mut replay_capture = prepare_native_replay(
            &state,
            &member,
            target.protocol,
            upstream_model,
            Some(affinity_principal.as_str()),
            affinity.as_deref(),
            &mut target_body,
        );

        let plugins_host = state.plugin_host();
        if let Some(plugins) = plugins_host.as_ref().filter(|p| !p.is_empty()) {
            let hooks = crate::plugins::hooks::PluginHookRegistry::new(plugins.clone());
            let mut req_hdrs = std::collections::HashMap::new();
            for (k, v) in headers.iter() {
                if let Ok(v_str) = v.to_str() {
                    req_hdrs
                        .entry(k.as_str().to_string())
                        .or_insert_with(Vec::new)
                        .push(v_str.to_string());
                }
            }
            // Task 30: request translators/normalizers registered by plugins
            // see the provider-bound body before the after-auth interceptors.
            let from_format = match plan.mode {
                RelayMode::Native | RelayMode::Responses => "codex",
                RelayMode::Anthropic => "claude",
                RelayMode::GeminiNative => "gemini",
                _ => "openai",
            };
            let to_format = target.protocol.as_str().to_string();
            let (translated, did_translate) = hooks.translate_request(
                from_format,
                &to_format,
                upstream_model,
                &target_body,
                plan.client_stream,
            );
            if did_translate {
                target_body = Bytes::from(translated);
                target_body_mutated = true;
            }
            let normalized = hooks.normalize_request(
                from_format,
                &to_format,
                upstream_model,
                &target_body,
                plan.client_stream,
            );
            if normalized.as_slice() != target_body.as_ref() {
                target_body = Bytes::from(normalized);
                target_body_mutated = true;
            }
            let intercept_res = hooks.intercept_request_after_auth(
                crate::plugins::hooks::RequestInterceptRequest {
                    request_id: event_id.clone(),
                    trace_id: String::new(),
                    source_format: match plan.mode {
                        RelayMode::Native | RelayMode::Responses => "codex".to_string(),
                        RelayMode::Anthropic => "claude".to_string(),
                        RelayMode::GeminiNative => "gemini".to_string(),
                        _ => "openai".to_string(),
                    },
                    to_format: target.protocol.as_str().to_string(),
                    model: upstream_model.to_string(),
                    requested_model: plan.model.clone().unwrap_or_default(),
                    stream: plan.client_stream,
                    headers: req_hdrs,
                    body: target_body.to_vec(),
                    metadata: std::collections::HashMap::new(),
                },
            );
            if intercept_res.terminate {
                return (
                    StatusCode::from_u16(intercept_res.status_code)
                        .unwrap_or(StatusCode::FORBIDDEN),
                    Bytes::from(intercept_res.response_body),
                )
                    .into_response();
            }
            if !intercept_res.body.is_empty() {
                target_body = Bytes::from(intercept_res.body);
                target_body_mutated = true;
            }
            if !intercept_res.path.is_empty() {
                target_url = intercept_res.path;
            }
        }

        if is_claude_direct_wire && target_body_mutated {
            let mut signed = target_body.to_vec();
            if crate::claude_wire::sign_cch(&mut signed).is_ok() {
                target_body = Bytes::from(signed);
            }
        }

        // The MiMo anti-abuse gate inspects Accept the way it inspects the
        // User-Agent, so mirror what its own CLI client sends.
        let accept = (member.kind() == crate::account::ProviderKind::Generic
            && member.generic_adapter().as_deref() == Some("mimo-free"))
        .then_some(if plan.client_stream {
            "text/event-stream"
        } else {
            "application/json"
        });
        let exchange = match send_upstream(
            &state,
            &target_url,
            &member,
            headers,
            &target_body,
            target.protocol,
            accept,
            target_headers.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                member.record_fail();
                state
                    .scheduler
                    .record_non_auth_failure(member.id(), &state.pool.load().members);
                state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                // No persistent error banner for transport-class failures: the
                // request log, counters, and scheduler streaks carry them. A
                // banner here would repaint quota-exhausted accounts with
                // "error sending request" noise on every retry.
                if member.kind() == crate::account::ProviderKind::Devin && e.is_ambiguous() {
                    return json_error(
                        StatusCode::GATEWAY_TIMEOUT,
                        &format!("ambiguous upstream request error: {e}"),
                    );
                }
                // Record the transport cause: without it the request ends as a
                // bare 502 naming no account, and the failover loop looks like
                // it exhausted a healthy pool.
                tracing::warn!(
                    %e,
                    account = member.id(),
                    model = plan.model.as_deref().unwrap_or_default(),
                    "upstream transport failed; trying next member"
                );
                // A connection that never opened (DNS gone, port closed) says
                // the endpoint is unreachable, not that the request was bad.
                // Without this the account keeps `Available` forever, stays in
                // the eligible set, and answers every future request with 502.
                if e.is_connect() {
                    member.set_health(Health::Cooldown {
                        until_unix_ms: now_ms + transport_unreachable_cooldown_ms(&member),
                    });
                }
                // An earlier HTTP failure stays the final answer; this record
                // only replaces the bare 502 when nothing else was received.
                if last_failure.is_none() {
                    last_failure = Some(FinalFailure {
                        status: StatusCode::BAD_GATEWAY,
                        content_type: Some("application/json".to_string()),
                        body: Bytes::from(
                            serde_json::json!({
                                "type": "error",
                                "error": {
                                    "type": "upstream_transport_error",
                                    "message": e.to_string(),
                                }
                            })
                            .to_string(),
                        ),
                    });
                }
                failover_budget += 1;
                continue;
            }
        };
        let mut resp = exchange.response;
        let mut cursor_reply = exchange.cursor_reply;

        let mut status_code = resp.status().as_u16();

        // Only a 401 earns the refresh-and-replay: a 403 carries a valid
        // credential that was merely denied (workspace/entitlement/model), so
        // refreshing it changes nothing (opencodex #1789, 1fa0f6aad).
        if is_claude_member(&member) && status_code == 401 {
            let failure = extract_failure(resp, status_code).await;
            let message = String::from_utf8_lossy(&failure.body);
            let denial = crate::claude_denial::classify(status_code, &message);
            if denial != crate::claude_denial::Denial::Other {
                handle_claude_denial(&state, &member, status_code, &message, denial).await;
                return body_response(
                    failure.status,
                    failure.content_type.as_deref(),
                    failure.body,
                );
            }
            resp = rebuild_response(failure);
        }
        if status_code == 401 && state.auth_refresh_enabled && !refreshed_this_account {
            match state.refresh_member(&member, Some(&member_at)).await {
                Ok(_) => {
                    member_at = member.access_token();
                    if is_claude_direct_wire
                        || target.protocol == compat::Protocol::KiroResponses
                        || target.protocol == compat::Protocol::CommandCode
                    {
                        if let Some(ref mut headers) = target_headers {
                            if let Some(auth) = headers
                                .iter_mut()
                                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                            {
                                auth.1 = format!("Bearer {member_at}");
                            }
                            if target.protocol == compat::Protocol::KiroResponses {
                                if let Some(att) = headers
                                    .iter_mut()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("x-amzn-kiro-attempt"))
                                {
                                    att.1 = "2;max=3".to_string();
                                }
                            }
                        }
                    } else if target.protocol == compat::Protocol::Devin {
                        if let Ok(rebuilt) = resolve_target(
                            &pool,
                            &member,
                            &member_at,
                            &plan,
                            upstream_model,
                            affinity.as_deref(),
                            &mut body_affinity,
                            state.as_ref(),
                            headers,
                            refusal_nudged,
                        ) {
                            target_body = rebuilt.body;
                            target_headers = rebuilt.headers;
                        } else if let Some(ref mut headers) = target_headers {
                            if let Some(auth) = headers
                                .iter_mut()
                                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                            {
                                auth.1 = compat::devin::authorization_header(&member_at);
                            }
                        }
                    } else if target.protocol == compat::Protocol::Kiro {
                        let mut kiro_headers = member.build_upstream_headers();
                        for (k, v) in &mut kiro_headers {
                            if k.eq_ignore_ascii_case("x-amzn-kiro-attempt") {
                                *v = "2;max=3".to_string();
                            } else if k.eq_ignore_ascii_case("amz-sdk-request") {
                                *v = "attempt=2; max=3".to_string();
                            }
                        }
                        target_headers = Some(kiro_headers);
                    }
                    match send_upstream(
                        &state,
                        &target_url,
                        &member,
                        headers,
                        &target_body,
                        target.protocol,
                        accept,
                        target_headers.as_deref(),
                    )
                    .await
                    {
                        Ok(retry_exchange) => {
                            resp = retry_exchange.response;
                            cursor_reply = retry_exchange.cursor_reply;
                            status_code = resp.status().as_u16();
                        }
                        Err(error) => {
                            // Losing this reason leaves the response as a bare
                            // 502 with no account attributed; the transport
                            // error is the only evidence of what went wrong.
                            tracing::warn!(
                                %error,
                                account = member.id(),
                                model = plan.model.as_deref().unwrap_or_default(),
                                "upstream transport failed; trying next member"
                            );
                            member.record_fail();
                            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                            failover_budget += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    if e.is_grant_rejection() {
                        member.mark_grant_rejected();
                        member.set_health(Health::AuthFailed);
                        state.monitor.record_error(
                            member.id(),
                            status_code,
                            &format!("refresh failed: {e}"),
                        );
                        state.claude_auto_reauth.trigger_with_arc(
                            &state,
                            &member,
                            "relay_401",
                        );
                    }
                    member.record_fail();
                    state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                    failover_budget += 1;
                    last_failure = Some(extract_failure(resp, status_code).await);
                    continue;
                }
            }
        }

        round_retryable = retry_status(status_code);
        if !(200..=399).contains(&status_code) {
            if let Some(capture) = replay_capture.take() {
                capture.failed(status_code);
            }
        }
        if (200..=399).contains(&status_code) {
            match finish_success(
                &state,
                &member,
                &plan,
                headers,
                resp,
                status_code,
                created,
                compat::ProtocolSession {
                    protocol: target.protocol,
                    cursor_reply,
                    replay: target.replay,
                    gemini_tool_names: plan
                        .openai_body
                        .as_ref()
                        .map(compat::gemini::GeminiToolNames::from_body),
                },
                &target_body,
                !refusal_nudged,
            )
            .await
            {
                Ok(mut response) => {
                    if is_claude_oauth(&member) {
                        if let Some(key) = durable_key {
                            // A bound session that keeps working must not expire
                            // on its creation timestamp alone.
                            state
                                .claude_affinity
                                .touch(key, member.id(), now_unix_secs());
                            if durable_bound.is_none() {
                                state.claude_affinity.put(key, member.id(), now_unix_secs());
                            }
                        }
                    }
                    if let Some(h) = hierarchy.as_mut() {
                        h.bind(&state, member.id(), now_ms);
                    }
                    if let Some(capture) = replay_capture.take() {
                        response = capture.wrap(response);
                    }
                    let upstream_capture = response
                        .extensions_mut()
                        .remove::<Arc<std::sync::Mutex<Option<crate::usage::ResponseTokenUsage>>>>(
                        );
                    let devin_outcome = response
                        .extensions_mut()
                        .remove::<Arc<std::sync::Mutex<Option<compat::devin::DevinOutcome>>>>();
                    let success_recorded = response
                        .extensions_mut()
                        .remove::<SuccessRecorded>()
                        .is_some();
                    let (parts, body) = response.into_parts();
                    let bytes_in = plan.original_body.len();
                    // A buffered body is already fully in memory: finalize the
                    // record synchronously so stats and logs reflect the
                    // request the moment the client sees the response. Only
                    // true streams defer to the end-of-stream finalizer.
                    if http_body::Body::size_hint(&body).exact().is_some() {
                        let collected = match http_body_util::BodyExt::collect(body).await {
                            Ok(collected) => collected,
                            Err(error) => {
                                record_request_outcome(
                                    &state,
                                    OutcomeRecord {
                                        event_id: &event_id,
                                        occurred_at_ms,
                                        provider: member.provider_name(),
                                        account: Some(member.id()),
                                        model: plan.model.as_deref(),
                                        key_identifier: key_identifier.as_deref(),
                                        session: session.as_deref(),
                                        scoped_entry: scoped_entry.as_deref(),
                                        status: StatusCode::BAD_GATEWAY.as_u16(),
                                        success: false,
                                        elapsed_ms: request_started.elapsed().as_millis() as u64,
                                        bytes_in,
                                        bytes_out: 0,
                                        tokens: None,
                                        fast,
                                        token_usage: None,
                                    },
                                )
                                .await;
                                return json_error(
                                    StatusCode::BAD_GATEWAY,
                                    &format!("buffered upstream body failed: {error}"),
                                );
                            }
                        };
                        let bytes = collected.to_bytes();
                        let token_usage = upstream_capture
                            .as_ref()
                            .and_then(|capture| {
                                *capture
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                            })
                            .or_else(|| crate::usage::extract_response_token_usage(&bytes, &bytes));
                        let tokens =
                            token_usage.map(crate::usage::ResponseTokenUsage::total_tokens);
                        if parts.status.is_success() && !success_recorded {
                            state.monitor.clear_error(member.id());
                            state
                                .scheduler
                                .record_success(member.id(), &state.pool.load().members);
                        }
                        record_request_outcome(
                            &state,
                            OutcomeRecord {
                                event_id: &event_id,
                                occurred_at_ms,
                                provider: member.provider_name(),
                                account: Some(member.id()),
                                model: plan.model.as_deref(),
                                key_identifier: key_identifier.as_deref(),
                                session: session.as_deref(),
                                scoped_entry: scoped_entry.as_deref(),
                                status: parts.status.as_u16(),
                                success: parts.status.is_success(),
                                elapsed_ms: request_started.elapsed().as_millis() as u64,
                                bytes_in,
                                bytes_out: bytes.len() as u64,
                                tokens,
                                fast,
                                token_usage,
                            },
                        )
                        .await;
                        let final_bytes = if let Some(plugins) =
                            state.plugins.as_ref().filter(|p| !p.is_empty())
                        {
                            let hooks =
                                crate::plugins::hooks::PluginHookRegistry::new(plugins.clone());
                            let from_format = target.protocol.as_str();
                            let to_format = match plan.mode {
                                RelayMode::Native | RelayMode::Responses => "codex",
                                RelayMode::Anthropic => "claude",
                                RelayMode::GeminiNative => "gemini",
                                _ => "openai",
                            };
                            let model_name = plan.model.as_deref().unwrap_or_default();
                            let raw_body = target_body.as_ref();
                            let orig_body = plan.original_body.as_ref();

                            let mut final_bytes = hooks.normalize_response_before(
                                from_format,
                                to_format,
                                model_name,
                                orig_body,
                                raw_body,
                                &bytes,
                                false,
                            );

                            let (translated, _did_translate) = hooks.translate_response(
                                from_format,
                                to_format,
                                model_name,
                                orig_body,
                                raw_body,
                                &final_bytes,
                                false,
                            );
                            final_bytes = translated;

                            final_bytes = hooks.normalize_response_after(
                                from_format,
                                to_format,
                                model_name,
                                orig_body,
                                raw_body,
                                &final_bytes,
                                false,
                            );
                            Bytes::from(final_bytes)
                        } else {
                            bytes
                        };

                        if let Some(lease) = &member.home_lease {
                            lease.release();
                        }
                        return Response::from_parts(parts, Body::from(final_bytes));
                    }
                    let credential_token = member.access_token();
                    let outcome = StreamedOutcome {
                        _activity: activity,
                        state: Arc::clone(&state),
                        member: Arc::clone(&member),
                        credential_token,
                        event_id: event_id.clone(),
                        occurred_at_ms,
                        provider: member.provider_name(),
                        model: plan.model.clone(),
                        key_identifier: key_identifier.clone(),
                        session: session.clone(),
                        scoped_entry: scoped_entry.clone(),
                        upstream_capture,
                        devin_outcome,
                        status: status_code,
                        started: request_started,
                        bytes_in,
                        fast,
                    };
                    let counted =
                        CountedStream::new(body, outcome, _in_flight, state.plugins.clone());
                    return Response::from_parts(parts, Body::from_stream(counted));
                }
                Err(reason) => {
                    if member.kind() == crate::account::ProviderKind::Kiro {
                        if let Some((stream_status, raw_json)) =
                            parse_kiro_stream_http_error(&reason)
                        {
                            let stream_body = Bytes::from(raw_json);
                            let stream_failure = FinalFailure {
                                status: StatusCode::from_u16(stream_status)
                                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                                content_type: Some("application/json".to_string()),
                                body: stream_body.clone(),
                            };
                            if stream_status == 413 {
                                record_request_outcome(
                                    &state,
                                    OutcomeRecord {
                                        event_id: &event_id,
                                        occurred_at_ms,
                                        provider: member.provider_name(),
                                        account: Some(member.id()),
                                        model: plan.model.as_deref(),
                                        key_identifier: key_identifier.as_deref(),
                                        session: session.as_deref(),
                                        scoped_entry: scoped_entry.as_deref(),
                                        status: stream_status,
                                        success: false,
                                        elapsed_ms: request_started.elapsed().as_millis() as u64,
                                        bytes_in: plan.original_body.len(),
                                        bytes_out: stream_body.len() as u64,
                                        tokens: None,
                                        fast,
                                        token_usage: None,
                                    },
                                )
                                .await;
                                return body_response(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    Some("application/json"),
                                    stream_body,
                                );
                            }
                            if stream_status == 402 {
                                match classify_kiro_payment_error(&stream_body) {
                                    KiroPaymentClassification::QuotaExhausted(kind) => {
                                        let bench_now_ms = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                                            .unwrap_or(0);
                                        let until_unix_ms =
                                            kiro_quota_bench_deadline_ms(&member, bench_now_ms);
                                        round_attempts = round_attempts.saturating_sub(1);
                                        bench_exhausted_quota_for_model(
                                            &member,
                                            select_model.or(plan.model.as_deref()),
                                            until_unix_ms,
                                            kind,
                                        );
                                        last_failure = Some(stream_failure);
                                        continue;
                                    }
                                    KiroPaymentClassification::SeatUnavailable => {
                                        let bench_now_ms = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                                            .unwrap_or(0);
                                        let until_unix_ms = bench_now_ms.saturating_add(
                                            CLINE_CREDIT_BACKOFF_SECS.saturating_mul(1000),
                                        );
                                        round_attempts = round_attempts.saturating_sub(1);
                                        bench_exhausted_quota_for_model(
                                            &member,
                                            select_model.or(plan.model.as_deref()),
                                            until_unix_ms,
                                            crate::account::BenchKind::QuotaExhausted,
                                        );
                                        last_failure = Some(stream_failure);
                                        continue;
                                    }
                                    KiroPaymentClassification::ConversationLimit
                                    | KiroPaymentClassification::Unclassified => {
                                        unclassified_kiro_payment = true;
                                        last_failure = Some(stream_failure);
                                        break;
                                    }
                                }
                            }
                            if stream_status == 429 {
                                let now_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                                    .unwrap_or(0);
                                let bench_kind = match classify_kiro_payment_error(&stream_body) {
                                    KiroPaymentClassification::QuotaExhausted(k) => k,
                                    _ => crate::account::BenchKind::RateLimited,
                                };
                                let is_exhaustion =
                                    !matches!(bench_kind, crate::account::BenchKind::RateLimited);
                                let until_unix_ms = if is_exhaustion {
                                    kiro_quota_bench_deadline_ms(&member, now_ms)
                                } else {
                                    kiro_body_retry_after_secs(&stream_body)
                                        .map(|secs| cooldown_deadline_ms(now_ms, secs))
                                        .unwrap_or_else(|| cooldown_deadline_ms(now_ms, 300))
                                };
                                bench_exhausted_quota_for_model(
                                    &member,
                                    select_model.or(plan.model.as_deref()),
                                    until_unix_ms,
                                    bench_kind,
                                );
                                member.record_fail();
                                state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                                state.monitor.clear_error(member.id());
                                if is_exhaustion {
                                    round_attempts = round_attempts.saturating_sub(1);
                                } else {
                                    failover_budget += 1;
                                    round_retryable = true;
                                }
                                last_failure = Some(stream_failure);
                                continue;
                            }
                            if stream_status == 400 || stream_status == 404 {
                                let body_snippet = String::from_utf8_lossy(&stream_body);
                                let body_snippet = body_snippet
                                    .chars()
                                    .take(512)
                                    .collect::<String>()
                                    .replace('\n', "\\n")
                                    .replace('\r', "\\r");
                                let target_snippet = String::from_utf8_lossy(&target_body);
                                let target_snippet = target_snippet
                                    .chars()
                                    .take(4000)
                                    .collect::<String>()
                                    .replace('\n', "\\n")
                                    .replace('\r', "\\r");
                                let tools_snippet = kiro_tools_snippet(&target_body, 8000);
                                tracing::warn!(
                                    event = "kiro_upstream_client_error",
                                    account = %member.id(),
                                    model = ?plan.model,
                                    status = stream_status,
                                    bytes_in = plan.original_body.len(),
                                    bytes_out = stream_body.len(),
                                    content_type = "application/json",
                                    body = %body_snippet,
                                    target_body_prefix = %target_snippet,
                                    tools = ?tools_snippet,
                                    "Kiro upstream returned 4xx; captured body snippet for diagnosis"
                                );
                                return body_response(
                                    stream_failure.status,
                                    Some("application/json"),
                                    stream_body,
                                );
                            }
                            member.record_fail();
                            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                            last_failure = Some(stream_failure);
                            failover_budget += 1;
                            round_retryable = matches!(stream_status, 500 | 502 | 503 | 504);
                            continue;
                        }
                    }
                    // The safety classifier stopped the turn before it showed
                    // anything. Claude Code resends such a turn once on the
                    // same model with a note that the stopped content must not
                    // be repeated; do the same here, on the same account so
                    // its prompt cache still serves the resend.
                    if let Some(details) = compat::refusal_retry_reason(&reason) {
                        if !refusal_nudged {
                            refusal_nudged = true;
                            round_attempts = round_attempts.saturating_sub(1);
                            attempted.retain(|idx| *idx != chosen_idx);
                            pinned_idx = Some(chosen_idx);
                            tracing::warn!(
                                account = member.id(),
                                model = ?plan.model,
                                stop_details = details,
                                "refused before any output; resending once with the refusal note"
                            );
                            continue;
                        }
                    }
                    // A degenerate generation is the account's own model failing
                    // to emit a callable tool request, not a transport or
                    // credential fault: the same credential routinely serves the
                    // retry, and walking the pool would spend a healthy peer and
                    // drop this account's prompt cache without touching the
                    // cause. Retry in place first; fail over only once the
                    // in-place budget is spent.
                    if let Some(retry_reason) = compat::gemini_retry_reason(&reason) {
                        if retries_in_place(&reason, gemini_in_place_retries) {
                            gemini_in_place_retries += 1;
                            round_attempts = round_attempts.saturating_sub(1);
                            // The account answered; its credential is fine.
                            // Rewinding the walk keeps the next iteration on it.
                            attempted.retain(|idx| *idx != chosen_idx);
                            pinned_idx = Some(chosen_idx);
                            tracing::warn!(
                                account = member.id(),
                                model = ?plan.model,
                                attempt = gemini_in_place_retries,
                                reason = retry_reason,
                                "degenerate generation; retrying the same account"
                            );
                            continue;
                        }
                    }
                    // An empty turn is the same class of cause as a degenerate
                    // generation — transient upstream truncation, not an
                    // account fault — so it retries in place on the same
                    // budget before the walk spends a peer.
                    if empty_turn_retries_in_place(
                        &reason,
                        empty_turn_in_place_retries,
                        request_started.elapsed(),
                    ) {
                        empty_turn_in_place_retries += 1;
                        round_attempts = round_attempts.saturating_sub(1);
                        attempted.retain(|idx| *idx != chosen_idx);
                        pinned_idx = Some(chosen_idx);
                        tracing::warn!(
                            account = member.id(),
                            model = ?plan.model,
                            attempt = empty_turn_in_place_retries,
                            elapsed_ms = request_started.elapsed().as_millis() as u64,
                            "empty upstream turn; retrying the same account"
                        );
                        continue;
                    }
                    // Any other failure — or an exhausted in-place budget —
                    // fails over normally: the pin only ever steers a retry of
                    // the same cause, never a different one.
                    pinned_idx = None;
                    let (mapped_status, code, description) =
                        if let Some((c, d)) = reason.split_once(": ") {
                            if let Some(norm) = compat::devin::normalize_connect_code(c) {
                                (connect_code_to_http_status(norm), norm, d)
                            } else {
                                (StatusCode::BAD_GATEWAY, "unknown", reason.as_str())
                            }
                        } else {
                            (StatusCode::BAD_GATEWAY, "unknown", reason.as_str())
                        };

                    if is_claude_member(&member) {
                        let denial =
                            crate::claude_denial::classify(mapped_status.as_u16(), description);
                        let enforcement = denial == crate::claude_denial::Denial::Enforcement;
                        // A repeat plain denial inside the promotion window also
                        // benches the account, but the current request still
                        // fails over to a peer that may serve it.
                        let escalate = enforcement
                            || (denial == crate::claude_denial::Denial::Denied
                                && state.claude_denials.record(member.id(), now_unix_secs()));
                        if escalate {
                            handle_claude_denial(
                                &state,
                                &member,
                                mapped_status.as_u16(),
                                description,
                                crate::claude_denial::Denial::Enforcement,
                            )
                            .await;
                        }
                        if enforcement {
                            return body_response(mapped_status, Some("application/json"), Bytes::from(serde_json::json!({"error":{"message":description,"type":"upstream_error","code":code}}).to_string()));
                        }
                    }

                    member.record_fail();
                    state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                    // Stream protocol anomalies are transport-class noise; the
                    // mapped failure still reaches the client and the request
                    // log. A persistent banner would just linger on accounts
                    // that recover moments later.

                    let claude_permission_denied = code == "permission_denied"
                        && member.kind() == crate::account::ProviderKind::Claude;
                    if code == "resource_exhausted"
                        || (code == "permission_denied" && !claude_permission_denied)
                    {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                            .unwrap_or(0);
                        bench_exhausted_quota(
                            &member,
                            plan.model.as_deref(),
                            cooldown_deadline_ms(now_ms, 300),
                            crate::account::BenchKind::RateLimited,
                        );
                    } else if code == "unauthenticated" {
                        member.set_health(Health::AuthFailed);
                    } else if !claude_permission_denied {
                        state
                            .scheduler
                            .record_non_auth_failure(member.id(), &state.pool.load().members);
                    }

                    last_failure = Some(FinalFailure {
                        status: mapped_status,
                        content_type: Some("application/json".to_string()),
                        body: Bytes::from(
                            serde_json::json!({"error": {"message": description, "type": "upstream_error", "code": code}})
                                .to_string(),
                        ),
                    });
                    if claude_permission_denied {
                        tracing::warn!(account = member.id(), model = ?plan.model, code, "upstream stream permission denied; excluding account for this request");
                        permission_denied_accounts.push(chosen_idx);
                        failover_budget += 1;
                        if home_authoritative {
                            break;
                        }
                        continue;
                    }
                    if member.kind() == crate::account::ProviderKind::Devin
                        && (reason.contains("ended without EndStream")
                            || reason.contains("truncated")
                            || reason.contains("ambiguous"))
                    {
                        break;
                    }
                    if matches!(code, "resource_exhausted" | "permission_denied") {
                        round_attempts = round_attempts.saturating_sub(1);
                    } else {
                        failover_budget += 1;
                    }
                    continue;
                }
            }
        }

        if status_code == 429 {
            if member.kind() == crate::account::ProviderKind::Kiro {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                let has_explicit_retry_header =
                    resp.headers().contains_key(reqwest::header::RETRY_AFTER)
                        || resp
                            .headers()
                            .contains_key("x-amzn-kiro-ratelimit-retry-after");
                let header_until_unix_ms = cooldown_deadline_from_headers(resp.headers(), now_ms);
                let failure = extract_failure(resp, status_code).await;
                if target.protocol == compat::Protocol::Kiro
                    && extract_kiro_error_reason(&failure.body).as_deref()
                        == Some("USER_REQUEST_RATE_EXCEEDED")
                    && member.can_recheck_kiro_responses_flag(now_ms)
                    && fetch_kiro_responses_flag(&state, &member, now_ms).await
                {
                    attempted.retain(|idx| *idx != chosen_idx);
                    pinned_idx = Some(chosen_idx);
                    round_attempts = round_attempts.saturating_sub(1);
                    last_failure = Some(failure);
                    continue;
                }
                let bench_kind = match classify_kiro_payment_error(&failure.body) {
                    KiroPaymentClassification::QuotaExhausted(k) => k,
                    _ => crate::account::BenchKind::RateLimited,
                };
                let is_exhaustion = !matches!(bench_kind, crate::account::BenchKind::RateLimited);
                let until_unix_ms = if has_explicit_retry_header {
                    header_until_unix_ms
                } else if let Some(secs) = kiro_body_retry_after_secs(&failure.body) {
                    cooldown_deadline_ms(now_ms, secs)
                } else if is_exhaustion {
                    kiro_quota_bench_deadline_ms(&member, now_ms)
                } else {
                    header_until_unix_ms
                };
                if is_exhaustion {
                    tracing::warn!(
                        event = "kiro_quota_bench",
                        account = %member.id(),
                        model = ?select_model.or(plan.model.as_deref()),
                        status = status_code,
                        bench_kind = ?bench_kind,
                        until_unix_ms,
                        body = %loggable_upstream_body(&failure.body),
                        "kiro upstream 429 benched as quota exhaustion"
                    );
                }
                bench_exhausted_quota_for_model(
                    &member,
                    select_model.or(plan.model.as_deref()),
                    until_unix_ms,
                    bench_kind,
                );
                member.record_fail();
                state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                state.monitor.clear_error(member.id());
                if !is_exhaustion {
                    failover_budget += 1;
                    round_retryable = true;
                } else {
                    round_attempts = round_attempts.saturating_sub(1);
                }
                last_failure = Some(failure);
                continue;
            }
            let failure =
                record_cooldown(resp, &member, status_code, plan.model.as_deref(), &state).await;
            if !failure_is_limit_exhaustion(&failure.body) {
                failover_budget += 1;
                round_retryable = true;
            } else {
                round_attempts = round_attempts.saturating_sub(1);
            }
            last_failure = Some(failure);
            continue;
        }

        if status_code == 402 {
            let failure = extract_failure(resp, status_code).await;
            if failure_is_insufficient_credits(&failure.body)
                && plan.model.is_some()
                && member.provider_name() == "cline"
            {
                round_attempts = round_attempts.saturating_sub(1);
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                let now_unix = now_ms / 1000;
                let (cap_model, reset_secs) = crate::relay::cline_402_fallback(
                    &failure.body,
                    plan.model.clone().unwrap_or_default(),
                );
                let tracker = member.cline_trackers().for_model(&cap_model);
                let reset_at = crate::relay::resolve_cline_deadline(
                    Some(tracker.as_ref()),
                    now_unix,
                    reset_secs,
                );
                record_cline_quota_bucket(
                    &member,
                    &cap_model,
                    reset_at - now_unix,
                    now_unix,
                    100.0,
                );
                tracker.on_cap_429(reset_at);
                persist_cline_cap_event(&state, &member, &cap_model, now_ms, reset_at, true);
                bench_cline_cap(&member, &cap_model, plan.model.as_deref(), reset_at * 1000);
                label_credit_bench(&member, &cap_model, plan.model.as_deref(), reset_at * 1000);
                last_failure = Some(failure);
                continue;
            }
            if member.kind() == crate::account::ProviderKind::Kiro {
                match classify_kiro_payment_error(&failure.body) {
                    KiroPaymentClassification::QuotaExhausted(kind) => {
                        let bench_now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                            .unwrap_or(0);
                        let until_unix_ms = kiro_quota_bench_deadline_ms(&member, bench_now_ms);
                        tracing::warn!(
                            event = "kiro_quota_bench",
                            account = %member.id(),
                            model = ?select_model.or(plan.model.as_deref()),
                            status = status_code,
                            bench_kind = ?kind,
                            until_unix_ms,
                            body = %loggable_upstream_body(&failure.body),
                            "kiro upstream 402 benched as quota exhaustion"
                        );
                        round_attempts = round_attempts.saturating_sub(1);
                        bench_exhausted_quota_for_model(
                            &member,
                            select_model.or(plan.model.as_deref()),
                            until_unix_ms,
                            kind,
                        );
                        last_failure = Some(failure);
                        continue;
                    }
                    KiroPaymentClassification::SeatUnavailable => {
                        let bench_now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                            .unwrap_or(0);
                        let until_unix_ms = bench_now_ms
                            .saturating_add(CLINE_CREDIT_BACKOFF_SECS.saturating_mul(1000));
                        round_attempts = round_attempts.saturating_sub(1);
                        bench_exhausted_quota_for_model(
                            &member,
                            select_model.or(plan.model.as_deref()),
                            until_unix_ms,
                            crate::account::BenchKind::QuotaExhausted,
                        );
                        last_failure = Some(failure);
                        continue;
                    }
                    KiroPaymentClassification::ConversationLimit
                    | KiroPaymentClassification::Unclassified => {
                        unclassified_kiro_payment = true;
                        last_failure = Some(failure);
                        break;
                    }
                }
            }
            last_failure = Some(failure);
            failover_budget += 1;
            continue;
        }

        if is_claude_member(&member) && matches!(status_code, 400 | 401 | 403) {
            let failure = extract_failure(resp, status_code).await;
            let message = String::from_utf8_lossy(&failure.body);
            let denial = crate::claude_denial::classify(status_code, &message);
            if denial != crate::claude_denial::Denial::Other {
                // Account- or org-level enforcement never lets another account
                // see the request.
                let escalate = denial == crate::claude_denial::Denial::Enforcement
                    || state.claude_denials.record(member.id(), now_unix_secs());
                if escalate {
                    handle_claude_denial(
                        &state,
                        &member,
                        status_code,
                        &message,
                        crate::claude_denial::Denial::Enforcement,
                    )
                    .await;
                    if denial == crate::claude_denial::Denial::Enforcement {
                        return body_response(
                            failure.status,
                            failure.content_type.as_deref(),
                            failure.body,
                        );
                    }
                }
            }
            resp = rebuild_response(failure);
        }

        if (500..=504).contains(&status_code) || (status_code == 529 && is_claude_member(&member)) {
            // Contract: ServerError leaves health unchanged. The account is
            // excluded from this request's remaining attempts, but a transient
            // upstream 5xx never benches it for other requests — and never
            // leaves a lingering error banner on it either.
            member.record_fail();
            // ...but an unbroken run of them must release session affinity, or
            // the conversation keeps replaying the same failing account.
            member.record_server_error();
            state
                .scheduler
                .record_non_auth_failure(member.id(), &state.pool.load().members);
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            let failure_5xx = extract_failure(resp, status_code).await;
            tracing::warn!(
                event = "upstream_5xx",
                account = %member.id(),
                model = ?select_model.or(plan.model.as_deref()),
                status = status_code,
                body = %loggable_upstream_body(&failure_5xx.body),
                "upstream returned 5xx; failing over"
            );
            last_failure = Some(failure_5xx);
            failover_budget += 1;
            round_retryable = matches!(status_code, 500 | 502 | 503 | 504);
            continue;
        }

        let failure = extract_failure(resp, status_code).await;

        // A billing rejection is upstream confirming the account cannot pay for
        // this request. Only 400 is matched here: Anthropic answers a drained
        // key with 400 `invalid_request_error`, and this is the last point
        // before the terminal client-error return below, which would otherwise
        // hand that 400 to the client with every peer still idle. A 403
        // already fails over further down, so it is not intercepted here.
        if status_code == 400 && failure_is_insufficient_credits(&failure.body) {
            let bench_now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            let until_unix_ms =
                bench_now_ms.saturating_add(CLINE_CREDIT_BACKOFF_SECS.saturating_mul(1000));
            tracing::warn!(
                event = "upstream_credit_bench",
                account = %member.id(),
                model = ?select_model.or(plan.model.as_deref()),
                status = status_code,
                until_unix_ms,
                body = %loggable_upstream_body(&failure.body),
                "upstream 400 insufficient_credits benched as out of credit"
            );
            round_attempts = round_attempts.saturating_sub(1);
            bench_exhausted_quota_for_model(
                &member,
                select_model.or(plan.model.as_deref()),
                until_unix_ms,
                crate::account::BenchKind::OutOfCredit,
            );
            last_failure = Some(failure);
            continue;
        }

        // A terms ban is the one 403 that must not fail over quietly: leaving
        // the account in rotation keeps sending traffic from an account Google
        // has already banned, which is what turns one violation into a pattern.
        // Retire it and keep trying the rest of the pool, so a healthy sibling
        // still serves the request. Checked on the raw body, before any JSON
        // parsing, because an error page that is not JSON must not hide a ban.
        if member.kind() == crate::account::ProviderKind::Antigravity
            && is_antigravity_tos_violation(status_code, &failure.body)
        {
            let email = member.email().unwrap_or_else(|| member.id().to_string());
            let message = format!(
                "Google banned the Antigravity account {email} for a terms-of-service violation (TOS_VIOLATION). The account is disabled and will not serve traffic until it is re-enabled in the app."
            );
            retire_banned_account(&state, &member).await;
            state
                .monitor
                .record_error(member.id(), status_code, &message);
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            last_failure = Some(FinalFailure {
                body: Bytes::from(message),
                ..failure
            });
            failover_budget += 1;
            continue;
        }

        if status_code == 403 && member.kind() == crate::account::ProviderKind::Antigravity {
            if let Ok(mut body) = serde_json::from_slice::<serde_json::Value>(&failure.body) {
                let error = if body.get("error").is_some_and(serde_json::Value::is_object) {
                    &mut body["error"]
                } else {
                    &mut body
                };
                let validation_required = error
                    .get("details")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|details| {
                        details.iter().any(|detail| {
                            detail.get("reason").and_then(serde_json::Value::as_str)
                                == Some("VALIDATION_REQUIRED")
                        })
                    });
                if validation_required {
                    let email = member.email().unwrap_or_else(|| member.id().to_string());
                    let message = format!("Google account verification required for {email} (VALIDATION_REQUIRED). Verify this Google account in your browser, then reauthenticate in the app.");
                    error["message"] = serde_json::json!(message);
                    error["account_id"] = serde_json::json!(member.id());
                    member.set_health(Health::AuthFailed);
                    member.record_fail();
                    state
                        .monitor
                        .record_error(member.id(), status_code, &message);
                    state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                    last_failure = Some(FinalFailure {
                        body: Bytes::from(body.to_string()),
                        ..failure
                    });
                    failover_budget += 1;
                    continue;
                }
            }
        }

        // A 403 is usually a workspace/entitlement or model denial, not a dead
        // credential (opencodex #1789 / 1fa0f6aad): model-rejection signatures
        // mark the model unsupported, and any other 403 fails over WITHOUT
        // quarantining the account — the scheduler's non-auth-failure streak
        // still benches a persistently denied account.
        if let Some(model) = plan.model.as_deref() {
            if is_account_scoped_model_rejection(status_code, &failure.body) {
                member.mark_model_unsupported(model);
                state.model_restrictions.store(true, Ordering::Relaxed);
                member.record_fail();
                state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
                state.monitor.record_error(
                    member.id(),
                    status_code,
                    "model not supported by account",
                );
                last_failure = Some(failure);
                failover_budget += 1;
                continue;
            }
        }

        // "No such model" is about this account's upstream, not the request:
        // a peer may still serve it. Exclude this account for the model and
        // try the next one. When none can, every account was recorded in this
        // one request, the model leaves the advertised lists, and the client
        // gets the upstream's own answer. The account itself is healthy, so it
        // takes no failure strike.
        if is_unknown_model_rejection(failure.status, &failure.body) {
            record_unknown_model(
                &state,
                &member,
                plan.model.as_deref(),
                Some(upstream_model),
                failure.status,
                &failure.body,
            );
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            state
                .monitor
                .record_error(member.id(), status_code, "model not served by account");
            last_failure = Some(failure);
            // Neither the failover budget nor the round's credential cap is
            // spent: the answer is cheap, the account is now excluded for this
            // model, and `attempted` ends the walk once every account has been
            // tried, so the extra hops across all requests are bounded by the
            // account count. Spending them stopped the walk after a few
            // accounts and left the model advertised.
            round_attempts = round_attempts.saturating_sub(1);
            continue;
        }

        if status_code == 403 {
            if member.kind() == crate::account::ProviderKind::Kiro {
                maybe_refresh_kiro_version_on_gate(&failure.body);
            }
            member.record_fail();
            if member.kind() == crate::account::ProviderKind::Claude {
                tracing::warn!(account = member.id(), model = ?plan.model, "upstream HTTP permission denied; excluding account for this request");
                last_failure = Some(failure);
                permission_denied_accounts.push(chosen_idx);
                failover_budget += 1;
                round_retryable = false;
                if home_authoritative {
                    break;
                }
                continue;
            }
            state
                .scheduler
                .record_non_auth_failure(member.id(), &state.pool.load().members);
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            state
                .monitor
                .record_error(member.id(), status_code, "forbidden denial");
            last_failure = Some(failure);
            failover_budget += 1;
            round_retryable = true;
            continue;
        }

        if status_code == 408 {
            last_failure = Some(failure);
            failover_budget += 1;
            round_retryable = true;
            continue;
        }

        if status_code == 401 {
            // The refresh-and-replay above already ran for this account; a
            // second 401 means the credential is terminally broken.
            member.set_health(Health::AuthFailed);
            member.record_fail();
            state.metrics.failed_over.fetch_add(1, Ordering::Relaxed);
            state
                .monitor
                .record_error(member.id(), status_code, "auth failed");
            last_failure = Some(failure);
            failover_budget += 1;
            continue;
        }

        if status_code == 413 || (status_code == 400 && failure_is_request_too_large(&failure.body))
        {
            // The payload is too large for every peer, so no account is at
            // fault and no failover can help. Record the outcome (it is real
            // traffic) but skip the account-error accounting and return the
            // upstream body verbatim so the client sees why.
            record_request_outcome(
                &state,
                OutcomeRecord {
                    event_id: &event_id,
                    occurred_at_ms,
                    provider: member.provider_name(),
                    account: Some(member.id()),
                    model: plan.model.as_deref(),
                    key_identifier: key_identifier.as_deref(),
                    session: session.as_deref(),
                    scoped_entry: scoped_entry.as_deref(),
                    status: failure.status.as_u16(),
                    success: false,
                    elapsed_ms: request_started.elapsed().as_millis() as u64,
                    bytes_in: plan.original_body.len(),
                    bytes_out: failure.body.len() as u64,
                    tokens: None,
                    fast,
                    token_usage: None,
                },
            )
            .await;
            return body_response(
                failure.status,
                failure.content_type.as_deref(),
                failure.body,
            );
        }

        if member.kind() == crate::account::ProviderKind::Kiro && (400..500).contains(&status_code)
        {
            let body_snippet = String::from_utf8_lossy(&failure.body);
            let body_snippet = body_snippet
                .chars()
                .take(512)
                .collect::<String>()
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            let target_snippet = String::from_utf8_lossy(&target_body);
            let target_snippet = target_snippet
                .chars()
                .take(4000)
                .collect::<String>()
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            let tools_snippet = kiro_tools_snippet(&target_body, 8000);
            tracing::warn!(
                event = "kiro_upstream_client_error",
                account = %member.id(),
                model = ?plan.model,
                status = status_code,
                bytes_in = plan.original_body.len(),
                bytes_out = failure.body.len(),
                content_type = ?failure.content_type,
                body = %body_snippet,
                target_body_prefix = %target_snippet,
                tools = ?tools_snippet,
                "Kiro upstream returned 4xx; captured body snippet for diagnosis"
            );
        }

        state
            .metrics
            .exposed_client_errors
            .fetch_add(1, Ordering::Relaxed);
        state
            .monitor
            .record_error(member.id(), status_code, "client error");
        record_request_outcome(
            &state,
            OutcomeRecord {
                event_id: &event_id,
                occurred_at_ms,
                provider: member.provider_name(),
                account: Some(member.id()),
                model: plan.model.as_deref(),
                key_identifier: key_identifier.as_deref(),
                session: session.as_deref(),
                scoped_entry: scoped_entry.as_deref(),
                status: failure.status.as_u16(),
                success: false,
                elapsed_ms: request_started.elapsed().as_millis() as u64,
                bytes_in: plan.original_body.len(),
                bytes_out: failure.body.len() as u64,
                tokens: None,
                fast,
                token_usage: None,
            },
        )
        .await;
        return body_response(
            failure.status,
            failure.content_type.as_deref(),
            failure.body,
        );
    }

    state.metrics.exposed_errors.fetch_add(1, Ordering::Relaxed);

    let (failure_provider, failure_account) = last_attempted
        .map(|(provider, account)| (Some(provider), Some(account)))
        .unwrap_or((None, None));

    let response = match last_failure {
        Some(final_fail) if unclassified_kiro_payment => body_response(
            final_fail.status,
            final_fail.content_type.as_deref(),
            final_fail.body,
        ),
        Some(final_fail)
            if failure_is_limit_exhaustion(&final_fail.body)
                || (final_fail.status == StatusCode::PAYMENT_REQUIRED
                    && matches!(
                        classify_kiro_payment_error(&final_fail.body),
                        KiroPaymentClassification::QuotaExhausted(_)
                            | KiroPaymentClassification::SeatUnavailable
                    )) =>
        {
            // Every eligible account was tried and durably benched on the
            // same model cap. Hand the client a deterministic 503 with the
            // earliest known reset instead of the last upstream 429 body, so
            // agents can fall back immediately and retry on schedule.
            let canonical_model = route
                .as_ref()
                .map(|r| r.canonical_model.as_str())
                .or(plan.model.as_deref());
            tracing::warn!(
                event = "pool_exhaustion_response",
                account = ?failure_account,
                model = ?canonical_model,
                attempted = attempted.len(),
                status = final_fail.status.as_u16(),
                body = %loggable_upstream_body(&final_fail.body),
                "all accounts benched; answering 503 pool exhaustion"
            );
            exhaustion_failure_response(&pool, canonical_model)
        }
        Some(final_fail) => body_response(
            final_fail.status,
            final_fail.content_type.as_deref(),
            final_fail.body,
        ),
        None if plan.mode == RelayMode::OpenAiCompat && plan.client_stream => Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(compat::error_stream_body("all failover attempts failed"))
            .unwrap_or_else(|_| (StatusCode::BAD_GATEWAY, "upstream failure").into_response()),
        None => {
            // Reaching here means every attempt ended without an HTTP response,
            // which leaves the operator with a bare 502 and no account named.
            tracing::warn!(
                model = plan.model.as_deref().unwrap_or_default(),
                candidates = initial_eligible.len(),
                attempted = attempted.len(),
                "all failover attempts failed without an upstream response"
            );
            json_error(StatusCode::BAD_GATEWAY, "all failover attempts failed")
        }
    };
    let (parts, body) = response.into_parts();
    let bytes_out = http_body::Body::size_hint(&body).exact().unwrap_or(0);
    let response = Response::from_parts(parts, body);
    record_request_outcome(
        &state,
        OutcomeRecord {
            event_id: &event_id,
            occurred_at_ms,
            provider: failure_provider
                .map(|provider| provider.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            account: failure_account.as_deref(),
            model: plan.model.as_deref(),
            key_identifier: key_identifier.as_deref(),
            session: session.as_deref(),
            scoped_entry: scoped_entry.as_deref(),
            status: response.status().as_u16(),
            success: false,
            elapsed_ms: request_started.elapsed().as_millis() as u64,
            bytes_in: plan.original_body.len(),
            bytes_out,
            tokens: None,
            fast,
            token_usage: None,
        },
    )
    .await;
    response
}

#[cfg(test)]
mod in_place_retry_tests {
    use super::*;

    /// The whole point of the policy: a degenerate generation retries on the
    /// account that produced it, so a healthy peer and its warm prompt cache are
    /// never spent on a cause the peer did not have.
    #[test]
    fn a_degenerate_generation_retries_on_the_same_account() {
        let failure = "gemini_retry: Gemini generation failed: MALFORMED_FUNCTION_CALL";
        for used in 0..GEMINI_IN_PLACE_RETRY_LIMIT {
            assert!(retries_in_place(failure, used), "attempt {used}");
        }
    }

    /// The budget is finite: once it is spent the request must be free to fail
    /// over rather than pinning a broken account forever.
    #[test]
    fn the_in_place_budget_is_exhausted_at_the_limit() {
        let failure = "gemini_retry: Gemini generation failed: MALFORMED_FUNCTION_CALL";
        assert!(!retries_in_place(failure, GEMINI_IN_PLACE_RETRY_LIMIT));
        assert!(!retries_in_place(failure, GEMINI_IN_PLACE_RETRY_LIMIT + 7));
    }

    /// Every other failure keeps the normal failover path. A content verdict in
    /// particular must never pin the account: retrying it returns the same
    /// answer and only delays the client.
    #[test]
    fn any_other_failure_keeps_the_normal_failover() {
        for failure in [
            "Gemini generation failed: SAFETY",
            "upstream stall timeout",
            "stream truncated before finish reason",
            "resource_exhausted: quota spent",
            "",
        ] {
            assert!(!retries_in_place(failure, 0), "{failure}");
        }
    }
}

#[cfg(test)]
mod sse_frame_scanner_tests {
    use super::*;

    #[test]
    fn a_permission_error_event_is_reported_once() {
        let mut scanner = SseFrameScanner::default();
        let chunk = b"event: message_start\ndata: {}\n\nevent: error\ndata: {\"error\":{\"type\":\"permission_error\"}}\n\n";
        let found = scanner.push(chunk).expect("frame");
        assert!(found.contains("permission_error"));
        // Later enforcement frames are not reported twice.
        assert!(scanner
            .push(b"event: error\ndata: {\"error\":{\"type\":\"permission_error\"}}\n\n")
            .is_none());
    }

    #[test]
    fn ordinary_frames_are_ignored() {
        let mut scanner = SseFrameScanner::default();
        assert!(scanner
            .push(b"event: content_block_delta\ndata: {\"text\":\"hi\"}\n\n")
            .is_none());
    }

    #[test]
    fn frames_split_across_chunks_are_joined() {
        let mut scanner = SseFrameScanner::default();
        assert!(scanner.push(b"event: err").is_none());
        let found = scanner
            .push(b"or\ndata: {\"error\":{\"type\":\"permission_error\"}}\n\n")
            .expect("frame");
        assert!(found.contains("permission_error"));
    }

    #[test]
    fn crlf_frames_are_recognized() {
        let mut scanner = SseFrameScanner::default();
        let found = scanner
            .push(b"event: error\r\ndata: {\"error\":{\"type\":\"permission_error\"}}\r\n\r\n")
            .expect("frame");
        assert!(found.contains("permission_error"));
    }

    #[test]
    fn scanning_stops_after_the_limit() {
        let mut scanner = SseFrameScanner::default();
        let filler = vec![b'a'; SseFrameScanner::LIMIT];
        assert!(scanner.push(&filler).is_none());
        assert!(scanner
            .push(b"event: error\ndata: {\"error\":{\"type\":\"permission_error\"}}\n\n")
            .is_none());
    }
}

#[cfg(test)]
mod limit_exhaustion_tests {
    use super::*;

    #[test]
    fn retry_interval_zero_allows_ready_candidates_but_not_cooldown_wait() {
        assert_eq!(retry_round_wait_ms([1_000], 1_000, 0), Some(0));
        assert_eq!(retry_round_wait_ms([1_001], 1_000, 0), None);
        assert_eq!(retry_round_wait_ms([1_001, 1_000], 1_000, -1), Some(0));
        assert_eq!(retry_round_wait_ms([2_000], 1_000, 1), Some(1_000));
        assert_eq!(retry_round_wait_ms([2_001], 1_000, 1), None);
    }

    #[test]
    fn extra_round_statuses_are_exact() {
        for status in [403, 408, 429, 500, 502, 503, 504] {
            assert!(retry_status(status));
        }
        for status in [200, 400, 401, 402, 404, 501, 505] {
            assert!(!retry_status(status));
        }
    }

    #[test]
    fn cline_daily_free_limit_body_is_limit_exhaustion() {
        let body = br#"{"error":{"code":"INFERENCE_CAP_ERROR","message":"Error 429: Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 8h 48m"}}"#;
        assert!(failure_is_limit_exhaustion(body));
    }

    #[test]
    fn cline_cap_error_parsing_safe_from_overflow() {
        let body = br#"{"error":{"code":"INFERENCE_CAP_ERROR","message":"Error 429: Daily free limit reached on model z-ai/glm-5.3-flash. Try again in 999999999999999999h 999999999999999999m"}}"#;
        let parsed = parse_cline_cap_error(body);
        assert!(parsed.is_some());
        let (model, secs) = parsed.unwrap();
        assert_eq!(model, "z-ai/glm-5.3-flash");
        assert!(secs > 0 && secs <= MAX_COOLDOWN_SECS);
    }

    #[test]
    fn cline_cap_error_parsing_empty_model_rejected() {
        let body = br#"{"error":{"code":"INFERENCE_CAP_ERROR","message":"Error 429: Daily free limit reached on model  . Try again in 8h"}}"#;
        let parsed = parse_cline_cap_error(body);
        assert!(parsed.is_none());
    }

    #[test]
    fn other_429_bodies_are_not_limit_exhaustion() {
        assert!(!failure_is_limit_exhaustion(br#"{"error":"rate limited"}"#));
        assert!(!failure_is_limit_exhaustion(br#"{"error":{"code":1006}}"#));
        assert!(!failure_is_limit_exhaustion(b"not json"));
    }

    #[test]
    fn kiro_content_length_threshold_is_a_payload_error() {
        // Exact body kiro returns for an oversized conversation.
        let body = br#"{"message":"Input content length exceeds threshold.","reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#;
        assert!(failure_is_request_too_large(body));
    }

    #[test]
    fn payload_errors_do_not_match_unrelated_bodies() {
        assert!(!failure_is_request_too_large(
            br#"{"error":{"message":"invalid model","type":"invalid_request_error"}}"#
        ));
        assert!(!failure_is_request_too_large(
            br#"{"error":{"code":"insufficient_credits"}}"#
        ));
        assert!(!failure_is_request_too_large(b"not json"));
        assert!(!failure_is_request_too_large(b""));
        // Not UTF-8: must not panic.
        assert!(!failure_is_request_too_large(&[0xff, 0xfe, 0x00]));
    }

    #[test]
    fn insufficient_credits_bodies_are_detected() {
        assert!(failure_is_insufficient_credits(
            br#"{"code":"insufficient_credits","message":"Insufficient balance","current_balance":0.0}"#
        ));
        assert!(failure_is_insufficient_credits(
            br#"{"error":{"code":"insufficient_credits","message":"Insufficient balance"}}"#
        ));
        assert!(!failure_is_insufficient_credits(
            br#"{"code":"other_error","message":"nope"}"#
        ));
        assert!(!failure_is_insufficient_credits(b"not json"));
    }

    #[test]
    fn an_anthropic_credit_rejection_is_detected() {
        // The literal body a drained Anthropic key answered with (a 400, not a
        // 402): the key authenticates and the request is well-formed, so only
        // the balance is wrong.
        let live = br#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."},"request_id":"req_011Chmqiz6Av5buhzjrdPyDL"}"#;
        assert!(failure_is_insufficient_credits(live));
        assert!(
            failure_is_limit_exhaustion(live),
            "the post-loop gate must recognise it, or the pool answer is the raw 400"
        );
        assert!(failure_is_insufficient_credits(
            br#"{"error":{"type":"invalid_request_error","message":"Credit Balance Is Too Low"}}"#
        ));
        // Same error type, unrelated cause: a bad request must not bench an
        // account that is only being told its prompt is malformed.
        assert!(!failure_is_insufficient_credits(
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#
        ));
        assert!(!failure_is_insufficient_credits(
            br#"{"error":{"type":"invalid_request_error","message":"credit balance is fine"}}"#
        ));
        assert!(!failure_is_insufficient_credits(
            br#"{"error":{"message":"Your credit balance is too low"}}"#
        ));
        assert!(!failure_is_insufficient_credits(b"not json"));
        assert!(!failure_is_insufficient_credits(&[0xff, 0xfe, 0x00]));
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::config::GatewayConfig;

    struct ReviewRoot(std::path::PathBuf);
    impl Drop for ReviewRoot {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn counted_stream_records_cancel_error_and_eof_once() {
        use http_body_util::BodyExt;
        for end in [
            StreamEnd::Cancelled,
            StreamEnd::TransportError,
            StreamEnd::Eof,
        ] {
            let root = ReviewRoot(
                std::env::temp_dir().join(format!("relay-outcome-{}", uuid::Uuid::new_v4())),
            );
            std::fs::create_dir_all(&root.0).unwrap();
            std::fs::write(root.0.join("codex.json"), credential("codex")).unwrap();
            let state = Arc::new(
                AppState::new(&GatewayConfig {
                    auth_dir: root.0.clone(),
                    config_path: root.0.join("config.yaml"),
                    auth_refresh_enabled: false,
                    ..Default::default()
                })
                .unwrap(),
            );
            let member = state.pool.load().members[0].clone();
            let mut finalized = subscribe_finalizer(&state, member.id());
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
            let source = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|chunk| (chunk, rx))
            });
            let outcome = StreamedOutcome {
                _activity: member.begin_activity(),
                state: state.clone(),
                member: member.clone(),
                credential_token: member.access_token(),
                event_id: uuid::Uuid::new_v4().to_string(),
                occurred_at_ms: 1,
                provider: member.provider_name(),
                model: Some("test".into()),
                key_identifier: None,
                session: None,
                scoped_entry: None,
                upstream_capture: None,
                devin_outcome: None,
                status: 200,
                started: std::time::Instant::now(),
                bytes_in: 2,
                fast: false,
            };
            let mut body = Body::from_stream(CountedStream::new(
                Body::from_stream(source),
                outcome,
                state.monitor.track_in_flight(),
                None,
            ));
            tx.send(Ok(Bytes::from_static(
                b"data: {\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
            )))
            .await
            .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(member.ok_count.load(Ordering::Relaxed), 0);
            assert_eq!(state.metrics.served.load(Ordering::Relaxed), 0);
            if end == StreamEnd::Cancelled {
                drop(body);
            } else {
                if end == StreamEnd::TransportError {
                    tx.send(Err(std::io::Error::other("fixture failure")))
                        .await
                        .unwrap();
                }
                drop(tx);
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(5), body.collect())
                        .await
                        .unwrap();
                assert_eq!(result.is_ok(), end == StreamEnd::Eof);
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), finalized.recv())
                .await
                .unwrap()
                .unwrap();
            let status = match end {
                StreamEnd::Cancelled => 499,
                StreamEnd::TransportError => 502,
                StreamEnd::Eof => 200,
            };
            let history_state = state.clone();
            let (totals, status_totals) = tokio::task::spawn_blocking(move || {
                history_state.history.flush().unwrap();
                let totals = history_state
                    .history
                    .store()
                    .unwrap()
                    .query(&Default::default())
                    .unwrap()
                    .totals;
                let status_totals = history_state
                    .history
                    .store()
                    .unwrap()
                    .query(&crate::request_history::HistoryQuery {
                        status_codes: vec![status],
                        ..Default::default()
                    })
                    .unwrap()
                    .totals;
                (totals, status_totals)
            })
            .await
            .unwrap();
            assert_eq!(totals.requests, 1);
            assert_eq!(status_totals.requests, 1);
            assert_eq!(totals.successful_requests, u64::from(end == StreamEnd::Eof));
            assert_eq!(totals.failed_requests, u64::from(end != StreamEnd::Eof));
            assert_eq!(totals.total_tokens, 10);
            assert_eq!(
                member.ok_count.load(Ordering::Relaxed),
                u64::from(end == StreamEnd::Eof)
            );
            assert_eq!(
                member.fail_count.load(Ordering::Relaxed),
                u64::from(end != StreamEnd::Eof)
            );
            assert_eq!(
                state.metrics.served.load(Ordering::Relaxed),
                u64::from(end == StreamEnd::Eof)
            );
            assert_eq!(state.monitor.in_flight(), 0);
        }
    }

    /// Relays `chunks` through the Interactions usage hook and returns whether
    /// the body completed, with the recorded totals.
    async fn count_interactions(
        content_type: &'static str,
        chunks: Vec<Bytes>,
    ) -> (bool, crate::request_history::HistoryTotals) {
        use http_body_util::BodyExt;
        let root = ReviewRoot(
            std::env::temp_dir().join(format!("relay-interactions-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir_all(&root.0).unwrap();
        std::fs::write(root.0.join("codex.json"), credential("codex")).unwrap();
        let state = Arc::new(
            AppState::new(&GatewayConfig {
                auth_dir: root.0.clone(),
                config_path: root.0.join("config.yaml"),
                auth_refresh_enabled: false,
                ..Default::default()
            })
            .unwrap(),
        );
        let member = state.pool.load().members[0].clone();
        let mut finalized = subscribe_finalizer(&state, member.id());
        let source = futures::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>));
        let response = count_interactions_response(
            state.clone(),
            member.clone(),
            &crate::inbound::ResolvedAuth {
                identity: crate::inbound::AuthIdentity::Master,
                key_identifier: None,
            },
            &HeaderMap::new(),
            "test".into(),
            2,
            std::time::Instant::now(),
            member.begin_activity(),
            (
                [(header::CONTENT_TYPE, content_type)],
                Body::from_stream(source),
            )
                .into_response(),
        );
        let completed = response.into_body().collect().await.is_ok();
        tokio::time::timeout(std::time::Duration::from_secs(5), finalized.recv())
            .await
            .unwrap()
            .unwrap();
        let totals = tokio::task::spawn_blocking(move || {
            state.history.flush().unwrap();
            let store = state.history.store().unwrap();
            store.query(&Default::default()).unwrap().totals
        })
        .await
        .unwrap();
        (completed, totals)
    }

    #[tokio::test]
    async fn interactions_sse_usage_survives_text_and_malformed_frames() {
        let (completed, totals) = count_interactions(
            "text/event-stream",
            vec![
                Bytes::from_static(
                    b"data: {\"delta\":{\"text\":\"usage\"}}\n\ndata: {\"interaction\":{\"us",
                ),
                Bytes::from_static(
                    b"age\":{\"input_tokens\":7,\"output_tokens\":3}}}\n\ndata: {\"usage\":{\n\n",
                ),
            ],
        )
        .await;
        assert!(completed);
        assert_eq!((totals.input_tokens, totals.output_tokens), (7, 3));
    }

    #[tokio::test]
    async fn interactions_json_usage_is_read_up_to_the_body_limit() {
        const LIMIT: usize = 32 * 1024 * 1024;
        // Usage sits mid-body, out of reach of the head/tail fallback.
        let mut json = br#"{"a":""#.to_vec();
        json.resize(LIMIT / 2, b'x');
        json.extend_from_slice(br#"","usage":{"total_input_tokens":7,"output_tokens":3},"b":""#);
        json.resize(LIMIT - 2, b'x');
        json.extend_from_slice(br#""}"#);
        let body = Bytes::from(json);
        let chunks = vec![body.slice(..LIMIT / 2 + 5), body.slice(LIMIT / 2 + 5..)];

        let (completed, totals) = count_interactions("application/json", chunks.clone()).await;
        assert!(completed);
        assert_eq!((totals.input_tokens, totals.output_tokens), (7, 3));

        let oversized = [chunks, vec![Bytes::from_static(b" ")]].concat();
        let (completed, totals) = count_interactions("application/json", oversized).await;
        assert!(!completed);
        assert_eq!(totals.failed_requests, 1);
        assert_eq!(totals.total_tokens, 0);
    }

    #[test]
    fn kimi_replay_appends_text_and_thinking_with_non_string_fallback() {
        // Given: existing strings and non-string content fields on SSE blocks.
        let mut wire = String::new();
        for (index, block) in [
            serde_json::json!({"type": "text", "text": "prefix", "thinking": "thought"}),
            serde_json::json!({"type": "text", "text": 42}),
        ]
        .into_iter()
        .enumerate()
        {
            wire.push_str(&format!(
                "data: {}\n\n",
                serde_json::json!({"type": "content_block_start", "index": index, "content_block": block})
            ));
            for (kind, key) in [("text_delta", "text"), ("thinking_delta", "thinking")] {
                for text in ["\u{1f680}", "suffix"] {
                    let mut delta = serde_json::json!({"type": kind});
                    delta[key] = serde_json::json!(text);
                    wire.push_str(&format!(
                        "data: {}\n\n",
                        serde_json::json!({"type": "content_block_delta", "index": index, "delta": delta})
                    ));
                }
            }
        }
        wire.push_str("data: {\"type\":\"message_stop\"}\n\n");

        // When: the captured stream is reconstructed.
        let message = final_anthropic_message(wire.as_bytes()).unwrap();

        // Then: deltas append in order, replacing only non-string fields.
        assert_eq!(
            message["content"],
            serde_json::json!([
                {"type": "text", "text": "prefix\u{1f680}suffix", "thinking": "thought\u{1f680}suffix"},
                {"type": "text", "text": "\u{1f680}suffix", "thinking": "\u{1f680}suffix"}
            ])
        );
    }

    #[test]
    fn kimi_replay_rejects_oversized_block_index() {
        for index in [1024, 1_000_000_000, u64::MAX] {
            let wire = format!("data: {{\"type\":\"content_block_start\",\"index\":{index},\"content_block\":{{\"type\":\"text\",\"text\":\"x\"}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n");
            assert!(final_anthropic_message(wire.as_bytes()).is_none());
        }
        let wire = b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hello\"}}\n\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"name\":\"todo\",\"input\":{}}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let value = final_anthropic_message(wire).unwrap();
        assert_eq!(value["content"].as_array().unwrap().len(), 2);
        assert_eq!(value["content"][0]["text"], "hello");
        assert_eq!(value["content"][1]["name"], "todo");
    }

    #[tokio::test]
    async fn antigravity_nonstream_preserves_signed_generated_ids() {
        for shape in [compat::ReplyShape::Chat, compat::ReplyShape::Anthropic] {
            let ledger = compat::signature_ledger::SignatureLedger::in_memory();
            let replay = ledger.scope("gemini-test", "session-test");
            let wire = Bytes::from_static(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"todo\",\"args\":{}},\"thoughtSignature\":\"original-signature\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":3,\"totalTokenCount\":10}}\n\n");
            let value = collect_antigravity_once(
                wire,
                Box::pin(futures::stream::empty()),
                compat::ProtocolSession {
                    protocol: compat::Protocol::Antigravity,
                    cursor_reply: None,
                    replay: Some(replay.clone()),
                    gemini_tool_names: None,
                },
                "gemini-test".into(),
                1,
                shape,
            )
            .await
            .unwrap();
            let id = if shape == compat::ReplyShape::Chat {
                value["choices"][0]["message"]["tool_calls"][0]["id"]
                    .as_str()
                    .unwrap()
            } else {
                value["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|v| v["type"] == "tool_use")
                    .unwrap()["id"]
                    .as_str()
                    .unwrap()
            };
            assert_eq!(
                replay.recall(id, "todo", "{}").as_deref(),
                Some("original-signature")
            );
            let next = compat::gemini::openai_to_gemini_with_replay(&serde_json::json!({
                "model":"gemini-test", "messages":[
                    {"role":"user","content":"use todo"},
                    {"role":"assistant","tool_calls":[{"id":id,"type":"function","function":{"name":"todo","arguments":"{}"}}]},
                    {"role":"tool","tool_call_id":id,"name":"todo","content":"done"}
                ]
            }), &replay).unwrap();
            assert_eq!(
                next["contents"][1]["parts"][0]["thoughtSignature"],
                "original-signature"
            );
        }
    }

    fn chunked_response(status: StatusCode, extra: bool) -> reqwest::Response {
        let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
        let count = MAX_BUFFERED_UPSTREAM_BYTES / chunk.len() + usize::from(extra);
        let chunks =
            futures::stream::iter((0..count).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
        reqwest::Response::from(
            http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(reqwest::Body::wrap_stream(chunks))
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn buffered_upstream_limits_cover_chunked_errors() {
        assert_eq!(
            bounded_response_bytes(chunked_response(StatusCode::OK, false))
                .await
                .unwrap()
                .len(),
            MAX_BUFFERED_UPSTREAM_BYTES
        );
        assert!(
            bounded_response_bytes(chunked_response(StatusCode::OK, true))
                .await
                .is_err()
        );
        let failure = extract_failure(chunked_response(StatusCode::BAD_REQUEST, true), 400).await;
        assert_eq!(failure.status, StatusCode::BAD_GATEWAY);
        assert!(failure.body.len() < 1024);
    }

    #[tokio::test]
    async fn buffered_json_adapters_reject_oversized_success() {
        for (kind, protocol) in [
            ("claude", compat::Protocol::Anthropic),
            ("vertex", compat::Protocol::Antigravity),
        ] {
            let root = ReviewRoot(
                std::env::temp_dir().join(format!("relay-limit-{}", uuid::Uuid::new_v4())),
            );
            std::fs::create_dir_all(&root.0).unwrap();
            std::fs::write(root.0.join(format!("{kind}.json")), credential(kind)).unwrap();
            let state = AppState::new(&GatewayConfig {
                auth_dir: root.0.clone(),
                config_path: root.0.join("config.yaml"),
                auth_refresh_enabled: false,
                ..Default::default()
            })
            .unwrap();
            let member = state.pool.load().members[0].clone();
            let plan = build_plan(
                RelayMode::OpenAiCompat,
                "/v1/chat/completions",
                Bytes::from_static(
                    b"{\"model\":\"test\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}",
                ),
                None,
            )
            .unwrap();
            let state = Arc::new(state);
            let result = finish_success(
                &state,
                &member,
                &plan,
                &HeaderMap::new(),
                chunked_response(StatusCode::OK, true),
                200,
                1,
                compat::ProtocolSession {
                    protocol,
                    cursor_reply: None,
                    replay: None,
                    gemini_tool_names: None,
                },
                &Bytes::new(),
                false,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(member.ok_count.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn body_affinity_key_extracts_expected_fields() {
        // Top-level fields
        assert_eq!(
            body_affinity_key(br#"{"conversation_id":"c1"}"#).as_deref(),
            Some("body-id-c1")
        );
        assert_eq!(
            body_affinity_key(br#"{"conversation-id":"c2"}"#).as_deref(),
            Some("body-id-c2")
        );
        assert_eq!(
            body_affinity_key(br#"{"thread_id":"t1"}"#).as_deref(),
            Some("body-id-t1")
        );
        assert_eq!(
            body_affinity_key(br#"{"thread-id":"t2"}"#).as_deref(),
            Some("body-id-t2")
        );
        assert_eq!(
            body_affinity_key(br#"{"session_id":"s1"}"#).as_deref(),
            Some("body-id-s1")
        );
        assert_eq!(
            body_affinity_key(br#"{"session-id":"s2"}"#).as_deref(),
            Some("body-id-s2")
        );

        // Metadata fields
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"thread_id":"m-t1"}}"#).as_deref(),
            Some("body-id-m-t1")
        );
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"thread-id":"m-t2"}}"#).as_deref(),
            Some("body-id-m-t2")
        );
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"conversation_id":"m-c1"}}"#).as_deref(),
            Some("body-id-m-c1")
        );
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"conversation-id":"m-c2"}}"#).as_deref(),
            Some("body-id-m-c2")
        );
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"session_id":"m-s1"}}"#).as_deref(),
            Some("body-id-m-s1")
        );
        assert_eq!(
            body_affinity_key(br#"{"metadata":{"session-id":"m-s2"}}"#).as_deref(),
            Some("body-id-m-s2")
        );

        // User prefix matches
        assert_eq!(
            body_affinity_key(br#"{"user":"session_user1"}"#).as_deref(),
            Some("body-id-session_user1")
        );
        assert_eq!(
            body_affinity_key(br#"{"user":"conv_user2"}"#).as_deref(),
            Some("body-id-conv_user2")
        );
        assert_eq!(
            body_affinity_key(br#"{"user":"thread_user3"}"#).as_deref(),
            Some("body-id-thread_user3")
        );

        // User string that does not match prefixes
        assert_eq!(body_affinity_key(br#"{"user":"regular_user"}"#), None);

        // First user message extraction differentiates sessions sharing identical system prompts
        let sess_a = br#"{"messages":[{"role":"system","content":"Shared persona instructions"},{"role":"user","content":"Task A: audit"}]}"#;
        let sess_b = br#"{"messages":[{"role":"system","content":"Shared persona instructions"},{"role":"user","content":"Task B: refactor"}]}"#;
        let key_a = body_affinity_key(sess_a);
        let key_b = body_affinity_key(sess_b);
        assert!(key_a.is_some(), "key_a should be extracted");
        assert!(key_b.is_some(), "key_b should be extracted");
        assert_ne!(
            key_a, key_b,
            "sessions with distinct first user turns must not collide"
        );

        // User message with multipart array content
        let sess_multipart = br#"{"messages":[{"role":"system","content":"Sys"},{"role":"user","content":[{"type":"text","text":"Task A: audit"}]}]}"#;
        assert_eq!(
            body_affinity_key(sess_multipart),
            key_a,
            "multipart text matches plain text content"
        );

        // Blank, empty, or missing
        assert_eq!(body_affinity_key(br#"{"conversation_id":""}"#), None);
        assert_eq!(body_affinity_key(br#"{"conversation_id":"  "}"#), None);
        assert_eq!(body_affinity_key(br#"{"other_field":"val"}"#), None);
        assert_eq!(body_affinity_key(b"not json"), None);
        assert_eq!(body_affinity_key(b"[]"), None);
    }

    #[test]
    fn hierarchy_affinity_principal_isolated_for_master_and_scoped_callers() {
        let master_one = crate::inbound::ResolvedAuth {
            identity: crate::inbound::AuthIdentity::Master,
            key_identifier: Some("caller-one".to_string()),
        };
        let master_two = crate::inbound::ResolvedAuth {
            identity: crate::inbound::AuthIdentity::Master,
            key_identifier: Some("caller-two".to_string()),
        };
        let no_key = crate::inbound::ResolvedAuth {
            identity: crate::inbound::AuthIdentity::Master,
            key_identifier: None,
        };
        assert_ne!(
            auth_affinity_principal(&master_one, master_one.key_identifier.as_deref()),
            auth_affinity_principal(&master_two, master_two.key_identifier.as_deref())
        );
        assert_eq!(auth_affinity_principal(&no_key, None), "master");
        assert_eq!(
            auth_affinity_principal(
                &crate::inbound::ResolvedAuth {
                    identity: crate::inbound::AuthIdentity::Unrestricted,
                    key_identifier: None,
                },
                None,
            ),
            "unrestricted"
        );
    }

    #[test]
    fn body_prefix_affinity_skips_bodies_below_the_cacheable_threshold() {
        let small = br#"{"model":"codex","messages":[{"role":"user","content":"hi"}]}"#;
        assert_eq!(body_prefix_affinity_key(small), None);
    }

    #[test]
    fn body_prefix_affinity_is_decided_by_the_stable_head_alone() {
        let mut base = vec![b'x'; 6144];
        base[..8].copy_from_slice(b"{\"model\"");
        let head_key = body_prefix_affinity_key(&base).expect("large body gets a key");

        let mut tail_changed = base.clone();
        tail_changed[3000] = b'!';
        assert_eq!(
            body_prefix_affinity_key(&tail_changed).as_deref(),
            Some(head_key.as_str()),
            "changes beyond the hashed head must not rebind the account"
        );

        let mut head_changed = base;
        head_changed[0] = b'y';
        assert_ne!(
            body_prefix_affinity_key(&head_changed).as_deref(),
            Some(head_key.as_str()),
            "different heads may bind different accounts"
        );
    }

    fn credential(kind: &str) -> String {
        let extra = match kind {
            "codex" => {
                r#""account_id":"acc","id_token":"id","last_refresh":"2026-01-01T00:00:00Z","#
            }
            "antigravity" => r#""project_id":"project","#,
            "vertex" => r#""project_id":"project","location":"us-central1","#,
            "kiro" => r#""region":"us-east-1","#,
            _ => "",
        };
        format!(
            r#"{{{extra}"identity_slug":"{kind}","access_token":"token","refresh_token":"refresh","email":"{kind}@test.invalid","expired":"2099-01-01T00:00:00Z","type":"{kind}"}}"#
        )
    }

    fn six_provider_state() -> (AppState, std::path::PathBuf) {
        let auth_dir = std::env::temp_dir().join(format!(
            "mahoquot-routing-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        for kind in ["codex", "antigravity", "claude", "cursor", "kiro", "vertex"] {
            std::fs::write(auth_dir.join(format!("{kind}-test.json")), credential(kind))
                .expect("write credential");
        }
        let config = GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        };
        (AppState::new(&config).expect("state"), auth_dir)
    }

    fn state_with_credentials(
        tag: &str,
        credentials: &[(&str, String)],
    ) -> (AppState, std::path::PathBuf) {
        let auth_dir = std::env::temp_dir().join(format!(
            "mahoquot-routing-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");
        for (file, contents) in credentials {
            std::fs::write(auth_dir.join(file), contents).expect("write credential");
        }
        let config = GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        };
        (AppState::new(&config).expect("state"), auth_dir)
    }

    #[tokio::test]
    async fn a_credit_blocked_pool_reports_a_credit_block_not_a_daily_reset() {
        let (state, auth_dir) = state_with_credentials(
            "credit-block",
            &[("generic-cline.json", cline_credential("cline-a"))],
        );
        let pool = state.pool.load_full();
        assert_eq!(
            pool.members.len(),
            1,
            "the cline fixture is the only account"
        );

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 300) * 1000;
        let member = pool.members[0].clone();
        bench_cline_cap(&member, model, Some(model), until);
        label_credit_bench(&member, model, Some(model), until);

        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("out of credit"), "{text}");
        assert!(text.contains("add credits to resume"), "{text}");
        assert!(!text.contains("daily-exhausted"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn a_timed_quota_bench_keeps_the_daily_wording() {
        let (state, auth_dir) = state_with_credentials(
            "timed-quota",
            &[("generic-cline.json", cline_credential("cline-b"))],
        );
        let pool = state.pool.load_full();

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 300) * 1000;
        let member = pool.members[0].clone();
        bench_cline_cap(&member, model, Some(model), until);

        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("daily-exhausted"), "{text}");
        assert!(!text.contains("out of credit"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn a_transient_rate_limit_is_not_reported_as_a_daily_exhaustion() {
        let (state, auth_dir) = state_with_credentials(
            "transient",
            &[("generic-cline.json", cline_credential("cline-t"))],
        );
        let pool = state.pool.load_full();

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 120) * 1000;
        let member = pool.members[0].clone();
        bench_exhausted_quota(
            &member,
            Some(model),
            until,
            crate::account::BenchKind::RateLimited,
        );

        // A two-minute cooldown cannot be a daily cap, so the response must
        // describe the rate limit instead of inventing an exhaustion.
        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("temporarily rate-limited"), "{text}");
        assert!(!text.contains("daily-exhausted"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn clearing_the_model_bench_releases_the_exhaustion_refusal() {
        let (state, auth_dir) = state_with_credentials(
            "bench-clear",
            &[("generic-cline.json", cline_credential("cline-bc"))],
        );
        let pool = state.pool.load_full();

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 120) * 1000;
        let member = pool.members[0].clone();
        bench_exhausted_quota(
            &member,
            Some(model),
            until,
            crate::account::BenchKind::RateLimited,
        );
        assert!(earliest_exhaustion_reset_unix_secs(&pool, Some(model)).is_some());

        member.clear_model_quota_bench(model, now_unix_secs() * 1000);
        assert_eq!(
            earliest_exhaustion_reset_unix_secs(&pool, Some(model)),
            None,
            "a cleared bench must stop refusing the model"
        );

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn an_unrecorded_bench_keeps_the_conservative_wording() {
        let (state, auth_dir) = state_with_credentials(
            "unrecorded",
            &[("generic-cline.json", cline_credential("cline-u"))],
        );
        let pool = state.pool.load_full();

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 300) * 1000;
        let member = pool.members[0].clone();
        // Bench with a deadline but no recorded cause, the shape a bench had
        // before the cause was tracked. The response must not guess.
        assert!(member.set_group_cooldown(model, until));

        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("daily-exhausted"), "{text}");
        assert!(!text.contains("temporarily rate-limited"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn the_reset_estimate_ignores_accounts_that_cannot_serve_the_model() {
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();

        let codex = pool
            .members
            .iter()
            .find(|member| member.provider_name() == "codex")
            .expect("the codex fixture is loaded")
            .clone();
        bench_exhausted_quota(
            &codex,
            None,
            (now_unix_secs() + 9_999) * 1000,
            crate::account::BenchKind::RateLimited,
        );

        // A Codex cooldown says nothing about a Gemini request, so advertising
        // it as the reset time would point the client at the wrong window.
        assert_eq!(
            earliest_exhaustion_reset_unix_secs(&pool, Some("gemini-4-neon-high")),
            None,
            "a cooldown on an account that cannot serve the model is not a reset"
        );
        assert!(
            earliest_exhaustion_reset_unix_secs(&pool, Some("gpt-5.6-sol")).is_some(),
            "the same cooldown still counts for a model that account serves"
        );

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    #[tokio::test]
    async fn one_account_on_a_timed_quota_stops_the_pool_claiming_credit() {
        let (state, auth_dir) = state_with_credentials(
            "mixed-block",
            &[
                ("generic-cline-a.json", cline_credential("cline-x")),
                ("generic-cline-b.json", cline_credential("cline-y")),
            ],
        );
        let pool = state.pool.load_full();
        assert_eq!(pool.members.len(), 2);

        let model = "z-ai/glm-5.3-flash";
        let until = (now_unix_secs() + 300) * 1000;
        let credit_blocked = &pool.members[0];
        let timed_quota = &pool.members[1];
        bench_cline_cap(credit_blocked, model, Some(model), until);
        label_credit_bench(credit_blocked, model, Some(model), until);
        bench_cline_cap(timed_quota, model, Some(model), until);

        // Claiming "out of credit" here would swap one false blanket statement
        // for the opposite one: only half the pool is short of credit.
        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("daily-exhausted"), "{text}");
        assert!(!text.contains("out of credit"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    fn cline_credential(slug: &str) -> String {
        serde_json::json!({
            "type": "generic",
            "identity_slug": slug,
            "provider": "cline",
            "label": "Cline",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture-cline",
        })
        .to_string()
    }

    fn anthropic_api_credential(slug: &str, model: &str) -> String {
        serde_json::json!({
            "type": "claude",
            "label": slug,
            "models": [model],
            "api_key": "fixture-anthropic",
        })
        .to_string()
    }

    #[test]
    fn console_and_subscription_routes_are_disjoint_and_preserve_scoped_order() {
        let model = "claude-opus-5-6-api";
        let plain = "claude-opus-5-6";
        let (state, dir) = state_with_credentials(
            "console-routing",
            &[
                ("claude-sub.json", credential("claude")),
                ("claude-a.json", anthropic_api_credential("key1", model)),
                ("claude-b.json", anthropic_api_credential("key2", model)),
            ],
        );
        let _root = ReviewRoot(dir);
        let pool = state.pool.load_full();
        let scope = serde_json::from_value(serde_json::json!({
            "id":"api-key-lane", "name":"api-key-lane", "key_identifier":"test", "key_prefix":"test",
            "allowed_accounts":["key1", "key2"]
        })).unwrap();
        for (name, expected) in [(model, vec!["key1", "key2"]), (plain, vec!["claude"])] {
            let route = resolve_route(&pool, Some(name), None).unwrap().unwrap();
            let eligible = |scope| {
                eligible_indices(&pool, Some(&route), Some(name), 0, None, scope, &state)
                    .into_iter()
                    .map(|i| pool.members[i].id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(eligible(None), expected);
            let members = pool.routable_accounts_for_model(name);
            assert_eq!(
                members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                eligible(Some(&scope)),
                if name == model { expected } else { vec![] }
            );
        }
        let visible = crate::models_route::scoped_model_entries(&pool, &scope);
        assert_eq!(
            visible.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![model]
        );
    }

    #[test]
    fn console_keys_use_the_anthropic_adapter_without_subscription_identity() {
        let model = "claude-opus-5-6-api";
        let (state, dir) = state_with_credentials(
            "console-wire",
            &[("claude-key.json", anthropic_api_credential("key1", model))],
        );
        let _root = ReviewRoot(dir);
        let pool = state.pool.load_full();
        let member = &pool.members[0];
        member.reload_from_file().unwrap();
        assert!(member.claude_device_id.is_empty());
        assert!(member.upstream_override.is_none());
        let headers = member.build_upstream_headers();
        assert_eq!(headers.len(), 3);
        assert!(headers.contains(&("x-api-key".into(), "fixture-anthropic".into())));
        assert!(headers.contains(&("anthropic-version".into(), "2023-06-01".into())));
        let request = serde_json::json!({"model":model, "messages":[
            {"role":"user", "content":"hi"},
            {"role":"assistant", "content":"hello", "reasoning_content":"",
             "reasoning_signature":"EgAAAAAAAAAAAAAAAAAAAAAA"},
            {"role":"user", "content":"again"}
        ]});
        let plan = build_plan(
            RelayMode::OpenAiCompat,
            "/v1/chat/completions",
            Bytes::from(request.to_string()),
            None,
        )
        .unwrap();
        let route = resolve_route(&pool, Some(model), None).unwrap().unwrap();
        let target = resolve_target(
            &pool,
            member,
            "fixture-anthropic",
            &plan,
            &route.provider_classes[0].upstream_model,
            None,
            &mut LazyBodyAffinity::default(),
            &state,
            &HeaderMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(target.url, "https://api.anthropic.com/v1/messages");
        assert!(target.headers.is_none());
        let sent: serde_json::Value = serde_json::from_slice(&target.body).unwrap();
        assert_eq!(sent["model"], "claude-opus-5-6");
        assert!(sent.get("system").is_none());
        assert_eq!(
            sent["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        assert!(compat::claude::uses_thinking_block_binding_bytes(
            &target.body
        ));
    }

    #[tokio::test]
    async fn an_out_of_credit_anthropic_key_is_benched_and_reports_a_credit_block() {
        let model = "claude-opus-5-6-api";
        let (state, auth_dir) = state_with_credentials(
            "anthropic-credit",
            &[(
                "generic-claude-api.json",
                anthropic_api_credential("ant-a", model),
            )],
        );
        let pool = state.pool.load_full();
        assert_eq!(
            pool.members.len(),
            1,
            "the anthropic fixture is the only account"
        );
        let member = pool.members[0].clone();
        let now_ms = now_unix_secs() * 1000;
        assert!(
            member.group_available(model, now_ms),
            "the fixture starts routable"
        );

        // Exactly what the failover arm does on a live credit rejection.
        let until_unix_ms = now_ms + CLINE_CREDIT_BACKOFF_SECS * 1000;
        bench_exhausted_quota_for_model(
            &member,
            Some(model),
            until_unix_ms,
            crate::account::BenchKind::OutOfCredit,
        );

        assert_eq!(
            member.bench_kind_for_model(model, now_ms),
            Some(crate::account::BenchKind::OutOfCredit),
            "the bench must carry its cause, or the pool answer cannot name it"
        );
        assert!(
            !member.group_available(model, now_ms),
            "a benched account must drop out of this request's remaining walk"
        );

        let text = read_body(exhaustion_failure_response(&pool, Some(model))).await;
        assert!(text.contains("out of credit"), "{text}");
        assert!(text.contains("add credits to resume"), "{text}");
        assert!(!text.contains("daily-exhausted"), "{text}");

        let _ = std::fs::remove_dir_all(auth_dir);
    }

    async fn read_body(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn loggable_upstream_body_bounds_and_flattens_the_payload() {
        let body = format!("{{\"reason\":\"MONTHLY_REQUEST_COUNT\",\"detail\":\"{}\"}}", "x".repeat(900));
        let out = loggable_upstream_body(body.as_bytes());
        assert!(
            out.chars().count() <= 512,
            "the snippet must stay bounded, got {} chars",
            out.chars().count()
        );
        assert!(out.contains("MONTHLY_REQUEST_COUNT"));
        assert!(!out.contains('\n'), "newlines must be escaped: {out}");
    }

    #[test]
    fn loggable_upstream_body_redacts_bearer_material() {
        let out = loggable_upstream_body(
            b"{\"error\":\"denied\",\"authorization\":\"Bearer sk-secret-value\"}",
        );
        assert!(!out.contains("sk-secret-value"), "bearer material must be redacted: {out}");
        assert!(out.contains("[redacted]"), "the redaction marker must remain: {out}");
    }

    #[test]
    fn explicit_alias_wins_over_a_longer_catalog_model_name() {
        // Given: an operator alias that happens to prefix another model name.
        let (state, auth_dir) = six_provider_state();
        let mut pool = (*state.pool.load_full()).clone();
        let mut registry = (*pool.registry).clone();
        registry.aliases.insert(
            mahoquot_registry::ModelId::new("claude-sonnet").unwrap(),
            mahoquot_registry::ModelAliasRule {
                alias: mahoquot_registry::ModelId::new("claude-sonnet").unwrap(),
                target: mahoquot_registry::ModelId::new("claude-3-7-sonnet-20250219").unwrap(),
                provider_id: None,
            },
        );
        pool.registry = Arc::new(registry);

        // When: resolving the explicit alias.
        let route = resolve_route(&pool, Some("claude-sonnet"), None)
            .unwrap()
            .unwrap();

        // Then: shorthand matching must not override the configured target.
        assert_eq!(route.canonical_model, "claude-3-7-sonnet-20250219");
        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn a_thinking_variant_is_judged_by_the_base_it_routes_to() {
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();
        let thinking = pool
            .registry
            .models()
            .keys()
            .map(|id| id.as_str().to_string())
            .find(|id| {
                id.strip_suffix("-thinking").is_some_and(|base| {
                    mahoquot_registry::ModelId::new(base)
                        .is_ok_and(|base| pool.registry.models().contains_key(&base))
                }) && !eligible_account_ids_for_model(&state, id, 0).is_empty()
            })
            .expect("a servable -thinking variant with a registered base");
        let base = thinking.strip_suffix("-thinking").unwrap();

        // when every account is told by its upstream that the base does not exist
        for member in &pool.members {
            member.mark_model_unsupported(base);
        }

        // then the variant, which routes to the base, is not advertised either
        assert!(
            eligible_account_ids_for_model(&state, &thinking, 0).is_empty(),
            "{thinking} routes to {base} and must follow its exclusion"
        );

        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn dash_level_models_route_to_the_registered_base() {
        let (state, auth_dir) = six_provider_state();
        let base = resolve_route(&state.pool.load_full(), Some("claude-opus-5"), None)
            .unwrap()
            .unwrap();

        for level in ["low", "medium", "high"] {
            let model = format!("claude-opus-5-{level}");
            let route = resolve_route(&state.pool.load_full(), Some(&model), None)
                .unwrap()
                .unwrap_or_else(|| panic!("{model} must resolve"));
            assert_eq!(
                route.canonical_model, base.canonical_model,
                "{model} must route as its base model"
            );
        }

        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn a_dash_suffix_stays_part_of_a_registered_model_name() {
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();

        for registered in pool.registry.models().keys() {
            let name = registered.as_str();
            let Some((prefix, level)) = split_dash_level(name) else {
                continue;
            };
            let route = resolve_route(&pool, Some(name), None).unwrap().unwrap();
            assert_eq!(
                route.canonical_model, name,
                "{name} is registered and must not be split into {prefix}({level})"
            );
        }

        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn a_dash_level_becomes_the_parenthesised_thinking_suffix() {
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();

        let body = Bytes::from(r#"{"model":"claude-opus-5-high","messages":[]}"#);
        let body = normalize_dash_level_model(body, &pool);
        let plan = build_plan(RelayMode::OpenAiCompat, "/v1/chat/completions", body, None).unwrap();
        let translated = compat::openai_to_codex_with_cache_key(&plan.original_body, None).unwrap();
        assert_eq!(translated.model, "claude-opus-5");
        let sent: serde_json::Value = serde_json::from_slice(&translated.body).unwrap();
        assert_eq!(
            sent["reasoning"]["effort"].as_str(),
            Some("high"),
            "the dash level must reach upstream as a thinking level"
        );

        for registered in ["gemini-4-hydrogen-high", "claude-opus-5"] {
            let body = Bytes::from(format!(r#"{{"model":"{registered}","messages":[]}}"#));
            let body = normalize_dash_level_model(body, &pool);
            assert_eq!(
                body.as_ref(),
                format!(r#"{{"model":"{registered}","messages":[]}}"#).as_bytes(),
                "{registered} is a registered name and must stay intact"
            );
        }

        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn prefixed_requests_cannot_bypass_model_exclusions() {
        // Given: both a known and a future Claude model explicitly excluded.
        let (state, auth_dir) = six_provider_state();
        let mut pool = (*state.pool.load_full()).clone();
        let mut registry = (*pool.registry).clone();
        for model in ["claude-3-7-sonnet-20250219", "claude-opus-5"] {
            registry
                .exclusions
                .insert(mahoquot_registry::ModelExclusionRule {
                    model_id: mahoquot_registry::ModelId::new(model).unwrap(),
                    provider_id: None,
                });
        }
        pool.registry = Arc::new(registry);

        // When: clients address either model through an official prefix.
        for model in [
            "anthropic-claude-3-7-sonnet-20250219",
            "anthropic-claude-opus-5",
        ] {
            let result = resolve_route(&pool, Some(model), None);

            // Then: a fallback cannot erase the explicit exclusion.
            assert!(matches!(
                result,
                Err(mahoquot_registry::RegistryError::ModelExcluded { .. })
            ));
        }
        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn unrelated_model_prefix_does_not_select_a_catalog_variant() {
        // Given: Codex accepts unknown model IDs verbatim.
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();

        // When: an ID is a prefix of several catalog models but is not an alias.
        let route = resolve_route(&pool, Some("gpt"), None).unwrap().unwrap();

        // Then: do not silently substitute a different model.
        assert_eq!(route.canonical_model, "gpt");
        std::fs::remove_dir_all(auth_dir).unwrap();
    }

    #[test]
    fn resolved_routes_preserve_virtual_ids_and_provider_upstream_ids() {
        let (state, auth_dir) = six_provider_state();
        let pool = state.pool.load_full();

        let kiro = resolve_route(&pool, Some("kiro/claude-opus-5.5"), None)
            .unwrap()
            .unwrap();
        assert_eq!(kiro.canonical_model, "kiro/claude-opus-5.5");
        assert_eq!(
            kiro.provider_classes[0].binding.provider_id.as_str(),
            "kiro"
        );
        assert_eq!(kiro.provider_classes[0].upstream_model, "claude-opus-5.5");

        let cursor = resolve_route(&pool, Some("cursor/auto-cost"), None)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.canonical_model, "cursor/auto-cost");
        assert_eq!(
            cursor.provider_classes[0].binding.provider_id.as_str(),
            "cursor"
        );
        assert_eq!(cursor.provider_classes[0].upstream_model, "auto-cost");

        let vertex = resolve_route(&pool, Some("gemini-2.5-flash"), None)
            .unwrap()
            .unwrap();
        assert_eq!(
            vertex.provider_classes[0].binding.provider_id.as_str(),
            "vertex"
        );

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn generic_account_models_become_exact_discovered_bindings() {
        let generic = serde_json::json!({
            "type": "generic",
            "identity_slug": "deepseek-a",
            "provider": "deepseek",
            "label": "DeepSeek",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture",
            "models": ["deepseek-chat"]
        })
        .to_string();
        let (state, auth_dir) =
            state_with_credentials("generic-discovered", &[("generic.json", generic)]);
        let pool = state.pool.load_full();
        let route = resolve_route(&pool, Some("deepseek-chat"), None)
            .unwrap()
            .unwrap();
        assert_eq!(
            route.provider_classes[0].binding.provider_id.as_str(),
            "deepseek"
        );
        assert_eq!(
            route.provider_classes[0].binding.policy,
            mahoquot_registry::ProviderPolicy::Discovered
        );
        let other = resolve_route(&pool, Some("other-deepseek-model"), None)
            .unwrap()
            .unwrap();
        assert!(other.provider_classes.is_empty());
        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn unknown_model_uses_codex_only_when_a_codex_account_is_loaded() {
        let (with_codex, with_dir) =
            state_with_credentials("unknown-codex", &[("codex.json", credential("codex"))]);
        let route = resolve_route(&with_codex.pool.load_full(), Some("new-open-model"), None)
            .unwrap()
            .unwrap();
        assert_eq!(route.provider_classes.len(), 1);
        assert_eq!(
            route.provider_classes[0].binding.provider_id.as_str(),
            "codex"
        );

        let (without_codex, without_dir) =
            state_with_credentials("unknown-claude", &[("claude.json", credential("claude"))]);
        let route = resolve_route(
            &without_codex.pool.load_full(),
            Some("new-open-model"),
            None,
        )
        .unwrap()
        .unwrap();
        assert!(route.provider_classes.is_empty());

        std::fs::remove_dir_all(with_dir).ok();
        std::fs::remove_dir_all(without_dir).ok();
    }

    #[test]
    fn eligibility_applies_unsupported_health_scheduler_and_api_key_binding() {
        let credential_a = credential("codex").replace(
            "\"identity_slug\":\"codex\"",
            "\"identity_slug\":\"codex-a\"",
        );
        let credential_b = credential("codex").replace(
            "\"identity_slug\":\"codex\"",
            "\"identity_slug\":\"codex-b\"",
        );
        let (state, auth_dir) = state_with_credentials(
            "filters",
            &[("a.json", credential_a), ("b.json", credential_b)],
        );
        let pool = state.pool.load_full();
        let route = resolve_route(&pool, Some("gpt-5.6-sol"), None)
            .unwrap()
            .unwrap();

        pool.members[0].mark_model_unsupported("gpt-5.6-sol");
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("gpt-5.6-sol"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![1]);

        pool.members[0].unsupported_models.write().unwrap().clear();
        pool.members[0].set_health(Health::AuthFailed);
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("gpt-5.6-sol"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![1]);

        pool.members[0].set_health(Health::Available);
        state.scheduler.reserve("fixture", "codex-a").unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("gpt-5.6-sol"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![1]);

        let account_binding = crate::management::settings::ApiKeyBinding {
            key_identifier: "fixture".to_string(),
            account: Some("codex-a".to_string()),
            provider: None,
        };
        assert!(eligible_indices(
            &pool,
            Some(&route),
            Some("gpt-5.6-sol"),
            0,
            Some(&account_binding),
            None,
            &state,
        )
        .is_empty());
        state.scheduler.release("fixture");
        assert_eq!(
            eligible_indices(
                &pool,
                Some(&route),
                Some("gpt-5.6-sol"),
                0,
                Some(&account_binding),
                None,
                &state,
            ),
            vec![0]
        );

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn default_routing_never_selects_an_account_that_rejects_the_requested_model() {
        let (state, auth_dir) = six_provider_state();
        let hint = SessionHint { affinity_key: None };

        let pool = state.pool.load_full();
        for model in [
            "gpt-5.6-sol",
            "gemini-3.7-flash-high",
            "claude-sonnet-4-5-20250929",
            "kiro/claude-opus-5.5",
            "cursor/auto",
        ] {
            let route = resolve_route(&pool, Some(model), None).unwrap().unwrap();
            let eligible =
                eligible_indices(&pool, Some(&route), Some(model), 0, None, None, &state);
            let selected = select_index(&state, &pool, &hint, &eligible, &[]).expect("selection");
            let provider = provider_for_member(&route, &pool.members[selected]).unwrap();
            assert_eq!(
                member_provider_id(&pool.members[selected]).as_ref(),
                Some(&provider.binding.provider_id),
                "model {model} was routed outside its resolved binding"
            );
        }

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn anthropic_and_nekos_prefix_routes_exclusively_to_official_vs_relay_accounts() {
        let official_cred = r#"{
            "type": "claude",
            "email": "sookyoung91@gmail.com",
            "identity_slug": "claude-official",
            "access_token": "token1",
            "refresh_token": "refresh1",
            "expired": "2099-01-01T00:00:00Z",
            "upstream_override": "https://ccapi.labs.mengmota.com/anthropic"
        }"#;
        let nekos_cred = r#"{
            "type": "claude",
            "email": "claude-ccapi",
            "identity_slug": "claude-ccapi",
            "api_key": "sk-clb-secret",
            "upstream_override": "https://ccapi.labs.mengmota.com/anthropic",
            "usage_override": "https://claude.nekos.me",
            "plan": "opus-standard"
        }"#;
        let (state, auth_dir) = state_with_credentials(
            "prefix-routing",
            &[
                ("claude-official.json", official_cred.to_string()),
                ("claude-ccapi.json", nekos_cred.to_string()),
            ],
        );
        let pool = state.pool.load_full();
        assert_eq!(pool.members.len(), 2);

        let official_idx = pool
            .members
            .iter()
            .position(|m| !m.is_nekos_relay())
            .unwrap();
        let nekos_idx = pool
            .members
            .iter()
            .position(|m| m.is_nekos_relay())
            .unwrap();
        assert_ne!(official_idx, nekos_idx);

        // 1. anthropic- prefixed model resolves and routes ONLY to official
        let route = resolve_route(&pool, Some("anthropic-claude-3-7-sonnet-20250219"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("anthropic-claude-3-7-sonnet-20250219"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        // 2. anthropic/ slash-prefixed model routes ONLY to official
        let route = resolve_route(&pool, Some("anthropic/claude-3-7-sonnet-20250219"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("anthropic/claude-3-7-sonnet-20250219"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        // 3. nekos- prefixed model resolves and routes ONLY to nekos
        let route = resolve_route(&pool, Some("nekos-claude-3-7-sonnet-20250219"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("nekos-claude-3-7-sonnet-20250219"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![nekos_idx]);

        // 4. nekos/ slash-prefixed model routes ONLY to nekos
        let route = resolve_route(&pool, Some("nekos/claude-3-7-sonnet-20250219"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("nekos/claude-3-7-sonnet-20250219"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![nekos_idx]);

        // 5. Bare unprefixed model is the subscription lane: it routes ONLY to
        // official accounts and never falls back to the nekos/ccapi relay
        let route = resolve_route(&pool, Some("claude-3-7-sonnet-20250219"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("claude-3-7-sonnet-20250219"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        // 6. Date-less shorthand models also resolve properly
        let route = resolve_route(&pool, Some("anthropic-claude-3-7-sonnet"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("anthropic-claude-3-7-sonnet"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        let route = resolve_route(&pool, Some("nekos-claude-3-7-sonnet"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("nekos-claude-3-7-sonnet"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![nekos_idx]);

        // 7. Uncataloged future Claude models (e.g. claude-opus-5) route cleanly
        let route = resolve_route(&pool, Some("anthropic-claude-opus-5"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("anthropic-claude-opus-5"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        // 8. Bare claude-opus-5-6 routes cleanly to official
        let route = resolve_route(&pool, Some("claude-opus-5-6"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("claude-opus-5-6"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![official_idx]);

        let route = resolve_route(&pool, Some("nekos-claude-opus-5"), None)
            .unwrap()
            .unwrap();
        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("nekos-claude-opus-5"),
            0,
            None,
            None,
            &state,
        );
        assert_eq!(eligible, vec![nekos_idx]);

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn eligible_indices_preserves_pool_members_list_order_across_providers() {
        let auth_dir = std::env::temp_dir().join(format!(
            "mahoquot-routing-order-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");

        let cred_z = serde_json::json!({
            "type": "generic",
            "identity_slug": "zeta-account",
            "provider": "zeta-provider",
            "label": "Zeta",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture-z",
            "models": ["shared-model"]
        })
        .to_string();
        let cred_a = serde_json::json!({
            "type": "generic",
            "identity_slug": "alpha-account",
            "provider": "alpha-provider",
            "label": "Alpha",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture-a",
            "models": ["shared-model"]
        })
        .to_string();

        let file_z = "generic-zeta.json";
        let file_a = "generic-alpha.json";
        std::fs::write(auth_dir.join(file_z), cred_z).expect("write z");
        std::fs::write(auth_dir.join(file_a), cred_a).expect("write a");

        // Explicit SST account order: zeta first, then alpha
        let order = serde_json::json!([file_z, file_a]);
        std::fs::write(
            auth_dir.join(".mahoquot-account-order.json"),
            serde_json::to_vec(&order).unwrap(),
        )
        .expect("write order");

        let config = GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        };
        let state = AppState::new(&config).expect("state");
        let pool = state.pool.load_full();

        assert_eq!(pool.members.len(), 2);
        assert_eq!(pool.members[0].provider_name(), "zeta-provider");
        assert_eq!(pool.members[1].provider_name(), "alpha-provider");

        let route = resolve_route(&pool, Some("shared-model"), None)
            .unwrap()
            .unwrap();

        let eligible = eligible_indices(
            &pool,
            Some(&route),
            Some("shared-model"),
            0,
            None,
            None,
            &state,
        );
        // Must strictly preserve pool.members list order [0, 1] across providers
        assert_eq!(eligible, vec![0, 1]);

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn fill_first_selects_across_different_providers_in_pool_order() {
        let auth_dir = std::env::temp_dir().join(format!(
            "mahoquot-routing-fill-first-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&auth_dir).expect("create auth dir");

        let cred_cline = serde_json::json!({
            "type": "generic",
            "identity_slug": "cline-account",
            "provider": "cline",
            "label": "Cline",
            "adapter": "openai-chat",
            "base_url": "http://127.0.0.1:9",
            "api_key": "fixture-cline",
        })
        .to_string();
        let cred_antigravity = credential("antigravity");

        let file_cline = "generic-cline.json";
        let file_antigravity = "antigravity-test.json";
        std::fs::write(auth_dir.join(file_cline), cred_cline).expect("write cline");
        std::fs::write(auth_dir.join(file_antigravity), cred_antigravity)
            .expect("write antigravity");

        // Explicit SST account order: cline first, then antigravity
        let order = serde_json::json!([file_cline, file_antigravity]);
        std::fs::write(
            auth_dir.join(".mahoquot-account-order.json"),
            serde_json::to_vec(&order).unwrap(),
        )
        .expect("write order");

        let config = GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: auth_dir.join("config.yaml"),
            auth_refresh_enabled: false,
            ..GatewayConfig::default()
        };
        let state = AppState::new(&config).expect("state");
        state
            .router
            .set_strategy(mahoquot_types::Strategy::FillFirst);
        let pool = state.pool.load_full();

        assert_eq!(pool.members.len(), 2);
        assert_eq!(pool.members[0].provider_name(), "cline");
        assert_eq!(pool.members[1].provider_name(), "antigravity");

        let hint = SessionHint { affinity_key: None };
        let eligible = vec![0, 1];

        // With exclude = &[], verify member 0 is selected.
        let selected =
            select_index(&state, &pool, &hint, &eligible, &[]).expect("member 0 selected");
        assert_eq!(selected, 0);

        // With exclude = &[0] (simulating failover/exclusion), verify member 1 (the other provider) is selected.
        let selected_failover =
            select_index(&state, &pool, &hint, &eligible, &[0]).expect("member 1 selected");
        assert_eq!(selected_failover, 1);

        // With affinity key bound to member 1, session affinity stays sticky across turns even when member 0 is not excluded.
        let hint_affinity = SessionHint {
            affinity_key: Some("test-affinity-session".to_string()),
        };
        let bound_sel =
            select_index(&state, &pool, &hint_affinity, &eligible, &[0]).expect("bind member 1");
        assert_eq!(bound_sel, 1);
        let sticky_sel =
            select_index(&state, &pool, &hint_affinity, &eligible, &[]).expect("sticky member 1");
        assert_eq!(sticky_sel, 1);

        std::fs::remove_dir_all(auth_dir).ok();
    }

    #[test]
    fn prompt_cache_key_derives_from_session_header() {
        use axum::http::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-a"));
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let key = prompt_cache_key_for(&headers, body).expect("header identity yields key");
        assert_eq!(
            key.len(),
            32,
            "bounded 32-hex key mirrors opencodex derivation"
        );
        assert_eq!(
            key,
            prompt_cache_key_for(&headers, body).unwrap(),
            "stable across consecutive turns of one session"
        );
    }

    #[test]
    fn prompt_cache_key_falls_back_to_first_user_message() {
        use axum::http::HeaderMap;
        let headers = HeaderMap::new();
        let body =
            br#"{"messages":[{"role":"system","content":"sys"},{"role":"user","content":"first-turn-unique-42"}]}"#;
        let key = prompt_cache_key_for(&headers, body).expect("body identity yields key");
        assert_eq!(key.len(), 32);
        let other = br#"{"messages":[{"role":"user","content":"a-different-first-turn"}]}"#;
        assert_ne!(
            key,
            prompt_cache_key_for(&headers, other).unwrap(),
            "distinct first user turns must not collide into one cache key"
        );
    }

    #[test]
    fn per_request_client_id_does_not_override_body_prompt_cache_key_or_responses_input() {
        use axum::http::{HeaderMap, HeaderValue};
        let mut h1 = HeaderMap::new();
        h1.insert("x-client-request-id", HeaderValue::from_static("req-1"));
        let mut h2 = HeaderMap::new();
        h2.insert("x-client-request-id", HeaderValue::from_static("req-2"));

        let body_key =
            br#"{"prompt_cache_key":"pcache-99","input":[{"role":"user","content":"hi"}]}"#;
        let mut b1 = LazyBodyAffinity::default();
        let mut b2 = LazyBodyAffinity::default();
        assert_eq!(
            routing_affinity_key(&h1, body_key, None, false, &mut b1),
            Some("body-id-pcache-99".to_string())
        );
        assert_eq!(
            routing_affinity_key(&h2, body_key, None, false, &mut b2),
            Some("body-id-pcache-99".to_string())
        );

        let body_input = br#"{"input":[{"role":"user","content":"unique-responses-turn-1"}]}"#;
        let mut bi1 = LazyBodyAffinity::default();
        let mut bi2 = LazyBodyAffinity::default();
        assert_eq!(
            routing_affinity_key(&h1, body_input, None, false, &mut bi1),
            routing_affinity_key(&h2, body_input, None, false, &mut bi2)
        );
    }
}

#[cfg(test)]
mod codex_fast_mode_tests {
    use super::*;

    fn plan(upstream_path: &str, body: &str) -> RelayPlan {
        RelayPlan {
            upstream_path: upstream_path.to_string(),
            body: Bytes::from(body.to_string()),
            model: Some("gpt-6.1-sol".to_string()),
            mode: RelayMode::OpenAiCompat,
            client_stream: false,
            include_usage: false,
            openai_body: None,
            original_body: Bytes::new(),
        }
    }

    fn body_of(plan: &RelayPlan) -> serde_json::Value {
        serde_json::from_slice(&plan.body).expect("rewritten body stays JSON")
    }

    #[test]
    fn fast_mode_sets_priority_without_losing_the_translated_document() {
        let mut target = plan(
            compat::CODEX_PATH,
            r#"{"model":"gpt-6.1-sol","instructions":"be brief","input":[{"type":"message"}],"store":false}"#,
        );
        apply_codex_fast_mode(&mut target);
        let body = body_of(&target);
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["instructions"], "be brief");
        assert_eq!(body["store"], false);
        assert!(body["input"].is_array());
    }

    #[test]
    fn fast_mode_overwrites_a_client_supplied_tier() {
        let mut target = plan(compat::CODEX_PATH, r#"{"model":"m","service_tier":"auto"}"#);
        apply_codex_fast_mode(&mut target);
        assert_eq!(body_of(&target)["service_tier"], "priority");
    }

    #[test]
    fn fast_mode_leaves_other_codex_surfaces_byte_identical() {
        for path in [
            "/backend-api/codex/responses/compact",
            "/backend-api/codex/alpha/search",
            "/v1/responses",
        ] {
            let original = r#"{"model":"m"}"#;
            let mut target = plan(path, original);
            apply_codex_fast_mode(&mut target);
            assert_eq!(
                target.body,
                Bytes::from(original.to_string()),
                "{path} is a different upstream document shape"
            );
        }
    }

    #[test]
    fn fast_mode_ignores_a_body_that_is_not_a_json_object() {
        for original in ["[1,2,3]", "not json"] {
            let mut target = plan(compat::CODEX_PATH, original);
            apply_codex_fast_mode(&mut target);
            assert_eq!(target.body, Bytes::from(original.to_string()));
        }
    }
}

#[cfg(test)]
mod native_responses_tests {
    use super::*;

    fn normalized(body: &str) -> serde_json::Value {
        let out = normalize_native_codex_responses(&Bytes::from(body.to_string()))
            .expect("valid JSON normalizes");
        serde_json::from_slice(&out).expect("normalizer emits JSON")
    }

    #[test]
    fn native_codex_responses_drops_envelope_fields_the_backend_rejects() {
        let body = normalized(
            r#"{"model":"gpt-6.1-sol","metadata":{"a":1},"truncation":"auto","max_output_tokens":10,"stream":false,"store":true,"input":[]}"#,
        );
        assert!(body.get("metadata").is_none());
        assert!(body.get("truncation").is_none());
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["model"], "gpt-6.1-sol");
    }

    #[test]
    fn native_codex_responses_hoists_system_text_into_instructions() {
        let body = normalized(
            r#"{"model":"m","instructions":"existing rule","input":[
                {"type":"message","role":"system","content":[{"type":"input_text","text":"sys rule"}]},
                {"type":"message","role":"developer","content":"dev rule"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}
            ]}"#,
        );
        assert_eq!(
            body["instructions"],
            "sys rule\n\ndev rule\n\nexisting rule"
        );
        let items = body["input"].as_array().expect("input stays an array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["role"], "user");
    }

    #[test]
    fn native_codex_responses_wraps_a_bare_string_input() {
        let body = normalized(r#"{"model":"m","input":"hello"}"#);
        let items = body["input"].as_array().expect("string becomes items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"][0]["text"], "hello");
    }

    #[test]
    fn native_codex_responses_preserves_calls_and_reasoning_items() {
        let body = normalized(
            r#"{"model":"m","input":[
                {"type":"function_call","call_id":"c1","name":"f","arguments":"{}"},
                {"type":"reasoning","id":"r1","encrypted_content":"opaque","summary":[]},
                {"type":"message","role":"user","content":"go"}
            ]}"#,
        );
        let items = body["input"].as_array().expect("items");
        assert_eq!(items[0]["type"], "function_call");
        assert_eq!(items[0]["call_id"], "c1");
        assert_eq!(items[1]["type"], "reasoning");
        assert_eq!(items[1]["encrypted_content"], "opaque");
    }

    #[test]
    fn native_codex_responses_leaves_non_object_bodies_untouched() {
        for original in ["[1,2,3]", "not json"] {
            let bytes = Bytes::from(original.to_string());
            assert_eq!(
                normalize_native_codex_responses(&bytes).expect("passthrough"),
                bytes
            );
        }
    }

    #[test]
    fn raw_sse_wire_matches_the_downstream_dialect() {
        let mut plan = RelayPlan {
            upstream_path: compat::CODEX_PATH.to_string(),
            body: Bytes::new(),
            model: None,
            mode: RelayMode::Native,
            client_stream: true,
            include_usage: false,
            openai_body: None,
            original_body: Bytes::new(),
        };
        assert_eq!(
            raw_sse_wire(&plan).map(|w| w as u8),
            Some(RawSseWire::Responses as u8)
        );
        plan.mode = RelayMode::Anthropic;
        assert_eq!(
            raw_sse_wire(&plan).map(|w| w as u8),
            Some(RawSseWire::Anthropic as u8)
        );
        plan.mode = RelayMode::Image;
        assert!(raw_sse_wire(&plan).is_none());
    }

    #[test]
    fn terminal_scan_ignores_null_finish_reason_and_detects_real_ones() {
        let mut scan = SseTerminalScan::default();
        scan.observe(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}]}\n\n",
            RawSseWire::Chat,
        );
        assert!(!scan.saw_terminal);
        scan.observe(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            RawSseWire::Chat,
        );
        assert!(scan.saw_terminal);
    }

    #[tokio::test]
    async fn raw_sse_terminal_frames_control_eof_and_preserve_bytes() {
        for (wire, payload, succeeds) in [
            (RawSseWire::Responses, "data: {\"type\":\"response.output_text.delta\",\"delta\":\"response.completed\"}\n\n", false),
            (RawSseWire::Chat, "data: {\"choices\":[{\"finish_reason\": \"stop\"}]}\n\n", true),
            (RawSseWire::Responses, "event: response.completed\r\ndata: {}\r\n\r\n", true),
            (RawSseWire::Anthropic, "event: message_stop\ndata: {}\n\n", true),
            (RawSseWire::Chat, "data: [DONE]\n\n", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = axum::Router::new().route("/", axum::routing::get(move || async move {
                ([("content-type", "text/event-stream")], payload)
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let upstream = reqwest::get(format!("http://{addr}/")).await.unwrap();
            let response = raw_stream_response(upstream, 200, Some(wire), std::time::Duration::from_secs(5)).await.unwrap();
            let result = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            server.abort();
            if succeeds {
                assert_eq!(result.unwrap().as_ref(), payload.as_bytes());
            } else {
                assert!(result.unwrap_err().to_string().contains("upstream SSE ended before a terminal event"));
            }
        }
    }

    #[test]
    fn terminal_scan_requires_complete_bounded_frames() {
        for wire in [
            RawSseWire::Responses,
            RawSseWire::Anthropic,
            RawSseWire::Chat,
        ] {
            let mut scan = SseTerminalScan::default();
            scan.observe(b"data: {\"delta\":\"response.completed message_stop [DONE] \\\"finish_reason\\\":\\\"stop\\\"\"}\n\n", wire);
            assert!(!scan.saw_terminal);
        }
        let mut scan = SseTerminalScan::default();
        scan.observe(
            b"event: response.completed\r\ndata: {}\r\n",
            RawSseWire::Responses,
        );
        assert!(!scan.saw_terminal);
        scan.observe(b"\r\n", RawSseWire::Responses);
        assert!(scan.saw_terminal);

        let mut scan = SseTerminalScan::default();
        scan.observe(&vec![b'x'; 128 * 1024], RawSseWire::Chat);
        assert!(scan.carry.len() <= 3);
        scan.observe(b"data: [DONE]\n\n", RawSseWire::Chat);
        assert!(!scan.saw_terminal);
        scan.observe(b"data: [DONE]\n\n", RawSseWire::Chat);
        assert!(scan.saw_terminal);
    }

    /// The preflight chunk is replayed through the body stream; observing it
    /// twice duplicated its prefix and lost a terminal frame split across the
    /// first two chunks.
    #[tokio::test]
    async fn raw_stream_observes_the_preflight_chunk_exactly_once() {
        for (wire, first, rest) in [
            (
                RawSseWire::Responses,
                &b"event: response.comp"[..],
                &b"leted\ndata: {}\n\n"[..],
            ),
            (
                RawSseWire::Chat,
                &b"data: {\"choices\":[{\"finish_reason\":"[..],
                &b" \"stop\"}]}\n\n"[..],
            ),
        ] {
            let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
                Ok(bytes::Bytes::from_static(first)),
                Ok(bytes::Bytes::from_static(rest)),
            ];
            let source = futures::stream::iter(chunks);
            // The SSE content type is what keeps this on the inspecting path:
            // without it raw_stream_response passes the body straight through
            // and the test would not cover the scan at all.
            let response = reqwest::Response::from(
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(reqwest::Body::wrap_stream(source))
                    .unwrap(),
            );
            let response =
                raw_stream_response(response, 200, Some(wire), std::time::Duration::from_secs(5))
                    .await
                    .unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("a terminal frame split across the first two chunks must terminate");
            assert_eq!(body.len(), first.len() + rest.len());
        }
    }

    /// Observing one chunk twice corrupts a frame split across chunk
    /// boundaries: the second observation prepends the first chunk's bytes to
    /// the carried fragment. The body builder must therefore observe each
    /// forwarded chunk exactly once.
    #[test]
    fn double_observation_corrupts_a_split_terminal_frame() {
        let mut once = SseTerminalScan::default();
        once.observe(b"event: response.comp", RawSseWire::Responses);
        once.observe(b"leted\ndata: {}\n\n", RawSseWire::Responses);
        assert!(once.saw_terminal, "single observation sees the frame");

        let mut twice = SseTerminalScan::default();
        twice.observe(b"event: response.comp", RawSseWire::Responses);
        twice.observe(b"event: response.comp", RawSseWire::Responses);
        twice.observe(b"leted\ndata: {}\n\n", RawSseWire::Responses);
        assert!(
            !twice.saw_terminal,
            "double observation must be detectable as the bug it is"
        );
    }

    #[test]
    fn terminal_marker_split_across_chunks_is_still_seen() {
        let mut scan = SseTerminalScan::default();
        scan.observe(b"event: response.comp", RawSseWire::Responses);
        assert!(!scan.saw_terminal);
        scan.observe(b"leted\ndata: {}\n\n", RawSseWire::Responses);
        assert!(scan.saw_terminal);
    }
}

#[cfg(test)]
mod kiro_tools_snippet_tests {
    use super::*;

    #[test]
    fn tools_snippet_keeps_schemas_that_prefix_truncation_would_lose() {
        let history = "x".repeat(4200);
        let body = format!(
            r#"{{"conversationState":{{"history":"{history}"}},"tools":[{{"name":"read_file","parameters":{{"type":"object","properties":{{"path":{{"type":"string","format":"uri"}}}}}}}}]}}"#
        );
        let snippet = kiro_tools_snippet(body.as_bytes(), 8000).expect("tools are present");
        assert!(snippet.contains("read_file"));
        assert!(snippet.contains("format"));
        assert!(!snippet.contains("conversationState"));
    }

    #[test]
    fn tools_snippet_is_absent_when_the_body_has_no_tools() {
        assert_eq!(kiro_tools_snippet(br#"{"model":"x"}"#, 8000), None);
        assert_eq!(kiro_tools_snippet(br#"{"tools":[]}"#, 8000), None);
        assert_eq!(kiro_tools_snippet(b"not json", 8000), None);
    }

    #[test]
    fn tools_snippet_respects_the_char_limit() {
        let body = format!(
            r#"{{"tools":[{{"name":"t","parameters":{{"description":"{}"}}}}]}}"#,
            "y".repeat(500)
        );
        let snippet = kiro_tools_snippet(body.as_bytes(), 40).expect("tools are present");
        assert_eq!(snippet.chars().count(), 40);
    }

    #[test]
    fn tools_snippet_escapes_newlines_for_single_line_logging() {
        let snippet = kiro_tools_snippet(br#"{"tools":[{"name":"t","description":"a\nb"}]}"#, 8000)
            .expect("tools are present");
        assert!(!snippet.contains('\n'));
        assert!(snippet.contains("\\n"));
    }
}

#[cfg(test)]
mod context_window_marker_tests {
    use super::strip_context_window_marker;

    #[test]
    fn strips_the_one_million_marker_from_generic_upstream_ids() {
        assert_eq!(strip_context_window_marker("glm-5.3[1m]"), "glm-5.3");
        assert_eq!(strip_context_window_marker("glm-5.2[1M]"), "glm-5.2");
        assert_eq!(strip_context_window_marker("glm-5.3"), "glm-5.3");
        assert_eq!(strip_context_window_marker("[1m]"), "[1m]");
        assert_eq!(strip_context_window_marker("x[1m]y"), "x[1m]y");
    }
}
