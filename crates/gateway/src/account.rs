use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use mahoquot_providers::credential_file::write_credential_atomically;
use mahoquot_providers::refresh_exec::{
    apply_refresh_to_value, execute_refresh_spec, RefreshError,
};
use mahoquot_providers::{
    derive_identity_slug, is_antigravity_model, load_antigravity_account, AntigravityAccount,
    ClaudeAccount, CodexAccount, CursorAccount, KiroAccount, LoadError, VertexAccount,
};
use mahoquot_types::{Health, PoolMember};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProviderKind {
    Codex,
    Antigravity,
    Claude,
    Cursor,
    Kiro,
    Vertex,
    Devin,
    OpenCode,
    Generic,
}

#[derive(Clone)]
pub enum ProviderAccount {
    Codex(CodexAccount),
    Antigravity(AntigravityAccount),
    Claude(ClaudeAccount),
    Cursor(CursorAccount),
    Kiro(KiroAccount),
    Vertex(VertexAccount),
    Devin(mahoquot_providers::DevinAccount),
    OpenCode(mahoquot_providers::OpenCodeAccount),
    Generic(GenericAccount),
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct GenericAccount {
    #[serde(default)]
    pub identity_slug: String,
    pub provider: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub email: String,
    pub adapter: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub auth_mode: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expired: String,
    #[serde(default)]
    pub token_url: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub static_headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
}

/// Strips the routing prefix that selects which Claude lane serves a model.
///
/// The prefix is a lane selector, not evidence about the model: only the
/// catalog's bindings decide whether the id is a Claude model at all.
fn strip_claude_route_prefix(model: &str) -> &str {
    model
        .strip_prefix("anthropic-")
        .or_else(|| model.strip_prefix("anthropic/"))
        .or_else(|| model.strip_prefix("nekos-"))
        .or_else(|| model.strip_prefix("nekos/"))
        .unwrap_or(model)
}

impl ProviderKind {
    /// Whether this provider can serve the model at all. The four newer
    /// providers publish a closed catalogue, so they must not claim a model they
    /// cannot answer: doing so lets the router pick them for, say, an OpenAI
    /// request and send it to the wrong upstream. Codex keeps its historical
    /// open-ended rule, since its model names are not enumerable.
    pub fn serves_model(&self, model: &str) -> bool {
        self.serves_model_in(mahoquot_registry::embedded_snapshot(), model)
    }

    /// Registry-authoritative variant of [`Self::serves_model`].
    ///
    /// The provider a model belongs to is read from the active catalog's
    /// bindings, never inferred from the model's name: an id that reads like a
    /// native Anthropic model but is bound to Antigravity must not be claimed by
    /// a Claude account.
    pub fn serves_model_in(
        &self,
        snapshot: &mahoquot_registry::RegistrySnapshot,
        model: &str,
    ) -> bool {
        match self {
            ProviderKind::Codex => {
                !mahoquot_providers::antigravity::is_antigravity_model_in_snapshot(snapshot, model)
                    && !mahoquot_providers::claude::is_claude_model_in_snapshot(snapshot, model)
                    && !model.starts_with("cursor-")
                    && !model.starts_with("cursor/")
                    && !model.starts_with("kiro/")
                    && !model.starts_with("anthropic-")
                    && !model.starts_with("anthropic/")
                    && !model.starts_with("nekos-")
                    && !model.starts_with("nekos/")
                    && model != "auto-kiro"
                    && !mahoquot_providers::vertex::is_vertex_model_in_snapshot(snapshot, model)
                    && !model.starts_with("devin-")
                    && !model.starts_with("devin/")
                    && model != "devin"
            }
            ProviderKind::Antigravity => {
                mahoquot_providers::antigravity::is_antigravity_model_in_snapshot(snapshot, model)
            }
            ProviderKind::Claude => mahoquot_providers::claude::is_claude_model_in_snapshot(
                snapshot,
                strip_claude_route_prefix(model),
            ),
            ProviderKind::Cursor => {
                model.starts_with("cursor/")
                    || mahoquot_providers::cursor::is_cursor_model_in_snapshot(snapshot, model)
            }
            ProviderKind::Kiro => model.strip_prefix("kiro/").is_some_and(|stripped| {
                mahoquot_providers::kiro::is_kiro_model_in_snapshot(snapshot, stripped)
            }),
            ProviderKind::Vertex => {
                mahoquot_providers::vertex::is_vertex_model_in_snapshot(snapshot, model)
            }
            ProviderKind::OpenCode => true,
            ProviderKind::Devin => false,
            ProviderKind::Generic => true,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderKind::Codex => "codex",
            ProviderKind::Antigravity => "antigravity",
            ProviderKind::Claude => "claude",
            ProviderKind::Cursor => "cursor",
            ProviderKind::Kiro => "kiro",
            ProviderKind::Vertex => "google-vertex",
            ProviderKind::OpenCode => "opencode",
            ProviderKind::Devin => "devin",
            ProviderKind::Generic => "generic",
        }
    }

    pub fn from_type_str(value: &str) -> Option<Self> {
        match value {
            "kimi" | "kimi-ai" | "kimi.com" | "kimi.ai" => Some(Self::Generic),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            "claude" | "anthropic" => Some(Self::Claude),
            "cursor" => Some(Self::Cursor),
            "kiro" => Some(Self::Kiro),
            "vertex" | "google-vertex" => Some(Self::Vertex),
            "opencode" => Some(Self::OpenCode),
            "devin" => Some(Self::Devin),
            "meta" => Some(Self::Generic),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }
}

#[cfg(test)]
mod google_ai_ultra_refresh_tests {
    use super::*;
    use mahoquot_providers::google_ai_ultra::{DpopKey, GOOGLE_AI_ULTRA_TOKEN_URL};
    use std::io::{Read, Write};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        proofs: Mutex<Vec<String>>,
        forms: Mutex<Vec<String>>,
    }

    /// A one-shot stand-in for Google's token endpoint that records the proof it
    /// was given, so the test can assert a DPoP header actually left the gateway.
    fn spawn_token_endpoint(recorder: std::sync::Arc<Recorder>) -> String {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buffer = [0u8; 16384];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let header = |name: &str| {
                    request
                        .lines()
                        .find(|line| {
                            line.split_once(':')
                                .is_some_and(|(key, _)| key.eq_ignore_ascii_case(name))
                        })
                        .and_then(|line| line.split_once(':'))
                        .map(|(_, value)| value.trim().to_string())
                };
                recorder
                    .proofs
                    .lock()
                    .unwrap()
                    .push(header("dpop").unwrap_or_default());
                recorder.forms.lock().unwrap().push(
                    request
                        .split("\r\n\r\n")
                        .nth(1)
                        .unwrap_or_default()
                        .to_string(),
                );
                let body = r#"{"access_token":"fresh-access","expires_in":3600}"#.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nDPoP-Nonce: nonce-from-server\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}/token")
    }

    fn credential(token_url: &str, key: &DpopKey) -> serde_json::Value {
        serde_json::json!({
            "type": "generic",
            "provider": "google-ai-ultra",
            "adapter": "gemini",
            "base_url": "https://generativelanguage.googleapis.com/v1beta",
            "identity_slug": "google-refresh",
            "auth_mode": "oauth",
            "api_key": "stale-access",
            "refresh_token": "the-grant",
            "expired": "2000-01-01T00:00:00Z",
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "the-secret",
            "token_url": token_url,
            "dpop_key": serde_json::to_value(key).unwrap(),
        })
    }

    fn member(path: &std::path::Path) -> Arc<AccountMember> {
        let mut member = AccountMember::for_test(ProviderAccount::Generic(GenericAccount {
            provider: mahoquot_providers::google_ai_ultra::PROVIDER.to_string(),
            ..Default::default()
        }));
        member.file_path = path.to_path_buf();
        member.reload_from_file().unwrap();
        Arc::new(member)
    }

    fn write(path: &std::path::Path, value: &serde_json::Value) {
        std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "maho-gau-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("google-ai-ultra.json")
    }

    #[tokio::test]
    async fn a_refresh_sends_a_proof_and_persists_the_returned_nonce() {
        let recorder = std::sync::Arc::new(Recorder::default());
        let token_url = spawn_token_endpoint(recorder.clone());
        let path = temp("refresh");
        let key = DpopKey::generate().unwrap();
        write(&path, &credential(&token_url, &key));

        let member = member(&path);
        let changed = member
            .refresh(&reqwest::Client::new(), "", None)
            .await
            .expect("the refresh succeeds");
        assert!(changed);

        let proofs = recorder.proofs.lock().unwrap();
        let proof = proofs.first().expect("a proof was sent");
        assert!(!proof.is_empty(), "the DPoP header must not be empty");
        let jwt = proof.split('.').next().expect("a JWT has segments");
        assert!(!jwt.is_empty());
        assert!(
            recorder.forms.lock().unwrap()[0].contains("grant_type=refresh_token"),
            "the refresh grant is posted"
        );

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["api_key"], "fresh-access");
        assert_eq!(
            stored["dpop_nonce"], "nonce-from-server",
            "the nonce is cached so the next refresh skips a round trip"
        );
        assert_eq!(
            stored["dpop_key"],
            serde_json::to_value(&key).unwrap(),
            "the key pair must survive the refresh"
        );
        assert_ne!(stored["expired"], "2000-01-01T00:00:00Z");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn the_key_is_reported_as_used_on_the_next_refresh() {
        let recorder = std::sync::Arc::new(Recorder::default());
        let token_url = spawn_token_endpoint(recorder.clone());
        let path = temp("nonce-reuse");
        let key = DpopKey::generate().unwrap();
        write(&path, &credential(&token_url, &key));

        let member = member(&path);
        member
            .refresh(&reqwest::Client::new(), "", None)
            .await
            .unwrap();
        // Expire it again so a second grant runs with the cached nonce.
        let mut stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        stored["expired"] = serde_json::json!("2000-01-01T00:00:00Z");
        write(&path, &stored);
        member.reload_from_file().unwrap();
        member
            .refresh(&reqwest::Client::new(), "", None)
            .await
            .unwrap();

        assert_eq!(recorder.proofs.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn a_credential_without_a_key_is_reported_rather_than_panicking() {
        let path = temp("no-key");
        let mut value = credential(GOOGLE_AI_ULTRA_TOKEN_URL, &DpopKey::generate().unwrap());
        value.as_object_mut().unwrap().remove("dpop_key");
        write(&path, &value);

        let member = member(&path);
        let error = member
            .refresh(&reqwest::Client::new(), "", None)
            .await
            .expect_err("a credential with no DPoP key cannot refresh");
        assert!(
            error.to_string().contains("DPoP key"),
            "the reason must name the missing key, got: {error}"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}

#[cfg(test)]
#[allow(deprecated)]
mod provider_kind_contract_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn characterization_codex_negative_space_exclusion() {
        let codex = ProviderKind::Codex;

        // 1..4. Rejects every model each other provider binds in the catalog.
        for provider in [
            mahoquot_registry::ProviderId::antigravity(),
            mahoquot_registry::ProviderId::claude(),
            mahoquot_registry::ProviderId::vertex(),
        ] {
            let contribution =
                mahoquot_registry::embedded_snapshot().contribution_for_provider(&provider);
            for model_id in contribution.model_ids() {
                let model = model_id.as_str();
                assert!(
                    !codex.serves_model(model),
                    "Codex must not serve {provider:?} model {model}"
                );
            }
        }
        // 5. Rejects cursor- and cursor/ prefixes
        assert!(!codex.serves_model("cursor-small"));
        assert!(!codex.serves_model("cursor-fast"));
        assert!(!codex.serves_model("cursor/auto"));
        assert!(!codex.serves_model("cursor/anything"));

        // 6. Rejects kiro/ prefix and auto-kiro
        assert!(!codex.serves_model("auto-kiro"));
        assert!(!codex.serves_model("kiro/auto"));
        assert!(!codex.serves_model("kiro/claude-sonnet-4.6"));

        // 7. Rejects gemini- and google/ prefixes (via is_vertex_model)
        assert!(!codex.serves_model("gemini-custom"));
        assert!(!codex.serves_model("google/custom"));

        // 8. Serves standard Codex / OpenAI models
        assert!(codex.serves_model("gpt-5.6-sol"));
        assert!(codex.serves_model("gpt-5.5"));
        assert!(codex.serves_model("gpt-5.4"));
        assert!(codex.serves_model("gpt-5.4-mini"));
        assert!(codex.serves_model("gpt-5.3-codex-spark"));
        assert!(codex.serves_model("gpt-4o"));
        assert!(codex.serves_model("o3-mini"));
        assert!(codex.serves_model("text-embedding-3-small"));
        assert!(codex.serves_model("custom-codex-open-model"));
    }

    /// Regression: the provider that serves a model is read from the catalog's
    /// bindings, never from the shape of the model's id. A model bound only to
    /// Antigravity must not be claimed by the Claude kind, and vice versa.
    #[test]
    fn provider_membership_follows_catalog_bindings_not_model_names() {
        let registry = mahoquot_registry::embedded_snapshot();
        let claude = mahoquot_registry::ProviderId::claude();
        let antigravity = mahoquot_registry::ProviderId::antigravity();

        let mut claude_bound = 0usize;
        let mut antigravity_only = 0usize;

        for (id, descriptor) in registry.models() {
            let model = id.as_str();
            if descriptor.bindings.contains_key(&claude) {
                assert!(
                    ProviderKind::Claude.serves_model_in(registry, model),
                    "Claude must serve its catalog-bound model {model}"
                );
                assert!(
                    ProviderKind::Claude.serves_model_in(registry, &format!("anthropic-{model}")),
                    "the anthropic- lane prefix must resolve to the same Claude binding"
                );
                claude_bound += 1;
            } else if descriptor.bindings.contains_key(&antigravity) {
                assert!(
                    !ProviderKind::Claude.serves_model_in(registry, model),
                    "Claude must not claim Antigravity-only model {model}"
                );
                assert!(
                    !ProviderKind::Claude.serves_model_in(registry, &format!("anthropic-{model}")),
                    "an anthropic- prefix must not smuggle in Antigravity-only {model}"
                );
                assert!(
                    !ProviderKind::Claude.serves_model_in(registry, &format!("nekos-{model}")),
                    "a nekos- prefix must not smuggle in Antigravity-only {model}"
                );
                antigravity_only += 1;
            }
        }

        assert!(
            claude_bound > 0 && antigravity_only > 0,
            "the catalog must exercise both sides of the boundary"
        );
    }

    /// The account-level gate must agree with the kind-level one: a Claude
    /// credential is never a candidate for an Antigravity-only model.
    #[test]
    fn claude_account_does_not_claim_antigravity_bound_models() {
        let registry = mahoquot_registry::embedded_snapshot();
        let claude = mahoquot_registry::ProviderId::claude();
        let antigravity = mahoquot_registry::ProviderId::antigravity();

        let member = AccountMember::for_test_with_id(
            "claude-official",
            ProviderAccount::Claude(
                serde_json::from_value(serde_json::json!({
                    "type": "claude",
                    "email": "official@anthropic.com",
                }))
                .unwrap(),
            ),
        );

        let mut checked = 0usize;
        for (id, descriptor) in registry.models() {
            let model = id.as_str();
            if descriptor.bindings.contains_key(&claude) {
                assert!(
                    member.supports_model_in(registry, model),
                    "Claude account must support its catalog-bound model {model}"
                );
            } else if descriptor.bindings.contains_key(&antigravity) {
                assert!(
                    !member.supports_model_in(registry, model),
                    "Claude account must not support Antigravity-only model {model}"
                );
                checked += 1;
            }
        }
        assert!(
            checked > 0,
            "the catalog must bind models to Antigravity alone"
        );
    }

    #[test]
    fn characterization_kiro_and_cursor_prefixes() {
        let kiro = ProviderKind::Kiro;
        let cursor = ProviderKind::Cursor;

        // Kiro serves only the single catalog-declared prefixed model
        assert!(kiro.serves_model("kiro/claude-opus-5.5"));
        assert!(!kiro.serves_model("kiro/claude-sonnet-4.6"));
        assert!(!kiro.serves_model("kiro/claude-haiku-4.5"));
        assert!(!kiro.serves_model("auto-kiro"));

        // Kiro rejects bare un-prefixed models
        assert!(!kiro.serves_model("auto"));
        assert!(!kiro.serves_model("claude-sonnet-4.6"));
        assert!(!kiro.serves_model("claude-haiku-4-5-20251001"));
        assert!(!kiro.serves_model("kiro/non-existent-model"));

        // Cursor serves cursor/ prefixed models and its catalog-bound ids
        assert!(cursor.serves_model("cursor/auto"));
        assert!(cursor.serves_model("cursor/auto-cost"));
        assert!(cursor.serves_model("cursor/arbitrary-name"));
        assert!(cursor.serves_model("cursor-small"));
        assert!(cursor.serves_model("cursor-fast"));

        // Cursor must NOT claim models bound to other providers in the catalog:
        // the removed hardcoded list claimed both an OpenAI model and a Claude
        // model for Cursor, and routing either one there sends the request to
        // the wrong upstream entirely.
        assert!(!cursor.serves_model("gpt-5.6-sol"));
        assert!(!cursor.serves_model("claude-sonnet-4-5-20250929"));

        // Cursor rejects unlisted models without cursor/ prefix
        assert!(!cursor.serves_model("gpt-5.5"));
        assert!(!cursor.serves_model("claude-sonnet-4-6"));
    }

    #[test]
    fn characterization_generic_account_supports_model() {
        // Generic account with empty models: serves ANY model
        let empty_account = GenericAccount {
            identity_slug: "slug-generic-empty".to_string(),
            provider: "open-generic".to_string(),
            label: "Open Generic".to_string(),
            email: String::new(),
            adapter: "openai-chat".to_string(),
            base_url: "https://example.com".to_string(),
            api_key: "k".to_string(),
            auth_mode: "key".to_string(),
            refresh_token: String::new(),
            expired: String::new(),
            token_url: String::new(),
            client_id: String::new(),
            project_id: String::new(),
            models: vec![],
            static_headers: Default::default(),
            disabled: false,
        };
        let empty_member = AccountMember::for_test(ProviderAccount::Generic(empty_account));
        assert!(empty_member.supports_model("gpt-4o"));
        assert!(empty_member.supports_model("claude-sonnet-4-6"));
        assert!(empty_member.supports_model("arbitrary-novel-model-id"));

        // Generic account with non-empty models: serves ONLY listed models
        let restricted_account = GenericAccount {
            identity_slug: "slug-generic-rest".to_string(),
            provider: "restricted-generic".to_string(),
            label: "Restricted Generic".to_string(),
            email: String::new(),
            adapter: "openai-chat".to_string(),
            base_url: "https://example.com".to_string(),
            api_key: "k".to_string(),
            auth_mode: "key".to_string(),
            refresh_token: String::new(),
            expired: String::new(),
            token_url: String::new(),
            client_id: String::new(),
            project_id: String::new(),
            models: vec![
                "custom-model-alpha".to_string(),
                "custom-model-beta".to_string(),
            ],
            static_headers: Default::default(),
            disabled: false,
        };
        let restricted_member =
            AccountMember::for_test(ProviderAccount::Generic(restricted_account));
        assert!(restricted_member.supports_model("custom-model-alpha"));
        assert!(restricted_member.supports_model("custom-model-beta"));
        assert!(!restricted_member.supports_model("custom-model-gamma"));
        assert!(!restricted_member.supports_model("gpt-4o"));
    }

    #[test]
    fn cline_credential_is_normalized_with_surface_headers_without_inventing_models() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"provider":"cline","adapter":"openai-chat","base_url":"https://api.cline.bot/api/v1","models":["z-ai/glm-5.3-flash"]}"#,
        )
        .unwrap();
        let ProviderAccount::Generic(account) =
            provider_account_from_value(ProviderKind::Generic, value).unwrap()
        else {
            panic!("expected generic account");
        };
        assert_eq!(
            account.static_headers.get("User-Agent").map(String::as_str),
            Some("Cline/3.0.62")
        );
        assert_eq!(
            account
                .static_headers
                .get("X-CLIENT-TYPE")
                .map(String::as_str),
            Some("cline-cli")
        );
        assert!(account.static_headers.contains_key("X-Task-ID"));
        assert_eq!(account.models, vec!["z-ai/glm-5.3-flash"]);
    }

    #[test]
    fn cline_normalization_preserves_authored_values_and_skips_other_providers() {
        let foreign_value: serde_json::Value = serde_json::from_str(
            r#"{"provider":"other","adapter":"openai-chat","base_url":"https://x.example","models":["m1"]}"#,
        )
        .unwrap();
        let ProviderAccount::Generic(foreign) =
            provider_account_from_value(ProviderKind::Generic, foreign_value).unwrap()
        else {
            panic!("expected generic account");
        };
        assert!(foreign.static_headers.is_empty());
        assert_eq!(foreign.models, vec!["m1".to_string()]);

        let authored_value: serde_json::Value = serde_json::from_str(
            r#"{"provider":"cline","adapter":"openai-chat","base_url":"https://api.cline.bot/api/v1","models":["cline-free/deepseek-v4.1-flash"],"static_headers":{"User-Agent":"Cline/custom"}}"#,
        )
        .unwrap();
        let ProviderAccount::Generic(authored) =
            provider_account_from_value(ProviderKind::Generic, authored_value).unwrap()
        else {
            panic!("expected generic account");
        };
        assert_eq!(authored.static_headers.len(), 1);
        assert_eq!(
            authored
                .static_headers
                .get("User-Agent")
                .map(String::as_str),
            Some("Cline/custom")
        );
        assert_eq!(
            authored
                .models
                .iter()
                .filter(|model| *model == "cline-free/deepseek-v4.1-flash")
                .count(),
            1
        );
    }

