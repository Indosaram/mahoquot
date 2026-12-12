#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod bootstrap;
mod cli_config;
mod codex_launcher;
mod connection;
#[cfg(test)]
mod external_url_tests;
mod gateway_process;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(target_os = "macos")]
mod native_input_probe;
#[cfg(test)]
mod native_reservation_tests;
mod notch;
mod notch_settings;
mod oauth_callback;
mod os_integration;
mod platform;
mod secrets;
mod self_certification;
mod stats;
mod tray;
#[cfg(test)]
mod tray_tests;
mod tunnel;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use stats::{build_view, fetch_stats, MonitorView};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    App, AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, Runtime, WebviewWindow,
};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;

const MAIN_WINDOW_LABEL: &str = "main";
const NOTCH_WINDOW_LABEL: &str = "notch";
const TRAY_ID: &str = "mahoquot";
const TRAY_PANEL_LABEL: &str = "traypanel";
const PANEL_WIDTH_LOGICAL: f64 = 340.0;
const GATEWAY_PORT: u16 = tray::GATEWAY_PORT;

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const GATEWAY_READY_TIMEOUT: Duration = Duration::from_secs(5);
const GATEWAY_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// How many trailing gateway stderr lines the console may show after a failed
/// start. The child prints its fatal configuration errors only there, so
/// without a tail the console can say nothing beyond "stopped".
const GATEWAY_STDERR_TAIL_LINES: usize = 40;

/// A gateway outage nothing will recover from on its own.
///
/// Only terminal states are recorded: the watchdog having given up, or a start
/// that could not even begin. Transient crash-and-respawn is left alone so the
/// console never reports an outage the app is already fixing. The overwhelming
/// cause is a `config.yaml` the gateway refuses to load, so the child's own
/// words are kept verbatim for the console to show.
#[derive(Clone, Debug, serde::Serialize)]
struct GatewayFailure {
    /// One-line headline: the gateway's own error when it printed one.
    reason: String,
    /// Trailing stderr of the failed child; empty when it never ran.
    detail: String,
    /// The config the gateway rejected, so the repair editor and the user agree
    /// on which file is at fault.
    config_path: String,
    at_ms: u64,
}

#[derive(Clone, Default)]
struct GatewayProcess {
    pid: std::sync::Arc<std::sync::atomic::AtomicI32>,
    transitions: std::sync::Arc<std::sync::Mutex<()>>,
    lifecycle: std::sync::Arc<std::sync::Mutex<Option<GatewayWatchdog>>>,
    /// Write end of the owned gateway's stdin pipe; closing it signals parent
    /// death to a gateway launched with `MAHOQUOT_EXIT_ON_STDIN_EOF=1`.
    stdin_guard: std::sync::Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>,
    /// Last actionable start failure, or `None` while the gateway is healthy.
    last_failure: std::sync::Arc<std::sync::Mutex<Option<GatewayFailure>>>,
    /// Rolling stderr tail of the live child, drained into `last_failure`.
    stderr_tail: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    #[cfg(test)]
    backoff_observer: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<i32>>>>,
}

struct GatewayWatchdog {
    gate: std::sync::Arc<gateway_process::SpawnGate>,
    finished: std::sync::mpsc::Receiver<()>,
}

#[derive(Default)]
struct NativeStateObserver(std::sync::Mutex<os_integration::StateObserver>);

#[derive(Clone, Copy)]
struct StartupContext {
    login_start: bool,
}

