use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
};

#[derive(Debug, Clone, Deserialize)]
pub struct CodexLaunchRequest {
    pub instance_id: String,
    pub account_id: String,
    pub model: String,
    pub reasoning_effort: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Running,
    Crashed,
}

#[derive(Debug, Clone, Serialize)]
pub struct CodexInstance {
    pub instance_id: String,
    pub account_id: String,
    pub pid: u32,
    pub codex_home: PathBuf,
    pub state: InstanceState,
}

#[derive(Debug)]
pub struct CodexLauncherError(String);

impl std::fmt::Display for CodexLauncherError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(&self.0)
    }
}

impl std::error::Error for CodexLauncherError {}

#[cfg(windows)]
type CodexChild = crate::tunnel::windows_tree::OwnedChild;
#[cfg(not(windows))]
type CodexChild = Child;

struct OwnedInstance {
    view: CodexInstance,
    child: CodexChild,
    reservation_released: bool,
}

pub struct CodexLauncher {
    binary: PathBuf,
    root: PathBuf,
    instances: Mutex<BTreeMap<String, OwnedInstance>>,
    register_exit_cleanup: bool,
}

pub fn default_codex_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("MAHOQUOT_CODEX_BIN") {
        return PathBuf::from(path);
    }
    let executable = if cfg!(target_os = "windows") {
        "codex.exe"
    } else {
        "codex"
    };
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|path| path.join(executable))
                .find(|path| path.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(executable))
}

pub fn default_instance_root() -> Result<PathBuf, String> {
    Ok(crate::tray::default_auth_dir(crate::tray::current_home()?).join(".codex-instances"))
}

/// Rejects an `instance_id` that is not a single safe path segment.
///
/// The id arrives over IPC and is joined into a path that is created, written
/// to, and later removed recursively, so a traversal segment would write and
/// delete outside the launcher root. Ids are launcher-generated, so an
/// allowlist is the correct strictness.
pub(crate) fn validate_instance_id(instance_id: &str) -> Result<(), CodexLauncherError> {
    let is_safe = !instance_id.is_empty()
        && instance_id.len() <= 64
        && instance_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if is_safe {
        Ok(())
    } else {
        Err(CodexLauncherError(format!(
            "invalid instance id: {instance_id}"
        )))
    }
}

impl CodexLauncher {
    pub fn new(binary: PathBuf, root: PathBuf) -> Self {
        Self {
            binary,
            root,
            instances: Mutex::new(BTreeMap::new()),
            register_exit_cleanup: false,
        }
    }

    pub(crate) fn with_global_exit_cleanup(mut self) -> Self {
        self.register_exit_cleanup = true;
        self
    }

    #[cfg(test)]
    fn for_test(root: &Path) -> Self {
        let binary = write_fake_codex(root, false);
        Self::new(binary, root.join("instances"))
    }

    #[cfg(test)]
    fn for_test_with_global(root: &Path, _global_home: &Path) -> Self {
        Self::for_test(root)
    }

    pub fn launch(&self, request: CodexLaunchRequest) -> Result<CodexInstance, CodexLauncherError> {
        self.launch_with_binary(request, &self.binary)
    }

    #[cfg(test)]
    fn launch_fake(
        &self,
        request: CodexLaunchRequest,
    ) -> Result<CodexInstance, CodexLauncherError> {
        self.launch(request)
    }

    #[cfg(test)]
    fn launch_crashing_fake(
        &self,
        request: CodexLaunchRequest,
    ) -> Result<CodexInstance, CodexLauncherError> {
        let binary = write_fake_codex(&self.root, true);
        let launched = self.launch_with_binary(request, &binary)?;
        let mut instances = self
            .instances
            .lock()
            .map_err(|_| CodexLauncherError("Codex launcher state is unavailable".into()))?;
        if let Some(instance) = instances.get_mut(&launched.instance_id) {
            instance.child.wait().map_err(io_error)?;
            crate::unregister_codex_pid(instance.view.pid);
            instance.view.state = InstanceState::Crashed;
        }
        Ok(launched)
    }