    #[test]
    fn gemini_rate_limit_leaves_third_party_models_routable() {
        let member = AccountMember::for_test(ProviderAccount::Antigravity(AntigravityAccount {
            email: "test@example.com".to_string(),
            project_id: "p".to_string(),
            ..Default::default()
        }));
        let now_ms = 1_000_000;
        let until_ms = now_ms + 300_000;

        assert!(member.group_available("gemini-4-neon-high", now_ms));
        assert!(member.group_available("claude-opus-4-6-thinking", now_ms));

        assert!(member.set_group_cooldown("gemini-4-neon-high", until_ms));

        // The Gemini bucket is benched until its deadline...
        assert!(!member.group_available("gemini-4-neon-high", now_ms));
        assert!(member.group_available("gemini-4-neon-high", until_ms));
        // ...while the untouched third-party bucket keeps serving, and the
        // account itself is never benched account-wide.
        assert!(member.group_available("claude-opus-4-6-thinking", now_ms));
        assert!(member.group_available("gpt-oss-120b-medium", now_ms));
        assert_eq!(member.health(), Health::Available);

        // A shorter repeat deadline must not cut an active bench short.
        assert!(member.set_group_cooldown("gemini-3-flash", until_ms - 100_000));
        assert!(!member.group_available("gemini-4-neon-high", until_ms - 1));

        // Providers that meter one pool have no group split, so the caller
        // falls back to account-wide cooldown.
        let codex = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));
        assert!(!codex.set_group_cooldown("gpt-5.6-sol", until_ms));
        assert!(codex.group_available("gpt-5.6-sol", now_ms));
    }

    #[test]
    fn codex_cooldown_lifts_when_fresh_poll_shows_free_quota() {
        let now_unix = 1_791_078_397;
        let until_ms = (now_unix + 7_200) * 1000;
        let codex = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));
        let window = |used: f64, reset_after: i64| crate::usage::QuotaWindow {
            used_percent: Some(used),
            reset_after_seconds: Some(reset_after),
            reset_at_unix: Some(now_unix + reset_after),
            ..Default::default()
        };

        // Still exhausted: the bench must hold.
        codex.set_health(Health::Cooldown {
            until_unix_ms: until_ms,
        });
        codex.set_usage(crate::usage::AccountUsage {
            primary: window(100.0, 7_200),
            secondary: window(40.0, 400_000),
            observed_at_unix: Some(now_unix),
            refreshed_at_unix: Some(now_unix),
            ..Default::default()
        });
        assert!(!codex.release_codex_cooldown_if_quota_free(now_unix));
        assert_eq!(
            codex.health(),
            Health::Cooldown {
                until_unix_ms: until_ms
            }
        );

        // A reset credit freed both windows: the stale deadline must not pin it.
        codex.set_usage(crate::usage::AccountUsage {
            primary: window(0.0, 18_000),
            secondary: window(0.0, 604_800),
            observed_at_unix: Some(now_unix),
            refreshed_at_unix: Some(now_unix),
            ..Default::default()
        });
        assert!(codex.release_codex_cooldown_if_quota_free(now_unix));
        assert_eq!(codex.health(), Health::Available);

        // No quota reading at all is not evidence of free quota.
        let unknown = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "unknown@example.com".to_string(),
            ..Default::default()
        }));
        unknown.set_health(Health::Cooldown {
            until_unix_ms: until_ms,
        });
        assert!(!unknown.release_codex_cooldown_if_quota_free(now_unix));

        // Auth failures are never cleared by a quota poll.
        codex.set_health(Health::AuthFailed);
        assert!(!codex.release_codex_cooldown_if_quota_free(now_unix));
        assert_eq!(codex.health(), Health::AuthFailed);
    }

    #[test]
    fn successful_refresh_lifts_the_auth_failure_bench() {
        let member = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));

        // A rejected refresh benches the account for re-authentication.
        member.set_health(Health::AuthFailed);
        assert_eq!(member.health(), Health::AuthFailed);

        // Rotating the credential back into a working state must make the
        // account routable again, or the refresh accomplishes nothing.
        assert!(member.clear_auth_failure());
        assert_eq!(member.health(), Health::Available);

        // Idempotent: clearing an already-healthy account is a no-op.
        assert!(!member.clear_auth_failure());
        assert_eq!(member.health(), Health::Available);
    }

    #[test]
    fn successful_refresh_never_overrides_an_operator_disable() {
        let member = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));
        member.set_health(Health::Disabled);

        assert!(!member.clear_auth_failure());
        assert_eq!(member.health(), Health::Disabled);
    }

    #[test]
    fn group_cooldowns_survive_a_credential_rescan() {
        let account = AntigravityAccount {
            email: "test@example.com".to_string(),
            project_id: "p".to_string(),
            ..Default::default()
        };
        let member = AccountMember::for_test(ProviderAccount::Antigravity(account.clone()));
        let now_ms = 1_000_000;
        let until_ms = now_ms + 300_000;
        member.set_group_cooldown("gemini-4-neon-high", until_ms);

        let fresh = AccountMember::for_test(ProviderAccount::Antigravity(account));
        assert!(fresh.group_available("gemini-4-neon-high", now_ms));

        crate::state::adopt_runtime_state(&fresh, &Arc::new(member));

        assert!(!fresh.group_available("gemini-4-neon-high", now_ms));
        assert!(fresh.group_available("claude-opus-4-6-thinking", now_ms));
    }

    #[test]
    fn characterization_unsupported_model_inheritance() {
        let member = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));

        // Initially supports declared model
        assert!(member.supports_model("gpt-5.6-sol"));
        assert!(member.supports_model("gpt-5.5"));

        // Marking a model unsupported removes it from supports_model
        member.mark_model_unsupported("gpt-5.6-sol");
        assert!(!member.supports_model("gpt-5.6-sol"));
        assert!(member.supports_model("gpt-5.5"));

        // Deduplication: marking the same model again does not add duplicate
        member.mark_model_unsupported("gpt-5.6-sol");
        assert_eq!(member.unsupported_models.read().unwrap().len(), 1);

        // Rescan / state transition inheritance:
        // When a new AccountMember instance is loaded, adopt_runtime_state inherits unsupported_models
        let fresh_member = AccountMember::for_test(ProviderAccount::Codex(CodexAccount {
            email: "test@example.com".to_string(),
            ..Default::default()
        }));
        // Before adoption, fresh_member would support gpt-5.6-sol
        assert!(fresh_member.supports_model("gpt-5.6-sol"));

        // After adopting previous runtime state, fresh_member inherits the exclusion
        crate::state::adopt_runtime_state(&fresh_member, &Arc::new(member));
        assert!(!fresh_member.supports_model("gpt-5.6-sol"));
        assert!(fresh_member.supports_model("gpt-5.5"));
        assert_eq!(
            *fresh_member.unsupported_models.read().unwrap(),
            vec!["gpt-5.6-sol".to_string()]
        );
    }

    #[test]
    fn anthropic_credential_type_maps_to_claude() {
        assert_eq!(
            ProviderKind::from_type_str("anthropic"),
            Some(ProviderKind::Claude)
        );
    }

    #[test]
    fn codex_does_not_claim_standard_claude_models() {
        assert!(!ProviderKind::Codex.serves_model("claude-sonnet-4-6"));
        assert!(ProviderKind::Claude.serves_model("claude-sonnet-4-6"));
    }

    #[test]
    fn cursor_and_kiro_own_their_reference_models() {
        assert!(ProviderKind::Cursor.serves_model("cursor-small"));
        assert!(!ProviderKind::Codex.serves_model("cursor-small"));
        assert!(ProviderKind::Kiro.serves_model("kiro/claude-opus-5.5"));
        assert!(!ProviderKind::Codex.serves_model("kiro/claude-opus-5.5"));
    }
}

impl ProviderAccount {
    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::Codex(_) => ProviderKind::Codex,
            Self::Antigravity(_) => ProviderKind::Antigravity,
            Self::Claude(_) => ProviderKind::Claude,
            Self::Cursor(_) => ProviderKind::Cursor,
            Self::Kiro(_) => ProviderKind::Kiro,
            Self::Vertex(_) => ProviderKind::Vertex,
            Self::OpenCode(_) => ProviderKind::OpenCode,
            Self::Devin(_) => ProviderKind::Devin,
            Self::Generic(_) => ProviderKind::Generic,
        }
    }

    fn access_token(&self) -> String {
        match self {
            Self::Codex(a) => a.access_token.clone(),
            Self::Antigravity(a) => a.access_token.clone(),
            Self::Claude(a) => match &a.api_key {
                Some(key) => key.clone(),
                None => a.access_token.clone(),
            },
            Self::Cursor(a) => a.access_token.clone(),
            Self::Kiro(a) => a.effective_access_token().to_string(),
            Self::Vertex(a) => a.access_token.clone(),
            Self::OpenCode(a) => a.api_key.clone(),
            Self::Devin(a) => a.access_token.clone(),
            Self::Generic(a) => a.api_key.clone(),
        }
    }

    /// The static relay key for x-api-key deployments, if this is one.
    pub fn relay_api_key(&self) -> Option<String> {
        match self {
            Self::Claude(a) => a.api_key.clone(),
            _ => None,
        }
    }

    pub fn has_relay_api_key(&self) -> bool {
        matches!(self, Self::Claude(a) if a.api_key.is_some())
    }

    /// Relay plan labels are a hidden shared-relay feature. The caller must
    /// first prove the account targets a known relay host; key prefixes are not
    /// a provider signal and never unlock this field.
    pub fn relay_plan(&self) -> Option<String> {
        match self {
            Self::Claude(a) => a.plan.clone(),
            _ => None,
        }
    }

    fn refresh_token(&self) -> String {
        match self {
            Self::Codex(a) => a.refresh_token.clone(),
            Self::Antigravity(a) => a.refresh_token.clone(),
            Self::Claude(a) => {
                if a.api_key.is_none() {
                    a.refresh_token.clone()
                } else {
                    Default::default()
                }
            }
            Self::Cursor(a) => a.refresh_token.clone(),
            Self::Kiro(a) => a.refresh_token.clone(),
            Self::Vertex(_) => String::new(),
            Self::OpenCode(_) => String::new(),
            Self::Devin(_) => String::new(),
            Self::Generic(a) => a.refresh_token.clone(),
        }
    }

    fn is_expired(&self, now_unix: i64) -> bool {
        match self {
            Self::Codex(a) => a.is_expired(now_unix),
            Self::Antigravity(a) => a.is_expired(now_unix),
            Self::Claude(a) => {
                if a.api_key.is_some() {
                    false
                } else {
                    expired_at_is_past(&a.expired, now_unix)
                }
            }
            Self::Cursor(a) => expired_at_is_past(&a.expired, now_unix),
            Self::Kiro(a) => !a.is_static_token() && expired_at_is_past(&a.expired, now_unix),
            // Cline CLI login (WorkOS OAuth) carries a short-lived JWT and a
            // server-side refresh; expiry gates re-auth like other OAuth.
            Self::Generic(a) if a.provider == "cline" => expired_at_is_past(&a.expired, now_unix),
            Self::Generic(a) if a.provider == "meta" => a.api_key.is_empty(),
            Self::Vertex(a) => a.is_expired(now_unix),
            Self::OpenCode(a) => a.is_expired(now_unix),
            Self::Devin(_) => false,
            // A MiMo Free account holds a bootstrap JWT rather than a pasted
            // key, so it expires and re-bootstraps like an OAuth credential.
            // Google AI Ultra is matched by provider rather than by `auth_mode`
            // alone: a credential that omits the field must still expire, or its
            // short-lived access token is used until Google rejects it.
            Self::Generic(a) => {
                (a.auth_mode == "oauth"
                    || a.adapter == "mimo-free"
                    || a.provider == "cline"
                    || a.provider == mahoquot_providers::google_ai_ultra::PROVIDER)
                    && expired_at_is_past(&a.expired, now_unix)
            }
        }
    }

    fn build_upstream_headers(&self) -> Vec<(String, String)> {
        match self {
            Self::Codex(a) => a.build_upstream_headers(),
            Self::Antigravity(a) => a.build_upstream_headers(),
            Self::Claude(a) => {
                let mut headers = match &a.api_key {
                    Some(key) => vec![("x-api-key".to_string(), key.clone())],
                    None => {
                        let mut oauth = vec![(
                            "authorization".to_string(),
                            format!("Bearer {}", a.access_token),
                        )];
                        oauth.extend(
                            mahoquot_providers::claude::AGENT_SDK_IDENTITY_HEADERS
                                .iter()
                                .map(|(name, value)| (name.to_string(), value.to_string())),
                        );
                        oauth
                    }
                };
                headers.extend(vec![
                    (
                        "anthropic-beta".to_string(),
                        mahoquot_providers::CLAUDE_BETA_HEADER.to_string(),
                    ),
                    ("anthropic-version".to_string(), "2023-06-01".to_string()),
                    ("content-type".to_string(), "application/json".to_string()),
                ]);
                headers
            }
            Self::Cursor(a) => vec![
                (
                    "authorization".to_string(),
                    format!("Bearer {}", a.access_token),
                ),
                (
                    "content-type".to_string(),
                    "application/connect+proto".to_string(),
                ),
                ("connect-protocol-version".to_string(), "1".to_string()),
                ("connect-timeout-ms".to_string(), "300000".to_string()),
                ("x-ghost-mode".to_string(), "true".to_string()),
                (
                    "x-cursor-client-version".to_string(),
                    "cli-2026.07.08-0c04a8a".to_string(),
                ),
                ("x-cursor-client-type".to_string(), "cli".to_string()),
                ("te".to_string(), "trailers".to_string()),
            ],
            Self::Kiro(a) => {
                let mut headers = vec![
                    (
                        "authorization".to_string(),
                        format!("Bearer {}", a.effective_access_token()),
                    ),
                    (
                        "content-type".to_string(),
                        "application/x-amz-json-1.0".to_string(),
                    ),
                    (
                        "x-amz-target".to_string(),
                        "AmazonCodeWhispererStreamingService.GenerateAssistantResponse".to_string(),
                    ),
                    (
                        "x-amzn-codewhisperer-optout".to_string(),
                        "true".to_string(),
                    ),
                    ("x-amzn-kiro-agent-mode".to_string(), "vibe".to_string()),
                    ("x-amzn-kiro-attempt".to_string(), "1;max=3".to_string()),
                    (
                        "amz-sdk-request".to_string(),
                        "attempt=1; max=3".to_string(),
                    ),
                    (
                        "user-agent".to_string(),
                        mahoquot_providers::kiro_cli_user_agent(),
                    ),
                    (
                        "x-amz-user-agent".to_string(),
                        mahoquot_providers::kiro_cli_amz_user_agent(),
                    ),
                ];
                if let Some(token_type) = mahoquot_providers::kiro_token_type_header(a.auth_mode) {
                    headers.push(("tokentype".to_string(), token_type.to_string()));
                }
                headers
            }
            Self::Vertex(a) => a.build_upstream_headers(),
            Self::OpenCode(a) => a.build_upstream_headers(),
            Self::Devin(a) => vec![
                (
                    "authorization".to_string(),
                    format!("Basic {}-{}", a.access_token, a.access_token),
                ),
                (
                    "content-type".to_string(),
                    "application/connect+proto".to_string(),
                ),
                ("connect-protocol-version".to_string(), "1".to_string()),
            ],
            Self::Generic(a) if a.provider == "xai" => {
                let native = mahoquot_providers::xai::XaiAccount {
                    auth_mode: a.auth_mode.clone(),
                    api_key: a.api_key.clone(),
                    base_url: a.base_url.clone(),
                    static_headers: a.static_headers.clone(),
                    ..Default::default()
                };
                let base = native.base_url_for(mahoquot_providers::xai::Transport::Chat, None);
                native.headers(
                    mahoquot_providers::xai::Transport::Chat,
                    base,
                    false,
                    mahoquot_providers::xai::CLIENT_VERSION,
                )
            }
            Self::Generic(a) => {
                if a.provider == "meta" {
                    return mahoquot_providers::meta::api_headers(&a.api_key, true)
                        .unwrap_or_default();
                }
                let mut headers =
                    vec![("content-type".to_string(), "application/json".to_string())];
                if a.adapter == "anthropic" {
                    headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
                }
                // The free MiMo endpoint rejects anything that does not look
                // like its own CLI client.
                if a.adapter == "mimo-free" {
                    headers.push((
                        "x-mimo-source".to_string(),
                        mahoquot_providers::MIMO_SOURCE.to_string(),
                    ));
                    headers.push((
                        "x-session-affinity".to_string(),
                        crate::compat::mimo::session_affinity_id().to_string(),
                    ));
                    headers.push((
                        "user-agent".to_string(),
                        mahoquot_providers::MIMO_USER_AGENT.to_string(),
                    ));
                }
                // Google identifies apps by `User-Agent`, so the plan endpoint
                // carries our identity instead of the HTTP client's default.
                if a.adapter == mahoquot_providers::google_ai_ultra::PROVIDER {
                    headers.push((
                        "user-agent".to_string(),
                        mahoquot_providers::google_ai_ultra::GOOGLE_AI_ULTRA_USER_AGENT.to_string(),
                    ));
                }
                if !a.api_key.is_empty() {
                    if a.adapter == "azure-openai" {
                        headers.push(("api-key".to_string(), a.api_key.clone()));
                    } else if a.adapter == "google" && a.auth_mode != "oauth" {
                        headers.push(("x-goog-api-key".to_string(), a.api_key.clone()));
                    } else if a.adapter == "anthropic" && a.auth_mode != "oauth" {
                        headers.push(("x-api-key".to_string(), a.api_key.clone()));
                    } else {
                        headers
                            .push(("authorization".to_string(), format!("Bearer {}", a.api_key)));
                    }
                }
                for (name, value) in &a.static_headers {
                    if let Some((_, existing)) = headers
                        .iter_mut()
                        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
                    {
                        *existing = value.clone();
                    } else {
                        headers.push((name.clone(), value.clone()));
                    }
                }
                headers
            }
        }
    }

    fn project_id(&self) -> Option<String> {
        match self {
            Self::Antigravity(a) if !a.project_id.trim().is_empty() => Some(a.project_id.clone()),
            Self::Vertex(a) => Some(a.effective_project_id().to_string()),
            Self::OpenCode(_) => None,
            Self::Generic(a) if !a.project_id.is_empty() => Some(a.project_id.clone()),
            _ => None,
        }
    }

    fn refresh_request(&self) -> mahoquot_providers::RefreshRequest {
        match self {
            Self::Antigravity(a) => {
                mahoquot_providers::build_antigravity_refresh_request(&a.refresh_token)
            }
            Self::Claude(a) => mahoquot_providers::build_claude_refresh_request(&a.refresh_token),
            Self::Cursor(a) => mahoquot_providers::build_cursor_refresh_request(&a.refresh_token),
            Self::Kiro(a) => match a.auth_mode {
                mahoquot_providers::KiroAuthMode::Social => {
                    mahoquot_providers::build_kiro_social_refresh_request(
                        &a.refresh_token,
                        a.effective_region(),
                    )
                }
                mahoquot_providers::KiroAuthMode::Idc => {
                    mahoquot_providers::build_kiro_idc_refresh_request(
                        &a.refresh_token,
                        a.effective_region(),
                        &a.client_id,
                        &a.client_secret,
                    )
                }
                mahoquot_providers::KiroAuthMode::ExternalIdp if !a.client_id.is_empty() => {
                    mahoquot_providers::build_kiro_idc_refresh_request(
                        &a.refresh_token,
                        a.effective_region(),
                        &a.client_id,
                        &a.client_secret,
                    )
                }
                mahoquot_providers::KiroAuthMode::ExternalIdp
                | mahoquot_providers::KiroAuthMode::ApiKey
                | mahoquot_providers::KiroAuthMode::MachineToken => {
                    mahoquot_providers::build_refresh_request("")
                }
            },
            Self::Generic(a) if a.provider == "cline" => {
                mahoquot_providers::build_cline_refresh_request(&a.refresh_token)
            }
            Self::Generic(a) if a.provider == "xai" => {
                mahoquot_providers::xai::refresh_request(&a.refresh_token, &a.token_url)
            }
            Self::Generic(a)
                if a.provider == "kimi" || (a.auth_mode == "oauth" && !a.token_url.is_empty()) =>
            {
                mahoquot_providers::RefreshRequest {
                    url: a.token_url.clone(),
                    form_fields: vec![
                        ("grant_type".to_string(), "refresh_token".to_string()),
                        ("refresh_token".to_string(), a.refresh_token.clone()),
                        ("client_id".to_string(), a.client_id.clone()),
                    ],
                    json_body: None,
                    headers: Vec::new(),
                }
            }
            Self::Generic(_) => mahoquot_providers::build_refresh_request(""),
            Self::Vertex(_) => mahoquot_providers::build_refresh_request(""),
            Self::OpenCode(_) => mahoquot_providers::build_refresh_request(""),
            other => mahoquot_providers::build_refresh_request(&other.refresh_token()),
        }
    }
}

