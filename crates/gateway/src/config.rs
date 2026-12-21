use std::net::IpAddr;
use std::path::PathBuf;

use mahoquot_types::Strategy;

use crate::inbound::ApiKeys;
use crate::management::settings::{RemoteManagement, RoutingSettings, Settings};

pub fn resolve_bind_addr(cli: Option<String>, env: Option<String>) -> String {
    env.or(cli).unwrap_or_else(|| "127.0.0.1".to_string())
}

pub fn should_warn_for_unauthenticated_bind(bind_addr: &str, api_keys_empty: bool) -> bool {
    if !api_keys_empty {
        return false;
    }

    let is_loopback = bind_addr.eq_ignore_ascii_case("localhost")
        || bind_addr
            .parse::<IpAddr>()
            .is_ok_and(|addr| addr.is_loopback());

    !is_loopback
}

/// Added to each provider's fixed loopback callback port. Production uses 0 so
/// the official ports are unchanged; tests shift the whole set into a free range
/// so the suite does not depend on a port the host may already be forwarding.
pub const DEFAULT_OAUTH_CALLBACK_PORT_OFFSET: u16 = 0;

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub port: u16,
    pub auth_dir: PathBuf,
    pub strategy: Strategy,
    pub max_failover: usize,
    pub log_level: String,
    pub api_keys: ApiKeys,
    pub models_env: Option<String>,
    pub refresh_url: String,
    pub auth_refresh_enabled: bool,
    pub usage_poll_secs: u64,
    pub config_path: PathBuf,
    pub catalog_cache_path: Option<PathBuf>,
    pub history_queue_capacity: usize,
    pub history_batch_size: usize,
    /// Ceiling on concurrently admitted upstream inference requests. Held for
    /// the downstream body lifetime, so it is an overload ceiling (immediate
    /// retryable 503 past it), not a normal-path limit. Sized well above real
    /// concurrency so ordinary bursts never reach it.
    pub max_concurrent_inference: usize,
    /// Base for the browser-redirect OAuth callback ports. Production uses the
    /// provider-fixed loopback ports; tests point this at a free range so the
    /// suite never depends on a port the host may already be forwarding.
    pub oauth_callback_port_offset: u16,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            port: 0,
            auth_dir: PathBuf::new(),
            strategy: Strategy::default(),
            max_failover: 3,
            log_level: "info".to_string(),
            api_keys: ApiKeys::default(),
            models_env: None,
            refresh_url: mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string(),
            auth_refresh_enabled: true,
            usage_poll_secs: 120,
            config_path: PathBuf::new(),
            catalog_cache_path: None,
            history_queue_capacity: 1024,
            history_batch_size: 64,
            max_concurrent_inference: crate::state::MAX_CONCURRENT_INFERENCE_REQUESTS,
            oauth_callback_port_offset: DEFAULT_OAUTH_CALLBACK_PORT_OFFSET,
        }
    }
}

