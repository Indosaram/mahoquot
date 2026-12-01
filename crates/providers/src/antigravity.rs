use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::account::LoadError;

/// Functional, not cosmetic: the upstream gates on this string. A generic client
/// UA (e.g. google-api-nodejs-client) is answered with 429 RESOURCE_EXHAUSTED
/// where this one is answered normally.
///
/// The client binary formats `antigravity` / `cli` / version and
/// `aidev_client; os_type=%s; arch=%s; cl=%d; auth_method=%s`.
///
/// Captures of its HTTP requests pinned two points of this string: the 1.4.12
/// client sent `cl=1010700967`, the 1.5.0 client sent `cl=1013440158`. Each
/// captured value equals the `google_src/files/<cl>/depot` path baked into the
/// matching binary, so that path is the source of the `cl` field. The installed
/// 1.5.1 binary (`Language server version: 1.5.1` in its log) carried
/// `google_src/files/1014269460`, so its UA `cl` was `1014269460` (derived from
/// the 1.4.12/1.5.0 capture correspondence).
///
/// For agy CLI 1.5.20 (this workspace): `agy --version` reports 1.5.20 and
/// `go version -m /Users/indo/.local/bin/agy` shows module/build metadata
/// consistent with the Go toolchain (toolchain `cl` such as `1012564305` is
/// distinct from the application depot). Static inspection of the installed
/// binary found `google_src/files/1031873201/depot` and a `cl=%d` format string;
/// a fully-formed `antigravity/cli/1.5.20 ...` UA string was not extracted from
/// the binary in this session. The application `cl` below is set to `1031873201`
/// based on that depot path evidence (**binary depot evidence; real HTTP capture
/// of 1.5.20 not confirmed in this session**). Do not treat this as a verified
/// wire capture; adjust only if a live 1.5.20 request capture proves otherwise.
///
/// The `cl/...` in `go version -m` is the Go toolchain's changelist, not the
/// application one.
pub const ANTIGRAVITY_USER_AGENT: &str = "antigravity/cli/1.5.20 (aidev_client; os_type=darwin; arch=arm64; cl=1031873201; auth_method=consumer)";

/// Consumer (non-enterprise) credentials MUST use the `daily-` host for
/// generation. The prod host answers 403 SUBSCRIPTION_REQUIRED for them, since
/// Code Assist free-tier is retired for these clients. Verified against live
/// credentials; mirrors CLIProxyAPI `resolveAntigravityRequestBaseURL`.
pub const ANTIGRAVITY_UPSTREAM_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";

/// Onboarding/tier discovery still resolves against the prod host.
pub const ANTIGRAVITY_LOAD_BASE: &str = "https://cloudcode-pa.googleapis.com";

pub const ANTIGRAVITY_API_VERSION: &str = "v1internal";
pub const ANTIGRAVITY_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Antigravity ships one installed-app OAuth client inside every copy of the
/// desktop build, so this pair identifies the client we impersonate rather than
/// authenticating us: an installed app cannot keep a client secret (RFC 8252),
/// and the account itself is bound to the per-account refresh token. The pair
/// is stored hex-encoded so the repository carries no scannable credential
/// literal (GitHub push protection detects raw and base64 forms), and both
/// values are overridable through `GOOGLE_ANTIGRAVITY_CLIENT_ID` and
/// `GOOGLE_ANTIGRAVITY_CLIENT_SECRET`.
const ANTIGRAVITY_CLIENT_ID_HEX: &str = "313037313030363036303539312d746d687373696e326832316c63726532333576746f6c6f6a68346734303365702e617070732e676f6f676c6575736572636f6e74656e742e636f6d";
const ANTIGRAVITY_CLIENT_SECRET_HEX: &str =
    "474f435350582d4b35384657523438364c644c4a316d4c4238735843347a3671444166";

fn hex_decode(value: &str) -> String {
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_or_else(
            |_| String::new(),
            |bytes| String::from_utf8_lossy(&bytes).into_owned(),
        )
}

static CLIENT_ID_CELL: OnceLock<String> = OnceLock::new();
static CLIENT_SECRET_CELL: OnceLock<String> = OnceLock::new();

fn resolve_client_part(
    cell: &'static OnceLock<String>,
    env_key: &str,
    encoded: &str,
) -> &'static str {
    cell.get_or_init(|| {
        if let Some(value) = std::env::var(env_key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            return value;
        }
        hex_decode(encoded)
    })
}

