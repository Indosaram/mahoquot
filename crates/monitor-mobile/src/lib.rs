//! Native command surface for the mobile console.
//!
//! The desktop shell owns a gateway child process, a keychain-backed secret
//! store, Codex instances, CLI configs, and signed updates. A phone has none of
//! those, so this crate implements only what makes the console usable against a
//! remote gateway and answers the rest with the same typed shapes the frontend
//! already handles for a browser-only session.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{Manager, Runtime};

const SECRETS_FILE: &str = "secrets.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    ManagementKey,
    Totp,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ManagementKey => "management_key",
            Self::Totp => "totp",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum SecretStoreError {
    Unavailable,
    Backend(String),
}

#[derive(Debug, Deserialize)]
pub struct SecretRequest {
    endpoint: String,
    profile: String,
    kind: SecretKind,
}

#[derive(Debug, Deserialize)]
pub struct WriteSecretRequest {
    endpoint: String,
    profile: String,
    kind: SecretKind,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrateLegacySecretRequest {
    endpoint: String,
    profile: String,
    kind: SecretKind,
    legacy_value: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MigrationOutcome {
    value: Option<String>,
    remove_legacy: bool,
    reconnect: bool,
}

fn normalize(value: &str) -> String {
    value.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn secret_account(kind: SecretKind, endpoint: &str, profile: &str) -> String {
    format!(
        "{}|{}|{}",
        kind.as_str(),
        normalize(endpoint),
        profile.trim().to_ascii_lowercase()
    )
}

/// Secrets live in the app's private data directory rather than the iOS
/// keychain: the keychain requires an entitlement profile this build does not
/// carry, and a failed keychain write would leave the console unable to reach
/// its own gateway. The file is created 0600 and stays inside the sandbox.
pub struct SecretStore {
    path: Mutex<PathBuf>,
    cache: Mutex<Result<BTreeMap<String, String>, String>>,
}

impl SecretStore {
    fn new(path: PathBuf) -> Self {
        let loaded = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<BTreeMap<String, String>>(&raw)
                .map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.to_string()),
        };
        Self {
            path: Mutex::new(path),
            cache: Mutex::new(loaded),
        }
    }

    fn read(&self, account: &str) -> Result<Option<String>, SecretStoreError> {
        let guard = self
            .cache
            .lock()
            .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        let cache = guard
            .as_ref()
            .map_err(|error| SecretStoreError::Backend(error.clone()))?;
        Ok(cache.get(account).cloned())
    }

    fn write(&self, account: &str, value: &str) -> Result<(), SecretStoreError> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        let cache = guard
            .as_mut()
            .map_err(|error| SecretStoreError::Backend(error.clone()))?;
        let previous = cache.insert(account.to_string(), value.to_string());
        if let Err(error) = self.persist(cache) {
            match previous {
                Some(value) => cache.insert(account.to_string(), value),
                None => cache.remove(account),
            };
            return Err(error);
        }
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretStoreError> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        let cache = guard
            .as_mut()
            .map_err(|error| SecretStoreError::Backend(error.clone()))?;
        let previous = cache.remove(account);
        if let Err(error) = self.persist(cache) {
            if let Some(value) = previous {
                cache.insert(account.to_string(), value);
            }
            return Err(error);
        }
        Ok(())
    }

    fn persist(&self, cache: &BTreeMap<String, String>) -> Result<(), SecretStoreError> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

        let path = self
            .path
            .lock()
            .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        let payload = serde_json::to_vec(cache)
            .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| SecretStoreError::Backend(error.to_string()))?;
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_file_name(format!(".secrets-{}-{seq}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| -> std::io::Result<()> {
            let mut file = options.open(&temporary)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &*path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(SecretStoreError::Backend(error.to_string()));
        }
        Ok(())
    }
}

#[tauri::command]
fn read_secret(
    store: tauri::State<'_, SecretStore>,
    request: SecretRequest,
) -> Result<Option<String>, SecretStoreError> {
    store.read(&secret_account(
        request.kind,
        &request.endpoint,
        &request.profile,
    ))
}

#[tauri::command]
fn write_secret(
    store: tauri::State<'_, SecretStore>,
    request: WriteSecretRequest,
) -> Result<(), SecretStoreError> {
    store.write(
        &secret_account(request.kind, &request.endpoint, &request.profile),
        &request.value,
    )
}

#[tauri::command]
fn delete_secret(
    store: tauri::State<'_, SecretStore>,
    request: SecretRequest,
) -> Result<(), SecretStoreError> {
    store.delete(&secret_account(
        request.kind,
        &request.endpoint,
        &request.profile,
    ))
}

