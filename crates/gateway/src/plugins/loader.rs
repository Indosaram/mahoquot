use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use crate::plugins::abi::*;

pub trait PluginClient: Send + Sync {
    fn call(&self, method: &str, request: &[u8]) -> Result<Vec<u8>, PluginError>;
    fn shutdown(&self);
    fn try_shutdown(&self) -> Result<(), PluginError> {
        self.shutdown();
        Ok(())
    }
}

fn plugin_busy() -> PluginError {
    PluginError {
        code: "plugin_busy".into(),
        message: "plugin is draining or quiescing; retry unload".into(),
        retryable: true,
        http_status: Some(409),
    }
}

#[derive(Default)]
struct ClientLifecycle {
    closing: bool,
    active: usize,
    quiescing: bool,
    quiesced: Option<Result<(), PluginError>>,
    stopped: bool,
}

struct ManagedClient {
    inner: Arc<dyn PluginClient>,
    lifecycle: Arc<(Mutex<ClientLifecycle>, Condvar)>,
    unloading: Mutex<()>,
}

impl ManagedClient {
    fn new(inner: Arc<dyn PluginClient>) -> Self {
        Self {
            inner,
            lifecycle: Arc::new((Mutex::new(ClientLifecycle::default()), Condvar::new())),
            unloading: Mutex::new(()),
        }
    }
}

impl PluginClient for ManagedClient {
    fn call(&self, method: &str, request: &[u8]) -> Result<Vec<u8>, PluginError> {
        {
            let mut state = self.lifecycle.0.lock().unwrap();
            if state.closing {
                return Err(plugin_busy());
            }
            state.active += 1;
        }
        struct Admission<'a>(&'a ManagedClient);
        impl Drop for Admission<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lifecycle.0.lock().unwrap();
                state.active -= 1;
                if state.closing && state.active == 0 {
                    self.0.lifecycle.1.notify_all();
                }
            }
        }
        let _admission = Admission(self);
        self.inner.call(method, request)
    }

    fn shutdown(&self) {
        let _ = self.try_shutdown();
    }

    fn try_shutdown(&self) -> Result<(), PluginError> {
        self.shutdown_with_timeout(std::time::Duration::from_secs(2))
    }
}

impl ManagedClient {
    fn shutdown_with_timeout(&self, timeout: std::time::Duration) -> Result<(), PluginError> {
        let _unloading = self.unloading.try_lock().map_err(|_| plugin_busy())?;
        let mut state = self.lifecycle.0.lock().unwrap();
        if state.stopped {
            return Ok(());
        }
        // Admission and closing share one lock. Busy calls keep both code and host context alive.
        if state.active != 0 {
            return Err(plugin_busy());
        }
        state.closing = true;
        if !state.quiescing {
            state.quiescing = true;
            let inner = self.inner.clone();
            let lifecycle = self.lifecycle.clone();
            std::thread::spawn(move || {
                let result = inner.call(METHOD_PLUGIN_QUIESCE, b"{}").and_then(|bytes| {
                    let envelope: Envelope =
                        serde_json::from_slice(&bytes).map_err(|e| PluginError {
                            code: "invalid_quiesce_response".into(),
                            message: e.to_string(),
                            retryable: false,
                            http_status: Some(502),
                        })?;
                    if envelope.ok {
                        Ok(())
                    } else {
                        Err(envelope.error.unwrap_or_else(plugin_busy))
                    }
                });
                let mut state = lifecycle.0.lock().unwrap();
                state.quiesced = Some(result);
                lifecycle.1.notify_all();
            });
        }
        let (mut state, _) = self
            .lifecycle
            .1
            .wait_timeout_while(state, timeout, |s| s.quiesced.is_none())
            .unwrap();
        match state.quiesced.as_ref() {
            None => return Err(plugin_busy()),
            Some(Err(error)) => {
                let error = error.clone();
                state.closing = false;
                state.quiescing = false;
                state.quiesced = None;
                return Err(error);
            }
            Some(Ok(())) => {}
        }
        if state.stopped {
            return Ok(());
        }
        // Claim shutdown under the lock, but never invoke native callbacks under it.
        state.stopped = true;
        drop(state);
        self.inner.shutdown();
        Ok(())
    }
}

