//! Derive the client model catalog without mutating registry or stored settings.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use mahoquot_registry::{
    ModelCapability, RegistrySnapshot as Registry, ThinkingCapability, ThinkingSupport,
};
use serde_json::{json, Map, Value};

use crate::management::settings::OmoProfile;

/// Return a new revision only when the canonical model contents change.
///
/// `maxTokens` comes from the catalog's optional `max_output_tokens` metadata.
/// It is null (unknown) when the catalog omits it or the value does not parse;
/// the client then falls back to its own default. A guess would be worse than
/// null: a limit below the provider's real ceiling truncates every long answer.
/// Reading the clock for `updated_at` is the only external dependency; nothing
/// is saved.
///
/// `servable` answers whether any account can actually serve an id right now.
/// The catalog lists far more than a pool can reach, so advertising on catalog
/// presence alone hands the client ids that answer 503 on first use.
pub fn derive_profile(
    registry: &Registry,
    existing: &OmoProfile,
    servable: &dyn Fn(&str) -> bool,
) -> Option<OmoProfile> {
    derive_profile_with_generic(registry, existing, servable, &|_| false, None)
}

/// Like [`derive_profile`], but also preserves curated entries served by an
/// active generic provider (such as `ai-studio/*`) that has no catalog binding
/// in `registry`, unless the entry is tombstoned, globally excluded, or no
/// account can currently serve it.
///
/// `max_context` caps every emitted `contextWindow`, derived or preserved.
pub fn derive_profile_with_generic(
    registry: &Registry,
    existing: &OmoProfile,
    servable: &dyn Fn(&str) -> bool,
    generic_servable: &dyn Fn(&str) -> bool,
    max_context: Option<u64>,
) -> Option<OmoProfile> {
    let cap = |context: u64| max_context.map_or(context, |max| context.min(max));
    if registry.models().is_empty() {
        return None;
    }

    // `remove` is the operator's tombstone list: a model named there must never
    // be re-introduced by derivation. Honouring it also keeps the emitted
    // document valid, since the management validator rejects any id present in
    // both `models` and `remove`.
    let tombstones: BTreeSet<&str> = existing.remove.iter().map(String::as_str).collect();
    let mut models = Vec::new();
    let mut derived = BTreeSet::new();
    for (id, descriptor) in registry.models() {
        if tombstones.contains(id.as_str()) {
            continue;
        }
        let Ok(resolved) = registry.resolve(id.as_str()) else {
            continue;
        };
        if resolved.eligible_bindings.is_empty()
            || !descriptor.metadata.contains_key("context_limit")
            || !servable(id.as_str())
        {
            continue;
        }
        let mut input = vec!["text"];
        if accepts_images(&descriptor.effective_capabilities()) {
            input.push("image");
        }
        let reasoning = descriptor.bindings.keys().any(|provider| {
            matches!(
                descriptor.thinking_capability(provider.as_str()),
                Ok(ThinkingCapability::Supported(_))
            )
        });
        // Presence, not parseability, is the inclusion contract. Keep unknown
        // numeric metadata null rather than silently excluding the model.
        let context = descriptor.metadata["context_limit"]
            .parse::<u64>()
            .ok()
            .map(cap);
        let output = descriptor
            .metadata
            .get("max_output_tokens")
            .and_then(|limit| limit.parse::<u64>().ok());
        let model = json!({
            "id": id.as_str(),
            "name": descriptor.display_name.as_deref().unwrap_or(id.as_str()),
            "contextWindow": context,
            "maxTokens": output,
            "input": input,
            "reasoning": reasoning,
        });
        let mut model = model.as_object().expect("model is an object").clone();
        if let Some(support) = ["codex", "kiro"].into_iter().find_map(|provider| {
            match descriptor.thinking_capability(provider) {
                Ok(ThinkingCapability::Supported(support)) => Some(support),
                _ => None,
            }
        }) {
            model.insert(
                "thinkingLevelMap".into(),
                codex_thinking_level_map(&support),
            );
        }
        models.push(model);
        derived.insert(id.as_str());
    }

    // Preserve curated entries unless the registry can no longer serve them,
    // or no account can reach them. Without the reachability leg a curated id
    // the pool cannot route would be resurrected on every derivation, and the
    // servability filter would only ever affect catalog-derived entries.
    // The embedded catalog is not exhaustive: routable identifiers such as
    // `gpt-6-luna` resolve through the open-provider fallback with no catalog
    // descriptor at all, so "absent from the catalog" must never mean delete.
    // Dropping is reserved for entries the registry actively refuses (globally
    // excluded, or unbound with no open provider left to serve them).
    //
    // A preserved entry keeps its curated fields, except that image input the
    // catalog promises is added. Otherwise a curated text-only entry stays
    // text-only forever, and the client strips every image sent to a model
    // that can see.
    models.extend(existing.models.iter().filter_map(|model| {
        let id = model.get("id").and_then(Value::as_str)?;
        if derived.contains(id) || tombstones.contains(id) || !servable(id) {
            return None;
        }
        let resolved = match registry.resolve(id) {
            Ok(resolved) => Some(resolved),
            Err(mahoquot_registry::RegistryError::ModelExcluded { .. }) => return None,
            Err(_) if generic_servable(id) => None,
            Err(_) => return None,
        };
        let mut model = model.clone();
        if let Some(context) = model.get("contextWindow").and_then(Value::as_u64) {
            model.insert("contextWindow".into(), json!(cap(context)));
        }
        if let Some(resolved) = resolved {
            if accepts_images(&resolved.effective_capabilities) {
                add_image_input(&mut model);
            }
        }
        Some(model)
    }));
    sort_models(&mut models);
    // Never blank a populated profile. Derivation can legitimately drop every
    // curated entry (all excluded, or no provider left to serve them); writing
    // that empty list would wipe four machines at once, so the last good list
    // stands until the registry can serve something again.
    if models.is_empty() && !existing.models.is_empty() {
        return None;
    }
    let mut previous = existing.models.clone();
    sort_models(&mut previous);
    // JSON value equality compares object contents independent of key order,
    // including nested opaque fields on entries preserved verbatim.
    if Value::from(models.clone()) == Value::from(previous) {
        return None;
    }

    Some(OmoProfile {
        revision: existing.revision + 1,
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must be after the Unix epoch")
            .as_secs(),
        compat: existing.compat.clone(),
        models,
        remove: existing.remove.clone(),
    })
}