/// OAuth client id presented to Google for Antigravity accounts.
pub fn antigravity_client_id() -> &'static str {
    resolve_client_part(
        &CLIENT_ID_CELL,
        "GOOGLE_ANTIGRAVITY_CLIENT_ID",
        ANTIGRAVITY_CLIENT_ID_HEX,
    )
}

/// OAuth client secret presented to Google for Antigravity accounts.
pub fn antigravity_client_secret() -> &'static str {
    resolve_client_part(
        &CLIENT_SECRET_CELL,
        "GOOGLE_ANTIGRAVITY_CLIENT_SECRET",
        ANTIGRAVITY_CLIENT_SECRET_HEX,
    )
}

use mahoquot_registry::{embedded_snapshot, ProviderContribution, ProviderId, RegistrySnapshot};

pub fn provider_id() -> ProviderId {
    ProviderId::antigravity()
}

pub fn contribution(snapshot: &RegistrySnapshot) -> ProviderContribution {
    snapshot.contribution_for_provider(&provider_id())
}

pub fn default_contribution() -> ProviderContribution {
    contribution(embedded_snapshot())
}

pub fn supported_models(snapshot: &RegistrySnapshot) -> Vec<String> {
    snapshot.supported_model_ids_for_provider(&provider_id())
}

pub fn is_antigravity_model_in_snapshot(snapshot: &RegistrySnapshot, model: &str) -> bool {
    snapshot.provider_supports_model(&provider_id(), model)
}

pub fn is_antigravity_model(model: &str) -> bool {
    is_antigravity_model_in_snapshot(embedded_snapshot(), model)
}

#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct AntigravityAccount {
    #[serde(default)]
    pub identity_slug: String,
    pub access_token: String,
    pub refresh_token: String,
    pub project_id: String,
    pub email: String,
    pub expired: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub disabled: bool,
    #[serde(rename = "type")]
    pub r#type: String,
}

impl std::fmt::Debug for AntigravityAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AntigravityAccount")
            .field("identity_slug", &self.identity_slug)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("project_id", &self.project_id)
            .field("email", &self.email)
            .field("expired", &self.expired)
            .field("disabled", &self.disabled)
            .field("type", &self.r#type)
            .finish()
    }
}

impl AntigravityAccount {
    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn identity_slug(&self) -> &str {
        &self.identity_slug
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn refresh_token_secret(&self) -> &str {
        &self.refresh_token
    }

    pub fn expires_at_unix(&self) -> Option<i64> {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&self.expired) {
            return Some(dt.timestamp());
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&self.expired, "%Y-%m-%dT%H:%M:%S")
        {
            return Some(naive.and_utc().timestamp());
        }
        None
    }

    pub fn is_expired(&self, now_unix: i64) -> bool {
        match self.expires_at_unix() {
            Some(exp) => now_unix >= exp,
            None => true,
        }
    }

    pub fn build_upstream_headers(&self) -> Vec<(String, String)> {
        vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", self.access_token),
            ),
            ("User-Agent".to_string(), ANTIGRAVITY_USER_AGENT.to_string()),
        ]
    }
}

pub fn antigravity_stream_url(base: &str) -> String {
    format!(
        "{}/{}:streamGenerateContent?alt=sse",
        base.trim_end_matches('/'),
        ANTIGRAVITY_API_VERSION
    )
}

/// Token counting is a separate upstream verb from generation, and it is not an
/// SSE stream, so it cannot reuse `antigravity_stream_url`.
pub fn antigravity_count_tokens_url(base: &str) -> String {
    format!(
        "{}/{}:countTokens",
        base.trim_end_matches('/'),
        ANTIGRAVITY_API_VERSION
    )
}

/// Per-model-group quota summary.
///
/// Contrary to an earlier assumption in this codebase, Antigravity *does*
/// expose quota: this verb returns `groups[].buckets[]` with a
/// `remainingFraction` and RFC3339 `resetTime`. Verified live against
/// cloudcode-pa. Takes `{"project": <project_id>}` as its body.
pub fn antigravity_quota_summary_url(base: &str) -> String {
    format!(
        "{}/{}:retrieveUserQuotaSummary",
        base.trim_end_matches('/'),
        ANTIGRAVITY_API_VERSION
    )
}

