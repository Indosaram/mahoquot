use serde_json::{json, Value};

use mahoquot_registry::ProviderId;

use crate::account::{AccountMember, ProviderKind};

/// The registry provider id a `ProviderKind` maps onto. Kept next to
/// `member_matches_provider_binding` so both agree on the identity strings.
pub fn provider_id_for_kind(kind: ProviderKind) -> Option<ProviderId> {
    let id = match kind {
        ProviderKind::Codex => ProviderId::codex(),
        ProviderKind::Antigravity => ProviderId::antigravity(),
        ProviderKind::Claude => ProviderId::claude(),
        ProviderKind::Cursor => ProviderId::cursor(),
        ProviderKind::Kiro => ProviderId::kiro(),
        ProviderKind::Vertex => ProviderId::vertex(),
        ProviderKind::OpenCode => ProviderId::opencode(),
        ProviderKind::Devin | ProviderKind::Generic => return None,
    };
    Some(id)
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ModelEntry {
    pub id: String,
    pub owned_by: String,
}

const DEFAULT_MODELS: [&str; 12] = [
    "gpt-5.6-sol",
    "gpt-5.6-luna",
    "gpt-5.6-terra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.3-astra",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.4-mini",
    "gpt-5.3-codex-spark",
    // Preemptively registered native models (opencodex f4ceae17f, 6f634eddc):
    // astra routes the moment an entitled account ships; daybreak is the
    // account-gated surface wire-normalized onto gpt-5.6-sol via its binding.
    "gpt-6-astra",
    "gpt-daybreak-blue-latest",
];

fn member_matches_provider_binding(
    member: &AccountMember,
    provider_id: &mahoquot_registry::ProviderId,
    binding: &mahoquot_registry::ProviderBinding,
    model_id: &mahoquot_registry::ModelId,
) -> bool {
    let kind = member.kind();
    if !member.permits_claude_lane(model_id.as_str()) {
        return false;
    }
    if binding.policy == mahoquot_registry::ProviderPolicy::Open && kind == ProviderKind::Codex {
        return true;
    }

    let kind_match = match kind {
        ProviderKind::Codex => provider_id.as_str() == "codex",
        ProviderKind::Antigravity => provider_id.as_str() == "antigravity",
        ProviderKind::Claude => provider_id.as_str() == "claude",
        ProviderKind::Cursor => provider_id.as_str() == "cursor",
        ProviderKind::Kiro => provider_id.as_str() == "kiro",
        ProviderKind::Vertex => provider_id.as_str() == "vertex",
        ProviderKind::Devin => provider_id.as_str() == "devin",
        ProviderKind::OpenCode => provider_id.as_str() == "opencode",
        ProviderKind::Generic => member.provider_name() == provider_id.as_str(),
    };

    if !kind_match {
        return false;
    }

    if kind == ProviderKind::Generic {
        let upstream = binding.effective_upstream_id(model_id);
        return member.generic_supports_model(model_id.as_str(), upstream);
    }

    if kind == ProviderKind::Devin {
        let upstream = binding.effective_upstream_id(model_id);
        return member.supports_devin_model(model_id.as_str(), model_id.as_str(), upstream);
    }

    if kind == ProviderKind::Antigravity {
        let upstream = binding.effective_upstream_id(model_id);
        return match member.antigravity_model_available(upstream) {
            Some(available) => available,
            None => binding.source != mahoquot_registry::CatalogSource::Discovered,
        };
    }

    true
}

/// Returns true if any active Devin account member has stale or uninitialized model discovery.
pub fn has_stale_devin_members(members: &[std::sync::Arc<AccountMember>], now_unix: u64) -> bool {
    members.iter().any(|m| {
        m.kind() == ProviderKind::Devin
            && !m.is_manually_disabled()
            && m.devin_catalog_state()
                .is_none_or(|cat| cat.is_stale(now_unix))
    })
}

pub fn project_model_entries(
    registry: &mahoquot_registry::RegistrySnapshot,
    members: &[std::sync::Arc<AccountMember>],
) -> Vec<ModelEntry> {
    let active_members: Vec<&std::sync::Arc<AccountMember>> = members
        .iter()
        .filter(|m| !m.is_manually_disabled())
        .collect();

    if active_members.is_empty() {
        return Vec::new();
    }

    let mut entries = Vec::new();

    for (model_id, descriptor) in registry.models() {
        let id_str = model_id.as_str();

        let Ok(resolved) = registry.resolve(id_str) else {
            continue;
        };

        let can_serve = resolved.eligible_bindings.iter().any(|binding| {
            active_members.iter().any(|member| {
                member_matches_provider_binding(
                    member,
                    &binding.provider_id,
                    binding,
                    &resolved.canonical_id,
                )
            })
        });

        if can_serve {
            let owned_by = if !descriptor.owned_by.is_empty() {
                descriptor.owned_by.clone()
            } else if let Some((pid, _)) = descriptor.bindings.first_key_value() {
                pid.as_str().to_string()
            } else {
                "unknown".to_string()
            };

            entries.push(ModelEntry {
                id: id_str.to_string(),
                owned_by,
            });
        }
    }

    entries
}

/// Does a scoped key's provider/account allow list admit this pool member?
///
/// An empty list means "unrestricted" (the settings default for a key minted
/// without that dimension), and an explicit `*` is accepted so an operator can
/// write the wildcard out. Providers are matched on the routing provider name
/// (`claude`, `codex`, ...), not the vendor label carried by a model entry.
pub fn member_matches_scope(
    member: &AccountMember,
    scoped: Option<&crate::management::settings::ScopedApiKey>,
) -> bool {
    let Some(scoped) = scoped else {
        return true;
    };
    let provider = member.provider_name();
    let account = <AccountMember as mahoquot_types::PoolMember>::id(member);

    if !allow_list_admits(&scoped.allowed_providers, &provider) {
        return false;
    }

    if scoped.allowed_accounts.is_empty()
        || scoped.allowed_accounts.iter().any(|allowed| allowed == "*")
    {
        return true;
    }

    if member.is_claude_api_key() {
        if let crate::account::ProviderAccount::Generic(account) =
            &*member.inner.read().unwrap_or_else(|p| p.into_inner())
        {
            if !account.label.is_empty() && scoped.allowed_accounts.contains(&account.label) {
                return true;
            }
        }
    }

    // Collect all identifying identifiers for this account member:
    // 1. AccountMember::id (e.g. "augustinehazelrigg25612@gmail.com", "claude-code", "588314d6-ZqvM9mzp@doloffer.shop")
    // 2. file_name (e.g. "antigravity-augustinehazelrigg25612@gmail.com.json", "claude-local.json")
    // 3. file_stem (e.g. "antigravity-augustinehazelrigg25612@gmail.com", "claude-local")
    // 4. email from credential if available (e.g. "sookyoung91@gmail.com", "ZqvM9mzp@doloffer.shop")
    // 5. label / credential name / account_id from credential if available
    scoped.allowed_accounts.iter().any(|allowed| {
        if allowed == account {
            return true;
        }
        if let Some(file_name) = member.file_path.file_name().and_then(|n| n.to_str()) {
            if allowed == file_name {
                return true;
            }
        }
        if let Some(file_stem) = member.file_path.file_stem().and_then(|s| s.to_str()) {
            if allowed == file_stem {
                return true;
            }
        }
        if let Some(email) = member.email() {
            if !email.is_empty() && allowed == &email {
                return true;
            }
        }
        if let Some(account_id) = member.account_id() {
            if !account_id.is_empty() && allowed == &account_id {
                return true;
            }
        }
        false
    })
}

/// An empty or wildcard allow list admits everything; otherwise the candidate
/// must appear verbatim.
pub fn allow_list_admits(allow_list: &[String], candidate: &str) -> bool {
    allow_list.is_empty()
        || allow_list
            .iter()
            .any(|allowed| allowed == "*" || allowed == candidate)
}

/// Whether the active catalog binds this model to the routing provider, read
/// from the descriptor the registry publishes rather than from the model's
/// name. An id that reads like a native Anthropic model but is bound to
/// Antigravity (for example the `-thinking` and `-5-5-*` entries) must keep its
/// antigravity identity: inferring the provider from the id is what let those
/// models surface under the Claude lane.
pub fn model_bound_to_provider(
    registry: &mahoquot_registry::RegistrySnapshot,
    model_id: &str,
    provider_id: &mahoquot_registry::ProviderId,
) -> bool {
    mahoquot_registry::ModelId::new(model_id)
        .ok()
        .and_then(|id| registry.models().get(&id))
        .is_some_and(|descriptor| descriptor.bindings.contains_key(provider_id))
}

pub fn prefixed_model_aliases(
    entries: &[ModelEntry],
    members: &[std::sync::Arc<AccountMember>],
    registry: &mahoquot_registry::RegistrySnapshot,
) -> Vec<(String, String, String)> {
    let has_official_claude = members.iter().any(|m| {
        m.kind() == ProviderKind::Claude && !m.is_nekos_relay() && !m.is_manually_disabled()
    });
    let has_nekos_claude = members.iter().any(|m| {
        m.kind() == ProviderKind::Claude && m.is_nekos_relay() && !m.is_manually_disabled()
    });

    if !has_official_claude && !has_nekos_claude {
        return Vec::new();
    }

    let claude_provider = mahoquot_registry::ProviderId::claude();
    let mut pairs = Vec::new();
    for entry in entries {
        if !entry.id.ends_with("-api")
            && model_bound_to_provider(registry, &entry.id, &claude_provider)
        {
            if has_official_claude {
                pairs.push((
                    format!("anthropic/{}", entry.id),
                    entry.id.clone(),
                    "anthropic".to_string(),
                ));
                pairs.push((
                    format!("anthropic-{}", entry.id),
                    entry.id.clone(),
                    "anthropic".to_string(),
                ));
            }
            if has_nekos_claude {
                pairs.push((
                    format!("nekos/{}", entry.id),
                    entry.id.clone(),
                    "nekos".to_string(),
                ));
                pairs.push((
                    format!("nekos-{}", entry.id),
                    entry.id.clone(),
                    "nekos".to_string(),
                ));
            }
        }
    }
    pairs
}

pub fn expand_prefixed_models(
    entries: Vec<ModelEntry>,
    members: &[std::sync::Arc<AccountMember>],
    registry: &mahoquot_registry::RegistrySnapshot,
) -> Vec<ModelEntry> {
    let pairs = prefixed_model_aliases(&entries, members, registry);
    if pairs.is_empty() {
        return entries;
    }
    let mut result = entries;
    for (prefixed_id, _, owned_by) in pairs {
        result.push(ModelEntry {
            id: prefixed_id,
            owned_by,
        });
    }
    result
}

/// The catalog a scoped key may see: models served by the accounts it is
/// allowed to route to, narrowed further by its `allowed_models` list.
///
/// This re-projects from the members rather than filtering the published
/// entries, because a model entry's `owned_by` is a vendor label and cannot
/// answer "which of my accounts could serve this".
pub fn scoped_model_entries(
    pool: &crate::state::PoolSnapshot,
    scoped: &crate::management::settings::ScopedApiKey,
) -> Vec<ModelEntry> {
    let permitted: Vec<std::sync::Arc<AccountMember>> = pool
        .members
        .iter()
        .filter(|member| member_matches_scope(member, Some(scoped)))
        .cloned()
        .collect();

    // No permitted account can serve anything, so the catalog is empty rather
    // than the full pool's.
    if permitted.is_empty() {
        return Vec::new();
    }

    let visible = project_model_entries(&pool.registry, &permitted);
    let visible = expand_prefixed_models(visible, &permitted, &pool.registry);
    // Keep the published entry order and any account-contributed models that
    // projection alone would not reproduce.
    let visible_ids: std::collections::HashSet<&str> = visible
        .iter()
        .map(|candidate| candidate.id.as_str())
        .collect();
    let mut entries: Vec<ModelEntry> = pool
        .models
        .iter()
        .filter(|entry| visible_ids.contains(entry.id.as_str()))
        .cloned()
        .collect();
    let mut kept_ids: std::collections::HashSet<String> =
        entries.iter().map(|kept| kept.id.clone()).collect();
    for entry in visible {
        if kept_ids.insert(entry.id.clone()) {
            entries.push(entry);
        }
    }

    entries
        .into_iter()
        .filter(|entry| allow_list_admits(&scoped.allowed_models, &entry.id))
        .collect()
}

pub fn model_ids_from_env(raw: Option<&str>) -> Vec<String> {
    if let Some(s) = raw {
        let parsed: Vec<String> = s
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    DEFAULT_MODELS.iter().map(|&s| s.to_string()).collect()
}

/// Advertise a model only when an account that can actually serve it is loaded,
/// so a client selecting from /v1/models never gets a routing failure.
///
/// Model ids come from the embedded registry catalog rather than per-provider
/// arrays in this crate: the catalog is the single source of truth and is
/// refreshed from the remote catalog, so a provider that adds or retires a model
/// does not need a code change here.
pub fn model_entries(providers: &[ProviderKind], env_override: Option<&str>) -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = Vec::new();

    if providers.contains(&ProviderKind::Codex) {
        for id in model_ids_from_env(env_override) {
            entries.push(ModelEntry {
                id,
                owned_by: "openai".to_string(),
            });
        }
    }

    for kind in providers {
        // Codex is advertised from the env/default list above, not the catalog:
        // its ids are operator-selectable rather than catalog-bound.
        if *kind == ProviderKind::Codex {
            continue;
        }
        let Some(provider_id) = provider_id_for_kind(*kind) else {
            continue;
        };
        let owned_by = match kind {
            ProviderKind::Antigravity => "google",
            ProviderKind::Vertex => "google-vertex",
            ProviderKind::Claude => "anthropic",
            ProviderKind::Kiro => "kiro",
            ProviderKind::Cursor => "cursor",
            ProviderKind::Codex
            | ProviderKind::Devin
            | ProviderKind::Generic
            | ProviderKind::OpenCode => continue,
        };
        let contribution =
            mahoquot_registry::embedded_snapshot().contribution_for_provider(&provider_id);
        for model_id in contribution.model_ids() {
            entries.push(ModelEntry {
                id: model_id.as_str().to_string(),
                owned_by: owned_by.to_string(),
            });
        }
    }

    entries
}

pub fn resolve_visible_models(
    pool: &crate::state::PoolSnapshot,
    scoped_key: Option<&std::sync::Arc<crate::management::settings::ScopedApiKey>>,
) -> Vec<ModelEntry> {
    match scoped_key {
        Some(scoped) => scoped_model_entries(pool, scoped),
        None => pool.models.clone(),
    }
}

pub fn find_model_entry(
    pool: &crate::state::PoolSnapshot,
    scoped_key: Option<&std::sync::Arc<crate::management::settings::ScopedApiKey>>,
    id: &str,
) -> Option<ModelEntry> {
    match scoped_key {
        Some(scoped) => scoped_model_entries(pool, scoped)
            .into_iter()
            .find(|entry| entry.id == id),
        None => pool.models.iter().find(|entry| entry.id == id).cloned(),
    }
}

pub fn single_model_payload(entry: &ModelEntry, created_unix: i64) -> Value {
    json!({
        "id": entry.id,
        "object": "model",
        "created": created_unix,
        "owned_by": entry.owned_by,
    })
}

pub fn model_not_found_payload(id: &str) -> Value {
    json!({
        "error": {
            "message": format!("The model '{id}' does not exist"),
            "type": "invalid_request_error",
            "param": "model",
            "code": "model_not_found"
        }
    })
}

pub fn models_payload(entries: &[ModelEntry], created_unix: i64) -> Value {
    // Static per-provider entries and per-account entries overlap by design
    // (several accounts may own the same model), and OpenAI clients treat a
    // repeated id as a catalog bug — first owner wins.
    let mut seen = std::collections::HashSet::new();
    let data: Vec<Value> = entries
        .iter()
        .filter(|entry| seen.insert(entry.id.as_str()))
        .map(|entry| {
            json!({
                "id": entry.id,
                "object": "model",
                "created": created_unix,
                "owned_by": entry.owned_by,
            })
        })
        .collect();

    json!({
        "object": "list",
        "data": data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{AccountMember, ProviderAccount};
    use crate::management::settings::Settings;
    use std::sync::Arc;

    /// Model ids the embedded catalog binds to one provider, in catalog order.
    fn registry_models_for(provider: ProviderId) -> Vec<mahoquot_registry::ModelId> {
        mahoquot_registry::embedded_snapshot()
            .contribution_for_provider(&provider)
            .model_ids()
    }

    #[test]
    fn characterization_provider_presence_exposure_all_providers() {
        // 1. Empty providers -> empty entries
        assert!(model_entries(&[], None).is_empty());

        // 2. Codex only -> DEFAULT_MODELS (12 models) owned by "openai"
        let codex = model_entries(&[ProviderKind::Codex], None);
        assert_eq!(codex.len(), 12);
        assert!(codex.iter().all(|e| e.owned_by == "openai"));
        let codex_ids: Vec<&str> = codex.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            codex_ids,
            [
                "gpt-5.6-sol",
                "gpt-5.6-luna",
                "gpt-5.6-terra",
                "gpt-6.2-sol",
                "gpt-6.2-astra",
                "gpt-6.3-astra",
                "gpt-5.5",
                "gpt-5.4",
                "gpt-5.4-mini",
                "gpt-5.3-codex-spark",
                "gpt-6-astra",
                "gpt-daybreak-blue-latest",
            ]
        );

        // 3..8. Every catalog-backed provider advertises exactly the models the
        // embedded catalog binds to it, under the owner label the console shows.
        for (kind, provider, owner) in [
            (
                ProviderKind::Antigravity,
                ProviderId::antigravity(),
                "google",
            ),
            (ProviderKind::Claude, ProviderId::claude(), "anthropic"),
            (ProviderKind::Kiro, ProviderId::kiro(), "kiro"),
            (ProviderKind::Cursor, ProviderId::cursor(), "cursor"),
            (ProviderKind::Vertex, ProviderId::vertex(), "google-vertex"),
        ] {
            let expected = registry_models_for(provider.clone());
            let entries = model_entries(&[kind], None);
            assert_eq!(
                entries.len(),
                expected.len(),
                "{provider:?} entry count must match the catalog binding count"
            );
            assert!(
                entries.iter().all(|e| e.owned_by == owner),
                "{provider:?} entries must be owned by {owner}"
            );
            for model_id in &expected {
                assert!(
                    entries.iter().any(|e| e.id == model_id.as_str()),
                    "{provider:?} is missing catalog model {model_id}"
                );
            }
        }

        // 9. Every provider present -> codex defaults plus each catalog binding,
        // with no id advertised twice under different owners.
        let all = model_entries(
            &[
                ProviderKind::Codex,
                ProviderKind::Antigravity,
                ProviderKind::Claude,
                ProviderKind::Kiro,
                ProviderKind::Cursor,
                ProviderKind::Vertex,
            ],
            None,
        );
        let expected_total = DEFAULT_MODELS.len()
            + registry_models_for(ProviderId::antigravity()).len()
            + registry_models_for(ProviderId::claude()).len()
            + registry_models_for(ProviderId::kiro()).len()
            + registry_models_for(ProviderId::cursor()).len()
            + registry_models_for(ProviderId::vertex()).len();
        assert_eq!(all.len(), expected_total);

        // A model bound by two providers is listed once per provider, which is
        // how the console lets the operator pick either route.
        let shared: Vec<&ModelEntry> = all
            .iter()
            .filter(|e| {
                registry_models_for(ProviderId::antigravity())
                    .iter()
                    .any(|m| m.as_str() == e.id)
                    && registry_models_for(ProviderId::claude())
                        .iter()
                        .any(|m| m.as_str() == e.id)
            })
            .collect();
        for entry in &shared {
            let owners: Vec<&str> = shared
                .iter()
                .filter(|other| other.id == entry.id)
                .map(|other| other.owned_by.as_str())
                .collect();
            assert!(
                owners.contains(&"google") && owners.contains(&"anthropic"),
                "overlapping model {} must appear under both owners, saw {owners:?}",
                entry.id
            );
        }
    }

    #[test]
    fn characterization_duplicate_owner_ordering_first_wins() {
        // Antigravity and Claude both define "claude-sonnet-4-6".
        // In model_entries, Antigravity is evaluated before Claude.
        let entries = model_entries(&[ProviderKind::Antigravity, ProviderKind::Claude], None);
        let sonnet_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.id == "claude-sonnet-4-6")
            .collect();
        assert_eq!(sonnet_entries.len(), 2);
        assert_eq!(sonnet_entries[0].owned_by, "google");
        assert_eq!(sonnet_entries[1].owned_by, "anthropic");

        // models_payload dedupes entries keeping the FIRST owner encountered
        let payload = models_payload(&entries, 0);
        let sonnet_payload = payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "claude-sonnet-4-6")
            .expect("must contain claude-sonnet-4-6");
        assert_eq!(sonnet_payload["owned_by"], "google");

        // Synthetic duplicate test confirming strict first-owner-wins deduplication
        let synthetic = vec![
            ModelEntry {
                id: "shared-model".to_string(),
                owned_by: "first-provider".to_string(),
            },
            ModelEntry {
                id: "other-model".to_string(),
                owned_by: "second-provider".to_string(),
            },
            ModelEntry {
                id: "shared-model".to_string(),
                owned_by: "third-provider".to_string(),
            },
        ];
        let synthetic_payload = models_payload(&synthetic, 100);
        let data = synthetic_payload["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["id"], "shared-model");
        assert_eq!(data[0]["owned_by"], "first-provider");
        assert_eq!(data[1]["id"], "other-model");
        assert_eq!(data[1]["owned_by"], "second-provider");
    }

    #[test]
    fn characterization_v1_and_v1beta_models_schemas() {
        let entries = vec![
            ModelEntry {
                id: "gpt-5.5".to_string(),
                owned_by: "openai".to_string(),
            },
            ModelEntry {
                id: "gemini-3.1-flash-image".to_string(),
                owned_by: "google".to_string(),
            },
        ];

        // /v1/models schema
        let v1_payload = models_payload(&entries, 1725000000);
        assert_eq!(v1_payload["object"], "list");
        let v1_data = v1_payload["data"].as_array().expect("data must be array");
        assert_eq!(v1_data.len(), 2);
        assert_eq!(v1_data[0]["id"], "gpt-5.5");
        assert_eq!(v1_data[0]["object"], "model");
        assert_eq!(v1_data[0]["created"], 1725000000);
        assert_eq!(v1_data[0]["owned_by"], "openai");

        assert_eq!(v1_data[1]["id"], "gemini-3.1-flash-image");
        assert_eq!(v1_data[1]["object"], "model");
        assert_eq!(v1_data[1]["created"], 1725000000);
        assert_eq!(v1_data[1]["owned_by"], "google");

        // /v1beta/models schema
        let v1beta_payload = crate::v1beta::models_payload(&entries);
        let beta_models = v1beta_payload["models"].as_array().expect("models array");
        assert_eq!(beta_models.len(), 2);

        // Non-image model modalities
        let m0 = &beta_models[0];
        assert_eq!(m0["name"], "models/gpt-5.5");
        assert_eq!(m0["displayName"], "gpt-5.5");
        assert_eq!(m0["description"], "gpt-5.5");
        assert_eq!(
            m0["supportedInputModalities"],
            json!(["text", "image", "audio", "video"])
        );
        assert_eq!(m0["supportedOutputModalities"], json!(["text"]));
        assert_eq!(m0["supportedGenerationMethods"], json!(["generateContent"]));

        // Image model output modalities include "image"
        let m1 = &beta_models[1];
        assert_eq!(m1["name"], "models/gemini-3.1-flash-image");
        assert_eq!(m1["supportedOutputModalities"], json!(["text", "image"]));
        assert_eq!(m1["supportedGenerationMethods"], json!(["generateContent"]));

        // /v1beta/models/{model} single model payload drops supportedGenerationMethods
        let single = crate::v1beta::single_model_payload(&entries[0]);
        assert_eq!(single["name"], "models/gpt-5.5");
        assert!(single.get("supportedGenerationMethods").is_none());
        assert_eq!(single["supportedOutputModalities"], json!(["text"]));
    }

    #[test]
    fn characterization_aliases_and_exclusions_roundtrip() {
        // Defaults in Settings
        let default_settings = Settings::default();
        assert!(default_settings.oauth_excluded_models.is_empty());
        assert_eq!(default_settings.oauth_model_alias, Value::Null);

        // Populate aliases and exclusions
        let mut custom_settings = Settings::default();
        custom_settings
            .oauth_excluded_models
            .insert("openai".to_string(), vec!["gpt-4-old".to_string()]);
        custom_settings.oauth_excluded_models.insert(
            "anthropic".to_string(),
            vec!["claude-2.1".to_string(), "claude-2.0".to_string()],
        );
        custom_settings.oauth_model_alias = json!({
            "gpt-4": "gpt-5.6-sol",
            "claude": "claude-sonnet-4-6"
        });

        // Roundtrip through YAML
        let yaml = custom_settings.to_yaml().expect("must serialize");
        assert!(
            yaml.contains("oauth-excluded-models:"),
            "YAML must contain excluded models key"
        );
        assert!(yaml.contains("gpt-4-old"));
        assert!(yaml.contains("claude-2.1"));
        assert!(
            yaml.contains("oauth-model-alias:"),
            "YAML must contain model alias key"
        );

        let loaded = Settings::from_yaml(&yaml).expect("must deserialize");
        assert_eq!(
            loaded.oauth_excluded_models,
            custom_settings.oauth_excluded_models
        );
        assert_eq!(loaded.oauth_model_alias, custom_settings.oauth_model_alias);
    }

    #[test]
    fn characterization_device_oauth_defaults() {
        // Kimi device defaults
        let kimi = crate::management::oauth::device_provider("kimi").expect("kimi provider");
        assert_eq!(kimi.client_id, "17e5f671-d194-4dfb-9706-5516cb48c098");
        assert_eq!(
            kimi.device_url,
            "https://auth.kimi.com/api/oauth/device_authorization"
        );
        assert_eq!(kimi.token_url, "https://auth.kimi.com/api/oauth/token");
        assert_eq!(kimi.base_url, "https://api.kimi.com/coding/v1");
        assert!(!kimi.camel_case_poll);
        assert_eq!(kimi.scope, None);

        // Qwen device defaults
        let qwen = crate::management::oauth::device_provider("qwen").expect("qwen provider");
        assert_eq!(qwen.client_id, "e883ade2-e6e3-4d6d-adf7-f92ceff5fdcb");
        assert_eq!(
            qwen.device_url,
            "https://openapi.qoder.sh/api/v1/deviceToken/register"
        );
        assert_eq!(
            qwen.token_url,
            "https://openapi.qoder.sh/api/v1/deviceToken/poll"
        );
        assert_eq!(qwen.base_url, "https://openapi.qoder.sh/api/v1");
        assert!(qwen.camel_case_poll);
        assert_eq!(qwen.scope, None);

        // Nous device defaults
        let nous = crate::management::oauth::device_provider("nous").expect("nous provider");
        assert_eq!(nous.client_id, "hermes-cli");
        assert_eq!(
            nous.device_url,
            "https://portal.nousresearch.com/api/oauth/device/code"
        );
        assert_eq!(
            nous.token_url,
            "https://portal.nousresearch.com/api/oauth/token"
        );
        assert_eq!(nous.base_url, "https://inference-api.nousresearch.com/v1");
        assert!(!nous.camel_case_poll);
        assert_eq!(nous.scope, Some("inference:invoke"));

        // GitHub Copilot device defaults
        let copilot =
            crate::management::oauth::device_provider("github-copilot").expect("copilot provider");
        assert_eq!(copilot.client_id, "Iv1.b507a08c87ecfe98");
        assert_eq!(copilot.device_url, "https://github.com/login/device/code");
        assert_eq!(
            copilot.token_url,
            "https://github.com/login/oauth/access_token"
        );
        assert_eq!(
            copilot.base_url,
            "https://api.github.com/copilot_internal/v2/token"
        );
        assert!(!copilot.camel_case_poll);
        assert_eq!(copilot.scope, Some("read:user"));

        // Unknown provider returns None
        assert!(crate::management::oauth::device_provider("unknown-device-provider").is_none());
    }

    #[test]
    fn payload_dedupes_ids_across_owners() {
        let entries = vec![
            ModelEntry {
                id: "claude-sonnet-4-6".to_string(),
                owned_by: "claude".to_string(),
            },
            ModelEntry {
                id: "gpt-5.6-sol".to_string(),
                owned_by: "openai".to_string(),
            },
            ModelEntry {
                id: "claude-sonnet-4-6".to_string(),
                owned_by: "antigravity".to_string(),
            },
        ];
        let payload = models_payload(&entries, 0);
        let ids: Vec<&str> = payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["claude-sonnet-4-6", "gpt-5.6-sol"]);
    }

    #[test]
    fn entries_track_loaded_providers() {
        // Counts come from the catalog, not from a literal: a hardcoded number
        // turns every catalog addition (gemini-4-argon did exactly this) into a
        // red test and tempts whoever hits it into editing the expectation
        // instead of the code.
        let antigravity_ids = mahoquot_registry::embedded_snapshot()
            .contribution_for_provider(&mahoquot_registry::ProviderId::antigravity())
            .model_ids()
            .len();
        assert!(
            antigravity_ids > 0,
            "the catalog must list Antigravity models"
        );

        let codex_only = model_entries(&[ProviderKind::Codex], None);
        assert_eq!(codex_only.len(), DEFAULT_MODELS.len());
        assert!(codex_only.iter().all(|e| e.owned_by == "openai"));

        let ag_only = model_entries(&[ProviderKind::Antigravity], None);
        assert_eq!(ag_only.len(), antigravity_ids);
        assert!(ag_only.iter().any(|e| e.id == "gemini-3.7-flash-high"));
        assert!(ag_only.iter().any(|e| e.id == "gemini-4-neon-high"));
        assert!(ag_only.iter().all(|e| e.owned_by == "google"));

        let both = model_entries(&[ProviderKind::Codex, ProviderKind::Antigravity], None);
        assert_eq!(both.len(), DEFAULT_MODELS.len() + antigravity_ids);

        assert!(model_entries(&[], None).is_empty());
    }

    #[test]
    fn env_override_scopes_codex_only() {
        let antigravity_ids = mahoquot_registry::embedded_snapshot()
            .contribution_for_provider(&mahoquot_registry::ProviderId::antigravity())
            .model_ids()
            .len();
        let entries = model_entries(
            &[ProviderKind::Codex, ProviderKind::Antigravity],
            Some("gpt-x, gpt-y"),
        );
        let codex: Vec<_> = entries.iter().filter(|e| e.owned_by == "openai").collect();
        assert_eq!(codex.len(), 2);
        assert_eq!(codex[0].id, "gpt-x");
        assert_eq!(
            entries.iter().filter(|e| e.owned_by == "google").count(),
            antigravity_ids
        );
    }

    fn test_antigravity_account(id: &str, disabled: bool) -> Arc<AccountMember> {
        let acc: mahoquot_providers::antigravity::AntigravityAccount =
            serde_json::from_value(json!({
                "identity_slug": id,
                "access_token": "tok",
                "refresh_token": "rt",
                "project_id": "proj",
                "email": "ag@test.com",
                "expired": "2099-01-01T00:00:00Z",
                "disabled": disabled,
                "type": "antigravity",
            }))
            .unwrap();
        Arc::new(AccountMember::for_test_with_id(
            id,
            ProviderAccount::Antigravity(acc),
        ))
    }

    fn test_claude_account(id: &str, disabled: bool) -> Arc<AccountMember> {
        let acc: mahoquot_providers::claude::ClaudeAccount = serde_json::from_value(json!({
            "identity_slug": id,
            "access_token": "tok",
            "email": "c@test.com",
            "expired": "2099-01-01T00:00:00Z",
            "disabled": disabled,
            "type": "claude",
        }))
        .unwrap();
        Arc::new(AccountMember::for_test_with_id(
            id,
            ProviderAccount::Claude(acc),
        ))
    }

    #[test]
    fn test_projection_requires_loaded_winning_binding() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelDescriptor, ModelId, ProviderBinding,
            ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::codex(), ProviderPolicy::Open);
        builder.register_provider(ProviderId::claude(), ProviderPolicy::Discovered);
        let competing_id = ModelId::new("fixture-competing-route").unwrap();
        let open_id = ModelId::new("fixture-open-route").unwrap();
        let open_binding = ProviderBinding::new(
            ProviderId::codex(),
            ProviderPolicy::Open,
            CatalogSource::LocalOverride,
        );
        builder
            .add_model(
                ModelDescriptor::new(competing_id.clone(), "fixture")
                    .with_binding(open_binding.clone())
                    .with_binding(ProviderBinding::new(
                        ProviderId::claude(),
                        ProviderPolicy::Discovered,
                        CatalogSource::Discovered,
                    )),
            )
            .unwrap();
        builder
            .add_model(ModelDescriptor::new(open_id.clone(), "fixture").with_binding(open_binding))
            .unwrap();
        let registry = builder.build().unwrap();
        let codex = Arc::new(AccountMember::for_test(ProviderAccount::Codex(
            mahoquot_providers::CodexAccount::default(),
        )));

        let without_winner = project_model_entries(&registry, &[Arc::clone(&codex)]);
        assert_eq!(without_winner.len(), 1);
        assert_eq!(without_winner[0].id, open_id.as_str());

        let with_winner = project_model_entries(
            &registry,
            &[codex, test_claude_account("fixture-winner", false)],
        );
        assert_eq!(with_winner.len(), 2);
        assert!(with_winner
            .iter()
            .any(|entry| entry.id == competing_id.as_str()));
        assert!(with_winner.iter().any(|entry| entry.id == open_id.as_str()));
    }

    #[tokio::test]
    async fn google_owned_foreign_model_is_projected_out_before_usage_selection() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderPolicy, RegistryBuilder,
        };
        use tokio::io::AsyncWriteExt;

        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::EmbeddedFallback);
        builder.register_provider(ProviderId::codex(), ProviderPolicy::Open);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);
        let foreign = ModelId::new("cline-free/gemini-3.8-flash").unwrap();
        let native = ModelId::new("gemini-fixture-live").unwrap();
        let mut foreign_descriptor = ModelDescriptor::new(foreign.clone(), "google");
        foreign_descriptor
            .capabilities
            .extend([ModelCapability::Chat, ModelCapability::Tools]);
        foreign_descriptor
            .metadata
            .insert("context_limit".into(), "1048576".into());
        builder.add_model(foreign_descriptor).unwrap();
        builder
            .add_model(
                ModelDescriptor::new(native.clone(), "google").with_binding(
                    ProviderBinding::new(
                        ProviderId::antigravity(),
                        ProviderPolicy::Closed,
                        CatalogSource::EmbeddedFallback,
                    )
                    .with_capabilities([ModelCapability::Chat, ModelCapability::Tools]),
                ),
            )
            .unwrap();
        let registry = builder.build().unwrap();
        assert_eq!(registry.models().first_key_value().unwrap().0, &foreign);
        assert_eq!(registry.get_model(&foreign).unwrap().owned_by, "google");
        assert!(registry.get_model(&foreign).unwrap().bindings.is_empty());
        assert!(matches!(
            registry.resolve(foreign.as_str()),
            Err(mahoquot_registry::RegistryError::UnknownModel(_))
        ));
        let members = [test_antigravity_account("usage-fixture", false)];
        let projected = project_model_entries(&registry, &members);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].id, native.as_str());
        assert!(!projected.iter().any(|entry| entry.id == foreign.as_str()));
        let catalog = serde_json::to_vec(&models_payload(&projected, 0)).unwrap();
        let selector = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/qa/cases/usage.mjs");
        let mut child = tokio::process::Command::new("bun")
            .args(["-e", "const {selectFixtureGeminiModel}=await import(process.argv[1]); const catalog=await new Response(Bun.stdin).json(); process.stdout.write(selectFixtureGeminiModel(catalog));"])
            .arg(selector)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn().unwrap();
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), async move {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(&catalog).await.unwrap();
            stdin.shutdown().await.unwrap();
            drop(stdin);
            child.wait_with_output().await.unwrap()
        })
        .await
        .expect("projection-to-selector deadline");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let selected = String::from_utf8(output.stdout).unwrap();
        assert_eq!(selected, native.as_str());
        let route = registry.resolve(&selected).unwrap();
        assert_eq!(route.eligible_bindings.len(), 1);
        assert_eq!(
            route.eligible_bindings[0].provider_id,
            ProviderId::antigravity()
        );
    }

    #[test]
    fn test_project_model_entries_fixture_model_and_absent_accounts() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderId, ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::codex(), ProviderPolicy::Open);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);
        builder.register_provider(ProviderId::claude(), ProviderPolicy::Closed);

        let codex_id = ModelId::new("model-codex").unwrap();
        let mut codex_desc = ModelDescriptor::new(codex_id.clone(), "openai");
        codex_desc.bindings.insert(
            ProviderId::codex(),
            ProviderBinding::new(
                ProviderId::codex(),
                ProviderPolicy::Open,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(codex_desc).unwrap();

        let ag_id = ModelId::new("gemini-next-flash-high").unwrap();
        let mut ag_desc = ModelDescriptor::new(ag_id.clone(), "google");
        ag_desc.bindings.insert(
            ProviderId::antigravity(),
            ProviderBinding::new(
                ProviderId::antigravity(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(ag_desc).unwrap();

        let claude_id = ModelId::new("model-claude").unwrap();
        let mut claude_desc = ModelDescriptor::new(claude_id.clone(), "anthropic");
        claude_desc.bindings.insert(
            ProviderId::claude(),
            ProviderBinding::new(
                ProviderId::claude(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(claude_desc).unwrap();

        let reg = builder.build().unwrap();

        // Only Antigravity member loaded
        let ag_member = test_antigravity_account("ag-1", false);

        let projected = project_model_entries(&reg, &[ag_member]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].id, "gemini-next-flash-high");
        assert_eq!(projected[0].owned_by, "google");
    }

    #[test]
    fn test_project_model_entries_stable_owner_from_metadata() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderId, ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);
        builder.register_provider(ProviderId::claude(), ProviderPolicy::Closed);

        let shared_id = ModelId::new("claude-sonnet-4-6").unwrap();
        let mut shared_desc = ModelDescriptor::new(shared_id.clone(), "google");
        shared_desc.bindings.insert(
            ProviderId::claude(),
            ProviderBinding::new(
                ProviderId::claude(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        shared_desc.bindings.insert(
            ProviderId::antigravity(),
            ProviderBinding::new(
                ProviderId::antigravity(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(shared_desc).unwrap();
        let reg = builder.build().unwrap();

        let claude_member = test_claude_account("claude-1", false);
        let ag_member = test_antigravity_account("ag-1", false);

        // Load Claude first, then Antigravity
        let projected = project_model_entries(&reg, &[claude_member, ag_member]);
        assert_eq!(projected.len(), 1, "duplicates must appear only once");
        assert_eq!(projected[0].id, "claude-sonnet-4-6");
        assert_eq!(
            projected[0].owned_by, "google",
            "owner must be stable from descriptor metadata, not account load order"
        );
    }

    #[test]
    fn test_project_model_entries_respects_manual_disabled() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderId, ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);

        let ag_id = ModelId::new("gemini-next-flash-high").unwrap();
        let mut ag_desc = ModelDescriptor::new(ag_id.clone(), "google");
        ag_desc.bindings.insert(
            ProviderId::antigravity(),
            ProviderBinding::new(
                ProviderId::antigravity(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(ag_desc).unwrap();
        let reg = builder.build().unwrap();

        // Account with inner disabled = true
        let disabled_inner = test_antigravity_account("ag-disabled", true);
        assert!(project_model_entries(&reg, &[disabled_inner]).is_empty());

        // Account with Health::Disabled
        let health_disabled = test_antigravity_account("ag-health-disabled", false);
        health_disabled.set_health(mahoquot_types::Health::Disabled);
        assert!(project_model_entries(&reg, &[health_disabled]).is_empty());
    }

    #[test]
    fn test_project_model_entries_cooldown_and_unsupported_feedback_do_not_churn() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderId, ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);

        let ag_id = ModelId::new("gemini-next-flash-high").unwrap();
        let mut ag_desc = ModelDescriptor::new(ag_id.clone(), "google");
        ag_desc.bindings.insert(
            ProviderId::antigravity(),
            ProviderBinding::new(
                ProviderId::antigravity(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(ag_desc).unwrap();
        let reg = builder.build().unwrap();

        // Account in cooldown
        let cooldown_member = test_antigravity_account("ag-cooldown", false);
        cooldown_member.set_health(mahoquot_types::Health::Cooldown {
            until_unix_ms: 9999999999999,
        });

        // Temporary cooldown must NOT churn the public catalog
        let projected = project_model_entries(&reg, &[cooldown_member]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].id, "gemini-next-flash-high");

        // Transient unsupported feedback must NOT churn the public catalog
        let unsupported_member = test_antigravity_account("ag-unsupported", false);
        unsupported_member.mark_model_unsupported("gemini-next-flash-high");
        let projected = project_model_entries(&reg, &[unsupported_member]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].id, "gemini-next-flash-high");
    }

    #[test]
    fn test_project_model_entries_all_advertised_resolve_to_binding() {
        use mahoquot_registry::{
            CatalogSource, CatalogVersion, ModelCapability, ModelDescriptor, ModelId,
            ProviderBinding, ProviderId, ProviderPolicy, RegistryBuilder,
        };
        let mut builder = RegistryBuilder::new(CatalogVersion(1), CatalogSource::LocalOverride);
        builder.register_provider(ProviderId::antigravity(), ProviderPolicy::Closed);

        let ag_id = ModelId::new("gemini-next-flash-high").unwrap();
        let mut ag_desc = ModelDescriptor::new(ag_id.clone(), "google");
        ag_desc.bindings.insert(
            ProviderId::antigravity(),
            ProviderBinding::new(
                ProviderId::antigravity(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            )
            .with_capabilities([ModelCapability::Chat]),
        );
        builder.add_model(ag_desc).unwrap();
        let reg = builder.build().unwrap();

        let ag_member = test_antigravity_account("ag-1", false);

        let projected = project_model_entries(&reg, &[ag_member]);
        for entry in &projected {
            let resolved = reg.resolve(&entry.id).expect("must resolve in registry");
            assert!(!resolved.eligible_bindings.is_empty());
        }
    }

    #[test]
    fn test_expand_prefixed_models_for_anthropic_and_nekos() {
        let official = Arc::new(AccountMember::for_test_with_id(
            "claude-official",
            ProviderAccount::Claude(
                serde_json::from_value(serde_json::json!({
                    "type": "claude",
                    "email": "official@anthropic.com",
                }))
                .unwrap(),
            ),
        ));

        let mut nekos_member = AccountMember::for_test_with_id(
            "claude-ccapi",
            ProviderAccount::Claude(
                serde_json::from_value(serde_json::json!({
                    "type": "claude",
                    "email": "nekos@ccapi.com",
                    // A relay account authenticates with a static x-api-key;
                    // that key is what distinguishes it from an OAuth
                    // subscription account that merely points upstream_override
                    // at the same host.
                    "api_key": "relay-static-key",
                }))
                .unwrap(),
            ),
        );
        nekos_member.upstream_override =
            Some("https://ccapi.labs.mengmota.com/anthropic".to_string());
        let nekos = Arc::new(nekos_member);

        let base_entries = vec![
            ModelEntry {
                id: "claude-3-7-sonnet-20250219".to_string(),
                owned_by: "anthropic".to_string(),
            },
            ModelEntry {
                id: "gpt-4o".to_string(),
                owned_by: "openai".to_string(),
            },
        ];

        // 1. Both official and nekos active -> both prefixes generated
        let registry = mahoquot_registry::embedded_snapshot();
        let expanded = expand_prefixed_models(
            base_entries.clone(),
            &[official.clone(), nekos.clone()],
            registry,
        );
        let ids: Vec<&str> = expanded.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"anthropic-claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"anthropic/claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"nekos-claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"nekos/claude-3-7-sonnet-20250219"));
        assert!(!ids.contains(&"anthropic-gpt-4o"));
        assert!(!ids.contains(&"nekos-gpt-4o"));

        // 2. Only official active -> only anthropic prefixes generated
        let expanded = expand_prefixed_models(base_entries.clone(), &[official], registry);
        let ids: Vec<&str> = expanded.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"anthropic-claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"anthropic/claude-3-7-sonnet-20250219"));
        assert!(!ids.contains(&"nekos-claude-3-7-sonnet-20250219"));

        // 3. Only nekos active -> only nekos prefixes generated
        let expanded = expand_prefixed_models(base_entries, &[nekos], registry);
        let ids: Vec<&str> = expanded.iter().map(|e| e.id.as_str()).collect();
        assert!(!ids.contains(&"anthropic-claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"nekos-claude-3-7-sonnet-20250219"));
        assert!(ids.contains(&"nekos/claude-3-7-sonnet-20250219"));
    }

    /// Regression: a model id that reads like a native Anthropic model but is
    /// bound to Antigravity must never gain an `anthropic-`/`nekos-` alias. The
    /// expansion used to key off the model's name, which surfaced Antigravity's
    /// `-thinking` and `-5-5-*` entries under the Claude lanes.
    #[test]
    fn prefixed_expansion_follows_catalog_bindings_not_model_names() {
        let registry = mahoquot_registry::embedded_snapshot();
        let claude = ProviderId::claude();
        let antigravity = ProviderId::antigravity();

        let antigravity_only = registry
            .models()
            .iter()
            .find(|(_, descriptor)| {
                descriptor.bindings.contains_key(&antigravity)
                    && !descriptor.bindings.contains_key(&claude)
            })
            .map(|(id, _)| id.as_str().to_string())
            .expect("catalog must bind at least one model to Antigravity alone");
        let claude_bound = registry
            .models()
            .iter()
            .find(|(_, descriptor)| descriptor.bindings.contains_key(&claude))
            .map(|(id, _)| id.as_str().to_string())
            .expect("catalog must bind at least one model to Claude");

        let official = Arc::new(AccountMember::for_test_with_id(
            "claude-official",
            ProviderAccount::Claude(
                serde_json::from_value(json!({
                    "type": "claude",
                    "email": "official@anthropic.com",
                }))
                .unwrap(),
            ),
        ));

        let base_entries = vec![
            ModelEntry {
                id: antigravity_only.clone(),
                owned_by: "google".to_string(),
            },
            ModelEntry {
                id: claude_bound.clone(),
                owned_by: "anthropic".to_string(),
            },
        ];

        let expanded = expand_prefixed_models(base_entries, &[official], registry);
        let ids: Vec<&str> = expanded.iter().map(|e| e.id.as_str()).collect();

        assert!(
            !ids.contains(&format!("anthropic-{antigravity_only}").as_str()),
            "Antigravity-only {antigravity_only} must not gain an anthropic alias"
        );
        assert!(
            !ids.contains(&format!("anthropic/{antigravity_only}").as_str()),
            "Antigravity-only {antigravity_only} must not gain an anthropic alias"
        );
        assert!(
            ids.contains(&format!("anthropic-{claude_bound}").as_str()),
            "Claude-bound {claude_bound} must gain an anthropic alias"
        );
    }

    #[test]
    fn test_has_stale_devin_members_evaluation() {
        let devin_acc: mahoquot_providers::devin::DevinAccount = serde_json::from_value(json!({
            "identity_slug": "devin-stale-check",
            "access_token": "tok",
            "api_server_url": "https://api.devin.com",
            "type": "devin",
            "disabled": false,
        }))
        .unwrap();
        let member = Arc::new(AccountMember::for_test_with_id(
            "devin-stale-check",
            ProviderAccount::Devin(devin_acc),
        ));

        let now_unix = 1726000000;

        // 1. Uninitialized catalog state -> considered stale
        assert!(has_stale_devin_members(
            std::slice::from_ref(&member),
            now_unix
        ));

        // 2. Fresh catalog state -> not stale
        let key = crate::devin_catalog::DevinCacheKey::new(
            "devin-stale-check",
            "tok",
            "https://api.devin.com",
        );
        let fresh_cat = Arc::new(crate::devin_catalog::DevinAccountCatalogState::new_success(
            key.clone(),
            vec![],
            now_unix,
        ));
        member.set_devin_catalog_state(fresh_cat);
        assert!(!has_stale_devin_members(
            std::slice::from_ref(&member),
            now_unix
        ));

        // 3. Expired catalog state (now_unix + 301s) -> stale
        assert!(has_stale_devin_members(
            std::slice::from_ref(&member),
            now_unix + 301
        ));
    }

    #[test]
    fn test_task_12_single_model_detail_and_slash_ids() {
        let claude_member = test_claude_account("claude-1", false);
        let entries = vec![
            ModelEntry {
                id: "claude-sonnet-4-6".to_string(),
                owned_by: "anthropic".to_string(),
            },
            ModelEntry {
                id: "anthropic/claude-sonnet-4-6".to_string(),
                owned_by: "anthropic".to_string(),
            },
            ModelEntry {
                id: "custom/vendor/slash-model".to_string(),
                owned_by: "custom-vendor".to_string(),
            },
        ];

        let snapshot = crate::state::PoolSnapshot {
            generation: 1,
            models_created_unix: 1728000000,
            members: vec![claude_member],
            models: entries.clone(),
            registry: Arc::new(mahoquot_registry::embedded_snapshot().clone()),
            permissions: Arc::new(std::collections::HashMap::new()),
        };

        let created_unix = snapshot.models_created_unix;
        let collection = models_payload(&entries, created_unix);
        let collection_data = collection["data"].as_array().unwrap();

        // 1. Slash ID lookup returns exact matching entry
        let slash_entry = find_model_entry(&snapshot, None, "anthropic/claude-sonnet-4-6")
            .expect("must find slash ID");
        assert_eq!(slash_entry.id, "anthropic/claude-sonnet-4-6");
        assert_eq!(slash_entry.owned_by, "anthropic");

        // 2. Single model payload matches the collection object exactly across injected seconds without sleep
        let detail_payload = single_model_payload(&slash_entry, snapshot.models_created_unix);
        let collection_slash_item = collection_data
            .iter()
            .find(|item| item["id"] == "anthropic/claude-sonnet-4-6")
            .unwrap();
        assert_eq!(&detail_payload, collection_slash_item);

        let refreshed_snapshot = crate::state::PoolSnapshot {
            models_created_unix: created_unix + 1,
            ..snapshot.clone()
        };
        let refreshed_collection = models_payload(&entries, refreshed_snapshot.models_created_unix);
        let refreshed_item = refreshed_collection["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "anthropic/claude-sonnet-4-6")
            .unwrap();
        let refreshed_detail =
            single_model_payload(&slash_entry, refreshed_snapshot.models_created_unix);
        assert_eq!(&refreshed_detail, refreshed_item);
        assert_ne!(refreshed_item["created"], collection_slash_item["created"]);

        // 3. Multi-slash ID lookup
        let multi_slash = find_model_entry(&snapshot, None, "custom/vendor/slash-model")
            .expect("must find multi-slash ID");
        assert_eq!(multi_slash.id, "custom/vendor/slash-model");
        assert_eq!(multi_slash.owned_by, "custom-vendor");

        let multi_payload = single_model_payload(&multi_slash, created_unix);
        let collection_multi_item = collection_data
            .iter()
            .find(|item| item["id"] == "custom/vendor/slash-model")
            .unwrap();
        assert_eq!(&multi_payload, collection_multi_item);

        // 4. Missing ID returns None and 404 payload format
        assert!(find_model_entry(&snapshot, None, "nonexistent-model").is_none());
        assert!(find_model_entry(&snapshot, None, "vendor/missing").is_none());
        let not_found = model_not_found_payload("vendor/missing");
        assert_eq!(not_found["error"]["code"], "model_not_found");
        assert_eq!(not_found["error"]["type"], "invalid_request_error");

        // 5. Scoped key hiding model returns None
        let scoped_key = Arc::new(crate::management::settings::ScopedApiKey {
            id: "k1".to_string(),
            name: "test".to_string(),
            key_identifier: "ident".to_string(),
            key_prefix: "pref".to_string(),
            raw_key: None,
            allowed_models: vec!["claude-sonnet-4-6".to_string()],
            allowed_providers: vec![],
            allowed_accounts: vec![],
            token_limit: 0,
            token_used: 0,
            is_active: true,
            created_at_ms: 0,
            expires_at_ms: None,
        });
        // Allowed model found
        assert!(find_model_entry(&snapshot, Some(&scoped_key), "claude-sonnet-4-6").is_some());
        // Hidden slash model returns None
        assert!(
            find_model_entry(&snapshot, Some(&scoped_key), "anthropic/claude-sonnet-4-6").is_none()
        );
    }
}
