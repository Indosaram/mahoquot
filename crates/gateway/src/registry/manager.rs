use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use mahoquot_registry::{
    verify_catalog_envelope, CatalogEnvelope, CatalogSource, CatalogVersion, Keyring,
    RegistrySnapshot,
};
use serde::{Deserialize, Serialize};

use super::cache::LkgCache;
use super::error::CatalogError;
use crate::metrics::GatewayMetrics;

pub const DEFAULT_REMOTE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/Indosaram/mahoquot-proxy/model-catalog-v1/models-v1.json";
pub const DEFAULT_REMOTE_SIGNATURE_URL: &str =
    "https://raw.githubusercontent.com/Indosaram/mahoquot-proxy/model-catalog-v1/models-v1.json.sig";

/// Configuration for offline-first catalog loading, caching, and remote updates.
#[derive(Debug, Clone)]
pub struct CatalogConfig {
    /// Explicit path or directory for the Last-Known-Good (LKG) disk cache.
    pub cache_path: Option<PathBuf>,
    /// URL to fetch remote catalog payload (JSON).
    pub remote_catalog_url: Option<String>,
    /// URL to fetch remote detached signature envelope (.sig JSON).
    pub remote_signature_url: Option<String>,
    /// Keyring of trusted public keys for signature verification.
    pub keyring: Keyring,
    /// Allowed clock skew for timestamp checks in seconds.
    pub allowed_clock_skew_secs: u64,
    /// Timeout for remote HTTP operations.
    pub request_timeout: Duration,
    /// Maximum allowed HTTP response body size in bytes.
    pub max_response_bytes: usize,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            cache_path: None,
            remote_catalog_url: None,
            remote_signature_url: None,
            keyring: Keyring::embedded_default(),
            allowed_clock_skew_secs: 300,
            request_timeout: Duration::from_secs(10),
            max_response_bytes: 5 * 1024 * 1024,
        }
    }
}

/// Observable runtime status of the catalog manager.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogStatus {
    pub active_version: CatalogVersion,
    pub active_source: CatalogSource,
    pub lkg_version: Option<CatalogVersion>,
    pub generated_at: Option<u64>,
    pub loaded_at: u64,
    pub stale: bool,
    pub last_refresh_at: Option<u64>,
    pub last_refresh_success: bool,
    pub last_refresh_duration_ms: Option<u64>,
    pub last_rejection_reason: Option<String>,
    pub last_error: Option<String>,
    pub model_count: usize,
    pub provider_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshEnqueue {
    Accepted,
    Coalesced,
}

/// Manages the offline-first catalog lifecycle:
/// embedded -> LKG disk cache -> background remote signed update.
pub struct CatalogManager {
    config: CatalogConfig,
    active_snapshot: Arc<ArcSwap<RegistrySnapshot>>,
    settings: Arc<RwLock<Option<std::sync::Weak<crate::management::store::SettingsStore>>>>,
    apply_lock: Arc<std::sync::Mutex<()>>,
    lkg_cache: LkgCache,
    status: Arc<RwLock<CatalogStatus>>,
    http_client: reqwest::Client,
    proxy_snapshot: RwLock<Option<Arc<ArcSwap<crate::proxy_policy::ProxySnapshot>>>>,
    unified_runtime:
        Arc<RwLock<Option<std::sync::Weak<crate::runtime_state::UnifiedRuntimeState>>>>,
    last_sig_etag: Arc<RwLock<Option<String>>>,
    last_cat_etag: Arc<RwLock<Option<String>>>,
    refresh_in_flight: AtomicBool,
    refresh_completion_seq: AtomicU64,
    refresh_completed: tokio::sync::Notify,
    metrics: Arc<GatewayMetrics>,
}

