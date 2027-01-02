use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Per-account quota snapshot modelled on the windows Codex reports.
///
/// `primary` and `secondary` are the two rolling windows the upstream tracks
/// (typically weekly and 5-hourly). Providers that expose no quota headers leave
/// every field `None`, which the UI renders as "unknown" rather than as zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub used_percent: Option<f64>,
    pub window_minutes: Option<i64>,
    pub reset_after_seconds: Option<i64>,
    pub reset_at_unix: Option<i64>,
    pub limit_name: Option<String>,
}

impl QuotaWindow {
    pub fn is_empty(&self) -> bool {
        self.used_percent.is_none()
            && self.window_minutes.is_none()
            && self.reset_after_seconds.is_none()
            && self.reset_at_unix.is_none()
    }
}

/// One rolling window inside a model group, as Antigravity's quota summary
/// reports it.
///
/// Antigravity returns `remainingFraction` (1.0 == untouched) whereas Codex
/// reports consumption, so the conversion to `used_percent` happens at parse
/// time to keep a single orientation across providers.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QuotaBucket {
    pub bucket_id: Option<String>,
    pub display_name: Option<String>,
    pub window: Option<String>,
    pub used_percent: Option<f64>,
    pub reset_at_unix: Option<i64>,
}

/// A set of models that share one quota pool.
///
/// Antigravity groups models ("Gemini Models", "Claude and GPT models") and
/// meters the group, not the individual model, so the group is the smallest
/// unit that can be reported truthfully.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QuotaGroup {
    pub display_name: Option<String>,
    pub models: Option<String>,
    pub buckets: Vec<QuotaBucket>,
}

/// One banked rate-limit reset credit.
///
/// Codex grants these with a fixed life (30 days at the time of writing), so
/// an unspent credit lapses silently unless its expiry travels alongside the
/// count. `wham/usage` reports only the aggregate, which is why this detail
/// comes from the dedicated reset-credit endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ResetCredit {
    /// Provider-assigned grant identifier when the provider lets callers choose
    /// a specific grant to redeem (e.g. Anthropic `cedar_ember` grant IDs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub granted_at_unix: Option<i64>,
    pub expires_at_unix: Option<i64>,
    pub status: Option<String>,
    /// Human-readable name of the grant when the provider supplies one.
    /// Anthropic hands out several different offers at once (a full reset and
    /// a single-model launch reset), so a bare count would hide which one a
    /// spend actually uses. Codex reports no label and leaves this empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Upstream model availability metadata (e.g. from `model_usage` in Codex wham).
/// Note: this represents binary availability / gating metadata, NOT consumed quota percentages.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelAvailability {
    pub available: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_would_enable: Option<bool>,
    /// The upstream's own enum for this catalog entry (`ModelDetails.model`),
    /// e.g. `MODEL_PLACEHOLDER_M320`. The client echoes it back in the request
    /// `labels.model_enum`, so it must be the catalog's value for the exact
    /// variant id, never a value derived from the model name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_enum: Option<String>,
    /// Vendor reported by the catalog (`api_provider`/`model_provider`). Used
    /// to set the `used_claude*` and `used_non_gemini_model` request labels
    /// without hardcoding model ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountUsage {
    pub plan_type: Option<String>,
    pub active_limit: Option<String>,
    pub primary: QuotaWindow,
    pub secondary: QuotaWindow,
    /// Per-model-group quota. Empty for providers that only report flat windows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<QuotaGroup>,
    pub credits_balance: Option<f64>,
    pub credits_unlimited: Option<bool>,
    pub has_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage_limit_reached: Option<bool>,
    /// Reset credits left; spending one force-resets the 5h window.
    pub reset_credits_available: Option<i64>,
    /// Per-credit grant/expiry detail, soonest expiry first. Empty whenever
    /// the account has no credits or the detail endpoint could not be read;
    /// `reset_credits_available` stays the authoritative count either way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_credits: Vec<ResetCredit>,
    /// Unix seconds when these headers were observed; `None` means never seen.
    pub observed_at_unix: Option<i64>,
    /// Cumulative relay counters (claude relay deployments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<crate::usage::RelayUsageTotals>,
    /// Rolling 3h/24h deltas derived from locally sampled counters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<crate::usage::UsageWindowDelta>,
    /// Unix seconds when a full quota refresh was last successfully completed.
    /// Deliberately distinct from `observed_at_unix` so request headers do not
    /// falsely freshen poll-only fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refreshed_at_unix: Option<i64>,
    /// Error string from the last failed quota refresh attempt, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh_error: Option<String>,
    /// Refresh status: "ok", "error", "rate_limited", or "stale".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_status: Option<String>,
    /// Per-model availability metadata (NOT quota percentages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_availability: Option<BTreeMap<String, ModelAvailability>>,
}

fn matches_codex_model(
    group_models: Option<&str>,
    bucket_id: Option<&str>,
    requested_model: &str,
) -> bool {
    if let Some(models) = group_models {
        if models == requested_model {
            return true;
        }
        if (models == "bengalfox"
            && (requested_model == "gpt-5.3-codex-spark" || requested_model == "spark"))
            || ((models == "gpt-5.3-codex-spark" || models == "spark")
                && requested_model == "bengalfox")
        {
            return true;
        }
        if models
            .split([',', ' '])
            .any(|m| m.trim() == requested_model)
        {
            return true;
        }
    }
    if let Some(id) = bucket_id {
        if id == requested_model {
            return true;
        }
        if let Some(base) = id
            .strip_suffix("-primary")
            .or_else(|| id.strip_suffix("-secondary"))
        {
            if base == requested_model
                || (base == "bengalfox"
                    && (requested_model == "gpt-5.3-codex-spark" || requested_model == "spark"))
            {
                return true;
            }
        }
    }
    false
}

impl AccountUsage {
    pub fn exhausted_reset_at_unix(&self, now_unix: i64) -> Option<i64> {
        self.groups
            .iter()
            .flat_map(|group| group.buckets.iter())
            .filter(|bucket| bucket.used_percent.is_some_and(|pct| pct >= 99.5))
            .filter_map(|bucket| bucket.reset_at_unix)
            .filter(|reset| *reset > now_unix)
            .min()
    }

    pub fn has_available_kiro_credits(&self) -> bool {
        let mut saw_bucket = false;
        for group in &self.groups {
            for bucket in &group.buckets {
                if let Some(pct) = bucket.used_percent {
                    saw_bucket = true;
                    if pct < 99.5 {
                        return true;
                    }
                }
            }
        }
        let _ = saw_bucket;
        false
    }

    /// Authoritative spend-limit or overage limit denial.
    ///
    /// When this is true, upstream or spend control has explicitly determined
    /// that spending is blocked (e.g. overage limit reached or individual limit hit).
    /// This denial is AUTHORITATIVE and must NEVER be bypassed by the user's
    /// `credits_after_limit` opt-in switch.
    pub fn is_codex_hard_limit_reached(&self) -> bool {
        self.overage_limit_reached == Some(true)
    }

