use crate::management::settings::{ProviderProxyPolicy, Settings};
use reqwest::Url;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyRuntime {
    pub global_proxy_url: String,
    pub providers: BTreeMap<String, ProviderProxyPolicy>,
}

impl ProxyRuntime {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            global_proxy_url: settings.proxy_url.trim().to_string(),
            providers: settings.proxy_providers.clone(),
        }
    }

    /// True once at least one provider opted into proxying, which makes
    /// `proxy-providers` an allowlist instead of a stickiness modifier.
    pub fn scoped_routing_active(&self) -> bool {
        self.providers.values().any(|policy| policy.enabled)
    }

    pub fn session_proxy_url(
        &self,
        provider_name: &str,
        member_id: &str,
        now_unix: u64,
    ) -> Option<String> {
        let norm = provider_name.trim().to_ascii_lowercase();
        let policy = self
            .providers
            .get(&norm)
            .or_else(|| {
                self.providers.iter().find_map(|(k, v)| {
                    let k_norm = k.trim().to_ascii_lowercase();
                    if k_norm == norm
                        || (k_norm == "openai" && norm == "codex")
                        || (k_norm == "codex" && norm == "openai")
                        || (k_norm == "claude-code" && norm == "claude")
                        || (k_norm == "claude" && norm == "claude-code")
                    {
                        Some(v)
                    } else {
                        None
                    }
                })
            })
            .filter(|p| p.enabled)?;

        let raw_url = if !policy.url.trim().is_empty() {
            policy.url.trim()
        } else if !self.global_proxy_url.is_empty() {
            self.global_proxy_url.as_str()
        } else {
            return None;
        };

        if is_direct_or_none(raw_url) {
            return Some("direct".to_string());
        }

        Some(format_session_proxy_url(
            raw_url,
            member_id,
            policy.sticky,
            policy.ttl_secs,
            now_unix,
        ))
    }
}

/// Proxy for the shared client that every provider without its own policy
/// uses.
///
/// `proxy-providers` is an allowlist: as soon as one provider opts in, the
/// global `proxy-url` is just that allowlist's default address, so keeping it
/// on the shared client would silently push every other provider's egress
/// through the same proxy. With no provider opted in the URL keeps its
/// process-wide meaning.
pub fn base_proxy_url(settings: &Settings) -> Option<&str> {
    if settings
        .proxy_providers
        .values()
        .any(|policy| policy.enabled)
    {
        return None;
    }
    let url = settings.proxy_url.trim();
    if url.is_empty() || is_direct_or_none(url) {
        None
    } else {
        Some(url)
    }
}

pub fn format_session_proxy_url(
    base: &str,
    member_id: &str,
    sticky: bool,
    ttl_secs: u64,
    now_unix: u64,
) -> String {
    let parsed = match Url::parse(base) {
        Ok(u) => u,
        Err(_) => return base.to_string(),
    };

    let username = if sticky {
        let sanitized = sanitize_session_id(member_id);
        if let Some(ttl_secs) = std::num::NonZeroU64::new(ttl_secs) {
            let bucket =
                now_unix.saturating_add(session_phase_offset(&sanitized, ttl_secs.get())) / ttl_secs.get();
            format!("sess={sanitized}-b{bucket};any=1")
        } else {
            format!("sess={sanitized};any=1")
        }
    } else {
        "any=1".to_string()
    };

    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = parsed.path();
    let path = if path.is_empty() { "/" } else { path };

    format!("{scheme}://{username}:x@{host}{port}{path}")
}

/// Spreads sticky-session rotation evenly across the TTL window.
///
/// A bare `now / ttl` bucket flips for every account on the same global
/// instant, so the whole pool asks the egress proxy for a fresh session at
/// once. Every one of those needs a new WireGuard handshake, and a burst that
/// size trips the VPN provider's per-key association limit — after which *every*
/// slot fails to handshake and the proxy serves nothing until the limit clears.
/// Offsetting each session by a stable hash of its own id turns that
/// synchronized cliff into one rotation at a time.
fn session_phase_offset(session_id: &str, ttl_secs: u64) -> u64 {
    // FNV-1a: allocation-free and stable across processes and toolchain
    // releases, which `DefaultHasher` explicitly does not promise. A phase that
    // moved between restarts would re-synchronise the pool it exists to spread.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in session_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash % ttl_secs
}