impl GatewayProcess {
    fn pid(&self) -> i32 {
        self.pid.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn failure(&self) -> Option<GatewayFailure> {
        self.last_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn clear_failure(&self) {
        *self
            .last_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn set_stdin_guard(&self, stdin: Option<std::process::ChildStdin>) {
        *self
            .stdin_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = stdin;
    }

    fn clear_stdin_guard(&self) {
        self.set_stdin_guard(None);
    }

    /// Drops the previous child's output so a tail never outlives its process.
    fn reset_stderr_tail(&self) {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn push_stderr_line(&self, line: String) {
        let mut lines = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if lines.len() >= GATEWAY_STDERR_TAIL_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn stderr_tail_text(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Records a failure that happened before any child ran, so there is no
    /// stderr to quote and `reason` is the whole story.
    fn record_failure(&self, reason: impl Into<String>) {
        self.store_failure(reason.into(), String::new());
    }

    /// Records a failure of a child that did run: its own last error becomes the
    /// headline, and `fallback` covers a process that died without a word.
    fn record_child_failure(&self, fallback: impl Into<String>) {
        let detail = self.stderr_tail_text();
        let reason = gateway_process::failure_headline(&detail).unwrap_or_else(|| fallback.into());
        self.store_failure(reason, detail);
    }

    fn store_failure(&self, reason: String, detail: String) {
        tracing::error!(%reason, "gateway unavailable");
        let failure = GatewayFailure {
            reason,
            detail,
            config_path: gateway_config_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_millis() as u64)
                .unwrap_or_default(),
        };
        *self
            .last_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(failure);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayTargetPolicy {
    ManageLocal,
    UseConfigured,
}

fn gateway_target_policy(base_url: &str) -> GatewayTargetPolicy {
    gateway_target_policy_with_qa(
        base_url,
        std::env::var_os("MAHOQUOT_QA_LOOPBACK_ONLY").is_some(),
    )
}

fn gateway_target_policy_with_qa(base_url: &str, qa_loopback: bool) -> GatewayTargetPolicy {
    if is_owned_gateway_url(base_url) {
        return GatewayTargetPolicy::ManageLocal;
    }
    if qa_loopback {
        if let Ok(url) = url::Url::parse(base_url) {
            if matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
                return GatewayTargetPolicy::ManageLocal;
            }
        }
    }
    GatewayTargetPolicy::UseConfigured
}

/// The app owns the gateway it binds on its own loopback port, whichever
/// spelling of loopback the operator stored (`localhost` and `127.0.0.1` are
/// the same machine). Comparing the raw string treated a `localhost` setting
/// as an external gateway, so the app never spawned the one it owns.
fn is_owned_gateway_url(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    if url.port_or_known_default() != Some(GATEWAY_PORT) {
        return false;
    }
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

fn target_gateway_port(base_url: &str) -> u16 {
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.port())
        .unwrap_or(GATEWAY_PORT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReclaimListenerPolicy {
    Terminate,
    Skip,
}

fn reclaim_listener_policy(
    listener_executable: &std::path::Path,
    own_gateway_binary: &std::path::Path,
) -> ReclaimListenerPolicy {
    if listener_executable == own_gateway_binary {
        ReclaimListenerPolicy::Terminate
    } else {
        ReclaimListenerPolicy::Skip
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopSignal {
    Terminate,
    Kill,
}

fn stop_signal_order() -> [StopSignal; 2] {
    [StopSignal::Terminate, StopSignal::Kill]
}

#[cfg(unix)]
impl StopSignal {
    fn raw(self) -> i32 {
        match self {
            Self::Terminate => 15,
            Self::Kill => 9,
        }
    }
}

/// Mirrors the owned child's PID for signals and process exit, which can bypass
/// `RunEvent::ExitRequested` and otherwise strand the gateway's port.
static GATEWAY_CHILD_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static ACTIVE_CODEX_PIDS: [std::sync::atomic::AtomicU32; 32] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 32];
static ATEXIT_REGISTERED: std::sync::Once = std::sync::Once::new();

pub(crate) fn register_codex_pid(pid: u32) {
    if pid <= 1 {
        return;
    }
    for slot in &ACTIVE_CODEX_PIDS {
        if slot
            .compare_exchange(
                0,
                pid,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            return;
        }
    }
    tracing::warn!(
        pid,
        "active codex PID table is full; signal guard will not track this child"
    );
}

pub(crate) fn unregister_codex_pid(pid: u32) {
    if pid <= 1 {
        return;
    }
    for slot in &ACTIVE_CODEX_PIDS {
        let _ = slot.compare_exchange(
            pid,
            0,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        );
    }
}

extern "C" fn terminate_gateway_on_exit() {
    tunnel::terminate_tunnel_on_signal();
    for slot in &ACTIVE_CODEX_PIDS {
        let pid = slot.swap(0, std::sync::atomic::Ordering::SeqCst);
        let Ok(raw_pid) = i32::try_from(pid) else {
            continue;
        };
        if raw_pid > 1 {
            #[cfg(unix)]
            unsafe {
                libc_kill(raw_pid, StopSignal::Terminate.raw());
            }
            #[cfg(windows)]
            terminate_process_windows_raw(raw_pid);
        }
    }
    let pid = GATEWAY_CHILD_PID.swap(0, std::sync::atomic::Ordering::SeqCst);
    if pid > 0 {
        #[cfg(unix)]
        unsafe {
            libc_kill(pid, StopSignal::Terminate.raw());
        }
        #[cfg(windows)]
        terminate_process_windows_raw(pid);
    }
}

extern "C" fn terminate_gateway_on_signal(signal: i32) {
    terminate_gateway_on_exit();
    unsafe {
        signal_raw(signal, 0);
        raise_raw(signal);
    }
}

#[cfg(unix)]
extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(target_os = "linux")]
extern "C" {
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn getppid() -> i32;
}

#[cfg(target_os = "linux")]
fn spawn_with_pdeathsig_on_current_thread(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGKILL: usize = 9;

    let parent_pid = std::process::id() as i32;
    // SAFETY: `pre_exec` runs after fork and before exec; the closure invokes
    // only async-signal-safe syscalls (`prctl`, `getppid`) with no heap
    // allocation or locking.
    unsafe {
        command.pre_exec(move || {
            // SAFETY: `PR_SET_PDEATHSIG` with `SIGKILL` is a valid Linux prctl call.
            if unsafe { prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `getppid` is always safe and async-signal-safe.
            if unsafe { getppid() } != parent_pid {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Spawns a child process on Linux with `PR_SET_PDEATHSIG(SIGKILL)` from a
/// single permanent spawner thread.
///
/// Linux binds `PR_SET_PDEATHSIG` to the spawning thread, so routing spawns
/// through one permanent thread ties parent-death delivery to `monitor-ui`
/// process exit instead of Tokio blocking-worker retirement.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_with_pdeathsig(
    cmd: std::process::Command,
) -> std::io::Result<std::process::Child> {
    use std::sync::{mpsc, Mutex, OnceLock};

    type SpawnJob = (
        std::process::Command,
        mpsc::Sender<std::io::Result<std::process::Child>>,
    );
    static SPAWNER: OnceLock<Mutex<mpsc::Sender<SpawnJob>>> = OnceLock::new();

    let tx = SPAWNER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<SpawnJob>();
            let _ = std::thread::Builder::new()
                .name("linux-child-spawner".into())
                .spawn(move || {
                    while let Ok((mut command, reply)) = rx.recv() {
                        let _ = reply.send(spawn_with_pdeathsig_on_current_thread(&mut command));
                    }
                });
            Mutex::new(tx)
        })
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    let (reply_tx, reply_rx) = mpsc::channel();
    match tx.send((cmd, reply_tx)) {
        Ok(()) => reply_rx.recv().unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "linux child spawner thread exited unexpectedly",
            ))
        }),
        Err(mpsc::SendError((mut cmd, _))) => spawn_with_pdeathsig_on_current_thread(&mut cmd),
    }
}

// signal/raise exist in both libc and the Windows msvcrt; only kill is
// POSIX-only.
extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
    #[link_name = "signal"]
    fn signal_raw(sig: i32, handler: usize) -> usize;
    #[link_name = "raise"]
    fn raise_raw(sig: i32) -> i32;
}

#[cfg(windows)]
const PROCESS_TERMINATE: u32 = 0x0001;
#[cfg(windows)]
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
#[cfg(windows)]
const WAIT_TIMEOUT: u32 = 258;

#[cfg(windows)]
extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: i32, pid: u32) -> isize;
    fn TerminateProcess(handle: isize, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn CloseHandle(handle: isize) -> i32;
}

fn install_gateway_signal_guard() {
    ATEXIT_REGISTERED.call_once(|| unsafe {
        atexit(terminate_gateway_on_exit);
    });
    unsafe {
        let handler = terminate_gateway_on_signal as *const () as usize;
        signal_raw(15, handler);
        signal_raw(2, handler);
        #[cfg(unix)]
        signal_raw(1, handler);
    }
}

/// Shared source of truth for the notch's expanded state: the native hover
/// watcher and the `expand_notch`/`collapse_notch` commands both read and
/// write it, so neither can disagree with the other about the window's size.
struct NotchHoverState {
    expanded: std::sync::Arc<std::sync::atomic::AtomicBool>,
    collapse_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(target_os = "macos")]
    last_hit_test_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(target_os = "macos")]
    last_cursor: std::sync::Arc<std::sync::Mutex<Option<(i32, i32)>>>,
    /// Monotonic stamp on forwarded wheel deltas. The webview dedupes on it,
    /// so two identical deltas in a row must not collapse into one.
    #[cfg(target_os = "macos")]
    scroll_seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(target_os = "macos")]
    scroll_throttle: std::sync::Arc<std::sync::Mutex<(u64, f64, bool)>>,
}

#[cfg(target_os = "macos")]
impl NotchHoverState {
    fn clear_scroll_throttle(&self) {
        let mut throttle = self
            .scroll_throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        throttle.0 = 0;
        throttle.1 = 0.0;
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum GatewayLifecycleStatus {
    Running,
    Stopped,
}

fn gateway_listening_port(port: u16) -> bool {
    std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
}

#[allow(dead_code)]
fn gateway_listening() -> bool {
    gateway_listening_port(GATEWAY_PORT)
}

fn notification_service_status<R: Runtime>(
    app: &AppHandle<R>,
) -> os_integration::NotificationServiceStatus {
    match app.notification().permission_state() {
        Ok(tauri::plugin::PermissionState::Denied) => {
            os_integration::NotificationServiceStatus::PermissionDenied
        }
        Ok(_) => os_integration::NotificationServiceStatus::Available,
        Err(error) => {
            tracing::warn!(%error, "native notification service unavailable");
            os_integration::NotificationServiceStatus::ServiceUnavailable
        }
    }
}

fn emit_observed_state<R: Runtime>(app: &AppHandle<R>, state: os_integration::ObservedState) {
    let observer = app.state::<NativeStateObserver>();
    let event = match observer.0.lock() {
        Ok(mut observer) => observer.observe(state),
        Err(_) => {
            tracing::error!("native state observer lock is poisoned");
            None
        }
    };
    let Some(event) = event else {
        return;
    };
    if notification_service_status(app) != os_integration::NotificationServiceStatus::Available {
        return;
    }
    if let Err(error) = app
        .notification()
        .builder()
        .title(event.title)
        .body(event.body)
        .show()
    {
        tracing::error!(
            category = event.category.as_str(),
            %error,
            "failed to show native notification"
        );
    }
}

fn clear_observed_state<R: Runtime>(app: &AppHandle<R>, state: &os_integration::ObservedState) {
    let observer = app.state::<NativeStateObserver>();
    if let Ok(mut observer) = observer.0.lock() {
        observer.clear(state);
    };
}

fn observe_monitor_view<R: Runtime>(app: &AppHandle<R>, view: &MonitorView) {
    let isolated = view.accounts.iter().find(|account| {
        account.status == "failed"
            && account
                .last_error
                .as_deref()
                .is_some_and(|detail| detail.to_ascii_lowercase().contains("auth"))
    });
    if let Some(account) = isolated {
        emit_observed_state(
            app,
            os_integration::ObservedState::AuthIsolated {
                account: account.id.clone(),
            },
        );
    } else {
        clear_observed_state(
            app,
            &os_integration::ObservedState::AuthIsolated {
                account: String::new(),
            },
        );
    }
}

fn observe_scheduler_status<R: Runtime>(app: &AppHandle<R>, status: &serde_json::Value) {
    let exhausted = status
        .get("selected")
        .is_some_and(serde_json::Value::is_null)
        && status
            .get("accounts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|accounts| !accounts.is_empty());
    let state = os_integration::ObservedState::SchedulerAllExhausted;
    if exhausted {
        emit_observed_state(app, state);
    } else {
        clear_observed_state(app, &state);
    }
}

fn start_native_state_observer<R: Runtime>(app: AppHandle<R>) {
    const BASE_INTERVAL: Duration = Duration::from_secs(30);
    const MAX_INTERVAL: Duration = Duration::from_secs(300);
    let config = app.state::<Config>();
    let base_url = config.base_url.clone();
    let api_key = config.management_key.clone();
    let client = config.client.clone();
    tauri::async_runtime::spawn(async move {
        let mut backoff = BASE_INTERVAL;
        loop {
            let mut succeeded = false;
            if let Ok(raw) = fetch_stats(&client, &base_url, &api_key).await {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or(0);
                observe_monitor_view(&app, &build_view(&raw, now_ms));
                succeeded = true;
            }
            let get_management = |path: &str| {
                client
                    .get(format!(
                        "{}/v0/management/{path}",
                        base_url.trim_end_matches('/')
                    ))
                    .bearer_auth(&api_key)
            };
            if let Ok(response) = get_management("scheduler/status").send().await {
                if response.status().is_success() {
                    if let Ok(status) = response.json::<serde_json::Value>().await {
                        observe_scheduler_status(&app, &status);
                        succeeded = true;
                    }
                }
            }
            let delay = if succeeded {
                backoff = BASE_INTERVAL;
                BASE_INTERVAL
            } else {
                let current = backoff;
                backoff = backoff.saturating_mul(2).min(MAX_INTERVAL);
                current
            };
            tokio::time::sleep(delay).await;
        }
    });
}

fn wait_until(timeout: Duration, mut finished: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if finished() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(PROCESS_POLL_INTERVAL.min(deadline - now));
    }
}

#[cfg(unix)]
fn process_is_running(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let result = unsafe { libc_kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(3)
}

/// Windows has no POSIX signals: "is running" probes the process handle and
/// any stop signal degrades to TerminateProcess, which is the only
/// termination mechanism the OS offers an external process.
#[cfg(windows)]
fn process_is_running(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle == 0 {
            return false;
        }
        let state = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        state == WAIT_TIMEOUT
    }
}

#[cfg(windows)]
fn terminate_process_windows_raw(pid: i32) {
    if pid <= 1 {
        return;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
        if handle != 0 {
            let _ = TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(windows)]
fn signal_process_windows(pid: i32) -> Result<(), String> {
    if pid <= 1 {
        return Err("refusing to signal pid {pid}".replace("{pid}", &pid.to_string()));
    }
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
        if handle == 0 {
            return Err(format!("failed to open gateway pid={pid} for termination"));
        }
        let ok = TerminateProcess(handle, 1);
        CloseHandle(handle);
        if ok == 0 {
            return Err(format!("failed to terminate gateway pid={pid}"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn signal_process(pid: i32, signal: StopSignal) -> Result<(), String> {
    if unsafe { libc_kill(pid, signal.raw()) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(3) {
        Ok(())
    } else {
        Err(format!(
            "failed to send signal {} to gateway pid={pid}: {error}",
            signal.raw()
        ))
    }
}

#[cfg(windows)]
fn signal_process(pid: i32, _signal: StopSignal) -> Result<(), String> {
    signal_process_windows(pid)
}

fn terminate_process(
    pid: i32,
    timeout: Duration,
    mut stopped: impl FnMut() -> bool,
) -> Result<(), String> {
    for signal in stop_signal_order() {
        signal_process(pid, signal)?;
        if wait_until(timeout, &mut stopped) {
            return Ok(());
        }
    }
    Err(format!("gateway pid={pid} did not exit after SIGKILL"))
}

#[cfg(not(windows))]
fn listener_pids_for(port: u16) -> Vec<i32> {
    let Ok(output) = std::process::Command::new("lsof")
        .args(["-tnP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 1)
        .collect()
}

#[cfg(windows)]
fn listener_pids_for(port: u16) -> Vec<i32> {
    let Ok(output) = std::process::Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    windows_listener_pids(&String::from_utf8_lossy(&output.stdout), port)
}

#[cfg(any(windows, test))]
fn windows_listener_pids(output: &str, port: u16) -> Vec<i32> {
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() != 5 || fields[0] != "TCP" || fields[3] != "LISTENING" {
                return None;
            }
            let (address, local_port) = fields[1].rsplit_once(':')?;
            if local_port.parse::<u16>().ok()? != port
                || !matches!(address, "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]")
            {
                return None;
            }
            fields[4].parse::<i32>().ok().filter(|pid| *pid > 1)
        })
        .collect()
}

#[allow(dead_code)]
fn listener_pids() -> Vec<i32> {
    listener_pids_for(GATEWAY_PORT)
}

#[cfg(not(windows))]
fn listener_executable_path(pid: i32) -> Option<std::path::PathBuf> {
    let output = std::process::Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "txt", "-Fn"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(std::path::PathBuf::from)
}

#[cfg(windows)]
fn listener_executable_path(pid: i32) -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, WIN32_ERROR},
            System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    };

    if pid <= 1 {
        return None;
    }
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid as u32) }.ok()?;
    let mut capacity: usize = 1024;
    let mut result = None;
    while capacity <= 32768 {
        let mut buf = vec![0u16; capacity];
        let mut len = buf.len() as u32;
        match unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        } {
            Ok(()) => {
                if let Some(slice) = buf.get(..len as usize) {
                    if !slice.is_empty() {
                        result = Some(std::path::PathBuf::from(OsString::from_wide(slice)));
                    }
                }
                break;
            }
            Err(error) if WIN32_ERROR::from_error(&error) == Some(ERROR_INSUFFICIENT_BUFFER) => {
                capacity *= 2;
            }
            Err(_) => break,
        }
    }
    let _ = unsafe { CloseHandle(handle) };
    result
}

fn gateway_binary_launchable(path: &std::path::Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Frees the gateway port only when the listener is an orphan of the exact
/// gateway binary this app is about to launch. Foreign listeners are never
/// signalled.
fn reclaim_gateway_port_on(port: u16, own_gateway_binary: &std::path::Path) -> bool {
    for pid in listener_pids_for(port) {
        let Some(listener_binary) = listener_executable_path(pid) else {
            tracing::warn!(
                pid,
                "skipping gateway port listener with unknown executable"
            );
            continue;
        };
        let listener_binary = std::fs::canonicalize(&listener_binary).unwrap_or(listener_binary);
        if reclaim_listener_policy(&listener_binary, own_gateway_binary)
            == ReclaimListenerPolicy::Skip
        {
            tracing::warn!(
                pid,
                executable = %listener_binary.display(),
                "skipping foreign gateway port listener"
            );
            continue;
        }
        tracing::info!(pid, "reclaiming gateway port from orphan");
        if let Err(error) =
            terminate_process(pid, GATEWAY_STOP_TIMEOUT, || !process_is_running(pid))
        {
            tracing::error!(pid, %error, "failed to reclaim gateway port");
        }
    }
    !gateway_listening_port(port)
}

#[allow(dead_code)]
fn reclaim_gateway_port(own_gateway_binary: &std::path::Path) -> bool {
    reclaim_gateway_port_on(GATEWAY_PORT, own_gateway_binary)
}

fn clear_gateway_pid(process_pid: &std::sync::atomic::AtomicI32, pid: i32) {
    let _ = process_pid.compare_exchange(
        pid,
        0,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
    let _ = GATEWAY_CHILD_PID.compare_exchange(
        pid,
        0,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
}

/// Spawn the gateway binary once, returning its pid. The child-wait thread is
/// a watchdog: if the gateway exits before its generation is cancelled, it
/// respawns automatically with exponential backoff.
fn spawn_gateway(process: &GatewayProcess, base_url: &str, provision_key: bool) -> Option<i32> {
    let _transition = process
        .transitions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    spawn_gateway_locked(process, base_url, provision_key)
}

fn spawn_gateway_locked(
    process: &GatewayProcess,
    base_url: &str,
    provision_key: bool,
) -> Option<i32> {
    if let Err(error) = stop_owned_gateway_locked(process, None) {
        process.record_failure(error);
        return None;
    }
    if gateway_target_policy(base_url) == GatewayTargetPolicy::UseConfigured {
        return None;
    }
    let port = target_gateway_port(base_url);
    // A new attempt supersedes the previous verdict; every path below either
    // records a fresh failure or leaves the slot empty for a healthy start.
    process.clear_failure();
    let exe = std::env::current_exe().ok();
    let Some(bin) =
        tray::resolve_gateway_binary(std::env::var("MAHOQUOT_GATEWAY_BIN").ok(), exe.as_deref())
    else {
        process.record_failure("Could not work out where the mahoquot-gateway binary lives.");
        return None;
    };
    if !gateway_binary_launchable(&bin) {
        tracing::error!(path = %bin.display(), "gateway binary unavailable");
        process.record_failure(format!(
            "Gateway binary is missing or not executable: {}",
            bin.display()
        ));
        return None;
    }
    let own_gateway_binary = std::fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
    if let Err(error) = require_gateway_port(port, &own_gateway_binary) {
        process.record_failure(error);
        return None;
    }

    let home = match tray::current_home() {
        Ok(home) => home,
        Err(error) => {
            tracing::error!(%error, "cannot resolve gateway auth directory");
            process.record_failure(format!(
                "Cannot resolve the gateway auth directory: {error}"
            ));
            return None;
        }
    };
    let auth_dir = tray::default_auth_dir(home);

    if provision_key {
        let general_store = match secrets::PlainFileBackend::new() {
            Ok(backend) => secrets::SecretStore::new(backend),
            Err(error) => {
                process.record_failure(error);
                return None;
            }
        };
        if let Err(error) = gateway_process::provision_management_key_from_profiles(
            &secrets::SecretStore::new(secrets::KeyringBackend),
            &general_store,
            &auth_dir.join("config.yaml"),
            base_url,
        ) {
            process.record_failure(format!("Management key migration failed: {error}"));
            return None;
        }
    }

    spawn_gateway_child(process, &bin, &auth_dir, port)
}

/// Starts the gateway with stderr piped into `process`'s rolling tail.
///
/// The child's fatal errors exist only on that stream, and a pipe nobody reads
/// eventually blocks the writer, so the returned reader thread drains it and
/// tees every line into the app's own log.
fn launch_gateway_process(
    bin: &std::path::Path,
    auth_dir: &std::path::Path,
    process: &GatewayProcess,
    port: u16,
) -> std::io::Result<(std::process::Child, Option<std::thread::JoinHandle<()>>)> {
    process.reset_stderr_tail();
    let mut cmd = std::process::Command::new(bin);
    cmd.env("AUTH_DIR", auth_dir)
        .env("GATEWAY_PORT", port.to_string())
        .env("MAHOQUOT_EXIT_ON_STDIN_EOF", "1")
        .args(["--port", &port.to_string()])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(target_os = "linux")]
    let mut child = spawn_with_pdeathsig(cmd)?;
    #[cfg(not(target_os = "linux"))]
    let mut child = cmd.spawn()?;
    process.set_stdin_guard(child.stdin.take());
    #[cfg(target_os = "macos")]
    native_input_probe::lifecycle(child.id() as i32, "spawned");
    let reader = child.stderr.take().map(|stderr| {
        let sink = process.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;
            let mut reader = std::io::BufReader::new(stderr);
            let mut buf = Vec::new();
            let emit = |raw: &mut Vec<u8>| {
                if raw.last() == Some(&b'\r') {
                    raw.pop();
                }
                let line = String::from_utf8_lossy(raw).into_owned();
                raw.clear();
                tracing::info!(target: "mahoquot_gateway_child", "{line}");
                sink.push_stderr_line(line);
            };
            loop {
                let available = match reader.fill_buf() {
                    Ok([]) => break,
                    Ok(chunk) => chunk,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let newline_pos = available.iter().position(|&byte| byte == b'\n');
                let slice = match newline_pos {
                    Some(pos) => &available[..pos],
                    None => available,
                };
                let remaining = MAX_STDERR_LINE_BYTES.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&slice[..slice.len().min(remaining)]);
                }
                let consumed = match newline_pos {
                    Some(pos) => pos + 1,
                    None => available.len(),
                };
                reader.consume(consumed);
                if newline_pos.is_some() {
                    emit(&mut buf);
                }
            }
            if !buf.is_empty() {
                emit(&mut buf);
            }
        })
    });
    Ok((child, reader))
}

/// Inner spawn that starts the binary and installs the watchdog thread.
fn spawn_gateway_child(
    process: &GatewayProcess,
    bin: &std::path::Path,
    auth_dir: &std::path::Path,
    port: u16,
) -> Option<i32> {
    match launch_gateway_process(bin, auth_dir, process, port) {
        Ok((child, stderr_reader)) => {
            let pid = child.id() as i32;
            tracing::info!(pid, "mahoquot-gateway spawned");
            process.pid.store(pid, std::sync::atomic::Ordering::SeqCst);
            GATEWAY_CHILD_PID.store(pid, std::sync::atomic::Ordering::SeqCst);
            install_gateway_signal_guard();

            let watchdog_process = process.clone();
            let bin = bin.to_path_buf();
            let auth_dir = auth_dir.to_path_buf();
            let gate = std::sync::Arc::new(gateway_process::SpawnGate::default());
            let watchdog_gate = gate.clone();
            let (finished_tx, finished) = std::sync::mpsc::channel();
            *process.lifecycle.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(GatewayWatchdog { gate, finished });
            std::thread::spawn(move || {
                gateway_watchdog_loop(
                    child,
                    stderr_reader,
                    pid,
                    watchdog_process,
                    WatchdogSpec {
                        bin,
                        auth_dir,
                        port,
                        gate: watchdog_gate,
                    },
                );
                if let Err(error) = finished_tx.send(()) {
                    tracing::debug!(%error, "gateway watchdog completion receiver closed");
                }
            });
            Some(pid)
        }
        Err(error) => {
            tracing::error!(%error, "failed to spawn mahoquot-gateway");
            process.record_failure(format!("Could not start the gateway process: {error}"));
            None
        }
    }
}

/// Everything a respawn needs: the launch inputs plus the gate that tells the
/// watchdog whether a stop was intentional.
struct WatchdogSpec {
    bin: std::path::PathBuf,
    auth_dir: std::path::PathBuf,
    port: u16,
    gate: std::sync::Arc<gateway_process::SpawnGate>,
}

/// Watchdog loop: waits for the gateway to exit, and respawns it unless the
/// stop was intentional or the backoff policy gives up.
fn gateway_watchdog_loop(
    mut child: std::process::Child,
    mut stderr_reader: Option<std::thread::JoinHandle<()>>,
    mut pid: i32,
    process: GatewayProcess,
    spec: WatchdogSpec,
) {
    let WatchdogSpec {
        bin,
        auth_dir,
        port,
        gate,
    } = spec;
    let mut policy = gateway_process::RespawnPolicy::new();

    loop {
        let spawn_time = std::time::Instant::now();
        let result = child.wait();
        #[cfg(target_os = "macos")]
        native_input_probe::lifecycle(
            pid,
            if result.is_ok() {
                "reaped"
            } else {
                "wait-error"
            },
        );
        let uptime = spawn_time.elapsed();
        clear_gateway_pid(&process.pid, pid);
        process.clear_stdin_guard();
        // The reader ends at pipe EOF, which the exit above guarantees. Joining
        // it before the tail is read keeps the fatal last line from racing us.
        if let Some(reader) = stderr_reader.take() {
            let _ = reader.join();
        }

        match &result {
            Ok(status) => tracing::info!(pid, %status, ?uptime, "mahoquot-gateway exited"),
            Err(error) => {
                tracing::error!(pid, %error, "failed to harvest mahoquot-gateway");
            }
        }

        // If stop was deliberate (user clicked stop, app is exiting, or
        // restart_gateway killed the old process), do not respawn.
        if gate.run(|| ()).is_none() {
            tracing::info!("gateway stop was intentional; watchdog exiting");
            return;
        }

        // Gateway exited unexpectedly — consult the backoff policy.
        let decision = policy.record_exit(uptime);
        match decision {
            gateway_process::RespawnDecision::Respawn { delay } => {
                #[cfg(test)]
                let delay =
                    if let Some(observer) = process.backoff_observer.lock().unwrap().as_ref() {
                        observer.send(pid).unwrap();
                        Duration::from_secs(60)
                    } else {
                        delay
                    };
                tracing::warn!(
                    ?delay,
                    consecutive_failures = policy.consecutive_failures(),
                    "gateway exited unexpectedly; respawning after backoff"
                );
                if !gate.wait(delay) {
                    tracing::info!("gateway stop intended during backoff; watchdog exiting");
                    return;
                }

                let Some(launched) = gate.run(|| {
                    let launched = launch_gateway_process(&bin, &auth_dir, &process, port)?;
                    let next_pid = launched.0.id() as i32;
                    process
                        .pid
                        .store(next_pid, std::sync::atomic::Ordering::SeqCst);
                    GATEWAY_CHILD_PID.store(next_pid, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, std::io::Error>(launched)
                }) else {
                    return;
                };
                match launched {
                    Ok((new_child, new_reader)) => {
                        pid = new_child.id() as i32;
                        tracing::info!(pid, "mahoquot-gateway respawned");
                        install_gateway_signal_guard();
                        child = new_child;
                        stderr_reader = new_reader;
                        // Continue the loop to wait on the new child.
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to respawn mahoquot-gateway; watchdog exiting");
                        process.record_failure(format!(
                            "Could not restart the gateway process: {error}"
                        ));
                        return;
                    }
                }
            }
            gateway_process::RespawnDecision::GiveUp => {
                tracing::error!(
                    consecutive_failures = policy.consecutive_failures(),
                    "gateway crashed too many times in quick succession; giving up"
                );
                // Nothing retries after this, so the console is the only place
                // left that can tell the user why and let them fix it.
                process.record_child_failure(format!(
                    "The gateway exited {} times in a row immediately after starting.",
                    policy.consecutive_failures()
                ));
                return;
            }
        }
    }
}

fn wait_for_gateway_ready_port(process: &GatewayProcess, port: u16) -> bool {
    let mut ready = false;
    wait_until(GATEWAY_READY_TIMEOUT, || {
        if owned_gateway_ready(process, port) {
            ready = true;
            true
        } else {
            process.pid() <= 1
        }
    });
    ready
}

#[allow(dead_code)]
fn wait_for_gateway_ready(process: &GatewayProcess) -> bool {
    wait_for_gateway_ready_port(process, GATEWAY_PORT)
}

fn request_gateway_shutdown(config: &Config) {
    let Ok(url) = reqwest::Url::parse(&config.base_url) else {
        return;
    };
    let Some(host) = url.host_str() else {
        return;
    };
    let addrs: &[std::net::IpAddr] = match host {
        "127.0.0.1" => &[std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
        "[::1]" | "::1" => &[std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)],
        "localhost" => &[
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ],
        _ => return,
    };
    let Some(port) = url.port_or_known_default() else {
        return;
    };
    let Some(mut stream) = addrs.iter().find_map(|&ip| {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::new(ip, port),
            Duration::from_millis(300),
        )
        .ok()
    }) else {
        return;
    };
    let host_header = match stream.peer_addr() {
        Ok(std::net::SocketAddr::V6(_)) => format!("[::1]:{port}"),
        _ => format!("127.0.0.1:{port}"),
    };
    let authorization = if config.management_key.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {}\r\n", config.management_key)
    };
    let request = format!(
        "POST /v0/management/shutdown HTTP/1.1\r\nHost: {host_header}\r\n{authorization}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = std::io::Write::write_all(&mut stream, request.as_bytes());
}

fn stop_owned_gateway(process: &GatewayProcess, config: Option<&Config>) -> Result<bool, String> {
    let _transition = process
        .transitions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    stop_owned_gateway_locked(process, config)
}

fn stop_owned_gateway_locked(
    process: &GatewayProcess,
    config: Option<&Config>,
) -> Result<bool, String> {
    let mut lifecycle = process.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(watchdog) = lifecycle.as_ref() {
        watchdog.gate.cancel();
    }
    let pid = process.pid();
    if pid > 1 {
        if let Some(config) = config {
            request_gateway_shutdown(config);
            wait_until(GATEWAY_STOP_TIMEOUT, || !process_is_running(pid));
        }
        process.clear_stdin_guard();
        if process_is_running(pid) {
            terminate_process(pid, GATEWAY_STOP_TIMEOUT, || {
                !process_is_running(pid) || process.pid() != pid
            })?;
        }
        clear_gateway_pid(&process.pid, pid);
    } else {
        process.clear_stdin_guard();
    }
    if let Some(watchdog) = lifecycle.as_ref() {
        match watchdog.finished.recv_timeout(GATEWAY_STOP_TIMEOUT) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
            Err(error) => return Err(format!("gateway watchdog did not finish: {error}")),
        }
    }
    *lifecycle = None;
    Ok(pid > 1)
}

#[tauri::command]
async fn native_settings_state(
    app: tauri::AppHandle,
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<os_integration::NativeSettingsState, String> {
    let login_start_enabled = app.autolaunch().is_enabled().unwrap_or(false);
    let is_running = gateway_available(&process, &config).await;
    Ok(
        os_integration::NativeSettingsState::new(is_running, notification_service_status(&app))
            .with_login_start(login_start_enabled)
            .with_notch_position(notch_anchor(&app)),
    )
}

#[tauri::command]
async fn set_login_start(
    app: tauri::AppHandle,
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
    enabled: bool,
) -> Result<os_integration::NativeSettingsState, String> {
    if enabled {
        app.autolaunch().enable()
    } else {
        app.autolaunch().disable()
    }
    .map_err(|error| error.to_string())?;
    let is_running = gateway_available(&process, &config).await;
    Ok(
        os_integration::NativeSettingsState::new(is_running, notification_service_status(&app))
            .with_login_start(enabled)
            .with_notch_position(notch_anchor(&app)),
    )
}

#[tauri::command]
async fn set_notch_position(
    app: tauri::AppHandle,
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
    anchor: notch::VerticalAnchor,
) -> Result<os_integration::NativeSettingsState, String> {
    let home = tray::current_home()?;
    notch_settings::save(
        &notch_settings::store_path(std::path::Path::new(&home)),
        anchor,
    )?;
    if let Some(state) = app.try_state::<NotchAnchorState>() {
        state.set(anchor);
    }
    if let Some(window) = app.get_webview_window(NOTCH_WINDOW_LABEL) {
        if let Err(error) = position_notch_window(&app, &window) {
            tracing::error!(%error, "failed to reposition notch after anchor change");
        }
    }
    let is_running = gateway_available(&process, &config).await;
    Ok(
        os_integration::NativeSettingsState::new(is_running, notification_service_status(&app))
            .with_login_start(app.autolaunch().is_enabled().unwrap_or(false))
            .with_notch_position(anchor),
    )
}

#[tauri::command]
async fn request_notification_permission(
    app: tauri::AppHandle,
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<os_integration::NativeSettingsState, String> {
    let status = match app.notification().request_permission() {
        Ok(tauri::plugin::PermissionState::Denied) => {
            os_integration::NotificationServiceStatus::PermissionDenied
        }
        Ok(_) => os_integration::NotificationServiceStatus::Available,
        Err(error) => {
            tracing::warn!(%error, "native notification permission request failed");
            os_integration::NotificationServiceStatus::ServiceUnavailable
        }
    };
    let is_running = gateway_available(&process, &config).await;
    Ok(os_integration::NativeSettingsState::new(is_running, status)
        .with_login_start(app.autolaunch().is_enabled().unwrap_or(false))
        .with_notch_position(notch_anchor(&app)))
}

#[derive(serde::Serialize)]
struct UpdateStatus {
    available: bool,
    version: Option<String>,
}

#[tauri::command]
async fn check_for_update(app: tauri::AppHandle) -> Result<UpdateStatus, String> {
    let update = app
        .updater()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?;
    Ok(UpdateStatus {
        available: update.is_some(),
        version: update.map(|item| item.version),
    })
}

#[tauri::command]
async fn install_update(
    app: tauri::AppHandle,
    gateway: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<(), String> {
    if gateway_target_policy(&config.base_url) != GatewayTargetPolicy::ManageLocal {
        return Err("updates require the desktop-owned local gateway profile".into());
    }
    let update = app
        .updater()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "no signed update is available".to_string())?;
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|error| error.to_string())?;
    let gateway = gateway.inner().clone();
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || stop_owned_gateway(&gateway, Some(&config)))
        .await
        .map_err(|error| error.to_string())??;
    update.install(bytes).map_err(|error| error.to_string())?;
    app.restart();
}

#[tauri::command]
async fn tunnel_status(app: tauri::AppHandle) -> Result<tunnel::TunnelStatus, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<tunnel::TunnelManager>().status())
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn download_cloudflared(
    manager: tauri::State<'_, tunnel::TunnelManager>,
) -> Result<tunnel::TunnelStatus, String> {
    tunnel::download_cloudflared(&tunnel::default_cloudflared_path()?).await?;
    Ok(manager.status())
}

#[tauri::command]
async fn start_tunnel(
    app: tauri::AppHandle,
    config: tauri::State<'_, Config>,
) -> Result<tunnel::TunnelStatus, String> {
    let base_url = config.base_url.clone();
    let task_app = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        task_app.state::<tunnel::TunnelManager>().start(&base_url)
    })
    .await
    .map_err(|error| error.to_string())?;
    match result {
        Ok(status) => {
            clear_observed_state(
                &app,
                &os_integration::ObservedState::TunnelFailed {
                    detail: String::new(),
                },
            );
            Ok(status)
        }
        Err(error) => {
            emit_observed_state(
                &app,
                os_integration::ObservedState::TunnelFailed {
                    detail: error.clone(),
                },
            );
            Err(error)
        }
    }
}