/// The client's effort picker for a Codex-bound model. Codex forwards the
/// requested effort verbatim and the upstream answers 400 for any level the
/// model does not list, so the client must only offer the declared ones: a
/// declared level maps to itself, every other level is `null` (hidden), and
/// `off` maps to `none` only where thinking can be turned off. Without the
/// map the client guesses levels from the model id.
fn codex_thinking_level_map(support: &ThinkingSupport) -> Value {
    let mut map = Map::new();
    let off = support.zero_allowed.then(|| json!("none"));
    map.insert("off".into(), off.unwrap_or(Value::Null));
    for level in ["minimal", "low", "medium", "high", "xhigh", "max"] {
        let declared = support.levels.iter().any(|known| known == level);
        map.insert(
            level.into(),
            if declared { json!(level) } else { Value::Null },
        );
    }
    Value::Object(map)
}

fn accepts_images(capabilities: &BTreeSet<ModelCapability>) -> bool {
    capabilities.contains(&ModelCapability::Vision)
        || capabilities.contains(&ModelCapability::Image)
}

fn add_image_input(model: &mut Map<String, Value>) {
    let input = model.entry("input").or_insert_with(|| json!(["text"]));
    match input.as_array_mut() {
        Some(input) if input.iter().any(|kind| kind == "image") => {}
        Some(input) => input.push(json!("image")),
        None => *input = json!(["text", "image"]),
    }
}