#[tauri::command]
fn migrate_legacy_secret(
    store: tauri::State<'_, SecretStore>,
    request: MigrateLegacySecretRequest,
) -> Result<MigrationOutcome, SecretStoreError> {
    let account = secret_account(request.kind, &request.endpoint, &request.profile);
    if let Some(stored) = store.read(&account)? {
        return Ok(MigrationOutcome {
            value: Some(stored),
            remove_legacy: true,
            reconnect: false,
        });
    }
    match request
        .legacy_value
        .filter(|value| !value.trim().is_empty())
    {
        Some(legacy) => {
            store.write(&account, legacy.trim())?;
            Ok(MigrationOutcome {
                value: Some(legacy.trim().to_string()),
                remove_legacy: true,
                reconnect: true,
            })
        }
        None => Ok(MigrationOutcome {
            value: None,
            remove_legacy: false,
            reconnect: false,
        }),
    }
}

/// A phone never supervises a gateway process, so the console's lifecycle
/// control reports the remote gateway as already running.
#[tauri::command]
fn gateway_status() -> &'static str {
    "running"
}

#[tauri::command]
fn start_gateway() -> &'static str {
    "running"
}

#[tauri::command]
fn stop_gateway() -> &'static str {
    "stopped"
}

#[tauri::command]
fn restart_gateway() -> &'static str {
    "running"
}

#[tauri::command]
fn gateway_failure() -> Option<serde_json::Value> {
    None
}

#[tauri::command]
fn save_gateway_connection<R: Runtime>(
    app: tauri::AppHandle<R>,
    base_url: String,
) -> Result<(), String> {
    let trimmed = base_url.trim();
    if !trimmed.is_empty() {
        let parsed =
            tauri::Url::parse(trimmed).map_err(|error| format!("invalid gateway URL: {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Gateway URL must use http:// or https://".to_string());
        }
    }
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    fs::write(
        dir.join("connection.json"),
        serde_json::json!({ "base_url": trimmed }).to_string(),
    )
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn open_external_url<R: Runtime>(app: tauri::AppHandle<R>, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let parsed =
        tauri::Url::parse(&url).map_err(|error| format!("invalid external URL: {error}"))?;
    if parsed.scheme() != "https" {
        return Err("only https external URLs are allowed".to_string());
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|error| error.to_string())
}

#[derive(Debug, Serialize)]
pub struct NativeSettingsState {
    login_start_enabled: bool,
    notifications: &'static str,
    action: Option<String>,
    gateway_running: bool,
    notch: &'static str,
}

fn mobile_settings() -> NativeSettingsState {
    NativeSettingsState {
        login_start_enabled: false,
        notifications: "service_unavailable",
        action: Some("Startup login and notifications are managed by the operating system.".into()),
        gateway_running: true,
        notch: "compact",
    }
}

#[tauri::command]
fn native_settings_state() -> NativeSettingsState {
    mobile_settings()
}

#[tauri::command]
fn set_login_start(_enabled: bool) -> NativeSettingsState {
    mobile_settings()
}

#[tauri::command]
fn request_notification_permission() -> NativeSettingsState {
    mobile_settings()
}

#[derive(Debug, Serialize)]
pub struct TunnelStatus {
    enabled: bool,
    running: bool,
    public_url: Option<String>,
    has_binary: bool,
}

fn no_tunnel() -> TunnelStatus {
    TunnelStatus {
        enabled: false,
        running: false,
        public_url: None,
        has_binary: false,
    }
}

#[tauri::command]
fn tunnel_status() -> TunnelStatus {
    no_tunnel()
}

#[tauri::command]
fn download_cloudflared() -> TunnelStatus {
    no_tunnel()
}

#[tauri::command]
fn start_tunnel() -> TunnelStatus {
    no_tunnel()
}

#[tauri::command]
fn stop_tunnel() -> TunnelStatus {
    no_tunnel()
}

#[tauri::command]
fn check_for_update() -> serde_json::Value {
    serde_json::json!({ "available": false, "version": null })
}

#[tauri::command]
fn list_codex_instances() -> Vec<serde_json::Value> {
    Vec::new()
}

#[tauri::command]
fn list_cli_agents() -> Vec<serde_json::Value> {
    Vec::new()
}

const WIDGET_APP_GROUP: &str = "group.dev.mahoquot.mobile";
const WIDGET_SNAPSHOT_FILE: &str = "widget-snapshot.json";

#[cfg(target_os = "ios")]
fn widget_dir<R: Runtime>(_app: &tauri::AppHandle<R>) -> Option<PathBuf> {
    use objc2_foundation::{NSFileManager, NSString};
    let manager = NSFileManager::defaultManager();
    let url = manager
        .containerURLForSecurityApplicationGroupIdentifier(&NSString::from_str(WIDGET_APP_GROUP))?;
    Some(PathBuf::from(url.path()?.to_string()))
}

#[cfg(not(target_os = "ios"))]
fn widget_dir<R: Runtime>(app: &tauri::AppHandle<R>) -> Option<PathBuf> {
    let _ = WIDGET_APP_GROUP;
    app.path().app_data_dir().ok()
}

#[cfg(target_os = "ios")]
fn reload_widgets() {
    extern "C" {
        fn mahoquot_reload_widgets();
    }
    // SAFETY: defined by WidgetReload.swift in the app target; takes no
    // arguments and only asks WidgetKit to refresh timelines.
    unsafe { mahoquot_reload_widgets() }
}

#[cfg(not(target_os = "ios"))]
fn reload_widgets() {}

fn write_snapshot_file(dir: &std::path::Path, snapshot: &serde_json::Value) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let target = dir.join(WIDGET_SNAPSHOT_FILE);
    let temporary = target.with_extension("json.tmp");
    let payload = serde_json::to_vec(snapshot).map_err(|error| error.to_string())?;
    fs::write(&temporary, payload).map_err(|error| error.to_string())?;
    fs::rename(&temporary, &target).map_err(|error| error.to_string())
}

