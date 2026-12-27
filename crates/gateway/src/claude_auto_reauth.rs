use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use mahoquot_types::{Health, PoolMember};
use serde::Deserialize;
use tracing::{debug, info, warn};

use crate::account::{AccountMember, ProviderKind};
use crate::management::oauth;
use crate::state::AppState;

const DEFAULT_TIMEOUT_SECS: u64 = 210;
const DEFAULT_COOLDOWN_SECS: u64 = 1800;
const DEFAULT_RATE_LIMIT_COOLDOWN_SECS: u64 = 3900;
const DEFAULT_MAX_DAILY_ATTEMPTS: usize = 4;
const DEFAULT_MAX_CONCURRENCY: usize = 1;
const DAILY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct ClaudeAutoReauthConfig {
    pub command: Vec<String>,
    pub timeout: Duration,
    pub cooldown: Duration,
    pub rate_limit_cooldown: Duration,
    pub max_daily_attempts: usize,
    pub max_concurrency: usize,
    pub auth_url_override: Option<String>,
    pub token_url_override: Option<String>,
    pub local_gateway_url: Option<String>,
}

impl Default for ClaudeAutoReauthConfig {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            cooldown: Duration::from_secs(DEFAULT_COOLDOWN_SECS),
            rate_limit_cooldown: Duration::from_secs(DEFAULT_RATE_LIMIT_COOLDOWN_SECS),
            max_daily_attempts: DEFAULT_MAX_DAILY_ATTEMPTS,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            auth_url_override: None,
            token_url_override: None,
            local_gateway_url: None,
        }
    }
}