/// Cloneable handle carrying only the fields needed to verify, persist to LKG,
/// and publish a catalog update on a blocking thread pool worker.
#[derive(Clone)]
struct ApplyHandle {
    config: CatalogConfig,
    active_snapshot: Arc<ArcSwap<RegistrySnapshot>>,
    settings: Arc<RwLock<Option<std::sync::Weak<crate::management::store::SettingsStore>>>>,
    apply_lock: Arc<std::sync::Mutex<()>>,
    lkg_cache: LkgCache,
    status: Arc<RwLock<CatalogStatus>>,
    unified_runtime:
        Arc<RwLock<Option<std::sync::Weak<crate::runtime_state::UnifiedRuntimeState>>>>,
}

impl ApplyHandle {
    fn apply_verified_update(
        &self,
        envelope: &CatalogEnvelope,
        canonical_payload: &[u8],
        now: u64,
    ) -> Result<Arc<RegistrySnapshot>, CatalogError> {
        let result = self.apply_update_inner(envelope, canonical_payload, now);
        if let Err(err) = &result {
            let mut status = self.status.write().unwrap();
            status.stale = true;
            status.last_refresh_at = Some(now);
            status.last_refresh_success = false;
            status.last_error = Some(err.to_string());
            status.last_rejection_reason = Some(rejection_reason(err).to_string());
        }
        result
    }

    fn apply_update_inner(
        &self,
        envelope: &CatalogEnvelope,
        canonical_payload: &[u8],
        now: u64,
    ) -> Result<Arc<RegistrySnapshot>, CatalogError> {
        let _apply = self.apply_lock.lock().unwrap();
        let settings = self
            .settings
            .read()
            .unwrap()
            .as_ref()
            .and_then(|s| s.upgrade());
        let _settings_write = settings.as_ref().map(|s| s.composition_lock());
        let current_active = self.active_snapshot.load();
        let lkg_ver = self.status.read().ok().and_then(|s| s.lkg_version);

        let mut verified_snapshot = verify_catalog_envelope(
            envelope,
            canonical_payload,
            &self.config.keyring,
            Some(current_active.version()),
            lkg_ver,
            now,
            self.config.allowed_clock_skew_secs,
        )?;

        verified_snapshot.source = CatalogSource::RemoteSigned;
        let new_snapshot = Arc::new(verified_snapshot);
        let composed = match settings.as_ref() {
            Some(settings) => Arc::new(
                settings
                    .current()
                    .validate_against_registry(&new_snapshot)
                    .map_err(|err| CatalogError::InvalidState(err.to_string()))?,
            ),
            None => new_snapshot.clone(),
        };
        let commit = || -> anyhow::Result<()> {
            self.lkg_cache
                .write_atomically(envelope, canonical_payload)?;
            self.active_snapshot.store(new_snapshot.clone());
            Ok(())
        };
        let runtime = self
            .unified_runtime
            .read()
            .unwrap()
            .as_ref()
            .and_then(|r| r.upgrade());
        if let Some(runtime) = runtime {
            runtime
                .update_registry_with_created_and_commit(
                    composed,
                    envelope.generated_at as i64,
                    commit,
                )
                .map_err(|err| CatalogError::InvalidState(err.to_string()))?;
        } else {
            commit().map_err(|err| CatalogError::InvalidState(err.to_string()))?;
        }

        // Update status
        if let Ok(mut status) = self.status.write() {
            status.active_version = new_snapshot.version();
            status.active_source = CatalogSource::RemoteSigned;
            status.lkg_version = Some(new_snapshot.version());
            status.generated_at = Some(envelope.generated_at);
            status.loaded_at = now;
            status.stale = false;
            status.last_refresh_at = Some(now);
            status.last_refresh_success = true;
            status.last_rejection_reason = None;
            status.last_error = None;
            status.model_count = new_snapshot.models().len();
            status.provider_count = new_snapshot.providers().len();
        }

        Ok(new_snapshot)
    }
}

pub type RuntimeCatalog = CatalogManager;

impl CatalogManager {
    pub fn bind_proxy(&self, proxy: Arc<ArcSwap<crate::proxy_policy::ProxySnapshot>>) {
        *self.proxy_snapshot.write().expect("proxy binding lock") = Some(proxy);
    }