#[tauri::command]
async fn stop_tunnel(app: tauri::AppHandle) -> Result<tunnel::TunnelStatus, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<tunnel::TunnelManager>().stop())
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn list_codex_instances(
    launcher: tauri::State<'_, codex_launcher::CodexLauncher>,
    config: tauri::State<'_, Config>,
) -> Result<Vec<codex_launcher::CodexInstance>, String> {
    list_codex_instances_inner(&launcher, &config).await
}

async fn list_codex_instances_inner(
    launcher: &codex_launcher::CodexLauncher,
    config: &Config,
) -> Result<Vec<codex_launcher::CodexInstance>, String> {
    let _ = launcher.reap();
    let instances = launcher.instances();
    for instance_id in launcher.unreleased_crashed_ids() {
        if scheduler_reservation(
            config,
            reqwest::Method::DELETE,
            &format!("/v0/management/scheduler/reservations/{instance_id}"),
            None,
        )
        .await
        .is_ok()
        {
            launcher.mark_reservation_released(&instance_id);
        }
    }
    Ok(instances)
}

#[tauri::command]
async fn launch_codex_instance(
    app: tauri::AppHandle,
    config: tauri::State<'_, Config>,
    request: codex_launcher::CodexLaunchRequest,
) -> Result<codex_launcher::CodexInstance, String> {
    launch_codex_with(&config, request, move |req| async move {
        tauri::async_runtime::spawn_blocking(move || {
            app.state::<codex_launcher::CodexLauncher>()
                .launch(req)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?
    })
    .await
}

async fn launch_codex_with<F, Fut>(
    config: &Config,
    request: codex_launcher::CodexLaunchRequest,
    launch: F,
) -> Result<codex_launcher::CodexInstance, String>
where
    F: FnOnce(codex_launcher::CodexLaunchRequest) -> Fut,
    Fut: std::future::Future<Output = Result<codex_launcher::CodexInstance, String>>,
{
    codex_launcher::validate_instance_id(&request.instance_id)
        .map_err(|error| error.to_string())?;
    scheduler_reservation(
        config,
        reqwest::Method::POST,
        "/v0/management/scheduler/reservations",
        Some(serde_json::json!({ "instance_id": request.instance_id, "account_id": request.account_id })),
    )
    .await?;
    let instance_id = request.instance_id.clone();
    match launch(request).await {
        Ok(instance) => Ok(instance),
        Err(error) => {
            let _ = scheduler_reservation(
                config,
                reqwest::Method::DELETE,
                &format!("/v0/management/scheduler/reservations/{instance_id}"),
                None,
            )
            .await;
            Err(error)
        }
    }
}

#[cfg(test)]
async fn launch_codex_instance_inner(
    launcher: &codex_launcher::CodexLauncher,
    config: &Config,
    request: codex_launcher::CodexLaunchRequest,
) -> Result<codex_launcher::CodexInstance, String> {
    launch_codex_with(config, request, move |req| async move {
        launcher.launch(req).map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
async fn stop_codex_instance(
    app: tauri::AppHandle,
    config: tauri::State<'_, Config>,
    instance_id: String,
) -> Result<Vec<codex_launcher::CodexInstance>, String> {
    let stop_app = app.clone();
    stop_codex_with(
        &config,
        instance_id,
        move |id| async move {
            tauri::async_runtime::spawn_blocking(move || {
                stop_app
                    .state::<codex_launcher::CodexLauncher>()
                    .stop(&id)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())?
        },
        move || async move {
            tauri::async_runtime::spawn_blocking(move || {
                app.state::<codex_launcher::CodexLauncher>().instances()
            })
            .await
            .map_err(|error| error.to_string())
        },
    )
    .await
}

async fn stop_codex_with<S, SFut, L, LFut>(
    config: &Config,
    instance_id: String,
    stop: S,
    list: L,
) -> Result<Vec<codex_launcher::CodexInstance>, String>
where
    S: FnOnce(String) -> SFut,
    SFut: std::future::Future<Output = Result<(), String>>,
    L: FnOnce() -> LFut,
    LFut: std::future::Future<Output = Result<Vec<codex_launcher::CodexInstance>, String>>,
{
    codex_launcher::validate_instance_id(&instance_id).map_err(|error| error.to_string())?;
    stop(instance_id.clone()).await?;
    scheduler_reservation(
        config,
        reqwest::Method::DELETE,
        &format!("/v0/management/scheduler/reservations/{instance_id}"),
        None,
    )
    .await?;
    list().await
}

#[cfg(test)]
async fn stop_codex_instance_inner(
    launcher: &codex_launcher::CodexLauncher,
    config: &Config,
    instance_id: String,
) -> Result<Vec<codex_launcher::CodexInstance>, String> {
    stop_codex_with(
        config,
        instance_id,
        move |id| async move { launcher.stop(&id).map_err(|error| error.to_string()) },
        move || async move { Ok(launcher.instances()) },
    )
    .await
}

async fn scheduler_reservation(
    config: &Config,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<(), String> {
    let mut request = config
        .client
        .request(
            method,
            format!("{}{path}", config.base_url.trim_end_matches('/')),
        )
        .bearer_auth(&config.management_key);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if response.status().is_success() {
        Ok(())
    } else {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(format!("scheduler reservation failed ({status}): {body}"))
    }
}

/// The gateway's configuration file, owned by the app's auth directory.
fn gateway_config_path() -> Result<std::path::PathBuf, String> {
    Ok(tray::default_auth_dir(tray::current_home()?).join("config.yaml"))
}

#[tauri::command]
fn gateway_failure(process: tauri::State<'_, GatewayProcess>) -> Option<GatewayFailure> {
    process.failure()
}

/// Reads `config.yaml` straight off disk.
///
/// The console's other configuration editor goes through the gateway's
/// management API, which is unreachable precisely when a bad configuration has
/// stopped the gateway from starting. This path stays available.
#[tauri::command]
async fn read_gateway_config() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let path = gateway_config_path()?;
        std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Writes `config.yaml` after keeping a timestamped copy.
///
/// This is the recovery path for a file the gateway already rejected, so a
/// second bad edit must stay reversible; the backup path is returned for the
/// console to show.
#[tauri::command]
async fn write_gateway_config(contents: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if contents.trim().is_empty() {
            return Err("refusing to write an empty gateway configuration".to_string());
        }
        let path = gateway_config_path()?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_millis())
            .unwrap_or_default();
        let backup = path.with_file_name(format!("config.yaml.bak-{stamp}"));
        match std::fs::copy(&path, &backup) {
            Ok(_) => {}
            // A missing original is the first-write case, not a failure.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot back up {} to {}: {error}",
                    path.display(),
                    backup.display()
                ))
            }
        }
        use std::io::Write;
        static NEXT_CONFIG_TMP: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT_CONFIG_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = path.with_file_name(format!(".config-{}-{seq}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut file = options.open(&stage)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&stage, &path)
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&stage);
            return Err(format!("cannot write {}: {error}", path.display()));
        }
        tracing::info!(path = %path.display(), backup = %backup.display(), "gateway configuration rewritten from the console");
        Ok(backup.display().to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

fn owned_gateway_ready(process: &GatewayProcess, port: u16) -> bool {
    let pid = process.pid();
    #[cfg(target_os = "macos")]
    let qa_generation = native_input_probe::generation(pid);
    let mut listeners = Vec::new();
    let ready = pid > 1
        && process_is_running(pid)
        && {
            listeners = listener_pids_for(port);
            listeners.contains(&pid)
        }
        && gateway_listening_port(port)
        && process.pid() == pid;
    #[cfg(target_os = "macos")]
    if ready && listeners.iter().all(|owner| *owner == pid) {
        native_input_probe::lifecycle_for_generation(pid, "ready", qa_generation);
    }
    ready
}

fn require_gateway_port(port: u16, binary: &std::path::Path) -> Result<(), String> {
    if gateway_listening_port(port) && !reclaim_gateway_port_on(port, binary) {
        return Err(format!(
            "Port {port} is held by a process this app does not own, so it will not adopt it."
        ));
    }
    Ok(())
}

async fn configured_gateway_available(config: &Config) -> bool {
    match config
        .client
        .get(format!(
            "{}/admin/stats?history_minutes=0",
            config.base_url.trim_end_matches('/')
        ))
        .bearer_auth(&config.management_key)
        .timeout(GATEWAY_READY_TIMEOUT)
        .send()
        .await
    {
        Ok(mut response) if response.status().is_success() => {
            let _ = response.chunk().await;
            true
        }
        _ => false,
    }
}

#[tauri::command]
async fn gateway_status(
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<GatewayLifecycleStatus, String> {
    Ok(if gateway_available(&process, &config).await {
        GatewayLifecycleStatus::Running
    } else {
        GatewayLifecycleStatus::Stopped
    })
}

async fn gateway_available(process: &GatewayProcess, config: &Config) -> bool {
    match gateway_target_policy(&config.base_url) {
        GatewayTargetPolicy::ManageLocal => {
            let process = process.clone();
            let port = target_gateway_port(&config.base_url);
            tauri::async_runtime::spawn_blocking(move || owned_gateway_ready(&process, port))
                .await
                .unwrap_or(false)
        }
        GatewayTargetPolicy::UseConfigured => configured_gateway_available(config).await,
    }
}

#[tauri::command]
async fn save_gateway_connection(base_url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = tray::current_home()?;
        connection::save(
            &connection::store_path(std::path::Path::new(&home)),
            &base_url,
        )?;
        oauth_callback::apply(&base_url);
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn start_gateway(
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<GatewayLifecycleStatus, String> {
    let process = process.inner().clone();
    let base_url = config.base_url.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _transition = process
            .transitions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if gateway_target_policy(&base_url) == GatewayTargetPolicy::UseConfigured {
            return Err("gateway lifecycle is unavailable for a configured remote URL".to_string());
        }
        let port = target_gateway_port(&base_url);
        start_local_gateway(&process, port, || {
            spawn_gateway_locked(&process, &base_url, true)
                .ok_or_else(|| "gateway binary unavailable or local port occupied".to_string())
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

fn start_local_gateway(
    process: &GatewayProcess,
    port: u16,
    spawn: impl FnOnce() -> Result<i32, String>,
) -> Result<GatewayLifecycleStatus, String> {
    if owned_gateway_ready(process, port) {
        return Ok(GatewayLifecycleStatus::Running);
    }
    if process.pid() <= 1 {
        spawn()?;
    }
    if wait_for_gateway_ready_port(process, port) {
        Ok(GatewayLifecycleStatus::Running)
    } else {
        stop_owned_gateway_locked(process, None)?;
        process.record_child_failure("The gateway did not begin listening within 5 seconds.");
        Err("gateway did not begin listening within 5 seconds".to_string())
    }
}

#[tauri::command]
async fn stop_gateway(
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<GatewayLifecycleStatus, String> {
    let process = process.inner().clone();
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let ownership = if process.pid() > 1 {
            gateway_process::GatewayOwnership::OwnedLocal
        } else {
            gateway_process::GatewayOwnership::Remote
        };
        let _shutdown_policy = gateway_process::shutdown_plan(ownership, false);
        if stop_owned_gateway(&process, Some(&config))? {
            tracing::info!("mahoquot-gateway terminated");
        }
        Ok(GatewayLifecycleStatus::Stopped)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn restart_gateway(
    process: tauri::State<'_, GatewayProcess>,
    config: tauri::State<'_, Config>,
) -> Result<GatewayLifecycleStatus, String> {
    let process = process.inner().clone();
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _transition = process
            .transitions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if gateway_target_policy(&config.base_url) == GatewayTargetPolicy::UseConfigured {
            return Err("gateway lifecycle is unavailable for a configured remote URL".to_string());
        }
        stop_owned_gateway_locked(&process, Some(&config))?;
        spawn_gateway_locked(&process, &config.base_url, true)
            .ok_or_else(|| "gateway binary unavailable or local port occupied".to_string())?;
        let port = target_gateway_port(&config.base_url);
        if wait_for_gateway_ready_port(&process, port) {
            Ok(GatewayLifecycleStatus::Running)
        } else {
            stop_owned_gateway_locked(&process, None)?;
            process.record_child_failure(
                "The restarted gateway did not begin listening within 5 seconds.",
            );
            Err("restarted gateway did not begin listening within 5 seconds".to_string())
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

fn notched_monitor<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Option<tauri::Monitor>> {
    app.primary_monitor()
}

struct NotchAnchorState(std::sync::Mutex<notch::VerticalAnchor>);

impl NotchAnchorState {
    fn new(anchor: notch::VerticalAnchor) -> Self {
        Self(std::sync::Mutex::new(anchor))
    }

    fn get(&self) -> notch::VerticalAnchor {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn set(&self, anchor: notch::VerticalAnchor) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = anchor;
    }
}

fn notch_anchor<R: Runtime>(app: &AppHandle<R>) -> notch::VerticalAnchor {
    app.try_state::<NotchAnchorState>()
        .map(|state| state.get())
        .unwrap_or_default()
}

fn position_notch_window<R: Runtime>(
    app: &AppHandle<R>,
    window: &WebviewWindow<R>,
) -> tauri::Result<()> {
    let scale = window.scale_factor()?;
    let outer = window.outer_size()?;
    position_notch_window_sized(
        app,
        window,
        notch::Size {
            width: f64::from(outer.width) / scale,
            height: f64::from(outer.height) / scale,
        },
    )
}

/// Placement must be derived from the size the window is *becoming*: querying
/// `outer_size()` right after `set_size()` still reports the previous frame, so
/// the notch would be anchored for the old size and then grow off-screen.
fn position_notch_window_sized<R: Runtime>(
    app: &AppHandle<R>,
    window: &WebviewWindow<R>,
    logical: notch::Size,
) -> tauri::Result<()> {
    // Absolute placement — used only at startup, re-anchor, and display-change
    // paths where the window is hidden or fresh, so the two-step position+size
    // cannot flash. Hover transitions go through set_notch_window_frame instead
    // (single atomic relative setFrame).
    let Some(monitor) = notched_monitor(app)? else {
        return Ok(());
    };
    let scale_factor = monitor.scale_factor();
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let display = notch::Rect {
        x: f64::from(monitor_position.x) / scale_factor,
        y: f64::from(monitor_position.y) / scale_factor,
        width: f64::from(monitor_size.width) / scale_factor,
        height: f64::from(monitor_size.height) / scale_factor,
    };
    let (x, y) = notch::physical_origin(display, logical, notch_anchor(app), scale_factor);

    note_internal_notch_resize(logical.width, logical.height);
    window.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32))?;
    window.set_size(LogicalSize::new(logical.width, logical.height))
}

fn toggle_operations_console<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let result = if window.is_visible().unwrap_or(false) {
        window.hide()
    } else {
        window
            .unminimize()
            .and_then(|_| window.show())
            .and_then(|_| window.set_focus())
    };
    if let Err(error) = result {
        tracing::error!(%error, "failed to toggle Mahoquot Operations Console");
    }
}

#[cfg(target_os = "macos")]
fn sync_notch_hover(
    app: &AppHandle,
    expanded: &std::sync::atomic::AtomicBool,
    collapse_pending: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    generation: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_hit_test_ms: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_cursor: &std::sync::Arc<std::sync::Mutex<Option<(i32, i32)>>>,
) {
    use std::sync::atomic::Ordering;

    let Some(window) = app.get_webview_window(NOTCH_WINDOW_LABEL) else {
        return;
    };
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    let Some(rect) = platform::notch_screen_rect(&window) else {
        return;
    };
    let cursor = platform::cursor_location();
    let displays = display_logical_bounds(app);
    // Tolerance of 4.0 logical pixels accounts for fractional scaling / AppKit coordinate rounding
    if !notch::notch_is_right_anchored_any_display(&rect, &displays, 4.0) {
        // The window drifted off its target display edge (monitor unplugged,
        // resolution or arrangement changed, or stranded in the center after resize).
        // Re-anchor it and skip hover for this sample: the frame reported next will be docked.
        if let Err(error) = position_notch_window(app, &window) {
            tracing::warn!(%error, "failed to re-anchor misplaced notch");
        }
        return;
    }
    let was_open = expanded.load(Ordering::Relaxed);
    let was_pending = collapse_pending.load(Ordering::Relaxed);
    let inside = notch::hover_cursor_inside(
        &rect,
        displays
            .iter()
            .find(|display| notch::rects_overlap(&rect, display)),
        &cursor,
        was_open,
    );
    if was_open {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        // Only advance the throttle when a hit test is actually forwarded.
        // Updating it on every sample would reset the window each time the
        // pointer moves, keeping the gate closed forever during motion.
        let previous_ms = last_hit_test_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(previous_ms) >= 16 {
            last_hit_test_ms.store(now_ms, Ordering::Relaxed);
            // wry's WKWebView builds its own tracking areas, which stay silent while
            // another app is frontmost, so the webview can never hit-test the icons
            // itself. Forward the pointer the global monitor can still see.
            let next_point = notch::cursor_to_window_local(&rect, &cursor);
            let next_coord =
                next_point.map(|point| (point.x.round() as i32, point.y.round() as i32));
            let mut previous = last_cursor.lock().unwrap_or_else(|e| e.into_inner());
            if *previous != next_coord {
                *previous = next_coord;
                drop(previous);
                if let Some(point) = next_point {
                    let _ = window.eval(format!(
                        "window.dispatchEvent(new CustomEvent('mahoquot:notch-cursor',{{detail:{{x:{},y:{}}}}}));",
                        point.x, point.y
                    ));
                } else {
                    let _ = window.eval(
                        "window.dispatchEvent(new CustomEvent('mahoquot:notch-cursor',{detail:null}));",
                    );
                }
            }
        }
    }
    match tray::brink_hover_intent(was_open, was_pending, inside) {
        tray::HoverIntent::Expand => {
            collapse_pending.store(false, Ordering::Relaxed);
            *last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if let Some(state) = app.try_state::<NotchHoverState>() {
                state.clear_scroll_throttle();
            }
            generation.fetch_add(1, Ordering::Relaxed);
            expanded.store(true, Ordering::Relaxed);
            resize_notch(app, notch::EXPANDED.width, notch::EXPANDED.height);
            let _ = window.eval(
                "window.dispatchEvent(new CustomEvent('mahoquot:notch-hover',{detail:true}));",
            );
            tracing::debug!(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                cursor.x,
                cursor.y,
                "notch hover open=true"
            );
        }
        tray::HoverIntent::ScheduleCollapse => {
            collapse_pending.store(true, Ordering::Relaxed);
            let scheduled_generation = generation.fetch_add(1, Ordering::Relaxed) + 1;
            expanded.store(false, Ordering::Relaxed);
            let state = app.state::<NotchHoverState>();
            state.clear_scroll_throttle();
            let expanded = state.expanded.clone();
            let collapse_pending = state.collapse_pending.clone();
            let generation = state.generation.clone();
            let _ = window.eval(
                "window.dispatchEvent(new CustomEvent('mahoquot:notch-hover',{detail:false}));",
            );
            tracing::debug!("notch hover open=false immediate=true");
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let current = generation.load(Ordering::Relaxed);
                if tray::should_apply_delayed_collapse(
                    scheduled_generation,
                    current,
                    expanded.load(Ordering::Relaxed),
                ) {
                    collapse_pending.store(false, Ordering::Relaxed);
                    resize_notch(&app, notch::COMPACT.width, notch::COMPACT.height);
                }
            });
        }
        tray::HoverIntent::CancelCollapse => {
            collapse_pending.store(false, Ordering::Relaxed);
            generation.fetch_add(1, Ordering::Relaxed);
        }
        tray::HoverIntent::None => {}
    }
}

/// Forwards a wheel notch to the notch document. `NSEvent` reports line-based
/// deltas for a classic wheel and point-based ones for a trackpad; the frontend
/// steps one provider per 40px, so lines are scaled to that same unit here and
/// the surface can accumulate both sources without knowing which it got.
#[cfg(target_os = "macos")]
fn forward_notch_scroll(
    app: &AppHandle,
    expanded: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    scroll_seq: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    scroll_throttle: &std::sync::Arc<std::sync::Mutex<(u64, f64, bool)>>,
    event: *mut objc::runtime::Object,
) {
    use objc::{
        msg_send,
        runtime::{BOOL, NO},
        sel, sel_impl,
    };
    use std::sync::atomic::Ordering;

    if !expanded.load(Ordering::Relaxed) || event.is_null() {
        return;
    }
    let Some(window) = app.get_webview_window(NOTCH_WINDOW_LABEL) else {
        return;
    };
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    let Some(rect) = platform::notch_screen_rect(&window) else {
        return;
    };
    let cursor = platform::cursor_location();
    if !notch::cursor_within(&rect, &cursor) {
        return;
    }
    let (delta, precise_raw): (f64, BOOL) = unsafe {
        (
            msg_send![event, deltaY],
            msg_send![event, hasPreciseScrollingDeltas],
        )
    };
    let pixels = crate::notch::normalise_notch_scroll_delta(delta, precise_raw != NO);
    if pixels == 0.0 {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64);
    let (dispatch_pixels, spawn_trailing_flush) = {
        let mut throttle = scroll_throttle.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_ms = now_ms.saturating_sub(throttle.0);
        if elapsed_ms > 150 {
            throttle.1 = 0.0;
        }
        throttle.1 += pixels;
        if elapsed_ms < 16 {
            let should_spawn = !throttle.2;
            if should_spawn {
                throttle.2 = true;
            }
            (0.0, should_spawn)
        } else {
            throttle.0 = now_ms;
            let total = throttle.1;
            throttle.1 = 0.0;
            (total, false)
        }
    };
    if spawn_trailing_flush {
        let flush_app = app.clone();
        let flush_expanded = expanded.clone();
        let flush_seq = scroll_seq.clone();
        let flush_throttle = scroll_throttle.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(16)).await;
            let trailing_pixels = {
                let mut throttle = flush_throttle.lock().unwrap_or_else(|e| e.into_inner());
                throttle.2 = false;
                if !flush_expanded.load(Ordering::Relaxed) {
                    throttle.1 = 0.0;
                    return;
                }
                let total = throttle.1;
                throttle.1 = 0.0;
                if total == 0.0 {
                    return;
                }
                throttle.0 = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_millis() as u64);
                total
            };
            let Some(window) = flush_app.get_webview_window(NOTCH_WINDOW_LABEL) else {
                return;
            };
            if !window.is_visible().unwrap_or(false) {
                return;
            }
            let seq = flush_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = window.eval(format!(
                "window.dispatchEvent(new CustomEvent('mahoquot:notch-scroll',{{detail:{{deltaY:{trailing_pixels:.2},seq:{seq}}}}}));"
            ));
        });
        return;
    }
    if dispatch_pixels == 0.0 {
        return;
    }
    let seq = scroll_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let _ = window.eval(format!(
        "window.dispatchEvent(new CustomEvent('mahoquot:notch-scroll',{{detail:{{deltaY:{dispatch_pixels:.2},seq:{seq}}}}}));"
    ));
}

#[cfg(target_os = "macos")]
static DISPLAY_BOUNDS_CACHE: std::sync::Mutex<Option<Vec<notch::Rect>>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "macos")]
pub(crate) fn invalidate_display_bounds_cache() {
    *DISPLAY_BOUNDS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Logical bounds of every connected display in AppKit screen space (origin
/// bottom-left). Tauri reports physical coordinates derived from top-left
/// logical display origins, so each monitor's Y coordinate is flipped relative
/// to the primary monitor's logical height and cached until screen parameters
/// change.
#[cfg(target_os = "macos")]
fn display_logical_bounds(app: &AppHandle) -> Vec<notch::Rect> {
    if let Some(cached) = DISPLAY_BOUNDS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return cached;
    }
    let monitors = app.available_monitors().unwrap_or_default();
    let primary_h = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|primary| f64::from(primary.size().height) / primary.scale_factor())
        .or_else(|| {
            monitors
                .first()
                .map(|first| f64::from(first.size().height) / first.scale_factor())
        });
    let bounds: Vec<notch::Rect> = monitors
        .iter()
        .map(|monitor| {
            let scale = monitor.scale_factor();
            let position = monitor.position();
            let size = monitor.size();
            let x = f64::from(position.x) / scale;
            let top_y = f64::from(position.y) / scale;
            let width = f64::from(size.width) / scale;
            let height = f64::from(size.height) / scale;
            let y = primary_h.map_or(top_y, |primary_h| primary_h - top_y - height);
            notch::Rect {
                x,
                y,
                width,
                height,
            }
        })
        .collect();
    if !bounds.is_empty() {
        *DISPLAY_BOUNDS_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bounds.clone());
    }
    bounds
}

fn toggle_notch_window<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(NOTCH_WINDOW_LABEL) else {
        return;
    };
    let result = if window.is_visible().unwrap_or(false) {
        window.hide()
    } else {
        if let Err(error) = platform::ensure_session_supported() {
            tracing::error!(code = %error.code, message = %error.message, "session unsupported");
            return;
        }
        window.show().and_then(|_| {
            platform::apply_menu_bar_level(&window);
            position_notch_window(app, &window)
        })
    };
    if let Err(error) = result {
        tracing::error!(%error, "failed to toggle Mahoquot notch window");
    }
}

const INTERNAL_NOTCH_RESIZE_TOLERANCE_PX: f64 = 2.0;
const INTERNAL_NOTCH_RESIZE_WINDOW: Duration = Duration::from_millis(500);

static EXPECTED_NOTCH_SIZE: std::sync::Mutex<Option<(f64, f64, Instant)>> =
    std::sync::Mutex::new(None);

pub(crate) fn note_internal_notch_resize(logical_width: f64, logical_height: f64) {
    *EXPECTED_NOTCH_SIZE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some((logical_width, logical_height, Instant::now()));
}

fn should_suppress_notch_resized_event(logical_width: f64, logical_height: f64) -> bool {
    let mut guard = EXPECTED_NOTCH_SIZE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((expected_w, expected_h, recorded_at)) = *guard else {
        return false;
    };
    if recorded_at.elapsed() > INTERNAL_NOTCH_RESIZE_WINDOW {
        *guard = None;
        return false;
    }
    (logical_width - expected_w).abs() <= INTERNAL_NOTCH_RESIZE_TOLERANCE_PX
        && (logical_height - expected_h).abs() <= INTERNAL_NOTCH_RESIZE_TOLERANCE_PX
}

fn resize_notch<R: Runtime>(app: &AppHandle<R>, width: f64, height: f64) {
    let Some(window) = app.get_webview_window(NOTCH_WINDOW_LABEL) else {
        return;
    };
    let scale = window.scale_factor().unwrap_or(1.0);
    if let Ok(current) = window.outer_size() {
        let logical = current.to_logical::<f64>(scale);
        if (logical.width - width).abs() < 1.0 && (logical.height - height).abs() < 1.0 {
            return;
        }
    }
    let target = notch::Size { width, height };
    note_internal_notch_resize(width, height);
    // Hover expand/collapse must be atomic: a position call sized for the
    // target followed by a resize composited the small strip at the expanded
    // anchor for a frame (the black-line flash). The relative setFrame slides
    // the window in one transaction instead.
    if let Err(error) = platform::set_notch_window_frame(app, &window, NOTCH_WINDOW_LABEL, target) {
        tracing::error!(%error, "failed to resize notch window");
    }
    tracing::debug!(width, height, scale, "notch resized");
}

#[tauri::command]
fn expand_notch(app: tauri::AppHandle, state: tauri::State<'_, NotchHoverState>) {
    state
        .collapse_pending
        .store(false, std::sync::atomic::Ordering::Relaxed);
    state
        .expanded
        .store(true, std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    state.clear_scroll_throttle();
    state
        .generation
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    resize_notch(&app, notch::EXPANDED.width, notch::EXPANDED.height);
}

#[tauri::command]
fn collapse_notch(app: tauri::AppHandle, state: tauri::State<'_, NotchHoverState>) {
    state
        .collapse_pending
        .store(false, std::sync::atomic::Ordering::Relaxed);
    state
        .expanded
        .store(false, std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    state.clear_scroll_throttle();
    state
        .generation
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    resize_notch(&app, notch::COMPACT.width, notch::COMPACT.height);
}

/// Ask a surface to run its own refresh instead of reloading the webview.
/// A reload re-parses the whole bundle and makes every window repeat its
/// opening history read; the console already has a refresh path that keeps
/// state and costs one quota pass.
fn refresh_console<R: Runtime>(app: &AppHandle<R>) {
    // The console owns the refresh; the notch reads the result on its next
    // poll. A closed console window leaves the notch as the only surface, so
    // that is where the request goes then.
    let target = if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
        MAIN_WINDOW_LABEL
    } else {
        NOTCH_WINDOW_LABEL
    };
    if let Err(error) = app.emit_to(target, "mahoquot://refresh-usage", ()) {
        tracing::error!(target, %error, "failed to ask the console to refresh");
    }
}

fn handle_tray_action<R: Runtime>(app: &AppHandle<R>, action: tray::TrayMenuAction) {
    match action {
        tray::TrayMenuAction::ToggleNotch => toggle_notch_window(app),
        tray::TrayMenuAction::RefreshUsage => refresh_console(app),
        tray::TrayMenuAction::ToggleConsole => toggle_operations_console(app),
        tray::TrayMenuAction::Quit => app.exit(0),
    }
}

fn toggle_tray_panel<R: Runtime>(app: &AppHandle<R>, icon_rect: tauri::Rect) {
    let Some(panel) = app.get_webview_window(TRAY_PANEL_LABEL) else {
        return;
    };
    if panel.is_visible().unwrap_or(false) {
        let _ = panel.hide();
        return;
    }

    let monitors = match app.available_monitors() {
        Ok(monitors) => monitors,
        Err(error) => {
            tracing::error!(%error, "cannot locate tray monitor");
            return;
        }
    };
    let Some(monitor) = monitors.iter().find(|monitor| {
        let point = icon_rect
            .position
            .to_physical::<f64>(monitor.scale_factor());
        let origin = monitor.position();
        let size = monitor.size();
        point.x >= f64::from(origin.x)
            && point.x < f64::from(origin.x) + f64::from(size.width)
            && point.y >= f64::from(origin.y)
            && point.y < f64::from(origin.y) + f64::from(size.height)
    }) else {
        tracing::warn!("tray icon is outside available monitors");
        return;
    };
    let scale = monitor.scale_factor();
    let icon = icon_rect.position.to_physical::<f64>(scale);
    let icon_size = icon_rect.size.to_physical::<f64>(scale);
    let work = monitor.work_area();
    let height = match (panel.outer_size(), panel.scale_factor()) {
        (Ok(size), Ok(current_scale)) => f64::from(size.height) / current_scale,
        _ => {
            tracing::error!("cannot read tray panel dimensions");
            return;
        }
    };
    let position = tray::tray_panel_position(
        &tray::DisplayBounds {
            origin_x: f64::from(work.position.x),
            origin_y: f64::from(work.position.y),
            width: f64::from(work.size.width),
            height: f64::from(work.size.height),
        },
        &tray::DisplayBounds {
            origin_x: icon.x,
            origin_y: icon.y,
            width: icon_size.width,
            height: icon_size.height,
        },
        &tray::WindowDimensions {
            width: PANEL_WIDTH_LOGICAL,
            height,
        },
        scale,
    );
    panel
        .set_position(tauri::PhysicalPosition::new(
            position.x.round() as i32,
            position.y.round() as i32,
        ))
        .map_err(|error| tracing::error!(%error, "failed to position tray panel"))
        .ok();
    let _ = panel.show();
    let _ = panel.set_focus();
}

/// Rebuilds the tray menu with one live quota line per reporting account.
fn initialize_native_ui(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let toggle = MenuItem::with_id(
        app,
        tray::MENU_ID_TOGGLE,
        "Show / Hide Mahoquot Notch",
        true,
        None::<&str>,
    )?;
    let refresh = MenuItem::with_id(
        app,
        tray::MENU_ID_REFRESH,
        "Refresh Usage",
        true,
        None::<&str>,
    )?;
    let gateway = MenuItem::with_id(
        app,
        tray::MENU_ID_GATEWAY,
        "Show / Hide Operations Console",
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, tray::MENU_ID_QUIT, "Quit Mahoquot", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&toggle, &refresh, &gateway, &separator, &quit])?;

    let mut tray_icon = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("mahoquot")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            if let Some(action) = tray::resolve_tray_menu_action(event.id().as_ref()) {
                handle_tray_action(app, action);
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                toggle_tray_panel(tray.app_handle(), rect);
            }
        });
    if let Some(icon) = app.default_window_icon().cloned() {
        tray_icon = tray_icon.icon(icon).icon_as_template(false);
    }
    tray_icon.build(app)?;

    #[cfg(target_os = "macos")]
    platform::apply_dock_icon();

    platform::ensure_session_supported()
        .map_err(|error| format!("{}: {}", error.code, error.message))?;
    let notch = app
        .get_webview_window(NOTCH_WINDOW_LABEL)
        .ok_or("missing notch window")?;
    position_notch_window(app.handle(), &notch)?;
    if app.get_webview_window(MAIN_WINDOW_LABEL).is_none() {
        return Err("missing main window".into());
    }

    // Layer-shell init must happen BEFORE the window is realized: show()
    // first would map the notch as a plain toplevel and the layer-shell
    // initialization would fail silently.
    platform::apply_menu_bar_level(&notch);
    let _ = notch.show();
    position_notch_window(app.handle(), &notch)?;
    let handle = app.handle().clone();
    let notch_clone = notch.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Err(error) = position_notch_window(&handle, &notch_clone) {
            tracing::error!(%error, "delayed notch positioning failed");
            return;
        }
        if let Ok(position) = notch_clone.outer_position() {
            tracing::debug!(position.x, position.y, "notch position settled");
        }
        #[cfg(target_os = "macos")]
        if let Some(rect) = platform::notch_screen_rect(&notch_clone) {
            tracing::debug!(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                "notch hover target rect"
            );
        }
    });

    platform::start_notch_hover_watch(app.handle(), &app.state::<NotchHoverState>());
    // Opt-in native QA driver: only with an explicit scenario and the
    // loopback-only QA guard, never in a normal launch.
    #[cfg(target_os = "macos")]
    if let (Some(scenario), Some(_)) = (
        std::env::var_os("MAHOQUOT_NATIVE_QA"),
        std::env::var_os("MAHOQUOT_QA_LOOPBACK_ONLY"),
    ) {
        native_input_probe::spawn(
            app.handle().clone(),
            scenario.to_string_lossy().into_owned(),
        );
    }
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    if let Some(output) = std::env::var_os("MAHOQUOT_NATIVE_CERTIFY") {
        self_certification::schedule(app.handle(), std::path::PathBuf::from(output));
    } else {
        start_native_state_observer(app.handle().clone());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        start_native_state_observer(app.handle().clone());
    }

    tracing::info!(
        windows = format!("{MAIN_WINDOW_LABEL},{NOTCH_WINDOW_LABEL}"),
        "mahoquot-monitor-ready"
    );
    Ok(())
}