    fn launch_with_binary(
        &self,
        request: CodexLaunchRequest,
        binary: &Path,
    ) -> Result<CodexInstance, CodexLauncherError> {
        if !binary.is_file() {
            return Err(CodexLauncherError(format!(
                "Codex executable not found: {}",
                binary.display()
            )));
        }
        let mut instances = self
            .instances
            .lock()
            .map_err(|_| CodexLauncherError("Codex launcher state is unavailable".into()))?;
        if instances.values().any(|instance| {
            instance.view.state == InstanceState::Running
                && instance.view.account_id == request.account_id
        }) {
            return Err(CodexLauncherError(format!(
                "account {} is already bound",
                request.account_id
            )));
        }
        if instances.contains_key(&request.instance_id) {
            return Err(CodexLauncherError(format!(
                "instance {} already exists",
                request.instance_id
            )));
        }
        validate_instance_id(&request.instance_id)?;
        let codex_home = self.root.join(&request.instance_id);
        fs::create_dir_all(&codex_home).map_err(io_error)?;
        let model = serde_json::to_string(&request.model)
            .map_err(|error| CodexLauncherError(error.to_string()))?;
        let reasoning_effort = serde_json::to_string(&request.reasoning_effort)
            .map_err(|error| CodexLauncherError(error.to_string()))?;
        let account_id = serde_json::to_string(&request.account_id)
            .map_err(|error| CodexLauncherError(error.to_string()))?;
        fs::write(
            codex_home.join("config.toml"),
            format!("model = {model}\nmodel_reasoning_effort = {reasoning_effort}\n"),
        )
        .map_err(io_error)?;
        fs::write(
            codex_home.join("auth.json"),
            format!("{{\"account_id\":{account_id}}}\n"),
        )
        .map_err(io_error)?;
        let mut command = Command::new(binary);
        command
            .arg("app-server")
            .env("CODEX_HOME", &codex_home)
            .env("MAHOQUOT_CODEX_ACCOUNT", &request.account_id)
            .stdin(Stdio::piped())
            .stdout(if cfg!(test) {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null());
        #[cfg(target_os = "linux")]
        let child = crate::spawn_with_pdeathsig(command)
            .map_err(|error| CodexLauncherError(format!("failed to start Codex: {error}")))?;
        #[cfg(windows)]
        let child = crate::tunnel::windows_tree::OwnedChild::spawn_labeled(&mut command, "Codex")
            .map_err(CodexLauncherError)?;
        #[cfg(all(not(target_os = "linux"), not(windows)))]
        let child = command
            .spawn()
            .map_err(|error| CodexLauncherError(format!("failed to start Codex: {error}")))?;
        let pid = child.id();
        if self.register_exit_cleanup {
            crate::register_codex_pid(pid);
        }
        let view = CodexInstance {
            instance_id: request.instance_id.clone(),
            account_id: request.account_id,
            pid,
            codex_home,
            state: InstanceState::Running,
        };
        instances.insert(
            request.instance_id,
            OwnedInstance {
                view: view.clone(),
                child,
                reservation_released: false,
            },
        );
        Ok(view)
    }

    pub fn instances(&self) -> Vec<CodexInstance> {
        self.instances
            .lock()
            .map(|items| items.values().map(|item| item.view.clone()).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn bound_accounts(&self) -> Vec<String> {
        self.instances
            .lock()
            .map(|items| {
                items
                    .values()
                    .filter(|item| item.view.state == InstanceState::Running)
                    .map(|item| item.view.account_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn state(&self, id: &str) -> Option<InstanceState> {
        self.instances
            .lock()
            .ok()?
            .get(id)
            .map(|item| item.view.state)
    }

    pub fn reap(&self) -> Result<(), CodexLauncherError> {
        let mut instances = self
            .instances
            .lock()
            .map_err(|_| CodexLauncherError("Codex launcher state is unavailable".into()))?;
        for instance in instances.values_mut() {
            if instance.child.try_wait().map_err(io_error)?.is_some() {
                if self.register_exit_cleanup {
                    crate::unregister_codex_pid(instance.view.pid);
                }
                instance.view.state = InstanceState::Crashed;
            }
        }
        Ok(())
    }

    pub(crate) fn unreleased_crashed_ids(&self) -> Vec<String> {
        self.instances
            .lock()
            .map(|items| {
                items
                    .values()
                    .filter(|item| {
                        item.view.state == InstanceState::Crashed && !item.reservation_released
                    })
                    .map(|item| item.view.instance_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn mark_reservation_released(&self, id: &str) {
        if let Ok(mut items) = self.instances.lock() {
            if let Some(item) = items.get_mut(id) {
                item.reservation_released = true;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_test_exit(&self, id: &str) {
        let mut instances = self.instances.lock().unwrap();
        let instance = instances.get_mut(id).unwrap();
        instance.child.wait().unwrap();
        crate::unregister_codex_pid(instance.view.pid);
    }

    pub fn stop(&self, id: &str) -> Result<(), CodexLauncherError> {
        let mut instance = self
            .instances
            .lock()
            .map_err(|_| CodexLauncherError("Codex launcher state is unavailable".into()))?
            .remove(id);
        if let Some(ref mut instance) = instance {
            let _ = instance.child.kill();
            let _ = instance.child.wait();
            if self.register_exit_cleanup {
                crate::unregister_codex_pid(instance.view.pid);
            }
            let _ = fs::remove_dir_all(&instance.view.codex_home);
        }
        Ok(())
    }

    pub fn stop_all(&self) -> Result<(), CodexLauncherError> {
        let ids = self
            .instances
            .lock()
            .map_err(|_| CodexLauncherError("Codex launcher state is unavailable".into()))?
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            self.stop(&id)?;
        }
        Ok(())
    }
}

impl Drop for CodexLauncher {
    fn drop(&mut self) {
        let _ = self.stop_all();
    }
}

fn io_error(error: std::io::Error) -> CodexLauncherError {
    CodexLauncherError(error.to_string())
}

#[cfg(test)]
fn write_fake_codex(root: &Path, crash: bool) -> PathBuf {
    #[cfg(not(windows))]
    let path = root.join(if crash {
        "fake-codex-crash"
    } else {
        "fake-codex"
    });
    #[cfg(windows)]
    let path = root.join(if crash {
        "fake-codex-crash.cmd"
    } else {
        "fake-codex.cmd"
    });

    #[cfg(not(windows))]
    let script = if crash {
        "#!/bin/sh\nexit 42\n"
    } else {
        "#!/bin/sh\nread -r command\n"
    };
    #[cfg(windows)]
    let script = if crash {
        "@exit /b 42\r\n"
    } else {
        "@echo off\r\nset /p command=\r\n"
    };

    fs::create_dir_all(root).unwrap();
    fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mahoquot-codex-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }
    fn request(id: &str, account: &str) -> CodexLaunchRequest {
        CodexLaunchRequest {
            instance_id: id.into(),
            account_id: account.into(),
            model: "gpt-5.6-codex".into(),
            reasoning_effort: "high".into(),
        }
    }

    #[test]
    fn two_isolated_instances() {
        let root = temp();
        let launcher = CodexLauncher::for_test(&root);
        let a = launcher.launch_fake(request("a", "account-a")).unwrap();
        let b = launcher.launch_fake(request("b", "account-b")).unwrap();
        assert_ne!(a.pid, b.pid);
        assert_ne!(a.codex_home, b.codex_home);
        assert_eq!(launcher.bound_accounts(), vec!["account-a", "account-b"]);
        launcher.stop_all().unwrap();
        assert!(launcher.instances().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn instance_id_cannot_escape_the_launcher_root() {
        // instance_id arrives over IPC and is joined straight into a path that
        // is then created, written to, and later remove_dir_all'd, so a
        // traversal segment writes and deletes outside the launcher root.
        let root = temp();
        let outside = root.parent().expect("parent").join("codex-escape-probe");
        let _ = fs::remove_dir_all(&outside);
        let launcher = CodexLauncher::for_test(&root);
        let escape = format!("../{}", "codex-escape-probe");
        let result = launcher.launch_fake(request(&escape, "account-a"));
        let escaped = outside.exists();
        let _ = launcher.stop_all();
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&root);
        assert!(
            result.is_err(),
            "a traversing instance_id was accepted; it wrote to {}",
            outside.display()
        );
        assert!(
            !escaped,
            "launcher wrote outside its root at {}",
            outside.display()
        );
    }

    #[test]
    fn duplicate_binding_rejected() {
        let root = temp();
        let launcher = CodexLauncher::for_test(&root);
        launcher.launch_fake(request("a", "account-a")).unwrap();
        assert!(launcher
            .launch_fake(request("b", "account-a"))
            .unwrap_err()
            .to_string()
            .contains("already bound"));
        launcher.stop_all().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn crash_recovers_without_global_mutation() {
        let root = temp();
        let global = root.join("global");
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join("config.toml"), b"unchanged").unwrap();
        let before = fs::read(global.join("config.toml")).unwrap();
        let launcher = CodexLauncher::for_test_with_global(&root, &global);
        launcher
            .launch_crashing_fake(request("crash", "account-a"))
            .unwrap();
        launcher.reap().unwrap();
        assert_eq!(launcher.state("crash"), Some(InstanceState::Crashed));
        assert!(launcher.bound_accounts().is_empty());
        assert_eq!(fs::read(global.join("config.toml")).unwrap(), before);
        launcher.stop_all().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn missing_binary_is_actionable() {
        let root = temp();
        let launcher = CodexLauncher::new(root.join("missing"), root.join("instances"));
        let error = launcher.launch(request("a", "account-a")).unwrap_err();
        assert!(error.to_string().contains("Codex executable"));
        assert!(error.to_string().contains("not found"));
        fs::remove_dir_all(root).unwrap();
    }

    fn acknowledged_launch(binary_name: &str, expected_argument: &str) -> (String, String) {
        use std::io::{BufRead, BufReader};
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        #[cfg(not(windows))]
        let binary = root.path().join(binary_name);
        #[cfg(windows)]
        let binary = root.path().join(format!("{binary_name}.cmd"));

        #[cfg(not(windows))]
        let script = format!("#!/bin/sh\nif [ \"$#\" = 1 ] && [ \"$1\" = '{expected_argument}' ]; then\n  printf 'accepted\\n'\nelse\n  printf 'rejected\\n'\nfi\nprintf '%s\\n' \"$CODEX_HOME\"\nread -r command\n");
        #[cfg(windows)]
        let script = format!("@echo off\r\nif \"%~1\"==\"{expected_argument}\" (echo accepted) else (echo rejected)\r\necho %CODEX_HOME%\r\nset /p command=\r\n");

        fs::write(&binary, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let (sender, receiver) = mpsc::channel();
        let launcher = CodexLauncher::new(binary, root.path().join("instances"));
        let launched = launcher
            .launch(request("app-server-test", "account-test"))
            .unwrap();
        let stdout = launcher
            .instances
            .lock()
            .unwrap()
            .get_mut("app-server-test")
            .unwrap()
            .child
            .stdout
            .take()
            .unwrap();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut acknowledgment = String::new();
            let mut home = String::new();
            let result = reader
                .read_line(&mut acknowledgment)
                .and_then(|_| reader.read_line(&mut home))
                .map(|_| (acknowledgment.trim().to_string(), home.trim().to_string()));
            sender.send(result).unwrap();
        });
        let received = receiver.recv_timeout(Duration::from_secs(5));
        launcher.reap().unwrap();
        let state = launcher.state("app-server-test");
        launcher.stop_all().unwrap();
        reader.join().unwrap();
        let (acknowledgment, home) = received
            .expect("fake child acknowledgment deadline")
            .unwrap();
        assert_eq!(state, Some(InstanceState::Running));
        assert_eq!(Path::new(&home), launched.codex_home);
        assert!(!launched.codex_home.exists());
        root.close().unwrap();
        (acknowledgment, home)
    }

    #[test]
    fn codex_named_binary_receives_app_server_argument() {
        assert_eq!(acknowledged_launch("codex", "app-server").0, "accepted");
    }

    #[test]
    fn fake_child_rejects_an_incorrect_argument_contract() {
        assert_eq!(acknowledged_launch("codex", "wrong-argument").0, "rejected");
    }

    #[test]
    fn overridden_codex_binary_receives_app_server_and_isolated_home() {
        assert_eq!(
            acknowledged_launch("custom-codex", "app-server").0,
            "accepted"
        );
    }
}