/// Publishes the console's usage summary where the home-screen widget reads it.
#[tauri::command]
fn write_widget_snapshot<R: Runtime>(
    app: tauri::AppHandle<R>,
    snapshot: serde_json::Value,
) -> Result<(), String> {
    let dir = widget_dir(&app).ok_or_else(|| "widget container unavailable".to_string())?;
    write_snapshot_file(&dir, &snapshot)?;
    reload_widgets();
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            read_secret,
            write_secret,
            delete_secret,
            migrate_legacy_secret,
            gateway_status,
            start_gateway,
            stop_gateway,
            restart_gateway,
            gateway_failure,
            save_gateway_connection,
            open_external_url,
            native_settings_state,
            set_login_start,
            request_notification_permission,
            tunnel_status,
            download_cloudflared,
            start_tunnel,
            stop_tunnel,
            check_for_update,
            list_codex_instances,
            list_cli_agents,
            write_widget_snapshot,
        ])
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            app.manage(SecretStore::new(dir.join(SECRETS_FILE)));
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build mahoquot mobile")
        .run(|_app, _event| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &tempfile::TempDir) -> SecretStore {
        SecretStore::new(dir.path().join(SECRETS_FILE))
    }

    #[test]
    fn the_widget_snapshot_replaces_the_previous_one() {
        let dir = tempfile::tempdir().unwrap();
        write_snapshot_file(dir.path(), &serde_json::json!({ "version": 1, "n": 1 })).unwrap();
        write_snapshot_file(dir.path(), &serde_json::json!({ "version": 1, "n": 2 })).unwrap();

        let raw = fs::read_to_string(dir.path().join(WIDGET_SNAPSHOT_FILE)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["n"], 2);
        assert!(!dir.path().join("widget-snapshot.json.tmp").exists());
    }

    #[test]
    fn a_key_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let account = secret_account(
            SecretKind::ManagementKey,
            "http://127.0.0.1:18801/",
            "default",
        );
        open(&dir).write(&account, "sk-test").unwrap();

        let reopened = open(&dir);
        assert_eq!(reopened.read(&account).unwrap(), Some("sk-test".into()));
    }

    #[test]
    fn endpoints_differing_only_by_trailing_slash_share_a_secret() {
        let bare = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        let slashed = secret_account(SecretKind::ManagementKey, "HTTP://HOST:18801/", "default");
        assert_eq!(bare, slashed);
    }

    #[test]
    fn profiles_do_not_share_a_secret() {
        let a = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        let b = secret_account(SecretKind::ManagementKey, "http://host:18801", "work");
        assert_ne!(a, b);
    }

    #[test]
    fn totp_and_management_key_are_separate_accounts() {
        let key = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        let totp = secret_account(SecretKind::Totp, "http://host:18801", "default");
        assert_ne!(key, totp);
    }

    #[test]
    fn deleting_removes_the_persisted_value() {
        let dir = tempfile::tempdir().unwrap();
        let account = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        let store = open(&dir);
        store.write(&account, "sk-test").unwrap();
        store.delete(&account).unwrap();

        assert_eq!(open(&dir).read(&account).unwrap(), None);
    }

    #[test]
    fn a_later_write_replaces_the_earlier_value() {
        let dir = tempfile::tempdir().unwrap();
        let account = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        let store = open(&dir);
        store.write(&account, "first").unwrap();
        store.write(&account, "second").unwrap();

        assert_eq!(open(&dir).read(&account).unwrap(), Some("second".into()));
    }

    #[cfg(unix)]
    #[test]
    fn the_secret_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let account = secret_account(SecretKind::ManagementKey, "http://host:18801", "default");
        open(&dir).write(&account, "sk-test").unwrap();

        let mode = fs::metadata(dir.path().join(SECRETS_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