/// Refresh a Google AI Ultra credential and carry its DPoP state forward.
///
/// This cannot go through [`execute_refresh_spec`]: that path has no way to
/// attach the `DPoP` proof header or to read the `DPoP-Nonce` response header, so
/// Google would reject every refresh.
async fn google_ai_ultra_tokens(
    client: &reqwest::Client,
    credential: &serde_json::Value,
    auth_dir: &Path,
) -> Result<(mahoquot_providers::refresh::Tokens, Option<String>), RefreshError> {
    use mahoquot_providers::google_ai_ultra::{self, DpopKey, GoogleAiUltraClient, RefreshFailure};

    let field = |name: &str| {
        credential
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    let refresh_token = field("refresh_token");
    if refresh_token.is_empty() {
        return Err(RefreshError::Parse(
            "the Google AI Ultra credential has no refresh token; sign in again".to_string(),
        ));
    }
    let oauth =
        GoogleAiUltraClient::resolve_in(Some(auth_dir), field("client_id"), field("client_secret"))
            .map_err(RefreshError::Parse)?;
    let dpop_key: DpopKey = credential
        .get("dpop_key")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .ok_or_else(|| {
            RefreshError::Parse(
                "the Google AI Ultra credential has no usable DPoP key; sign in again".to_string(),
            )
        })?;
    if !dpop_key.is_self_consistent() {
        return Err(RefreshError::Parse(
            "the Google AI Ultra DPoP key does not match its public half; sign in again"
                .to_string(),
        ));
    }
    let cached_nonce = credential
        .get("dpop_nonce")
        .and_then(serde_json::Value::as_str);
    // An explicit `token_url` lets a deployment redirect the grant, matching how
    // the other Generic OAuth providers are configured.
    let token_url = match field("token_url") {
        "" => google_ai_ultra::GOOGLE_AI_ULTRA_TOKEN_URL,
        configured => configured,
    };

    let refreshed = google_ai_ultra::refresh_access_token_at(
        client,
        token_url,
        &oauth,
        refresh_token,
        &dpop_key,
        cached_nonce,
    )
    .await
    .map_err(|failure| match failure {
        // Named as final by Google, so it surfaces as a status the account
        // benching already treats as re-authentication.
        RefreshFailure::Reauthenticate(message) => RefreshError::Status {
            code: 401,
            body: message,
        },
        RefreshFailure::Retryable(message) => RefreshError::Parse(message),
    })?;

    Ok((
        mahoquot_providers::refresh::Tokens {
            access_token: refreshed.access_token,
            refresh_token: None,
            id_token: None,
            token_type: Some("Bearer".to_string()),
            expires_in: refreshed.expires_in,
        },
        refreshed.dpop_nonce,
    ))
}

pub struct AccountActivity(Arc<AccountMember>);
impl Drop for AccountActivity {
    fn drop(&mut self) {
        *self
            .0
            .last_activity
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = tokio::time::Instant::now();
        self.0.active_requests.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Antigravity meters Gemini and third-party (Claude/GPT) models against
/// separate upstream buckets — the live quota summary reports `gemini-5h` /
/// `gemini-weekly` beside `3p-5h` / `3p-weekly`. A 429 on one says nothing
/// about the other, so benching the whole account on a Gemini rate limit makes
/// Claude and GPT models unroutable while their allowance is untouched.
///
/// Returns the bucket group a model bills against, or `None` for providers that
/// meter the account as a single pool (where account-wide cooldown is correct).
pub fn model_quota_group<'a>(provider: &str, model: &'a str) -> Option<&'a str> {
    if provider == "antigravity" {
        Some(if model.starts_with("gemini-") {
            "gemini"
        } else {
            "3p"
        })
    } else if provider == "cline" {
        if model.contains("deepseek-v4.1-flash") {
            Some("deepseek-v4.1-flash")
        } else if model.contains("gemini-3.8-flash") {
            Some("cline-free/gemini-3.8-flash")
        } else {
            // Cline echoes a dated upstream id back in the 429 body
            // (`deepseek/deepseek-v4-flash-0731`) while the client asked for
            // `deepseek/deepseek-v4-flash`. Those resolved to two group keys, so
            // the bench landed where routing never looked and the account was
            // re-selected on the next request — each repeat stamping a fresh
            // reset. Strip the date suffix so both spellings share one key.
            match split_date_suffix(model) {
                Some(base) => Some(base),
                None => Some(model),
            }
        }
    } else {
        None
    }
}

/// Reserved bench-scope key for a cooldown that covers the whole account
/// rather than one quota group. The NUL prefix cannot collide with a group
/// name, which always comes from provider display text.
const ACCOUNT_BENCH_SCOPE: &str = "\u{0}account";

/// Consecutive failed attempts after which an account counts as degraded for
/// session affinity.
///
/// Health must stay `Available` across upstream 5xx (a transient 5xx never
/// benches an account), so nothing else stops `Router::select` from re-pinning
/// a conversation to an account that has failed every attempt since its last
/// success. Three matches `max-retry-credentials`, so one request exhausting
/// its failover budget is enough to release the pin — the observed incident
/// replayed a 503 four hundred times because it never was.
const DEGRADED_STREAK_THRESHOLD: u32 = 3;

/// Bench-scope key for a single-model cooldown. The NUL prefix keeps it apart
/// from provider quota-group names.
fn model_bench_key(model: &str) -> String {
    format!("\u{0}model:{model}")
}

/// Why an account, or one of its quota groups, is benched.
///
/// A deadline alone cannot describe a bench: a plan cap and a transient rate
/// limit both only "end later". Recording the cause is what lets the
/// exhaustion response say `daily-exhausted` when upstream actually named a
/// plan window, instead of applying that wording to every bench.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchKind {
    /// Upstream named a plan cap (daily or weekly window) that has to run out.
    QuotaExhausted,
    /// Upstream named a monthly request or credit plan cap.
    MonthlyQuotaExhausted,
    /// A transient rate limit the account recovers from on its own.
    RateLimited,
    /// The account's credit balance ran out; waiting will not help.
    OutOfCredit,
}

/// Split a trailing `-${4-digit month/day}` off a model id, returning the id
/// without it. Anything that does not look like that suffix is left alone.
pub(crate) fn split_date_suffix(model: &str) -> Option<&str> {
    let (base, suffix) = model.rsplit_once('-')?;
    if suffix.len() == 4 && suffix.bytes().all(|b| b.is_ascii_digit()) {
        Some(base)
    } else {
        None
    }
}

pub struct AccountMember {
    pub home_lease: Option<Arc<crate::home::HomeLease>>,
    pub id: String,
    pub file_path: PathBuf,
    request_retry_override: Option<i64>,
    config_retry_override: Option<Option<i64>>,
    pub inner: RwLock<ProviderAccount>,
    pub health: Arc<RwLock<Health>>,
    /// Per-quota-group cooldown deadlines (unix ms) for providers that meter
    /// model families separately. Empty for single-pool providers, whose
    /// cooldown lives in `health`.
    pub group_cooldowns: Arc<RwLock<BTreeMap<String, i64>>>,
    /// Quota groups benched because the upstream credit balance ran out rather
    /// than a timed quota (unix ms). Kept beside `group_cooldowns` so the two
    /// answer different questions: that map records when we retry, this one
    /// records why, which is what lets the exhaustion 503 tell an operator to
    /// top up instead of naming a reset that will never arrive.
    pub credit_benched: Arc<RwLock<BTreeMap<String, i64>>>,
    /// Why each benched quota group is benched, keyed exactly like
    /// `group_cooldowns` (plus [`ACCOUNT_BENCH_SCOPE`] for an account-wide
    /// bench). A missing entry means the cause was never recorded, which
    /// callers must report as unknown rather than assume was a plan cap.
    pub bench_kinds: Arc<RwLock<BTreeMap<String, BenchKind>>>,
    pub active_requests: Arc<AtomicU64>,
    pub last_activity: Arc<std::sync::Mutex<tokio::time::Instant>>,
    pub upstream_override: Option<String>,
    /// Usage-polling-only base; falls back to `upstream_override` when unset.
    pub usage_override: Option<String>,
    /// Where the prepaid balance of the key's Console organization comes from.
    pub org_billing: Option<OrgBillingSource>,
    pub proxy_url: Option<String>,
    pub ok_count: Arc<AtomicU64>,
    pub fail_count: Arc<AtomicU64>,
    /// Consecutive failed attempts since the last success. Cleared by
    /// `record_ok`, so it measures an unbroken run, not lifetime failures.
    pub fail_streak: Arc<AtomicU32>,
    pub refresh_lock: Arc<tokio::sync::Mutex<()>>,
    pub unsupported_models: Arc<RwLock<Vec<String>>>,
    pub usage: Arc<RwLock<crate::usage::AccountUsage>>,
    /// Per-display-model rolling 24h token-budget estimates for Cline free
    /// accounts; other providers never read them.
    pub cline_trackers: crate::cline_usage::ClineTrackers,
    pub devin_catalog: arc_swap::ArcSwapOption<crate::devin_catalog::DevinAccountCatalogState>,
    pub devin_discovery_seq: Arc<AtomicU64>,
    /// Set when the issuer rejected the refresh grant itself. The access token
    /// may still be valid, so inference continues until it actually expires;
    /// only the grant replay is suppressed. Cleared by any successful rotation.
    pub grant_rejected: Arc<std::sync::atomic::AtomicBool>,
    pub kiro_responses_flag: Arc<RwLock<KiroResponsesFlagState>>,
    pub claude_device_id: String,
    /// Cached Anthropic organization UUID from `GET /api/oauth/profile`.
    pub claude_organization_uuid: Arc<RwLock<Option<String>>>,
    /// Cached `cedar_ember` reset-grant offer from the latest `GET /api/oauth/usage?cedar_ember=1`.
    pub claude_reset_offer: Arc<RwLock<Option<crate::usage::CedarEmberStatus>>>,
    nekos_relay_cached: std::sync::atomic::AtomicBool,
    nekos_relay_trust_cache: bool,
}

/// Prepaid balance source for a Console API key, read from the credential's
/// `billing` block.
///
/// Anthropic reports an organization's spend through the Admin API but never
/// its balance, so the balance is a Console reading taken at `baseline_at`
/// minus everything the organization spent since. The spend is org-wide, which
/// keeps traffic from keys this gateway never sees in the figure.
#[derive(Clone, Debug, PartialEq)]
pub struct OrgBillingSource {
    pub admin_key: String,
    pub baseline_usd: f64,
    pub baseline_at_unix: i64,
}

pub(crate) fn org_billing_source(value: &serde_json::Value) -> Option<OrgBillingSource> {
    let billing = value.get("billing")?;
    let admin_key = billing.get("admin_key")?.as_str()?.trim();
    let baseline_usd = billing
        .get("baseline_usd")?
        .as_f64()
        .filter(|usd| usd.is_finite() && *usd >= 0.0)?;
    let baseline_at_unix =
        chrono::DateTime::parse_from_rfc3339(billing.get("baseline_at")?.as_str()?)
            .ok()?
            .timestamp();
    (!admin_key.is_empty()).then(|| OrgBillingSource {
        admin_key: admin_key.to_string(),
        baseline_usd,
        baseline_at_unix,
    })
}

fn compute_is_nekos_relay(
    account: &ProviderAccount,
    upstream_override: Option<&str>,
    usage_override: Option<&str>,
) -> bool {
    if !account.has_relay_api_key() {
        return false;
    }
    upstream_override
        .into_iter()
        .chain(usage_override)
        .filter_map(|target| reqwest::Url::parse(target).ok())
        .any(|target| {
            target.host_str().is_some_and(|host| {
                host.split('.')
                    .any(|label| matches!(label, "nekos" | "ccapi"))
            })
        })
}

#[derive(Debug, Default, Clone)]
pub struct KiroResponsesFlagState {
    pub known: bool,
    pub use_responses: bool,
    pub until_unix_ms: i64,
    pub last_recheck_ms: i64,
}

impl PoolMember for AccountMember {
    fn id(&self) -> &str {
        &self.id
    }

    fn health(&self) -> Health {
        *self
            .health
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn reset_at_unix(&self) -> Option<i64> {
        match self.health() {
            Health::Cooldown { until_unix_ms } => Some(until_unix_ms / 1000),
            _ => None,
        }
    }

    fn weight(&self) -> u32 {
        1
    }

    fn degraded_streak(&self) -> bool {
        self.fail_streak.load(Ordering::Relaxed) >= DEGRADED_STREAK_THRESHOLD
    }
}

impl AccountMember {
    pub fn for_test_with_claude_device_id(
        id: impl Into<String>,
        inner: ProviderAccount,
        device_id: impl Into<String>,
    ) -> Self {
        let mut member = Self::for_test_with_id(id, inner);
        member.claude_device_id = device_id.into();
        member
    }

    pub fn claude_device_id(&self) -> &str {
        &self.claude_device_id
    }

    pub fn for_test(inner: ProviderAccount) -> Self {
        Self::for_test_with_id("test", inner)
    }

    pub fn for_test_with_id(id: impl Into<String>, inner: ProviderAccount) -> Self {
        let claude_device_id = if inner.kind() == ProviderKind::Claude {
            generate_claude_device_id()
        } else {
            String::new()
        };
        Self {
            home_lease: None,
            id: id.into(),
            file_path: PathBuf::from("/dev/null"),
            request_retry_override: None,
            config_retry_override: None,
            inner: RwLock::new(inner),
            health: Arc::new(RwLock::new(Health::Available)),
            group_cooldowns: Arc::new(RwLock::new(BTreeMap::new())),
            credit_benched: Arc::new(RwLock::new(BTreeMap::new())),
            bench_kinds: Arc::new(RwLock::new(BTreeMap::new())),
            active_requests: Arc::new(AtomicU64::new(0)),
            last_activity: Arc::new(std::sync::Mutex::new(tokio::time::Instant::now())),
            upstream_override: None,
            usage_override: None,
            org_billing: None,
            proxy_url: None,
            ok_count: Arc::new(AtomicU64::new(0)),
            fail_count: Arc::new(AtomicU64::new(0)),
            fail_streak: Arc::new(AtomicU32::new(0)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            unsupported_models: Arc::new(RwLock::new(Vec::new())),
            usage: Arc::new(RwLock::new(Default::default())),
            cline_trackers: crate::cline_usage::ClineTrackers::from_env(),
            devin_catalog: arc_swap::ArcSwapOption::empty(),
            devin_discovery_seq: Arc::new(AtomicU64::new(0)),
            grant_rejected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kiro_responses_flag: Arc::new(RwLock::new(KiroResponsesFlagState::default())),
            claude_device_id,
            claude_organization_uuid: Arc::new(RwLock::new(None)),
            claude_reset_offer: Arc::new(RwLock::new(None)),
            nekos_relay_cached: std::sync::atomic::AtomicBool::new(false),
            nekos_relay_trust_cache: false,
        }
    }

    pub fn begin_activity(self: &Arc<Self>) -> AccountActivity {
        self.active_requests.fetch_add(1, Ordering::Relaxed);
        *self.last_activity.lock().unwrap_or_else(|p| p.into_inner()) = tokio::time::Instant::now();
        AccountActivity(self.clone())
    }

    pub fn record_ok(&self) {
        *self.last_activity.lock().unwrap_or_else(|p| p.into_inner()) = tokio::time::Instant::now();
        self.ok_count.fetch_add(1, Ordering::Relaxed);
        // Any success ends the run, so a recovered account can hold session
        // affinity again on the very next turn.
        self.fail_streak.store(0, Ordering::Relaxed);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        let mut guard = self
            .health
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Health::Cooldown { until_unix_ms } = *guard {
            if until_unix_ms <= now_ms {
                *guard = Health::Available;
            }
        }
    }

    /// Lift a Codex account-wide cooldown once a fresh quota poll shows the
    /// included quota is no longer exhausted.
    ///
    /// A 429 benches the account until the reported window reset, but a reset
    /// credit (or an upstream reset) can free the quota long before that. A
    /// benched account receives no traffic, so `record_ok` never runs to clear
    /// it and the account sits idle at 0% used until the stale deadline.
    /// Returns whether the cooldown was lifted.
    pub fn release_codex_cooldown_if_quota_free(&self, now_unix: i64) -> bool {
        if self.kind() != ProviderKind::Codex {
            return false;
        }
        let usage = self.usage_snapshot_at(now_unix);
        let has_reading = [&usage.primary, &usage.secondary]
            .iter()
            .any(|window| window.used_percent.is_some());
        if !has_reading
            || usage.is_codex_hard_limit_reached()
            || usage.is_codex_included_quota_exhausted(None, now_unix)
        {
            return false;
        }
        let mut guard = self
            .health
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, Health::Cooldown { .. }) {
            *guard = Health::Available;
            return true;
        }
        false
    }

    /// Clear the auth-failure bench after the credential refreshed successfully.
    ///
    /// `AuthFailed` is otherwise only reverted by a process restart, so an
    /// account whose token was rotated back into a working state stayed
    /// unroutable forever and the rotation accomplished nothing observable.
    /// `Disabled` is an operator decision and is never cleared here.
    /// Records that the issuer rejected this refresh grant.
    ///
    /// The credential is not dead until its access token expires: the reported
    /// defect was benching an account two hours early on a refresh rejection
    /// while a working token remained. Only the turned-over grant is refused.
    pub fn mark_grant_rejected(&self) {
        self.grant_rejected
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_grant_rejected(&self) -> bool {
        self.grant_rejected
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn clear_grant_rejection(&self) {
        self.grant_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn clear_auth_failure(&self) -> bool {
        let mut guard = self
            .health
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, Health::AuthFailed) {
            *guard = Health::Available;
            return true;
        }
        false
    }

    /// Whether the account is benched pending re-authentication.
    ///
    /// A rejected refresh grant is terminal, so retrying it on a timer cannot
    /// succeed and only risks the identity provider locking the client out.
    pub fn is_auth_failed(&self) -> bool {
        matches!(
            *self
                .health
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            Health::AuthFailed
        )
    }

    pub fn cline_trackers(&self) -> &crate::cline_usage::ClineTrackers {
        &self.cline_trackers
    }

    pub fn usage_snapshot(&self) -> crate::usage::AccountUsage {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.usage_snapshot_at(now_unix)
    }

    pub fn usage_snapshot_at(&self, now_unix: i64) -> crate::usage::AccountUsage {
        let usage = self.usage.read().map(|u| u.clone()).unwrap_or_default();
        let mut usage = crate::usage::with_quota_freshness(usage, now_unix, 360);
        if self.provider_name() == "cline" {
            usage.expire_stale_cline_limits(now_unix);
        }
        usage
    }

    /// The static relay key for x-api-key deployments, if this is one.
    pub fn relay_api_key(&self) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_api_key()
    }

    /// The registered relay plan label, only when `upstream_override` identifies
    /// the hidden nekos/ccapi shared-relay surface.
    pub fn relay_plan(&self) -> Option<String> {
        if !self.is_nekos_relay() {
            return None;
        }
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_plan()
    }

    /// Whether this member is a third-party relay (nekos / ccapi) rather than
    /// direct upstream.
    ///
    /// Only static relay API key accounts targeting a relay host are classified
    /// as nekos relay accounts. OAuth subscription accounts using an upstream
    /// override (e.g. proxying through ccapi) remain official subscription accounts.
    pub fn is_nekos_relay(&self) -> bool {
        if self.nekos_relay_trust_cache {
            return self.nekos_relay_cached.load(Ordering::Acquire);
        }
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        compute_is_nekos_relay(
            &inner,
            self.upstream_override.as_deref(),
            self.usage_override.as_deref(),
        )
    }

    pub fn set_usage(&self, mut usage: crate::usage::AccountUsage) {
        if let Ok(mut slot) = self.usage.write() {
            if usage.refreshed_at_unix.is_none() {
                if usage.reset_credits_available.is_none() {
                    usage.reset_credits_available = slot.reset_credits_available;
                }
                if usage.reset_credits.is_empty() {
                    usage.reset_credits = slot.reset_credits.clone();
                }
                usage.refreshed_at_unix = slot.refreshed_at_unix;
                if usage.last_refresh_error.is_none() {
                    usage.last_refresh_error = slot.last_refresh_error.clone();
                }
                if usage.refresh_status.is_none() {
                    usage.refresh_status = slot.refresh_status.clone();
                }
                if usage.model_availability.is_none() {
                    usage.model_availability = slot.model_availability.clone();
                }
                if usage.plan_type.is_none() {
                    usage.plan_type = slot.plan_type.clone();
                }
                if usage.groups.is_empty() {
                    usage.groups = slot.groups.clone();
                }
            }
            *slot = usage;
        }
    }

    pub fn claude_organization_uuid(&self) -> Option<String> {
        self.claude_organization_uuid
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_claude_organization_uuid(&self, uuid: Option<String>) {
        if let Ok(mut slot) = self.claude_organization_uuid.write() {
            *slot = uuid;
        }
    }

    pub fn claude_reset_offer(&self) -> Option<crate::usage::CedarEmberStatus> {
        self.claude_reset_offer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_claude_reset_offer(&self, offer: Option<crate::usage::CedarEmberStatus>) {
        if let Ok(mut slot) = self.claude_reset_offer.write() {
            *slot = offer;
        }
    }

    /// Optimistically remove a spent reset credit from the cached usage snapshot
    /// so that if the post-spend usage refresh is backed off or 429s, the UI
    /// does not continue offering the already-spent grant.
    pub fn record_spent_reset_credit(&self, grant_id: Option<&str>) {
        if let Ok(mut slot) = self.usage.write() {
            if let Some(id) = grant_id {
                let before = slot.reset_credits.len();
                slot.reset_credits
                    .retain(|credit| credit.id.as_deref() != Some(id));
                if slot.reset_credits.len() < before {
                    if let Some(avail) = slot.reset_credits_available.as_mut() {
                        *avail = (*avail - 1).max(0);
                    }
                }
            } else if let Some(avail) = slot.reset_credits_available.as_mut() {
                *avail = (*avail - 1).max(0);
            }
        }
    }

    /// Merges partial updates from response headers into the current usage
    /// without overwriting poll-only fields such as reset credits, or falsely
    /// freshening `refreshed_at_unix`.
    pub fn update_usage_from_headers(&self, header_usage: crate::usage::AccountUsage) {
        if let Ok(mut slot) = self.usage.write() {
            slot.apply_header_update(header_usage);
        }
    }

    /// Records a failed usage refresh attempt, setting status and error without
    /// discarding the last valid usage snapshot.
    pub fn record_quota_refresh_failure(&self, error: &str) {
        self.record_quota_refresh_failure_with_status(error, "error");
    }

    pub fn record_quota_refresh_failure_with_status(&self, error: &str, status: &str) {
        if let Ok(mut slot) = self.usage.write() {
            slot.last_refresh_error = Some(error.to_string());
            slot.refresh_status = Some(status.to_string());
        }
    }

    pub fn record_fail(&self) {
        *self.last_activity.lock().unwrap_or_else(|p| p.into_inner()) = tokio::time::Instant::now();
        self.fail_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an upstream 5xx for this account.
    ///
    /// Kept separate from [`Self::record_fail`], which also counts
    /// client-caused rejections (oversized payloads, model denials, 403s).
    /// Only a run of upstream server errors says the account itself is
    /// currently unusable, so only those extend the streak.
    pub fn record_server_error(&self) {
        self.fail_streak.fetch_add(1, Ordering::Relaxed);
    }

    pub fn kind(&self) -> ProviderKind {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .kind()
    }

    pub fn provider_name(&self) -> String {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => account.provider.clone(),
            account => account.kind().as_str().to_string(),
        }
    }

    /// Direct Console keys use the shared Anthropic adapter, without any
    /// subscription identity or relay behavior.
    pub fn is_claude_api_key(&self) -> bool {
        self.auth_kind() == Some("api_key")
    }

    pub fn auth_kind(&self) -> Option<&'static str> {
        match &*self.inner.read().unwrap_or_else(|p| p.into_inner()) {
            ProviderAccount::Generic(account)
                if account.provider == "claude"
                    && account.adapter == "anthropic"
                    && account.auth_mode == "api_key" =>
            {
                Some("api_key")
            }
            ProviderAccount::Claude(account) if account.api_key.is_none() => Some("subscription"),
            _ => None,
        }
    }

    pub fn permits_claude_lane(&self, model: &str) -> bool {
        match self.auth_kind() {
            Some("api_key") => model.ends_with("-api"),
            _ => !model.ends_with("-api") || self.kind() != ProviderKind::Claude,
        }
    }

    pub fn generic_base_url(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => Some(account.base_url.clone()),
            _ => None,
        }
    }

    pub fn generic_models(&self) -> Option<(String, Vec<String>)> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => {
                Some((account.provider.clone(), account.models.clone()))
            }
            _ => None,
        }
    }