#[derive(Clone)]
struct Config {
    base_url: String,
    api_key: String,
    management_key: String,
    client: reqwest::Client,
}

type DesktopSecretStore = secrets::SecretStore<secrets::PlainFileBackend>;
type DesktopCliConfig = std::sync::Mutex<cli_config::CliConfigManager>;

fn cli_config_manager(
    state: &DesktopCliConfig,
) -> Result<std::sync::MutexGuard<'_, cli_config::CliConfigManager>, cli_config::CliConfigError> {
    state.lock().map_err(|_| cli_config::CliConfigError {
        kind: cli_config::CliConfigErrorKind::State,
        message: "CLI configuration manager lock is poisoned".to_string(),
    })
}

#[tauri::command]
async fn list_cli_agents(
    app: tauri::AppHandle,
) -> Result<Vec<cli_config::CliAgentStatus>, cli_config::CliConfigError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopCliConfig>();
        let result = cli_config_manager(&state)?.inspect_all();
        result
    })
    .await
    .map_err(|error| cli_config::CliConfigError {
        kind: cli_config::CliConfigErrorKind::State,
        message: error.to_string(),
    })?
}

#[tauri::command]
async fn preview_cli_agent(
    app: tauri::AppHandle,
    request: cli_config::ConfigureCliAgentRequest,
) -> Result<cli_config::CliConfigPreview, cli_config::CliConfigError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopCliConfig>();
        let result = cli_config_manager(&state)?.preview(request);
        result
    })
    .await
    .map_err(|error| cli_config::CliConfigError {
        kind: cli_config::CliConfigErrorKind::State,
        message: error.to_string(),
    })?
}