fn sort_models(models: &mut [Map<String, Value>]) {
    models.sort_by(|a, b| {
        a.get("id")
            .and_then(Value::as_str)
            .cmp(&b.get("id").and_then(Value::as_str))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mahoquot_registry::{
        CatalogSource, CatalogVersion, ModelDescriptor, ModelExclusionRule, ModelId,
        ProviderBinding, ProviderId, ProviderPolicy,
    };

    fn model(id: &str, metadata: bool, eligible: bool) -> ModelDescriptor {
        let mut model = ModelDescriptor::new(ModelId::new(id).unwrap(), "test")
            .with_capabilities([ModelCapability::Chat]);
        if metadata {
            model
                .metadata
                .insert("context_limit".into(), "200000".into());
        }
        if eligible {
            model = model.with_binding(ProviderBinding::new(
                ProviderId::new("test").unwrap(),
                ProviderPolicy::Closed,
                CatalogSource::EmbeddedFallback,
            ));
        }
        model
    }

    fn registry(models: Vec<ModelDescriptor>) -> Registry {
        Registry {
            version: CatalogVersion::new(1),
            source: CatalogSource::EmbeddedFallback,
            models: models
                .into_iter()
                .map(|model| (model.id.clone(), model))
                .collect(),
            providers: Default::default(),
            aliases: Default::default(),
            exclusions: Default::default(),
        }
    }

    /// Registry variant with one open provider, so identifiers absent from the
    /// catalog resolve through the open-provider fallback (production shape).
    fn registry_with_open_provider(models: Vec<ModelDescriptor>) -> Registry {
        let mut registry = registry(models);
        registry.providers.insert(
            ProviderId::new("open-provider").unwrap(),
            ProviderPolicy::Open,
        );
        registry
    }

    fn entry(id: &str) -> Map<String, Value> {
        json!({"id": id, "name": "Manual", "custom": {"keep": [1, 2]}})
            .as_object()
            .unwrap()
            .clone()
    }

    fn all_servable(_model: &str) -> bool {
        true
    }

    #[test]
    fn unservable_models_are_never_advertised() {
        let registry = registry(vec![
            model("reachable", true, true),
            model("orphaned", true, true),
        ]);
        let servable = |id: &str| id == "reachable";
        let result = derive_profile(&registry, &OmoProfile::default(), &servable).unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["reachable"],
            "a catalog entry no account can serve must not reach the client"
        );
    }

    #[test]
    fn curated_entries_no_account_can_serve_are_dropped() {
        let mut existing = OmoProfile::default();
        for id in ["curated-reachable", "curated-orphaned"] {
            existing
                .models
                .push(json!({"id": id, "name": id}).as_object().unwrap().clone());
        }
        let mut registry = registry(vec![model("kept", true, true)]);
        for id in ["curated-reachable", "curated-orphaned"] {
            registry
                .models
                .insert(ModelId::new(id).unwrap(), model(id, true, true));
        }
        let servable = |id: &str| id != "curated-orphaned";
        let result = derive_profile(&registry, &existing, &servable).unwrap();
        let ids: Vec<_> = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"curated-reachable"));
        assert!(
            !ids.contains(&"curated-orphaned"),
            "a curated id the pool cannot route must not be advertised"
        );
    }

    #[test]
    fn only_eligible_metadata_models_are_included() {
        let mut registry = registry(vec![
            model("b", true, true),
            model("a", true, true),
            model("no-metadata", false, true),
            model("no-binding", true, false),
            model("excluded", true, true),
        ]);
        registry.exclusions.insert(ModelExclusionRule {
            model_id: ModelId::new("excluded").unwrap(),
            provider_id: None,
        });
        let result = derive_profile(&registry, &OmoProfile::default(), &all_servable).unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn new_model_without_metadata_is_excluded() {
        assert!(derive_profile(
            &registry(vec![model("new", false, true)]),
            &OmoProfile::default(),
            &all_servable
        )
        .is_none());
    }

    #[test]
    fn existing_model_without_metadata_is_preserved_verbatim() {
        let existing = OmoProfile {
            models: vec![entry("manual")],
            ..Default::default()
        };
        let result = derive_profile(
            &registry(vec![model("manual", false, true), model("new", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        assert_eq!(result.models[0], existing.models[0]);
    }

    #[test]
    fn existing_unresolvable_or_ineligible_models_are_dropped_but_never_all() {
        let existing = OmoProfile {
            models: vec![entry("excluded"), entry("unbound")],
            ..Default::default()
        };
        let mut registry = registry(vec![
            model("excluded", true, true),
            model("unbound", true, false),
        ]);
        registry.exclusions.insert(ModelExclusionRule {
            model_id: ModelId::new("excluded").unwrap(),
            provider_id: None,
        });
        // Both entries are unservable, so the stored list stands untouched
        // rather than collapsing to an empty catalog.
        assert!(derive_profile(&registry, &existing, &all_servable).is_none());
    }

    #[test]
    fn curated_model_absent_from_catalog_is_preserved() {
        let existing = OmoProfile {
            models: vec![entry("gpt-6-luna")],
            ..Default::default()
        };
        let result = derive_profile(
            &registry_with_open_provider(vec![model("new", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        let ids = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["gpt-6-luna", "new"]);
        assert_eq!(result.models[0], existing.models[0]);
    }

    #[test]
    fn curated_model_refused_by_registry_is_dropped() {
        let existing = OmoProfile {
            models: vec![entry("excluded"), entry("gpt-6-luna")],
            ..Default::default()
        };
        let mut registry =
            registry_with_open_provider(vec![model("new", true, true), model("gone", true, true)]);
        registry.exclusions.insert(ModelExclusionRule {
            model_id: ModelId::new("excluded").unwrap(),
            provider_id: None,
        });
        let result = derive_profile(&registry, &existing, &all_servable).unwrap();
        let ids = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["gone", "gpt-6-luna", "new"]);
    }

    #[test]
    fn an_all_unservable_profile_is_not_wiped() {
        let existing = OmoProfile {
            models: vec![entry("excluded")],
            ..Default::default()
        };
        let mut registry = registry_with_open_provider(vec![model("unready", false, true)]);
        registry.exclusions.insert(ModelExclusionRule {
            model_id: ModelId::new("excluded").unwrap(),
            provider_id: None,
        });
        assert!(derive_profile(&registry, &existing, &all_servable).is_none());
    }

    #[test]
    fn curated_generic_model_survives_when_served_by_generic_provider() {
        let existing = OmoProfile {
            models: vec![
                entry("ai-studio/gemini-helium"),
                entry("ai-studio/excluded"),
                entry("ai-studio/unservable"),
                entry("orphan-unbound"),
            ],
            ..Default::default()
        };
        let mut registry = registry(vec![model("ready", true, true)]);
        registry.exclusions.insert(ModelExclusionRule {
            model_id: ModelId::new("ai-studio/excluded").unwrap(),
            provider_id: None,
        });
        let servable = |id: &str| id != "ai-studio/unservable";
        let generic_servable = |id: &str| id.starts_with("ai-studio/");
        let result =
            derive_profile_with_generic(&registry, &existing, &servable, &generic_servable, None)
                .unwrap();
        let ids: Vec<_> = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["ai-studio/gemini-helium", "ready"]);
    }

    #[test]
    fn max_context_caps_derived_and_preserved_windows() {
        let mut large = entry("ai-studio/large");
        large.insert("contextWindow".into(), json!(1_048_576));
        let mut small = entry("ai-studio/small");
        small.insert("contextWindow".into(), json!(128_000));
        let existing = OmoProfile {
            models: vec![large, small],
            ..Default::default()
        };
        let registry = registry(vec![model("ready", true, true)]);
        let generic_servable = |id: &str| id.starts_with("ai-studio/");
        let result = derive_profile_with_generic(
            &registry,
            &existing,
            &all_servable,
            &generic_servable,
            Some(150_000),
        )
        .unwrap();
        let windows: Vec<_> = result
            .models
            .iter()
            .map(|m| (m["id"].as_str().unwrap(), m["contextWindow"].as_u64()))
            .collect();
        assert_eq!(
            windows,
            [
                ("ai-studio/large", Some(150_000)),
                ("ai-studio/small", Some(128_000)),
                ("ready", Some(150_000)),
            ]
        );
        assert!(derive_profile_with_generic(
            &registry,
            &result,
            &all_servable,
            &generic_servable,
            Some(150_000),
        )
        .is_none());
    }

    #[test]
    fn curated_model_without_open_provider_is_dropped() {
        let existing = OmoProfile {
            models: vec![entry("unserved")],
            ..Default::default()
        };
        let result = derive_profile(
            &registry(vec![model("ready", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        let ids = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["ready"]);
    }

    #[test]
    fn empty_registry_does_not_wipe_profile() {
        let existing = OmoProfile {
            models: vec![entry("keep")],
            ..Default::default()
        };
        assert!(derive_profile(&registry(vec![]), &existing, &all_servable).is_none());
        assert!(derive_profile(&registry(vec![]), &OmoProfile::default(), &all_servable).is_none());
    }

    #[test]
    fn second_derivation_and_reordering_do_not_change_revision() {
        let registry = registry(vec![model("b", true, true), model("a", true, true)]);
        let mut first = derive_profile(&registry, &OmoProfile::default(), &all_servable).unwrap();
        assert!(derive_profile(&registry, &first, &all_servable).is_none());
        first.models.reverse();
        assert!(derive_profile(&registry, &first, &all_servable).is_none());
    }

    #[test]
    fn compat_and_remove_are_unchanged() {
        let existing = OmoProfile {
            compat: json!({"sendSessionAffinityHeaders": true, "sessionAffinityFormat": "custom", "supportsReasoningEffort": false, "opaque": {"x": 1}}).as_object().unwrap().clone(),
            remove: vec!["z".into(), "a".into(), "z".into()],
            ..Default::default()
        };
        let result = derive_profile(
            &registry(vec![model("b", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        assert_eq!(result.compat, existing.compat);
        assert_eq!(result.remove, existing.remove);
    }

    #[test]
    fn tombstoned_model_is_never_reintroduced() {
        // `remove` is the operator's tombstone list. Re-adding a tombstoned id
        // would also produce a document the management validator rejects, since
        // an id may not appear in both `models` and `remove`.
        let existing = OmoProfile {
            models: vec![entry("keep")],
            remove: vec!["retired".into()],
            ..Default::default()
        };
        let result = derive_profile(
            &registry_with_open_provider(vec![
                model("retired", true, true),
                model("fresh", true, true),
            ]),
            &existing,
            &all_servable,
        )
        .unwrap();
        let ids = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["fresh", "keep"]);
        assert_eq!(result.remove, existing.remove);
    }

    #[test]
    fn curated_entry_that_is_also_tombstoned_is_dropped() {
        let existing = OmoProfile {
            models: vec![entry("retired")],
            remove: vec!["retired".into()],
            ..Default::default()
        };
        let result = derive_profile(
            &registry_with_open_provider(vec![model("fresh", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        let ids = result
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["fresh"]);
    }

    #[test]
    fn fields_use_descriptor_metadata_and_capabilities() {
        let mut descriptor = model("vision", true, true).with_display_name("Vision");
        descriptor.capabilities.insert(ModelCapability::Vision);
        descriptor
            .metadata
            .insert("thinking.test".into(), r#"{"min":1024,"max":8192}"#.into());
        let result = derive_profile(
            &registry(vec![descriptor]),
            &OmoProfile::default(),
            &all_servable,
        )
        .unwrap();
        assert_eq!(
            json!(result.models[0]),
            json!({"id": "vision", "name": "Vision", "contextWindow": 200000, "maxTokens": null, "input": ["text", "image"], "reasoning": true})
        );
    }

    #[test]
    fn preserved_text_only_entry_gains_image_input_from_vision_catalog() {
        // Without context_limit metadata the model is not derived, so the
        // curated text-only entry is the one that reaches the client; it must
        // still advertise image input while every other field stays as written.
        let mut descriptor = model("claude-sonnet-5-5", false, true);
        descriptor.capabilities.insert(ModelCapability::Vision);
        let mut curated = entry("claude-sonnet-5-5");
        curated.insert("input".into(), json!(["text"]));
        let existing = OmoProfile {
            models: vec![curated.clone(), entry("text-only")],
            ..Default::default()
        };
        let registry = registry(vec![descriptor, model("text-only", false, true)]);
        let result = derive_profile(&registry, &existing, &all_servable).unwrap();
        let mut expected = curated;
        expected.insert("input".into(), json!(["text", "image"]));
        assert_eq!(result.models[0], expected);
        assert_eq!(result.models[1], existing.models[1]);
        assert!(derive_profile(&registry, &result, &all_servable).is_none());
    }

    #[test]
    fn image_generation_capability_also_emits_image_input() {
        let mut descriptor = model("img-gen", true, true);
        descriptor.capabilities.insert(ModelCapability::Image);
        let result = derive_profile(
            &registry(vec![descriptor]),
            &OmoProfile::default(),
            &all_servable,
        )
        .unwrap();
        assert_eq!(result.models[0]["input"], json!(["text", "image"]));
    }

    #[test]
    fn embedded_catalog_emits_image_input_for_vision_models_without_image_generation() {
        let snapshot = mahoquot_registry::embedded_registry_snapshot().unwrap();
        let profile = derive_profile(&snapshot, &OmoProfile::default(), &all_servable).unwrap();
        for id in ["kiro/claude-opus-5.5", "gemini-4-hydrogen-xhigh"] {
            let entry = profile
                .models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing from derived profile"));
            assert_eq!(entry["input"], json!(["text", "image"]), "{id}");
            let resolved = snapshot.resolve(id).unwrap();
            assert!(
                !resolved
                    .effective_capabilities
                    .contains(&ModelCapability::Image),
                "{id} must not gain image generation capability"
            );
        }
    }

    // Vision input is a product promise for the Claude family: every Claude
    // model the catalog can serve must derive as image-capable input. Pinning
    // only the kiro alias let `claude-opus-5` and friends ship text-only, so
    // this walks the whole family instead of naming a few ids.
    #[test]
    fn embedded_catalog_emits_image_input_for_every_claude_model() {
        let snapshot = mahoquot_registry::embedded_registry_snapshot().unwrap();
        let profile = derive_profile(&snapshot, &OmoProfile::default(), &all_servable).unwrap();
        let claude_ids = snapshot
            .models()
            .keys()
            .map(|id| id.as_str())
            .filter(|id| id.to_ascii_lowercase().contains("claude"))
            .collect::<Vec<_>>();
        assert!(
            !claude_ids.is_empty(),
            "embedded catalog must declare the Claude family"
        );
        let mut wrong = Vec::new();
        for id in claude_ids {
            let Some(entry) = profile.models.iter().find(|m| m["id"] == id) else {
                wrong.push(format!("{id}: missing from derived profile"));
                continue;
            };
            if entry["input"] != json!(["text", "image"]) {
                wrong.push(format!("{id}: input {}", entry["input"]));
            }
            // Vision input must never be encoded as the image *generation*
            // capability: clients use that flag to expose a generation surface.
            if snapshot
                .resolve(id)
                .unwrap()
                .effective_capabilities
                .contains(&ModelCapability::Image)
            {
                wrong.push(format!("{id}: gained image generation capability"));
            }
        }
        assert!(
            wrong.is_empty(),
            "Claude models must derive vision input:\n{}",
            wrong.join("\n")
        );
    }

    #[test]
    fn output_limit_metadata_becomes_max_tokens() {
        // A catalog-supplied ceiling must reach the client verbatim: the client
        // otherwise applies its own default and truncates long answers there.
        let mut descriptor = model("neon", true, true);
        descriptor
            .metadata
            .insert("max_output_tokens".into(), "65536".into());
        let result = derive_profile(
            &registry(vec![descriptor]),
            &OmoProfile::default(),
            &all_servable,
        )
        .unwrap();
        assert_eq!(result.models[0]["maxTokens"], json!(65536));
        assert_eq!(result.models[0]["contextWindow"], json!(200000));
    }

    #[test]
    fn absent_or_unparsable_output_limit_stays_null() {
        let mut unparsable = model("a", true, true);
        unparsable
            .metadata
            .insert("max_output_tokens".into(), "unknown".into());
        let mut empty = model("b", true, true);
        empty
            .metadata
            .insert("max_output_tokens".into(), String::new());
        let result = derive_profile(
            &registry(vec![unparsable, empty]),
            &OmoProfile::default(),
            &all_servable,
        )
        .unwrap();
        for model in result.models {
            assert_eq!(model["maxTokens"], Value::Null);
        }
    }

    #[test]
    fn unknown_and_unsupported_thinking_are_not_reasoning() {
        let mut unsupported = model("unsupported", true, true);
        unsupported
            .metadata
            .insert("thinking.test".into(), "null".into());
        let result = derive_profile(
            &registry(vec![unsupported, model("unknown", true, true)]),
            &OmoProfile::default(),
            &all_servable,
        )
        .unwrap();
        for model in result.models {
            assert_eq!(model["reasoning"], false);
            assert_eq!(model["input"], json!(["text"]));
            assert_eq!(model["name"], model["id"]);
        }
    }

    // The client hides a level mapped to null; offering one the upstream does
    // not list ends the turn with a 400, so each Codex model's picker must
    // show exactly the levels its catalog entry declares.
    #[test]
    fn embedded_codex_models_offer_only_their_declared_effort_levels() {
        let snapshot = mahoquot_registry::embedded_registry_snapshot().unwrap();
        let profile = derive_profile(&snapshot, &OmoProfile::default(), &all_servable).unwrap();
        let map = |id: &str| {
            let entry = profile
                .models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing from derived profile"));
            assert_eq!(entry["reasoning"], true, "{id}");
            entry["thinkingLevelMap"].clone()
        };
        assert_eq!(
            map("gpt-6.3-astra"),
            json!({"off": null, "minimal": null, "low": "low", "medium": "medium",
                "high": "high", "xhigh": "xhigh", "max": "max"})
        );
        assert_eq!(
            map("gpt-5.6-sol"),
            json!({"off": "none", "minimal": null, "low": "low", "medium": "medium",
                "high": "high", "xhigh": "xhigh", "max": "max"})
        );
        assert_eq!(map("gpt-5.5")["max"], Value::Null);
        let image = profile
            .models
            .iter()
            .find(|m| m["id"] == "gpt-image-2")
            .unwrap();
        assert_eq!(image["reasoning"], false);
        assert!(image.get("thinkingLevelMap").is_none());

        let kiro_kimi = profile
            .models
            .iter()
            .find(|m| m["id"] == "kiro/kimi-k3")
            .expect("kiro/kimi-k3 missing from derived profile");
        assert_eq!(kiro_kimi["reasoning"], true);
        assert_eq!(kiro_kimi["contextWindow"], json!(400_000));
        assert_eq!(kiro_kimi["maxTokens"], json!(64_000));
        assert_eq!(kiro_kimi["input"], json!(["text", "image"]));
        assert_eq!(
            kiro_kimi["thinkingLevelMap"],
            json!({"off": null, "minimal": null, "low": "low", "medium": null,
                "high": "high", "xhigh": null, "max": "max"})
        );
    }

    #[test]
    fn changed_profile_increments_revision_and_updates_timestamp() {
        let existing = OmoProfile {
            revision: 19,
            updated_at: 1,
            ..Default::default()
        };
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let result = derive_profile(
            &registry(vec![model("new", true, true)]),
            &existing,
            &all_servable,
        )
        .unwrap();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(result.revision, 20);
        assert!((before..=after).contains(&result.updated_at));
        assert_eq!(existing.updated_at, 1);
    }
}