    pub fn generic_supports_model(&self, model: &str, upstream: &str) -> bool {
        self.generic_supports_any_model(&[model, upstream])
    }

    pub(crate) fn generic_supports_any_model(&self, candidates: &[&str]) -> bool {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => {
                account.models.is_empty()
                    || account
                        .models
                        .iter()
                        .any(|m| candidates.iter().any(|candidate| m == candidate))
            }
            _ => true,
        }
    }

    pub fn generic_adapter(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => Some(account.adapter.clone()),
            _ => None,
        }
    }

    pub fn devin_models(&self) -> Option<Vec<String>> {
        if self.kind() != ProviderKind::Devin {
            return None;
        }
        if self.is_manually_disabled() {
            return Some(Vec::new());
        }
        let cat = self.devin_catalog.load();
        let catalog = cat.as_ref()?;
        if catalog.has_succeeded {
            Some(catalog.models.iter().map(|m| m.public_id.clone()).collect())
        } else {
            None
        }
    }

    pub fn devin_discovered_models(
        &self,
    ) -> Option<Vec<crate::devin_catalog::DiscoveredDevinModel>> {
        if self.kind() != ProviderKind::Devin {
            return None;
        }
        if self.is_manually_disabled() {
            return Some(Vec::new());
        }
        let cat = self.devin_catalog.load();
        let catalog = cat.as_ref()?;
        if catalog.has_succeeded {
            Some(catalog.models.clone())
        } else {
            None
        }
    }

    pub fn devin_catalog_state(
        &self,
    ) -> Option<Arc<crate::devin_catalog::DevinAccountCatalogState>> {
        self.devin_catalog.load_full()
    }

    pub fn set_devin_catalog_state(
        &self,
        state: Arc<crate::devin_catalog::DevinAccountCatalogState>,
    ) {
        self.devin_catalog.store(Some(state));
    }

    pub fn antigravity_discovered_models(
        &self,
    ) -> Option<std::collections::BTreeMap<String, crate::usage::ModelAvailability>> {
        if self.kind() != ProviderKind::Antigravity {
            return None;
        }
        if self.is_manually_disabled() {
            return Some(std::collections::BTreeMap::new());
        }
        let usage = self.usage.read().unwrap_or_else(|p| p.into_inner());
        usage.model_availability.clone()
    }

    pub fn antigravity_model_available(&self, upstream: &str) -> Option<bool> {
        if self.kind() != ProviderKind::Antigravity {
            return None;
        }
        if self.is_manually_disabled() {
            return Some(false);
        }
        let usage = self.usage.read().unwrap_or_else(|p| p.into_inner());
        usage
            .model_availability
            .as_ref()
            .map(|models| models.get(upstream).and_then(|m| m.available) == Some(true))
    }

    /// Catalog facts the Antigravity request labels need for `model`.
    ///
    /// The catalog is keyed by variant id (`gemini-3.8-flash-low`), and each
    /// variant maps to its own enum, so an exact lookup is the only correct
    /// one; a prefix or family match would report another variant's enum.
    pub fn antigravity_catalog_entry(
        &self,
        model: &str,
    ) -> Option<crate::usage::ModelAvailability> {
        if self.kind() != ProviderKind::Antigravity {
            return None;
        }
        let stripped = model.strip_prefix("antigravity/").unwrap_or(model);
        let usage = self.usage.read().unwrap_or_else(|p| p.into_inner());
        let discovered = usage.model_availability.as_ref()?;
        discovered
            .get(model)
            .or_else(|| discovered.get(stripped))
            .cloned()
    }

    pub fn supports_antigravity_model(&self, model: &str) -> bool {
        if self.kind() != ProviderKind::Antigravity || self.is_manually_disabled() {
            return false;
        }
        let unsupported = self
            .unsupported_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        if unsupported.iter().any(|m| m == model) {
            return false;
        }
        let stripped = model.strip_prefix("antigravity/").unwrap_or(model);
        let usage = self.usage.read().unwrap_or_else(|p| p.into_inner());
        match &usage.model_availability {
            Some(discovered) => {
                discovered
                    .get(model)
                    .and_then(|m| m.available)
                    .unwrap_or(false)
                    || discovered
                        .get(stripped)
                        .and_then(|m| m.available)
                        .unwrap_or(false)
            }
            None => is_antigravity_model(model) || is_antigravity_model(stripped),
        }
    }

    pub fn clone_for_snapshot(
        &self,
        new_catalog: Option<Arc<crate::devin_catalog::DevinAccountCatalogState>>,
    ) -> Self {
        Self {
            home_lease: self.home_lease.clone(),
            id: self.id.clone(),
            file_path: self.file_path.clone(),
            request_retry_override: self.request_retry_override,
            config_retry_override: self.config_retry_override,
            inner: RwLock::new(self.inner.read().unwrap_or_else(|p| p.into_inner()).clone()),
            health: Arc::clone(&self.health),
            group_cooldowns: Arc::clone(&self.group_cooldowns),
            credit_benched: Arc::clone(&self.credit_benched),
            bench_kinds: Arc::clone(&self.bench_kinds),
            active_requests: Arc::clone(&self.active_requests),
            last_activity: Arc::clone(&self.last_activity),
            upstream_override: self.upstream_override.clone(),
            usage_override: self.usage_override.clone(),
            org_billing: self.org_billing.clone(),
            proxy_url: self.proxy_url.clone(),
            ok_count: Arc::clone(&self.ok_count),
            fail_count: Arc::clone(&self.fail_count),
            fail_streak: Arc::clone(&self.fail_streak),
            refresh_lock: Arc::clone(&self.refresh_lock),
            unsupported_models: Arc::clone(&self.unsupported_models),
            usage: Arc::clone(&self.usage),
            cline_trackers: self.cline_trackers.clone(),
            devin_catalog: arc_swap::ArcSwapOption::new(new_catalog),
            devin_discovery_seq: Arc::clone(&self.devin_discovery_seq),
            grant_rejected: Arc::clone(&self.grant_rejected),
            kiro_responses_flag: Arc::clone(&self.kiro_responses_flag),
            claude_device_id: self.claude_device_id.clone(),
            claude_organization_uuid: Arc::clone(&self.claude_organization_uuid),
            claude_reset_offer: Arc::clone(&self.claude_reset_offer),
            nekos_relay_cached: std::sync::atomic::AtomicBool::new(self.is_nekos_relay()),
            nekos_relay_trust_cache: self.nekos_relay_trust_cache,
        }
    }

    /// Returns the effective upstream base URL for this account member.
    pub fn effective_base_url(&self) -> String {
        if let Some(ref override_url) = self.upstream_override {
            return override_url.clone();
        }
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        match &*inner {
            ProviderAccount::Devin(a) => a.api_server_url.clone(),
            ProviderAccount::Generic(a) => a.base_url.clone(),
            ProviderAccount::Cursor(_) => mahoquot_providers::CURSOR_UPSTREAM_BASE.to_string(),
            ProviderAccount::Claude(_) => "https://api.anthropic.com".to_string(),
            ProviderAccount::Codex(_) => "https://api.openai.com".to_string(),
            ProviderAccount::Antigravity(_) => "https://api.antigravity.dev".to_string(),
            ProviderAccount::Kiro(_) => "https://api.kiro.dev".to_string(),
            ProviderAccount::Vertex(_) => "https://api.vertex.dev".to_string(),
            ProviderAccount::OpenCode(_) => {
                mahoquot_providers::opencode::OPENCODE_UPSTREAM_BASE.to_string()
            }
        }
    }

    /// Returns true if `self` and `other` represent the exact same credential identity:
    /// matching account ID, provider kind, access token / secret, and effective upstream base URL.
    ///
    /// If an account token is reused but points to a different endpoint, or if credentials were
    /// replaced / rotated, this returns false so runtime state and router feedback are not conflated.
    pub fn same_credential_identity(&self, other: &Self) -> bool {
        if self.id != other.id || self.kind() != other.kind() {
            return false;
        }
        if self.access_token() != other.access_token() {
            return false;
        }
        if self.effective_base_url() != other.effective_base_url() {
            return false;
        }
        true
    }

    /// Returns true if `self` and `other` share the exact underlying mutable runtime cells
    /// (`ok_count`, `fail_count`, `health`).
    pub fn shares_runtime_identity(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.ok_count, &other.ok_count)
            && Arc::ptr_eq(&self.fail_count, &other.fail_count)
            && Arc::ptr_eq(&self.health, &other.health)
    }

    pub fn supports_devin_model(&self, requested: &str, canonical: &str, upstream: &str) -> bool {
        if self.kind() != ProviderKind::Devin || self.is_manually_disabled() {
            return false;
        }
        let unsupported = self
            .unsupported_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        if unsupported
            .iter()
            .any(|m| m == requested || m == canonical || m == upstream)
        {
            return false;
        }
        let cat = self.devin_catalog.load();
        match &*cat {
            Some(catalog) => catalog.models.iter().any(|m| {
                m.public_id == requested
                    || m.public_id == canonical
                    || m.model_uid == upstream
                    || m.model_uid == requested
            }),
            None => false,
        }
    }

    pub fn devin_upstream_model_uid(&self, model: &str) -> Option<String> {
        if self.kind() != ProviderKind::Devin {
            return None;
        }
        let cat = self.devin_catalog.load();
        let catalog = cat.as_ref()?;
        catalog.models.iter().find_map(|m| {
            if m.public_id == model || m.model_uid == model {
                Some(m.model_uid.clone())
            } else {
                None
            }
        })
    }

    pub fn devin_model_supports_vision(&self, model: &str) -> bool {
        if self.kind() != ProviderKind::Devin {
            return false;
        }
        let cat = self.devin_catalog.load();
        let Some(catalog) = cat.as_ref() else {
            return false;
        };
        catalog
            .models
            .iter()
            .any(|m| (m.public_id == model || m.model_uid == model) && m.supports_images)
    }

    pub fn devin_model_metadata(
        &self,
        model: &str,
    ) -> Option<crate::devin_catalog::DiscoveredDevinModel> {
        if self.kind() != ProviderKind::Devin {
            return None;
        }
        let cat = self.devin_catalog.load();
        let catalog = cat.as_ref()?;
        catalog
            .models
            .iter()
            .find(|m| m.public_id == model || m.model_uid == model)
            .cloned()
    }

    pub fn project_id(&self) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .project_id()
    }

    pub fn kiro_profile_arn(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Kiro(account) if !account.profile_arn.is_empty() => {
                Some(account.profile_arn.clone())
            }
            _ => None,
        }
    }

    pub fn kiro_region(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Kiro(account) => Some(account.effective_region().to_string()),
            _ => None,
        }
    }

    pub fn kiro_token_type(&self) -> Option<&'static str> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Kiro(account) => {
                mahoquot_providers::kiro_token_type_header(account.auth_mode)
            }
            _ => None,
        }
    }

    pub fn vertex_location(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Vertex(account) => Some(account.effective_location().to_string()),
            _ => None,
        }
    }

    pub fn email(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Codex(a) => Some(a.email.clone()),
            ProviderAccount::Antigravity(a) => Some(a.email.clone()),
            ProviderAccount::Claude(a) => Some(a.email.clone()),
            ProviderAccount::Cursor(a) => Some(a.email.clone()),
            ProviderAccount::Kiro(a) => Some(a.email.clone()),
            ProviderAccount::Vertex(a) => Some(a.email.clone()),
            ProviderAccount::OpenCode(_) => None,
            ProviderAccount::Devin(a) => a.email.clone(),
            ProviderAccount::Generic(_) => None,
        }
    }

    pub fn account_id(&self) -> Option<String> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Codex(a) => Some(a.account_id.clone()),
            ProviderAccount::Claude(a) => Some(a.account_id.clone()),
            _ => None,
        }
    }

    pub fn xai_account(&self) -> Option<mahoquot_providers::xai::XaiAccount> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) if account.provider == "xai" => {
                let json = serde_json::to_value(account).ok()?;
                mahoquot_providers::xai::XaiAccount::from_record(&json).ok()
            }
            _ => None,
        }
    }

    pub fn is_manually_disabled(&self) -> bool {
        if self.health() == mahoquot_types::Health::Disabled {
            return true;
        }
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            ProviderAccount::Generic(account) => account.disabled,
            ProviderAccount::Antigravity(account) => account.disabled,
            ProviderAccount::Claude(account) => account.disabled,
            ProviderAccount::Cursor(account) => account.disabled,
            ProviderAccount::Kiro(account) => account.disabled,
            ProviderAccount::Vertex(account) => account.disabled,
            ProviderAccount::Devin(account) => account.disabled,
            ProviderAccount::OpenCode(account) => account.disabled,
            ProviderAccount::Codex(_) => false,
        }
    }

    pub fn supports_model(&self, model: &str) -> bool {
        self.supports_model_in(mahoquot_registry::embedded_snapshot(), model)
    }

    /// Registry-authoritative variant of [`Self::supports_model`].
    ///
    /// A Claude account claims exactly the models the active catalog binds to the
    /// claude provider. The name-shaped fallback is deliberately gone: it made a
    /// Claude account answer for Antigravity's `-thinking` and `-5-5-*` entries
    /// purely because their ids read like Anthropic model names.
    pub fn supports_model_in(
        &self,
        snapshot: &mahoquot_registry::RegistrySnapshot,
        model: &str,
    ) -> bool {
        if !self.permits_claude_lane(model) {
            return false;
        }
        let declared = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                ProviderAccount::Generic(account) if account.provider == "xai" => {
                    account.models.iter().any(|candidate| candidate == model)
                }
                ProviderAccount::Generic(account) => {
                    account.models.is_empty()
                        || account.models.iter().any(|candidate| candidate == model)
                }
                ProviderAccount::Devin(_) => {
                    let upstream = model.strip_prefix("devin/").unwrap_or(model);
                    let canonical = if model.starts_with("devin/") {
                        model.to_string()
                    } else {
                        format!("devin/{model}")
                    };
                    self.supports_devin_model(model, &canonical, upstream)
                }
                ProviderAccount::Claude(_) => {
                    let bound = mahoquot_providers::claude::is_claude_model_in_snapshot(
                        snapshot,
                        strip_claude_route_prefix(model),
                    );
                    if model.starts_with("anthropic-") || model.starts_with("anthropic/") {
                        !self.is_nekos_relay() && bound
                    } else if model.starts_with("nekos-") || model.starts_with("nekos/") {
                        self.is_nekos_relay() && bound
                    } else {
                        bound
                    }
                }
                ProviderAccount::Antigravity(_) => self.supports_antigravity_model(model),
                account => account.kind().serves_model_in(snapshot, model),
            }
        };
        if !declared {
            return false;
        }
        let guard = self
            .unsupported_models
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !guard.iter().any(|m| m == model)
    }

    pub fn mark_model_unsupported(&self, model: &str) {
        let mut guard = self
            .unsupported_models
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.iter().any(|m| m == model) {
            guard.push(model.to_string());
        }
    }

    /// Re-admits the account for a model it was excluded from.
    pub fn unmark_model_unsupported(&self, model: &str) {
        self.unsupported_models
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|m| m != model);
    }

    pub fn set_health(&self, health: Health) {
        let mut guard = self
            .health
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = health;
    }

    /// The quota group `model` bills against on this account, if its provider
    /// meters model families separately.
    pub fn quota_group_for<'a>(&self, model: &'a str) -> Option<&'a str> {
        model_quota_group(&self.provider_name(), model)
    }

    /// Earliest still-active per-model quota deadline (unix ms), or `None`
    /// when every quota group on this account is routable.
    ///
    /// Display-only: routing already decides availability per model, but
    /// `/admin/stats` only read account-wide health, so an account benched for
    /// one lane still reported itself `available` while requests were 503ing.
    pub fn earliest_group_cooldown_ms(&self, now_ms: i64) -> Option<i64> {
        self.group_cooldowns
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|deadline| **deadline > now_ms)
            .min()
            .copied()
    }

    /// Bench only the quota group `model` belongs to, leaving the rest of the
    /// account routable. Returns false when the provider has no group split, so
    /// the caller falls back to an account-wide cooldown.
    pub fn set_group_cooldown(&self, model: &str, until_unix_ms: i64) -> bool {
        let Some(group) = self.quota_group_for(model) else {
            return false;
        };
        let mut guard = self
            .group_cooldowns
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = guard.entry(group.to_string()).or_insert(until_unix_ms);
        // A later deadline wins: a repeated 429 must not shorten an existing
        // bench, and an earlier one must not extend it past what upstream said.
        *slot = (*slot).max(until_unix_ms);
        true
    }

    /// Whether this account may currently serve `model`, considering only the
    /// per-group cooldowns. Account-wide health is checked separately.
    pub fn group_available(&self, model: &str, now_unix_ms: i64) -> bool {
        let guard = self
            .group_cooldowns
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A documented model/overage-scoped rejection benches only that model.
        if guard
            .get(&model_bench_key(model))
            .is_some_and(|until| *until > now_unix_ms)
        {
            return false;
        }
        let Some(group) = self.quota_group_for(model) else {
            return true;
        };
        guard.get(group).is_none_or(|until| *until <= now_unix_ms)
    }

    /// Bench exactly one model on this account (Claude overage/model-scoped
    /// rejection), leaving the account and its other models routable.
    pub fn set_model_cooldown(&self, model: &str, until_unix_ms: i64) {
        let mut guard = self
            .group_cooldowns
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = guard.entry(model_bench_key(model)).or_insert(until_unix_ms);
        *slot = (*slot).max(until_unix_ms);
    }

    pub fn set_model_bench_kind(&self, model: &str, kind: BenchKind) {
        self.bench_kinds
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(model_bench_key(model), kind);
    }

    pub fn clear_model_cooldowns(&self) {
        let prefix = "\u{0}model:";
        self.group_cooldowns
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| !key.starts_with(prefix));
        self.bench_kinds
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| !key.starts_with(prefix));
    }

    pub fn usage_exhausted_reset_at_unix(&self, now_unix: i64) -> Option<i64> {
        self.usage_snapshot_at(now_unix)
            .exhausted_reset_at_unix(now_unix)
    }

    pub fn model_reset_at_unix(&self, model: &str) -> Option<i64> {
        let guard = self
            .group_cooldowns
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&model_bench_key(model))
            .map(|until_ms| until_ms / 1000)
    }

    pub fn bench_reset_at_unix(&self, model: &str) -> Option<i64> {
        match (
            self.group_reset_at_unix(model),
            self.model_reset_at_unix(model),
        ) {
            (Some(group), Some(single)) => Some(group.max(single)),
            (group, single) => group.or(single),
        }
    }

    pub fn kiro_responses_flag_cached(&self, now_ms: i64) -> Option<bool> {
        let guard = self
            .kiro_responses_flag
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (guard.until_unix_ms > now_ms).then_some(guard.use_responses)
    }

    pub fn kiro_responses_flag_fallback(&self) -> bool {
        let guard = self
            .kiro_responses_flag
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.known && guard.use_responses
    }

    pub fn record_kiro_responses_flag(&self, use_responses: bool, now_ms: i64) {
        let mut guard = self
            .kiro_responses_flag
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.known = true;
        guard.use_responses = use_responses;
        guard.until_unix_ms = now_ms.saturating_add(15 * 60 * 1000);
        guard.last_recheck_ms = now_ms;
    }

    pub fn record_kiro_responses_flag_failure(&self, now_ms: i64) {
        let mut guard = self
            .kiro_responses_flag
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.until_unix_ms = now_ms.saturating_add(60 * 1000);
        guard.last_recheck_ms = now_ms;
    }

    pub fn can_recheck_kiro_responses_flag(&self, now_ms: i64) -> bool {
        let guard = self
            .kiro_responses_flag
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        now_ms.saturating_sub(guard.last_recheck_ms) >= 30 * 1000
    }

    pub fn build_kiro_responses_headers(&self, attempt: usize) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "authorization".to_string(),
                format!("Bearer {}", self.access_token()),
            ),
            ("content-type".to_string(), "application/json".to_string()),
            ("accept".to_string(), "text/event-stream".to_string()),
            (
                "user-agent".to_string(),
                mahoquot_providers::kiro_cli_user_agent(),
            ),
            (
                "x-amzn-kiro-origin".to_string(),
                mahoquot_providers::KIRO_CLI_ORIGIN.to_string(),
            ),
            (
                "x-amzn-codewhisperer-optout".to_string(),
                "true".to_string(),
            ),
            (
                "x-amzn-kiro-attempt".to_string(),
                format!("{};max=3", attempt.max(1)),
            ),
        ];
        if let Some(profile_arn) = self
            .kiro_profile_arn()
            .filter(|value| !value.trim().is_empty())
        {
            headers.push(("x-amzn-kiro-profile".to_string(), profile_arn));
        }
        if let Some(token_type) = self.kiro_token_type() {
            headers.push(("tokentype".to_string(), token_type.to_string()));
        }
        headers
    }

    pub fn build_kiro_control_plane_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "authorization".to_string(),
                format!("Bearer {}", self.access_token()),
            ),
            ("accept".to_string(), "application/json".to_string()),
            (
                "user-agent".to_string(),
                mahoquot_providers::kiro_cli_user_agent(),
            ),
            (
                "x-amz-user-agent".to_string(),
                mahoquot_providers::kiro_cli_amz_user_agent(),
            ),
        ];
        if let Some(token_type) = self.kiro_token_type() {
            headers.push(("tokentype".to_string(), token_type.to_string()));
        }
        headers
    }

    /// Clears every bench that gates `model` on this account: the quota
    /// group's cooldown, the single-model cause and credit bench, the
    /// account-wide cause, and a timed account-wide cooldown that is still in
    /// the future. Auth states (`AuthFailed`, `Disabled`) are deliberately
    /// untouched — a quota probe must not bypass authentication. Returns true
    /// when any state changed.
    pub fn clear_model_quota_bench(&self, model: &str, now_unix_ms: i64) -> bool {
        let mut cleared = false;
        let model_key = model_bench_key(model);
        let group = self.quota_group_for(model);
        {
            let mut cooldowns = self
                .group_cooldowns
                .write()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(group) = group {
                cleared |= cooldowns.remove(group).is_some();
            }
            cleared |= cooldowns.remove(&model_key).is_some();
        }
        {
            let mut kinds = self.bench_kinds.write().unwrap_or_else(|p| p.into_inner());
            if let Some(group) = group {
                cleared |= kinds.remove(group).is_some();
            }
            cleared |= kinds.remove(&model_key).is_some();
            cleared |= kinds.remove(ACCOUNT_BENCH_SCOPE).is_some();
        }
        {
            let mut credit = self
                .credit_benched
                .write()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(group) = group {
                cleared |= credit.remove(group).is_some();
            }
            cleared |= credit.remove(&model_key).is_some();
        }
        let stale = match *self.health.read().unwrap_or_else(|p| p.into_inner()) {
            Health::Cooldown { until_unix_ms } => until_unix_ms > now_unix_ms,
            _ => false,
        };
        if stale {
            *self.health.write().unwrap_or_else(|p| p.into_inner()) = Health::Available;
            cleared = true;
        }
        cleared
    }

    /// [`Self::clear_model_quota_bench`] for every group at once, plus the
    /// account-wide scope. Used by the management surface to clear benches
    /// without a gateway restart.
    pub fn clear_all_quota_benches(&self, now_unix_ms: i64) -> bool {
        let mut cleared = false;
        {
            let mut guard = self
                .group_cooldowns
                .write()
                .unwrap_or_else(|p| p.into_inner());
            if !guard.is_empty() {
                guard.clear();
                cleared = true;
            }
        }
        {
            let mut guard = self
                .credit_benched
                .write()
                .unwrap_or_else(|p| p.into_inner());
            if !guard.is_empty() {
                guard.clear();
                cleared = true;
            }
        }
        {
            let mut guard = self.bench_kinds.write().unwrap_or_else(|p| p.into_inner());
            if !guard.is_empty() {
                guard.clear();
                cleared = true;
            }
        }
        let stale = match *self.health.read().unwrap_or_else(|p| p.into_inner()) {
            Health::Cooldown { until_unix_ms } => until_unix_ms > now_unix_ms,
            _ => false,
        };
        if stale {
            *self.health.write().unwrap_or_else(|p| p.into_inner()) = Health::Available;
            cleared = true;
        }
        cleared
    }

    /// The benched-group reset (unix secs) for `model`, when this account's
    /// provider meters it in a currently-benched group. Mirrors
    /// `group_available`'s group resolution so exhaustion ETAs and routability
    /// agree on the same deadline.
    pub fn group_reset_at_unix(&self, model: &str) -> Option<i64> {
        let group = self.quota_group_for(model)?;
        let guard = self
            .group_cooldowns
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(group).map(|until_ms| until_ms / 1000)
    }

    /// Record that `model`'s quota group is benched because the account's
    /// upstream credit balance ran out. Mirrors [`Self::set_group_cooldown`]
    /// in both group resolution and its later-deadline-wins rule, so the two
    /// maps never disagree about which group or until when.
    pub fn set_group_credit_bench(&self, model: &str, until_unix_ms: i64) {
        let Some(group) = self.quota_group_for(model) else {
            return;
        };
        let mut guard = self
            .credit_benched
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = guard.entry(group.to_string()).or_insert(until_unix_ms);
        *slot = (*slot).max(until_unix_ms);
    }

    /// Whether `model`'s quota group is benched for a credit balance right
    /// now. An expired mark is read as false rather than removed: the deadline
    /// already governs routability, this only labels it.
    pub fn group_credit_benched(&self, model: &str, now_unix_ms: i64) -> bool {
        let Some(group) = self.quota_group_for(model) else {
            return false;
        };
        let guard = self
            .credit_benched
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(group).is_some_and(|until| *until > now_unix_ms)
    }

    /// Records why `model`'s quota group is benched. Returns false when the
    /// provider has no group split, so the caller records an account-wide
    /// cause instead.
    pub fn set_group_bench_kind(&self, model: &str, kind: BenchKind) -> bool {
        let Some(group) = self.quota_group_for(model) else {
            return false;
        };
        self.bench_kinds
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(group.to_string(), kind);
        true
    }

    /// Records why the whole account is benched, for providers whose models
    /// share one pool.
    pub fn set_account_bench_kind(&self, kind: BenchKind) {
        self.bench_kinds
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(ACCOUNT_BENCH_SCOPE.to_string(), kind);
    }

    /// Why this account cannot serve `model` right now, when both a recorded
    /// cause and a still-active deadline exist.
    ///
    /// `None` means the account is not benched for `model`, or the bench
    /// predates the recorded cause. Callers must treat that as unknown rather
    /// than assume a plan cap.
    pub fn bench_kind_for_model(&self, model: &str, now_unix_ms: i64) -> Option<BenchKind> {
        let kinds = self
            .bench_kinds
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let model_key = model_bench_key(model);
        let model_active = self
            .group_cooldowns
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&model_key)
            .is_some_and(|deadline| *deadline > now_unix_ms);
        if model_active {
            return kinds.get(&model_key).copied();
        }
        if let Some(group) = self.quota_group_for(model) {
            let group_active = self
                .group_cooldowns
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(group)
                .is_some_and(|deadline| *deadline > now_unix_ms);
            if group_active {
                return kinds.get(group).copied();
            }
        }
        match self.health() {
            Health::Cooldown { until_unix_ms } if until_unix_ms > now_unix_ms => {
                kinds.get(ACCOUNT_BENCH_SCOPE).copied()
            }
            _ => None,
        }
    }

    pub fn is_expired(&self, now_unix: i64) -> bool {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.is_expired(now_unix)
    }

    /// The bootstrap `client` field is an anonymous per-account id, minted on
    /// first use and persisted so it survives restarts. It is deliberately
    /// random rather than derived from the machine, which would be a stable
    /// device fingerprint.
    async fn ensure_mimo_client_id(
        &self,
        settings: Option<Arc<crate::management::store::SettingsStore>>,
    ) -> Result<(String, String), RefreshError> {
        let (token_url, client_id) = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ProviderAccount::Generic(account) = &*guard else {
                return Err(RefreshError::Parse(
                    "mimo account kind mismatch".to_string(),
                ));
            };
            (account.token_url.clone(), account.client_id.clone())
        };
        let bootstrap_url = if token_url.is_empty() {
            mahoquot_providers::MIMO_BOOTSTRAP_URL.to_string()
        } else {
            token_url
        };
        if !client_id.is_empty() {
            return Ok((bootstrap_url, client_id));
        }
        let fresh = uuid::Uuid::new_v4().to_string();
        let content = tokio::fs::read_to_string(&self.file_path).await?;
        let mut root: serde_json::Value =
            serde_json::from_str(&content).map_err(|e| RefreshError::Parse(e.to_string()))?;
        let expected = root.clone();
        root.as_object_mut()
            .ok_or_else(|| RefreshError::Parse("root is not a JSON object".to_string()))?
            .insert(
                "client_id".to_string(),
                serde_json::Value::String(fresh.clone()),
            );
        commit_refresh(self.file_path.clone(), Some(expected), root, settings).await?;
        self.reload_from_file_async()
            .await
            .map_err(|e| RefreshError::Parse(e.to_string()))?;
        Ok((bootstrap_url, fresh))
    }

    pub fn build_upstream_headers(&self) -> Vec<(String, String)> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.build_upstream_headers()
    }

    pub fn access_token(&self) -> String {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.access_token()
    }

    pub fn refresh_token(&self) -> String {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.refresh_token()
    }

    fn load_provider_account(
        kind: ProviderKind,
        file_path: &std::path::Path,
        id: &str,
    ) -> Result<ProviderAccount, LoadError> {
        let reloaded = match kind {
            ProviderKind::Codex => {
                let mut a = mahoquot_providers::load_codex_account(file_path)?;
                if a.identity_slug.is_empty() {
                    a.identity_slug = id.to_string();
                }
                ProviderAccount::Codex(a)
            }
            ProviderKind::Antigravity => {
                let mut a = load_antigravity_account(file_path)?;
                if a.identity_slug.is_empty() {
                    a.identity_slug = id.to_string();
                }
                ProviderAccount::Antigravity(a)
            }
            ProviderKind::Vertex => {
                let mut account = mahoquot_providers::load_vertex_account(file_path)?;
                if account.identity_slug.is_empty() {
                    account.identity_slug = id.to_string();
                }
                ProviderAccount::Vertex(account)
            }
            ProviderKind::Devin => {
                let content = std::fs::read_to_string(file_path)?;
                let value: serde_json::Value =
                    serde_json::from_str(&content).map_err(|e| LoadError::Parse {
                        path: file_path.to_path_buf(),
                        msg: e.to_string(),
                    })?;
                let mut devin: mahoquot_providers::DevinAccount = serde_json::from_value(value)
                    .map_err(|_| LoadError::Parse {
                        path: file_path.to_path_buf(),
                        msg: "invalid devin credential format".to_string(),
                    })?;
                if devin.identity_slug.is_empty() {
                    devin.identity_slug = id.to_string();
                }
                let validated = devin.validate().map_err(|e| LoadError::Parse {
                    path: file_path.to_path_buf(),
                    msg: format!("invalid Devin account: {e}"),
                })?;
                ProviderAccount::Devin(validated)
            }
            other => {
                let content = std::fs::read_to_string(file_path)?;
                let value: serde_json::Value =
                    serde_json::from_str(&content).map_err(|e| LoadError::Parse {
                        path: file_path.to_path_buf(),
                        msg: e.to_string(),
                    })?;
                let mut reloaded =
                    provider_account_from_value(other, value).map_err(|e| LoadError::Parse {
                        path: file_path.to_path_buf(),
                        msg: e.to_string(),
                    })?;
                if identity_slug_of(&reloaded).is_empty() {
                    set_identity_slug(&mut reloaded, id.to_string());
                }
                reloaded
            }
        };
        Ok(reloaded)
    }

    pub fn reload_from_file(&self) -> Result<(), LoadError> {
        let reloaded = Self::load_provider_account(self.kind(), &self.file_path, &self.id)?;
        let nekos_relay = compute_is_nekos_relay(
            &reloaded,
            self.upstream_override.as_deref(),
            self.usage_override.as_deref(),
        );
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = reloaded;
        self.nekos_relay_cached
            .store(nekos_relay, Ordering::Release);
        Ok(())
    }

    async fn reload_from_file_async(&self) -> Result<(), LoadError> {
        let kind = self.kind();
        let file_path = self.file_path.clone();
        let id = self.id.clone();
        let err_path = self.file_path.clone();
        let reloaded =
            tokio::task::spawn_blocking(move || Self::load_provider_account(kind, &file_path, &id))
                .await
                .map_err(|e| LoadError::Parse {
                    path: err_path,
                    msg: e.to_string(),
                })??;
        let nekos_relay = compute_is_nekos_relay(
            &reloaded,
            self.upstream_override.as_deref(),
            self.usage_override.as_deref(),
        );
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = reloaded;
        self.nekos_relay_cached
            .store(nekos_relay, Ordering::Release);
        Ok(())
    }

    pub async fn refresh(
        &self,
        client: &reqwest::Client,
        refresh_url: &str,
        presented_token: Option<&str>,
    ) -> Result<bool, RefreshError> {
        self.refresh_with_store(client, refresh_url, presented_token, None)
            .await
    }

    pub(crate) async fn refresh_with_store(
        &self,
        client: &reqwest::Client,
        refresh_url: &str,
        presented_token: Option<&str>,
        settings: Option<Arc<crate::management::store::SettingsStore>>,
    ) -> Result<bool, RefreshError> {
        // Relay keys are static; there is nothing to refresh and the token
        // endpoint would only reject the empty grant.
        if self.relay_api_key().is_some() || self.kind() == ProviderKind::Devin {
            return Ok(false);
        }
        if presented_token.is_some() {
            tracing::debug!(name: "reactive_refresh_entered", account = self.id());
        }
        let _guard = self.refresh_lock.lock().await;

        // A rescan can publish another member while this file's rotation is
        // in flight. Re-read its committed generation before testing expiry
        // or choosing a grant; the mutex alone does not update that snapshot.
        self.reload_from_file_async()
            .await
            .map_err(|error| RefreshError::Parse(error.to_string()))?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if let Some(stale_token) = presented_token {
            if self.access_token() != stale_token {
                return Ok(false);
            }
        } else if !self.is_expired(now_unix) {
            return Ok(false);
        }

        if self.provider_name() == "meta" {
            return crate::compat::meta::refresh_member(self, client, presented_token, settings)
                .await
                .map_err(RefreshError::Parse);
        }

        if mahoquot_providers::kimi::is_provider(&self.provider_name()) {
            'kimi: {
                let raw = tokio::fs::read(&self.file_path).await?;
                let mut credential: serde_json::Value = serde_json::from_slice(&raw)
                    .map_err(|error| RefreshError::Parse(error.to_string()))?;
                let expected = credential.clone();
                let domain = mahoquot_providers::kimi::credential_domain(&credential);
                let token_url = credential
                    .get("token_url")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}/api/oauth/token", domain.oauth_host()));
                // A credential whose token endpoint is not Kimi's own OAuth path is a
                // generic OAuth contract; refresh it through the shared path below.
                let Some(oauth_host) = token_url.strip_suffix("/api/oauth/token") else {
                    break 'kimi;
                };
                let api_base = self
                    .upstream_override
                    .clone()
                    .or_else(|| self.generic_base_url())
                    .unwrap_or_else(|| domain.api_base().to_string());
                let native = mahoquot_providers::kimi::KimiClient::with_endpoints(
                    client.clone(),
                    oauth_host,
                    &api_base,
                    mahoquot_providers::kimi::device_identity(&credential),
                );
                let grant = credential
                    .get("refresh_token")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| RefreshError::Parse("missing refresh token".into()))?;
                let update = native
                    .refresh_tokens(grant)
                    .await
                    .map_err(|error| match error {
                        mahoquot_providers::kimi::Error::Http(code) => RefreshError::Status {
                            code,
                            body: "Kimi refresh rejected".into(),
                        },
                        other => RefreshError::Parse(other.to_string()),
                    })?;
                update
                    .apply(&mut credential, now_unix)
                    .map_err(|error| RefreshError::Parse(error.to_string()))?;
                credential = commit_refresh(
                    self.file_path.clone(),
                    Some(expected),
                    credential,
                    settings.clone(),
                )
                .await?;
                self.reload_from_file_async()
                    .await
                    .map_err(|error| RefreshError::Parse(error.to_string()))?;
                match native.fetch_models(&self.access_token()).await {
                    Ok(models) => {
                        let expected = credential.clone();
                        credential["models"] = serde_json::json!(models);
                        commit_refresh(self.file_path.clone(), Some(expected), credential, settings.clone()).await?;
                        self.reload_from_file_async()
                            .await
                            .map_err(|error| RefreshError::Parse(error.to_string()))?;
                    }
                    Err(_) => tracing::warn!(account = self.id(), "Kimi catalog refresh failed; retained previous models and committed tokens"),
                }
                return Ok(true);
            }
        }

        let spec = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .refresh_request();
        let url = resolve_refresh_url(self.kind(), refresh_url, spec.url.as_str());
        // Capture the grant generation before issuing network requests.
        let mimo = if self.generic_adapter().as_deref() == Some("mimo-free") {
            Some(self.ensure_mimo_client_id(settings.clone()).await?)
        } else {
            None
        };
        let expected: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&self.file_path).await?)
                .map_err(|error| RefreshError::Parse(error.to_string()))?;
        let expected_access = match self.kind() {
            ProviderKind::Generic => expected.get("api_key"),
            ProviderKind::Vertex => expected
                .get("access_token")
                .or_else(|| expected.get("api_key")),
            _ => expected.get("access_token"),
        };
        if (self.kind() != ProviderKind::Vertex
            && expected
                .get("refresh_token")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                != self.refresh_token())
            || expected_access
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                != self.access_token()
        {
            return Err(RefreshError::Parse(
                "credential grant changed before refresh".into(),
            ));
        }
        let codex_claim = if self.kind() == ProviderKind::Codex {
            let auth_dir = settings
                .as_ref()
                .map(|settings| {
                    settings
                        .storage_manager()
                        .map(|store| store.auth_dir())
                        .unwrap_or_else(|| PathBuf::from(&settings.current().auth_dir))
                })
                .unwrap_or_else(|| {
                    self.file_path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .to_path_buf()
                });
            let client_id = spec
                .form_fields
                .iter()
                .find(|(name, _)| name == "client_id")
                .map(|(_, value)| value.as_str())
                .unwrap_or_default();
            let key = codex_refresh_claim_key(client_id, &self.refresh_token());
            let (claim, receipt) =
                tokio::task::spawn_blocking(move || CodexRefreshClaim::acquire(&auth_dir, key))
                    .await
                    .map_err(|error| RefreshError::Parse(error.to_string()))??;
            if let Some(receipt) = receipt {
                let mut credential = expected.clone();
                receipt.apply(&mut credential);
                commit_refresh(self.file_path.clone(), Some(expected), credential, settings)
                    .await?;
                self.reload_from_file_async()
                    .await
                    .map_err(|error| RefreshError::Parse(error.to_string()))?;
                // The credential now carries the recovered tokens; the claim
                // must not be replayed onto a later grant.
                claim.release_async().await;
                self.clear_auth_failure();
                self.clear_grant_rejection();
                return Ok(true);
            }
            Some(claim)
        } else {
            None
        };
        // A definite failure means the grant was never consumed, so the claim
        // must not survive it. Only an unknown outcome stays durable for the
        // next process to reconcile.
        let mut codex_claim = codex_claim;
        let (tokens, google_nonce) = if self.kind() == ProviderKind::Vertex {
            let (token_url, email, private_key, private_key_id) = {
                let account = self
                    .inner
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let ProviderAccount::Vertex(account) = &*account else {
                    return Err(RefreshError::Parse(
                        "vertex account kind mismatch".to_string(),
                    ));
                };
                let snapshot: mahoquot_providers::VertexAccount =
                    serde_json::from_value(expected.clone())
                        .map_err(|error| RefreshError::Parse(error.to_string()))?;
                if snapshot.effective_token_url() != account.effective_token_url()
                    || snapshot.effective_email() != account.effective_email()
                    || snapshot.effective_private_key() != account.effective_private_key()
                    || snapshot.private_key_id != account.private_key_id
                {
                    return Err(RefreshError::Parse(
                        "Vertex identity changed before refresh".into(),
                    ));
                }
                (
                    account.effective_token_url().to_string(),
                    account.effective_email().to_string(),
                    account.effective_private_key().to_string(),
                    account.private_key_id.clone(),
                )
            };
            mahoquot_providers::execute_vertex_refresh(
                client,
                &token_url,
                &email,
                &private_key,
                private_key_id.as_deref(),
            )
            .await
            .map(|tokens| (tokens, None))?
        } else if let Some((bootstrap_url, client_id)) = mimo {
            mahoquot_providers::execute_mimo_bootstrap(client, &bootstrap_url, &client_id, now_unix)
                .await
                .map(|tokens| (tokens, None))?
        } else if self.kind() == ProviderKind::Generic && self.provider_name() == "cline" {
            mahoquot_providers::execute_cline_refresh(client, &self.refresh_token())
                .await
                .map(|tokens| (tokens, None))?
        } else if self.kind() == ProviderKind::Generic
            && self.provider_name() == mahoquot_providers::google_ai_ultra::PROVIDER
        {
            // The sign-in and the refresh must resolve the same client, so the
            // credential directory the operator registered it in is read here
            // rather than only from the environment.
            let auth_dir = settings
                .as_ref()
                .map(|settings| PathBuf::from(&settings.current().auth_dir))
                .unwrap_or_else(|| {
                    self.file_path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .to_path_buf()
                });
            google_ai_ultra_tokens(client, &expected, &auth_dir).await?
        } else {
            match execute_refresh_spec(client, url, &spec).await {
                Ok(tokens) => (tokens, None),
                Err(error) => {
                    // A complete HTTP response without tokens (any status,
                    // including 5xx) proves the issuer never rotated the
                    // grant, so the claim is released and the next attempt
                    // may dispatch. A transport failure, truncated body, or
                    // unparseable success body may have consumed it, so the
                    // claim stays durable for the next process to reconcile
                    // instead of being replayed onto a dead grant.
                    if matches!(error, RefreshError::Status { .. }) {
                        if let Some(claim) = codex_claim.take() {
                            claim.release_async().await;
                        }
                    }
                    return Err(error);
                }
            }
        };
        let mut credential = expected.clone();
        apply_refresh_to_value(&mut credential, &tokens, now_unix)?;
        if let Some(nonce) = google_nonce {
            // Cached so the next refresh skips a `use_dpop_nonce` round trip.
            // apply_refresh_to_value only knows the shared fields, so the key
            // pair and this nonce are set here.
            credential["dpop_nonce"] = serde_json::Value::String(nonce);
        }
        if self.kind() == ProviderKind::Vertex {
            // api_key aliases access_token: retaining both makes serde reject
            // the refreshed file as a duplicate field on the next load.
            credential.as_object_mut().unwrap().remove("api_key");
        }
        if let Some(claim) = codex_claim {
            let receipt = CodexRefreshReceipt::from_credential(claim.key.clone(), &credential);
            let claim = tokio::task::spawn_blocking(move || {
                claim.complete(receipt)?;
                Ok::<_, RefreshError>(claim)
            })
            .await
            .map_err(|error| RefreshError::Parse(error.to_string()))??;
            // Only a crash between receipt publication and the credential
            // commit leaves the claim behind for recovery. A completed refresh
            // must not keep a receipt that a later grant would match.
            // The receipt is published; from here on a crash or a failed
            // credential commit leaves a recoverable claim behind.
            if commit_refresh(self.file_path.clone(), Some(expected), credential, settings)
                .await
                .is_ok()
            {
                claim.release_async().await;
            } else {
                return Err(RefreshError::Io(std::io::Error::other(
                    CodexRefreshOutcomeUnknown,
                )));
            }
            if let Err(e) = self.reload_from_file_async().await {
                return Err(RefreshError::Parse(e.to_string()));
            }
            self.clear_auth_failure();
            self.clear_grant_rejection();
            return Ok(true);
        }
        commit_refresh(self.file_path.clone(), Some(expected), credential, settings).await?;
        if let Err(e) = self.reload_from_file_async().await {
            return Err(RefreshError::Parse(e.to_string()));
        }
        self.clear_auth_failure();
        self.clear_grant_rejection();
        Ok(true)
    }
}