#[tauri::command]
async fn configure_cli_agent(
    app: tauri::AppHandle,
    request: cli_config::ConfigureCliAgentRequest,
) -> Result<cli_config::CliAgentActionResult, cli_config::CliConfigError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopCliConfig>();
        let result = cli_config_manager(&state)?.configure(request);
        result
    })
    .await
    .map_err(|error| cli_config::CliConfigError {
        kind: cli_config::CliConfigErrorKind::State,
        message: error.to_string(),
    })?
}

#[tauri::command]
async fn restore_cli_agent(
    app: tauri::AppHandle,
    agent_id: cli_config::CliAgentId,
) -> Result<cli_config::CliAgentActionResult, cli_config::CliConfigError> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopCliConfig>();
        let result = cli_config_manager(&state)?.restore(agent_id);
        result
    })
    .await
    .map_err(|error| cli_config::CliConfigError {
        kind: cli_config::CliConfigErrorKind::State,
        message: error.to_string(),
    })?
}

fn secret_ref(
    endpoint: &str,
    profile: &str,
    kind: secrets::SecretKind,
    default_base_url: &str,
) -> secrets::SecretRef {
    let ep = if endpoint.trim().is_empty() {
        default_base_url
    } else {
        endpoint
    };
    secrets::SecretRef::new(ep, profile, kind)
}