    /// Boot the catalog manager synchronously following the offline-first loading order:
    /// 1. Embedded fallback catalog is loaded.
    /// 2. If valid LKG exists on disk with version >= embedded, LKG is adopted.
    /// 3. If LKG is missing or corrupted, falls back gracefully to embedded catalog without startup failure.
    pub fn boot(config: CatalogConfig, now: u64) -> Self {
        Self::boot_with_metrics(config, now, Arc::new(GatewayMetrics::default()))
    }

    pub fn boot_with_metrics(
        config: CatalogConfig,
        now: u64,
        metrics: Arc<GatewayMetrics>,
    ) -> Self {
        let embedded = mahoquot_registry::embedded_registry_snapshot()
            .expect("embedded catalog must be valid JSON and pass domain invariants");

        let lkg_path = config
            .cache_path
            .clone()
            .unwrap_or_else(LkgCache::default_path);
        let lkg_cache = LkgCache::new(lkg_path);

        let mut active = embedded.clone();
        let mut lkg_version = None;
        let mut generated_at = None;
        let mut last_error = None;

        match lkg_cache.load_with_generated_at(&config.keyring, now, config.allowed_clock_skew_secs)
        {
            Ok((lkg_snapshot, lkg_generated_at)) => {
                let lkg_ver = lkg_snapshot.version();
                generated_at = Some(lkg_generated_at);
                lkg_version = Some(lkg_ver);
                if lkg_ver >= embedded.version() {
                    active = lkg_snapshot;
                } else {
                    tracing::warn!(
                        "LKG catalog version ({lkg_ver}) is older than embedded version ({}); using embedded",
                        embedded.version()
                    );
                }
            }
            Err(CatalogError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    "No LKG catalog cache found at {}; booting with embedded catalog",
                    lkg_cache.path().display()
                );
            }
            Err(err) => {
                tracing::warn!(
                    "LKG catalog cache at {} is invalid or corrupted: {err}; falling back gracefully to embedded catalog",
                    lkg_cache.path().display()
                );
                last_error = Some(format!("LKG cache corrupted: {err}"));
            }
        }

        let status = CatalogStatus {
            active_version: active.version(),
            active_source: active.source(),
            lkg_version,
            generated_at,
            loaded_at: now,
            stale: last_error.is_some(),
            last_refresh_at: None,
            last_refresh_success: last_error.is_none(),
            last_refresh_duration_ms: None,
            last_rejection_reason: None,
            last_error,
            model_count: active.models().len(),
            provider_count: active.providers().len(),
        };
        record_cache_source(&metrics, active.source());

        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(config.request_timeout)
            .build()
            .unwrap_or_default();