fn codex_refresh_claim_key(client_id: &str, refresh_token: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut digest = Sha256::new();
    digest.update(client_id.as_bytes());
    digest.update([0]);
    digest.update(refresh_token.as_bytes());
    format!("{:x}", digest.finalize())
}

#[derive(Debug, thiserror::Error)]
#[error("Codex refresh outcome unknown; pending durable grant claim")]
pub(crate) struct CodexRefreshOutcomeUnknown;

/// Releases the durable claim unless the outcome is deliberately left unknown.
struct CodexRefreshClaim {
    directory: PathBuf,
    key: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CodexRefreshReceipt {
    claim_key: String,
    access_token: String,
    refresh_token: String,
    expired: String,
    fields: BTreeMap<String, serde_json::Value>,
}

impl CodexRefreshReceipt {
    fn from_credential(claim_key: String, credential: &serde_json::Value) -> Self {
        Self {
            claim_key,
            access_token: credential["access_token"]
                .as_str()
                .unwrap_or_default()
                .into(),
            refresh_token: credential["refresh_token"]
                .as_str()
                .unwrap_or_default()
                .into(),
            expired: credential["expired"].as_str().unwrap_or_default().into(),
            fields: ["id_token", "last_refresh", "timestamp"]
                .into_iter()
                .filter_map(|key| credential.get(key).map(|value| (key.into(), value.clone())))
                .collect(),
        }
    }