pub struct DynamicLibraryClient {
    handle: *mut c_void,
    api: CliproxyPluginApi,
    host_api: *mut CliproxyHostApi,
    host_ctx: *mut c_void,
    closed: AtomicBool,
    active_calls: Arc<AtomicUsize>,
}

unsafe impl Send for DynamicLibraryClient {}
unsafe impl Sync for DynamicLibraryClient {}

impl PluginClient for DynamicLibraryClient {
    fn call(&self, method: &str, request: &[u8]) -> Result<Vec<u8>, PluginError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(PluginError {
                code: "client_closed".to_string(),
                message: "plugin client is closed".to_string(),
                retryable: false,
                http_status: Some(500),
            });
        }
        let call_fn = match self.api.call {
            Some(f) => f,
            None => {
                return Err(PluginError {
                    code: "client_closed".to_string(),
                    message: "plugin client has no call entry point".to_string(),
                    retryable: false,
                    http_status: Some(500),
                });
            }
        };

        self.active_calls.fetch_add(1, Ordering::SeqCst);
        let _guard = CallGuard(self.active_calls.clone());

        let c_method = match CString::new(method) {
            Ok(c) => c,
            Err(e) => {
                return Err(PluginError {
                    code: "invalid_method".to_string(),
                    message: format!("invalid method string: {e}"),
                    retryable: false,
                    http_status: Some(400),
                });
            }
        };

        let mut response = CliproxyBuffer::default();
        let rc = unsafe {
            call_fn(
                c_method.as_ptr(),
                if request.is_empty() {
                    std::ptr::null()
                } else {
                    request.as_ptr()
                },
                request.len(),
                &mut response,
            )
        };

        let bytes = if !response.ptr.is_null() && response.len > 0 {
            let slice =
                unsafe { std::slice::from_raw_parts(response.ptr as *const u8, response.len) };
            slice.to_vec()
        } else {
            Vec::new()
        };

        if !response.ptr.is_null() {
            if let Some(free_fn) = self.api.free_buffer {
                unsafe { free_fn(response.ptr, response.len) };
            }
        }

        if rc != 0 {
            if let Ok(env) = serde_json::from_slice::<Envelope>(&bytes) {
                if !env.ok {
                    if let Some(err) = env.error {
                        return Err(err);
                    }
                }
            }
            return Err(PluginError {
                code: "plugin_call_failed".to_string(),
                message: format!(
                    "plugin call {method} returned {rc}: {}",
                    String::from_utf8_lossy(&bytes)
                ),
                retryable: false,
                http_status: Some(502),
            });
        }

        Ok(bytes)
    }

    fn shutdown(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(shutdown_fn) = self.api.shutdown {
            unsafe { shutdown_fn() };
        }
        if !self.handle.is_null() {
            unsafe {
                #[cfg(unix)]
                libc::dlclose(self.handle);
            }
        }
        if !self.host_api.is_null() {
            unsafe { drop(Box::from_raw(self.host_api)) };
        }
        if !self.host_ctx.is_null() {
            unsafe { drop(Box::from_raw(self.host_ctx as *mut HostContextData)) };
        }
    }
}

impl Drop for DynamicLibraryClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CallGuard(Arc<AtomicUsize>);

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct HostContextData {
    pub callback_id: usize,
    pub plugin_id: String,
    pub host: HostCallbackHandler,
}