pub fn sanitize_session_id(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.len() > 48 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        raw.hash(&mut hasher);
        let h = hasher.finish();
        format!("{}-{:08x}", &s[..32], h as u32)
    } else if s.is_empty() {
        "default".to_string()
    } else {
        s
    }
}

pub fn is_direct_or_none(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.eq_ignore_ascii_case("direct")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("no_proxy")
}

pub fn validate_proxy_url_candidate(url: &str) -> anyhow::Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() || is_direct_or_none(trimmed) {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("invalid proxy URL '{trimmed}': {e}"))?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        other => {
            return Err(anyhow::anyhow!(
                "unsupported proxy scheme '{other}' in '{trimmed}'"
            ))
        }
    }
    if parsed.host_str().is_none() {
        return Err(anyhow::anyhow!("proxy URL '{trimmed}' is missing host"));
    }
    if crate::loopback_guard::is_qa_loopback_only()
        && !crate::loopback_guard::is_literal_loopback_url(&parsed)
    {
        return Err(anyhow::anyhow!(
            "MAHOQUOT_QA_LOOPBACK_ONLY: proxy URL '{trimmed}' is not literal loopback"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProxyClientBuildError {
    #[error("failed to configure outbound proxy: {0}")]
    ProxyConfig(String),
    #[error("failed to build HTTP client: {0}")]
    BuildFailed(String),
}

#[derive(Clone)]
pub struct ProxySnapshot {
    pub runtime: Arc<ProxyRuntime>,
    pub default_client: reqwest::Client,
    pub direct_client: reqwest::Client,
    pub devin_default_client: reqwest::Client,
    pub devin_direct_client: reqwest::Client,
}

impl ProxySnapshot {
    pub fn from_settings(settings: &Settings) -> anyhow::Result<Self> {
        settings
            .validate_proxy_settings()
            .map_err(|e| anyhow::anyhow!("invalid proxy settings: {e}"))?;

        let base_proxy = base_proxy_url(settings);
        let default_client = build_http_client(base_proxy)
            .map_err(|e| anyhow::anyhow!("failed to build default client: {e}"))?;
        let direct_client = build_http_client(None)
            .map_err(|e| anyhow::anyhow!("failed to build direct client: {e}"))?;
        let devin_default_client = build_devin_http_client(base_proxy)
            .map_err(|e| anyhow::anyhow!("failed to build devin default client: {e}"))?;
        let devin_direct_client = build_devin_http_client(None)
            .map_err(|e| anyhow::anyhow!("failed to build devin direct client: {e}"))?;

        Ok(Self {
            runtime: Arc::new(ProxyRuntime::from_settings(settings)),
            default_client,
            direct_client,
            devin_default_client,
            devin_direct_client,
        })
    }
}

pub fn build_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    if let Some(url) = proxy_url {
        validate_proxy_url_candidate(url)?;
    }
    let mut builder = reqwest::Client::builder()
        // The native client negotiates HTTP/2 over ALPN. An HTTP/1.1-only
        // gateway reaches the same endpoints with a different transport shape,
        // which is observable upstream even when the request body matches.
        .connect_timeout(std::time::Duration::from_secs(15))
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Some(std::time::Duration::from_secs(30)))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(20))
        .http2_keep_alive_while_idle(true)
        .tcp_nodelay(true)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)));
    match proxy_url {
        Some(url) if !url.trim().is_empty() && !is_direct_or_none(url) => {
            let trimmed = url.trim();
            let proxy = reqwest::Proxy::all(trimmed)
                .map_err(|e| anyhow::anyhow!("failed to build proxy for '{trimmed}': {e}"))?;
            builder = builder.proxy(proxy);
        }
        _ => {
            builder = builder.no_proxy();
        }
    }
    builder = crate::loopback_guard::apply_qa_loopback_guard(builder);
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build reqwest client: {e}"))
}