    fn apply(self, credential: &mut serde_json::Value) {
        credential["access_token"] = self.access_token.into();
        credential["refresh_token"] = self.refresh_token.into();
        credential["expired"] = self.expired.into();
        for (key, value) in self.fields {
            credential[&key] = value;
        }
    }
}

/// A durable claim whose outcome was never resolved (the issuer accepted the
/// request but no response arrived) must not block the account forever: the
/// token it guarded expires, and no restart clears a file-backed claim. After
/// this window the claim is atomically taken over so exactly one caller can
/// attempt the grant again; if that grant was consumed, the issuer answers
/// with a grant rejection, which lands in the normal re-authentication path
/// instead of an unrecoverable stall.
const CODEX_CLAIM_ABANDON_AFTER: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

impl CodexRefreshClaim {
    fn acquire(
        auth_dir: &Path,
        key: String,
    ) -> Result<(Self, Option<CodexRefreshReceipt>), RefreshError> {
        let directory = auth_dir.join(".codex-refresh-claims");
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        std::fs::File::open(auth_dir)?.sync_all()?;
        let claim = Self { directory, key };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(claim.directory.join(format!("{}.claim", claim.key))) {
            Ok(file) => {
                file.sync_all()?;
                std::fs::File::open(&claim.directory)?.sync_all()?;
                let pending = options.open(
                    claim
                        .directory
                        .join(format!("{}.receipt.pending", claim.key)),
                )?;
                pending.sync_all()?;
                std::fs::File::open(&claim.directory)?.sync_all()?;
                Ok((claim, None))
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let bytes = match std::fs::read(claim.receipt_path()) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // A claim with no receipt means an earlier attempt was
                        // cut off before its outcome was known. Until the
                        // abandonment window elapses the grant must not be
                        // replayed; afterwards one caller takes it over so the
                        // account can reach a terminal, actionable state.
                        if claim.claim_age()? >= CODEX_CLAIM_ABANDON_AFTER {
                            claim.take_over()?;
                            return Ok((claim, None));
                        }
                        return Err(RefreshError::Io(std::io::Error::other(
                            CodexRefreshOutcomeUnknown,
                        )));
                    }
                    Err(error) => return Err(error.into()),
                };
                let receipt: CodexRefreshReceipt = serde_json::from_slice(&bytes)
                    .map_err(|error| RefreshError::Parse(error.to_string()))?;
                if receipt.claim_key != claim.key {
                    return Err(RefreshError::Parse(
                        "Codex refresh receipt claim mismatch".into(),
                    ));
                }
                Ok((claim, Some(receipt)))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn claim_path(&self) -> PathBuf {
        self.directory.join(format!("{}.claim", self.key))
    }

    fn receipt_path(&self) -> PathBuf {
        self.directory.join(format!("{}.receipt.json", self.key))
    }

    fn claim_age(&self) -> Result<std::time::Duration, RefreshError> {
        let modified = std::fs::metadata(self.claim_path())?.modified()?;
        Ok(modified.elapsed().unwrap_or_default())
    }

    /// Atomically replace the abandoned claim so exactly one caller proceeds.
    ///
    /// The mutex is a directory whose name is derived from the abandoned
    /// claim's own modification time: every caller that observed the same
    /// abandoned file competes for the same name, and `create_dir` is an
    /// atomic winner-takes-all on every supported platform. The directory is
    /// deliberately never removed. Deleting it after the swap would let a
    /// second taker `create_dir` the same name once the winner's replacement
    /// has a fresh timestamp, which is exactly the double-dispatch this
    /// guards. Each abandoned claim has its own timestamp, so stale mutexes
    /// are inert rather than wedging future takeovers.
    fn take_over(&self) -> Result<(), RefreshError> {
        // Cheap pre-check: a claim written by a takeover that already ran is
        // fresh, so a late observer must not even create a guard for it.
        if self.claim_age()? < CODEX_CLAIM_ABANDON_AFTER {
            return Err(RefreshError::Io(std::io::Error::other(
                CodexRefreshOutcomeUnknown,
            )));
        }
        let abandoned = std::fs::metadata(self.claim_path())?.modified()?;
        let stamp = abandoned
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mutex = self
            .directory
            .join(format!("{}.claim.takeover-{stamp}", self.key));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&mutex) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another caller already took this exact abandoned claim over.
                return Err(RefreshError::Io(std::io::Error::other(
                    CodexRefreshOutcomeUnknown,
                )));
            }
            Err(error) => return Err(error.into()),
        }
        // Recheck under the mutex. Losing the race above is not the only way to
        // arrive late: the claimed file may already have been replaced by a
        // refresh that is still dispatching, and replaying the grant it guards
        // would rotate it twice.
        if std::fs::metadata(self.claim_path())?.modified()? != abandoned
            || self.claim_age()? < CODEX_CLAIM_ABANDON_AFTER
        {
            return Err(RefreshError::Io(std::io::Error::other(
                CodexRefreshOutcomeUnknown,
            )));
        }
        // A private replacement name: a shared temp file would let a racing
        // taker delete or rename bytes another caller is about to publish.
        let replacement = self
            .directory
            .join(format!("{}.claim.next-{stamp}", self.key));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&replacement)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&replacement, self.claim_path())?;
        std::fs::File::open(&self.directory)?.sync_all()?;
        // A receipt from the abandoned attempt is stale by construction.
        let _ = std::fs::remove_file(self.receipt_path());
        // The normal acquisition path creates the pending receipt, and `complete`
        // opens it without `create`, so the takeover path must recreate it. A
        // successful issuer response after takeover would otherwise fail before
        // publishing its receipt and the rotated grant would be lost.
        let pending = self.directory.join(format!("{}.receipt.pending", self.key));
        let _ = std::fs::remove_file(&pending);
        options.open(&pending)?.sync_all()?;
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn complete(&self, receipt: CodexRefreshReceipt) -> Result<(), RefreshError> {
        use std::io::Write;

        let bytes =
            serde_json::to_vec(&receipt).map_err(|error| RefreshError::Parse(error.to_string()))?;
        let pending = self.directory.join(format!("{}.receipt.pending", self.key));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&pending)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(pending, self.receipt_path())?;
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    /// Drop the claim once its outcome is durably in the credential file.
    /// Release the durable claim without blocking a Tokio worker thread:
    /// release_ref unlinks three files and fsyncs the directory.
    async fn release_async(self) {
        let _ = tokio::task::spawn_blocking(move || self.release_ref()).await;
    }

    fn release_ref(&self) {
        for path in [
            self.directory.join(format!("{}.claim", self.key)),
            self.receipt_path(),
            self.directory.join(format!("{}.receipt.pending", self.key)),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
        let _ = std::fs::File::open(&self.directory).and_then(|dir| dir.sync_all());
    }
}