        Self {
            config,
            active_snapshot: Arc::new(ArcSwap::from_pointee(active)),
            settings: Arc::new(RwLock::new(None)),
            apply_lock: Arc::new(std::sync::Mutex::new(())),
            lkg_cache,
            status: Arc::new(RwLock::new(status)),
            http_client,
            proxy_snapshot: RwLock::new(None),
            unified_runtime: Arc::new(RwLock::new(None)),
            last_sig_etag: Arc::new(RwLock::new(None)),
            last_cat_etag: Arc::new(RwLock::new(None)),
            refresh_in_flight: AtomicBool::new(false),
            refresh_completion_seq: AtomicU64::new(0),
            refresh_completed: tokio::sync::Notify::new(),
            metrics,
        }
    }

    /// Bind this catalog manager to the unified runtime state so updates are published atomically.
    pub fn bind_runtime(&self, runtime: &Arc<crate::runtime_state::UnifiedRuntimeState>) {
        if let Ok(mut slot) = self.unified_runtime.write() {
            *slot = Some(Arc::downgrade(runtime));
        }
    }

    pub fn bind_settings(&self, settings: &Arc<crate::management::store::SettingsStore>) {
        *self.settings.write().unwrap() = Some(Arc::downgrade(settings));
    }

    pub fn raw_snapshot(&self) -> Arc<RegistrySnapshot> {
        self.active_snapshot.load_full()
    }

    /// Read the currently active catalog snapshot lock-free.
    pub fn current_snapshot(&self) -> Arc<RegistrySnapshot> {
        if let Ok(slot) = self.unified_runtime.read() {
            if let Some(ref weak) = *slot {
                if let Some(runtime) = weak.upgrade() {
                    return runtime.load().registry.clone();
                }
            }
        }
        self.active_snapshot.load_full()
    }

    /// Return the active catalog version.
    pub fn active_version(&self) -> CatalogVersion {
        self.current_snapshot().version()
    }

    /// Return the active catalog source.
    pub fn active_source(&self) -> CatalogSource {
        self.current_snapshot().source()
    }

    /// Return the active catalog generated_at unix timestamp if known.
    pub fn active_created_unix(&self) -> u64 {
        self.status().generated_at.unwrap_or(0)
    }

    /// Return a copy of the current status.
    pub fn status(&self) -> CatalogStatus {
        self.status
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|_| CatalogStatus {
                active_version: self.active_version(),
                active_source: self.active_source(),
                lkg_version: None,
                generated_at: None,
                loaded_at: 0,
                stale: true,
                last_refresh_at: None,
                last_refresh_success: false,
                last_refresh_duration_ms: None,
                last_rejection_reason: Some("internal".to_string()),
                last_error: Some("poisoned status lock".to_string()),
                model_count: 0,
                provider_count: 0,
            })
    }

    /// Path to the LKG cache file on disk.
    pub fn lkg_path(&self) -> &Path {
        self.lkg_cache.path()
    }

    /// Whether the periodic refresh is due, given the configured interval and the
    /// last completed attempt. A never-attempted catalog is always due, which is
    /// what makes a booted gateway pick up a newer signed catalog on its own
    /// instead of serving the embedded snapshot until an operator POSTs.
    pub fn refresh_due(&self, now: u64, interval_secs: u64) -> bool {
        !self.refresh_in_flight()
            && refresh_is_due(self.status().last_refresh_at, now, interval_secs)
    }

    fn apply_handle(&self) -> ApplyHandle {
        ApplyHandle {
            config: self.config.clone(),
            active_snapshot: Arc::clone(&self.active_snapshot),
            settings: Arc::clone(&self.settings),
            apply_lock: Arc::clone(&self.apply_lock),
            lkg_cache: self.lkg_cache.clone(),
            status: Arc::clone(&self.status),
            unified_runtime: Arc::clone(&self.unified_runtime),
        }
    }

    /// Apply a verified remote catalog update:
    /// 1. Cryptographically verify signature, anti-downgrade threshold, timestamp skew, and domain invariants.
    /// 2. Write verified payload and envelope atomically to LKG disk cache via tempfile + sync + rename with 0600 mode.
    /// 3. Publish the new snapshot atomically into `active_snapshot`.
    /// 4. Update status.
    ///
    /// If verification or write fails, active snapshot and LKG cache remain unchanged.
    pub fn apply_verified_update(
        &self,
        envelope: &CatalogEnvelope,
        canonical_payload: &[u8],
        now: u64,
    ) -> Result<Arc<RegistrySnapshot>, CatalogError> {
        self.apply_handle()
            .apply_verified_update(envelope, canonical_payload, now)
    }

    pub fn refresh_in_flight(&self) -> bool {
        self.refresh_in_flight.load(Ordering::SeqCst)
    }

    pub fn refresh_completion_seq(&self) -> u64 {
        self.refresh_completion_seq.load(Ordering::SeqCst)
    }

    pub async fn wait_for_refresh_after(&self, sequence: u64) {
        loop {
            let notified = self.refresh_completed.notified();
            if self.refresh_completion_seq.load(Ordering::SeqCst) > sequence {
                return;
            }
            notified.await;
        }
    }

    pub fn enqueue_refresh(self: &Arc<Self>) -> RefreshEnqueue {
        if self
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.metrics
                .registry_refresh
                .rejected_coalesced
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                reason = "coalesced",
                "model registry refresh trigger rejected"
            );
            return RefreshEnqueue::Coalesced;
        }

        struct RefreshInFlightGuard(Arc<CatalogManager>);
        impl Drop for RefreshInFlightGuard {
            fn drop(&mut self) {
                self.0.refresh_in_flight.store(false, Ordering::SeqCst);
                self.0.refresh_completion_seq.fetch_add(1, Ordering::SeqCst);
                self.0.refresh_completed.notify_waiters();
            }
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = RefreshInFlightGuard(Arc::clone(&manager));
            let _ = manager.fetch_and_update().await;
        });
        RefreshEnqueue::Accepted
    }

    /// Fetch remote signed catalog and detached signature, verify them, and apply the update.
    pub async fn fetch_and_update(&self) -> Result<Arc<RegistrySnapshot>, CatalogError> {
        self.metrics
            .registry_refresh
            .attempts
            .fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let catalog_url = self
            .config
            .remote_catalog_url
            .as_deref()
            .unwrap_or(DEFAULT_REMOTE_CATALOG_URL);
        let signature_url = self
            .config
            .remote_signature_url
            .as_deref()
            .unwrap_or(DEFAULT_REMOTE_SIGNATURE_URL);

        validate_url(catalog_url)?;
        validate_url(signature_url)?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();

        let result = self
            .fetch_and_apply_inner(catalog_url, signature_url, now)
            .await;
        let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.metrics
            .registry_refresh
            .duration_milliseconds
            .fetch_add(duration_ms, Ordering::Relaxed);
        match &result {
            Ok(snapshot) => {
                self.metrics
                    .registry_refresh
                    .successes
                    .fetch_add(1, Ordering::Relaxed);
                record_cache_source(&self.metrics, snapshot.source());
                if let Ok(mut status) = self.status.write() {
                    status.last_refresh_duration_ms = Some(duration_ms);
                    status.last_refresh_at = Some(now);
                    status.last_refresh_success = true;
                    status.stale = false;
                    status.last_rejection_reason = None;
                    status.last_error = None;
                }
                tracing::info!(
                    outcome = "success",
                    duration_ms,
                    cache_source = %snapshot.source(),
                    "model registry refresh completed"
                );
            }
            // A pinned URL that was never published is the expected state of a
            // deployment running on the embedded catalog. Record the attempt so
            // the poller backs off to its interval, but leave the active catalog
            // healthy instead of raising a staleness signal.
            Err(CatalogError::RemoteUnpublished) => {
                if let Ok(mut status) = self.status.write() {
                    status.last_refresh_duration_ms = Some(duration_ms);
                    status.last_refresh_at = Some(now);
                    status.last_refresh_success = true;
                    status.stale = false;
                    status.last_rejection_reason = None;
                    status.last_error = None;
                }
                tracing::debug!(
                    outcome = "unpublished",
                    duration_ms,
                    "no signed catalog is published at the pinned URL; keeping the active catalog"
                );
                return Ok(self.current_snapshot());
            }
            Err(err) => {
                self.metrics
                    .registry_refresh
                    .errors
                    .fetch_add(1, Ordering::Relaxed);
                let reason = rejection_reason(err);
                if let Ok(mut status) = self.status.write() {
                    status.stale = true;
                    status.last_refresh_at = Some(now);
                    status.last_refresh_success = false;
                    status.last_refresh_duration_ms = Some(duration_ms);
                    status.last_rejection_reason = Some(reason.to_string());
                    status.last_error = Some(err.to_string());
                }
                tracing::warn!(
                    outcome = "error",
                    rejection_reason = reason,
                    duration_ms,
                    "model registry refresh failed"
                );
            }
        }
        result
    }

    async fn fetch_and_apply_inner(
        &self,
        catalog_url: &str,
        signature_url: &str,
        now: u64,
    ) -> Result<Arc<RegistrySnapshot>, CatalogError> {
        // 1. Fetch detached signature envelope with optional conditional GET
        let client = self
            .proxy_snapshot
            .read()
            .expect("proxy binding lock")
            .as_ref()
            .map(|proxy| proxy.load().default_client.clone())
            .unwrap_or_else(|| self.http_client.clone());
        let mut sig_req = client
            .get(signature_url)
            .timeout(self.config.request_timeout);
        if let Ok(guard) = self.last_sig_etag.read() {
            if let Some(ref etag) = *guard {
                sig_req = sig_req.header(reqwest::header::IF_NONE_MATCH, etag);
            }
        }

        let sig_resp = sig_req
            .send()
            .await
            .map_err(|e| CatalogError::Http(format!("failed to fetch signature: {e}")))?;

        if sig_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(self.current_snapshot());
        }
        if sig_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CatalogError::RemoteUnpublished);
        }

        let sig_resp = sig_resp
            .error_for_status()
            .map_err(|e| CatalogError::Http(format!("signature HTTP status error: {e}")))?;

        let sig_etag = sig_resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());

        let sig_bytes =
            read_stream_bounded_body(sig_resp, self.config.max_response_bytes, "signature").await?;

        let sig_text = String::from_utf8(sig_bytes)
            .map_err(|e| CatalogError::Http(format!("signature not UTF-8: {e}")))?;
        let envelope = CatalogEnvelope::from_json(&sig_text)?;

        // 2. Fetch catalog payload with optional conditional GET
        let mut cat_req = client.get(catalog_url).timeout(self.config.request_timeout);
        if let Ok(guard) = self.last_cat_etag.read() {
            if let Some(ref etag) = *guard {
                cat_req = cat_req.header(reqwest::header::IF_NONE_MATCH, etag);
            }
        }

        let cat_resp = cat_req
            .send()
            .await
            .map_err(|e| CatalogError::Http(format!("failed to fetch catalog: {e}")))?;

        if cat_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(self.current_snapshot());
        }
        if cat_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CatalogError::RemoteUnpublished);
        }

        let cat_resp = cat_resp
            .error_for_status()
            .map_err(|e| CatalogError::Http(format!("catalog HTTP status error: {e}")))?;

        let cat_etag = cat_resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());

        let payload_bytes =
            read_stream_bounded_body(cat_resp, self.config.max_response_bytes, "catalog").await?;

        // 3. Verify and atomically apply
        if envelope.catalog_version == self.active_version() {
            // Equal version re-fetch: verify signature and treat as successful up-to-date no-op
            verify_catalog_envelope(
                &envelope,
                &payload_bytes,
                &self.config.keyring,
                None,
                None,
                now,
                self.config.allowed_clock_skew_secs,
            )?;
            if let (Ok(mut s_guard), Ok(mut c_guard)) =
                (self.last_sig_etag.write(), self.last_cat_etag.write())
            {
                *s_guard = sig_etag;
                *c_guard = cat_etag;
            }
            return Ok(self.current_snapshot());
        }

        let handle = self.apply_handle();
        let result = tokio::task::spawn_blocking(move || {
            handle.apply_verified_update(&envelope, &payload_bytes, now)
        })
        .await
        .map_err(|err| CatalogError::InvalidState(format!("catalog apply task failed: {err}")))?;
        if result.is_ok() {
            if let (Ok(mut s_guard), Ok(mut c_guard)) =
                (self.last_sig_etag.write(), self.last_cat_etag.write())
            {
                *s_guard = sig_etag;
                *c_guard = cat_etag;
            }
        }
        result
    }
}