pub fn build_decompressing_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    if let Some(url) = proxy_url {
        validate_proxy_url_candidate(url)?;
    }
    let mut builder = reqwest::Client::builder()
        .gzip(true)
        .deflate(true)
        .brotli(true)
        .zstd(true)
        // The native client negotiates HTTP/2 over ALPN. An HTTP/1.1-only
        // gateway reaches the same endpoints with a different transport shape,
        // which is observable upstream even when the request body matches.
        .connect_timeout(std::time::Duration::from_secs(15))
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Some(std::time::Duration::from_secs(30)))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(20))
        .http2_keep_alive_while_idle(true)
        .tcp_nodelay(true)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)));
    match proxy_url {
        Some(url) if !url.trim().is_empty() && !is_direct_or_none(url) => {
            let trimmed = url.trim();
            let proxy = reqwest::Proxy::all(trimmed)
                .map_err(|e| anyhow::anyhow!("failed to build proxy for '{trimmed}': {e}"))?;
            builder = builder.proxy(proxy);
        }
        _ => {
            builder = builder.no_proxy();
        }
    }
    builder = crate::loopback_guard::apply_qa_loopback_guard(builder);
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build reqwest client: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DevinClientBuildError {
    #[error("failed to configure outbound proxy")]
    ProxyConfig,
    #[error("failed to build Devin HTTP/1.1 client")]
    BuildFailed,
}