impl GatewayConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let port = std::env::var("GATEWAY_PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(18801);

        let auth_dir_str = std::env::var("AUTH_DIR")
            .map_err(|_| anyhow::anyhow!("AUTH_DIR environment variable is required"))?;
        let auth_dir = PathBuf::from(auth_dir_str);

        let strategy = match std::env::var("STRATEGY").as_deref() {
            Ok("fill_first") => Strategy::FillFirst,
            _ => Strategy::StrictRoundRobin,
        };

        let max_failover = std::env::var("MAX_FAILOVER")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(3);

        let log_level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());

        let api_keys = match std::env::var("API_KEYS") {
            Ok(val) => ApiKeys::from_env_value(&val),
            Err(_) => ApiKeys::default(),
        };

        let models_env = std::env::var("MODELS").ok();

        let refresh_url = std::env::var("REFRESH_URL")
            .unwrap_or_else(|_| mahoquot_providers::refresh::REFRESH_TOKEN_URL.to_string());

        let auth_refresh_enabled =
            !matches!(std::env::var("AUTH_REFRESH").as_deref(), Ok("false" | "0"));

        let config_path = std::env::var("CONFIG_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| auth_dir.join("config.yaml"));

        let usage_poll_secs = std::env::var("USAGE_POLL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(120);
        let history_queue_capacity = std::env::var("HISTORY_QUEUE_CAPACITY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(1024);
        let history_batch_size = std::env::var("HISTORY_BATCH_SIZE")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(64);
        let max_concurrent_inference = std::env::var("MAX_CONCURRENT_INFERENCE")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(crate::state::MAX_CONCURRENT_INFERENCE_REQUESTS);
        let oauth_callback_port_offset = std::env::var("MAHOQUOT_OAUTH_CALLBACK_PORT_OFFSET")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(DEFAULT_OAUTH_CALLBACK_PORT_OFFSET);

        Ok(Self {
            config_path,
            catalog_cache_path: std::env::var("MAHOQUOT_CACHE_DIR")
                .ok()
                .map(|dir| PathBuf::from(dir).join("models-v1.signed.json")),
            usage_poll_secs,
            port,
            auth_dir,
            strategy,
            max_failover,
            log_level,
            api_keys,
            models_env,
            refresh_url,
            auth_refresh_enabled,
            history_queue_capacity,
            history_batch_size,
            max_concurrent_inference,
            oauth_callback_port_offset,
        })
    }

    /// The environment-derived document used when no `config.yaml` exists yet,
    /// so a deployment that only sets env vars keeps working unchanged.
    pub fn as_settings(&self) -> Settings {
        Settings {
            port: self.port,
            auth_dir: self.auth_dir.display().to_string(),
            max_retry_credentials: self.max_failover,
            routing: RoutingSettings {
                strategy: match self.strategy {
                    Strategy::FillFirst => "fill-first".to_string(),
                    Strategy::StrictRoundRobin => "round-robin".to_string(),
                },
                ..RoutingSettings::default()
            },
            remote_management: RemoteManagement {
                secret_key: String::new(),
                ..RemoteManagement::default()
            },
            api_keys: self.api_keys.values().to_vec(),
            ..Settings::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_bind_addr, should_warn_for_unauthenticated_bind};

    #[test]
    fn bind_addr_defaults_to_loopback() {
        assert_eq!(resolve_bind_addr(None, None), "127.0.0.1");
    }

    #[test]
    fn explicit_cli_bind_addr_wins_over_default() {
        assert_eq!(
            resolve_bind_addr(Some("192.0.2.10".to_string()), None),
            "192.0.2.10"
        );
    }

    #[test]
    fn bind_addr_env_wins_over_cli() {
        assert_eq!(
            resolve_bind_addr(
                Some("192.0.2.10".to_string()),
                Some("198.51.100.20".to_string()),
            ),
            "198.51.100.20"
        );
    }

    #[test]
    fn unauthenticated_non_loopback_bind_requires_warning() {
        assert!(should_warn_for_unauthenticated_bind("0.0.0.0", true));
        assert!(!should_warn_for_unauthenticated_bind("127.0.0.1", true));
        assert!(!should_warn_for_unauthenticated_bind("::1", true));
        assert!(!should_warn_for_unauthenticated_bind("localhost", true));
        assert!(!should_warn_for_unauthenticated_bind("0.0.0.0", false));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(20)]
    fn kani_resolve_bind_addr_precedence() {
        let has_cli: bool = kani::any();
        let has_env: bool = kani::any();
        let cli = if has_cli {
            Some("192.0.2.10".to_string())
        } else {
            None
        };
        let env = if has_env {
            Some("198.51.100.20".to_string())
        } else {
            None
        };
        let resolved = resolve_bind_addr(cli, env);
        if has_env {
            assert_eq!(resolved, "198.51.100.20");
        } else if has_cli {
            assert_eq!(resolved, "192.0.2.10");
        } else {
            assert_eq!(resolved, "127.0.0.1");
        }
    }

    #[kani::proof]
    #[kani::unwind(16)]
    fn kani_should_warn_for_unauthenticated_bind() {
        let api_keys_empty: bool = kani::any();
        assert_eq!(should_warn_for_unauthenticated_bind("localhost", api_keys_empty), false);
        assert_eq!(should_warn_for_unauthenticated_bind("LOCALHOST", api_keys_empty), false);
        assert_eq!(should_warn_for_unauthenticated_bind("127.0.0.1", api_keys_empty), false);
        assert_eq!(should_warn_for_unauthenticated_bind("::1", api_keys_empty), false);
        assert_eq!(should_warn_for_unauthenticated_bind("0.0.0.0", api_keys_empty), api_keys_empty);
        assert_eq!(should_warn_for_unauthenticated_bind("::", api_keys_empty), api_keys_empty);
        assert_eq!(should_warn_for_unauthenticated_bind("", api_keys_empty), api_keys_empty);
    }
}