fn parse_loopback(s: &str) -> Option<(u16, &str)> {
    let stripped = s.strip_prefix("http://")?;
    let (host_port, path) = stripped.split_once('/').unwrap_or((stripped, ""));
    let (host, port_str) = host_port.split_once(':').unwrap_or((host_port, "80"));
    let port: u16 = port_str.parse().ok()?;
    if host == "127.0.0.1" || host == "localhost" {
        Some((port, path))
    } else {
        None
    }
}

fn is_matching_gateway_endpoint(request_endpoint: &str, config_base_url: &str) -> bool {
    let req = secrets::normalize_endpoint(request_endpoint);
    let cfg = secrets::normalize_endpoint(config_base_url);
    if req == cfg || req.is_empty() {
        return true;
    }
    // Loopback equivalence: http://localhost:PORT and http://127.0.0.1:PORT
    if let (Some((p1, path1)), Some((p2, path2))) = (parse_loopback(&req), parse_loopback(&cfg)) {
        return p1 == p2 && path1 == path2;
    }
    false
}

#[derive(serde::Deserialize)]
struct SecretRequest {
    endpoint: String,
    profile: String,
    kind: secrets::SecretKind,
}

#[derive(serde::Deserialize)]
struct WriteSecretRequest {
    endpoint: String,
    profile: String,
    kind: secrets::SecretKind,
    value: String,
}