unsafe extern "C" fn host_call_trampoline(
    host_ctx: *mut c_void,
    method: *const c_char,
    request: *const u8,
    request_len: usize,
    response: *mut CliproxyBuffer,
) -> i32 {
    if response.is_null() {
        return 1;
    }
    unsafe {
        (*response).ptr = std::ptr::null_mut();
        (*response).len = 0;
    }
    if host_ctx.is_null() || method.is_null() {
        return 1;
    }
    let ctx = unsafe { &*(host_ctx as *const HostContextData) };
    let method_str = match unsafe { CStr::from_ptr(method) }.to_str() {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let req_bytes = if !request.is_null() && request_len > 0 {
        unsafe { std::slice::from_raw_parts(request, request_len) }
    } else {
        &[]
    };

    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (ctx.host)(&ctx.plugin_id, method_str, req_bytes)
    })) {
        Ok(result) => result,
        Err(_) => return 1,
    };
    let out_bytes = match result {
        Ok(b) => b,
        Err(e) => {
            let env = Envelope::error(e.code, e.message, e.http_status);
            serde_json::to_vec(&env).unwrap_or_default()
        }
    };

    if !out_bytes.is_empty() {
        let len = out_bytes.len();
        let layout = std::alloc::Layout::from_size_align(len, 1).unwrap();
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            return 1;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(out_bytes.as_ptr(), ptr, len);
            (*response).ptr = ptr as *mut c_void;
            (*response).len = len;
        }
    }
    0
}

unsafe extern "C" fn host_free_trampoline(ptr: *mut c_void, len: usize) {
    if !ptr.is_null() && len > 0 {
        let Ok(layout) = std::alloc::Layout::from_size_align(len, 1) else {
            return;
        };
        unsafe { std::alloc::dealloc(ptr as *mut u8, layout) };
    }
}

pub struct LoadedPlugin {
    pub id: String,
    pub path: PathBuf,
    pub version: String,
    pub name: String,
    pub schema_version: u32,
    pub metadata: serde_json::Value,
    pub capabilities: serde_json::Value,
    pub client: Arc<dyn PluginClient>,
    pub active_calls: Arc<AtomicUsize>,
}

pub type HostCallbackHandler =
    Arc<dyn Fn(&str, &str, &[u8]) -> Result<Vec<u8>, PluginError> + Send + Sync>;

pub struct PluginHostInner {
    pub loaded: RwLock<HashMap<String, Arc<LoadedPlugin>>>,
    plugin_count: AtomicUsize,
    pub active_versions: RwLock<HashMap<String, String>>,
    pub load_errors: RwLock<HashMap<String, (PathBuf, PluginError)>>,
    pub host_callback_handler: HostCallbackHandler,
}

impl PluginHostInner {
    pub fn new(handler: HostCallbackHandler) -> Self {
        Self {
            loaded: RwLock::new(HashMap::new()),
            plugin_count: AtomicUsize::new(0),
            active_versions: RwLock::new(HashMap::new()),
            load_errors: RwLock::new(HashMap::new()),
            host_callback_handler: handler,
        }
    }

    pub fn handle_host_callback(
        &self,
        plugin_id: &str,
        method: &str,
        request: &[u8],
    ) -> Result<Vec<u8>, PluginError> {
        (self.host_callback_handler)(plugin_id, method, request)
    }

    pub fn unload_plugin(&self, id: &str) -> bool {
        self.try_unload_plugin(id).unwrap_or(false)
    }