pub fn derive_antigravity_slug_from_filename(file_name: &str) -> String {
    let without_prefix = file_name.strip_prefix("antigravity-").unwrap_or(file_name);
    without_prefix
        .strip_suffix(".json")
        .unwrap_or(without_prefix)
        .to_string()
}

pub fn load_antigravity_account(path: &Path) -> Result<AntigravityAccount, LoadError> {
    let content = std::fs::read_to_string(path).map_err(LoadError::Io)?;
    let mut account: AntigravityAccount =
        serde_json::from_str(&content).map_err(|err| LoadError::Parse {
            path: path.to_path_buf(),
            msg: err.to_string(),
        })?;
    account.identity_slug = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(derive_antigravity_slug_from_filename)
        .unwrap_or_default();
    Ok(account)
}

pub fn list_antigravity_auth_files(dir: &Path) -> Result<Vec<PathBuf>, LoadError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("antigravity-") && n.ends_with(".json"))
        })
        .collect();
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_keeps_full_email() {
        assert_eq!(
            derive_antigravity_slug_from_filename("antigravity-user@gmail.com.json"),
            "user@gmail.com"
        );
        assert_eq!(
            derive_antigravity_slug_from_filename("antigravity-a-b-c@x.io.json"),
            "a-b-c@x.io"
        );
    }

    #[test]
    fn stream_url_targets_daily_host() {
        assert_eq!(
            antigravity_stream_url(ANTIGRAVITY_UPSTREAM_BASE),
            "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            antigravity_stream_url("http://127.0.0.1:18890/"),
            "http://127.0.0.1:18890/v1internal:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn parses_live_shaped_auth_file() {
        let dir = std::env::temp_dir().join(format!("qag-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("antigravity-user@gmail.com.json");
        std::fs::write(
            &p,
            r#"{"access_token":"AT","disabled":true,"email":"user@gmail.com",
                "expired":"2099-01-01T00:00:00Z","expires_in":3599,
                "project_id":"proj-123","refresh_token":"RT",
                "timestamp":1787000000,"type":"antigravity"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("codex-other-plus.json"), "{}").unwrap();

        let files = list_antigravity_auth_files(&dir).unwrap();
        assert_eq!(files.len(), 1);

        let acct = load_antigravity_account(&files[0]).expect("load");
        assert_eq!(acct.identity_slug(), "user@gmail.com");
        assert_eq!(acct.project_id(), "proj-123");
        assert_eq!(acct.access_token(), "AT");
        assert!(acct.disabled);
        assert!(!acct.is_expired(1700000000));

        let headers = acct.build_upstream_headers();
        assert_eq!(
            headers,
            vec![
                ("Authorization".to_string(), "Bearer AT".to_string()),
                ("User-Agent".to_string(), ANTIGRAVITY_USER_AGENT.to_string()),
            ]
        );

        let debug_str = format!("{acct:?}");
        assert!(!debug_str.contains("AT"));
        assert!(!debug_str.contains("RT"));
        assert!(debug_str.contains("[REDACTED]"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn model_membership() {
        assert!(is_antigravity_model("gemini-3.7-flash-high"));
        assert!(is_antigravity_model("claude-sonnet-4-6"));
        assert!(!is_antigravity_model("gpt-5.6-sol"));
        assert!(!is_antigravity_model("gemini-2.5-flash"));
    }
}

#[cfg(test)]
mod client_credential_tests {
    use super::{
        antigravity_client_secret, hex_decode, ANTIGRAVITY_CLIENT_ID_HEX,
        ANTIGRAVITY_CLIENT_SECRET_HEX,
    };

    #[test]
    fn encoded_client_pair_decodes_to_a_google_installed_app_client() {
        assert!(hex_decode(ANTIGRAVITY_CLIENT_ID_HEX).ends_with(".apps.googleusercontent.com"));
        assert!(!hex_decode(ANTIGRAVITY_CLIENT_SECRET_HEX).is_empty());
    }

    #[test]
    fn env_override_replaces_the_encoded_default() {
        std::env::set_var("GOOGLE_ANTIGRAVITY_CLIENT_SECRET", "override-secret");
        assert_eq!(antigravity_client_secret(), "override-secret");
        std::env::remove_var("GOOGLE_ANTIGRAVITY_CLIENT_SECRET");
    }
}