#[derive(serde::Deserialize)]
struct MigrateLegacySecretRequest {
    endpoint: String,
    profile: String,
    kind: secrets::SecretKind,
    #[serde(alias = "legacyValue")]
    legacy_value: Option<String>,
}

#[tauri::command]
async fn read_secret(
    app: tauri::AppHandle,
    request: SecretRequest,
) -> Result<Option<String>, secrets::SecretStoreError> {
    tauri::async_runtime::spawn_blocking(move || {
        let store = app.state::<DesktopSecretStore>();
        let config = app.state::<Config>();
        read_secret_inner(&store, &config, request)
    })
    .await
    .map_err(|error| secrets::SecretStoreError::Backend(error.to_string()))?
}

fn read_secret_inner(
    store: &DesktopSecretStore,
    config: &Config,
    request: SecretRequest,
) -> Result<Option<String>, secrets::SecretStoreError> {
    if request.kind == secrets::SecretKind::ManagementKey
        && config.management_key.is_empty()
        && gateway_target_policy(&config.base_url) == GatewayTargetPolicy::ManageLocal
        && is_matching_gateway_endpoint(&request.endpoint, &config.base_url)
    {
        let native = secrets::SecretStore::new(secrets::KeyringBackend);
        if let Some(value) = native.read(&secrets::SecretRef::new(
            &config.base_url,
            "owned-gateway",
            secrets::SecretKind::ManagementKey,
        ))? {
            return Ok(Some(value));
        }
    }
    if let Some(val) = store.read(&secret_ref(
        &request.endpoint,
        &request.profile,
        request.kind,
        &config.base_url,
    ))? {
        return Ok(Some(val));
    }
    if request.kind == secrets::SecretKind::ManagementKey
        && !config.management_key.is_empty()
        && is_matching_gateway_endpoint(&request.endpoint, &config.base_url)
    {
        return Ok(Some(config.management_key.clone()));
    }
    Ok(None)
}

#[tauri::command]
async fn write_secret(
    app: tauri::AppHandle,
    request: WriteSecretRequest,
) -> Result<(), secrets::SecretStoreError> {
    tauri::async_runtime::spawn_blocking(move || {
        let store = app.state::<DesktopSecretStore>();
        let config = app.state::<Config>();
        store.write(
            &secret_ref(
                &request.endpoint,
                &request.profile,
                request.kind,
                &config.base_url,
            ),
            &request.value,
        )
    })
    .await
    .map_err(|error| secrets::SecretStoreError::Backend(error.to_string()))?
}

#[tauri::command]
async fn delete_secret(
    app: tauri::AppHandle,
    request: SecretRequest,
) -> Result<(), secrets::SecretStoreError> {
    tauri::async_runtime::spawn_blocking(move || {
        let store = app.state::<DesktopSecretStore>();
        let config = app.state::<Config>();
        store.delete(&secret_ref(
            &request.endpoint,
            &request.profile,
            request.kind,
            &config.base_url,
        ))
    })
    .await
    .map_err(|error| secrets::SecretStoreError::Backend(error.to_string()))?
}

#[tauri::command]
async fn migrate_legacy_secret(
    app: tauri::AppHandle,
    request: MigrateLegacySecretRequest,
) -> Result<secrets::MigrationOutcome, secrets::SecretStoreError> {
    tauri::async_runtime::spawn_blocking(move || {
        let store = app.state::<DesktopSecretStore>();
        let config = app.state::<Config>();
        migrate_legacy_secret_inner(&store, &config, request)
    })
    .await
    .map_err(|error| secrets::SecretStoreError::Backend(error.to_string()))?
}

fn migrate_legacy_secret_inner(
    store: &DesktopSecretStore,
    config: &Config,
    request: MigrateLegacySecretRequest,
) -> Result<secrets::MigrationOutcome, secrets::SecretStoreError> {
    let outcome = store.migrate_legacy(
        &secret_ref(
            &request.endpoint,
            &request.profile,
            request.kind,
            &config.base_url,
        ),
        request.legacy_value.as_deref(),
    )?;

    if outcome.value.is_some() {
        return Ok(outcome);
    }

    if request.kind == secrets::SecretKind::ManagementKey
        && !config.management_key.is_empty()
        && is_matching_gateway_endpoint(&request.endpoint, &config.base_url)
    {
        return Ok(secrets::MigrationOutcome {
            value: Some(config.management_key.clone()),
            remove_legacy: false,
            reconnect: true,
        });
    }

    Ok(outcome)
}

#[tauri::command]
async fn load_stats(
    app: tauri::AppHandle,
    state: tauri::State<'_, Config>,
) -> Result<MonitorView, String> {
    let raw = fetch_stats(&state.client, &state.base_url, &state.management_key).await?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let view = build_view(&raw, now_ms);
    observe_monitor_view(&app, &view);
    Ok(view)
}

#[tauri::command]
fn gateway_url(state: tauri::State<'_, Config>) -> String {
    state.base_url.clone()
}

#[tauri::command]
fn open_console(app: tauri::AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command(rename = "open_external_url")]
async fn open_external_url_cmd(url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || open_external_url(url))
        .await
        .map_err(|error| error.to_string())?
}

fn open_external_url(url: String) -> Result<(), String> {
    open_external_url_with(url, |url| open::that(url))
}

fn open_external_url_with(
    url: String,
    opener: impl FnOnce(&str) -> std::io::Result<()>,
) -> Result<(), String> {
    let parsed = url::Url::parse(&url).map_err(|error| format!("invalid external URL: {error}"))?;
    if parsed.scheme() != "https" {
        return Err("only https external URLs are allowed".to_string());
    }
    opener(&url).map_err(|error| format!("failed to open browser: {error}"))?;
    Ok(())
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

async fn post_admin(cfg: &Config, path: &str) -> Result<serde_json::Value, String> {
    let auth_key = if !cfg.management_key.is_empty() {
        &cfg.management_key
    } else {
        &cfg.api_key
    };
    let resp = cfg
        .client
        .post(format!("{}{path}", cfg.base_url.trim_end_matches('/')))
        .bearer_auth(auth_key)
        .header("x-management-key", auth_key)
        .timeout(std::time::Duration::from_secs(240))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(body
            .get("error")
            .and_then(|e| e.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("http {status}")))
    }
}