impl ClaudeAutoReauthConfig {
    pub fn from_env() -> Self {
        let command = std::env::var("MAHOQUOT_CLAUDE_REAUTH_CMD")
            .ok()
            .map(|raw| split_command_line(&raw))
            .unwrap_or_default();
        Self {
            command,
            timeout: env_duration_secs("MAHOQUOT_CLAUDE_REAUTH_TIMEOUT_SECS", DEFAULT_TIMEOUT_SECS),
            cooldown: env_duration_secs(
                "MAHOQUOT_CLAUDE_REAUTH_COOLDOWN_SECS",
                DEFAULT_COOLDOWN_SECS,
            ),
            rate_limit_cooldown: env_duration_secs(
                "MAHOQUOT_CLAUDE_REAUTH_RATE_LIMIT_COOLDOWN_SECS",
                DEFAULT_RATE_LIMIT_COOLDOWN_SECS,
            ),
            max_daily_attempts: env_usize(
                "MAHOQUOT_CLAUDE_REAUTH_MAX_DAILY_ATTEMPTS",
                DEFAULT_MAX_DAILY_ATTEMPTS,
            )
            .max(1),
            max_concurrency: env_usize(
                "MAHOQUOT_CLAUDE_REAUTH_MAX_CONCURRENCY",
                DEFAULT_MAX_CONCURRENCY,
            )
            .max(1),
            auth_url_override: env_nonempty("MAHOQUOT_CLAUDE_REAUTH_AUTH_URL"),
            token_url_override: env_nonempty("MAHOQUOT_CLAUDE_REAUTH_TOKEN_URL"),
            local_gateway_url: env_nonempty("MAHOQUOT_REAUTH_GATEWAY_URL"),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.command.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOutcome {
    Triggered,
    Disabled,
    Ineligible,
    AlreadyInFlight,
    CoolingDown,
    DailyLimitReached,
    DetachedState,
}

#[derive(Debug, Default)]
struct AccountReauthState {
    in_flight: bool,
    cooldown_until: Option<Instant>,
    attempts: VecDeque<Instant>,
}

pub struct ClaudeAutoReauthCoordinator {
    config: std::sync::RwLock<ClaudeAutoReauthConfig>,
    self_state: OnceLock<Weak<AppState>>,
    accounts: Arc<Mutex<HashMap<String, AccountReauthState>>>,
    concurrency: std::sync::RwLock<Arc<tokio::sync::Semaphore>>,
    active_tasks: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for ClaudeAutoReauthCoordinator {
    fn default() -> Self {
        Self::new(ClaudeAutoReauthConfig::default())
    }
}

impl ClaudeAutoReauthCoordinator {
    pub fn from_env() -> Self {
        Self::new(ClaudeAutoReauthConfig::from_env())
    }

    pub fn new(config: ClaudeAutoReauthConfig) -> Self {
        let permits = config.max_concurrency.max(1);
        let (tx, _rx) = tokio::sync::watch::channel(0usize);
        Self {
            config: std::sync::RwLock::new(config),
            self_state: OnceLock::new(),
            accounts: Arc::new(Mutex::new(HashMap::new())),
            concurrency: std::sync::RwLock::new(Arc::new(tokio::sync::Semaphore::new(permits))),
            active_tasks: Arc::new(tx),
        }
    }

    pub fn attach_state(&self, state: &Arc<AppState>) {
        let _ = self.self_state.set(Arc::downgrade(state));
    }

    pub fn set_local_gateway_url(&self, bind_addr: &str, port: u16) {
        if port == 0 {
            return;
        }
        let mut cfg = self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cfg.local_gateway_url.is_none() {
            let host = match bind_addr.trim() {
                "" | "0.0.0.0" => "127.0.0.1".to_string(),
                "::" | "[::]" => "[::1]".to_string(),
                other if other.contains(':') && !other.starts_with('[') => format!("[{other}]"),
                other => other.to_string(),
            };
            cfg.local_gateway_url = Some(format!("http://{host}:{port}"));
        }
    }

    pub fn set_config(&self, config: ClaudeAutoReauthConfig) {
        let permits = config.max_concurrency.max(1);
        *self
            .concurrency
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Arc::new(tokio::sync::Semaphore::new(permits));
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
    }

    pub fn is_enabled(&self) -> bool {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_enabled()
    }

    pub fn retain_accounts(&self, ids: &BTreeSet<String>) {
        let mut accounts = self
            .accounts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        accounts.retain(|id, entry| entry.in_flight || ids.contains(id));
    }

    pub async fn wait_idle(&self) {
        let mut rx = self.active_tasks.subscribe();
        while *rx.borrow_and_update() > 0 {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    pub fn trigger_from_ref(
        &self,
        member: &Arc<AccountMember>,
        reason: &'static str,
    ) -> TriggerOutcome {
        let Some(state) = self.self_state.get().and_then(Weak::upgrade) else {
            return TriggerOutcome::DetachedState;
        };
        self.trigger_with_arc(&state, member, reason)
    }

    pub fn trigger_with_arc(
        &self,
        state: &Arc<AppState>,
        member: &Arc<AccountMember>,
        reason: &'static str,
    ) -> TriggerOutcome {
        let cfg = self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if !cfg.is_enabled() {
            return TriggerOutcome::Disabled;
        }
        if !is_eligible_claude_oauth_member(member) {
            return TriggerOutcome::Ineligible;
        }
        let Some(email) = member.email().map(|e| e.trim().to_string()).filter(|e| e.contains('@'))
        else {
            return TriggerOutcome::Ineligible;
        };

        let now = Instant::now();
        {
            let mut accounts = self
                .accounts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = accounts.entry(member.id.clone()).or_default();
            if entry.in_flight {
                debug!(account = %member.id, reason, "claude auto-reauth already in flight");
                return TriggerOutcome::AlreadyInFlight;
            }
            if let Some(until) = entry.cooldown_until {
                if now < until {
                    let remaining_secs = until.saturating_duration_since(now).as_secs();
                    debug!(
                        account = %member.id,
                        reason,
                        remaining_secs,
                        "claude auto-reauth cooling down"
                    );
                    return TriggerOutcome::CoolingDown;
                }
                entry.cooldown_until = None;
            }
            while entry
                .attempts
                .front()
                .is_some_and(|ts| now.saturating_duration_since(*ts) >= DAILY_WINDOW)
            {
                entry.attempts.pop_front();
            }
            if entry.attempts.len() >= cfg.max_daily_attempts {
                warn!(
                    account = %member.id,
                    reason,
                    attempts = entry.attempts.len(),
                    max_daily = cfg.max_daily_attempts,
                    "claude auto-reauth daily attempt cap reached"
                );
                return TriggerOutcome::DailyLimitReached;
            }
            entry.in_flight = true;
            entry.attempts.push_back(now);
        }

        self.active_tasks.send_modify(|count| *count += 1);
        let state = Arc::clone(state);
        let member_id = member.id.clone();
        let initial_access_token = member.access_token();
        let accounts = Arc::clone(&self.accounts);
        let concurrency = Arc::clone(
            &self
                .concurrency
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let active_tasks = Arc::clone(&self.active_tasks);

        info!(
            account = %member_id,
            email = %email,
            reason,
            "scheduled event-driven Claude OAuth auto-reauth"
        );

        tokio::spawn(async move {
            let mut guard = TaskGuard {
                account_id: member_id.clone(),
                accounts: Arc::clone(&accounts),
                active_tasks,
                next_cooldown: Some(cfg.cooldown),
            };
            match run_reauth_task(
                &state,
                &cfg,
                &concurrency,
                &member_id,
                &email,
                &initial_access_token,
                reason,
            )
            .await
            {
                Ok(TaskOutcome::Recovered) => {
                    guard.next_cooldown = None;
                    info!(
                        account = %member_id,
                        email = %email,
                        reason,
                        "Claude OAuth auto-reauth recovered account"
                    );
                }
                Ok(TaskOutcome::Skipped(why)) => {
                    guard.next_cooldown = None;
                    info!(
                        account = %member_id,
                        email = %email,
                        reason,
                        skip_reason = why,
                        "Claude OAuth auto-reauth skipped"
                    );
                }
                Err(err) => {
                    let cd = if err.rate_limited {
                        cfg.rate_limit_cooldown
                    } else {
                        cfg.cooldown
                    };
                    guard.next_cooldown = Some(cd);
                    warn!(
                        account = %member_id,
                        email = %email,
                        reason,
                        rate_limited = err.rate_limited,
                        cooldown_secs = cd.as_secs(),
                        error = %err.message,
                        "Claude OAuth auto-reauth failed"
                    );
                }
            }
        });

        TriggerOutcome::Triggered
    }
}

struct TaskGuard {
    account_id: String,
    accounts: Arc<Mutex<HashMap<String, AccountReauthState>>>,
    active_tasks: Arc<tokio::sync::watch::Sender<usize>>,
    next_cooldown: Option<Duration>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        {
            let mut accounts = self
                .accounts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = accounts.get_mut(&self.account_id) {
                entry.in_flight = false;
                entry.cooldown_until = self.next_cooldown.map(|d| Instant::now() + d);
            }
        }
        self.active_tasks
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

enum TaskOutcome {
    Recovered,
    Skipped(&'static str),
}

struct TaskError {
    message: String,
    rate_limited: bool,
}

impl TaskError {
    fn generic(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rate_limited: false,
        }
    }

    fn rate_limited(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rate_limited: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct HelperOutput {
    code: String,
    state: String,
}

fn is_eligible_claude_oauth_member(member: &AccountMember) -> bool {
    member.kind() == ProviderKind::Claude
        && !member.is_claude_api_key()
        && member.relay_api_key().is_none()
        && member.health() != Health::Disabled
}

async fn run_reauth_task(
    state: &Arc<AppState>,
    cfg: &ClaudeAutoReauthConfig,
    concurrency: &Arc<tokio::sync::Semaphore>,
    member_id: &str,
    email: &str,
    initial_access_token: &str,
    reason: &'static str,
) -> Result<TaskOutcome, TaskError> {
    let shutdown_notified = state.shutdown.notified();
    tokio::pin!(shutdown_notified);
    shutdown_notified.as_mut().enable();

    let _permit = tokio::select! {
        permit = Arc::clone(concurrency).acquire_owned() => {
            permit.map_err(|_| TaskError::generic("auto-reauth concurrency gate closed"))?
        }
        _ = &mut shutdown_notified => {
            return Ok(TaskOutcome::Skipped("gateway shutting down"));
        }
    };

    let current_member = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.id == member_id)
        .cloned();
    let Some(current_member) = current_member else {
        return Ok(TaskOutcome::Skipped("account removed from pool"));
    };
    if current_member.health() == Health::Disabled {
        return Ok(TaskOutcome::Skipped("account disabled by operator"));
    }
    if current_member.access_token() != initial_access_token && !current_member.is_grant_rejected()
    {
        return Ok(TaskOutcome::Skipped(
            "credential already rotated while queued",
        ));
    }

    let mut params = HashMap::new();
    if let Some(auth_url) = &cfg.auth_url_override {
        params.insert("auth_url".to_string(), auth_url.clone());
    }
    if let Some(token_url) = &cfg.token_url_override {
        params.insert("token_url".to_string(), token_url.clone());
    }
    let (auth_url, oauth_state, mut session) = oauth::create_anthropic_auth_url(&params);

    let program = cfg
        .command
        .first()
        .ok_or_else(|| TaskError::generic("empty MAHOQUOT_CLAUDE_REAUTH_CMD"))?;
    let mut cmd = tokio::process::Command::new(program);
    if cfg.command.len() > 1 {
        cmd.args(&cfg.command[1..]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("MAHOQUOT_REAUTH_EMAIL", email)
        .env("MAHOQUOT_REAUTH_ACCOUNT_ID", member_id)
        .env("MAHOQUOT_REAUTH_AUTH_URL", &auth_url)
        .env("MAHOQUOT_REAUTH_STATE", &oauth_state)
        .env("MAHOQUOT_REAUTH_REDIRECT_URI", &session.redirect_uri)
        .env("MAHOQUOT_REAUTH_REASON", reason)
        .env(
            "MAHOQUOT_REAUTH_TIMEOUT_MS",
            cfg.timeout.as_millis().to_string(),
        );
    if let Some(gw_url) = &cfg.local_gateway_url {
        cmd.env("MAHOQUOT_REAUTH_GATEWAY_URL", gw_url);
    }
    if let Some(first_key) = state.settings.current().api_keys.first() {
        if !first_key.is_empty() {
            cmd.env("MAHOQUOT_REAUTH_VISION_KEY", first_key);
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| TaskError::generic(format!("failed to spawn reauth helper `{program}`: {e}")))?;

    let output = tokio::select! {
        res = child.wait_with_output() => {
            res.map_err(|e| TaskError::generic(format!("failed waiting on reauth helper: {e}")))?
        }
        _ = tokio::time::sleep(cfg.timeout) => {
            return Err(TaskError::generic(format!(
                "reauth helper timed out after {}s",
                cfg.timeout.as_secs()
            )));
        }
        _ = &mut shutdown_notified => {
            return Ok(TaskOutcome::Skipped("gateway shutting down"));
        }
    };

    let stderr_text = String::from_utf8_lossy(&output.stderr);
    let rate_limited = stderr_text.contains("RATE_LIMITED")
        || stderr_text.contains("HTTP 429")
        || stderr_text.contains("Too many sign-in attempts");

    if !output.status.success() {
        let tail = summarize_stderr(&stderr_text);
        let msg = format!(
            "reauth helper exited with status {:?}: {}",
            output.status.code(),
            tail
        );
        return Err(if rate_limited {
            TaskError::rate_limited(msg)
        } else {
            TaskError::generic(msg)
        });
    }

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let helper_output = parse_helper_stdout(&stdout_text).map_err(|e| {
        TaskError::generic(format!(
            "invalid helper stdout JSON: {e} (stderr: {})",
            summarize_stderr(&stderr_text)
        ))
    })?;

    if helper_output.code.trim().is_empty() {
        return Err(TaskError::generic("reauth helper returned empty OAuth code"));
    }
    if helper_output.state != oauth_state {
        return Err(TaskError::generic(
            "reauth helper returned mismatched OAuth state",
        ));
    }

    let auth_dir = PathBuf::from(state.settings.current().auth_dir.clone());
    let client = state.http_client();
    oauth::exchange_anthropic_code_with_expected_email(
        state,
        &client,
        &auth_dir,
        &mut session,
        &helper_output.code,
        &helper_output.state,
        Some(email),
    )
    .await
    .map_err(|e| TaskError::generic(format!("OAuth code exchange failed: {e}")))?;

    let state_for_rescan = Arc::clone(state);
    tokio::task::spawn_blocking(move || state_for_rescan.rescan_pool())
        .await
        .map_err(|e| TaskError::generic(format!("rescan_pool task join failed: {e}")))?
        .map_err(|e| TaskError::generic(format!("rescan_pool failed: {e}")))?;

    state.monitor.clear_error(member_id);
    {
        let mut failures = state
            .quota_poll_failures
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        failures.remove(member_id);
    }
    {
        let mut backoff = state
            .usage_poll_backoff
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        backoff.remove(member_id);
    }

    if let Some(fresh_member) = state
        .pool
        .load()
        .members
        .iter()
        .find(|m| m.id == member_id)
        .cloned()
    {
        match crate::quota::refresh_account_usage(state, &fresh_member).await {
            Ok(()) => {
                fresh_member.set_health(Health::Available);
            }
            Err(err) => {
                debug!(
                    account = %member_id,
                    error = %err,
                    "post-reauth immediate quota refresh returned error"
                );
            }
        }
    }

    Ok(TaskOutcome::Recovered)
}

fn parse_helper_stdout(stdout: &str) -> Result<HelperOutput, String> {
    let last_line = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "empty stdout".to_string())?;
    serde_json::from_str::<HelperOutput>(last_line).map_err(|e| e.to_string())
}

fn summarize_stderr(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return "no stderr".to_string();
    }
    let start = lines.len().saturating_sub(3);
    let joined = lines[start..].join(" | ");
    if joined.len() > 360 {
        format!("...{}", &joined[joined.len() - 360..])
    } else {
        joined
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_duration_secs(key: &str, fallback: u64) -> Duration {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(fallback))
}

fn env_usize(key: &str, fallback: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

pub fn split_command_line(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut in_token = false;

    for ch in input.chars() {
        if escape {
            current.push(ch);
            escape = false;
            in_token = true;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    escape = true;
                } else {
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\\' => {
                    escape = true;
                    in_token = true;
                }
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State as AxumState;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("mahoquot-claude-reauth-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_claude_oauth_file(dir: &std::path::Path, email: &str, access: &str, expired: &str, disabled: bool, usage_base: Option<&str>) {
        let slug = email.replace('@', "_");
        let path = dir.join(format!("claude-{slug}.json"));
        let mut doc = json!({
            "type": "claude",
            "access_token": access,
            "refresh_token": "sk-ant-ort01-stale-refresh",
            "email": email,
            "expired": expired,
            "account_id": "acct-original",
            "identity_slug": "",
            "disabled": disabled
        });
        if let Some(base) = usage_base {
            doc.as_object_mut()
                .unwrap()
                .insert("usage_override".to_string(), json!(base));
        }
        std::fs::write(path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }

    fn write_executable_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[test]
    fn split_command_line_handles_quotes_and_spaces() {
        assert_eq!(
            split_command_line("bun '/opt/my scripts/reauth.mjs' --flag \"a b\""),
            vec![
                "bun".to_string(),
                "/opt/my scripts/reauth.mjs".to_string(),
                "--flag".to_string(),
                "a b".to_string()
            ]
        );
        assert!(split_command_line("   ").is_empty());
    }

    #[tokio::test]
    async fn recovers_grant_rejected_claude_account_and_deduplicates_in_flight() {
        let temp = TempDirGuard::new();
        let auth_dir = temp.path().join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();

        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_entered = Arc::new(tokio::sync::Notify::new());
        let token_release = Arc::new(tokio::sync::Notify::new());
        let srv_state = (
            Arc::clone(&token_hits),
            Arc::clone(&token_entered),
            Arc::clone(&token_release),
        );
        let app = Router::new()
            .route(
                "/oauth/token",
                post(
                    |AxumState((hits, entered, release)): AxumState<(
                        Arc<AtomicUsize>,
                        Arc<tokio::sync::Notify>,
                        Arc<tokio::sync::Notify>,
                    )>,
                     Json(body): Json<Value>| async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body["grant_type"], "authorization_code");
                        assert_eq!(body["code"], "mock-auth-code-123");
                        assert!(!body["code_verifier"].as_str().unwrap_or("").is_empty());
                        let release_wait = release.notified();
                        entered.notify_one();
                        release_wait.await;
                        Json(json!({
                            "access_token": "sk-ant-oat01-fresh-recovered",
                            "refresh_token": "sk-ant-ort01-fresh-recovered",
                            "expires_in": 28800,
                            "account": {
                                "email_address": "jamie@mahobrowser.com",
                                "uuid": "acct-recovered"
                            }
                        }))
                    },
                ),
            )
            .route(
                "/api/oauth/usage",
                get(|| async move {
                    Json(json!({
                        "five_hour": { "utilization": 12.0, "resets_at": "2099-01-01T00:00:00Z" },
                        "seven_day": { "utilization": 25.0, "resets_at": "2099-01-07T00:00:00Z" }
                    }))
                }),
            )
            .with_state(srv_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        write_claude_oauth_file(
            &auth_dir,
            "jamie@mahobrowser.com",
            "sk-ant-oat01-expired-old",
            "2020-01-01T00:00:00Z",
            false,
            Some(&format!("http://{addr}")),
        );

        let helper = write_executable_script(
            temp.path(),
            "helper.sh",
            "#!/bin/sh\nprintf '{\"code\":\"mock-auth-code-123\",\"state\":\"%s\"}\\n' \"$MAHOQUOT_REAUTH_STATE\"\n",
        );

        let config = crate::config::GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: temp.path().join("config.yaml"),
            auth_refresh_enabled: true,
            ..Default::default()
        };
        let state = Arc::new(AppState::new(&config).unwrap());
        state.attach_self();
        state.claude_auto_reauth.set_config(ClaudeAutoReauthConfig {
            command: vec![helper.to_string_lossy().to_string()],
            timeout: Duration::from_secs(15),
            cooldown: Duration::from_secs(60),
            rate_limit_cooldown: Duration::from_secs(120),
            max_daily_attempts: 4,
            max_concurrency: 1,
            auth_url_override: Some(format!("http://{addr}/oauth/authorize")),
            token_url_override: Some(format!("http://{addr}/oauth/token")),
            local_gateway_url: None,
        });

        let member = state.pool.load().members[0].clone();
        member.mark_grant_rejected();
        member.set_health(Health::AuthFailed);
        state
            .monitor
            .record_error(member.id(), 401, "refresh failed: invalid_grant");

        let entered_wait = token_entered.notified();
        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &member, "quota_refresh"),
            TriggerOutcome::Triggered
        );
        tokio::time::timeout(Duration::from_secs(5), entered_wait)
            .await
            .expect("mock token exchange started");
        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_from_ref(&member, "pre_expiry_refresh"),
            TriggerOutcome::AlreadyInFlight
        );
        token_release.notify_one();

        state.claude_auto_reauth.wait_idle().await;
        server.abort();

        assert_eq!(token_hits.load(Ordering::SeqCst), 1);
        let refreshed = state.pool.load().members[0].clone();
        assert_eq!(refreshed.access_token(), "sk-ant-oat01-fresh-recovered");
        assert_eq!(refreshed.health(), Health::Available);
        assert!(!refreshed.is_grant_rejected());
        let saved: Value = serde_json::from_slice(
            &std::fs::read(auth_dir.join("claude-jamie_mahobrowser.com.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["access_token"], "sk-ant-oat01-fresh-recovered");
        assert_eq!(saved["refresh_token"], "sk-ant-ort01-fresh-recovered");
        assert_eq!(saved["disabled"], false);
    }

    #[tokio::test]
    async fn rejects_mismatched_email_without_overwriting_target_credential() {
        let temp = TempDirGuard::new();
        let auth_dir = temp.path().join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        write_claude_oauth_file(
            &auth_dir,
            "jamie@mahobrowser.com",
            "sk-ant-oat01-original",
            "2020-01-01T00:00:00Z",
            false,
            None,
        );

        let app = Router::new().route(
            "/oauth/token",
            post(|| async {
                Json(json!({
                    "access_token": "sk-ant-oat01-wrong-account",
                    "refresh_token": "sk-ant-ort01-wrong-account",
                    "expires_in": 28800,
                    "account": {
                        "email_address": "other@mahobrowser.com",
                        "uuid": "acct-other"
                    }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let helper = write_executable_script(
            temp.path(),
            "helper.sh",
            "#!/bin/sh\nprintf '{\"code\":\"mock-code\",\"state\":\"%s\"}\\n' \"$MAHOQUOT_REAUTH_STATE\"\n",
        );

        let config = crate::config::GatewayConfig {
            auth_dir: auth_dir.clone(),
            config_path: temp.path().join("config.yaml"),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(&config).unwrap());
        state.claude_auto_reauth.set_config(ClaudeAutoReauthConfig {
            command: vec![helper.to_string_lossy().to_string()],
            timeout: Duration::from_secs(10),
            cooldown: Duration::from_secs(300),
            rate_limit_cooldown: Duration::from_secs(600),
            max_daily_attempts: 4,
            max_concurrency: 1,
            auth_url_override: Some(format!("http://{addr}/oauth/authorize")),
            token_url_override: Some(format!("http://{addr}/oauth/token")),
            local_gateway_url: None,
        });

        let member = state.pool.load().members[0].clone();
        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &member, "quota_refresh"),
            TriggerOutcome::Triggered
        );
        state.claude_auto_reauth.wait_idle().await;
        server.abort();

        let saved: Value = serde_json::from_slice(
            &std::fs::read(auth_dir.join("claude-jamie_mahobrowser.com.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["access_token"], "sk-ant-oat01-original");
        assert!(!auth_dir.join("claude-other_mahobrowser.com.json").exists());
        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &member, "quota_refresh"),
            TriggerOutcome::CoolingDown
        );
    }

    #[tokio::test]
    async fn skips_disabled_accounts_and_enforces_daily_attempt_cap() {
        let temp = TempDirGuard::new();
        let auth_dir = temp.path().join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        write_claude_oauth_file(
            &auth_dir,
            "riley@mahobrowser.com",
            "sk-ant-oat01-disabled",
            "2020-01-01T00:00:00Z",
            true,
            None,
        );
        write_claude_oauth_file(
            &auth_dir,
            "jamie@mahobrowser.com",
            "sk-ant-oat01-active",
            "2020-01-01T00:00:00Z",
            false,
            None,
        );

        let helper = write_executable_script(
            temp.path(),
            "fail.sh",
            "#!/bin/sh\necho 'simulated failure' >&2\nexit 1\n",
        );

        let config = crate::config::GatewayConfig {
            auth_dir,
            config_path: temp.path().join("config.yaml"),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(&config).unwrap());
        state.claude_auto_reauth.set_config(ClaudeAutoReauthConfig {
            command: vec![helper.to_string_lossy().to_string()],
            timeout: Duration::from_secs(10),
            cooldown: Duration::ZERO,
            rate_limit_cooldown: Duration::from_secs(60),
            max_daily_attempts: 2,
            max_concurrency: 1,
            auth_url_override: None,
            token_url_override: None,
            local_gateway_url: None,
        });

        let members = state.pool.load().members.clone();
        let disabled = members
            .iter()
            .find(|m| m.email().as_deref() == Some("riley@mahobrowser.com"))
            .unwrap()
            .clone();
        let active = members
            .iter()
            .find(|m| m.email().as_deref() == Some("jamie@mahobrowser.com"))
            .unwrap()
            .clone();

        assert_eq!(disabled.health(), Health::Disabled);
        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &disabled, "quota_refresh"),
            TriggerOutcome::Ineligible
        );

        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &active, "quota_refresh"),
            TriggerOutcome::Triggered
        );
        state.claude_auto_reauth.wait_idle().await;

        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &active, "quota_refresh"),
            TriggerOutcome::Triggered
        );
        state.claude_auto_reauth.wait_idle().await;

        assert_eq!(
            state
                .claude_auto_reauth
                .trigger_with_arc(&state, &active, "quota_refresh"),
            TriggerOutcome::DailyLimitReached
        );
    }
}