pub fn build_devin_http_client(
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, DevinClientBuildError> {
    if let Some(url) = proxy_url {
        validate_proxy_url_candidate(url).map_err(|_| DevinClientBuildError::ProxyConfig)?;
    }
    let mut builder = reqwest::Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
        .pool_max_idle_per_host(32)
        .tcp_nodelay(true);
    match proxy_url {
        Some(url) if !url.trim().is_empty() && !is_direct_or_none(url) => {
            let trimmed = url.trim();
            let proxy =
                reqwest::Proxy::all(trimmed).map_err(|_| DevinClientBuildError::ProxyConfig)?;
            builder = builder.proxy(proxy);
        }
        _ => {
            builder = builder.no_proxy();
        }
    }
    builder = crate::loopback_guard::apply_qa_loopback_guard(builder);
    builder
        .build()
        .map_err(|_| DevinClientBuildError::BuildFailed)
}

pub fn build_devin_discovery_client(
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, DevinClientBuildError> {
    build_devin_http_client(proxy_url)
}

/// `auth.x.ai` is not reachable through the egress proxy. Token refresh and
/// authorization-code exchange for this provider must use the direct client
/// even when inference traffic is proxied. A failed refresh otherwise leaves
/// an expired access token that the quota poll reports as a permanent
/// credential rejection.
pub fn token_endpoint_bypasses_egress_proxy(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("xai")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn settings_with(
        proxy_url: &str,
        providers: BTreeMap<String, ProviderProxyPolicy>,
    ) -> Settings {
        Settings {
            proxy_url: proxy_url.to_string(),
            proxy_providers: providers,
            ..Settings::default()
        }
    }

    #[test]
    fn base_proxy_is_global_when_no_provider_opted_in() {
        let settings = settings_with("http://127.0.0.1:3128", BTreeMap::new());
        assert_eq!(base_proxy_url(&settings), Some("http://127.0.0.1:3128"));
    }

    #[test]
    fn base_proxy_is_direct_when_a_provider_opted_in() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                ..ProviderProxyPolicy::default()
            },
        );
        let settings = settings_with("http://127.0.0.1:3128", providers);
        // The opted-in provider still resolves the global URL as its address.
        assert_eq!(base_proxy_url(&settings), None);
        assert!(ProxyRuntime::from_settings(&settings)
            .session_proxy_url("cline", "acc1", 1000)
            .is_some());
        assert_eq!(
            ProxyRuntime::from_settings(&settings).session_proxy_url("antigravity", "acc1", 1000),
            None
        );
    }

    #[test]
    fn base_proxy_is_global_when_every_provider_policy_is_disabled() {
        let mut providers = BTreeMap::new();
        providers.insert("cline".to_string(), ProviderProxyPolicy::default());
        let settings = settings_with("http://127.0.0.1:3128", providers);
        assert_eq!(base_proxy_url(&settings), Some("http://127.0.0.1:3128"));
    }

    #[test]
    fn policy_disabled_returns_none() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: false,
                sticky: true,
                ttl_secs: 0,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        assert_eq!(runtime.session_proxy_url("cline", "acc1", 1000), None);
    }

    #[test]
    fn policy_enabled_sticky_ttl_zero() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: true,
                ttl_secs: 0,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        let url = runtime
            .session_proxy_url("cline", "acc1", 1000)
            .expect("url");
        assert_eq!(url, "http://sess=acc1;any=1:x@127.0.0.1:3128/");
    }

    #[test]
    fn policy_enabled_sticky_ttl_buckets() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: true,
                ttl_secs: 600,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        // acc1's own window start, so the assertions do not depend on where its
        // phase offset happens to fall.
        let offset = session_phase_offset("acc1", 600);
        let start = 600 * 3 - offset;
        let url1 = runtime.session_proxy_url("cline", "acc1", start).unwrap();
        let url2 = runtime
            .session_proxy_url("cline", "acc1", start + 599)
            .unwrap();
        let url3 = runtime
            .session_proxy_url("cline", "acc1", start + 600)
            .unwrap();

        assert_eq!(url1, "http://sess=acc1-b3;any=1:x@127.0.0.1:3128/");
        assert_eq!(url2, url1, "same window keeps the same sticky session");
        assert_eq!(url3, "http://sess=acc1-b4;any=1:x@127.0.0.1:3128/");
    }

    #[test]
    fn sticky_rotation_is_phase_spread_across_accounts() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: true,
                ttl_secs: 600,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };

        // Every account rotating on one instant is what stampedes the egress
        // pool, so no second may carry more than a small share of a 60-account
        // fleet's rotations.
        let accounts: Vec<String> = (0..60).map(|i| format!("cline-user-{i:04}")).collect();
        let mut rotations_per_second = BTreeMap::new();
        for account in &accounts {
            let mut previous = runtime
                .session_proxy_url("cline", account, 100_000)
                .unwrap();
            for second in 100_001..100_601u64 {
                let current = runtime.session_proxy_url("cline", account, second).unwrap();
                if current != previous {
                    *rotations_per_second.entry(second).or_insert(0usize) += 1;
                    previous = current;
                }
            }
        }

        assert_eq!(
            rotations_per_second.values().sum::<usize>(),
            accounts.len(),
            "each account rotates exactly once per TTL window"
        );
        let busiest = rotations_per_second.values().copied().max().unwrap_or(0);
        assert!(
            busiest <= 3,
            "rotations must stay spread across the window, busiest second had {busiest}"
        );
    }

    #[test]
    fn session_phase_offset_is_stable_and_bounded() {
        for id in ["acc1", "cline-user-ofz76h06-superwiki-net", ""] {
            let offset = session_phase_offset(id, 600);
            assert_eq!(
                offset,
                session_phase_offset(id, 600),
                "offset must be stable"
            );
            assert!(offset < 600, "offset must stay inside the TTL window");
        }
        assert_ne!(
            session_phase_offset("acc1", 600),
            session_phase_offset("acc2", 600)
        );
    }

    #[test]
    fn policy_non_sticky_uses_any_only() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: false,
                ttl_secs: 0,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        let url = runtime.session_proxy_url("cline", "acc1", 1000).unwrap();
        assert_eq!(url, "http://any=1:x@127.0.0.1:3128/");
    }

    #[test]
    fn policy_custom_url_override() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: true,
                ttl_secs: 0,
                url: "http://127.0.0.1:9999".to_string(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        let url = runtime.session_proxy_url("cline", "acc1", 1000).unwrap();
        assert_eq!(url, "http://sess=acc1;any=1:x@127.0.0.1:9999/");
    }

    #[test]
    fn sanitize_session_id_hashes_long_strings() {
        let long_id =
            "generic-cline-oauth-a3f834a97167decdd49292fefceccfca0e044cbcfe24c6d886b3bb64b1bf18a6";
        let sanitized = sanitize_session_id(long_id);
        assert!(sanitized.len() <= 48);
        assert!(sanitized.starts_with("generic-cline-oauth-a3f834a97167"));
    }

    #[tokio::test]
    async fn live_egress_integration_test() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: true,
                ttl_secs: 600,
                url: String::new(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        let proxy_url = runtime
            .session_proxy_url("cline", "user-orhnpy19@superwiki.net", 1726000000)
            .expect("proxy url");
        let client = build_http_client(Some(&proxy_url)).expect("client");
        let resp1 = client
            .get("https://api.ipify.org")
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await;
        if let Ok(r) = resp1 {
            let ip1 = r.text().await.unwrap_or_default();
            assert!(!ip1.is_empty());
            let resp2 = client
                .get("https://api.ipify.org")
                .timeout(std::time::Duration::from_secs(15))
                .send()
                .await
                .expect("second request");
            let ip2 = resp2.text().await.unwrap_or_default();
            assert_eq!(
                ip1, ip2,
                "sticky session should preserve exit IP across requests"
            );
        }
    }

    /// Drives a real TLS handshake against a local listener and asserts the
    /// client offers HTTP/2 in ALPN. `https_only` and an unknown certificate
    /// are the point: the ClientHello is what matters, not a completed request.
    #[tokio::test]
    async fn the_outbound_client_offers_http2_in_alpn() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");

        let recorded = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            buf.truncate(n);
            buf
        });

        let client = build_http_client(None).expect("client");
        let _ = client
            .get(format!("https://127.0.0.1:{}/", addr.port()))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await;

        let hello = recorded.await.expect("clienthello");
        assert!(!hello.is_empty(), "client did not attempt a TLS handshake");
        // The ALPN extension lists protocol names as length-prefixed bytes.
        assert!(
            hello.windows(3).any(|w| w == [0x02, b'h', b'2']),
            "ClientHello does not offer h2: {:?}",
            &hello[..hello.len().min(200)]
        );
    }

    #[test]
    fn test_direct_or_none_directive() {
        assert!(is_direct_or_none("direct"));
        assert!(is_direct_or_none("DIRECT"));
        assert!(is_direct_or_none("none"));
        assert!(is_direct_or_none("NONE"));
        assert!(is_direct_or_none("no_proxy"));
        assert!(is_direct_or_none("NO_PROXY"));
        assert!(!is_direct_or_none("http://127.0.0.1:3128"));
        assert!(!is_direct_or_none(""));
    }

    #[test]
    fn test_base_proxy_url_direct() {
        let settings = settings_with("direct", BTreeMap::new());
        assert_eq!(base_proxy_url(&settings), None);
        let settings_none = settings_with("none", BTreeMap::new());
        assert_eq!(base_proxy_url(&settings_none), None);
    }

    #[test]
    fn test_session_proxy_url_direct_directive() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: false,
                ttl_secs: 0,
                url: "direct".to_string(),
            },
        );
        let runtime = ProxyRuntime {
            global_proxy_url: "http://127.0.0.1:3128".to_string(),
            providers,
        };
        assert_eq!(
            runtime.session_proxy_url("cline", "acc1", 1000),
            Some("direct".to_string())
        );
    }

    #[test]
    fn test_validate_proxy_url_candidate() {
        assert!(validate_proxy_url_candidate("").is_ok());
        assert!(validate_proxy_url_candidate("direct").is_ok());
        assert!(validate_proxy_url_candidate("none").is_ok());
        assert!(validate_proxy_url_candidate("http://127.0.0.1:8080").is_ok());
        assert!(validate_proxy_url_candidate("socks5://127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url_candidate("ftp://127.0.0.1:21").is_err());
        assert!(validate_proxy_url_candidate("invalid-url-without-scheme").is_err());
    }

    #[test]
    fn test_proxy_snapshot_single_generation_and_validation() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "cline".to_string(),
            ProviderProxyPolicy {
                enabled: true,
                sticky: false,
                ttl_secs: 0,
                url: "http://127.0.0.1:18840".to_string(),
            },
        );
        let settings = settings_with("http://127.0.0.1:3128", providers);
        let snapshot = ProxySnapshot::from_settings(&settings).expect("snapshot build");
        assert_eq!(snapshot.runtime.global_proxy_url, "http://127.0.0.1:3128");
        assert!(snapshot.runtime.scoped_routing_active());
        assert_eq!(
            snapshot.runtime.session_proxy_url("cline", "acc1", 1000),
            Some("http://any=1:x@127.0.0.1:18840/".to_string())
        );

        // Pre-validation: invalid proxy URL causes build failure
        let bad_settings = settings_with("ftp://invalid-host", BTreeMap::new());
        assert!(ProxySnapshot::from_settings(&bad_settings).is_err());
    }

    #[test]
    fn xai_token_endpoint_bypasses_the_egress_proxy() {
        assert!(token_endpoint_bypasses_egress_proxy("xai"));
        assert!(token_endpoint_bypasses_egress_proxy("XAI"));
        assert!(!token_endpoint_bypasses_egress_proxy("claude"));
        assert!(!token_endpoint_bypasses_egress_proxy("codex"));
        assert!(!token_endpoint_bypasses_egress_proxy(""));
    }
}

#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    fn kani_bucket_arithmetic_no_overflow() {
        let now_unix: u64 = kani::any();
        let ttl_secs: u64 = kani::any();
        let phase: u64 = kani::any();
        kani::assume(ttl_secs > 0);
        kani::assume(phase < ttl_secs);
        let bucket = now_unix.saturating_add(phase) / ttl_secs;
        let _ = bucket;
    }
}