async fn read_stream_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, CatalogError> {
    if let Some(content_length) = resp.content_length() {
        if content_length > max_bytes as u64 {
            return Err(CatalogError::Http(format!(
                "{context} body size {content_length} exceeds cap {max_bytes}"
            )));
        }
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CatalogError::Http(format!("failed to read {context} bytes: {e}")))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CatalogError::Http(format!(
                "{context} body size {} exceeds cap {max_bytes}",
                body.len().saturating_add(chunk.len())
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn rejection_reason(error: &CatalogError) -> &'static str {
    match error {
        CatalogError::Io(_) => "io",
        CatalogError::Serialization(_) => "serialization",
        CatalogError::Registry(_) => "registry",
        CatalogError::Verification(_) => "verification",
        CatalogError::Http(_) => "http",
        CatalogError::RemoteUnpublished => "unpublished",
        CatalogError::InvalidState(_) => "invalid_state",
    }
}

fn record_cache_source(metrics: &GatewayMetrics, source: CatalogSource) {
    let counter = match source {
        CatalogSource::EmbeddedFallback => &metrics.registry_refresh.source_embedded_fallback,
        CatalogSource::LkgCache => &metrics.registry_refresh.source_lkg_cache,
        CatalogSource::RemoteSigned => &metrics.registry_refresh.source_remote_signed,
        CatalogSource::Discovered => &metrics.registry_refresh.source_discovered,
        CatalogSource::LocalOverride => &metrics.registry_refresh.source_local_override,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

fn validate_url(url_str: &str) -> Result<(), CatalogError> {
    let parsed = reqwest::Url::parse(url_str)
        .map_err(|e| CatalogError::Http(format!("invalid catalog URL '{url_str}': {e}")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CatalogError::Http(
            "catalog URL must not contain credentials".to_string(),
        ));
    }

    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            // Allow loopback / localhost for local test environments
            let host = parsed.host_str().unwrap_or_default();
            if host == "127.0.0.1" || host == "localhost" || host == "::1" {
                Ok(())
            } else {
                Err(CatalogError::Http(format!(
                    "insecure HTTP URL not allowed for remote catalog: {url_str}"
                )))
            }
        }
        other => Err(CatalogError::Http(format!(
            "unsupported URL scheme '{other}' in {url_str}"
        ))),
    }
}

/// Owns the periodic catalog refresh task so shutdown cancels it instead of
/// leaving it detached with a live `Arc<AppState>`.
pub struct CatalogRefreshHandle {
    stop: Arc<tokio::sync::Notify>,
    join: tokio::task::JoinHandle<()>,
}

impl CatalogRefreshHandle {
    /// Signals the loop to stop, then aborts and awaits the join under a bounded
    /// wait so a shutdown during an in-flight fetch never holds the process open.
    pub async fn shutdown(self) {
        self.stop.notify_one();
        self.join.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.join).await;
    }
}

/// How often the poller wakes to re-evaluate the configured refresh interval.
/// This is a check cadence, not the refresh interval itself: settings are
/// re-read every tick so an operator toggling `refresh-enabled` or changing
/// `refresh-interval-secs` takes effect without restarting the gateway.
const CATALOG_REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Drives the periodic signed-catalog refresh that the offline-first lifecycle
/// documents (embedded -> LKG -> remote signed).
///
/// Without this loop nothing ever re-read the registry: the gateway booted on the
/// compile-time embedded snapshot and stayed there until an operator POSTed
/// `/v0/management/model-registry`, so a model added to the published catalog
/// never reached a running gateway.
///
/// The first tick fires immediately, which is what makes a fresh boot adopt a
/// newer signed catalog (or an existing LKG) on its own.
pub fn spawn_catalog_refresh_poller(
    state: Arc<crate::state::AppState>,
    check_every: Duration,
) -> CatalogRefreshHandle {
    let stop = Arc::new(tokio::sync::Notify::new());
    let stop_signal = Arc::clone(&stop);
    let join = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(check_every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = stop_signal.notified() => break,
            }
            // An absent `model-catalog` block is not "refresh disabled": the
            // settings defaults (enabled, pinned URLs, 3600s) are the contract,
            // so an operator who never wrote the block still gets updates.
            let settings = state
                .settings
                .current()
                .model_catalog
                .clone()
                .unwrap_or_default();
            if !settings.refresh_enabled {
                continue;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default();
            if state
                .catalog
                .refresh_due(now, settings.refresh_interval_secs)
            {
                let _ = state.catalog.enqueue_refresh();
            }
        }
    });
    CatalogRefreshHandle { stop, join }
}