fn validate_account_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '%') || c.is_whitespace() || c.is_control()
        })
    {
        return Err(format!("invalid account id: {id}"));
    }
    Ok(())
}

/// Spend one reset credit to clear an account's 5h window from the app.
#[tauri::command]
async fn reset_account(
    state: tauri::State<'_, Config>,
    id: String,
) -> Result<serde_json::Value, String> {
    validate_account_id(&id)?;
    post_admin(&state, &format!("/admin/accounts/{id}/reset")).await
}

#[tauri::command]
async fn warm_account(
    state: tauri::State<'_, Config>,
    id: String,
) -> Result<serde_json::Value, String> {
    validate_account_id(&id)?;
    post_admin(&state, &format!("/admin/accounts/{id}/warmup")).await
}

#[tauri::command]
async fn warm_all(state: tauri::State<'_, Config>) -> Result<serde_json::Value, String> {
    post_admin(&state, "/admin/warmup").await
}

#[tauri::command]
async fn refresh_usage(state: tauri::State<'_, Config>) -> Result<MonitorView, String> {
    // The refresh endpoint answers with the post-refresh snapshot itself, so
    // that body is reused instead of following it with a second stats read.
    // The GET stays as the fallback for a gateway that answers the refresh with
    // a body this shell cannot read (older builds shipped the full bucket
    // history, which a truncated transfer turns into unparseable JSON).
    let body = post_admin(&state, "/admin/usage/refresh").await?;
    let raw = match serde_json::from_value(body) {
        Ok(stats) => stats,
        Err(_) => {
            let auth_key = if !state.management_key.is_empty() {
                &state.management_key
            } else {
                &state.api_key
            };
            fetch_stats(&state.client, &state.base_url, auth_key).await?
        }
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    Ok(build_view(&raw, now_ms))
}

/// Ensure a master API key exists in config.yaml so both local agents and the
/// desktop app can authenticate with the gateway. Returns the master key.
fn ensure_master_api_key() -> Result<String, String> {
    let auth_dir = tray::default_auth_dir(tray::current_home()?);
    ensure_master_api_key_at(&auth_dir.join("config.yaml"), persist_master_config)
}

fn ensure_master_api_key_at(
    config_path: &std::path::Path,
    persist: impl FnOnce(&std::path::Path, &str) -> Result<(), String>,
) -> Result<String, String> {
    let existing = match std::fs::read_to_string(config_path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Cannot read {}: {error}", config_path.display())),
    };
    if let Some(content) = existing.as_deref() {
        if let Some(key) = tray::extract_first_api_key(content)? {
            return Ok(key);
        }
    }
    let generated = format!("mq-master-{}", uuid::Uuid::new_v4().simple());
    let updated = tray::config_with_master_api_key(existing.as_deref(), &generated)?;
    persist(config_path, &updated)?;
    Ok(generated)
}

fn persist_master_config(path: &std::path::Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    let stage = path.with_file_name(format!(".master-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&stage)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&stage, path)
    })();
    if let Err(error) = result {
        if let Err(cleanup) = std::fs::remove_file(&stage) {
            if cleanup.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%cleanup, "master key staging cleanup failed");
            }
        }
        return Err(format!(
            "Cannot persist master API key to {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let home = match tray::current_home() {
        Ok(home) => home,
        Err(error) => {
            tracing::error!(%error, "cannot resolve saved gateway connection");
            return;
        }
    };
    let connection_path = connection::store_path(std::path::Path::new(&home));
    let saved = connection::load(&connection_path).and_then(|saved| match saved {
        Some(url) => Ok(Some(url)),
        None => connection::legacy_url(std::path::Path::new(&home)),
    });
    let saved = match saved {
        Ok(saved) => saved,
        Err(error) => {
            tracing::error!(%error, "saved gateway connection unavailable; refusing local fallback");
            return;
        }
    };
    let base_url = connection::startup_url(saved, std::env::var("MAHOQUOT_URL").ok());
    let gateway = GatewayProcess::default();
    // The key must be on disk before the child starts: the gateway loads
    // config.yaml at startup, so spawning first makes it miss a freshly
    // minted key until the next launch.
    let master_key = match ensure_master_api_key() {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(%error, "cannot provision master API key; repair gateway configuration or storage permissions");
            return;
        }
    };
    if let Err(error) = connection::save(&connection_path, &base_url) {
        tracing::error!(%error, "cannot persist gateway connection; refusing local fallback");
        return;
    }
    let management_key = if gateway_target_policy(&base_url) == GatewayTargetPolicy::ManageLocal {
        let general_store = secrets::PlainFileBackend::new().map(secrets::SecretStore::new);
        match general_store.and_then(|general_store| {
            gateway_process::provision_management_key_from_profiles(
                &secrets::SecretStore::new(secrets::KeyringBackend),
                &general_store,
                &tray::default_auth_dir(home.clone()).join("config.yaml"),
                &base_url,
            )
        }) {
            Ok(key) => key,
            Err(error) => {
                gateway.record_failure(format!("Management key migration failed: {error}"));
                String::new()
            }
        }
    } else {
        secrets::PlainFileBackend::new()
            .ok()
            .and_then(|backend| {
                secrets::SecretStore::new(backend)
                    .read(&secrets::SecretRef::new(
                        &base_url,
                        "default",
                        secrets::SecretKind::ManagementKey,
                    ))
                    .ok()
                    .flatten()
            })
            .unwrap_or_default()
    };
    if gateway_target_policy(&base_url) != GatewayTargetPolicy::ManageLocal
        || !management_key.is_empty()
    {
        let _ = spawn_gateway(&gateway, &base_url, false);
    }
    // The gateway binds the OAuth callback ports on its own loopback, so the app
    // forwards them whenever it did not spawn the gateway itself. A URL cannot
    // answer this: the relay also serves a loopback address for a gateway that
    // runs elsewhere, and that gateway's callback ports are on the far machine.
    oauth_callback::apply(&base_url);
    let api_key = std::env::var("MAHOQUOT_API_KEY").unwrap_or_else(|_| master_key.clone());
    let mut init_script = bootstrap::console_initialization_script(&base_url, &api_key);
    if gateway_target_policy(&base_url) == GatewayTargetPolicy::ManageLocal {
        init_script.push_str(&bootstrap::management_initialization_script(
            &base_url,
            &management_key,
        ));
    }
    let login_start = std::env::args().any(|argument| argument == "--login-start");
    let mut context = tauri::generate_context!();
    // Native QA runs must not read or write the installed app's WebKit storage,
    // which is keyed by bundle identity rather than HOME.
    if std::env::var_os("MAHOQUOT_NATIVE_QA").is_some()
        && std::env::var_os("MAHOQUOT_QA_LOOPBACK_ONLY").is_some()
    {
        for window in &mut context.config_mut().app.windows {
            window.incognito = true;
        }
    }

    let app = tauri::Builder::default()
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name("mahoquot")
                .arg("--login-start")
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(gateway)
        .manage(NativeStateObserver::default())
        .manage(StartupContext { login_start })
        .manage(NotchAnchorState::new(notch_settings::load_or_default(
            &notch_settings::store_path(std::path::Path::new(&home)),
        )))
        .manage(tunnel::TunnelManager::new(
            tunnel::default_cloudflared_path().expect("cannot initialize tunnel home"),
        ))
        .manage(
            codex_launcher::CodexLauncher::new(
                codex_launcher::default_codex_binary(),
                codex_launcher::default_instance_root().expect("cannot initialize Codex home"),
            )
            .with_global_exit_cleanup(),
        )
        .manage(secrets::SecretStore::new(
            secrets::PlainFileBackend::new().expect("cannot initialize secret store home"),
        ))
        .manage(std::sync::Mutex::new(
            cli_config::CliConfigManager::for_current_process(),
        ))
        .manage(NotchHoverState {
            expanded: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            collapse_pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(target_os = "macos")]
            last_hit_test_ms: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(target_os = "macos")]
            last_cursor: std::sync::Arc::new(std::sync::Mutex::new(None)),
            #[cfg(target_os = "macos")]
            scroll_seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(target_os = "macos")]
            scroll_throttle: std::sync::Arc::new(std::sync::Mutex::new((0, 0.0, false))),
        })
        .manage(Config {
            base_url,
            api_key,
            management_key,
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        })
        .append_invoke_initialization_script(init_script)
        .invoke_handler(tauri::generate_handler![
            save_gateway_connection,
            load_stats,
            gateway_url,
            open_console,
            open_external_url_cmd,
            quit_app,
            gateway_status,
            gateway_failure,
            read_gateway_config,
            write_gateway_config,
            start_gateway,
            stop_gateway,
            restart_gateway,
            tunnel_status,
            download_cloudflared,
            start_tunnel,
            stop_tunnel,
            list_codex_instances,
            launch_codex_instance,
            stop_codex_instance,
            native_settings_state,
            set_login_start,
            set_notch_position,
            request_notification_permission,
            check_for_update,
            install_update,
            reset_account,
            warm_account,
            warm_all,
            refresh_usage,
            expand_notch,
            collapse_notch,
            list_cli_agents,
            preview_cli_agent,
            configure_cli_agent,
            restore_cli_agent,
            read_secret,
            write_secret,
            delete_secret,
            migrate_legacy_secret
        ])
        .setup(initialize_native_ui)
        .on_window_event(|window, event| {
            if window.label() == NOTCH_WINDOW_LABEL {
                let should_reposition = match event {
                    tauri::WindowEvent::Resized(physical_size) => {
                        let scale = window.scale_factor().unwrap_or(1.0);
                        if scale > 0.0 && scale.is_finite() {
                            let logical_w = f64::from(physical_size.width) / scale;
                            let logical_h = f64::from(physical_size.height) / scale;
                            !should_suppress_notch_resized_event(logical_w, logical_h)
                        } else {
                            true
                        }
                    }
                    tauri::WindowEvent::ScaleFactorChanged { .. } => true,
                    _ => false,
                };
                if should_reposition {
                    let app = window.app_handle();
                    if let Some(notch_webview) = app.get_webview_window(NOTCH_WINDOW_LABEL) {
                        let _ = position_notch_window(app, &notch_webview);
                    }
                }
            }
            if window.label() == TRAY_PANEL_LABEL {
                if let tauri::WindowEvent::Focused(false) = event {
                    let _ = window.hide();
                }
            }
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                }
                if let Err(error) = window.hide() {
                    tracing::error!(label = %window.label(), %error, "failed to hide Mahoquot window");
                }
            }
        })
        .on_page_load(|webview, payload| {
            if webview.label() == MAIN_WINDOW_LABEL
                && payload.event() == tauri::webview::PageLoadEvent::Finished
                && !webview.state::<StartupContext>().login_start
            {
                let window = webview.window();
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        })
        .build(context)
        .expect("failed to build mahoquot monitor");
    // Re-arm after Tauri/AppKit finish installing their own handlers, otherwise
    // ours is overwritten during setup and SIGTERM strands the gateway.
    install_gateway_signal_guard();
    app.run(|app, event| {
        // A macOS Dock click arrives as a Reopen event: reveal the hidden
        // console window so clicking the icon feels like "open the app".
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }
        if let tauri::RunEvent::ExitRequested { ref api, .. } = event {
            if crate::self_certification::CERTIFY_IN_FLIGHT
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                // The certification harness is mid-sequence; a window-close
                // exit in headless sessions must not race the report write.
                api.prevent_exit();
                return;
            }
            cleanup_on_app_exit(app);
        }
        if let tauri::RunEvent::Exit = event {
            cleanup_on_app_exit(app);
        }
    });
}

fn cleanup_on_app_exit(app: &tauri::AppHandle) {
    static CLEANUP_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if CLEANUP_ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    platform::cleanup_notch_hover_watch(app);
    let tunnel = app.state::<tunnel::TunnelManager>();
    if let Err(error) = tunnel.stop() {
        tracing::error!(%error, "failed to stop cloudflared on exit");
    }
    let codex = app.state::<codex_launcher::CodexLauncher>();
    if let Err(error) = codex.stop_all() {
        tracing::error!(%error, "failed to stop Codex instances on exit");
    }
    let gateway = app.state::<GatewayProcess>();
    let config = app.state::<Config>();
    match stop_owned_gateway(&gateway, Some(&config)) {
        Ok(true) => tracing::info!("mahoquot-gateway terminated"),
        Ok(false) => {}
        Err(error) => tracing::error!(%error, "failed to stop mahoquot-gateway on exit"),
    }
}