    pub fn try_unload_plugin(&self, id: &str) -> Result<bool, PluginError> {
        let plugin = self.loaded.read().unwrap().get(id).cloned();
        if let Some(plugin) = plugin {
            plugin.client.try_shutdown()?;
            let mut loaded = self.loaded.write().unwrap();
            if !loaded
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, &plugin))
            {
                return Ok(false);
            }
            loaded.remove(id);
            self.plugin_count.store(loaded.len(), Ordering::Release);
            let mut versions = self.active_versions.write().unwrap();
            versions.remove(id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn is_plugin_busy(&self, id: &str) -> bool {
        if std::env::var("MAHOQUOT_QA_PLUGIN_BUSY")
            .map(|v| v == "1" || v == id)
            .unwrap_or(false)
        {
            return true;
        }
        let loaded = self.loaded.read().unwrap();
        if let Some(p) = loaded.get(id) {
            p.active_calls.load(Ordering::SeqCst) > 0
        } else {
            false
        }
    }

    pub fn record_load_error(&self, id: &str, path: PathBuf, err: PluginError) {
        let mut errors = self.load_errors.write().unwrap();
        errors.insert(id.to_string(), (path, err));
    }

    pub fn list_load_errors(&self) -> Vec<(String, PathBuf, PluginError)> {
        let errors = self.load_errors.read().unwrap();
        errors
            .iter()
            .map(|(id, (p, e))| (id.clone(), p.clone(), e.clone()))
            .collect()
    }

    pub fn clear_load_error(&self, id: &str) {
        let mut errors = self.load_errors.write().unwrap();
        errors.remove(id);
    }
}

pub struct PluginHost {
    pub inner: Arc<PluginHostInner>,
}

impl PluginHost {
    pub fn new(handler: HostCallbackHandler) -> Self {
        Self {
            inner: Arc::new(PluginHostInner::new(handler)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner.plugin_count.load(Ordering::Acquire) == 0
    }

    pub fn is_plugin_busy(&self, id: &str) -> bool {
        self.inner.is_plugin_busy(id)
    }

    pub fn record_load_error(&self, id: &str, path: PathBuf, err: PluginError) {
        self.inner.record_load_error(id, path, err);
    }

    pub fn list_load_errors(&self) -> Vec<(String, PathBuf, PluginError)> {
        self.inner.list_load_errors()
    }

    pub fn clear_load_error(&self, id: &str) {
        self.inner.clear_load_error(id);
    }

    pub fn unload_plugin(&self, id: &str) -> bool {
        self.inner.clear_load_error(id);
        self.inner.unload_plugin(id)
    }

    pub fn try_unload_plugin(&self, id: &str) -> Result<bool, PluginError> {
        let result = self.inner.try_unload_plugin(id)?;
        self.inner.clear_load_error(id);
        Ok(result)
    }

    pub fn load_plugin(
        &self,
        id: &str,
        path: &Path,
        version: &str,
    ) -> Result<Arc<LoadedPlugin>, PluginError> {
        let active_calls = Arc::new(AtomicUsize::new(0));
        let path_str = path.to_string_lossy().to_string();

        let c_path = CString::new(path_str.as_str()).map_err(|e| PluginError {
            code: "invalid_path".to_string(),
            message: format!("invalid library path: {e}"),
            retryable: false,
            http_status: Some(500),
        })?;

        #[cfg(unix)]
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        #[cfg(not(unix))]
        let handle: *mut c_void = std::ptr::null_mut();

        if handle.is_null() {
            #[cfg(unix)]
            let err_msg = unsafe {
                let err_ptr = libc::dlerror();
                if !err_ptr.is_null() {
                    CStr::from_ptr(err_ptr).to_string_lossy().to_string()
                } else {
                    "unknown dlopen error".to_string()
                }
            };
            #[cfg(not(unix))]
            let err_msg = "unsupported platform".to_string();

            return Err(PluginError {
                code: "dlopen_failed".to_string(),
                message: format!("dlopen {}: {}", path.display(), err_msg),
                retryable: false,
                http_status: Some(500),
            });
        }

        let sym_name = CString::new("cliproxy_plugin_init").unwrap();
        #[cfg(unix)]
        let init_sym = unsafe { libc::dlsym(handle, sym_name.as_ptr()) };
        #[cfg(not(unix))]
        let init_sym: *mut c_void = std::ptr::null_mut();

        if init_sym.is_null() {
            #[cfg(unix)]
            unsafe {
                libc::dlclose(handle)
            };
            return Err(PluginError {
                code: "missing_symbol".to_string(),
                message: format!("missing cliproxy_plugin_init in {}", path.display()),
                retryable: false,
                http_status: Some(500),
            });
        }

        let ctx_data = Box::into_raw(Box::new(HostContextData {
            callback_id: 1,
            plugin_id: id.to_string(),
            host: self.inner.host_callback_handler.clone(),
        }));

        let host_api = Box::into_raw(Box::new(CliproxyHostApi {
            abi_version: ABI_VERSION,
            host_ctx: ctx_data as *mut c_void,
            call: Some(host_call_trampoline),
            free_buffer: Some(host_free_trampoline),
        }));

        let mut plugin_api = CliproxyPluginApi::default();
        let init_fn: CliproxyPluginInitFn = unsafe { std::mem::transmute(init_sym) };
        let rc = unsafe { init_fn(host_api, &mut plugin_api) };

        if rc != 0 {
            unsafe {
                drop(Box::from_raw(host_api));
                drop(Box::from_raw(ctx_data));
                #[cfg(unix)]
                libc::dlclose(handle);
            }
            return Err(PluginError {
                code: "init_failed".to_string(),
                message: format!("cliproxy_plugin_init returned {rc}"),
                retryable: false,
                http_status: Some(500),
            });
        }

        if plugin_api.abi_version != ABI_VERSION {
            let ver = plugin_api.abi_version;
            if let Some(shutdown_fn) = plugin_api.shutdown {
                unsafe { shutdown_fn() };
            }
            unsafe {
                drop(Box::from_raw(host_api));
                drop(Box::from_raw(ctx_data));
                #[cfg(unix)]
                libc::dlclose(handle);
            }
            return Err(PluginError {
                code: "abi_mismatch".to_string(),
                message: format!(
                    "plugin ABI version {ver} is not supported (expected {ABI_VERSION})"
                ),
                retryable: false,
                http_status: Some(500),
            });
        }

        if plugin_api.call.is_none() || plugin_api.free_buffer.is_none() {
            if let Some(shutdown_fn) = plugin_api.shutdown {
                unsafe { shutdown_fn() };
            }
            unsafe {
                drop(Box::from_raw(host_api));
                drop(Box::from_raw(ctx_data));
                #[cfg(unix)]
                libc::dlclose(handle);
            }
            return Err(PluginError {
                code: "incomplete_api".to_string(),
                message: "plugin function table is incomplete".to_string(),
                retryable: false,
                http_status: Some(500),
            });
        }

        let client = Arc::new(DynamicLibraryClient {
            handle,
            api: plugin_api,
            host_api,
            host_ctx: ctx_data as *mut c_void,
            closed: AtomicBool::new(false),
            active_calls: active_calls.clone(),
        });

        self.register_plugin_client(id, path, version, client, active_calls)
    }

    pub fn register_plugin_client(
        &self,
        id: &str,
        path: &Path,
        version: &str,
        client: Arc<dyn PluginClient>,
        active_calls: Arc<AtomicUsize>,
    ) -> Result<Arc<LoadedPlugin>, PluginError> {
        let client: Arc<dyn PluginClient> = Arc::new(ManagedClient::new(client));
        let reg_bytes = client.call(METHOD_PLUGIN_REGISTER, b"{}")?;
        let reg_env: Envelope = serde_json::from_slice(&reg_bytes).map_err(|e| PluginError {
            code: "invalid_registration".to_string(),
            message: format!("decode registration envelope: {e}"),
            retryable: false,
            http_status: Some(500),
        })?;

        if !reg_env.ok {
            let err = reg_env.error.unwrap_or(PluginError {
                code: "registration_failed".to_string(),
                message: "plugin registration rejected".to_string(),
                retryable: false,
                http_status: Some(500),
            });
            return Err(err);
        }

        let reg_res = reg_env.result.unwrap_or_default();
        let schema_version = reg_res
            .get("schema_version")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(1);

        let metadata = reg_res
            .get("metadata")
            .cloned()
            .unwrap_or(serde_json::Value::Object(Default::default()));
        let capabilities = reg_res
            .get("capabilities")
            .cloned()
            .unwrap_or(serde_json::Value::Object(Default::default()));
        let name = metadata
            .get("Name")
            .or_else(|| metadata.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string();

        let loaded_plugin = Arc::new(LoadedPlugin {
            id: id.to_string(),
            path: path.to_path_buf(),
            version: version.to_string(),
            name,
            schema_version,
            metadata,
            capabilities,
            client,
            active_calls,
        });

        let displaced = {
            let mut loaded = self.inner.loaded.write().unwrap();
            let previous = loaded.insert(id.to_string(), loaded_plugin.clone());
            self.inner
                .plugin_count
                .store(loaded.len(), Ordering::Release);
            let mut versions = self.inner.active_versions.write().unwrap();
            versions.insert(id.to_string(), version.to_string());
            previous
        };
        if let Some(previous) = displaced {
            let _ = previous.client.try_shutdown();
        }

        Ok(loaded_plugin)
    }

    pub fn get_plugin(&self, id: &str) -> Option<Arc<LoadedPlugin>> {
        let loaded = self.inner.loaded.read().unwrap();
        loaded.get(id).cloned()
    }

    pub fn list_plugins(&self) -> Vec<Arc<LoadedPlugin>> {
        let loaded = self.inner.loaded.read().unwrap();
        let mut plugins: Vec<Arc<LoadedPlugin>> = loaded.values().cloned().collect();
        plugins.sort_by(|a, b| a.id.cmp(&b.id));
        plugins
    }
}

pub fn load_plugins_from_directory(host: &PluginHost, dir: &Path) {
    let ext = if cfg!(target_os = "macos") {
        ".dylib"
    } else if cfg!(target_os = "windows") {
        ".dll"
    } else {
        ".so"
    };

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) if name.ends_with(ext) => name,
            _ => continue,
        };

        let stem = &file_name[..file_name.len() - ext.len()];
        let (id, version) = if let Some((base, ver)) = stem.split_once("-v") {
            (base, ver)
        } else {
            (stem, "")
        };

        match host.load_plugin(id, &path, version) {
            Ok(p) => {
                host.clear_load_error(id);
                tracing::info!(plugin = %id, name = %p.name, path = %path.display(), "plugin loaded successfully");
            }
            Err(e) => {
                host.record_load_error(id, path.clone(), e.clone());
                tracing::warn!(plugin = %id, path = %path.display(), error = %e.message, "failed to load plugin");
            }
        }
    }
}

#[cfg(test)]
mod review_plugins_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    struct BlockingClient {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        block_method: &'static str,
        stopped: AtomicBool,
        reject: bool,
    }