/// The check cadence the gateway uses when it spawns the poller.
pub fn catalog_refresh_check_interval() -> Duration {
    CATALOG_REFRESH_CHECK_INTERVAL
}

/// Pure due check behind [`CatalogManager::refresh_due`].
///
/// A catalog that has never been refreshed is due immediately, so a boot adopts
/// a newer signed catalog or an existing LKG without waiting a full interval.
pub fn refresh_is_due(last_refresh_at: Option<u64>, now: u64, interval_secs: u64) -> bool {
    match last_refresh_at {
        None => true,
        Some(last) => now.saturating_sub(last) >= interval_secs,
    }
}

#[cfg(test)]
mod refresh_poll_tests {
    use super::*;

    #[tokio::test]
    async fn catalog_proxy_refresh_reads_replacement_snapshot_on_wire() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("proxy bind");
        let proxy_port = listener.local_addr().expect("proxy addr").port();
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let tx = tx.clone();
            async move {
                tx.send(uri.to_string()).await.expect("capture");
                axum::http::StatusCode::NOT_FOUND
            }
        });
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    stop_rx.await.expect("stop");
                })
                .await
                .expect("serve");
        });
        let manager = CatalogManager::boot(CatalogConfig::default(), 1_700_000_000);
        let mut settings = crate::management::settings::Settings {
            proxy_url: "http://127.0.0.1:18850".into(),
            ..Default::default()
        };
        let proxy = Arc::new(ArcSwap::from_pointee(
            crate::proxy_policy::ProxySnapshot::from_settings(&settings).expect("old snapshot"),
        ));
        manager.bind_proxy(Arc::clone(&proxy));
        settings.proxy_url = format!("http://127.0.0.1:{proxy_port}");
        proxy.store(Arc::new(
            crate::proxy_policy::ProxySnapshot::from_settings(&settings).expect("new snapshot"),
        ));
        let result = manager
            .fetch_and_apply_inner(
                "http://127.0.0.1:18851/catalog",
                "http://127.0.0.1:18851/catalog-signature-new",
                1_700_000_000,
            )
            .await;
        assert!(matches!(result, Err(CatalogError::RemoteUnpublished)));
        let captured = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("capture deadline")
            .expect("capture");
        assert!(captured.contains("/catalog-signature-new"));
        stop_tx.send(()).expect("shutdown");
        server.await.expect("join");
    }

    #[test]
    fn a_never_refreshed_catalog_is_due_immediately() {
        assert!(refresh_is_due(None, 1_700_000_000, 3600));
    }

    #[test]
    fn a_recent_refresh_holds_until_the_interval_elapses() {
        let last = 1_700_000_000u64;
        assert!(!refresh_is_due(Some(last), last + 3_599, 3600));
        assert!(refresh_is_due(Some(last), last + 3_600, 3600));
        assert!(refresh_is_due(Some(last), last + 7_200, 3600));
    }

    #[test]
    fn a_clock_that_moved_backwards_does_not_panic() {
        assert!(!refresh_is_due(Some(1_700_000_000), 1_699_999_000, 3600));
    }

    /// An absent `model-catalog` block must not disable refreshing: the settings
    /// defaults are the contract the poller falls back to.
    #[test]
    fn absent_catalog_settings_still_refresh_on_the_default_interval() {
        let settings = crate::management::settings::ModelCatalogSettings::default();
        assert!(settings.refresh_enabled);
        assert_eq!(settings.refresh_interval_secs, 3600);
        assert!(!settings.url.is_empty());
        assert!(!settings.signature_url.is_empty());
    }

    #[test]
    fn the_booted_manager_reports_the_first_refresh_as_due() {
        let manager = CatalogManager::boot(CatalogConfig::default(), 1_700_000_000);
        assert!(manager.status().last_refresh_at.is_none());
        assert!(manager.refresh_due(1_700_000_000, 3600));
    }
}