    /// Whether either flat quota window (`primary` / `secondary`) reports 100%
    /// and is still inside its reset horizon.
    ///
    /// Shared by every provider that meters through flat session/weekly
    /// windows, so Claude and Codex cannot drift apart on what "exhausted"
    /// means.
    fn flat_window_exhausted(&self, now_unix: i64) -> bool {
        for window in [&self.primary, &self.secondary] {
            if window.is_empty() {
                continue;
            }
            if let Some(percent) = window.used_percent {
                if percent >= 100.0 {
                    if let Some(reset_at) = window.reset_at_unix {
                        if reset_at > now_unix {
                            return true;
                        }
                    } else if let Some(obs) = self.observed_at_unix {
                        if now_unix.saturating_sub(obs) <= 300 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Whether a Claude subscription account has spent its session/weekly
    /// window.
    ///
    /// Claude reports flat `five_hour` / `seven_day` windows from
    /// `api.anthropic.com/api/oauth/usage`, so the flat-window rule is the
    /// whole test: there are no per-model groups to consult.
    ///
    /// This gate exists because upstream does not always report exhaustion as
    /// an HTTP 429. A streaming request answers `200 OK` and then delivers the
    /// rate-limit error as an SSE `error` frame, so the relay has already
    /// committed the response by the time it learns the account is spent — it
    /// can neither fail over nor bench it, and every later request lands on
    /// the same account. Eligibility is the only point where the pool can
    /// still route around a spent account.
    pub fn is_claude_included_quota_exhausted(&self, now_unix: i64) -> bool {
        self.flat_window_exhausted(now_unix)
    }

    /// Whether this account's included plan quota (monthly, weekly, or short session window)
    /// has reached 100% and is currently active.
    ///
    /// When this is true, an account with `credits_after_limit: false` (default) is gated
    /// from selection, but an account with `credits_after_limit: true` (user opt-in) is
    /// allowed to continue serving requests and draw down available credits.
    pub fn is_codex_included_quota_exhausted(
        &self,
        requested_model: Option<&str>,
        now_unix: i64,
    ) -> bool {
        if self.flat_window_exhausted(now_unix) {
            return true;
        }

        if let Some(model) = requested_model {
            for group in &self.groups {
                for bucket in &group.buckets {
                    if matches_codex_model(
                        group.models.as_deref(),
                        bucket.bucket_id.as_deref(),
                        model,
                    ) {
                        if let Some(percent) = bucket.used_percent {
                            if percent >= 100.0 {
                                if let Some(reset_at) = bucket.reset_at_unix {
                                    if reset_at > now_unix {
                                        return true;
                                    }
                                } else if let Some(obs) = self.observed_at_unix {
                                    if now_unix.saturating_sub(obs) <= 300 {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        false
    }

    /// Merges partial updates from response headers while preserving poll-only
    /// and pre-existing fields like reset credits, model availability, and refresh status.
    /// Notice: `refreshed_at_unix` is deliberately NOT touched by request headers so
    /// poll-only fields are not falsely represented as freshly polled.
    pub fn apply_header_update(&mut self, header_usage: AccountUsage) {
        if header_usage.observed_at_unix.is_some() {
            self.observed_at_unix = header_usage.observed_at_unix;
        }
        if header_usage.plan_type.is_some() {
            self.plan_type = header_usage.plan_type;
        }
        if header_usage.active_limit.is_some() {
            self.active_limit = header_usage.active_limit;
        }
        for incoming in [header_usage.primary, header_usage.secondary] {
            if incoming.is_empty() {
                continue;
            }
            let target = match (incoming.window_minutes, incoming.limit_name.as_deref()) {
                (Some(minutes), name)
                    if self.primary.window_minutes == Some(minutes)
                        && (name.is_none()
                            || self.primary.limit_name.is_none()
                            || self.primary.limit_name.as_deref() == name) =>
                {
                    Some(&mut self.primary)
                }
                (Some(minutes), name)
                    if self.secondary.window_minutes == Some(minutes)
                        && (name.is_none()
                            || self.secondary.limit_name.is_none()
                            || self.secondary.limit_name.as_deref() == name) =>
                {
                    Some(&mut self.secondary)
                }
                (_, Some(name)) if self.primary.limit_name.as_deref() == Some(name) => {
                    Some(&mut self.primary)
                }
                (_, Some(name)) if self.secondary.limit_name.as_deref() == Some(name) => {
                    Some(&mut self.secondary)
                }
                (Some(_), _) => {
                    if self.primary.is_empty() {
                        Some(&mut self.primary)
                    } else if self.secondary.is_empty() {
                        Some(&mut self.secondary)
                    } else {
                        None
                    }
                }
                _ if incoming.window_minutes.is_none()
                    && incoming.limit_name.is_none()
                    && !self.primary.is_empty() =>
                {
                    Some(&mut self.primary)
                }
                _ if incoming.window_minutes.is_none()
                    && incoming.limit_name.is_none()
                    && !self.secondary.is_empty() =>
                {
                    Some(&mut self.secondary)
                }
                _ if self.primary.is_empty() => Some(&mut self.primary),
                _ if self.secondary.is_empty() => Some(&mut self.secondary),
                _ => None,
            };
            if let Some(target) = target {
                merge_quota_window(target, incoming);
            }
        }
        if header_usage.credits_balance.is_some() {
            self.credits_balance = header_usage.credits_balance;
        }
        if header_usage.credits_unlimited.is_some() {
            self.credits_unlimited = header_usage.credits_unlimited;
        }
        if header_usage.has_credits.is_some() {
            self.has_credits = header_usage.has_credits;
        }
        if header_usage.overage_limit_reached.is_some() {
            self.overage_limit_reached = header_usage.overage_limit_reached;
        }
        if !header_usage.groups.is_empty() {
            for hg in header_usage.groups {
                if let Some(existing) = self
                    .groups
                    .iter_mut()
                    .find(|g| g.models.is_some() && g.models == hg.models)
                {
                    for bucket in hg.buckets {
                        if let Some(existing_bucket) = existing
                            .buckets
                            .iter_mut()
                            .find(|b| b.bucket_id.is_some() && b.bucket_id == bucket.bucket_id)
                        {
                            merge_quota_bucket(existing_bucket, bucket);
                        } else {
                            existing.buckets.push(bucket);
                        }
                    }
                    if hg.display_name.is_some() {
                        existing.display_name = hg.display_name;
                    }
                } else {
                    self.groups.push(hg);
                }
            }
        }
    }
    pub fn expire_stale_cline_limits(&mut self, now_unix: i64) {
        for group in &mut self.groups {
            if group.display_name.as_deref() == Some("Cline Free Limits") {
                for bucket in &mut group.buckets {
                    if bucket.reset_at_unix.is_some_and(|reset| reset <= now_unix) {
                        bucket.used_percent = None;
                        bucket.reset_at_unix = None;
                    }
                }
            }
        }
    }

    pub fn is_known(&self) -> bool {
        self.observed_at_unix.is_some()
    }
}

pub fn with_quota_freshness(
    mut usage: AccountUsage,
    now_unix: i64,
    stale_after_secs: i64,
) -> AccountUsage {
    if usage.refresh_status.as_deref() == Some("ok")
        && usage
            .refreshed_at_unix
            .is_some_and(|at| now_unix.saturating_sub(at) > stale_after_secs)
    {
        usage.refresh_status = Some("stale".to_string());
    }
    usage
}

fn merge_quota_window(existing: &mut QuotaWindow, incoming: QuotaWindow) {
    let same_identity = match (existing.window_minutes, incoming.window_minutes) {
        (Some(left), Some(right)) => left == right,
        _ => match (&existing.limit_name, &incoming.limit_name) {
            (Some(left), Some(right)) => left == right,
            _ => true,
        },
    };
    if !same_identity {
        *existing = incoming;
        return;
    }
    if incoming.used_percent.is_some() {
        existing.used_percent = incoming.used_percent;
    }
    if incoming.window_minutes.is_some() {
        existing.window_minutes = incoming.window_minutes;
    }
    if incoming.reset_after_seconds.is_some() {
        existing.reset_after_seconds = incoming.reset_after_seconds;
    }
    if incoming.reset_at_unix.is_some() {
        existing.reset_at_unix = incoming.reset_at_unix;
    }
    if incoming.limit_name.is_some() {
        existing.limit_name = incoming.limit_name;
    }
}

fn merge_quota_bucket(existing: &mut QuotaBucket, incoming: QuotaBucket) {
    if incoming.display_name.is_some() {
        existing.display_name = incoming.display_name;
    }
    if incoming.window.is_some() {
        existing.window = incoming.window;
    }
    if incoming.used_percent.is_some() {
        existing.used_percent = incoming.used_percent;
    }
    if incoming.reset_at_unix.is_some() {
        existing.reset_at_unix = incoming.reset_at_unix;
    }
}

/// Parse Antigravity's `v1internal:retrieveUserQuotaSummary` payload.
///
/// Captured live from cloudcode-pa: `groups[].buckets[]` carry
/// `remainingFraction` (0..1) and an RFC3339 `resetTime`. The flat
/// `primary`/`secondary` windows are filled from the *most consumed* bucket so
/// existing rotation logic, which only understands flat windows, still sees a
/// truthful worst case.
pub fn parse_antigravity_quota_summary(body: &serde_json::Value, now_unix: i64) -> AccountUsage {
    let mut groups = Vec::new();
    for g in body
        .get("groups")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let buckets: Vec<QuotaBucket> = g
            .get("buckets")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .map(|b| QuotaBucket {
                bucket_id: b
                    .get("bucketId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                display_name: b
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                window: b.get("window").and_then(|v| v.as_str()).map(str::to_string),
                used_percent: b
                    .get("remainingFraction")
                    .and_then(|v| v.as_f64())
                    .map(|f| ((1.0 - f) * 100.0).clamp(0.0, 100.0)),
                reset_at_unix: b
                    .get("resetTime")
                    .and_then(|v| v.as_str())
                    .and_then(parse_rfc3339_unix),
            })
            .collect();
        groups.push(QuotaGroup {
            display_name: g
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            models: g
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            buckets,
        });
    }

    let worst = |window: &str| -> QuotaWindow {
        groups
            .iter()
            .flat_map(|g| g.buckets.iter())
            .filter(|b| b.window.as_deref() == Some(window))
            .max_by(|a, b| {
                a.used_percent
                    .unwrap_or(0.0)
                    .total_cmp(&b.used_percent.unwrap_or(0.0))
            })
            .map(|b| QuotaWindow {
                used_percent: b.used_percent,
                window_minutes: Some(if window == "weekly" { 10_080 } else { 300 }),
                reset_after_seconds: None,
                reset_at_unix: b.reset_at_unix,
                limit_name: b.bucket_id.clone(),
            })
            .unwrap_or_default()
    };

    AccountUsage {
        // Window convention shared with the codex and claude parsers: primary
        // is the short (5h session) window, secondary the weekly one.
        primary: worst("5h"),
        secondary: worst("weekly"),
        groups,
        observed_at_unix: Some(now_unix),
        ..Default::default()
    }
}

/// Parse the `YYYY-MM-DDTHH:MM:SSZ` form cloudcode-pa emits for `resetTime`.
///
/// Hand-rolled because the gateway carries no date dependency and this field
/// is always UTC with a `Z` suffix; anything else is rejected rather than
/// guessed at.
/// `2026-08-30T03:50:00.351899+00:00` — fractional seconds plus a numeric UTC
/// offset, neither of which the `Z`-only parser above accepts.
fn parse_offset_datetime_unix(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    let base = trimmed
        .strip_suffix("+00:00")
        .or_else(|| trimmed.strip_suffix("-00:00"))
        .or_else(|| trimmed.strip_suffix('Z'))
        .unwrap_or(trimmed);
    let base = base.split_once('.').map_or(base, |(head, _)| head);
    parse_rfc3339_unix(&format!("{base}Z"))
}

fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let mut t = time.split(':');
    let (h, mi): (i64, i64) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    let sec: i64 = t.next()?.split('.').next()?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }

    // Days from civil epoch (Howard Hinnant's algorithm).
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some(days * 86_400 + h * 3_600 + mi * 60 + sec)
}

fn num(map: &HashMap<String, String>, key: &str) -> Option<f64> {
    map.get(key)?.trim().parse::<f64>().ok()
}

fn int(map: &HashMap<String, String>, key: &str) -> Option<i64> {
    map.get(key)?.trim().parse::<i64>().ok()
}

fn text(map: &HashMap<String, String>, key: &str) -> Option<String> {
    let v = map.get(key)?.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

fn flag(map: &HashMap<String, String>, key: &str) -> Option<bool> {
    let v = map.get(key)?.trim().to_ascii_lowercase();
    match v.as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parse Codex's `x-codex-*` quota headers.
///
/// Codex reports two header families: the plain `x-codex-primary-*` set and a
/// per-limit-name set such as `x-codex-bengalfox-primary-*` carrying the short
/// 5h window. Both were captured live; the named family wins for the secondary
/// window when present because the plain one reports a zero-width window.
pub fn parse_codex_headers(headers: &HashMap<String, String>, now_unix: i64) -> AccountUsage {
    let lower: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();

    // Identify all named limit families (e.g. x-codex-bengalfox-*, x-codex-gpt-6-astra-*)
    let mut named_families: BTreeSet<String> = BTreeSet::new();
    for k in lower.keys() {
        if let Some(rest) = k.strip_prefix("x-codex-") {
            if let Some(name) = rest.strip_suffix("-limit-name") {
                if !name.is_empty() {
                    named_families.insert(name.to_string());
                }
            } else if let Some(idx) = rest.find("-primary-") {
                let name = &rest[..idx];
                if !name.is_empty() && name != "primary" {
                    named_families.insert(name.to_string());
                }
            } else if let Some(idx) = rest.find("-secondary-") {
                let name = &rest[..idx];
                if !name.is_empty() && name != "secondary" {
                    named_families.insert(name.to_string());
                }
            }
        }
    }

    let win = |prefix: &str, which: &str| QuotaWindow {
        used_percent: num(&lower, &format!("{prefix}{which}-used-percent")),
        window_minutes: int(&lower, &format!("{prefix}{which}-window-minutes")),
        reset_after_seconds: int(&lower, &format!("{prefix}{which}-reset-after-seconds")),
        reset_at_unix: int(&lower, &format!("{prefix}{which}-reset-at")),
        limit_name: text(&lower, &format!("{prefix}limit-name")),
    };

    // Standard / default windows
    let default_primary = win("x-codex-", "primary");
    let default_secondary = win("x-codex-", "secondary");

    // Collect distinct groups for each named family so model-specific quotas
    // are preserved with their own identity and NOT collapsed or lost.
    let mut groups = Vec::new();

    for name in &named_families {
        let pfx = format!("x-codex-{name}-");
        let group_limit_name = text(&lower, &format!("{pfx}limit-name"));
        let p_win = win(&pfx, "primary");
        let s_win = win(&pfx, "secondary");

        let mut buckets = Vec::new();
        if !p_win.is_empty() && p_win.window_minutes.unwrap_or(0) > 0 {
            buckets.push(QuotaBucket {
                bucket_id: Some(format!("{name}-primary")),
                display_name: Some(format!(
                    "{} (primary)",
                    group_limit_name.as_deref().unwrap_or(name)
                )),
                window: p_win.window_minutes.map(|m| format!("{}m", m)),
                used_percent: p_win.used_percent,
                reset_at_unix: p_win.reset_at_unix,
            });
        }
        if !s_win.is_empty() && s_win.window_minutes.unwrap_or(0) > 0 {
            buckets.push(QuotaBucket {
                bucket_id: Some(format!("{name}-secondary")),
                display_name: Some(format!(
                    "{} (secondary)",
                    group_limit_name.as_deref().unwrap_or(name)
                )),
                window: s_win.window_minutes.map(|m| format!("{}m", m)),
                used_percent: s_win.used_percent,
                reset_at_unix: s_win.reset_at_unix,
            });
        }
        if !buckets.is_empty() {
            groups.push(QuotaGroup {
                display_name: group_limit_name.or_else(|| Some(name.clone())),
                models: Some(name.clone()),
                buckets,
            });
        }
    }

    let mut general_candidates = Vec::new();
    if !default_primary.is_empty() && default_primary.window_minutes.unwrap_or(0) > 0 {
        general_candidates.push(default_primary);
    }
    if !default_secondary.is_empty() && default_secondary.window_minutes.unwrap_or(0) > 0 {
        general_candidates.push(default_secondary);
    }
    general_candidates.sort_by_key(|w| w.window_minutes.unwrap_or(i64::MAX));

    let primary = general_candidates.first().cloned().unwrap_or_default();
    let secondary = general_candidates
        .into_iter()
        .rev()
        .find(|w| w.window_minutes != primary.window_minutes)
        .unwrap_or_default();

    let observed =
        if primary.is_empty() && secondary.is_empty() && !lower.contains_key("x-codex-plan-type") {
            None
        } else {
            Some(now_unix)
        };

    AccountUsage {
        plan_type: text(&lower, "x-codex-plan-type"),
        active_limit: text(&lower, "x-codex-active-limit"),
        primary,
        secondary,
        credits_balance: num(&lower, "x-codex-credits-balance"),
        credits_unlimited: flag(&lower, "x-codex-credits-unlimited"),
        has_credits: flag(&lower, "x-codex-credits-has-credits"),
        overage_limit_reached: flag(&lower, "x-codex-credits-overage-limit-reached")
            .or_else(|| flag(&lower, "x-codex-overage-limit-reached")),
        reset_credits_available: None,
        groups,
        observed_at_unix: observed,
        ..Default::default()
    }
}

/// Quota state from Anthropic's OAuth subscription responses.
///
/// The subscription path reports `anthropic-ratelimit-unified-*`, which is a
/// different family from the API-key `anthropic-ratelimit-tokens-*` headers and
/// expresses consumption as a 0.0-1.0 utilization fraction rather than a
/// remaining count, so it is scaled to the percent orientation used everywhere
/// else here.
pub fn parse_claude_headers(headers: &HashMap<String, String>, now_unix: i64) -> AccountUsage {
    let lower: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();

    let window = |slug: &str, minutes: i64, name: &str| QuotaWindow {
        used_percent: num(
            &lower,
            &format!("anthropic-ratelimit-unified-{slug}-utilization"),
        )
        .map(|fraction| (fraction * 100.0).clamp(0.0, 100.0)),
        window_minutes: Some(minutes),
        reset_after_seconds: None,
        reset_at_unix: int(&lower, &format!("anthropic-ratelimit-unified-{slug}-reset")),
        limit_name: Some(name.to_string()),
    };

    let primary = window("5h", 300, "Session");
    let secondary = window("7d", 10_080, "Weekly");
    let observed = if primary.used_percent.is_none() && secondary.used_percent.is_none() {
        None
    } else {
        Some(now_unix)
    };

    AccountUsage {
        plan_type: None,
        active_limit: text(&lower, "anthropic-ratelimit-unified-representative-claim"),
        primary: if primary.used_percent.is_none() {
            QuotaWindow::default()
        } else {
            primary
        },
        secondary: if secondary.used_percent.is_none() {
            QuotaWindow::default()
        } else {
            secondary
        },
        credits_balance: None,
        credits_unlimited: None,
        has_credits: None,
        reset_credits_available: None,
        groups: Vec::new(),
        observed_at_unix: observed,
        ..Default::default()
    }
}

/// Quota state from Anthropic's OAuth usage endpoint.
///
/// `GET /api/oauth/usage` answers `{five_hour,seven_day}{utilization,resets_at}`,
/// so a Claude account can report quota without waiting for traffic to flow
/// through the gateway.
///
/// Unlike the relay's `unified-*` headers, this endpoint's `utilization` is
/// ALREADY a percent (live capture: `80.0` for an 80% session window), and its
/// `resets_at` carries a numeric offset rather than `Z`.
pub fn parse_claude_usage_summary(body: &serde_json::Value, now_unix: i64) -> AccountUsage {
    let window = |key: &str, minutes: i64, name: &str| {
        let node = &body[key];
        QuotaWindow {
            used_percent: node
                .get("utilization")
                .and_then(serde_json::Value::as_f64)
                .map(|percent| percent.clamp(0.0, 100.0)),
            window_minutes: Some(minutes),
            reset_after_seconds: None,
            reset_at_unix: node
                .get("resets_at")
                .and_then(serde_json::Value::as_str)
                .and_then(parse_offset_datetime_unix),
            limit_name: Some(name.to_string()),
        }
    };

    let primary = window("five_hour", 300, "Session");
    let secondary = window("seven_day", 10_080, "Weekly");
    let observed = if primary.used_percent.is_none() && secondary.used_percent.is_none() {
        None
    } else {
        Some(now_unix)
    };
    // Anthropic ships the reset offer in the same payload, but only when the
    // caller asks for it as the CLI; an absent block leaves the account with
    // no reset affordance rather than a zero count.
    let (reset_credits_available, reset_credits) = parse_cedar_ember_status(body)
        .map_or((None, Vec::new()), |status| {
            status.into_reset_credits(now_unix)
        });

    AccountUsage {
        plan_type: None,
        active_limit: None,
        primary: if primary.used_percent.is_none() {
            QuotaWindow::default()
        } else {
            primary
        },
        secondary: if secondary.used_percent.is_none() {
            QuotaWindow::default()
        } else {
            secondary
        },
        credits_balance: None,
        credits_unlimited: None,
        has_credits: None,
        reset_credits_available,
        reset_credits,
        groups: Vec::new(),
        observed_at_unix: observed,
        ..Default::default()
    }
}

/// Read the reset offer out of a usage payload.
///
/// Absent, null, or malformed all mean "no offer": the caller must not be able
/// to spend a reset the upstream never granted.
pub fn parse_cedar_ember_status(body: &serde_json::Value) -> Option<CedarEmberStatus> {
    let node = body.get("cedar_ember")?;
    if !node.is_object() {
        return None;
    }
    serde_json::from_value(node.clone()).ok()
}

fn usage_bucket(
    limit_name: &str,
    used_percent: f64,
    reset_at_unix: Option<i64>,
    _now_unix: i64,
) -> QuotaBucket {
    QuotaBucket {
        bucket_id: None,
        display_name: Some(limit_name.to_string()),
        window: None,
        used_percent: Some((used_percent.clamp(0.0, 100.0) * 100.0).round() / 100.0),
        reset_at_unix,
    }
}

pub fn parse_cursor_usage_summary(body: &serde_json::Value, now_unix: i64) -> AccountUsage {
    let mut buckets = Vec::new();
    let reset_at_unix = body
        .get("billingCycleEnd")
        .or_else(|| body.get("billing_cycle_end"))
        .and_then(|v| v.as_str())
        .and_then(parse_rfc3339_unix);
    let usage = body
        .get("individualUsage")
        .or_else(|| body.get("individual_usage"));
    let plan = usage.and_then(|usage| usage.get("plan"));
    // Cursor meters two pools independently and reports each as its own percentage:
    // `autoPercentUsed` for the auto router and `apiPercentUsed` for named models. The
    // plan's limit/remaining only covers the combined total, so a total-only bucket hides
    // an exhausted named pool behind a healthy percentage - exactly the state that makes
    // `cursor/claude-opus-5.5` fail while `cursor/auto` keeps working.
    for (key, label) in [("autoPercentUsed", "Auto"), ("apiPercentUsed", "Named")] {
        if let Some(percent) = plan.and_then(|plan| plan.get(key)).and_then(|v| v.as_f64()) {
            buckets.push(usage_bucket(label, percent, reset_at_unix, now_unix));
        }
    }
    for (key, label) in [("plan", "Plan"), ("onDemand", "On-Demand")] {
        let value = usage.and_then(|usage| usage.get(key));
        if !value
            .and_then(|value| value.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let limit = value
            .and_then(|value| value.get("limit"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let remaining = value
            .and_then(|value| value.get("remaining"))
            .and_then(|v| v.as_f64())
            .unwrap_or(limit);
        let used = if limit > 0.0 {
            (1.0 - remaining / limit) * 100.0
        } else {
            0.0
        };
        buckets.push(usage_bucket(label, used, reset_at_unix, now_unix));
    }
    AccountUsage {
        plan_type: body
            .get("membershipType")
            .or_else(|| body.get("membership_type"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        groups: if buckets.is_empty() {
            Vec::new()
        } else {
            vec![QuotaGroup {
                display_name: Some("Cursor".to_string()),
                buckets,
                models: None,
            }]
        },
        observed_at_unix: Some(now_unix),
        ..AccountUsage::default()
    }
}

fn parse_unix_timestamp(value: &serde_json::Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0 && *seconds <= i64::MAX as f64)
            .map(|seconds| seconds.trunc() as i64)
    })
}

const KIRO_UNBOUNDED_POOL_LIMIT_SENTINEL: f64 = 999_999.0;

fn kiro_breakdown_number(
    item: &serde_json::Value,
    precision_key: &str,
    integer_key: &str,
) -> Option<f64> {
    item.get(precision_key)
        .and_then(|v| v.as_f64())
        .or_else(|| item.get(integer_key).and_then(|v| v.as_f64()))
}

pub fn parse_kiro_usage_summary(body: &serde_json::Value, now_unix: i64) -> AccountUsage {
    let fallback_reset = body
        .get("nextDateReset")
        .or_else(|| body.get("next_date_reset"))
        .and_then(parse_unix_timestamp);
    let subscription_type = body
        .pointer("/subscriptionInfo/type")
        .and_then(|v| v.as_str());
    let items: &[serde_json::Value] = body
        .get("usageBreakdownList")
        .or_else(|| body.get("usage_breakdown_list"))
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_pooled = items.iter().any(|item| {
        item.get("dimensionType")
            .and_then(|v| v.as_str())
            .is_some_and(|dim| dim.eq_ignore_ascii_case("POOLED"))
    });
    let is_credit_pool = has_pooled
        || matches!(
            subscription_type,
            Some("CREDIT_POOL") | Some("KIRO_POOLING_SEAT")
        );

    let subscription_title = body
        .pointer("/subscriptionInfo/subscriptionTitle")
        .or_else(|| body.pointer("/subscription_info/subscription_title"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut buckets = Vec::new();
    let mut saw_credit_limit = false;
    let mut remaining_credits = 0.0_f64;
    for item in items {
        let dim = item.get("dimensionType").and_then(|v| v.as_str());
        let limit = kiro_breakdown_number(item, "usageLimitWithPrecision", "usageLimit");
        let used =
            kiro_breakdown_number(item, "currentUsageWithPrecision", "currentUsage").unwrap_or(0.0);
        let unbounded_non_pooled = is_credit_pool
            && dim.is_some_and(|d| d.eq_ignore_ascii_case("NON_POOLED"))
            && limit.is_none_or(|l| l >= KIRO_UNBOUNDED_POOL_LIMIT_SENTINEL);
        if unbounded_non_pooled && has_pooled {
            continue;
        }
        let reset = item
            .get("nextDateReset")
            .or_else(|| item.get("next_date_reset"))
            .and_then(parse_unix_timestamp)
            .or(fallback_reset);
        let label = item
            .get("displayName")
            .and_then(|v| v.as_str())
            .unwrap_or("Usage");
        let is_credit_resource = item
            .get("resourceType")
            .or_else(|| item.get("resource_type"))
            .and_then(|v| v.as_str())
            .is_some_and(|rt| rt.eq_ignore_ascii_case("CREDIT"))
            || label.eq_ignore_ascii_case("credit")
            || label.eq_ignore_ascii_case("credits");

        if !unbounded_non_pooled && is_credit_resource {
            if let Some(l) = limit.filter(|l| l.is_finite() && *l >= 0.0) {
                saw_credit_limit = true;
                remaining_credits += (l - used.max(0.0)).max(0.0);
            }
            if let Some(trial) = item
                .get("freeTrialInfo")
                .or_else(|| item.get("free_trial_info"))
            {
                let active = trial
                    .get("freeTrialStatus")
                    .or_else(|| trial.get("free_trial_status"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("ACTIVE"));
                if active {
                    if let Some(tl) =
                        kiro_breakdown_number(trial, "usageLimitWithPrecision", "usageLimit")
                            .filter(|l| l.is_finite() && *l >= 0.0)
                    {
                        let tu = kiro_breakdown_number(
                            trial,
                            "currentUsageWithPrecision",
                            "currentUsage",
                        )
                        .unwrap_or(0.0);
                        saw_credit_limit = true;
                        remaining_credits += (tl - tu.max(0.0)).max(0.0);
                    }
                }
            }
            if let Some(bonuses) = item.get("bonuses").and_then(|v| v.as_array()) {
                for bonus in bonuses {
                    let active = bonus
                        .get("status")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case("ACTIVE"));
                    if active {
                        if let Some(bl) =
                            kiro_breakdown_number(bonus, "usageLimitWithPrecision", "usageLimit")
                                .filter(|l| l.is_finite() && *l >= 0.0)
                        {
                            let bu = kiro_breakdown_number(
                                bonus,
                                "currentUsageWithPrecision",
                                "currentUsage",
                            )
                            .unwrap_or(0.0);
                            saw_credit_limit = true;
                            remaining_credits += (bl - bu.max(0.0)).max(0.0);
                        }
                    }
                }
            }
        }

        let bucket = if unbounded_non_pooled {
            QuotaBucket {
                bucket_id: Some(label.to_ascii_lowercase().replace(' ', "_")),
                display_name: Some(label.to_string()),
                window: Some("monthly".to_string()),
                used_percent: None,
                reset_at_unix: reset.filter(|ts| *ts > now_unix),
            }
        } else {
            let percent = match limit {
                Some(l) if l > 0.0 => Some((used / l * 100.0).clamp(0.0, 100.0)),
                Some(_) => Some(0.0),
                None => None,
            };
            match percent {
                Some(pct) => usage_bucket(label, pct, reset, now_unix),
                None => QuotaBucket {
                    bucket_id: Some(label.to_ascii_lowercase().replace(' ', "_")),
                    display_name: Some(label.to_string()),
                    window: Some("monthly".to_string()),
                    used_percent: None,
                    reset_at_unix: reset.filter(|ts| *ts > now_unix),
                },
            }
        };
        buckets.push(bucket);
    }

    let credits_balance = saw_credit_limit.then(|| (remaining_credits * 100.0).round() / 100.0);

    AccountUsage {
        plan_type: subscription_title,
        credits_balance,
        has_credits: credits_balance.map(|balance| balance > 0.0),
        groups: if buckets.is_empty() {
            Vec::new()
        } else {
            vec![QuotaGroup {
                display_name: Some("Kiro".to_string()),
                buckets,
                models: None,
            }]
        },
        observed_at_unix: Some(now_unix),
        ..AccountUsage::default()
    }
}

/// Parse ClinePass's public `users/me/plan/usage-limits` payload.
///
/// Contract: `{success:true, data:{limits:[{type, percentUsed, resetsAt}]}}`
/// with one row per `five_hour` / `weekly` / `monthly` window, `percentUsed`
/// on 0..100, and an optional RFC3339 `resetsAt`. One bucket per window
/// inside a single "ClinePass" group so the existing grouped-quota UI
/// renders it; `primary`/`secondary` follow the repo convention (short 5h
/// window first, weekly second). Unknown window types are skipped so a new
/// upstream window cannot break the reading, while a present-but-wrong field
/// is a broken response and yields `None`.
pub fn parse_clinepass_usage_summary(
    body: &serde_json::Value,
    now_unix: i64,
) -> Option<AccountUsage> {
    if body.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let limits = body.get("data")?.get("limits")?.as_array()?;
    let mut buckets = Vec::new();
    for limit in limits {
        let window = limit.get("type").and_then(|v| v.as_str())?;
        let label = match window {
            "five_hour" => "5-hour",
            "weekly" => "Weekly",
            "monthly" => "Monthly",
            _ => continue,
        };
        let percent = limit.get("percentUsed").and_then(|v| v.as_f64())?;
        let reset = match limit.get("resetsAt") {
            None | Some(serde_json::Value::Null) => None,
            Some(raw) => Some(parse_offset_datetime_unix(raw.as_str()?)?),
        };
        let mut bucket = usage_bucket(label, percent, reset, now_unix);
        bucket.bucket_id = Some(window.to_string());
        bucket.window = Some(window.to_string());
        buckets.push(bucket);
    }
    if buckets.is_empty() {
        return None;
    }
    let flat = |window: &str, minutes: i64| -> QuotaWindow {
        buckets
            .iter()
            .find(|bucket| bucket.window.as_deref() == Some(window))
            .map(|bucket| QuotaWindow {
                used_percent: bucket.used_percent,
                window_minutes: Some(minutes),
                reset_after_seconds: None,
                reset_at_unix: bucket.reset_at_unix,
                limit_name: bucket.display_name.clone(),
            })
            .unwrap_or_default()
    };
    Some(AccountUsage {
        plan_type: Some("ClinePass".to_string()),
        primary: flat("five_hour", 300),
        secondary: flat("weekly", 10_080),
        groups: vec![QuotaGroup {
            display_name: Some("ClinePass".to_string()),
            models: None,
            buckets,
        }],
        observed_at_unix: Some(now_unix),
        ..Default::default()
    })
}

/// SuperGrok / X Premium weekly credit pool from the Grok CLI chat proxy
/// (`GET /v1/billing?format=credits`).
///
/// Contract: `{config:{currentPeriod:{type,start,end}, creditUsagePercent,
/// productUsage:[{product, usagePercent?}]}}`. `creditUsagePercent` is already a
/// percent and covers the whole shared pool; products that have not been used
/// omit `usagePercent` and are reported as 0. A missing pool percent is a
/// broken response and yields `None` rather than a fake 0%.
pub fn parse_xai_billing_credits(body: &serde_json::Value, now_unix: i64) -> Option<AccountUsage> {
    let config = body.get("config")?;
    let percent = config.get("creditUsagePercent").and_then(|v| v.as_f64())?;
    let reset = config
        .get("currentPeriod")
        .and_then(|period| period.get("end"))
        .or_else(|| config.get("billingPeriodEnd"))
        .and_then(|v| v.as_str())
        .and_then(parse_offset_datetime_unix);
    let mut weekly = usage_bucket("Weekly", percent, reset, now_unix);
    weekly.bucket_id = Some("weekly".to_string());
    weekly.window = Some("weekly".to_string());
    let mut buckets = vec![weekly];
    for item in config
        .get("productUsage")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(product) = item.get("product").and_then(|v| v.as_str()) else {
            continue;
        };
        let used = item
            .get("usagePercent")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let mut bucket = usage_bucket(product, used, reset, now_unix);
        bucket.bucket_id = Some(product.to_string());
        buckets.push(bucket);
    }
    Some(AccountUsage {
        primary: QuotaWindow {
            used_percent: buckets[0].used_percent,
            window_minutes: Some(10_080),
            reset_after_seconds: None,
            reset_at_unix: reset,
            limit_name: Some("Weekly".to_string()),
        },
        groups: vec![QuotaGroup {
            display_name: Some("Grok".to_string()),
            models: None,
            buckets,
        }],
        observed_at_unix: Some(now_unix),
        ..Default::default()
    })
}

/// InferX marketplace wallet. `GET /v1/balance` authenticates with the
/// account's own key as bearer auth and reports the prepaid wallet in integer
/// microcredits. There are no quota windows, so this fills only the credit
/// fields rather than inventing a percentage the endpoint never reports.
///
/// Contract: `{microcreditsPerCredit, unit, wallet:{available, balance, held}}`.
/// `available` is the spendable amount (`balance - held`) and is what an
/// operator acts on, so it is the quantity reported here.
pub fn parse_inferx_balance(body: &serde_json::Value, now_unix: i64) -> Option<AccountUsage> {
    let per_credit = body
        .get("microcreditsPerCredit")
        .and_then(|v| v.as_f64())
        .filter(|v| *v > 0.0)?;
    let available = body
        .get("wallet")?
        .get("available")
        .and_then(|v| v.as_f64())?;
    let credits = available / per_credit;
    Some(AccountUsage {
        credits_balance: Some(credits),
        has_credits: Some(credits > 0.0),
        observed_at_unix: Some(now_unix),
        ..Default::default()
    })
}

/// One page of Anthropic's `GET /v1/organizations/analytics/cost`: the summed
/// amount in cents (the API's lowest USD unit) and the next page's cursor.
/// `None` for anything that is not a USD cost page, so a malformed reply or a
/// cursor-less `has_more` can never read as "spent nothing".
pub fn parse_analytics_cost_page(body: &serde_json::Value) -> Option<(f64, Option<String>)> {
    let mut cents = 0.0;
    for row in body.get("data")?.as_array()? {
        let cost = row.get("cost")?;
        if cost
            .get("currency")
            .and_then(|v| v.as_str())
            .is_some_and(|currency| !currency.eq_ignore_ascii_case("USD"))
        {
            return None;
        }
        let amount = cost.get("amount")?;
        cents += amount
            .as_str()
            .and_then(|text| text.parse::<f64>().ok())
            .or_else(|| amount.as_f64())
            .filter(|value| value.is_finite())?;
    }
    if body.get("has_more").and_then(|v| v.as_bool()) != Some(true) {
        return Some((cents, None));
    }
    let next = body.get("next_page")?.as_str()?.to_string();
    Some((cents, Some(next)))
}

/// Coding-plan monitor payload from `GET /api/monitor/usage/quota/limit`.
///
/// `percentage` is consumption, the same orientation as every other provider.
/// Reset times arrive as unix milliseconds. A body with no measured limit is
/// not a snapshot, so the caller keeps the previous one instead of painting 0%.
pub fn parse_coding_plan_quota(body: &serde_json::Value, now_unix: i64) -> AccountUsage {
    let data = body.get("data").unwrap_or(body);
    let Some(limits) = data.get("limits").and_then(|value| value.as_array()) else {
        return AccountUsage::default();
    };
    let mut tokens = Vec::new();
    let mut tools = Vec::new();
    for limit in limits {
        let Some(used) = coding_plan_used_percent(limit) else {
            continue;
        };
        let kind = limit
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let unit = json_i64(limit.get("unit")).unwrap_or(0);
        let number = json_i64(limit.get("number")).unwrap_or(0);
        let (label, window) = coding_plan_limit_label(kind, unit, number);
        let bucket = QuotaBucket {
            display_name: Some(label),
            window,
            used_percent: Some((used.clamp(0.0, 100.0) * 100.0).round() / 100.0),
            reset_at_unix: limit
                .get("nextResetTime")
                .or_else(|| limit.get("next_reset_time"))
                .and_then(coding_plan_reset_unix),
            ..QuotaBucket::default()
        };
        if kind.eq_ignore_ascii_case("TIME_LIMIT") {
            tools.push(bucket);
        } else {
            tokens.push(bucket);
        }
    }
    tokens.append(&mut tools);
    if tokens.is_empty() {
        return AccountUsage::default();
    }
    AccountUsage {
        plan_type: data
            .get("level")
            .or_else(|| data.get("plan"))
            .and_then(|value| value.as_str())
            .map(str::to_string),
        groups: vec![QuotaGroup {
            display_name: Some("GLM Coding Plan".to_string()),
            buckets: tokens,
            models: None,
        }],
        observed_at_unix: Some(now_unix),
        ..AccountUsage::default()
    }
}

fn coding_plan_limit_label(kind: &str, unit: i64, number: i64) -> (String, Option<String>) {
    if kind.eq_ignore_ascii_case("TIME_LIMIT") {
        return ("Tools".to_string(), None);
    }
    match (unit, number) {
        (3, 5) => ("5h".to_string(), Some("5h".to_string())),
        (6, 1) => ("Week".to_string(), Some("week".to_string())),
        _ => {
            let name = if kind.is_empty() {
                "Quota".to_string()
            } else {
                kind.to_string()
            };
            (name, None)
        }
    }
}

fn coding_plan_used_percent(limit: &serde_json::Value) -> Option<f64> {
    if let Some(percent) =
        json_f64(limit.get("percentage")).or_else(|| json_f64(limit.get("percent")))
    {
        return Some(percent);
    }
    json_f64(limit.get("remaining")).map(|remaining| 100.0 - remaining)
}

fn pacific_offset_secs(utc_unix: i64) -> i64 {
    use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
    let dt = DateTime::<Utc>::from_timestamp(utc_unix, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"));
    let year = dt.year();
    let mar1 = NaiveDate::from_ymd_opt(year, 3, 1).expect("mar 1");
    let mar_sun_offset = (7 - mar1.weekday().num_days_from_sunday() as i64) % 7;
    let second_sun = (1 + mar_sun_offset + 7) as u32;
    let dst_start = Utc
        .from_utc_datetime(
            &NaiveDate::from_ymd_opt(year, 3, second_sun)
                .expect("dst start date")
                .and_hms_opt(10, 0, 0)
                .expect("10:00"),
        )
        .timestamp();

    let nov1 = NaiveDate::from_ymd_opt(year, 11, 1).expect("nov 1");
    let nov_sun_offset = (7 - nov1.weekday().num_days_from_sunday() as i64) % 7;
    let first_sun = (1 + nov_sun_offset) as u32;
    let dst_end = Utc
        .from_utc_datetime(
            &NaiveDate::from_ymd_opt(year, 11, first_sun)
                .expect("dst end date")
                .and_hms_opt(9, 0, 0)
                .expect("09:00"),
        )
        .timestamp();

    if utc_unix >= dst_start && utc_unix < dst_end {
        -7 * 3600
    } else {
        -8 * 3600
    }
}

pub fn pacific_quota_day_bounds(now_unix: i64) -> (i64, i64) {
    use chrono::{DateTime, NaiveDate, TimeZone, Utc};
    let offset = pacific_offset_secs(now_unix);
    let local_dt = DateTime::<Utc>::from_timestamp(now_unix + offset, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"));
    let today = local_dt.date_naive();
    let tomorrow = today.succ_opt().unwrap_or(today);
    let midnight_utc = |date: NaiveDate| -> i64 {
        let naive = date.and_hms_opt(0, 0, 0).expect("00:00");
        let base_utc = Utc.from_utc_datetime(&naive).timestamp();
        let off = pacific_offset_secs(base_utc + 8 * 3600);
        base_utc - off
    };
    (midnight_utc(today), midnight_utc(tomorrow))
}

pub fn next_pacific_midnight_unix(now_unix: i64) -> i64 {
    pacific_quota_day_bounds(now_unix).1
}

pub fn current_pacific_quota_day_start_rfc3339(now_unix: i64) -> String {
    let start_unix = pacific_quota_day_bounds(now_unix).0;
    chrono::DateTime::<chrono::Utc>::from_timestamp(start_unix, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

fn is_aistudio_daily_cooldown(reason: &str) -> bool {
    let prefix = reason.split(':').next().unwrap_or("").trim();
    prefix == "每日限额" || prefix.eq_ignore_ascii_case("daily limit")
}

fn display_aistudio_model(model_id: &str) -> String {
    match model_id {
        "gemini-4-neon" => "Gemini Neon".to_string(),
        "gemini-helium" => "Gemini Helium".to_string(),
        "gemini-4-carbon" => "Gemini Carbon".to_string(),
        "gemini-4-hydrogen" => "Gemini Hydrogen".to_string(),
        "gemini-3.8-flash" => "Gemini 3.8 Flash".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AiStudioQuotaCap {
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub updated_at_unix: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AiStudioQuotaCaps {
    #[serde(default)]
    pub caps: BTreeMap<String, AiStudioQuotaCap>,
}

impl AiStudioQuotaCaps {
    const MIN_OBSERVED_TOKENS: u64 = 100_000;

    pub fn seeded_default() -> Self {
        let mut caps = BTreeMap::new();
        let mut add = |acct: &str, model: &str, tokens: u64, requests: Option<u64>, src: &str| {
            caps.insert(
                format!("{}:{model}", acct.to_ascii_lowercase()),
                AiStudioQuotaCap {
                    tokens: Some(tokens),
                    requests,
                    source: src.to_string(),
                    updated_at_unix: 0,
                },
            );
        };
        add(
            "nicepopo8602@gmail.com",
            "gemini-4-neon",
            15_000_000,
            Some(100),
            "observed-2026-12-19",
        );
        add(
            "linkeningdev@gmail.com",
            "gemini-4-neon",
            15_000_000,
            Some(100),
            "observed-2026-12-19",
        );
        add(
            "nicepopo8602@gmail.com",
            "gemini-helium",
            35_000_000,
            None,
            "observed-2026-12-19",
        );
        add(
            "linkeningdev@gmail.com",
            "gemini-helium",
            35_000_000,
            None,
            "seed-2026-12-19",
        );
        add(
            "freedomzero91@gmail.com",
            "gemini-helium",
            10_000_000,
            None,
            "observed-2026-12-19",
        );
        add(
            "nicepopo8602@gmail.com",
            "gemini-4-carbon",
            20_000_000,
            None,
            "observed-2026-12-18",
        );
        add(
            "linkeningdev@gmail.com",
            "gemini-4-carbon",
            10_000_000,
            None,
            "observed-2026-12-18",
        );
        add(
            "nicepopo8602@gmail.com",
            "gemini-4-hydrogen",
            33_400_000,
            None,
            "observed-2026-12-18",
        );
        add(
            "linkeningdev@gmail.com",
            "gemini-4-hydrogen",
            16_300_000,
            None,
            "observed-2026-12-18",
        );
        add(
            "freedomzero91@gmail.com",
            "gemini-4-hydrogen",
            8_000_000,
            None,
            "observed-2026-12-18",
        );
        Self { caps }
    }

    pub fn load_or_seed(path: &std::path::Path) -> (Self, bool) {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                return (parsed, false);
            }
            tracing::warn!(path = %path.display(), "invalid aistudio-quota-caps.json; reseeding defaults");
        }
        (Self::seeded_default(), true)
    }

    pub fn save_atomic(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, format!("{body}\n"))?;
        std::fs::rename(&tmp, path)
    }

    pub fn lookup(&self, account: &str, model: &str, tier: &str) -> Option<AiStudioQuotaCap> {
        let key = format!("{}:{model}", account.to_ascii_lowercase());
        if let Some(entry) = self.caps.get(&key) {
            return Some(entry.clone());
        }
        let is_free = tier.eq_ignore_ascii_case("free");
        let (tokens, requests) = match (model, is_free) {
            ("gemini-4-neon", false) => (15_000_000, Some(100)),
            ("gemini-helium", false) => (35_000_000, None),
            ("gemini-helium", true) => (10_000_000, None),
            ("gemini-4-carbon", false) => (10_000_000, None),
            ("gemini-4-hydrogen", false) => (16_000_000, None),
            ("gemini-4-hydrogen", true) => (8_000_000, None),
            _ => return None,
        };
        Some(AiStudioQuotaCap {
            tokens: Some(tokens),
            requests,
            source: "tier-default".to_string(),
            updated_at_unix: 0,
        })
    }

    pub fn calibrate(
        &mut self,
        account: &str,
        model: &str,
        used_tokens: u64,
        daily_429: bool,
        now_unix: i64,
    ) -> bool {
        if used_tokens < Self::MIN_OBSERVED_TOKENS {
            return false;
        }
        let key = format!("{}:{model}", account.to_ascii_lowercase());
        if daily_429 {
            let entry = self.caps.entry(key).or_default();
            let changed = match entry.tokens {
                Some(prev) if prev > 0 && entry.source == "observed" => {
                    let diff = used_tokens.abs_diff(prev);
                    diff * 100 > prev
                }
                _ => true,
            };
            if changed {
                entry.tokens = Some(used_tokens);
                entry.source = "observed".to_string();
                entry.updated_at_unix = now_unix;
                return true;
            }
            return false;
        }
        if let Some(entry) = self.caps.get_mut(&key) {
            if entry.tokens.is_some_and(|prev| used_tokens > prev) {
                entry.tokens = Some(used_tokens);
                entry.source = "lower-bound".to_string();
                entry.updated_at_unix = now_unix;
                return true;
            }
        }
        false
    }
}

const AISTUDIO_CORE_MODELS: &[&str] = &[
    "gemini-4-neon",
    "gemini-helium",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
];

pub fn parse_aistudio2api_quota(
    accounts_json: &serde_json::Value,
    cooldowns_json: &serde_json::Value,
    usage_pairs_json: Option<&serde_json::Value>,
    now_unix: i64,
) -> AccountUsage {
    let mut caps = AiStudioQuotaCaps::seeded_default();
    parse_aistudio2api_quota_with_caps(
        accounts_json,
        cooldowns_json,
        usage_pairs_json,
        &mut caps,
        now_unix,
    )
    .0
}

/// Parses aistudio2api accounts, cooldowns, and quota-day usage pairs into
/// per-account, per-model buckets and calibrates `caps` in place when a daily
/// 429 or a new lower bound is observed. Returns `(usage, caps_changed)`.
pub fn parse_aistudio2api_quota_with_caps(
    accounts_json: &serde_json::Value,
    cooldowns_json: &serde_json::Value,
    usage_pairs_json: Option<&serde_json::Value>,
    caps: &mut AiStudioQuotaCaps,
    now_unix: i64,
) -> (AccountUsage, bool) {
    let Some(accounts) = accounts_json
        .get("accounts")
        .and_then(|value| value.as_array())
    else {
        return (AccountUsage::default(), false);
    };

    let mut usage_by_pair: HashMap<(String, String), (u64, u64)> = HashMap::new();
    if let Some(pairs_val) = usage_pairs_json {
        let pair_items = pairs_val
            .get("pairs")
            .and_then(|value| value.as_array())
            .or_else(|| pairs_val.as_array());
        if let Some(items) = pair_items {
            for item in items {
                let Some(acct) = item.get("account").and_then(|v| v.as_str()) else {
                    continue;
                };
                let acct = acct.trim();
                if acct.is_empty() {
                    continue;
                }
                let acct_key = acct.to_ascii_lowercase();
                let req = item.get("requests").and_then(|v| v.as_u64()).unwrap_or(0);
                let tok = item
                    .get("total_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(model) = item.get("model").and_then(|v| v.as_str()) {
                    let model = model.trim();
                    if !model.is_empty() {
                        let p = usage_by_pair
                            .entry((acct_key, model.to_string()))
                            .or_default();
                        p.0 = p.0.saturating_add(req);
                        p.1 = p.1.saturating_add(tok);
                    }
                }
            }
        }
    }

    let mut cooldowns_by_account: HashMap<String, Vec<(String, String, i64, String)>> =
        HashMap::new();
    if let Some(cds) = cooldowns_json
        .get("cooldowns")
        .and_then(|value| value.as_array())
    {
        for cd in cds {
            let until_unix = cd
                .get("until")
                .and_then(|v| v.as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
                .unwrap_or(0);
            if until_unix <= now_unix {
                continue;
            }
            let acct = cd
                .get("account_id")
                .or_else(|| cd.get("account_label"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if acct.is_empty() {
                continue;
            }
            let model_id = cd
                .get("model_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let scope = cd
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let reason = cd
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            cooldowns_by_account
                .entry(acct)
                .or_default()
                .push((scope, model_id, until_unix, reason));
        }
    }

    let next_reset = next_pacific_midnight_unix(now_unix);
    let mut caps_changed = false;
    let mut groups = Vec::new();
    for acct in accounts {
        let email = acct
            .get("id")
            .or_else(|| acct.get("email"))
            .or_else(|| acct.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if email.is_empty() {
            continue;
        }
        let tier = acct
            .get("benefit_tier")
            .or_else(|| acct.get("tier"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let enabled = acct
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let state = acct
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let callable: BTreeSet<String> = acct
            .get("callable_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let key = email.to_ascii_lowercase();
        let mut group_parts = Vec::new();
        if tier.is_empty() {
            group_parts.push(email.to_string());
        } else {
            group_parts.push(format!("{email} ({tier})"));
        }
        if !enabled {
            group_parts.push("disabled".to_string());
        } else if !state.is_empty() && state != "ready" && state != "busy" {
            group_parts.push(state.to_string());
        }

        let acct_cds = cooldowns_by_account.remove(&key).unwrap_or_default();
        let account_wide_until = acct_cds
            .iter()
            .filter(|(scope, model_id, _, _)| {
                model_id.is_empty() || scope.is_empty() || scope.eq_ignore_ascii_case("account")
            })
            .map(|(_, _, until, _)| *until)
            .max();

        let mut model_cd: HashMap<String, (i64, String)> = HashMap::new();
        for (scope, model_id, until_unix, reason) in acct_cds {
            if model_id.is_empty() || scope.eq_ignore_ascii_case("account") {
                continue;
            }
            model_cd
                .entry(model_id)
                .and_modify(|cur| {
                    if until_unix > cur.0 {
                        *cur = (until_unix, reason.clone());
                    }
                })
                .or_insert((until_unix, reason));
        }

        let is_free = tier.eq_ignore_ascii_case("free");
        let mut ordered_models: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for &core in AISTUDIO_CORE_MODELS {
            let has_activity = usage_by_pair
                .get(&(key.clone(), core.to_string()))
                .is_some_and(|(r, t)| *r > 0 || *t > 0)
                || model_cd.contains_key(core);
            let allowed = if !callable.is_empty() {
                callable.contains(core)
            } else {
                !(is_free && (core == "gemini-4-neon" || core == "gemini-4-carbon"))
            };
            if (allowed || has_activity) && seen.insert(core.to_string()) {
                ordered_models.push(core.to_string());
            }
        }
        let mut extras: Vec<String> = usage_by_pair
            .iter()
            .filter(|((a, _), (r, t))| a == &key && (*r > 0 || *t > 0))
            .map(|((_, m), _)| m.clone())
            .chain(model_cd.keys().cloned())
            .filter(|m| !seen.contains(m))
            .collect();
        extras.sort();
        extras.dedup();
        ordered_models.extend(extras);

        let mut buckets = Vec::new();
        for model_id in ordered_models {
            let (used_req, used_tok) = usage_by_pair
                .get(&(key.clone(), model_id.clone()))
                .copied()
                .unwrap_or((0, 0));
            let cd = model_cd.get(&model_id);
            let daily_429 = cd.is_some_and(|(_, reason)| is_aistudio_daily_cooldown(reason));
            if caps.calibrate(&key, &model_id, used_tok, daily_429, now_unix) {
                caps_changed = true;
            }
            let cap = caps.lookup(&key, &model_id, tier);
            let label = display_aistudio_model(&model_id);
            let used_percent = if cd.is_some() || account_wide_until.is_some() {
                Some(100.0)
            } else if let Some(cap) = cap {
                let tok_pct = cap
                    .tokens
                    .map(|c| used_tok as f64 / c.max(1) as f64 * 100.0)
                    .unwrap_or(0.0);
                let req_pct = cap
                    .requests
                    .map(|c| used_req as f64 / c.max(1) as f64 * 100.0)
                    .unwrap_or(0.0);
                Some(tok_pct.max(req_pct).clamp(0.0, 99.0).round())
            } else {
                None
            };
            let reset_at = cd
                .map(|(u, _)| *u)
                .into_iter()
                .chain(account_wide_until)
                .max()
                .unwrap_or(next_reset);
            buckets.push(QuotaBucket {
                bucket_id: Some(format!("{email}:{model_id}")),
                display_name: Some(label),
                window: None,
                used_percent,
                reset_at_unix: Some(reset_at),
            });
        }

        if buckets.is_empty() {
            buckets.push(QuotaBucket {
                bucket_id: Some(format!("{email}:daily")),
                display_name: Some("Daily reset".to_string()),
                window: None,
                used_percent: account_wide_until.map(|_| 100.0),
                reset_at_unix: Some(account_wide_until.unwrap_or(next_reset)),
            });
        }

        groups.push(QuotaGroup {
            display_name: Some(group_parts.join(" · ")),
            models: None,
            buckets,
        });
    }

    if groups.is_empty() {
        return (AccountUsage::default(), false);
    }

    (
        AccountUsage {
            groups,
            observed_at_unix: Some(now_unix),
            refreshed_at_unix: Some(now_unix),
            refresh_status: Some("ok".to_string()),
            ..AccountUsage::default()
        },
        caps_changed,
    )
}

fn coding_plan_reset_unix(value: &serde_json::Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))?;
    if raw <= 0 {
        return None;
    }
    Some(if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    })
}

fn json_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_i64().map(|number| number as f64))
    })
}

fn json_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number as i64))
    })
}

/// Seconds until the window resets, preferring the absolute timestamp because
/// the relative value ages as the snapshot sits in memory.
pub fn seconds_until_reset(
    window: &QuotaWindow,
    observed_at: Option<i64>,
    now: i64,
) -> Option<i64> {
    if let Some(at) = window.reset_at_unix.filter(|v| *v > 0) {
        return Some((at - now).max(0));
    }
    let after = window.reset_after_seconds.filter(|v| *v > 0)?;
    let observed = observed_at?;
    Some((after - (now - observed)).max(0))
}

/// Wire shape of `GET https://chatgpt.com/backend-api/wham/usage`.
///
/// Preferred over scraping response headers: it needs no traffic through the
/// account, states each window's length explicitly, and is the only source for
/// the reset-credit balance that one-click reset spends.
#[derive(Debug, Clone, Deserialize)]
pub struct WhamUsage {
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub rate_limit: Option<WhamRateLimit>,
    #[serde(default)]
    pub credits: Option<WhamCredits>,
    #[serde(default)]
    pub rate_limit_reset_credits: Option<WhamResetCredits>,
    #[serde(default)]
    pub code_review_rate_limit: Option<WhamRateLimit>,
    #[serde(default)]
    pub additional_rate_limits: Option<Vec<WhamAdditionalRateLimit>>,
    #[serde(default)]
    pub model_usage: Option<std::collections::BTreeMap<String, WhamModelUsageEntry>>,
    #[serde(default)]
    pub chatpass: Option<WhamChatpass>,
    #[serde(default)]
    pub spend_control: Option<WhamSpendControl>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamModelUsageEntry {
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub available_at: Option<String>,
    #[serde(default)]
    pub credits_would_enable: Option<bool>,
}

/// Whether a `model_usage` key is an upstream conversation identifier rather
/// than a model.
///
/// The usage payload mixes per-conversation counters into `model_usage` under a
/// `chat_<digits>` namespace. Treating those keys as models invented catalog
/// entries such as `chat_20706`, so they are dropped at ingestion instead. The
/// match is deliberately narrow: real ids such as `tab_flash_lite_preview` also
/// carry underscores and must survive.
pub fn is_conversation_id(id: &str) -> bool {
    id.strip_prefix("chat_")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether an upstream model id marks an entitlement the account cannot use.
///
/// Antigravity lists variants the signed-in account is not entitled to under a
/// `-disabled` suffix: an entitled account is offered
/// `gemini-4-argon-high/-medium/-low`, while the rest receive a single
/// `gemini-4-argon-disabled`. The suffix is the upstream's own "not for this
/// account" marker and a request to it answers `404 NOT_FOUND`, so publishing
/// it under `/v1/models` advertises a model that can never serve traffic.
pub fn is_disabled_variant_id(id: &str) -> bool {
    id.strip_suffix("-disabled")
        .is_some_and(|rest| !rest.is_empty())
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamAdditionalRateLimit {
    pub limit_name: String,
    pub metered_feature: String,
    #[serde(default)]
    pub rate_limit: Option<Option<WhamRateLimit>>,
    #[serde(default)]
    pub normal_model_slug: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamChatpass {
    #[serde(default)]
    pub windows: Vec<WhamWindow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamSpendControl {
    #[serde(default)]
    pub reached: Option<bool>,
    #[serde(default)]
    pub individual_limit: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamRateLimit {
    #[serde(default)]
    pub primary_window: Option<WhamWindow>,
    #[serde(default)]
    pub secondary_window: Option<WhamWindow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamWindow {
    #[serde(default)]
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub limit_window_seconds: Option<i64>,
    #[serde(default)]
    pub reset_after_seconds: Option<i64>,
    #[serde(default)]
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamCredits {
    #[serde(default)]
    pub has_credits: Option<bool>,
    #[serde(default)]
    pub unlimited: Option<bool>,
    /// Sent as a JSON string (e.g. "0"), not a number.
    #[serde(default)]
    pub balance: Option<String>,
    #[serde(default)]
    pub overage_limit_reached: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhamResetCredits {
    #[serde(default)]
    pub available_count: Option<i64>,
}

/// Wire shape of `GET https://chatgpt.com/backend-api/wham/rate-limit-reset-credits`.
///
/// The usage endpoint reports how many credits exist; this one is the only
/// source for when each of them expires.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WhamResetCreditList {
    #[serde(default)]
    pub available_count: Option<i64>,
    #[serde(default)]
    pub credits: Vec<WhamResetCreditEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WhamResetCreditEntry {
    #[serde(default)]
    pub granted_at: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

/// Anthropic's own reset offer ("cedar_ember") from the OAuth usage payload.
///
/// The offer is surface-gated: the same endpoint answers an empty block unless
/// the caller presents the Claude Code CLI user agent, and ineligible orgs
/// (Enterprise, or a team org outside the promotion) report
/// `ineligible_reason: "org_not_eligible"` with no grants at all. Only an
/// explicit `eligible: true` is treated as "this account has resets", so an
/// absent or refused block never fabricates a reset button.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CedarEmberStatus {
    #[serde(default)]
    pub eligible: Option<bool>,
    #[serde(default)]
    pub ineligible_reason: Option<String>,
    #[serde(default)]
    pub next_grant_id: Option<String>,
    #[serde(default)]
    pub grants: Vec<CedarEmberGrant>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CedarEmberGrant {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub resets_total: Option<i64>,
    #[serde(default)]
    pub resets_left: Option<i64>,
    #[serde(default)]
    pub starts_at: Option<String>,
    #[serde(default)]
    pub ends_at: Option<String>,
    #[serde(default)]
    pub paused: Option<bool>,
    #[serde(default)]
    pub usable_now: Option<bool>,
}

impl CedarEmberStatus {
    /// Count and per-grant expiry in the shared reset-credit shape.
    ///
    /// A grant that has lapsed or is paused cannot be spent, so it is dropped
    /// from the count rather than offered; a grant with no expiry is kept,
    /// because unknown is not the same as gone.
    pub fn into_reset_credits(self, now_unix: i64) -> (Option<i64>, Vec<ResetCredit>) {
        if self.eligible != Some(true) {
            return (None, Vec::new());
        }
        let mut credits: Vec<ResetCredit> = self
            .grants
            .into_iter()
            .filter(|grant| grant.paused != Some(true))
            .filter(|grant| grant.resets_left.unwrap_or(0) > 0)
            .map(|grant| ResetCredit {
                id: grant.id,
                granted_at_unix: grant
                    .starts_at
                    .as_deref()
                    .and_then(parse_offset_datetime_unix),
                expires_at_unix: grant
                    .ends_at
                    .as_deref()
                    .and_then(parse_offset_datetime_unix),
                status: None,
                label: grant.label,
            })
            .filter(|credit| credit.expires_at_unix.is_none_or(|at| at > now_unix))
            .collect();
        credits.sort_by_key(|credit| credit.expires_at_unix.unwrap_or(i64::MAX));
        let available = credits
            .iter()
            .filter(|credit| credit.expires_at_unix.is_none_or(|at| at > now_unix))
            .count() as i64;
        (Some(available), credits)
    }
}

/// Statuses that mean the credit is gone. Anything else - including a status
/// this build has never seen - is kept, because dropping an unknown state
/// would hide a credit the account can still spend.
fn reset_credit_is_spent(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "redeemed" | "consumed" | "expired" | "revoked"
    )
}

impl WhamResetCreditList {
    /// Credits that can still be spent, soonest expiry first.
    ///
    /// The endpoint returns history, so spent and lapsed entries are dropped;
    /// counting them would promise resets the account no longer has. An entry
    /// with no expiry sorts last rather than being discarded - unknown is not
    /// the same as imminent.
    pub fn into_available(self, now_unix: i64) -> Vec<ResetCredit> {
        let mut credits: Vec<ResetCredit> = self
            .credits
            .into_iter()
            .filter(|c| !c.status.as_deref().is_some_and(reset_credit_is_spent))
            .map(|c| ResetCredit {
                id: None,
                granted_at_unix: c.granted_at.as_deref().and_then(parse_offset_datetime_unix),
                expires_at_unix: c.expires_at.as_deref().and_then(parse_offset_datetime_unix),
                status: c.status,
                label: None,
            })
            .filter(|c| c.expires_at_unix.is_none_or(|at| at > now_unix))
            .collect();
        credits.sort_by_key(|c| c.expires_at_unix.unwrap_or(i64::MAX));
        credits
    }
}

fn parse_wham_additional_rate_limits(
    items: Vec<WhamAdditionalRateLimit>,
    to_window: impl Fn(WhamWindow) -> QuotaWindow,
    groups: &mut Vec<QuotaGroup>,
) {
    for item in items {
        let Some(Some(rate_limit)) = item.rate_limit else {
            continue;
        };
        let mut buckets = Vec::new();
        for (identity, window) in [
            ("primary", rate_limit.primary_window),
            ("secondary", rate_limit.secondary_window),
        ] {
            if let Some(window) = window {
                let window = to_window(window);
                buckets.push(QuotaBucket {
                    bucket_id: Some(format!("{}-{identity}", item.metered_feature)),
                    display_name: Some(format!("{} ({identity})", item.limit_name)),
                    window: window.window_minutes.map(|m| format!("{m}m")),
                    used_percent: window.used_percent,
                    reset_at_unix: window.reset_at_unix,
                });
            }
        }
        if !buckets.is_empty() {
            groups.push(QuotaGroup {
                display_name: Some(item.limit_name),
                models: item.normal_model_slug.or(Some(item.metered_feature)),
                buckets,
            });
        }
    }
}

impl WhamUsage {
    pub fn into_account_usage(self, now_unix: i64) -> AccountUsage {
        let to_window = |w: WhamWindow| QuotaWindow {
            used_percent: w.used_percent,
            window_minutes: w.limit_window_seconds.map(|s| s / 60),
            reset_after_seconds: w.reset_after_seconds,
            reset_at_unix: w.reset_at,
            limit_name: None,
        };
        let rl = self.rate_limit.unwrap_or(WhamRateLimit {
            primary_window: None,
            secondary_window: None,
        });
        let mut windows: Vec<QuotaWindow> = [rl.primary_window, rl.secondary_window]
            .into_iter()
            .flatten()
            .map(to_window)
            .filter(|w| !w.is_empty())
            .collect();
        // Order by length so the short session window is always `primary`,
        // matching the header path regardless of upstream field order.
        windows.sort_by_key(|w| w.window_minutes.unwrap_or(i64::MAX));

        let mut groups = Vec::new();

        // 1. Chatpass distinct actual quota windows
        if let Some(cp) = self.chatpass {
            if !cp.windows.is_empty() {
                let buckets: Vec<QuotaBucket> = cp
                    .windows
                    .into_iter()
                    .enumerate()
                    .map(|(i, w)| {
                        let win_label = w.limit_window_seconds.map(|s| format!("{}m", s / 60));
                        QuotaBucket {
                            bucket_id: Some(format!(
                                "chatpass-{}",
                                w.limit_window_seconds.unwrap_or(i as i64)
                            )),
                            display_name: Some(format!(
                                "Chatpass {}",
                                win_label.as_deref().unwrap_or("window")
                            )),
                            window: win_label,
                            used_percent: w.used_percent,
                            reset_at_unix: w.reset_at,
                        }
                    })
                    .collect();
                groups.push(QuotaGroup {
                    display_name: Some("Chatpass".to_string()),
                    models: Some("chatpass".to_string()),
                    buckets,
                });
            }
        }

        // 2. Code review rate limit
        if let Some(cr) = self.code_review_rate_limit {
            let mut buckets = Vec::new();
            if let Some(pw) = cr.primary_window {
                let w = to_window(pw);
                buckets.push(QuotaBucket {
                    bucket_id: Some("code-review-primary".to_string()),
                    display_name: Some("Code Review (primary)".to_string()),
                    window: w.window_minutes.map(|m| format!("{}m", m)),
                    used_percent: w.used_percent,
                    reset_at_unix: w.reset_at_unix,
                });
            }
            if let Some(sw) = cr.secondary_window {
                let w = to_window(sw);
                buckets.push(QuotaBucket {
                    bucket_id: Some("code-review-secondary".to_string()),
                    display_name: Some("Code Review (secondary)".to_string()),
                    window: w.window_minutes.map(|m| format!("{}m", m)),
                    used_percent: w.used_percent,
                    reset_at_unix: w.reset_at_unix,
                });
            }
            if !buckets.is_empty() {
                groups.push(QuotaGroup {
                    display_name: Some("Code Review".to_string()),
                    models: Some("code-review".to_string()),
                    buckets,
                });
            }
        }

        // 3. Additional rate limits
        if let Some(addl) = self.additional_rate_limits {
            parse_wham_additional_rate_limits(addl, to_window, &mut groups);
        }

        // 4. Model availability metadata (NOT invented percentages from usage counters)
        let model_availability = self.model_usage.map(|mu| {
            mu.into_iter()
                .filter(|(id, _)| !is_conversation_id(id) && !is_disabled_variant_id(id))
                .map(|(k, v)| {
                    (
                        k,
                        ModelAvailability {
                            available: v.available,
                            available_at: v.available_at,
                            credits_would_enable: v.credits_would_enable,
                            ..Default::default()
                        },
                    )
                })
                .filter(|(_, model)| {
                    model.available.is_some()
                        || model.available_at.is_some()
                        || model.credits_would_enable.is_some()
                })
                .collect()
        });

        let credits = self.credits;
        let overage_flag = credits.as_ref().and_then(|c| c.overage_limit_reached);
        let spend_flag = self.spend_control.as_ref().and_then(|s| s.reached);
        let overage_limit_reached = match (overage_flag, spend_flag) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            (Some(f), None) | (None, Some(f)) => Some(f),
            (None, None) => None,
        };
        AccountUsage {
            plan_type: self.plan_type,
            active_limit: None,
            primary: windows.first().cloned().unwrap_or_default(),
            secondary: windows.get(1).cloned().unwrap_or_default(),
            credits_balance: credits
                .as_ref()
                .and_then(|c| c.balance.as_ref())
                .and_then(|b| b.trim().parse::<f64>().ok()),
            credits_unlimited: credits.as_ref().and_then(|c| c.unlimited),
            has_credits: credits.as_ref().and_then(|c| c.has_credits),
            overage_limit_reached,
            reset_credits_available: self
                .rate_limit_reset_credits
                .and_then(|r| r.available_count),
            groups,
            observed_at_unix: Some(now_unix),
            refreshed_at_unix: Some(now_unix),
            last_refresh_error: None,
            refresh_status: Some("ok".to_string()),
            model_availability,
            ..Default::default()
        }
    }
}

/// Bounded head/tail capture of a streamed body: the first `cap` bytes and
/// the last `cap` bytes, enough to locate usage objects without ever holding
/// the whole stream in memory.
#[derive(Debug, Default)]
pub struct HeadTailCapture {
    head: Vec<u8>,
    tail: Vec<u8>,
    cap: usize,
}

const CAPTURE_WINDOW: usize = 8 * 1024;

impl HeadTailCapture {
    pub fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            cap: CAPTURE_WINDOW,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        let head_room = self.cap.saturating_sub(self.head.len());
        if head_room > 0 {
            let take = head_room.min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
        }
        if chunk.len() >= self.cap {
            self.tail.clear();
            self.tail
                .extend_from_slice(&chunk[chunk.len() - self.cap..]);
        } else {
            let overflow = (self.tail.len() + chunk.len()).saturating_sub(self.cap);
            if overflow > 0 {
                self.tail.drain(..overflow);
            }
            self.tail.extend_from_slice(chunk);
        }
    }

    pub fn parts(&self) -> (&[u8], &[u8]) {
        (&self.head, &self.tail)
    }
}

/// Extract a total token count from the captured head/tail windows of a
/// response body. Handles the four wire shapes the gateway relays:
/// OpenAI-style `"usage":{...}` in both the chat-completions
/// (`prompt_tokens`) and Responses API (`input_tokens` +
/// `input_tokens_details`) variants (JSON or SSE frame), Gemini
/// `"usageMetadata":{...}`, and Claude SSE where `input_tokens` appears in
/// `message_start` (stream head) and `output_tokens` in `message_delta`
/// (stream tail). Returns `None` when nothing usable is present.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResponseTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cached_input_tokens_known: bool,
    pub cache_write_tokens: u64,
    pub cache_write_tokens_known: bool,
    pub reasoning_tokens: u64,
}

impl ResponseTokenUsage {
    pub fn total_tokens(self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[cfg(test)]
mod cache_presence_tests {
    use super::*;

    #[test]
    fn cache_presence_distinguishes_missing_zero_and_positive_wire_values() {
        for value in [None, Some(0), Some(17)] {
            for gemini in [false, true] {
                // Given a real provider usage shape with optional cache reporting.
                let mut usage = if gemini {
                    serde_json::json!({"promptTokenCount": 30, "candidatesTokenCount": 2})
                } else {
                    serde_json::json!({"prompt_tokens": 30, "completion_tokens": 2})
                };
                if let Some(value) = value {
                    if gemini {
                        usage["cachedContentTokenCount"] = value.into();
                    } else {
                        usage["prompt_tokens_details"] =
                            serde_json::json!({"cached_tokens": value});
                    }
                }
                let body = if gemini {
                    serde_json::json!({"usageMetadata": usage})
                } else {
                    serde_json::json!({"usage": usage})
                }
                .to_string();
                // When the relay capture extracts usage.
                let parsed =
                    extract_response_token_usage(body.as_bytes(), body.as_bytes()).unwrap();
                // Then the count and its presence are independent.
                assert_eq!(parsed.cached_input_tokens, value.unwrap_or(0));
                assert_eq!(parsed.cached_input_tokens_known, value.is_some());
                assert!(!parsed.cache_write_tokens_known);
            }
        }
    }
}

pub fn extract_response_token_usage(head: &[u8], tail: &[u8]) -> Option<ResponseTokenUsage> {
    if let Some(usage) = last_balanced_object(tail, b"\"usage\"")
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
    {
        let prompt = object_number(&usage, &["prompt_tokens"]);
        let completion = object_number(&usage, &["completion_tokens"]);
        if prompt.is_some() || completion.is_some() {
            let cached_input_tokens =
                nested_object_number(&usage, "input_tokens_details", "cached_tokens")
                    .or_else(|| {
                        nested_object_number(&usage, "prompt_tokens_details", "cached_tokens")
                    })
                    .or_else(|| {
                        object_number(&usage, &["cache_read_input_tokens", "cache_read_tokens"])
                    });
            let cache_write_tokens =
                nested_object_number(&usage, "prompt_tokens_details", "cache_creation_tokens")
                    .or_else(|| {
                        nested_object_number(&usage, "prompt_tokens_details", "cache_write_tokens")
                    })
                    .or_else(|| {
                        nested_object_number(
                            &usage,
                            "prompt_tokens_details",
                            "cache_creation_input_tokens",
                        )
                    })
                    .or_else(|| {
                        nested_object_number(
                            &usage,
                            "input_tokens_details",
                            "cache_creation_tokens",
                        )
                    })
                    .or_else(|| {
                        nested_object_number(&usage, "input_tokens_details", "cache_write_tokens")
                    })
                    .or_else(|| {
                        object_number(
                            &usage,
                            &[
                                "cache_creation_input_tokens",
                                "cache_write_tokens",
                                "cache_creation_tokens",
                            ],
                        )
                    });
            return Some(ResponseTokenUsage {
                input_tokens: prompt.unwrap_or(0),
                output_tokens: completion.unwrap_or(0),
                cached_input_tokens: cached_input_tokens.unwrap_or(0),
                cached_input_tokens_known: cached_input_tokens.is_some(),
                cache_write_tokens: cache_write_tokens.unwrap_or(0),
                cache_write_tokens_known: cache_write_tokens.is_some(),
                reasoning_tokens: nested_object_number(
                    &usage,
                    "output_tokens_details",
                    "reasoning_tokens",
                )
                .or_else(|| {
                    nested_object_number(&usage, "completion_tokens_details", "reasoning_tokens")
                })
                .unwrap_or(0),
            });
        }
        // OpenAI Responses API usage: `input_tokens` / `output_tokens` / `total_tokens`
        // without requiring cache details. Gated on any of input_tokens, output_tokens,
        // or total_tokens being present in the usage object.
        let input = object_number(&usage, &["input_tokens"]);
        let output = object_number(&usage, &["output_tokens"]);
        let total = object_number(&usage, &["total_tokens"]);
        if input.is_some() || output.is_some() || total.is_some() {
            let cached_in_tail =
                nested_object_number(&usage, "input_tokens_details", "cached_tokens")
                    .or_else(|| {
                        nested_object_number(&usage, "prompt_tokens_details", "cached_tokens")
                    })
                    .or_else(|| {
                        object_number(&usage, &["cache_read_input_tokens", "cache_read_tokens"])
                    });
            let cached =
                cached_in_tail.or_else(|| last_number_after(head, b"\"cache_read_input_tokens\""));

            let cache_write_tokens =
                nested_object_number(&usage, "input_tokens_details", "cache_creation_tokens")
                    .or_else(|| {
                        nested_object_number(&usage, "input_tokens_details", "cache_write_tokens")
                    })
                    .or_else(|| {
                        nested_object_number(
                            &usage,
                            "prompt_tokens_details",
                            "cache_creation_tokens",
                        )
                    })
                    .or_else(|| {
                        nested_object_number(&usage, "prompt_tokens_details", "cache_write_tokens")
                    })
                    .or_else(|| {
                        object_number(
                            &usage,
                            &[
                                "cache_creation_input_tokens",
                                "cache_write_tokens",
                                "cache_creation_tokens",
                            ],
                        )
                    })
                    .or_else(|| last_number_after(head, b"\"cache_creation_input_tokens\""));

            let reasoning_tokens =
                nested_object_number(&usage, "output_tokens_details", "reasoning_tokens")
                    .or_else(|| {
                        nested_object_number(
                            &usage,
                            "completion_tokens_details",
                            "reasoning_tokens",
                        )
                    })
                    .or_else(|| object_number(&usage, &["reasoning_tokens"]))
                    .unwrap_or(0);

            // In Claude streaming, input_tokens is in head message_start while output_tokens is in tail message_delta
            let effective_input = input.or_else(|| last_number_after(head, b"\"input_tokens\""));
            let effective_output = output;

            let (final_input, final_output) = match (effective_input, effective_output, total) {
                (Some(i), Some(o), _) => (i, o),
                (Some(i), None, Some(t)) => (i, t.saturating_sub(i)),
                (Some(i), None, None) => (i, 0),
                (None, Some(o), Some(t)) => (t.saturating_sub(o), o),
                (None, Some(o), None) => (0, o),
                (None, None, Some(t)) => (0, t),
                (None, None, None) => (0, 0),
            };

            return Some(ResponseTokenUsage {
                input_tokens: final_input,
                output_tokens: final_output,
                cached_input_tokens: cached.unwrap_or(0),
                cached_input_tokens_known: cached.is_some(),
                cache_write_tokens: cache_write_tokens.unwrap_or(0),
                cache_write_tokens_known: cache_write_tokens.is_some(),
                reasoning_tokens,
            });
        }
    }
    if let Some(usage) = last_balanced_object(tail, b"\"usageMetadata\"")
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
    {
        let prompt = object_number(&usage, &["promptTokenCount"]);
        let completion = object_number(&usage, &["candidatesTokenCount"]);
        if prompt.is_some() || completion.is_some() {
            let cached = object_number(&usage, &["cachedContentTokenCount"]);
            return Some(ResponseTokenUsage {
                input_tokens: prompt.unwrap_or(0),
                output_tokens: completion.unwrap_or(0),
                cached_input_tokens: cached.unwrap_or(0),
                cached_input_tokens_known: cached.is_some(),
                cache_write_tokens: 0,
                cache_write_tokens_known: false,
                reasoning_tokens: object_number(&usage, &["thoughtsTokenCount"]).unwrap_or(0),
            });
        }
    }
    let input = last_number_after(head, b"\"input_tokens\"")
        .or_else(|| last_number_after(tail, b"\"input_tokens\""));
    let output = last_number_after(tail, b"\"output_tokens\"");
    let total = last_number_after(tail, b"\"total_tokens\"")
        .or_else(|| last_number_after(head, b"\"total_tokens\""));
    if input.is_some() || output.is_some() || total.is_some() {
        let cached = last_number_after(head, b"\"cache_read_input_tokens\"")
            .or_else(|| last_number_after(tail, b"\"cache_read_input_tokens\""));
        let cache_write = last_number_after(head, b"\"cache_creation_input_tokens\"")
            .or_else(|| last_number_after(tail, b"\"cache_creation_input_tokens\""));
        let reasoning = last_number_after(tail, b"\"reasoning_tokens\"").unwrap_or(0);

        let (final_input, final_output) = match (input, output, total) {
            (Some(i), Some(o), _) => (i, o),
            (Some(i), None, Some(t)) => (i, t.saturating_sub(i)),
            (Some(i), None, None) => (i, 0),
            (None, Some(o), Some(t)) => (t.saturating_sub(o), o),
            (None, Some(o), None) => (0, o),
            (None, None, Some(t)) => (0, t),
            (None, None, None) => (0, 0),
        };

        return Some(ResponseTokenUsage {
            input_tokens: final_input,
            output_tokens: final_output,
            cached_input_tokens: cached.unwrap_or(0),
            cached_input_tokens_known: cached.is_some(),
            cache_write_tokens: cache_write.unwrap_or(0),
            cache_write_tokens_known: cache_write.is_some(),
            reasoning_tokens: reasoning,
        });
    }
    None
}

pub fn extract_total_tokens(head: &[u8], tail: &[u8]) -> Option<u64> {
    extract_response_token_usage(head, tail).map(ResponseTokenUsage::total_tokens)
}

fn last_balanced_object(haystack: &[u8], key: &[u8]) -> Option<String> {
    let mut start = 0;
    let mut found = None;
    while let Some(pos) = find_sub(&haystack[start..], key) {
        let after = &haystack[start + pos + key.len()..];
        let colon = after.iter().position(|b| *b != b' ').unwrap_or(0);
        let after = &after[colon..];
        if after.first() == Some(&b':') {
            let after = &after[1..];
            let brace = after.iter().position(|b| *b != b' ').unwrap_or(0);
            let after = &after[brace..];
            if after.first() == Some(&b'{') {
                if let Some(end) = balanced_end(after) {
                    found = Some(String::from_utf8_lossy(&after[..=end]).into_owned());
                }
            }
        }
        start += pos + key.len();
    }
    found
}

fn balanced_end(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn object_number(value: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| value.get(key)?.as_u64())
}

fn nested_object_number(value: &serde_json::Value, object: &str, key: &str) -> Option<u64> {
    value.get(object)?.get(key)?.as_u64()
}

fn last_number_after(haystack: &[u8], key: &[u8]) -> Option<u64> {
    let mut start = 0;
    let mut found = None;
    while let Some(pos) = find_sub(&haystack[start..], key) {
        let after = &haystack[start + pos + key.len()..];
        let digits: Vec<u8> = after
            .iter()
            .skip_while(|b| **b != b':')
            .skip(1)
            .skip_while(|b| b.is_ascii_whitespace())
            .take_while(|b| b.is_ascii_digit())
            .copied()
            .collect();
        if !digits.is_empty() {
            let text = std::str::from_utf8(&digits).unwrap_or("");
            if let Ok(value) = text.parse::<u64>() {
                found = Some(value);
            }
        }
        start += pos + key.len();
    }
    found
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Cumulative counters reported by relay deployments' `/v1/usage/self`.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct RelayUsageTotals {
    #[serde(default, alias = "request_count")]
    pub requests: u64,
    #[serde(default, alias = "total_tokens")]
    pub tokens: u64,
    #[serde(default, alias = "cached_input_tokens")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, alias = "total_cost_usd")]
    pub total_cost_usd: Option<f64>,
}

/// One point-in-time snapshot of the cumulative counters, kept so rolling
/// window deltas (3h/24h/7d) can be derived locally when the relay publishes no
/// windows of its own.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct UsageSample {
    pub unix: i64,
    pub requests: u64,
    pub tokens: u64,
    /// Relay-billed value (official-price USD); the unit the plan allowance is
    /// measured in, so window deltas must carry it, not just tokens.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct UsageWindowDelta {
    pub label: String,
    pub requests: u64,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// 7d mirrors the relay's real quota horizon (weekly allowance; the daily cap
/// is only a safety valve), which is why samples are retained beyond one day.
const WINDOW_LABELS: [(&str, i64); 3] =
    [("3h", 3 * 3600), ("24h", 24 * 3600), ("7d", 7 * 24 * 3600)];

/// Deltas over rolling windows from monotone counter samples. Counter resets
/// (relay restarts) treat the last sample as the new baseline.
pub fn window_deltas(samples: &[UsageSample], now_unix: i64) -> Vec<UsageWindowDelta> {
    let last = samples.last().copied();
    let Some(last) = last else {
        return Vec::new();
    };
    WINDOW_LABELS
        .iter()
        .map(|(label, span)| {
            let cutoff = now_unix - span;
            let idx = samples.partition_point(|sample| sample.unix <= cutoff);
            let baseline = idx
                .checked_sub(1)
                .map(|i| samples[i])
                .unwrap_or(UsageSample {
                    unix: cutoff,
                    requests: 0,
                    tokens: 0,
                    cost_usd: None,
                });
            // a collapsing counter means the relay restarted; the new counter
            // value is already the fresh usage, never a negative delta
            let delta = |baseline: u64, last: u64| {
                if last >= baseline {
                    last - baseline
                } else {
                    last
                }
            };
            let cost_delta = match (baseline.cost_usd, last.cost_usd) {
                (Some(b), Some(l)) => {
                    // f64 but monotone, so the same restart rule applies
                    Some(if l >= b { l - b } else { l })
                }
                _ => None,
            };
            UsageWindowDelta {
                label: (*label).to_string(),
                requests: delta(baseline.requests, last.requests),
                tokens: delta(baseline.tokens, last.tokens),
                cost_usd: cost_delta,
            }
        })
        .collect()
}

/// Samples retained per account. The default 120s poll cadence yields ~5760
/// samples across the 8d horizon, so this cap binds before span pruning does.
const MAX_SAMPLES: usize = 5000;
/// Samples older than this (the 7d quota horizon plus margin) are dropped.
const SPAN_SECS: i64 = 8 * 24 * 3600;
/// The append-only log is compacted only once it has grown this many times
/// larger than the retained window. Compacting on every prune would rewrite the
/// whole file on every push once the cap binds — the very O(n^2) cost this log
/// exists to avoid — while a multiple keeps total rewrite work linear.
const COMPACT_GROWTH_FACTOR: usize = 2;

/// Applies the retention horizon and the sample cap to one account's window.
fn prune_window(window: &mut Vec<UsageSample>) {
    let cutoff = window
        .last()
        .map(|last| last.unix - SPAN_SECS)
        .unwrap_or(i64::MIN);
    window.retain(|sample| sample.unix >= cutoff);
    // Drop from the FRONT: truncate() would keep the oldest MAX_SAMPLES and
    // discard the sample just pushed, freezing the window forever. The default
    // 120s cadence produces 5760 samples per span, so this cap does bind in a
    // stock install.
    if window.len() > MAX_SAMPLES {
        window.drain(..window.len() - MAX_SAMPLES);
    }
}

/// In-memory sample ring persisted next to the gateway config so the 24h
/// window survives restarts.
///
/// Samples are appended to the file as newline-delimited JSON rather than
/// re-serializing the whole map on every push. Rewriting everything made the
/// per-poll cost grow with the retained window (~5000 samples per account), so a
/// long-running gateway paid an ever-larger O(n) write under the store mutex on
/// every quota poll. Appending is O(1) per sample, and the file is rewritten
/// only when the log has grown well past the retained window.
/// Guarded contents of `UsageSampleStore`: the live-id allowlist and the sample
/// windows share one mutex, so a membership check and the append it guards can
/// never be interleaved with a prune.
#[derive(Debug, Default)]
struct UsageSampleInner {
    /// Live pool ids. `None` until `retain_accounts` activates the allowlist,
    /// so a standalone store accepts every push until membership is explicit.
    active: Option<std::collections::BTreeSet<String>>,
    entries: std::collections::BTreeMap<String, Vec<UsageSample>>,
    migration_pending: bool,
}

#[derive(Debug, Default, Clone)]
pub struct UsageSampleStore {
    path: std::path::PathBuf,
    inner: std::sync::Arc<std::sync::Mutex<UsageSampleInner>>,
    /// Lines appended since the last full rewrite, used to bound compaction.
    appended: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// Last observed quota snapshot per account, persisted so the console restores
/// account cards immediately after a gateway restart instead of showing empty
/// windows until the first successful usage poll lands.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct UsageStateDocument {
    saved_at_unix: i64,
    accounts: std::collections::BTreeMap<String, AccountUsage>,
}

pub struct UsageStateStore {
    path: std::path::PathBuf,
}

impl UsageStateStore {
    /// The quota windows themselves span 7d; restoring anything older would
    /// present long-expired observations as current state.
    const MAX_AGE_SECS: i64 = 7 * 24 * 3600;

    pub fn load(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Restores the persisted snapshots, or an empty map when the file is
    /// missing, unreadable, or older than the quota horizon.
    pub fn restore(&self) -> std::collections::BTreeMap<String, AccountUsage> {
        let raw = std::fs::read_to_string(&self.path).ok();
        let document: UsageStateDocument = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now.saturating_sub(document.saved_at_unix) > Self::MAX_AGE_SECS {
            return Default::default();
        }
        document.accounts
    }

    pub fn save(&self, accounts: &std::collections::BTreeMap<String, AccountUsage>, now_unix: i64) {
        #[derive(serde::Serialize)]
        struct Document<'a> {
            saved_at_unix: i64,
            accounts: &'a std::collections::BTreeMap<String, AccountUsage>,
        }
        let document = Document {
            saved_at_unix: now_unix,
            accounts,
        };
        let Ok(rendered) = serde_json::to_string_pretty(&document) else {
            return;
        };
        // Atomic rename: a crash mid-write must not corrupt the snapshot the
        // next restart will restore.
        let _ = mahoquot_providers::credential_file::write_credential_atomically(
            &self.path,
            rendered.as_bytes(),
        );
    }
}

impl UsageSampleStore {
    pub fn load(path: std::path::PathBuf) -> Self {
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        let entries = Self::parse_log(&raw);
        let migration_pending =
            serde_json::from_str::<std::collections::BTreeMap<String, Vec<UsageSample>>>(&raw)
                .is_ok();
        // The file may already hold orphaned lines, so start the compaction
        // counter at their count rather than at zero.
        let appended = raw.lines().filter(|line| !line.trim().is_empty()).count();
        Self {
            path,
            inner: std::sync::Arc::new(std::sync::Mutex::new(UsageSampleInner {
                active: None,
                entries,
                migration_pending,
            })),
            appended: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(appended)),
        }
    }

    /// Reads the append-only log, tolerating both the current line-delimited
    /// shape and the earlier whole-map JSON object so an existing file is not
    /// discarded on upgrade. A truncated trailing line (crash mid-append) is
    /// skipped rather than invalidating the whole history.
    fn parse_log(raw: &str) -> std::collections::BTreeMap<String, Vec<UsageSample>> {
        let mut entries: std::collections::BTreeMap<String, Vec<UsageSample>> =
            std::collections::BTreeMap::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<SampleRecord>(line) else {
                continue;
            };
            entries
                .entry(record.account_id)
                .or_default()
                .push(record.sample);
        }
        if entries.is_empty() {
            // Legacy shape: one JSON object holding the whole map.
            if let Ok(legacy) = serde_json::from_str(raw) {
                entries = legacy;
            }
        }
        // The file can hold more lines than the window keeps (compaction is
        // deliberately lazy), so the cap is applied on the way in too.
        for window in entries.values_mut() {
            prune_window(window);
        }
        entries
    }

    fn push_with<T>(
        &self,
        account_id: &str,
        sample: UsageSample,
        extract: impl FnOnce(&[UsageSample]) -> T,
        default: T,
    ) -> T {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Once membership is explicit, a sample for a departed account is
        // dropped instead of recreating its window.
        if inner
            .active
            .as_ref()
            .is_some_and(|active| !active.contains(account_id))
        {
            return default;
        }
        let window = inner.entries.entry(account_id.to_string()).or_default();
        let before = window.len();
        window.push(sample);
        prune_window(window);
        let pruned = window.len() != before + 1;
        let output = extract(window);
        if inner.migration_pending {
            match self.rewrite_log(&inner.entries) {
                Ok(()) => {
                    inner.migration_pending = false;
                    self.appended.store(0, std::sync::atomic::Ordering::Relaxed);
                }
                Err(error) => {
                    tracing::warn!(path = %self.path.display(), %error, "usage sample migration failed; retaining legacy file for retry");
                }
            }
            return output;
        }
        let record = SampleRecord {
            account_id: account_id.to_string(),
            sample,
        };
        if let Ok(line) = serde_json::to_string(&record) {
            Self::append_line(&self.path, &line);
            let appended = self
                .appended
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let retained_lines: usize = inner.entries.values().map(Vec::len).sum();
            if pruned && appended > retained_lines * COMPACT_GROWTH_FACTOR {
                match self.rewrite_log(&inner.entries) {
                    Ok(()) => self.appended.store(0, std::sync::atomic::Ordering::Relaxed),
                    Err(error) => {
                        tracing::warn!(path = %self.path.display(), %error, "usage sample compaction failed")
                    }
                }
            }
        }
        output
    }

    /// Appends a sample, prunes anything older than the 7d quota horizon plus
    /// margin, persists, and returns the retained window for delta computation.
    pub fn push(&self, account_id: &str, sample: UsageSample) -> Vec<UsageSample> {
        self.push_with(account_id, sample, <[UsageSample]>::to_vec, Vec::new())
    }

    /// Appends a sample, prunes anything older than the 7d quota horizon plus
    /// margin, persists, and computes rolling window deltas in place without
    /// cloning the retained sample ring.
    pub fn push_and_deltas(&self, account_id: &str, sample: UsageSample) -> Vec<UsageWindowDelta> {
        self.push_with(
            account_id,
            sample,
            |window| window_deltas(window, sample.unix),
            Vec::new(),
        )
    }

    /// Publishes the live-id allowlist and drops every account id not in it,
    /// rewriting the log so the orphaned lines do not survive a restart. This is
    /// the membership activation point: `push` is gated from here on. Returns
    /// the number of accounts dropped.
    pub fn retain_accounts(&self, active: &std::collections::BTreeSet<String>) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.active = Some(active.clone());
        let before = inner.entries.len();
        inner.entries.retain(|id, _| active.contains(id));
        let dropped = before - inner.entries.len();
        if dropped > 0 {
            match self.rewrite_log(&inner.entries) {
                Ok(()) => {
                    inner.migration_pending = false;
                    self.appended.store(0, std::sync::atomic::Ordering::Relaxed);
                }
                Err(error) => {
                    tracing::warn!(path = %self.path.display(), %error, "usage sample membership rewrite failed")
                }
            }
        }
        dropped
    }

    /// Account ids that currently hold a sample window (diagnostic).
    pub fn tracked_accounts(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.entries.keys().cloned().collect()
    }

    /// Rewrites the log from memory, dropping the lines pruning has orphaned.
    fn rewrite_log(
        &self,
        entries: &std::collections::BTreeMap<String, Vec<UsageSample>>,
    ) -> std::io::Result<()> {
        let mut rendered = String::new();
        for (id, samples) in entries.iter() {
            for sample in samples {
                let record = SampleRecord {
                    account_id: id.clone(),
                    sample: *sample,
                };
                let line = serde_json::to_string(&record).map_err(std::io::Error::other)?;
                rendered.push_str(&line);
                rendered.push('\n');
            }
        }
        mahoquot_providers::credential_file::write_credential_atomically(
            &self.path,
            rendered.as_bytes(),
        )
    }

    /// Appends one record. Append is atomic enough for this log because a torn
    /// trailing line is skipped on load and the next prune rewrites the file.
    fn append_line(path: &std::path::Path, line: &str) {
        use std::io::Write as _;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        else {
            return;
        };
        let _ = file.write_all(line.as_bytes());
        let _ = file.write_all(b"\n");
    }
}

/// One line of the append-only sample log.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct SampleRecord {
    account_id: String,
    sample: UsageSample,
}

/// Maps the relay usage/self payload onto the cumulative totals.
pub fn parse_relay_usage(payload: &serde_json::Value) -> Option<RelayUsageTotals> {
    Some(RelayUsageTotals {
        requests: payload.get("request_count")?.as_u64()?,
        tokens: payload.get("total_tokens")?.as_u64()?,
        cached_input_tokens: payload
            .get("cached_input_tokens")
            .and_then(serde_json::Value::as_u64),
        total_cost_usd: payload
            .get("total_cost_usd")
            .and_then(serde_json::Value::as_f64),
    })
}

/// One entry of the relay usage/self `limits[]` array.
///
/// Live nekos shape: `{limit_type: "cost_usd", limit_window: "3h",
/// used_percent: 0.8, reset_at: "2026-09-09T10:17:04.331725"}`.
/// `used_percent` is already a percent (0.8 == 0.8% used), and `reset_at`
/// is a bare naive UTC timestamp with fractional seconds and no suffix.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct RelayLimit {
    #[serde(default)]
    limit_type: Option<String>,
    #[serde(default)]
    limit_window: Option<String>,
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    reset_at: Option<String>,
}

/// Parses the bare naive UTC timestamps the relay emits (`reset_at` has no
/// `Z` suffix and carries fractional seconds). Fractional part is dropped;
/// sub-second precision never drives a quota display or rotation decision.
fn parse_naive_unix(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let base = trimmed.split_once('.').map_or(trimmed, |(head, _)| head);
    parse_rfc3339_unix(&format!("{base}Z"))
}

fn relay_limit_minutes(window: &str) -> Option<i64> {
    match window {
        "3h" => Some(180),
        "daily" => Some(1440),
        "weekly" => Some(10_080),
        _ => None,
    }
}

fn relay_limit_label(window: &str) -> &str {
    match window {
        "3h" => "3h",
        "daily" => "Daily",
        "weekly" => "Weekly",
        other => other,
    }
}

/// Builds the full account usage snapshot from a relay usage/self payload:
/// cumulative totals plus one quota bucket per `limits[]` entry. Buckets
/// land in the `groups` list the console already renders; the flat
/// primary/secondary pair follows the shared convention (primary = shortest
/// window, secondary = longest) so rotation and scheduler logic keep working.
pub fn parse_relay_account_usage(
    payload: &serde_json::Value,
    totals: RelayUsageTotals,
    samples: Vec<UsageSample>,
    now_unix: i64,
) -> AccountUsage {
    let windows = window_deltas(&samples, now_unix);
    parse_relay_account_usage_with_deltas(payload, totals, windows, now_unix)
}

pub fn parse_relay_account_usage_with_deltas(
    payload: &serde_json::Value,
    totals: RelayUsageTotals,
    windows: Vec<UsageWindowDelta>,
    now_unix: i64,
) -> AccountUsage {
    let mut buckets: Vec<QuotaBucket> = payload
        .get("limits")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value::<RelayLimit>(entry.clone()).ok())
        .filter_map(|limit| {
            let window = limit.limit_window?;
            relay_limit_minutes(&window)?;
            Some(QuotaBucket {
                bucket_id: Some(format!(
                    "{}-{}",
                    limit.limit_type.as_deref().unwrap_or("limit"),
                    window
                )),
                display_name: Some(relay_limit_label(&window).to_string()),
                window: Some(window),
                used_percent: limit.used_percent.map(|p| p.clamp(0.0, 100.0)),
                reset_at_unix: limit.reset_at.as_deref().and_then(parse_naive_unix),
            })
        })
        .collect();
    // Unknown windows sort last so a future new window never displaces the
    // known 3h/daily/weekly order the flat pair below relies on.
    buckets.sort_by_key(|b| match b.window.as_deref() {
        Some("3h") => 0,
        Some("daily") => 1,
        Some("weekly") => 2,
        _ => 3,
    });
    let window_of = |name: &str| -> QuotaWindow {
        buckets
            .iter()
            .find(|b| b.window.as_deref() == Some(name))
            .map(|b| QuotaWindow {
                used_percent: b.used_percent,
                window_minutes: b.window.as_deref().and_then(relay_limit_minutes),
                reset_after_seconds: None,
                reset_at_unix: b.reset_at_unix,
                limit_name: b.display_name.clone(),
            })
            .unwrap_or_default()
    };
    let primary = window_of("3h");
    let secondary = window_of("weekly");
    let groups = if buckets.is_empty() {
        Vec::new()
    } else {
        vec![QuotaGroup {
            display_name: Some("Relay limits".to_string()),
            models: None,
            buckets,
        }]
    };
    AccountUsage {
        plan_type: Some("relay".into()),
        primary,
        secondary,
        groups,
        totals: Some(totals),
        windows,
        observed_at_unix: Some(now_unix),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_sample_append_survives_restart() {
        for newline in [false, true] {
            let root =
                std::env::temp_dir().join(format!("usage-migration-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let path = root.join("samples.json");
            let sample = |unix, requests| UsageSample {
                unix,
                requests,
                tokens: requests * 10,
                cost_usd: None,
            };
            let old = vec![sample(1_789_000, 10), sample(1_800_060, 20)];
            let legacy = std::collections::BTreeMap::from([("account".to_string(), old)]);
            let mut raw = serde_json::to_string(&legacy).unwrap();
            if newline {
                raw.push('\n');
            }
            std::fs::write(&path, raw).unwrap();
            let store = UsageSampleStore::load(path.clone());
            assert_eq!(store.retain_accounts(&["account".to_string()].into()), 0);
            let expected = store.push("account", sample(1_800_120, 30));
            drop(store);
            let reopened = UsageSampleStore::load(path.clone());
            let inner = reopened.inner.lock().unwrap();
            let restored = &inner.entries["account"];
            assert_eq!(restored.len(), 3);
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
            assert_eq!(
                window_deltas(restored, 1_800_120),
                window_deltas(&expected, 1_800_120)
            );
            assert_eq!(window_deltas(restored, 1_800_120)[0].requests, 20);
            assert!(!inner.migration_pending);
            assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);
            drop(inner);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn legacy_sample_failed_migration_retries_without_appending() {
        let root =
            std::env::temp_dir().join(format!("usage-migration-failure-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("samples.json");
        let raw = r#"{"account":[{"unix":1800000,"requests":1,"tokens":10}]}"#;
        std::fs::write(&path, raw).unwrap();
        let store = UsageSampleStore::load(path.clone());
        let backup = root.join("legacy.json");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        let sample = |requests| UsageSample {
            unix: 1_800_060,
            requests,
            tokens: requests * 10,
            cost_usd: None,
        };
        assert_eq!(store.push("account", sample(2)).len(), 2);
        assert!(store.inner.lock().unwrap().migration_pending);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), raw);
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        store.push("account", sample(3));
        let reopened = UsageSampleStore::load(path);
        assert_eq!(reopened.inner.lock().unwrap().entries["account"].len(), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn primary_is_always_the_short_window_across_providers() {
        let now = 1_800_000_000;

        // Antigravity quota summary: 5h session bucket plus a weekly one.
        let body = serde_json::json!({
            "groups": [{
                "displayName": "glm-5.3",
                "buckets": [
                    {"bucketId": "week", "window": "weekly", "remainingFraction": 0.5,
                     "resetTime": "2026-09-07T00:00:00Z"},
                    {"bucketId": "session", "window": "5h", "remainingFraction": 0.9,
                     "resetTime": "2026-09-01T05:00:00Z"}
                ]
            }]
        });
        let antigravity = parse_antigravity_quota_summary(&body, now);
        assert_eq!(antigravity.primary.window_minutes, Some(300));
        assert_eq!(antigravity.primary.limit_name.as_deref(), Some("session"));
        assert_eq!(antigravity.secondary.window_minutes, Some(10_080));

        // Codex headers: the plain family labels the windows positionally;
        // classification must still put the short window in primary.
        let headers: HashMap<String, String> = [
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-secondary-used-percent", "40"),
            ("x-codex-secondary-window-minutes", "300"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let codex = parse_codex_headers(&headers, now);
        assert_eq!(codex.primary.window_minutes, Some(300));
        assert_eq!(codex.secondary.window_minutes, Some(10_080));

        // Claude unified headers: 5h session + 7d weekly.
        let claude_headers: HashMap<String, String> = [
            ("anthropic-ratelimit-unified-5h-utilization", "0.4"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let claude = parse_claude_headers(&claude_headers, now);
        assert_eq!(claude.primary.window_minutes, Some(300));
        assert_eq!(claude.secondary.window_minutes, Some(10_080));
    }

    #[test]
    fn extract_reads_openai_usage_from_tail_json() {
        let body = br#"{"id":"x","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        assert_eq!(extract_total_tokens(body, body), Some(15));
    }

    #[test]
    fn clinepass_usage_limits_normalize_to_three_windows() {
        let now = 1_800_000_000;
        let body = serde_json::json!({
            "success": true,
            "data": { "limits": [
                {"type": "five_hour", "percentUsed": 40.0, "resetsAt": "2026-09-01T05:00:00Z"},
                {"type": "weekly", "percentUsed": 12.5, "resetsAt": "2026-09-07T00:00:00Z"},
                {"type": "monthly", "percentUsed": 3.0, "resetsAt": null}
            ]}
        });
        let usage = parse_clinepass_usage_summary(&body, now).expect("clinepass usage");
        assert_eq!(usage.plan_type.as_deref(), Some("ClinePass"));
        assert_eq!(usage.groups.len(), 1);
        assert_eq!(usage.groups[0].buckets.len(), 3);
        assert_eq!(
            usage.groups[0].buckets[0].display_name.as_deref(),
            Some("5-hour")
        );
        assert_eq!(usage.groups[0].buckets[0].used_percent, Some(40.0));
        assert_eq!(usage.primary.window_minutes, Some(300));
        assert_eq!(usage.primary.used_percent, Some(40.0));
        assert_eq!(usage.secondary.window_minutes, Some(10_080));
        assert_eq!(usage.secondary.used_percent, Some(12.5));
        assert_eq!(usage.observed_at_unix, Some(now));
    }

    #[test]
    fn clinepass_rejects_failed_or_malformed_payloads() {
        let now = 1_800_000_000;
        assert!(parse_clinepass_usage_summary(
            &serde_json::json!({"success": false, "data": {"limits": []}}),
            now
        )
        .is_none());
        assert!(parse_clinepass_usage_summary(
            &serde_json::json!({"success": true, "data": {"limits": []}}),
            now
        )
        .is_none());
        assert!(parse_clinepass_usage_summary(
            &serde_json::json!({"success": true, "data": {"limits": [{"type": "five_hour"}]}}),
            now
        )
        .is_none());
        let unknown_only = serde_json::json!({"success": true, "data": {"limits": [{"type": "yearly", "percentUsed": 1.0}]}});
        assert!(parse_clinepass_usage_summary(&unknown_only, now).is_none());
    }

    #[test]
    fn inferx_balance_reports_spendable_credits() {
        let now = 1_800_000_000;
        let body = serde_json::json!({
            "microcreditsPerCredit": 1_000_000,
            "unit": "microcredits",
            "wallet": {"available": 14_995_198, "balance": 15_000_000, "held": 4_802}
        });
        let usage = parse_inferx_balance(&body, now).expect("inferx balance");
        assert_eq!(usage.credits_balance, Some(14.995198));
        assert_eq!(usage.has_credits, Some(true));
        assert_eq!(usage.observed_at_unix, Some(now));
        // The endpoint reports no windows; a fabricated percent would be a lie.
        assert!(usage.primary.used_percent.is_none());
        assert!(usage.secondary.used_percent.is_none());
        assert!(usage.groups.is_empty());
    }

    #[test]
    fn inferx_balance_rejects_malformed_payloads() {
        let now = 1_800_000_000;
        assert!(parse_inferx_balance(&serde_json::json!({}), now).is_none());
        // A zero divisor would turn the ratio into NaN/inf, never a balance.
        assert!(parse_inferx_balance(
            &serde_json::json!({"microcreditsPerCredit": 0, "wallet": {"available": 5}}),
            now
        )
        .is_none());
        assert!(
            parse_inferx_balance(
                &serde_json::json!({"microcreditsPerCredit": 1_000_000}),
                now
            )
            .is_none(),
            "a payload without a wallet is not a balance"
        );
    }

    #[test]
    fn inferx_balance_reports_an_empty_wallet_as_zero_not_unknown() {
        let now = 1_800_000_000;
        let usage = parse_inferx_balance(
            &serde_json::json!({"microcreditsPerCredit": 1_000_000, "wallet": {"available": 0}}),
            now,
        )
        .expect("a drained wallet is still a reported balance");
        assert_eq!(usage.credits_balance, Some(0.0));
        assert_eq!(usage.has_credits, Some(false));
    }

    #[test]
    fn analytics_cost_page_sums_cents_and_follows_the_cursor() {
        let body = serde_json::json!({
            "data": [
                {"cost": {"currency": "USD", "amount": "13504.556000", "requests": 1433}},
                {"cost": {"currency": "USD", "amount": "95.444"}}
            ],
            "has_more": true,
            "next_page": "page_2"
        });
        let (cents, next) = parse_analytics_cost_page(&body).expect("cost page");
        assert!((cents - 13_600.0).abs() < 1e-9);
        assert_eq!(next.as_deref(), Some("page_2"));

        // A range with no spend has no rows; that is zero, not unknown.
        let empty = serde_json::json!({"data": [], "has_more": false, "next_page": null});
        assert_eq!(parse_analytics_cost_page(&empty), Some((0.0, None)));
    }

    #[test]
    fn analytics_cost_page_rejects_what_it_cannot_total() {
        assert!(parse_analytics_cost_page(&serde_json::json!({"type": "error"})).is_none());
        assert!(parse_analytics_cost_page(&serde_json::json!({
            "data": [{"cost": {"currency": "EUR", "amount": "1"}}]
        }))
        .is_none());
        assert!(
            parse_analytics_cost_page(&serde_json::json!({"data": [], "has_more": true})).is_none(),
            "more pages without a cursor would undercount the spend"
        );
    }

    #[test]
    fn extract_sums_openai_tokens_without_total() {
        let body = br#"data: {"usage":{"prompt_tokens":7,"completion_tokens":3}}

"#;
        assert_eq!(extract_total_tokens(body, body), Some(10));
    }

    #[test]
    fn extract_preserves_cached_and_reasoning_token_breakdowns() {
        let body = br#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"input_tokens_details":{"cached_tokens":4},"output_tokens_details":{"reasoning_tokens":2}}}"#;
        let usage = extract_response_token_usage(body, body).expect("usage breakdown");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_input_tokens, 4);
        assert_eq!(usage.reasoning_tokens, 2);
    }

    #[test]
    fn extract_reads_responses_api_cached_tokens_from_buffered_json() {
        let body = br#"{"id":"resp_1","usage":{"input_tokens":146418,"input_tokens_details":{"cached_tokens":143744},"output_tokens":512,"output_tokens_details":{"reasoning_tokens":96},"total_tokens":146930}}"#;
        let usage = extract_response_token_usage(body, body).expect("responses usage");
        assert_eq!(usage.input_tokens, 146418);
        assert_eq!(usage.output_tokens, 512);
        assert_eq!(usage.cached_input_tokens, 143744);
        assert_eq!(usage.reasoning_tokens, 96);
    }

    #[test]
    fn extract_reads_responses_api_usage_from_sse_completed_frame() {
        let head =
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n";
        let tail = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":700,\"input_tokens_details\":{\"cached_tokens\":640},\"output_tokens\":60,\"output_tokens_details\":{\"reasoning_tokens\":16},\"total_tokens\":760}}}\n\n";
        let usage = extract_response_token_usage(head, tail).expect("responses stream usage");
        assert_eq!(usage.input_tokens, 700);
        assert_eq!(usage.output_tokens, 60);
        assert_eq!(usage.cached_input_tokens, 640);
        assert_eq!(usage.reasoning_tokens, 16);
    }

    #[test]
    fn extract_keeps_claude_cache_reads_when_delta_usage_has_no_details_object() {
        let head = b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":21,\"cache_read_input_tokens\":19}}}\n\n";
        let tail =
            b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":9,\"input_tokens\":21}}\n\n";
        let usage = extract_response_token_usage(head, tail).expect("claude usage");
        assert_eq!(usage.input_tokens, 21);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cached_input_tokens, 19);
        assert_eq!(usage.cache_write_tokens, 0);
    }

    #[test]
    fn extract_reads_claude_cache_creation_input_tokens_as_cache_write_tokens() {
        let head = b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":50}}}\n\n";
        let tail = b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":10}}\n\n";
        let usage = extract_response_token_usage(head, tail).expect("claude usage");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(usage.cached_input_tokens, 20);
        assert_eq!(usage.cache_write_tokens, 50);
    }

    #[test]
    fn extract_reads_responses_api_usage_without_cache_details_across_head_tail_rollover() {
        let created = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n";
        let completed = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":700,\"output_tokens\":60,\"total_tokens\":760,\"output_tokens_details\":{\"reasoning_tokens\":16}}}}\n\n";
        let mut capture = HeadTailCapture::new();
        capture.push(created);
        for _ in 0..20 {
            capture.push(&vec![b'x'; 4096]);
        }
        capture.push(completed);
        let (head, tail) = capture.parts();
        let actual = extract_response_token_usage(head, tail).expect("terminal usage exists");
        assert_eq!(actual.input_tokens, 700);
        assert_eq!(actual.output_tokens, 60);
        assert_eq!(actual.reasoning_tokens, 16);
        assert!(!actual.cached_input_tokens_known);
        assert_eq!(actual.cached_input_tokens, 0);
        assert_eq!(actual.total_tokens(), 760);
    }

    #[test]
    fn extract_reads_total_only_usage() {
        let total_only = br#"{"usage":{"total_tokens":760}}"#;
        let actual =
            extract_response_token_usage(total_only, total_only).expect("total-only usage exists");
        assert_eq!(actual.total_tokens(), 760);
    }

    #[test]
    fn extract_reads_buffered_responses_usage_preserving_reasoning() {
        let buffered = br#"{"usage":{"input_tokens":700,"output_tokens":60,"total_tokens":760,"output_tokens_details":{"reasoning_tokens":16}}}"#;
        let actual =
            extract_response_token_usage(buffered, buffered).expect("buffered usage exists");
        assert_eq!(actual.input_tokens, 700);
        assert_eq!(actual.output_tokens, 60);
        assert_eq!(actual.reasoning_tokens, 16);
        assert!(!actual.cached_input_tokens_known);
    }

    #[test]
    fn extract_prefers_the_last_usage_frame_in_sse_tail() {
        let mut body =
            b"data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":50}}\n\n".to_vec();
        body.extend_from_slice(
            b"data: {\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":50}}\n\n",
        );
        assert_eq!(extract_total_tokens(&body, &body), Some(250));
    }

    #[test]
    fn extract_reads_gemini_usage_metadata() {
        let body = br#"{"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":8,"totalTokenCount":20}}"#;
        assert_eq!(extract_total_tokens(body, body), Some(20));
    }

    #[test]
    fn extract_combines_claude_message_start_and_delta() {
        let head =
            b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":21}}}\n\n";
        let tail = b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":9}}\n\n";
        assert_eq!(extract_total_tokens(head, tail), Some(30));
    }

    #[test]
    fn extract_returns_none_without_usage() {
        let body = br#"data: {"choices":[{"delta":{"content":"hi"}}]}"#;
        assert_eq!(extract_total_tokens(body, body), None);
    }

    #[test]
    fn capture_keeps_head_and_tail_within_capacity() {
        let mut capture = HeadTailCapture::new();
        let chunk = vec![b'x'; 4096];
        for _ in 0..5 {
            capture.push(&chunk);
        }
        let (head, tail) = capture.parts();
        assert_eq!(head.len(), 8192);
        assert_eq!(head[0], b'x');
        assert_eq!(tail.len(), 8192);
        assert_eq!(tail[tail.len() - 1], b'x');
    }

    #[test]
    fn capture_bounds_allocation_and_preserves_windows_for_mixed_chunks() {
        // Given chunks both smaller and larger than the capture window.
        let chunks = [vec![b'a'; 17], vec![b'b'; 100_000], vec![b'c'; 23]];
        let expected: Vec<u8> = chunks.iter().flatten().copied().collect();
        let mut capture = HeadTailCapture::new();
        // When each chunk is captured.
        for chunk in &chunks {
            capture.push(chunk);
        }
        // Then the windows match the original bytes without retaining the large chunk.
        let (head, tail) = capture.parts();
        assert_eq!(head, &expected[..CAPTURE_WINDOW]);
        assert_eq!(tail, &expected[expected.len() - CAPTURE_WINDOW..]);
        assert!(capture.tail.capacity() <= CAPTURE_WINDOW);
    }

    #[test]
    fn capture_windows_preserve_usage_across_large_streams() {
        let mut capture = HeadTailCapture::new();
        capture.push(
            b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":4}}}\n\n",
        );
        capture.push(&vec![b'.'; 20_000]);
        let tail_frame = b"data: {\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":3}}\n\n";
        capture.push(tail_frame);
        let (head, tail) = capture.parts();
        assert_eq!(extract_total_tokens(head, tail), Some(33));
    }

    // Captured verbatim from a live GET /backend-api/wham/usage response.
    const LIVE_WHAM: &str = r#"{
      "plan_type": "plus",
      "rate_limit": {
        "primary_window": {"used_percent": 15, "limit_window_seconds": 18000,
          "reset_after_seconds": 15215, "reset_at": 1787907992},
        "secondary_window": {"used_percent": 27, "limit_window_seconds": 604800,
          "reset_after_seconds": 565632, "reset_at": 1788458408}
      },
      "credits": {"has_credits": false, "unlimited": false, "balance": "0"},
      "rate_limit_reset_credits": {"available_count": 0, "applicable_available_count": 0}
    }"#;

    #[test]
    fn maps_live_wham_usage_windows() {
        let u: WhamUsage = serde_json::from_str(LIVE_WHAM).expect("parse");
        let a = u.into_account_usage(1_787_900_000);
        assert_eq!(a.plan_type.as_deref(), Some("plus"));
        assert_eq!(a.primary.used_percent, Some(15.0));
        assert_eq!(a.primary.window_minutes, Some(300));
        assert_eq!(a.secondary.used_percent, Some(27.0));
        assert_eq!(a.secondary.window_minutes, Some(10080));
        assert!(a.is_known());
    }

    #[test]
    fn parses_string_credit_balance_and_reset_credits() {
        let u: WhamUsage = serde_json::from_str(LIVE_WHAM).expect("parse");
        let a = u.into_account_usage(1);
        assert_eq!(a.credits_balance, Some(0.0));
        assert_eq!(a.credits_unlimited, Some(false));
        assert_eq!(a.reset_credits_available, Some(0));
    }

    // Shape taken from GET /backend-api/wham/rate-limit-reset-credits: a
    // history list, so spent and lapsed entries arrive alongside live ones.
    const LIVE_RESET_CREDITS: &str = r#"{
      "available_count": 2,
      "credits": [
        {"granted_at": "2026-06-17T17:38:38Z", "expires_at": "2026-07-17T17:38:38Z",
         "status": "available"},
        {"granted_at": "2026-06-01T09:00:00+00:00", "expires_at": "2026-07-01T09:00:00+00:00",
         "status": "redeemed"},
        {"granted_at": "2026-06-10T00:00:00Z", "expires_at": "2026-07-10T00:00:00Z",
         "status": "available"}
      ]
    }"#;

    #[test]
    fn reset_credits_drop_spent_entries_and_sort_by_expiry() {
        let list: WhamResetCreditList = serde_json::from_str(LIVE_RESET_CREDITS).expect("parse");
        // 2026-06-20T00:00:00Z: every listed credit is still in its window.
        let credits = list.into_available(1_781_913_600);
        assert_eq!(credits.len(), 2);
        assert_eq!(
            credits[0].expires_at_unix,
            parse_rfc3339_unix("2026-07-10T00:00:00Z")
        );
        assert_eq!(
            credits[1].expires_at_unix,
            parse_rfc3339_unix("2026-07-17T17:38:38Z")
        );
        assert_eq!(
            credits[0].granted_at_unix,
            parse_rfc3339_unix("2026-06-10T00:00:00Z")
        );
    }

    #[test]
    fn reset_credits_drop_lapsed_entries_but_keep_unknown_expiry() {
        let list: WhamResetCreditList = serde_json::from_str(
            r#"{"credits":[{"expires_at":"2026-07-10T00:00:00Z"},{"status":"available"}]}"#,
        )
        .expect("parse");
        // 2026-08-01T00:00:00Z: the dated credit has lapsed, the undated one
        // is unknown rather than expired and must survive.
        let credits = list.into_available(1_785_542_400);
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0].expires_at_unix, None);
    }

    #[test]
    fn account_usage_without_credit_detail_stays_empty() {
        let a = serde_json::from_str::<WhamUsage>(LIVE_WHAM)
            .expect("parse")
            .into_account_usage(1);
        assert!(a.reset_credits.is_empty());
    }

    #[test]
    fn orders_windows_by_length_regardless_of_field_order() {
        // Weekly arriving in `primary_window` must still land in `secondary`.
        let swapped = r#"{"rate_limit":{
          "primary_window":{"used_percent":9,"limit_window_seconds":604800},
          "secondary_window":{"used_percent":4,"limit_window_seconds":18000}}}"#;
        let a: AccountUsage = serde_json::from_str::<WhamUsage>(swapped)
            .expect("parse")
            .into_account_usage(1);
        assert_eq!(a.primary.window_minutes, Some(300));
        assert_eq!(a.primary.used_percent, Some(4.0));
        assert_eq!(a.secondary.used_percent, Some(9.0));
    }

    #[test]
    fn missing_rate_limit_yields_empty_windows() {
        let a = serde_json::from_str::<WhamUsage>(r#"{"plan_type":"pro"}"#)
            .expect("parse")
            .into_account_usage(7);
        assert!(a.primary.is_empty());
        assert!(a.secondary.is_empty());
        assert_eq!(a.plan_type.as_deref(), Some("pro"));
    }

    fn live_headers() -> HashMap<String, String> {
        // Captured verbatim from chatgpt.com/backend-api/codex/responses.
        [
            ("x-codex-active-limit", "premium"),
            ("x-codex-plan-type", "prolite"),
            ("x-codex-primary-used-percent", "16"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-secondary-window-minutes", "0"),
            ("x-codex-primary-reset-after-seconds", "585335"),
            ("x-codex-secondary-reset-after-seconds", "0"),
            ("x-codex-primary-reset-at", "1788477152"),
            ("x-codex-secondary-reset-at", ""),
            ("x-codex-credits-has-credits", "false"),
            ("x-codex-credits-balance", "0"),
            ("x-codex-credits-unlimited", "false"),
            ("x-codex-bengalfox-primary-used-percent", "0"),
            ("x-codex-bengalfox-secondary-used-percent", "0"),
            ("x-codex-bengalfox-primary-window-minutes", "300"),
            ("x-codex-bengalfox-secondary-window-minutes", "10080"),
            ("x-codex-bengalfox-primary-reset-after-seconds", "18000"),
            ("x-codex-bengalfox-secondary-reset-after-seconds", "604800"),
            ("x-codex-bengalfox-primary-reset-at", "1787909818"),
            ("x-codex-bengalfox-secondary-reset-at", "1788496618"),
            ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn parses_plan_and_credits_from_live_headers() {
        let u = parse_codex_headers(&live_headers(), 1_787_900_000);
        assert_eq!(u.plan_type.as_deref(), Some("prolite"));
        assert_eq!(u.active_limit.as_deref(), Some("premium"));
        assert_eq!(u.credits_balance, Some(0.0));
        assert_eq!(u.credits_unlimited, Some(false));
        assert_eq!(u.has_credits, Some(false));
        assert!(u.is_known());
    }

    #[test]
    fn session_window_carries_its_own_reset_time() {
        let u = parse_codex_headers(&live_headers(), 1_787_900_000);
        let spark = u
            .groups
            .iter()
            .find(|g| g.models.as_deref() == Some("bengalfox"))
            .unwrap();
        assert_eq!(spark.buckets[0].used_percent, Some(0.0));
        assert_eq!(spark.buckets[0].reset_at_unix, Some(1_787_909_818));
    }

    #[test]
    fn keeps_named_model_windows_separate_from_account_windows() {
        // Spark's 5h quota is not the default account's session quota.
        // Keep the default weekly limit and both Spark windows independently.
        let u = parse_codex_headers(&live_headers(), 1_787_900_000);
        assert_eq!(u.primary.window_minutes, Some(10080));
        assert_eq!(u.primary.used_percent, Some(16.0));
        assert!(u.secondary.is_empty());
        let spark = u
            .groups
            .iter()
            .find(|g| g.models.as_deref() == Some("bengalfox"))
            .unwrap();
        assert_eq!(spark.buckets.len(), 2);
        assert_eq!(spark.buckets[0].window.as_deref(), Some("300m"));
        assert_eq!(spark.buckets[1].window.as_deref(), Some("10080m"));
    }

    #[test]
    fn empty_headers_are_unknown_not_zero() {
        let u = parse_codex_headers(&HashMap::new(), 1_787_900_000);
        assert!(!u.is_known());
        assert_eq!(u.primary.used_percent, None);
        assert_eq!(u.plan_type, None);
    }

    #[test]
    fn reset_prefers_absolute_timestamp_over_stale_relative() {
        let w = QuotaWindow {
            reset_at_unix: Some(1_000_100),
            reset_after_seconds: Some(999_999),
            ..Default::default()
        };
        assert_eq!(
            seconds_until_reset(&w, Some(1_000_000), 1_000_000),
            Some(100)
        );
    }

    #[test]
    fn reset_ages_relative_value_when_no_timestamp() {
        let w = QuotaWindow {
            reset_after_seconds: Some(300),
            ..Default::default()
        };
        // Observed 120s ago, so 180s remain.
        assert_eq!(
            seconds_until_reset(&w, Some(1_000_000), 1_000_120),
            Some(180)
        );
        assert_eq!(seconds_until_reset(&w, Some(1_000_000), 1_099_999), Some(0));
    }

    #[test]
    fn reset_is_unknown_without_any_signal() {
        assert_eq!(
            seconds_until_reset(&QuotaWindow::default(), Some(5), 10),
            None
        );
    }

    /// Verbatim shape of a live cloudcode-pa `retrieveUserQuotaSummary` 200.
    fn antigravity_fixture() -> serde_json::Value {
        serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "description": "Models within this group: Gemini Flash, Gemini Pro",
                    "buckets": [
                        {
                            "bucketId": "gemini-weekly",
                            "displayName": "Weekly Limit Remaining",
                            "window": "weekly",
                            "resetTime": "2026-09-04T01:27:21Z",
                            "remainingFraction": 0.99998575
                        },
                        {
                            "bucketId": "gemini-5h",
                            "displayName": "Five Hour Limit Remaining",
                            "window": "5h",
                            "resetTime": "2026-08-28T11:27:21Z",
                            "remainingFraction": 0.5
                        }
                    ]
                },
                {
                    "displayName": "Claude and GPT models",
                    "description": "Models within this group: Claude Opus, Claude Sonnet, GPT-OSS",
                    "buckets": [
                        {"bucketId": "3p-weekly", "window": "weekly", "resetTime": "2026-09-04T10:01:23Z", "remainingFraction": 0.25},
                        {"bucketId": "3p-5h", "window": "5h", "resetTime": "2026-08-28T15:01:23Z", "remainingFraction": 1}
                    ]
                }
            ]
        })
    }

    #[test]
    fn antigravity_summary_maps_remaining_fraction_to_used_percent() {
        let u = parse_antigravity_quota_summary(&antigravity_fixture(), 1_700_000_000);
        assert_eq!(u.groups.len(), 2);
        let gemini = &u.groups[0];
        assert_eq!(gemini.display_name.as_deref(), Some("Gemini Models"));
        // remainingFraction 0.5 -> 50% consumed, not 50% remaining.
        let five_h = gemini
            .buckets
            .iter()
            .find(|b| b.window.as_deref() == Some("5h"))
            .unwrap();
        assert!((five_h.used_percent.unwrap() - 50.0).abs() < 1e-6);
        // 0.99998575 remaining is ~0% consumed.
        let weekly = gemini
            .buckets
            .iter()
            .find(|b| b.window.as_deref() == Some("weekly"))
            .unwrap();
        assert!(weekly.used_percent.unwrap() < 0.01);
    }

    #[test]
    fn antigravity_summary_parses_reset_time() {
        let u = parse_antigravity_quota_summary(&antigravity_fixture(), 1_700_000_000);
        let b = &u.groups[0].buckets[0];
        // 2026-09-04T01:27:21Z
        assert_eq!(b.reset_at_unix, Some(1_788_485_241));
    }

    #[test]
    fn antigravity_flat_windows_take_worst_bucket() {
        let u = parse_antigravity_quota_summary(&antigravity_fixture(), 1_700_000_000);
        // primary is the 5h session window: gemini 50% vs 3p 0% -> worst is 50%
        assert!((u.primary.used_percent.unwrap() - 50.0).abs() < 1e-6);
        assert_eq!(u.primary.window_minutes, Some(300));
        // secondary is the weekly window: gemini ~0% vs 3p 75% -> worst is 75%
        assert!((u.secondary.used_percent.unwrap() - 75.0).abs() < 1e-6);
        assert_eq!(u.secondary.window_minutes, Some(10_080));
    }

    #[test]
    fn rfc3339_parser_rejects_non_utc_and_malformed() {
        assert_eq!(parse_rfc3339_unix("2026-09-04T01:27:21+09:00"), None);
        assert_eq!(parse_rfc3339_unix("2026-13-04T01:27:21Z"), None);
        assert_eq!(parse_rfc3339_unix("garbage"), None);
        // Leap day must round-trip.
        assert_eq!(
            parse_rfc3339_unix("2024-02-29T00:00:00Z"),
            Some(1_709_164_800)
        );
    }

    #[test]
    fn antigravity_summary_tolerates_empty_payload() {
        let u = parse_antigravity_quota_summary(&serde_json::json!({}), 42);
        assert!(u.groups.is_empty());
        assert_eq!(u.primary.used_percent, None);
        assert_eq!(u.observed_at_unix, Some(42));
    }

    #[test]
    fn claude_subscription_headers_become_session_and_weekly_windows() {
        let headers: HashMap<String, String> = [
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.03"),
            ("anthropic-ratelimit-unified-5h-reset", "1765944000"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.12"),
            ("anthropic-ratelimit-unified-7d-reset", "1766030400"),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "five_hour",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let usage = parse_claude_headers(&headers, 99);

        assert_eq!(usage.primary.used_percent, Some(3.0));
        assert_eq!(usage.primary.window_minutes, Some(300));
        assert_eq!(usage.primary.reset_at_unix, Some(1765944000));
        assert_eq!(usage.primary.limit_name.as_deref(), Some("Session"));
        assert_eq!(usage.secondary.used_percent, Some(12.0));
        assert_eq!(usage.secondary.window_minutes, Some(10_080));
        assert_eq!(usage.secondary.limit_name.as_deref(), Some("Weekly"));
        assert_eq!(usage.active_limit.as_deref(), Some("five_hour"));
        assert_eq!(usage.observed_at_unix, Some(99));
    }

    #[test]
    fn claude_api_key_headers_report_no_subscription_window() {
        let headers: HashMap<String, String> = [
            ("anthropic-ratelimit-tokens-limit", "20000"),
            ("anthropic-ratelimit-tokens-remaining", "19000"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let usage = parse_claude_headers(&headers, 99);

        assert_eq!(usage.observed_at_unix, None);
        assert!(usage.primary.is_empty());
        assert!(usage.secondary.is_empty());
    }

    #[test]
    fn window_deltas_cover_hourly_daily_and_weekly_spans_with_cost() {
        // given samples spread across days: value deltas ride the same ring
        let now = 1_800_000;
        let samples = vec![
            UsageSample {
                unix: now - 30 * 3600,
                requests: 100,
                tokens: 1_000,
                cost_usd: Some(10.0),
            },
            UsageSample {
                unix: now - 5 * 3600,
                requests: 300,
                tokens: 3_000,
                cost_usd: Some(30.0),
            },
            UsageSample {
                unix: now - 2 * 3600,
                requests: 500,
                tokens: 5_000,
                cost_usd: Some(50.0),
            },
            UsageSample {
                unix: now - 60,
                requests: 650,
                tokens: 6_000,
                cost_usd: Some(60.0),
            },
        ];
        // when the rolling deltas are computed
        let deltas = window_deltas(&samples, now);
        // then 3h counts everything after the 2h-old sample, 24h spans all,
        // and 7d exists because the weekly allowance is the real quota unit
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas[0].label, "3h");
        assert_eq!(deltas[0].requests, 350);
        assert_eq!(deltas[0].tokens, 3_000);
        assert_eq!(deltas[0].cost_usd, Some(30.0));
        assert_eq!(deltas[1].label, "24h");
        assert_eq!(deltas[1].requests, 550);
        assert_eq!(deltas[1].tokens, 5_000);
        assert_eq!(deltas[1].cost_usd, Some(50.0));
        // 7d reaches past sample history: counters start from the zero
        // sentinel and the value delta stays unset until real history exists
        assert_eq!(deltas[2].label, "7d");
        assert_eq!(deltas[2].requests, 650);
        assert_eq!(deltas[2].tokens, 6_000);
        assert_eq!(deltas[2].cost_usd, None);
    }

    #[test]
    fn cost_deltas_stay_none_when_the_relay_reports_no_value() {
        // given samples captured before the relay exposed total_cost_usd
        let now = 1_800_000;
        let samples = vec![
            UsageSample {
                unix: now - 5 * 3600,
                requests: 100,
                tokens: 1_000,
                cost_usd: None,
            },
            UsageSample {
                unix: now - 60,
                requests: 150,
                tokens: 2_000,
                cost_usd: Some(5.0),
            },
        ];
        // when deltas are computed
        let deltas = window_deltas(&samples, now);
        // then a half-observed baseline yields no value delta rather than a guess
        assert_eq!(deltas[0].cost_usd, None);
    }

    #[test]
    fn counter_resets_do_not_underflow_and_restart_the_baseline() {
        // given counters that collapsed (relay restarted)
        let now = 1_800_000;
        let samples = vec![
            UsageSample {
                unix: now - 5 * 3600,
                requests: 7_000,
                tokens: 900_000,
                cost_usd: None,
            },
            UsageSample {
                unix: now - 60,
                requests: 5,
                tokens: 800,
                cost_usd: None,
            },
        ];
        // when deltas are computed
        let deltas = window_deltas(&samples, now);
        // then the new baseline is treated as fresh usage, never negative
        assert_eq!(deltas[0].requests, 5);
        assert_eq!(deltas[0].tokens, 800);
    }

    #[test]
    fn the_relay_usage_payload_maps_to_cumulative_totals() {
        // given the payload captured from claude.nekos.me /v1/usage/self
        let payload: serde_json::Value = serde_json::from_str(
            r#"{"request_count":7005,"total_tokens":1184368836,"cached_input_tokens":1177706909,"total_cost_usd":3990.364061}"#,
        )
        .unwrap();
        // when it is parsed
        let totals = parse_relay_usage(&payload).expect("totals");
        // then every cumulative counter survives
        assert_eq!(totals.requests, 7005);
        assert_eq!(totals.tokens, 1_184_368_836);
        assert_eq!(totals.cached_input_tokens, Some(1_177_706_909));
        assert_eq!(totals.total_cost_usd, Some(3990.364061));
    }

    #[test]
    fn the_relay_limits_array_becomes_quota_windows() {
        // given the live payload shape from claude.nekos.me /v1/usage/self:
        // counters plus a cost_usd limits[] array with bare naive reset_at
        let payload: serde_json::Value = serde_json::from_str(
            r#"{"request_count":17341,"total_tokens":2903400679,
                "cached_input_tokens":2888484909,"total_cost_usd":7747.432589,
                "limits":[
                 {"limit_type":"cost_usd","limit_window":"3h",
                  "max_value":831250000,"current_value":6654738,
                  "remaining_value":824595262,"used_percent":0.8,
                  "model_filter":null,"reset_at":"2026-09-09T10:17:04.331725"},
                 {"limit_type":"cost_usd","limit_window":"daily",
                  "max_value":1330000000,"current_value":458263175,
                  "remaining_value":871736825,"used_percent":34.46,
                  "model_filter":null,"reset_at":"2026-09-09T10:17:04.331725"},
                 {"limit_type":"cost_usd","limit_window":"weekly",
                  "max_value":3990000000,"current_value":3758043805,
                  "remaining_value":231956195,"used_percent":94.19,
                  "model_filter":null,"reset_at":"2026-09-10T10:17:04.331725"}]}"#,
        )
        .unwrap();
        let totals = parse_relay_usage(&payload).expect("totals");
        // when the full snapshot is built
        let usage = parse_relay_account_usage(&payload, totals, Vec::new(), 1_787_900_000);
        // then the counters survive and each limit becomes a rendered bucket
        assert_eq!(usage.totals, Some(totals));
        assert_eq!(usage.groups.len(), 1);
        assert_eq!(usage.groups[0].buckets.len(), 3);
        let weekly = usage.groups[0]
            .buckets
            .iter()
            .find(|b| b.window.as_deref() == Some("weekly"))
            .expect("weekly bucket");
        assert!((weekly.used_percent.unwrap() - 94.19).abs() < 1e-6);
        assert_eq!(weekly.reset_at_unix, Some(1_789_035_424)); // 2026-09-10T10:17:04Z naive UTC
                                                               // and the flat pair follows the shared short/long convention so the
                                                               // scheduler and rotation logic read truthful windows
        assert_eq!(usage.primary.window_minutes, Some(180));
        assert!((usage.primary.used_percent.unwrap() - 0.8).abs() < 1e-6);
        assert_eq!(usage.secondary.window_minutes, Some(10_080));
        assert!((usage.secondary.used_percent.unwrap() - 94.19).abs() < 1e-6);
        assert!(usage.is_known());
    }

    #[test]
    fn relay_limits_tolerate_missing_or_unknown_windows() {
        // given a payload with no limits array at all
        let payload: serde_json::Value =
            serde_json::from_str(r#"{"request_count":1,"total_tokens":2}"#).unwrap();
        let totals = parse_relay_usage(&payload).expect("totals");
        // when the snapshot is built
        let usage = parse_relay_account_usage(&payload, totals, Vec::new(), 7);
        // then totals still land but there is nothing to render as quota
        assert!(usage.groups.is_empty());
        assert!(usage.primary.is_empty());
        assert!(usage.secondary.is_empty());
    }

    #[test]
    fn the_usage_state_store_round_trips_and_expires_stale_snapshots() {
        let dir = std::env::temp_dir().join(format!("quotio-usage-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-state.json");
        let mut accounts = std::collections::BTreeMap::new();
        accounts.insert(
            "codex-1".to_string(),
            AccountUsage {
                plan_type: Some("plus".into()),
                primary: QuotaWindow {
                    used_percent: Some(74.0),
                    ..QuotaWindow::default()
                },
                ..AccountUsage::default()
            },
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // given a snapshot saved inside the 7d quota horizon
        {
            let store = UsageStateStore::load(path.clone());
            store.save(&accounts, now);
        }
        // when a fresh store loads it after a restart
        let store = UsageStateStore::load(path.clone());
        let restored = store.restore();
        // then the snapshot survives the restart
        assert_eq!(
            restored.get("codex-1").and_then(|u| u.primary.used_percent),
            Some(74.0)
        );
        // and a snapshot older than the horizon is not resurrected
        {
            let store = UsageStateStore::load(path.clone());
            store.save(&accounts, now - 8 * 24 * 3600);
        }
        assert!(store.restore().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_sample_survives_the_cap() {
        // truncate() keeps the FRONT of the vec, so once the window reaches
        // MAX_SAMPLES the just-pushed sample is the one discarded and the
        // window freezes. The default usage_poll_secs of 120 yields 5760
        // samples across the 8-day span, so the cap binds in a stock install.
        let dir = std::env::temp_dir().join(format!("quotio-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-cap.json");
        let store = UsageSampleStore::load(path.clone());
        let mut retained = Vec::new();
        // 120s cadence over 8 days exceeds the 5000 cap.
        for index in 0..5_200i64 {
            retained = store.push(
                "capped",
                UsageSample {
                    unix: 1_800_000 + index * 120,
                    requests: index as u64,
                    tokens: index as u64,
                    cost_usd: None,
                },
            );
        }
        let newest = retained.last().expect("a retained sample");
        assert_eq!(
            newest.requests, 5_199,
            "the newest sample was discarded by the cap; the window is frozen"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sample_store_round_trips_across_restart() {
        // given a store with one recorded sample
        let dir = std::env::temp_dir().join(format!("quotio-samples-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-samples.json");
        {
            let store = UsageSampleStore::load(path.clone());
            store.push(
                "claude-relay",
                UsageSample {
                    unix: 1_800_000,
                    requests: 7005,
                    tokens: 1_184_368_836,
                    cost_usd: Some(3990.364061),
                },
            );
        }
        // when a fresh store loads the same file
        let store = UsageSampleStore::load(path.clone());
        let sample = store.push(
            "claude-relay",
            UsageSample {
                unix: 1_800_060,
                requests: 7010,
                tokens: 1_184_400_000,
                cost_usd: Some(3990.5),
            },
        );
        // then the pre-restart sample survives inside the window
        assert_eq!(sample.first().map(|s| s.requests), Some(7005));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn usage_sample_store_retain_accounts_drops_removed_ids_and_rewrites_log() {
        let dir = std::env::temp_dir().join(format!("quotio-retain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-retain.json");
        let store = UsageSampleStore::load(path.clone());
        store.push(
            "live-account",
            UsageSample {
                unix: 1_800_000,
                requests: 1,
                tokens: 10,
                cost_usd: None,
            },
        );
        store.push(
            "dead-account",
            UsageSample {
                unix: 1_800_000,
                requests: 2,
                tokens: 20,
                cost_usd: None,
            },
        );
        assert_eq!(store.tracked_accounts().len(), 2);

        let active: std::collections::BTreeSet<String> =
            ["live-account".to_string()].into_iter().collect();
        let dropped = store.retain_accounts(&active);

        assert_eq!(dropped, 1);
        assert_eq!(store.tracked_accounts(), vec!["live-account".to_string()]);
        let on_disk = std::fs::read_to_string(&path).expect("log file");
        assert!(on_disk.contains("live-account"));
        assert!(
            !on_disk.contains("dead-account"),
            "the orphaned line survived the reconcile rewrite"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_sample_store_retain_accounts_keeps_live_ids() {
        let dir = std::env::temp_dir().join(format!("quotio-retain-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-retain-keep.json");
        let store = UsageSampleStore::load(path.clone());
        for id in ["kept-a", "kept-b"] {
            store.push(
                id,
                UsageSample {
                    unix: 1_800_000,
                    requests: 1,
                    tokens: 10,
                    cost_usd: None,
                },
            );
        }
        let appended_before = store.appended.load(std::sync::atomic::Ordering::Relaxed);

        let active: std::collections::BTreeSet<String> =
            ["kept-a".to_string(), "kept-b".to_string()]
                .into_iter()
                .collect();
        let dropped = store.retain_accounts(&active);

        assert_eq!(dropped, 0);
        assert_eq!(
            store.appended.load(std::sync::atomic::Ordering::Relaxed),
            appended_before,
            "a full-set retain must not rewrite the log"
        );
        assert_eq!(
            store.tracked_accounts(),
            vec!["kept-a".to_string(), "kept-b".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_sample_store_retain_accounts_on_empty_store_is_noop() {
        let dir = std::env::temp_dir().join(format!("quotio-retain-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-retain-empty.json");
        let store = UsageSampleStore::load(path.clone());

        let active: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let dropped = store.retain_accounts(&active);

        assert_eq!(dropped, 0);
        assert!(store.tracked_accounts().is_empty());
        assert!(
            !path.exists(),
            "an empty store must not trigger a log rewrite"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_push_accepts_before_activation_and_drops_a_removed_account() {
        let dir = std::env::temp_dir().join(format!("quotio-push-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("usage-push-gate.json");
        let store = UsageSampleStore::load(path.clone());
        let sample = |unix| UsageSample {
            unix,
            requests: 1,
            tokens: 1,
            cost_usd: None,
        };

        // No reconcile has run: a standalone store keeps accepting pushes.
        assert_eq!(
            store.push("acc", sample(1_800_000)).len(),
            1,
            "a store with no activated allowlist must accept a push"
        );
        assert_eq!(store.tracked_accounts(), vec!["acc".to_string()]);

        let active: std::collections::BTreeSet<String> =
            ["other".to_string()].into_iter().collect();
        assert_eq!(store.retain_accounts(&active), 1);

        assert!(
            store.push("acc", sample(1_800_060)).is_empty(),
            "a push for a removed account must be dropped"
        );
        assert!(
            store.tracked_accounts().is_empty(),
            "the dropped push must not recreate the removed account's window"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_headers_do_not_overwrite_poll_only_fields() {
        let mut baseline = AccountUsage {
            plan_type: Some("pro".to_string()),
            active_limit: Some("default".to_string()),
            primary: QuotaWindow {
                used_percent: Some(20.0),
                window_minutes: Some(300),
                reset_after_seconds: Some(10000),
                reset_at_unix: Some(1_800_010_000),
                limit_name: None,
            },
            secondary: QuotaWindow {
                used_percent: Some(40.0),
                window_minutes: Some(10080),
                reset_after_seconds: Some(200000),
                reset_at_unix: Some(1_800_200_000),
                limit_name: None,
            },
            reset_credits_available: Some(3),
            reset_credits: vec![ResetCredit {
                id: None,
                granted_at_unix: Some(1_790_000_000),
                expires_at_unix: Some(1_792_000_000),
                status: Some("active".to_string()),
                label: None,
            }],
            observed_at_unix: Some(1_800_000_000),
            refreshed_at_unix: Some(1_800_000_000),
            last_refresh_error: None,
            refresh_status: Some("ok".to_string()),
            groups: vec![QuotaGroup {
                display_name: Some("Chatpass".to_string()),
                models: Some("chatpass".to_string()),
                buckets: vec![QuotaBucket {
                    bucket_id: Some("chatpass-604800".to_string()),
                    display_name: Some("Chatpass 10080m".to_string()),
                    window: Some("10080m".to_string()),
                    used_percent: Some(0.0),
                    reset_at_unix: Some(1_800_604_800),
                }],
            }],
            model_availability: Some({
                let mut map = BTreeMap::new();
                map.insert(
                    "gpt-6-astra".to_string(),
                    ModelAvailability {
                        available: Some(true),
                        available_at: None,
                        credits_would_enable: Some(false),
                        ..Default::default()
                    },
                );
                map
            }),
            ..Default::default()
        };

        // Partial header arrival: reports new primary window usage, but no reset credits or poll fields
        let header_update = AccountUsage {
            primary: QuotaWindow {
                used_percent: Some(45.0),
                window_minutes: Some(300),
                reset_after_seconds: Some(9000),
                reset_at_unix: Some(1_800_010_000),
                limit_name: None,
            },
            observed_at_unix: Some(1_800_001_000),
            ..Default::default()
        };

        baseline.apply_header_update(header_update);

        // Header fields updated:
        assert_eq!(baseline.primary.used_percent, Some(45.0));
        assert_eq!(baseline.observed_at_unix, Some(1_800_001_000));

        // Poll-only fields PRESERVED untouched:
        assert_eq!(baseline.reset_credits_available, Some(3));
        assert_eq!(baseline.reset_credits.len(), 1);
        assert_eq!(baseline.refreshed_at_unix, Some(1_800_000_000));
        assert_eq!(baseline.refresh_status.as_deref(), Some("ok"));
        assert_eq!(baseline.last_refresh_error, None);
        assert!(baseline.model_availability.is_some());
        assert_eq!(baseline.groups.len(), 1);
        assert_eq!(baseline.groups[0].display_name.as_deref(), Some("Chatpass"));
    }

    #[test]
    fn header_parser_preserves_multiple_named_limits_without_flattening_identity() {
        let headers: HashMap<String, String> = [
            ("x-codex-plan-type", "pro"),
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-secondary-window-minutes", "0"),
            // bengalfox (300m window)
            ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
            ("x-codex-bengalfox-primary-used-percent", "5"),
            ("x-codex-bengalfox-primary-window-minutes", "300"),
            ("x-codex-bengalfox-primary-reset-at", "1787909818"),
            ("x-codex-bengalfox-secondary-used-percent", "12"),
            ("x-codex-bengalfox-secondary-window-minutes", "10080"),
            ("x-codex-bengalfox-secondary-reset-at", "1788496618"),
            // gpt-6-astra (also 300m window, but distinct model identity!)
            ("x-codex-gpt-6-astra-limit-name", "GPT-6-Astra"),
            ("x-codex-gpt-6-astra-primary-used-percent", "33"),
            ("x-codex-gpt-6-astra-primary-window-minutes", "300"),
            ("x-codex-gpt-6-astra-primary-reset-at", "1787910000"),
            ("x-codex-gpt-6-astra-secondary-used-percent", "50"),
            ("x-codex-gpt-6-astra-secondary-window-minutes", "10080"),
            ("x-codex-gpt-6-astra-secondary-reset-at", "1788500000"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let usage = parse_codex_headers(&headers, 1_787_900_000);

        assert_eq!(usage.primary.window_minutes, Some(10080));
        assert_eq!(usage.primary.used_percent, Some(10.0));
        assert_eq!(usage.secondary.window_minutes, None);

        // Crucial: BOTH named limits must survive in `groups` with their distinct identities!
        // Duration dedup must NOT have collapsed or discarded either model group.
        assert_eq!(usage.groups.len(), 2);
        let names: Vec<&str> = usage
            .groups
            .iter()
            .map(|g| g.display_name.as_deref().unwrap())
            .collect();
        assert!(names.contains(&"GPT-5.3-Codex-Spark"));
        assert!(names.contains(&"GPT-6-Astra"));

        let astra_group = usage
            .groups
            .iter()
            .find(|g| g.models.as_deref() == Some("gpt-6-astra"))
            .unwrap();
        assert_eq!(astra_group.buckets.len(), 2);
        assert_eq!(astra_group.buckets[0].used_percent, Some(33.0));
    }

    #[test]
    fn conversation_ids_never_become_model_availability() {
        let raw = r#"{"model_usage":{"gemini-3-flash":{"available":true},"chat_20706":{"available":true},"tab_flash_lite_preview":{"available":true}}}"#;
        let wham: WhamUsage = serde_json::from_str(raw).expect("deserializes");

        let usage = wham.into_account_usage(1_790_954_000);
        let avail = usage.model_availability.expect("availability present");

        assert!(avail.contains_key("gemini-3-flash"));
        assert!(avail.contains_key("tab_flash_lite_preview"));
        assert!(!avail.contains_key("chat_20706"));
    }

    #[test]
    fn disabled_variants_never_become_model_availability() {
        let raw = r#"{"model_usage":{"gemini-4-argon-high":{"available":true},"gemini-4-carbon-disabled":{"available":true},"gemini-4-hydrogen-disabled":{"available":true}}}"#;
        let wham: WhamUsage = serde_json::from_str(raw).expect("deserializes");

        let usage = wham.into_account_usage(1_790_954_000);
        let avail = usage.model_availability.expect("availability present");

        assert!(avail.contains_key("gemini-4-argon-high"));
        assert!(!avail.contains_key("gemini-4-carbon-disabled"));
        assert!(!avail.contains_key("gemini-4-hydrogen-disabled"));
    }

    #[test]
    fn disabled_suffix_detection_is_narrow() {
        assert!(is_disabled_variant_id("gemini-4-argon-disabled"));
        assert!(is_disabled_variant_id("gemini-4-carbon-disabled"));
        assert!(!is_disabled_variant_id("-disabled"));
        assert!(!is_disabled_variant_id("gemini-4-argon-high"));
        assert!(!is_disabled_variant_id("disabled-model"));
    }
    #[test]
    fn parses_live_pro_wham_payload_with_chatpass_and_model_availability() {
        let raw = r#"{
          "rate_limit": {
            "allowed": true,
            "limit_reached": false,
            "primary_window": {
              "used_percent": 33,
              "limit_window_seconds": 604800,
              "reset_after_seconds": 320334,
              "reset_at": 1791274357
            },
            "secondary_window": null
          },
          "code_review_rate_limit": null,
          "additional_rate_limits": null,
          "model_usage": {
            "gpt-6-astra": {
              "available": true,
              "available_at": null,
              "credits_would_enable": false
            }
          },
          "chatpass": {
            "windows": [
              {
                "used_percent": 0,
                "limit_window_seconds": 604800,
                "reset_after_seconds": 604800,
                "reset_at": 1791558823
              }
            ]
          },
          "spend_control": {
            "reached": false,
            "individual_limit": null
          }
        }"#;

        let wham: WhamUsage = serde_json::from_str(raw).expect("deserializes raw live Pro wham");
        let usage = wham.into_account_usage(1_790_954_000);

        // Rate limit window populated:
        assert_eq!(usage.primary.used_percent, Some(33.0));
        assert_eq!(usage.primary.window_minutes, Some(10080));
        assert!(usage.secondary.is_empty());

        // Chatpass mapped into distinct QuotaGroup with actual quota window:
        let chatpass = usage
            .groups
            .iter()
            .find(|g| g.display_name.as_deref() == Some("Chatpass"))
            .expect("chatpass group");
        assert_eq!(chatpass.buckets.len(), 1);
        assert_eq!(chatpass.buckets[0].used_percent, Some(0.0));
        assert_eq!(chatpass.buckets[0].window.as_deref(), Some("10080m"));
        assert_eq!(chatpass.buckets[0].reset_at_unix, Some(1791558823));

        // Model usage preserved as metadata in model_availability, NOT converted into percentages:
        let avail = usage.model_availability.expect("model availability");
        assert_eq!(
            avail.get("gpt-6-astra").and_then(|m| m.available),
            Some(true)
        );
        assert_eq!(
            avail
                .get("gpt-6-astra")
                .and_then(|m| m.credits_would_enable),
            Some(false)
        );

        // Freshness set on full poll:
        assert_eq!(usage.refreshed_at_unix, Some(1_790_954_000));
        assert_eq!(usage.refresh_status.as_deref(), Some("ok"));
        assert_eq!(usage.last_refresh_error, None);
    }

    #[test]
    fn parses_wham_code_review_and_additional_rate_limits() {
        let raw = r#"{
          "rate_limit": {
            "primary_window": { "used_percent": 10, "limit_window_seconds": 18000 }
          },
          "code_review_rate_limit": {
            "primary_window": { "used_percent": 50, "limit_window_seconds": 86400, "reset_at": 1792000000 }
          },
          "additional_rate_limits": [
            {
              "limit_name": "Experimental Preview",
              "metered_feature": "experimental-preview",
              "normal_model_slug": "gpt-6-astra",
              "rate_limit": {
                "primary_window": { "used_percent": 80, "limit_window_seconds": 3600, "reset_after_seconds": 75 }
              }
            }
          ]
        }"#;

        let wham: WhamUsage = serde_json::from_str(raw).expect("parse");
        let usage = wham.into_account_usage(1_790_000_000);

        let cr = usage
            .groups
            .iter()
            .find(|g| g.display_name.as_deref() == Some("Code Review"))
            .expect("code review group");
        assert_eq!(cr.buckets[0].used_percent, Some(50.0));
        assert_eq!(cr.buckets[0].window.as_deref(), Some("1440m"));

        let addl = usage
            .groups
            .iter()
            .find(|g| g.display_name.as_deref() == Some("Experimental Preview"))
            .expect("additional group");
        assert_eq!(addl.buckets[0].used_percent, Some(80.0));
        assert_eq!(addl.buckets[0].window.as_deref(), Some("60m"));
        assert_eq!(addl.buckets[0].reset_at_unix, None);
        assert_eq!(addl.models.as_deref(), Some("gpt-6-astra"));
    }

    #[test]
    fn missing_model_availability_is_not_fabricated_as_unavailable() {
        let wham: WhamUsage = serde_json::from_str(
            r#"{"model_usage":{"model-with-partial-entry":{"credits_would_enable":true}}}"#,
        )
        .expect("partial availability entry deserializes");
        let usage = wham.into_account_usage(123);
        let model = &usage.model_availability.unwrap()["model-with-partial-entry"];
        assert_eq!(model.available, None);
        assert_eq!(model.credits_would_enable, Some(true));
    }

    #[test]
    fn claude_exhaustion_detects_spent_session_window() {
        let now = 1_000_000;
        let mut u = AccountUsage::default();
        assert!(
            !u.is_claude_included_quota_exhausted(now),
            "an account with no polled usage is not exhausted"
        );

        // The live shape from `api.anthropic.com/api/oauth/usage`: the 5h
        // session window at 100% with a reset still ahead.
        u.primary = QuotaWindow {
            used_percent: Some(100.0),
            window_minutes: Some(300),
            reset_at_unix: Some(now + 600),
            limit_name: Some("Session".to_string()),
            ..Default::default()
        };
        assert!(
            u.is_claude_included_quota_exhausted(now),
            "100% session with a future reset is exhausted"
        );

        // Once the window rolls over the account must come back.
        u.primary.reset_at_unix = Some(now - 1);
        assert!(
            !u.is_claude_included_quota_exhausted(now),
            "a reset that already passed frees the account"
        );

        // Partially spent is routable.
        u.primary.used_percent = Some(35.0);
        u.primary.reset_at_unix = Some(now + 600);
        assert!(
            !u.is_claude_included_quota_exhausted(now),
            "35% is not exhausted"
        );

        // A spent weekly window gates just as a spent session window does.
        u.primary = QuotaWindow::default();
        u.secondary = QuotaWindow {
            used_percent: Some(100.0),
            window_minutes: Some(10_080),
            reset_at_unix: Some(now + 600),
            limit_name: Some("Weekly".to_string()),
            ..Default::default()
        };
        assert!(
            u.is_claude_included_quota_exhausted(now),
            "100% weekly with a future reset is exhausted"
        );
    }

    #[test]
    fn codex_exhaustion_detects_future_reset_over_100_percent() {
        let now = 1_000_000;
        let mut u = AccountUsage::default();
        assert!(
            !u.is_codex_included_quota_exhausted(None, now),
            "empty/unknown is not exhausted"
        );

        u.primary = QuotaWindow {
            used_percent: Some(100.0),
            reset_at_unix: Some(now + 60),
            ..Default::default()
        };
        assert!(
            u.is_codex_included_quota_exhausted(None, now),
            "100% with future reset is exhausted"
        );

        // Past reset means window reset has occurred
        u.primary.reset_at_unix = Some(now - 10);
        assert!(
            !u.is_codex_included_quota_exhausted(None, now),
            "100% with past reset is not exhausted"
        );

        // 99% is not exhausted
        u.primary.used_percent = Some(99.0);
        u.primary.reset_at_unix = Some(now + 60);
        assert!(
            !u.is_codex_included_quota_exhausted(None, now),
            "99% is not exhausted"
        );
    }

    #[test]
    fn codex_exhaustion_handles_burst_and_overage() {
        let now = 1_000_000;
        // Fresh burst window reading (<= 300s)
        let mut u = AccountUsage {
            primary: QuotaWindow {
                used_percent: Some(100.0),
                reset_at_unix: None,
                ..Default::default()
            },
            observed_at_unix: Some(now - 100),
            ..AccountUsage::default()
        };
        assert!(
            u.is_codex_included_quota_exhausted(None, now),
            "fresh burst 100% is exhausted"
        );

        // Stale burst window reading (> 300s)
        u.observed_at_unix = Some(now - 400);
        assert!(
            !u.is_codex_included_quota_exhausted(None, now),
            "stale burst reading is not held forever"
        );

        // Explicit overage limit reached
        let u_overage = AccountUsage {
            overage_limit_reached: Some(true),
            ..AccountUsage::default()
        };
        assert!(
            u_overage.is_codex_hard_limit_reached(),
            "overage_limit_reached is hard limit"
        );
    }

    #[test]
    fn codex_exhaustion_checks_model_specific_bucket() {
        let now = 1_000_000;
        let u = AccountUsage {
            groups: vec![QuotaGroup {
                display_name: Some("Spark".to_string()),
                models: Some("bengalfox".to_string()),
                buckets: vec![QuotaBucket {
                    bucket_id: Some("bengalfox-spark".to_string()),
                    used_percent: Some(100.0),
                    reset_at_unix: Some(now + 300),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };

        assert!(
            u.is_codex_included_quota_exhausted(Some("bengalfox"), now),
            "spark model is exhausted"
        );
        assert!(
            !u.is_codex_included_quota_exhausted(Some("gpt-5.6-sol"), now),
            "other models are unaffected"
        );
    }

    #[test]
    fn parses_overage_limit_from_wham_and_headers() {
        let raw = r#"{
          "plan_type": "plus",
          "credits": {
            "has_credits": true,
            "unlimited": false,
            "balance": "15.5",
            "overage_limit_reached": true
          }
        }"#;
        let wham: WhamUsage = serde_json::from_str(raw).expect("parse");
        let usage = wham.into_account_usage(1_000);
        assert_eq!(usage.credits_balance, Some(15.5));
        assert_eq!(usage.has_credits, Some(true));
        assert_eq!(usage.credits_unlimited, Some(false));
        assert_eq!(usage.overage_limit_reached, Some(true));

        let mut headers = HashMap::new();
        headers.insert(
            "x-codex-credits-overage-limit-reached".to_string(),
            "true".to_string(),
        );
        headers.insert("x-codex-credits-balance".to_string(), "20.0".to_string());
        let header_usage = parse_codex_headers(&headers, 1_000);
        assert_eq!(header_usage.overage_limit_reached, Some(true));
        assert_eq!(header_usage.credits_balance, Some(20.0));
    }

    #[test]
    fn spend_control_reached_is_not_masked_by_credits_overage_false() {
        let raw = r#"{
          "plan_type": "plus",
          "credits": {
            "has_credits": true,
            "unlimited": false,
            "balance": "10.0",
            "overage_limit_reached": false
          },
          "spend_control": {
            "reached": true,
            "individual_limit": 50.0
          }
        }"#;
        let wham: WhamUsage = serde_json::from_str(raw).expect("parse");
        let usage = wham.into_account_usage(1_000);
        assert_eq!(usage.overage_limit_reached, Some(true));
        assert!(usage.is_codex_hard_limit_reached());
    }
}

#[cfg(test)]
mod coding_plan_quota_tests {
    use super::*;

    #[test]
    fn monitor_payload_reports_five_hour_usage_and_keeps_tools_second() {
        let body = serde_json::json!({
            "code": 200,
            "data": {
                "level": "lite",
                "limits": [
                    {
                        "type": "TIME_LIMIT",
                        "unit": 5,
                        "number": 1,
                        "percentage": 1,
                        "remaining": 99,
                        "nextResetTime": 1796050452998i64
                    },
                    {
                        "type": "TOKENS_LIMIT",
                        "unit": 3,
                        "number": 5,
                        "percentage": 22,
                        "nextResetTime": 1793774115449i64
                    }
                ]
            }
        });
        let usage = parse_coding_plan_quota(&body, 1_700_000_000);
        assert_eq!(usage.plan_type.as_deref(), Some("lite"));
        assert_eq!(usage.observed_at_unix, Some(1_700_000_000));
        let buckets = &usage.groups[0].buckets;
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].display_name.as_deref(), Some("5h"));
        assert_eq!(buckets[0].window.as_deref(), Some("5h"));
        assert_eq!(buckets[0].used_percent, Some(22.0));
        assert_eq!(buckets[0].reset_at_unix, Some(1_793_774_115));
        assert_eq!(buckets[1].display_name.as_deref(), Some("Tools"));
        assert_eq!(buckets[1].used_percent, Some(1.0));
        assert_eq!(buckets[1].reset_at_unix, Some(1_796_050_452));
    }

    #[test]
    fn weekly_credit_window_is_labeled_and_remaining_derives_used_percent() {
        let body = serde_json::json!({
            "data": {
                "limits": [{
                    "type": "CREDIT_LIMIT",
                    "unit": 6,
                    "number": 1,
                    "remaining": 40,
                    "nextResetTime": 1_800_000_000
                }]
            }
        });
        let usage = parse_coding_plan_quota(&body, 10);
        let bucket = &usage.groups[0].buckets[0];
        assert_eq!(bucket.display_name.as_deref(), Some("Week"));
        assert_eq!(bucket.used_percent, Some(60.0));
        assert_eq!(bucket.reset_at_unix, Some(1_800_000_000));
    }

    #[test]
    fn an_unmeasured_monitor_payload_is_not_a_snapshot() {
        let body = serde_json::json!({"code": 200, "data": {"limits": []}});
        let usage = parse_coding_plan_quota(&body, 1);
        assert!(usage.observed_at_unix.is_none());
        assert!(usage.groups.is_empty());
    }

    // Captured verbatim from /api/oauth/usage?cedar_ember=1 for a Team seat on
    // 2026-11-12, so the fixture keeps the exact wire shape being parsed.
    const LIVE_CEDAR_EMBER: &str = r#"{
      "cedar_ember": {
        "eligible": true,
        "ineligible_reason": null,
        "grants": [
          {"id": "full-reset-2611", "label": "One full limit reset (November 2026)",
           "resets_total": 1, "resets_left": 1,
           "starts_at": "2026-11-10T21:30:00+00:00",
           "ends_at": "2026-12-10T22:00:00+00:00",
           "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
           "paused": false, "usable_now": true, "gives_back_weekly": false},
          {"id": "launch-2610-fable", "label": "New model launch: one Fable reset",
           "resets_total": 1, "resets_left": 1,
           "starts_at": "2026-11-09T18:00:00+00:00",
           "ends_at": "2027-03-09T07:59:00+00:00",
           "clears": ["five_hour", "seven_day_overage_included"],
           "paused": false, "usable_now": true, "gives_back_weekly": true}
        ],
        "next_grant_id": "full-reset-2611",
        "cooldown_until": null
      }
    }"#;

    #[test]
    fn claude_reset_offer_becomes_banked_credits_with_labels() {
        let body: serde_json::Value = serde_json::from_str(LIVE_CEDAR_EMBER).expect("parse");
        let usage = parse_claude_usage_summary(&body, 1_794_441_600);
        assert_eq!(usage.reset_credits_available, Some(2));
        let credits = &usage.reset_credits;
        assert_eq!(credits.len(), 2);
        assert_eq!(
            credits[0].expires_at_unix,
            parse_offset_datetime_unix("2026-12-10T22:00:00+00:00")
        );
        assert_eq!(
            credits[0].label.as_deref(),
            Some("One full limit reset (November 2026)")
        );
        assert_eq!(
            credits[1].label.as_deref(),
            Some("New model launch: one Fable reset")
        );
    }

    #[test]
    fn claude_reset_offer_absent_never_becomes_zero() {
        let body = serde_json::json!({"five_hour": {"utilization": 0.0}});
        let usage = parse_claude_usage_summary(&body, 1_794_441_600);
        assert_eq!(usage.reset_credits_available, None);
        assert!(usage.reset_credits.is_empty());
    }

    #[test]
    fn claude_reset_offer_ineligible_is_unknown_not_zero() {
        let body = serde_json::json!({
            "cedar_ember": {"eligible": false, "ineligible_reason": "org_not_eligible", "grants": []}
        });
        let usage = parse_claude_usage_summary(&body, 1_763_000_000);
        // Ineligibility means the seat is outside the program, so "0 resets"
        // would assert a count nobody granted; the count stays unknown.
        assert_eq!(usage.reset_credits_available, None);
        assert!(usage.reset_credits.is_empty());
    }

    #[test]
    fn claude_reset_credits_drop_spent_paused_and_lapsed_grants() {
        let body = serde_json::json!({"cedar_ember": {
            "eligible": true,
            "grants": [
                {"id": "spent", "label": "already used", "resets_left": 0},
                {"id": "paused", "label": "held", "resets_left": 1, "paused": true},
                {"id": "lapsed", "label": "gone", "resets_left": 1,
                 "ends_at": "2026-01-01T00:00:00+00:00"},
                {"id": "live", "label": "still here", "resets_left": 1,
                 "ends_at": "2027-01-01T00:00:00+00:00"}
            ]
        }});
        // 2026-11-12T00:00:00Z, the day this shape was observed live.
        let usage = parse_claude_usage_summary(&body, 1_794_441_600);
        assert_eq!(usage.reset_credits_available, Some(1));
        assert_eq!(usage.reset_credits.len(), 1);
        assert_eq!(usage.reset_credits[0].label.as_deref(), Some("still here"));
    }

    #[test]
    fn claude_reset_grant_selection_prefers_the_named_next_grant() {
        let body: serde_json::Value = serde_json::from_str(LIVE_CEDAR_EMBER).expect("parse");
        let mut status = parse_cedar_ember_status(&body).expect("offer");
        assert_eq!(
            crate::quota::select_claude_grant(&status).as_deref(),
            Some("full-reset-2611")
        );
        status.next_grant_id = Some("does-not-exist".to_string());
        assert_eq!(
            crate::quota::select_claude_grant(&status).as_deref(),
            Some("full-reset-2611")
        );
    }

    #[test]
    fn claude_reset_grant_selection_refuses_an_ineligible_offer() {
        let status = CedarEmberStatus {
            eligible: Some(false),
            grants: vec![CedarEmberGrant {
                id: Some("full-reset-2611".to_string()),
                resets_left: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(crate::quota::select_claude_grant(&status).is_none());
    }

    // The claim verb answers 200 with a verdict in the body, so the status code
    // alone cannot distinguish a spent reset from a refused one.
    #[test]
    fn claude_claim_verdicts_are_read_from_the_body_not_the_status_code() {
        use crate::quota::ResetAttemptPolicy;
        assert_eq!(
            crate::quota::claude_claim_outcome(
                reqwest::StatusCode::OK,
                r#"{"result":"reset","cleared":["five_hour"]}"#
            ),
            ResetAttemptPolicy::Success
        );
        assert_eq!(
            crate::quota::claude_claim_outcome(
                reqwest::StatusCode::OK,
                r#"{"result":"already_used","resets_left":0}"#
            ),
            ResetAttemptPolicy::NoCredit
        );
        assert_eq!(
            crate::quota::claude_claim_outcome(
                reqwest::StatusCode::OK,
                r#"{"result":"not_limited","reason":"not_next_grant"}"#
            ),
            ResetAttemptPolicy::Upstream
        );
        assert_eq!(
            crate::quota::claude_claim_outcome(reqwest::StatusCode::UNAUTHORIZED, ""),
            ResetAttemptPolicy::Unauthorized
        );
    }

    #[test]
    fn pacific_quota_day_handles_winter_and_summer_dst_boundaries() {
        let winter_now = chrono::DateTime::parse_from_rfc3339("2026-12-18T14:40:00Z")
            .unwrap()
            .timestamp();
        let (w_start, w_next) = pacific_quota_day_bounds(winter_now);
        assert_eq!(
            chrono::DateTime::from_timestamp(w_start, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            "2026-12-18T08:00:00Z"
        );
        assert_eq!(
            chrono::DateTime::from_timestamp(w_next, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            "2026-12-19T08:00:00Z"
        );

        let summer_now = chrono::DateTime::parse_from_rfc3339("2026-07-15T14:00:00Z")
            .unwrap()
            .timestamp();
        let (s_start, s_next) = pacific_quota_day_bounds(summer_now);
        assert_eq!(
            chrono::DateTime::from_timestamp(s_start, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            "2026-07-15T07:00:00Z"
        );
        assert_eq!(
            chrono::DateTime::from_timestamp(s_next, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            "2026-07-16T07:00:00Z"
        );
    }

    #[test]
    fn parse_aistudio2api_quota_emits_per_account_resets_and_active_cooldowns() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-18T14:40:00Z")
            .unwrap()
            .timestamp();
        let accounts = serde_json::json!({
            "accounts": [
                {"id": "linkeningdev@gmail.com", "state": "ready", "enabled": true, "benefit_tier": "Ultra"},
                {"id": "freedomzero91@gmail.com", "state": "ready", "enabled": true, "benefit_tier": "Free"}
            ]
        });
        let cooldowns = serde_json::json!({
            "cooldowns": [
                {
                    "account_id": "freedomzero91@gmail.com",
                    "model_id": "gemini-4-hydrogen",
                    "scope": "gemini-4-hydrogen",
                    "until": "2026-12-19T08:00:00Z",
                    "reason": "每日限额: Quota exceeded"
                }
            ]
        });
        let pairs = serde_json::json!({
            "pairs": [
                {"account": "linkeningdev@gmail.com", "model": "gemini-4-neon", "requests": 50, "total_tokens": 7500000},
                {"account": "freedomzero91@gmail.com", "model": "gemini-4-hydrogen", "requests": 16, "total_tokens": 3332170}
            ]
        });
        let mut caps = AiStudioQuotaCaps::seeded_default();
        let (usage, changed) =
            parse_aistudio2api_quota_with_caps(&accounts, &cooldowns, Some(&pairs), &mut caps, now);
        assert!(
            changed,
            "daily 429 should calibrate freedomzero91 hydrogen cap"
        );
        assert_eq!(
            caps.caps["freedomzero91@gmail.com:gemini-4-hydrogen"].tokens,
            Some(3_332_170)
        );
        assert_eq!(usage.groups.len(), 2);
        assert_eq!(usage.groups[0].buckets.len(), 4);
        assert_eq!(
            usage.groups[0].buckets[0].display_name.as_deref(),
            Some("Gemini Neon")
        );
        assert_eq!(usage.groups[0].buckets[0].used_percent, Some(50.0));
        assert_eq!(
            usage.groups[0].buckets[0].reset_at_unix,
            Some(next_pacific_midnight_unix(now))
        );
        assert_eq!(usage.groups[1].buckets.len(), 2);
        assert_eq!(
            usage.groups[1].buckets[1].display_name.as_deref(),
            Some("Gemini Hydrogen")
        );
        assert_eq!(usage.groups[1].buckets[1].used_percent, Some(100.0));
    }

    #[test]
    fn aistudio_caps_raise_lower_bound_and_cap_percent_at_99_without_429() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .timestamp();
        let accounts = serde_json::json!({
            "accounts": [
                {"id": "linkeningdev@gmail.com", "state": "ready", "enabled": true, "benefit_tier": "Ultra"}
            ]
        });
        let cooldowns = serde_json::json!({"cooldowns": []});
        let pairs = serde_json::json!({
            "pairs": [
                {"account": "linkeningdev@gmail.com", "model": "gemini-helium", "requests": 80, "total_tokens": 40_000_000},
                {"account": "linkeningdev@gmail.com", "model": "gemini-4-neon", "requests": 99, "total_tokens": 14_999_000}
            ]
        });
        let mut caps = AiStudioQuotaCaps::seeded_default();
        let (usage, changed) =
            parse_aistudio2api_quota_with_caps(&accounts, &cooldowns, Some(&pairs), &mut caps, now);
        assert!(changed);
        assert_eq!(
            caps.caps["linkeningdev@gmail.com:gemini-helium"].tokens,
            Some(40_000_000)
        );
        assert_eq!(
            caps.caps["linkeningdev@gmail.com:gemini-helium"].source,
            "lower-bound"
        );
        assert_eq!(usage.groups[0].buckets[0].used_percent, Some(99.0));
        assert_eq!(usage.groups[0].buckets[1].used_percent, Some(99.0));
    }

    #[test]
    fn claude_grant_ids_are_validated_before_the_claim_is_sent() {
        use crate::quota::claude_grant_id_is_well_formed;
        assert!(claude_grant_id_is_well_formed("full-reset-2611"));
        assert!(claude_grant_id_is_well_formed("launch_2610_fable"));
        assert!(!claude_grant_id_is_well_formed(""));
        assert!(!claude_grant_id_is_well_formed("Full-Reset"));
        assert!(!claude_grant_id_is_well_formed("has space"));
        assert!(!claude_grant_id_is_well_formed(&"a".repeat(41)));
    }
}