    impl PluginClient for BlockingClient {
        fn call(&self, method: &str, _: &[u8]) -> Result<Vec<u8>, PluginError> {
            if method == self.block_method {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            let envelope = if self.reject && method == METHOD_PLUGIN_QUIESCE {
                Envelope::error("refused", "not quiescent", Some(409))
            } else {
                Envelope::success(serde_json::json!({}))
            };
            Ok(serde_json::to_vec(&envelope).unwrap())
        }
        fn shutdown(&self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    fn fixture(
        method: &'static str,
        reject: bool,
    ) -> (
        Arc<ManagedClient>,
        Arc<BlockingClient>,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
    ) {
        let (entered, received) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let inner = Arc::new(BlockingClient {
            entered,
            release: Mutex::new(released),
            block_method: method,
            stopped: AtomicBool::new(false),
            reject,
        });
        (
            Arc::new(ManagedClient::new(inner.clone())),
            inner,
            received,
            release,
        )
    }

    unsafe extern "C" fn ulw_gw5_shutdown_callback() {}

    #[test]
    fn ulw_gw5_host_context_does_not_retain_its_plugin_owner() {
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = calls.clone();
        let host = PluginHost::new(Arc::new(move |id, method, request| {
            if id != "fixture" || method != "callback" || request != b"request" {
                return Err(plugin_busy());
            }
            recorded.fetch_add(1, Ordering::SeqCst);
            Ok(b"response".to_vec())
        }));
        let owner = Arc::downgrade(&host.inner);
        let callback = Arc::downgrade(&host.inner.host_callback_handler);
        let context = Box::into_raw(Box::new(HostContextData {
            callback_id: 1,
            plugin_id: "fixture".into(),
            host: host.inner.host_callback_handler.clone(),
        }));
        let active_calls = Arc::new(AtomicUsize::new(0));
        let client = Arc::new(DynamicLibraryClient {
            handle: std::ptr::null_mut(),
            api: CliproxyPluginApi {
                shutdown: Some(ulw_gw5_shutdown_callback),
                ..Default::default()
            },
            host_api: std::ptr::null_mut(),
            host_ctx: context.cast(),
            closed: AtomicBool::new(false),
            active_calls: active_calls.clone(),
        });
        let client_weak = Arc::downgrade(&client);
        host.inner.loaded.write().unwrap().insert(
            "fixture".into(),
            Arc::new(LoadedPlugin {
                id: "fixture".into(),
                path: PathBuf::from("fixture"),
                version: "1".into(),
                name: "fixture".into(),
                schema_version: SCHEMA_VERSION,
                metadata: serde_json::json!({}),
                capabilities: serde_json::json!({}),
                client: client.clone(),
                active_calls,
            }),
        );
        drop(host);
        assert!(owner.upgrade().is_none());
        let mut response = CliproxyBuffer::default();
        let method = CString::new("callback").unwrap();
        assert_eq!(
            unsafe {
                host_call_trampoline(
                    context.cast(),
                    method.as_ptr(),
                    b"request".as_ptr(),
                    7,
                    &mut response,
                )
            },
            0
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(response.ptr.cast::<u8>(), response.len) },
            b"response"
        );
        unsafe { host_free_trampoline(response.ptr, response.len) };
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(client);
        assert!(client_weak.upgrade().is_none());
        assert!(callback.upgrade().is_none());
    }

    #[test]
    fn review_plugins_active_call_prevents_shutdown() {
        let (client, inner, entered, release) = fixture("work", false);
        let worker = client.clone();
        let call = std::thread::spawn(move || worker.call("work", b"{}"));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(client.try_shutdown().unwrap_err().code, "plugin_busy");
        assert!(!inner.stopped.load(Ordering::SeqCst));
        release.send(()).unwrap();
        call.join().unwrap().unwrap();
        client.call("other", b"{}").unwrap();
        client.try_shutdown().unwrap();
        assert!(inner.stopped.load(Ordering::SeqCst));
        assert!(client.call("work", b"{}").is_err());
    }

    #[test]
    fn review_plugins_quiesce_timeout_retains_client_and_closes_admission() {
        let (client, inner, entered, release) = fixture(METHOD_PLUGIN_QUIESCE, false);
        assert_eq!(
            client
                .shutdown_with_timeout(Duration::ZERO)
                .unwrap_err()
                .code,
            "plugin_busy"
        );
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!inner.stopped.load(Ordering::SeqCst));
        assert!(client.call("work", b"{}").is_err());
        release.send(()).unwrap();
        client.try_shutdown().unwrap();
        assert!(inner.stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn review_plugins_rejected_quiesce_preserves_callable_client() {
        let (client, inner, _, _) = fixture("never", true);
        assert_eq!(client.try_shutdown().unwrap_err().code, "refused");
        assert!(!inner.stopped.load(Ordering::SeqCst));
        client.call("work", b"{}").unwrap();
    }
}