#[cfg(test)]
mod codex_refresh_claim_tests {
    use super::*;
    use axum::{routing::post, Router};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct Fixture {
        root: PathBuf,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("codex-refresh-claim-{}", uuid::Uuid::new_v4()));
            let path = root.join("codex.json");
            write_credential_atomically(
                &path,
                &serde_json::to_vec(&serde_json::json!({
                    "type": "codex",
                    "email": "claims@example.com",
                    "account_id": "acct-claims",
                    "id_token": "claims-id-token",
                    "last_refresh": "2000-01-01T00:00:00Z",
                    "access_token": "old-access",
                    "refresh_token": "old-refresh",
                    "expired": "2000-01-01T00:00:00Z"
                }))
                .unwrap(),
            )
            .unwrap();
            Self { root, path }
        }

        fn member(&self) -> Arc<AccountMember> {
            let mut member =
                AccountMember::for_test(ProviderAccount::Codex(CodexAccount::default()));
            member.file_path = self.path.clone();
            member.reload_from_file().unwrap();
            Arc::new(member)
        }

        fn key(&self) -> String {
            let spec = self.member().inner.read().unwrap().refresh_request();
            let client_id = spec
                .form_fields
                .iter()
                .find(|(name, _)| name == "client_id")
                .unwrap();
            codex_refresh_claim_key(&client_id.1, "old-refresh")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }

    struct Issuer {
        url: String,
        requests: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Issuer {
        async fn start() -> Self {
            let requests = Arc::new(AtomicUsize::new(0));
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let app = Router::new().route(
                "/token",
                post({
                    let requests = requests.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    move || {
                        let requests = requests.clone();
                        let entered = entered.clone();
                        let release = release.clone();
                        async move {
                            requests.fetch_add(1, Ordering::SeqCst);
                            let released = release.notified();
                            tokio::pin!(released);
                            released.as_mut().enable();
                            entered.notify_one();
                            released.await;
                            axum::Json(serde_json::json!({
                                "access_token": "new-access",
                                "refresh_token": "new-refresh",
                                "expires_in": 7200
                            }))
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                url,
                requests,
                entered,
                release,
                server,
            }
        }
    }

    impl Drop for Issuer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn assert_outcome_unknown(error: RefreshError) {
        let RefreshError::Io(error) = error else {
            panic!("expected outcome-unknown error");
        };
        assert!(error.get_ref().unwrap().is::<CodexRefreshOutcomeUnknown>());
    }

    #[tokio::test]
    async fn codex_concurrent_grant_claim_prevents_second_dispatch() {
        let fixture = Fixture::new();
        let first = fixture.member();
        let second = fixture.member();
        let issuer = Issuer::start().await;
        let client = reqwest::Client::new();
        let entered = issuer.entered.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();
        let request = tokio::spawn({
            let url = issuer.url.clone();
            let client = client.clone();
            async move { first.refresh(&client, &url, None).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            second.refresh(&client, &issuer.url, None),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_outcome_unknown(error);
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 1);
        issuer.release.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap()
            .unwrap());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.member().access_token(), "new-access");
    }

    #[tokio::test]
    async fn codex_crash_after_claim_returns_outcome_unknown_without_dispatch() {
        let fixture = Fixture::new();
        let issuer = Issuer::start().await;
        let (claim, receipt) = CodexRefreshClaim::acquire(&fixture.root, fixture.key()).unwrap();
        assert!(receipt.is_none());
        drop(claim);
        let restarted = fixture.member();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            restarted.refresh(&reqwest::Client::new(), &issuer.url, None),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_outcome_unknown(error);
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
        assert_eq!(restarted.access_token(), "old-access");
    }

    #[tokio::test]
    async fn codex_completed_receipt_reconciles_without_dispatch() {
        let fixture = Fixture::new();
        let issuer = Issuer::start().await;
        let (claim, _) = CodexRefreshClaim::acquire(&fixture.root, fixture.key()).unwrap();
        let mut credential: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.path).unwrap()).unwrap();
        credential["access_token"] = "receipt-access".into();
        credential["refresh_token"] = "receipt-refresh".into();
        credential["expired"] = "2099-01-01T00:00:00Z".into();
        let receipt = CodexRefreshReceipt::from_credential(claim.key.clone(), &credential);
        claim.complete(receipt).unwrap();
        let restarted = fixture.member();
        assert!(tokio::time::timeout(
            Duration::from_secs(5),
            restarted.refresh(&reqwest::Client::new(), &issuer.url, None)
        )
        .await
        .unwrap()
        .unwrap());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
        assert_eq!(restarted.access_token(), "receipt-access");
        assert_eq!(restarted.refresh_token(), "receipt-refresh");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.path).unwrap()).unwrap();
        assert_eq!(saved["expired"], "2099-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn codex_claim_write_failure_prevents_dispatch() {
        let fixture = Fixture::new();
        let issuer = Issuer::start().await;
        std::fs::write(
            fixture.root.join(".codex-refresh-claims"),
            b"not a directory",
        )
        .unwrap();
        assert!(tokio::time::timeout(
            Duration::from_secs(5),
            fixture
                .member()
                .refresh(&reqwest::Client::new(), &issuer.url, None)
        )
        .await
        .unwrap()
        .is_err());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn codex_receipt_preflight_failure_prevents_dispatch() {
        let fixture = Fixture::new();
        let issuer = Issuer::start().await;
        let directory = fixture.root.join(".codex-refresh-claims");
        std::fs::create_dir(&directory).unwrap();
        std::fs::create_dir(directory.join(format!("{}.receipt.pending", fixture.key()))).unwrap();
        assert!(tokio::time::timeout(
            Duration::from_secs(5),
            fixture
                .member()
                .refresh(&reqwest::Client::new(), &issuer.url, None)
        )
        .await
        .unwrap()
        .is_err());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
    }

    /// The issuer consumes the rotating grant and then drops the connection:
    /// the caller cannot know whether a new token was minted, so the durable
    /// claim must survive instead of being replayed onto a dead grant.
    #[tokio::test]
    async fn codex_transport_failure_after_dispatch_retains_claim() {
        let fixture = Fixture::new();
        // Accept the request, then drop the socket without a response: the
        // caller cannot tell whether the grant was consumed.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            fixture
                .member()
                .refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap();
        assert!(outcome.is_err(), "an ambiguous outcome must not succeed");
        let claim = fixture
            .root
            .join(".codex-refresh-claims")
            .join(format!("{}.claim", fixture.key()));
        assert!(
            claim.exists(),
            "a possibly-consumed grant must keep its durable claim"
        );
        // A concurrent caller must observe the ambiguity, not dispatch again.
        let replay = fixture.member();
        let replayed = tokio::time::timeout(
            Duration::from_secs(5),
            replay.refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap();
        assert!(replayed.is_err(), "the retained claim blocks a replay");
        server.abort();
    }

    /// A positive grant rejection proves the grant was never consumed, so the
    /// claim is released and the next attempt may dispatch normally.
    /// A complete HTTP error response proves the grant was not rotated even
    /// when the status is a transient 5xx, so the claim is released and the
    /// next request may dispatch again (a retained claim would lock the
    /// account out until restart).
    #[tokio::test]
    async fn codex_http_error_response_releases_claim() {
        let fixture = Fixture::new();
        let app = Router::new().route(
            "/token",
            post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            fixture
                .member()
                .refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap();
        assert!(outcome.is_err());
        let claim = fixture
            .root
            .join(".codex-refresh-claims")
            .join(format!("{}.claim", fixture.key()));
        assert!(!claim.exists(), "a 5xx leaves no claim behind");
        server.abort();
    }

    /// A receipt-less claim (the issuer accepted the request, no response
    /// arrived) must not wedge the account permanently: after the abandonment
    /// window one caller takes the grant over, and if the issuer had in fact
    /// consumed it the attempt ends in the normal grant-rejection state.
    #[tokio::test]
    async fn codex_abandoned_claim_reaches_an_actionable_state() {
        let fixture = Fixture::new();
        let directory = fixture.root.join(".codex-refresh-claims");
        std::fs::create_dir(&directory).unwrap();
        let claim = directory.join(format!("{}.claim", fixture.key()));
        std::fs::write(&claim, b"").unwrap();
        let old = std::time::SystemTime::now() - CODEX_CLAIM_ABANDON_AFTER;
        std::fs::File::options()
            .write(true)
            .open(&claim)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // The grant was consumed by the attempt that never answered.
        let app = Router::new().route(
            "/token",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({"error": "invalid_grant"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let member = fixture.member();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            member.refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap();
        assert!(
            outcome.is_err(),
            "an abandoned claim must eventually be retried, not stall"
        );
        assert!(
            !claim.exists(),
            "the rejected takeover leaves no claim behind"
        );
        server.abort();
    }

    /// A takeover must be able to finish a refresh. The abandoned attempt never
    /// created the pending receipt, and `complete` opens it without `create`,
    /// so before this was fixed a successful exchange after takeover failed
    /// after the issuer had already rotated the grant, losing the new token.
    #[tokio::test]
    async fn codex_takeover_persists_the_rotated_grant() {
        let fixture = Fixture::new();
        abandon_claim(&fixture);
        let app = Router::new().route(
            "/token",
            post(|| async {
                axum::Json(serde_json::json!({
                    "access_token": "takeover-access",
                    "refresh_token": "takeover-refresh",
                    "expires_in": 7200,
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let member = fixture.member();
        let refreshed = tokio::time::timeout(
            Duration::from_secs(5),
            member.refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap()
        .expect("a takeover after the abandonment window must complete the refresh");
        assert!(refreshed, "the takeover actually dispatched the grant");
        assert_eq!(member.access_token(), "takeover-access");
        assert_eq!(member.refresh_token(), "takeover-refresh");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.path).unwrap()).unwrap();
        assert_eq!(saved["access_token"], "takeover-access");
        assert_eq!(saved["refresh_token"], "takeover-refresh");
        let directory = fixture.root.join(".codex-refresh-claims");
        assert!(
            !directory.join(format!("{}.claim", fixture.key())).exists(),
            "a completed refresh releases its claim"
        );
        assert!(
            !directory
                .join(format!("{}.receipt.json", fixture.key()))
                .exists(),
            "a completed refresh publishes no replayable receipt"
        );
        server.abort();
    }

    /// Two callers that both observed the same abandoned claim must not both
    /// take it over. Before this was fixed the second call replaced the first
    /// caller's freshly written claim and both dispatched the rotating grant,
    /// because `take_over` deleted and re-created a shared temp file with no
    /// guard between the age check and the swap.
    ///
    /// The assertion is sequential on purpose: re-reading the claim under the
    /// takeover mutex is what makes simultaneous observers safe, and a wedged
    /// thread schedule would make a genuinely parallel assertion pass or fail
    /// by luck. Calling the guard twice reproduces the same two observations
    /// deterministically.
    #[test]
    fn codex_takeover_has_exactly_one_winner() {
        let fixture = Fixture::new();
        abandon_claim(&fixture);
        let claim = CodexRefreshClaim {
            directory: fixture.root.join(".codex-refresh-claims"),
            key: fixture.key(),
        };
        claim.take_over().expect("the first taker wins");
        let error = claim
            .take_over()
            .expect_err("a second taker must be refused, not allowed to replace the winner");
        assert_outcome_unknown(error);
        assert!(
            claim.claim_age().unwrap() < CODEX_CLAIM_ABANDON_AFTER,
            "the winner's replacement claim stays fresh, so later callers wait"
        );
        // The guard must outlive the swap. If it were deleted after winning, a
        // second taker could create it again and dispatch the same grant.
        let takeovers = std::fs::read_dir(fixture.root.join(".codex-refresh-claims"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".claim.takeover-")
            })
            .count();
        assert_eq!(takeovers, 1, "the winning takeover guard is retained");
    }

    /// A successful issuer response after a takeover must reach the credential
    /// file. Without a recreated pending receipt the exchange fails after the
    /// issuer has already rotated the grant, which loses the new token.
    #[test]
    fn codex_takeover_recreates_the_pending_receipt() {
        let fixture = Fixture::new();
        abandon_claim(&fixture);
        let claim = CodexRefreshClaim {
            directory: fixture.root.join(".codex-refresh-claims"),
            key: fixture.key(),
        };
        assert!(
            !claim
                .directory
                .join(format!("{}.receipt.pending", claim.key))
                .exists(),
            "the crashed attempt left no pending receipt"
        );
        claim.take_over().unwrap();
        let mut credential: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&fixture.path).unwrap()).unwrap();
        credential["access_token"] = "takeover-access".into();
        credential["refresh_token"] = "takeover-refresh".into();
        let receipt = CodexRefreshReceipt::from_credential(claim.key.clone(), &credential);
        claim
            .complete(receipt)
            .expect("a post-takeover refresh must be able to publish its receipt");
        assert!(claim.receipt_path().exists());
    }

    /// Write an empty claim and age it past the abandonment window, which is
    /// the on-disk shape a crashed process leaves behind.
    fn abandon_claim(fixture: &Fixture) {
        let directory = fixture.root.join(".codex-refresh-claims");
        std::fs::create_dir(&directory).unwrap();
        let claim = directory.join(format!("{}.claim", fixture.key()));
        std::fs::write(&claim, b"").unwrap();
        let old = std::time::SystemTime::now() - CODEX_CLAIM_ABANDON_AFTER;
        std::fs::File::options()
            .write(true)
            .open(&claim)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    #[tokio::test]
    async fn codex_grant_rejection_releases_claim() {
        let fixture = Fixture::new();
        let app = Router::new().route(
            "/token",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({"error": "invalid_grant"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            fixture
                .member()
                .refresh(&reqwest::Client::new(), &url, None),
        )
        .await
        .unwrap();
        assert!(outcome.is_err());
        let claim = fixture
            .root
            .join(".codex-refresh-claims")
            .join(format!("{}.claim", fixture.key()));
        assert!(!claim.exists(), "a rejected grant leaves no claim behind");
        server.abort();
    }
}

/// Merge a provider update into the current credential under the same coordinator
/// used by management writers. No network await occurs while the guard is held.
/// None is reserved for onboarding a file observed to be absent.
pub(crate) async fn commit_refresh(
    path: std::path::PathBuf,
    expected: Option<serde_json::Value>,
    candidate: serde_json::Value,
    settings: Option<Arc<crate::management::store::SettingsStore>>,
) -> Result<serde_json::Value, RefreshError> {
    tokio::task::spawn_blocking(move || {
        let _mutation = settings
            .as_ref()
            .map(|settings| settings.composition_lock());
        let current = match std::fs::read(&path) {
            Ok(bytes) => Some(
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .map_err(|error| RefreshError::Parse(error.to_string()))?,
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(RefreshError::Io(error)),
        };
        let conflict =
            || RefreshError::Parse("credential changed or deleted during refresh".into());
        let merged = match (expected, current) {
            (None, None) => candidate,
            (Some(expected), Some(mut current)) => {
                // Identity, grant and routing changes invalidate the network result;
                // cosmetic edits deliberately do not. Compare optional values too.
                for key in [
                    "type",
                    "provider",
                    "identity_slug",
                    "email",
                    "account_id",
                    "refresh_token",
                    "dca_token",
                    "access_token",
                    "api_key",
                    "client_id",
                    "token_url",
                    "base_url",
                    "upstream_override",
                    "auth_kind",
                    "adapter",
                    "private_key",
                    "private_key_id",
                    "client_email",
                    "service_account",
                    "token_uri",
                    "auth_mode",
                    "client_secret",
                    "region",
                ] {
                    if current.get(key) != expected.get(key) {
                        return Err(conflict());
                    }
                }
                let object = current.as_object_mut().ok_or_else(conflict)?;
                for key in [
                    "access_token",
                    "api_key",
                    "refresh_token",
                    "id_token",
                    "expired",
                    "last_refresh",
                    "timestamp",
                    "client_id",
                    "models",
                    "dca_token",
                    "token_type",
                    "expires_in",
                    "dca_expires_at",
                    "dca_expired",
                    "auth_kind",
                    "base_url",
                    "email",
                    "name",
                    "subs_tier_name",
                    "subs_tier_id",
                    "is_subs_active",
                    "has_payment_method",
                    "require_payment",
                    "can_subscribe",
                    // Google AI Ultra caches the DPoP nonce Google returns; without
                    // carrying it through every refresh costs an extra round trip.
                    "dpop_nonce",
                ] {
                    if candidate.get(key) != expected.get(key) {
                        match candidate.get(key) {
                            Some(value) => {
                                object.insert(key.into(), value.clone());
                            }
                            None => {
                                object.remove(key);
                            }
                        }
                    }
                }
                current
            }
            _ => return Err(conflict()),
        };
        let rendered = serde_json::to_vec_pretty(&merged)
            .map_err(|error| RefreshError::Parse(error.to_string()))?;
        if let Some(store) = settings
            .as_ref()
            .and_then(|settings| settings.storage_manager())
        {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| RefreshError::Parse("invalid credential filename".into()))?;
            save_account_to_store(&store, name, &rendered)
                .map_err(|error| RefreshError::Parse(error.to_string()))?;
            if path == store.auth_dir().join(name) {
                return Ok(merged);
            }
        }
        write_credential_atomically(&path, &rendered).map_err(RefreshError::Io)?;
        Ok(merged)
    })
    .await
    .map_err(|error| RefreshError::Parse(error.to_string()))?
}

/// Provider credentials all carry an ISO-8601 `expired`; the older Codex and
/// Antigravity loaders parse it themselves, so this mirrors their comparison for
/// the providers that store nothing but the timestamp.
fn expired_at_is_past(expired: &str, now_unix: i64) -> bool {
    match mahoquot_providers::parse_expired_unix(expired) {
        Some(exp) => now_unix >= exp,
        None => true,
    }
}

/// Cline's free-model endpoints reject bare API traffic with
/// `403 ... only available via Cline product surfaces`, so a cline credential
/// must carry the Cline client surface headers. The account pipeline writes
/// files without them, which strands every newly enrolled account outside the
/// free routes. Normalize surface headers at load time without inventing model
/// availability; the official catalog discovery owns the free model list.
fn normalize_cline_generic(account: &mut GenericAccount) {
    if account.provider != "cline" {
        return;
    }
    if account.static_headers.is_empty() {
        account.static_headers.extend(
            [
                ("HTTP-Referer", "https://cline.bot"),
                ("User-Agent", "Cline/3.0.62"),
                ("X-CLIENT-TYPE", "cline-cli"),
                ("X-CLIENT-VERSION", "3.0.62"),
                ("X-CORE-VERSION", "3.0.62"),
                ("X-IS-MULTIROOT", "false"),
                ("X-PLATFORM", "cli"),
                ("X-PLATFORM-VERSION", "3.0.62"),
                ("X-Title", "Cline"),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string())),
        );
        account
            .static_headers
            .insert("X-Task-ID".to_string(), uuid::Uuid::new_v4().to_string());
    }
}

fn provider_account_from_value(
    kind: ProviderKind,
    mut value: serde_json::Value,
) -> Result<ProviderAccount, serde_json::Error> {
    mahoquot_providers::kimi::normalize_credential(&mut value)
        .map_err(|error| <serde_json::Error as serde::de::Error>::custom(error.to_string()))?;
    mahoquot_providers::xai::normalize_record(&mut value);
    Ok(match kind {
        ProviderKind::Codex => ProviderAccount::Codex(serde_json::from_value(value)?),
        ProviderKind::Antigravity => ProviderAccount::Antigravity(serde_json::from_value(value)?),
        // Reload uses the transport kind (Generic), initial load the credential kind.
        ProviderKind::Claude | ProviderKind::Generic if is_direct_claude_api_key(&value) => {
            value["provider"] = "claude".into();
            value["adapter"] = "anthropic".into();
            value["base_url"] = mahoquot_providers::CLAUDE_UPSTREAM_BASE.into();
            value["auth_mode"] = "api_key".into();
            // Static headers belong to custom relays, never direct Console keys.
            if let Some(object) = value.as_object_mut() {
                object.remove("static_headers");
            }
            ProviderAccount::Generic(serde_json::from_value(value)?)
        }
        ProviderKind::Claude => ProviderAccount::Claude(serde_json::from_value(value)?),
        ProviderKind::Cursor => ProviderAccount::Cursor(serde_json::from_value(value)?),
        ProviderKind::Kiro => ProviderAccount::Kiro(serde_json::from_value(value)?),
        ProviderKind::Vertex => ProviderAccount::Vertex(serde_json::from_value(value)?),
        ProviderKind::OpenCode => ProviderAccount::OpenCode(serde_json::from_value(value)?),
        ProviderKind::Devin => ProviderAccount::Devin(serde_json::from_value(value)?),
        ProviderKind::Generic => {
            let value = if value.get("type").and_then(serde_json::Value::as_str) == Some("meta") {
                let native: mahoquot_providers::meta::MetaAccount = serde_json::from_value(value)?;
                mahoquot_providers::meta::routing_record(&native).map_err(|error| {
                    serde_json::Error::io(std::io::Error::other(error.to_string()))
                })?
            } else {
                value
            };
            let mut account: GenericAccount = serde_json::from_value(value)?;
            normalize_cline_generic(&mut account);
            ProviderAccount::Generic(account)
        }
    })
}

fn set_identity_slug(account: &mut ProviderAccount, slug: String) {
    match account {
        ProviderAccount::Codex(a) => a.identity_slug = slug,
        ProviderAccount::Antigravity(a) => a.identity_slug = slug,
        ProviderAccount::Claude(a) => a.identity_slug = slug,
        ProviderAccount::Cursor(a) => a.identity_slug = slug,
        ProviderAccount::Kiro(a) => a.identity_slug = slug,
        ProviderAccount::Vertex(a) => a.identity_slug = slug,
        ProviderAccount::OpenCode(a) => a.identity_slug = slug,
        ProviderAccount::Devin(a) => a.identity_slug = slug,
        ProviderAccount::Generic(a) => a.identity_slug = slug,
    }
}

fn identity_slug_of(account: &ProviderAccount) -> &str {
    match account {
        ProviderAccount::Codex(a) => &a.identity_slug,
        ProviderAccount::Antigravity(a) => &a.identity_slug,
        ProviderAccount::Claude(a) => &a.identity_slug,
        ProviderAccount::Cursor(a) => &a.identity_slug,
        ProviderAccount::Kiro(a) => &a.identity_slug,
        ProviderAccount::Vertex(a) => &a.identity_slug,
        ProviderAccount::OpenCode(a) => &a.identity_slug,
        ProviderAccount::Devin(a) => &a.identity_slug,
        ProviderAccount::Generic(a) => &a.identity_slug,
    }
}

#[cfg(test)]
mod codex_grant_claim_tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct Issuer {
        url: String,
        requests: Arc<AtomicU64>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Issuer {
        async fn start() -> Self {
            let requests = Arc::new(AtomicU64::new(0));
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let handler = {
                let requests = requests.clone();
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let requests = requests.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        axum::Json(serde_json::json!({
                            "access_token": "rotated-access",
                            "refresh_token": "rotated-refresh",
                            "expires_in": 3600
                        }))
                    }
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/token", listener.local_addr().unwrap());
            let app = axum::Router::new().route("/token", axum::routing::post(handler));
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                url,
                requests,
                entered,
                release,
                task,
            }
        }
    }

    impl Drop for Issuer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct Credential {
        dir: PathBuf,
    }

    impl Credential {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mahoquot-codex-claim-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("codex.json"),
                serde_json::to_vec(&serde_json::json!({
                    "type": "codex", "email": "claim@example.com", "account_id": "claim-test",
                    "access_token": "old-access", "refresh_token": "old-refresh",
                    "expired": "2000-01-01T00:00:00Z", "id_token": "", "last_refresh": ""
                }))
                .unwrap(),
            )
            .unwrap();
            Self { dir }
        }

        fn member(&self) -> Arc<AccountMember> {
            load_account_members(&self.dir).unwrap().remove(0)
        }

        fn claim(&self) -> CodexRefreshClaim {
            let spec = mahoquot_providers::build_refresh_request("old-refresh");
            let client_id = &spec
                .form_fields
                .iter()
                .find(|(key, _)| key == "client_id")
                .unwrap()
                .1;
            let key = codex_refresh_claim_key(client_id, "old-refresh");
            let (claim, receipt) = CodexRefreshClaim::acquire(&self.dir, key).unwrap();
            assert!(receipt.is_none());
            claim
        }
    }

    impl Drop for Credential {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    fn assert_outcome_unknown(error: RefreshError) {
        let RefreshError::Io(error) = error else {
            panic!("expected outcome-unknown error")
        };
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.get_ref().unwrap().is::<CodexRefreshOutcomeUnknown>());
    }

    #[tokio::test]
    async fn codex_concurrent_grant_claim_prevents_second_dispatch() {
        let credential = Credential::new();
        let first = credential.member();
        let second = credential.member();
        let issuer = Issuer::start().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let entered = issuer.entered.notified();
        let first_refresh = {
            let client = client.clone();
            let url = issuer.url.clone();
            tokio::spawn(async move { first.refresh(&client, &url, None).await })
        };
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap();
        let result = second.refresh(&client, &issuer.url, None).await;
        assert_outcome_unknown(result.unwrap_err());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 1);
        issuer.release.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(5), first_refresh)
            .await
            .unwrap()
            .unwrap()
            .unwrap());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn codex_pending_claim_survives_restart_without_dispatch() {
        let credential = Credential::new();
        drop(credential.claim());
        let restarted = credential.member();
        let issuer = Issuer::start().await;
        let result = restarted
            .refresh(
                &reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
                &issuer.url,
                None,
            )
            .await;
        assert_outcome_unknown(result.unwrap_err());
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn codex_completed_receipt_reconciles_without_dispatch() {
        let credential = Credential::new();
        let claim = credential.claim();
        let mut receipt: serde_json::Value =
            serde_json::from_slice(&std::fs::read(credential.dir.join("codex.json")).unwrap())
                .unwrap();
        receipt["access_token"] = "receipt-access".into();
        receipt["refresh_token"] = "receipt-refresh".into();
        receipt["expired"] = "2099-01-01T00:00:00Z".into();
        let receipt = CodexRefreshReceipt::from_credential(claim.key.clone(), &receipt);
        claim.complete(receipt).unwrap();
        let restarted = credential.member();
        let issuer = Issuer::start().await;
        assert!(restarted
            .refresh(
                &reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
                &issuer.url,
                None
            )
            .await
            .unwrap());
        assert_eq!(restarted.access_token(), "receipt-access");
        assert_eq!(restarted.refresh_token(), "receipt-refresh");
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(credential.dir.join("codex.json")).unwrap())
                .unwrap();
        assert_eq!(persisted["expired"], "2099-01-01T00:00:00Z");
        assert_eq!(issuer.requests.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn console_key_migration_is_lossless_and_idempotent() {
        let dir = std::env::temp_dir().join(format!("console-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("generic-anthropic-apikey-1.json");
        let backup = path.with_extension("json.bak");
        let mut doc = serde_json::json!({
            "type":"generic", "provider":"claude-api", "adapter":"anthropic",
            "base_url":"https://api.anthropic.com", "api_key":"fixture", "label":"key1",
            "models":["claude-opus-5-6-api"], "disabled":true, "priority":7, "order":2,
            "billing":{"admin_key":"fixture-admin", "baseline_usd":268.8,
                       "baseline_at":"2026-12-12T22:41:07Z"}
        });
        let original = doc.to_string();
        std::fs::write(&path, &original).unwrap();
        let mut proxy = doc.clone();
        proxy["base_url"] = "https://api.anthropic.com.example.org".into();
        let other = dir.join("generic-proxy.json");
        std::fs::write(&other, proxy.to_string()).unwrap();
        doc["type"] = "claude".into();
        doc["provider"] = "claude".into();
        for _ in 0..2 {
            let members = load_account_members(&dir).unwrap();
            assert_eq!(members.len(), 2);
            let key = members.iter().find(|m| m.file_path == path).unwrap();
            assert_eq!(key.id, "key1");
            assert!(key.is_manually_disabled());
            assert!(key.is_claude_api_key());
            assert_eq!(key.org_billing.as_ref().unwrap().baseline_usd, 268.8);
            assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved, doc);
            assert_eq!(std::fs::read_to_string(&other).unwrap(), proxy.to_string());
            assert!(!other.with_extension("json.bak").exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_override_survives_credential_load_and_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "mahoquot-retry-override-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).expect("temp auth dir");
        let path = dir.join("codex-retry.json");
        std::fs::write(
            &path,
            r#"{"type":"codex","access_token":"t","account_id":"a","email":"u@example.com","expired":"2099-01-01T00:00:00Z","id_token":"i","last_refresh":"","refresh_token":"r","unknown-retained-test-field":true,"request_retry":2,"request-retry":4}"#,
        )
        .expect("write credential");

        let members = load_account_members(&dir).expect("load accounts");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].request_retry_override(), Some(2));
        let snapshot = members[0].clone_for_snapshot(None);
        assert_eq!(snapshot.request_retry_override(), Some(2));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn retry_override_alias_and_invalid_values_follow_canonical_precedence() {
        for (raw, expected) in [
            (r#"{"request-retry":3}"#, Some(3)),
            (r#"{"request_retry":0,"request-retry":3}"#, Some(0)),
            (r#"{"request_retry":-1,"request-retry":3}"#, None),
            (r#"{"request_retry":"bad","request-retry":3}"#, Some(3)),
            (r#"{"request_retry":" 0 "}"#, Some(0)),
            (r#"{"request_retry":2.9}"#, Some(2)),
            (r#"{"request_retry":-0.5}"#, Some(0)),
            (r#"{"request_retry":2.9,"request-retry":3}"#, Some(2)),
            (r#"{"request_retry":" -1 ","request-retry":3}"#, None),
            (r#"{"request_retry":true,"request-retry":" 3 "}"#, Some(3)),
            (r#"{"request_retry":-1}"#, None),
            (r#"{"request_retry":"bad"}"#, None),
            (r#"{}"#, None),
        ] {
            let value: serde_json::Value = serde_json::from_str(raw).expect("metadata JSON");
            assert_eq!(request_retry_override(&value), expected, "{raw}");
        }
    }

    #[test]
    fn pool_order_respects_the_account_order_manifest() {
        let dir = std::env::temp_dir().join(format!("mahoquot-pool-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp auth dir");
        for name in ["codex-a.json", "codex-b.json"] {
            std::fs::write(
                dir.join(name),
                r#"{"type":"codex","access_token":"t","account_id":"a","email":"u@example.com","expired":"2099-01-01T00:00:00Z","id_token":"i","last_refresh":""}"#,
            )
            .expect("write credential");
        }
        std::fs::write(
            dir.join(".mahoquot-account-order.json"),
            r#"["codex-b.json","codex-a.json"]"#,
        )
        .expect("write display order");

        let files = list_all_auth_files(&dir).expect("list auth files");
        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .map(str::to_string)
            .collect();

        // Under SST, the account order manifest MUST determine pool order!
        assert_eq!(names, vec!["codex-b.json", "codex-a.json"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn pool_order_defaults_to_alphabetical_when_no_manifest() {
        let dir =
            std::env::temp_dir().join(format!("mahoquot-pool-order-def-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp auth dir");
        for name in ["codex-b.json", "codex-a.json"] {
            std::fs::write(
                dir.join(name),
                r#"{"type":"codex","access_token":"t","account_id":"a","email":"u@example.com","expired":"2099-01-01T00:00:00Z","id_token":"i","last_refresh":""}"#,
            )
            .expect("write credential");
        }

        let files = list_all_auth_files(&dir).expect("list auth files");
        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .map(str::to_string)
            .collect();

        // Without manifest, fallback is alphabetical order
        assert_eq!(names, vec!["codex-a.json", "codex-b.json"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn antigravity_provider_name_slug_is_replaced_by_filename_identity() {
        let dir = std::env::temp_dir().join(format!(
            "mahoquot-antigravity-identity-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp auth dir");
        let path = dir.join("antigravity-user@example.com.json");
        std::fs::write(
            &path,
            r#"{
                "type":"antigravity",
                "identity_slug":"antigravity",
                "access_token":"token",
                "refresh_token":"refresh",
                "email":"user@example.com",
                "expired":"2099-01-01T00:00:00Z",
                "project_id":"project"
            }"#,
        )
        .expect("write credential");

        let members = load_account_members(&dir).expect("load accounts");

        assert_eq!(members.len(), 1);
        assert_eq!(members[0].id, "user@example.com");
        std::fs::remove_dir_all(dir).ok();
    }
}

/// The filename prefix is the reliable provider signal, not the `type` field:
/// real Codex credentials carry their PLAN there (`plus`, `pro`), so dispatching
/// on `type` alone would reject live accounts. `type` is consulted only as a
/// fallback for files whose name carries no known prefix.
/// Whether a JSON file in the auth directory is meant to be a credential.
///
/// The gateway stores its own state (usage samples, scheduler state,
/// telemetry, signature ledgers) in the same directory, so a `*.json` name is
/// not enough. A file qualifies when its name carries a provider prefix or
/// when the parsed document declares a provider `type`.
fn is_credential_like(file_path: &Path, value: Option<&serde_json::Value>) -> bool {
    let declared_type = value
        .and_then(|value| value.get("type"))
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    classify_credential(file_path, declared_type).is_some()
}

fn classify_credential(file_path: &Path, declared_type: &str) -> Option<ProviderKind> {
    if matches!(declared_type, "claude" | "anthropic") {
        return Some(ProviderKind::Claude);
    }
    let name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if name.starts_with("kimi-") || name.starts_with("kimi-ai-") || name.starts_with("meta-") {
        return Some(ProviderKind::Generic);
    }

    for kind in [
        ProviderKind::Codex,
        ProviderKind::Antigravity,
        ProviderKind::Claude,
        ProviderKind::Cursor,
        ProviderKind::Kiro,
        ProviderKind::Vertex,
        ProviderKind::Devin,
        ProviderKind::Generic,
    ] {
        if name.starts_with(&format!("{}-", kind.as_str()))
            || (kind == ProviderKind::Vertex && name.starts_with("vertex-"))
        {
            return Some(kind);
        }
    }

    ProviderKind::from_type_str(declared_type)
}

pub(crate) fn request_retry_override(value: &serde_json::Value) -> Option<i64> {
    let parsed = value
        .get("request_retry")
        .and_then(parse_retry_integer)
        .or_else(|| value.get("request-retry").and_then(parse_retry_integer));
    parsed.filter(|retry| *retry >= 0)
}

fn parse_retry_integer(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        serde_json::Value::String(value) => value.trim().parse().ok(),
        _ => None,
    }
}

pub const ACCOUNT_ORDER_FILE: &str = ".mahoquot-account-order.json";

pub fn ordered_manifest_names(auth_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(auth_dir.join(ACCOUNT_ORDER_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

fn list_all_auth_files(auth_dir: &Path) -> Result<Vec<PathBuf>, LoadError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(auth_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            // The registered OAuth client lives in this directory but is not an
            // account, so the pool must never try to load it as one.
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.ends_with(".json")
                    && n != ACCOUNT_ORDER_FILE
                    && n != mahoquot_providers::google_ai_ultra::CLIENT_FILE
            })
        })
        .collect();

    // Accounts list ordering is the Single Source of Truth (SST) for routing.
    // Explicit order manifest determines pool position; unlisted credentials
    // append to the end sorted alphabetically.
    let order = ordered_manifest_names(auth_dir);
    let mut ranks = std::collections::HashMap::with_capacity(order.len());
    for (index, name) in order.iter().enumerate() {
        ranks.entry(name.as_str()).or_insert(index);
    }
    files.sort_by(|a, b| {
        let a_name = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let b_name = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let a_index = ranks.get(a_name);
        let b_index = ranks.get(b_name);
        match (a_index, b_index) {
            (Some(ai), Some(bi)) => ai.cmp(bi),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });
    Ok(files)
}

pub(crate) fn is_direct_claude_api_key(value: &serde_json::Value) -> bool {
    matches!(
        value.get("type").and_then(serde_json::Value::as_str),
        Some("claude" | "anthropic")
    ) && value
        .get("api_key")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|key| !key.trim().is_empty())
        && value["upstream_override"].is_null()
        // A file that also holds an OAuth grant is a subscription account.
        && value
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|token| token.trim().is_empty())
}

fn migrate_claude_api_key(
    path: &Path,
    content: &str,
    value: &mut serde_json::Value,
) -> anyhow::Result<()> {
    if value.get("type").and_then(serde_json::Value::as_str) != Some("generic")
        || value.get("provider").and_then(serde_json::Value::as_str) != Some("claude-api")
        || value.get("adapter").and_then(serde_json::Value::as_str) != Some("anthropic")
        || !value
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .and_then(|base| reqwest::Url::parse(base).ok())
            .is_some_and(|url| {
                url.scheme() == "https"
                    && url.host_str() == Some("api.anthropic.com")
                    && url.port_or_known_default() == Some(443)
                    && matches!(url.path(), "" | "/" | "/v1" | "/v1/")
            })
        || !value["upstream_override"].is_null()
        || !value["api_key"]
            .as_str()
            .is_some_and(|key| !key.trim().is_empty())
    {
        return Ok(());
    }
    value["type"] = "claude".into();
    value["provider"] = "claude".into();
    provider_account_from_value(ProviderKind::Claude, value.clone())?;
    let backup = path.with_extension("json.bak");
    if !backup.exists() {
        write_credential_atomically(&backup, content.as_bytes())?;
    }
    let rendered = serde_json::to_vec_pretty(value)?;
    write_credential_atomically(path, &rendered)?;
    Ok(())
}

/// A corrupt or unknown credential must never take the whole pool down with it:
/// the subsystem contract is to warn and skip, so a single bad file cannot stop
/// the gateway from serving its remaining accounts.
pub fn load_account_members(auth_dir: &Path) -> anyhow::Result<Vec<Arc<AccountMember>>> {
    let files = list_all_auth_files(auth_dir)
        .map_err(|e| anyhow::anyhow!("failed to list auth files in {:?}: {}", auth_dir, e))?;

    let identity_store_path = auth_dir.join(CLAUDE_DEVICE_IDENTITY_STORE);
    let mut identity_store = load_claude_device_identities(&identity_store_path)?;
    let mut identity_store_dirty = false;

    let mut members = Vec::with_capacity(files.len());
    for file_path in files {
        if file_path == identity_store_path {
            continue;
        }
        let content = match std::fs::read_to_string(&file_path) {
            Ok(content) => content,
            Err(e) => {
                tracing::warn!(path = ?file_path, error = %e, "skipping unreadable credential");
                continue;
            }
        };

        let mut value: serde_json::Value = match serde_json::from_str(&content) {
            Ok(value) => value,
            Err(e) => {
                // The auth directory also holds state files written by the
                // gateway itself. Only a file that looks like a credential is
                // worth a warning; an empty or truncated one is not a pool
                // defect.
                if is_credential_like(&file_path, None) {
                    tracing::warn!(path = ?file_path, error = %e, "skipping malformed credential");
                } else {
                    tracing::debug!(path = ?file_path, error = %e, "ignoring non-credential json");
                }
                continue;
            }
        };

        if let Err(error) = migrate_claude_api_key(&file_path, &content, &mut value) {
            tracing::warn!(path = ?file_path, %error, "skipping credential whose migration failed");
            continue;
        }

        // Provider state written into the same directory (usage samples,
        // scheduler state, telemetry, signature ledgers) is not a credential.
        // A real credential is named for its provider or declares a type.
        if !is_credential_like(&file_path, Some(&value)) {
            tracing::debug!(path = ?file_path, "ignoring non-credential json");
            continue;
        }

        let declared_type = value
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let is_disabled = value
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let Some(kind) = classify_credential(&file_path, declared_type) else {
            tracing::warn!(
                path = ?file_path,
                declared_type,
                "skipping credential of unknown provider type"
            );
            continue;
        };

        let request_retry_override = request_retry_override(&value);

        let upstream_override = value
            .get("upstream_override")
            .and_then(|v| v.as_str())
            .or_else(|| match kind {
                ProviderKind::Generic => value.get("base_url").and_then(|v| v.as_str()),
                ProviderKind::Devin => value.get("api_server_url").and_then(|v| v.as_str()),
                ProviderKind::Codex
                | ProviderKind::Antigravity
                | ProviderKind::Claude
                | ProviderKind::Cursor
                | ProviderKind::Kiro
                | ProviderKind::Vertex
                | ProviderKind::OpenCode => None,
            })
            .map(str::to_string);

        let usage_override = value
            .get("usage_override")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let org_billing = org_billing_source(&value);
        if org_billing.is_none() && value.get("billing").is_some() {
            tracing::warn!(
                path = ?file_path,
                "ignoring billing block: admin_key, baseline_usd and RFC 3339 baseline_at are all required"
            );
        }

        let proxy_url = value
            .get("proxy_url")
            .or_else(|| value.get("proxy"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let credential_device_id = value
            .get("device_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let credential_account_id = value
            .get("account_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let mut inner = match provider_account_from_value(kind, value) {
            Ok(inner) => inner,
            Err(e) => {
                if kind == ProviderKind::Devin {
                    tracing::warn!(
                        path = ?file_path,
                        provider = kind.as_str(),
                        error = "invalid devin credential format",
                        "skipping credential that does not match its provider schema"
                    );
                } else {
                    tracing::warn!(
                        path = ?file_path,
                        provider = kind.as_str(),
                        error = %e,
                        "skipping credential that does not match its provider schema"
                    );
                }
                continue;
            }
        };

        let identity_slug = identity_slug_of(&inner);
        if identity_slug.is_empty()
            || (kind == ProviderKind::Antigravity && identity_slug == kind.as_str())
        {
            let slug = if inner.kind() == ProviderKind::Generic {
                if let ProviderAccount::Generic(ref g) = inner {
                    if g.provider == "cline" && !g.email.is_empty() {
                        format!("cline-{}", g.email)
                    } else if !g.label.is_empty()
                        && g.label != "generic"
                        && !g.label.starts_with("generic-")
                    {
                        g.label.clone()
                    } else {
                        derive_identity_slug(&file_path)
                    }
                } else {
                    derive_identity_slug(&file_path)
                }
            } else if kind == ProviderKind::Devin {
                file_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix("devin-"))
                    .map(|name| name.strip_suffix(".json").unwrap_or(name))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| derive_identity_slug(&file_path))
            } else {
                file_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(mahoquot_providers::derive_antigravity_slug_from_filename)
                    .filter(|_| kind == ProviderKind::Antigravity)
                    .unwrap_or_else(|| derive_identity_slug(&file_path))
            };
            set_identity_slug(&mut inner, slug);
        }

        if let ProviderAccount::Devin(devin_acct) = inner {
            match devin_acct.validate() {
                Ok(validated) => {
                    inner = ProviderAccount::Devin(validated);
                }
                Err(err) => {
                    tracing::warn!(
                        path = ?file_path,
                        provider = "devin",
                        error = %err,
                        "skipping invalid Devin credential"
                    );
                    continue;
                }
            }
        }

        let slug = identity_slug_of(&inner).to_string();

        let id = if !slug.is_empty() {
            slug
        } else {
            file_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("account")
                .to_string()
        };

        let claude_device_id = if inner.kind() == ProviderKind::Claude {
            let from_cred = credential_device_id
                .as_deref()
                .filter(|s| is_valid_claude_device_id(s))
                .map(str::to_string);

            let from_store = identity_store
                .get(&id)
                .cloned()
                .filter(|s| is_valid_claude_device_id(s))
                .or_else(|| {
                    credential_account_id
                        .as_deref()
                        .and_then(|acc| identity_store.get(acc).cloned())
                        .filter(|s| is_valid_claude_device_id(s))
                });

            if let Some(dev_id) = from_cred.or(from_store) {
                dev_id
            } else {
                let new_id = generate_claude_device_id();
                identity_store.insert(id.clone(), new_id.clone());
                if let Some(acc) = credential_account_id.as_deref() {
                    if !acc.is_empty() {
                        identity_store.insert(acc.to_string(), new_id.clone());
                    }
                }
                identity_store_dirty = true;
                new_id
            }
        } else {
            String::new()
        };

        let nekos_relay = compute_is_nekos_relay(
            &inner,
            upstream_override.as_deref(),
            usage_override.as_deref(),
        );
        members.push(Arc::new(AccountMember {
            claude_device_id,
            home_lease: None,
            config_retry_override: None,
            id,
            file_path,
            request_retry_override,
            inner: RwLock::new(inner),
            health: Arc::new(RwLock::new(if is_disabled {
                Health::Disabled
            } else {
                Health::Available
            })),
            group_cooldowns: Arc::new(RwLock::new(BTreeMap::new())),
            credit_benched: Arc::new(RwLock::new(BTreeMap::new())),
            bench_kinds: Arc::new(RwLock::new(BTreeMap::new())),
            active_requests: Arc::new(AtomicU64::new(0)),
            last_activity: Arc::new(std::sync::Mutex::new(tokio::time::Instant::now())),
            upstream_override,
            usage_override,
            org_billing,
            proxy_url,
            ok_count: Arc::new(AtomicU64::new(0)),
            fail_count: Arc::new(AtomicU64::new(0)),
            fail_streak: Arc::new(AtomicU32::new(0)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            unsupported_models: Arc::new(RwLock::new(Vec::new())),
            usage: Arc::new(RwLock::new(Default::default())),
            cline_trackers: crate::cline_usage::ClineTrackers::from_env(),
            devin_catalog: arc_swap::ArcSwapOption::empty(),
            devin_discovery_seq: Arc::new(AtomicU64::new(0)),
            grant_rejected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kiro_responses_flag: Arc::new(RwLock::new(KiroResponsesFlagState::default())),
            claude_organization_uuid: Arc::new(RwLock::new(None)),
            claude_reset_offer: Arc::new(RwLock::new(None)),
            nekos_relay_cached: std::sync::atomic::AtomicBool::new(nekos_relay),
            nekos_relay_trust_cache: true,
        }));
    }

    if identity_store_dirty {
        save_claude_device_identities(&identity_store_path, &identity_store)?;
    }
    Ok(members)
}

impl AccountMember {
    pub fn request_retry_override(&self) -> Option<i64> {
        self.config_retry_override
            .unwrap_or(self.request_retry_override)
    }

    pub(crate) fn apply_config_retry(&mut self, settings: &crate::management::settings::Settings) {
        let entries = match self.provider_name().as_str() {
            "gemini" | "antigravity" => &settings.gemini_api_key,
            "claude" => &settings.claude_api_key,
            "codex" => &settings.codex_api_key,
            "xai" => &settings.xai_api_key,
            "vertex" => &settings.vertex_api_key,
            "interactions" => &settings.interactions_api_key,
            _ => &settings.openai_compatibility,
        };
        let key = self.access_token();
        self.config_retry_override = entries.iter().find_map(|entry| entry.retry_for_key(&key));
    }

    /// Builds a routable member from a credential Home dispatched. The
    /// credential goes through the exact same parser as an on-disk auth file
    /// (written to a private, process-owned scratch directory), so a Home
    /// account behaves identically to a local one; the Home id is kept.
    pub fn from_home(
        id: String,
        provider: &str,
        credential: serde_json::Value,
    ) -> Result<Self, String> {
        if id.trim().is_empty() {
            return Err("Home credential id is empty".into());
        }
        let mut credential = credential;
        let object = credential
            .as_object_mut()
            .ok_or_else(|| "Home credential must be a JSON object".to_string())?;
        object
            .entry("identity_slug")
            .or_insert_with(|| serde_json::Value::String(id.clone()));
        let kind = ProviderKind::from_type_str(provider)
            .or_else(|| {
                object
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .and_then(ProviderKind::from_type_str)
            })
            .ok_or_else(|| format!("unknown Home provider {provider}"))?;
        let scratch = std::env::temp_dir().join(format!(
            "mahoquot-home-auth-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        let safe_id: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file = scratch.join(format!("{}-{safe_id}.json", kind.as_str()));
        let loaded = (|| {
            std::fs::write(
                &file,
                serde_json::to_vec(&credential).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            load_account_members(&scratch).map_err(|e| e.to_string())
        })();
        let _ = std::fs::remove_dir_all(&scratch);
        let member = loaded?
            .into_iter()
            .next()
            .ok_or_else(|| "Home credential does not match its provider schema".to_string())?;
        let mut member = Arc::try_unwrap(member)
            .map_err(|_| "Home credential member unexpectedly shared".to_string())?;
        member.id = id;
        Ok(member)
    }
}

static ACTIVE_STORAGE_MANAGER: std::sync::RwLock<
    Option<Arc<mahoquot_registry::store::StorageManager>>,
> = std::sync::RwLock::new(None);

pub fn set_active_storage_manager(store: Option<Arc<mahoquot_registry::store::StorageManager>>) {
    *ACTIVE_STORAGE_MANAGER.write().unwrap() = store;
}

pub fn active_storage_manager() -> Option<Arc<mahoquot_registry::store::StorageManager>> {
    ACTIVE_STORAGE_MANAGER.read().unwrap().clone()
}

pub fn save_account_to_store(
    store: &mahoquot_registry::store::StorageManager,
    filename: &str,
    content: &[u8],
) -> anyhow::Result<()> {
    let key = format!("auths/{}", filename.trim_start_matches('/'));
    store
        .put(&key, content)
        .map_err(|e| anyhow::Error::new(e).context("failed to persist account to store"))
}

pub fn delete_account_from_store(
    store: &mahoquot_registry::store::StorageManager,
    filename: &str,
) -> anyhow::Result<()> {
    let key = format!("auths/{}", filename.trim_start_matches('/'));
    store
        .delete(&key)
        .map_err(|e| anyhow::Error::new(e).context("failed to delete account from store"))
}

pub fn load_account_members_from_store(
    store: &mahoquot_registry::store::StorageManager,
) -> anyhow::Result<Vec<Arc<AccountMember>>> {
    store
        .sync_all_to_spool()
        .map_err(|e| anyhow::Error::new(e).context("failed to sync store to spool"))?;
    load_account_members(&store.auth_dir())
}

pub const CLAUDE_DEVICE_IDENTITY_STORE: &str = "claude-device-identity.json";

/// Choose the token endpoint URL for a refresh request.
///
/// `GatewayConfig::refresh_url` defaults to the OpenAI Codex token URL
/// (`REFRESH_TOKEN_URL`) and is overridden in tests to point at a local mock
/// server. Claude accounts must use their own Anthropic token endpoint
/// (`spec_url`) in production rather than inheriting the OpenAI default, while
/// still honouring an explicit non-default `refresh_url` override in tests.
fn resolve_refresh_url<'a>(
    kind: ProviderKind,
    refresh_url: &'a str,
    spec_url: &'a str,
) -> &'a str {
    if kind == ProviderKind::Codex
        || (kind == ProviderKind::Claude
            && refresh_url != mahoquot_providers::refresh::REFRESH_TOKEN_URL)
    {
        refresh_url
    } else {
        spec_url
    }
}

#[cfg(test)]
mod claude_refresh_url_tests {
    use super::*;

    #[test]
    fn claude_uses_anthropic_spec_url_when_refresh_url_is_openai_default() {
        let resolved = resolve_refresh_url(
            ProviderKind::Claude,
            mahoquot_providers::refresh::REFRESH_TOKEN_URL,
            mahoquot_providers::refresh::CLAUDE_REFRESH_TOKEN_URL,
        );
        assert_eq!(
            resolved,
            mahoquot_providers::refresh::CLAUDE_REFRESH_TOKEN_URL
        );
    }

    #[test]
    fn claude_honors_explicit_non_default_refresh_url_override() {
        let mock = "mock-override-v1-oauth-token";
        let resolved = resolve_refresh_url(
            ProviderKind::Claude,
            mock,
            mahoquot_providers::refresh::CLAUDE_REFRESH_TOKEN_URL,
        );
        assert_eq!(resolved, mock);
    }

    #[test]
    fn codex_always_uses_refresh_url() {
        assert_eq!(
            resolve_refresh_url(
                ProviderKind::Codex,
                mahoquot_providers::refresh::REFRESH_TOKEN_URL,
                "unused-spec-url",
            ),
            mahoquot_providers::refresh::REFRESH_TOKEN_URL
        );
        let mock = "mock-override-codex-token";
        assert_eq!(
            resolve_refresh_url(ProviderKind::Codex, mock, "unused-spec-url"),
            mock
        );
    }
}

pub fn is_valid_claude_device_id(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn generate_claude_device_id() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut s = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

pub fn load_claude_device_identities(path: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&content)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

pub fn save_claude_device_identities(
    path: &Path,
    store: &BTreeMap<String, String>,
) -> Result<(), std::io::Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    let json =
        serde_json::to_string_pretty(store).map_err(|e| std::io::Error::other(e.to_string()))?;
    write_credential_atomically(path, json.as_bytes())
        .map_err(|e| std::io::Error::other(e.to_string()))
}
