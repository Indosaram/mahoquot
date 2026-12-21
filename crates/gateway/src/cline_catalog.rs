use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::management::settings::OmoProfile;
use crate::state::AppState;

const API: &str = "https://api.cline.bot/api/v1";

#[derive(Deserialize)]
struct Recommendations {
    free: Vec<FreeModel>,
}

#[derive(Deserialize)]
struct FreeModel {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Metadata {
    data: Vec<Value>,
}

fn metadata_for<'a>(id: &str, catalog: &'a [Value]) -> Option<&'a Value> {
    if let Some(exact) = catalog.iter().find(|m| m["id"].as_str() == Some(id)) {
        return Some(exact);
    }
    let slug = id
        .rsplit('/')
        .next()?
        .trim_end_matches("-free")
        .trim_end_matches(":free");
    let matches: Vec<_> = catalog
        .iter()
        .filter(|m| {
            m["id"].as_str().is_some_and(|candidate| {
                candidate
                    .rsplit('/')
                    .next()
                    .is_some_and(|part| part.trim_end_matches(":free") == slug)
            })
        })
        .collect();
    if let Some(free) = matches
        .iter()
        .find(|m| m["id"].as_str().is_some_and(|id| id.ends_with(":free")))
    {
        return Some(free);
    }
    if matches.len() == 1 {
        return matches.first().copied();
    }
    let prefix = format!("{}-", id.trim_end_matches("-free"));
    let mut matches = catalog
        .iter()
        .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with(&prefix)));
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first)
    } else {
        None
    }
}

pub async fn fetch_free_models(
    client: &reqwest::Client,
    base: &str,
) -> anyhow::Result<Vec<Map<String, Value>>> {
    let catalog: Recommendations = client
        .get(format!("{base}/ai/cline/recommended-models"))
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let metadata: Metadata = client
        .get(format!("{base}/ai/cline/models"))
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut ids = BTreeSet::new();
    let mut models = Vec::with_capacity(catalog.free.len());
    for entry in catalog.free {
        if entry.id.trim().is_empty() || !ids.insert(entry.id.clone()) {
            bail!("invalid Cline free catalog IDs");
        }
        let mut model = Map::new();
        if let Some(meta) = metadata_for(&entry.id, &metadata.data) {
            if let Some(context) = meta["context_length"].as_u64().filter(|n| *n > 0) {
                model.insert("contextWindow".into(), json!(context));
            }
            if let Some(max) = meta["top_provider"]["max_completion_tokens"]
                .as_u64()
                .filter(|n| *n > 0)
            {
                model.insert("maxTokens".into(), json!(max));
            }
            if let Some(input) = meta["architecture"]["input_modalities"].as_array() {
                model.insert(
                    "input".into(),
                    json!(input
                        .iter()
                        .filter(|v| matches!(v.as_str(), Some("text" | "image")))
                        .collect::<Vec<_>>()),
                );
            }
            if let Some(params) = meta["supported_parameters"].as_array() {
                model.insert(
                    "reasoning".into(),
                    json!(params
                        .iter()
                        .any(|p| matches!(p.as_str(), Some("reasoning" | "include_reasoning")))),
                );
            }
        }
        model.insert(
            "cost".into(),
            json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0}),
        );
        model.insert("id".into(), Value::String(entry.id));
        model.insert("name".into(), Value::String(entry.name));
        models.push(model);
    }
    models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(models)
}

fn merge_profile(
    profile: &mut OmoProfile,
    models: &[Map<String, Value>],
    previous: &BTreeSet<String>,
) -> bool {
    let before = profile.clone();
    let ids: BTreeSet<&str> = models
        .iter()
        .filter_map(|m| m.get("id")?.as_str())
        .collect();
    let tombstones: BTreeSet<&str> = profile.remove.iter().map(String::as_str).collect();
    let mut removed = previous.clone();
    profile.models.retain(|model| {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            return true;
        };
        if id.starts_with("cline-free/") || previous.contains(id) || ids.contains(id) {
            removed.insert(id.to_string());
            false
        } else {
            true
        }
    });
    for model in models {
        let blocked = model
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| tombstones.contains(id));
        if !blocked {
            profile.models.push(model.clone());
        }
    }
    for id in removed {
        if !ids.contains(id.as_str()) && !profile.remove.contains(&id) {
            profile.remove.push(id);
        }
    }
    if profile.models == before.models && profile.remove == before.remove {
        return false;
    }
    profile.revision = profile.revision.saturating_add(1);
    profile.updated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    true
}

/// Project the routable registry into the stored omo profile.
///
/// Runs on the same 300s tick as the Cline catalog so a catalog change reaches
/// every machine without a manual PUT. An empty registry is treated as
/// "temporarily unavailable", never as "delete everything": wiping the profile
/// would empty four machines' model lists at once.
pub async fn derive_into_settings(state: &AppState) {
    let snapshot = state.catalog.current_snapshot();
    if snapshot.models().is_empty() {
        tracing::info!("empty registry, skip omo profile derivation");
        return;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    crate::relay::expire_model_rejections(state, now_ms / 1000);
    // The advertised list must equal the set the relay will actually route to,
    // so it is filtered with the relay's own eligibility predicate: cooldowns
    // and group benches count, and so does an account whose upstream answered
    // that the model does not exist (a catalog entry can outlive it).
    let candidates: BTreeSet<String> = snapshot
        .models()
        .keys()
        .map(|id| id.to_string())
        .chain(
            state
                .settings
                .current()
                .omo_profile
                .as_ref()
                .map(|profile| {
                    profile
                        .models
                        .iter()
                        .filter_map(|model| model.get("id").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
        )
        .collect();
    let pool = state.pool.load();
    let servable: BTreeSet<String> = candidates
        .into_iter()
        .filter(|id| !crate::relay::eligible_account_ids_for_model(state, id, now_ms).is_empty())
        .collect();
    let generic_servable: BTreeSet<String> = servable
        .iter()
        .filter(|id| {
            pool.members.iter().any(|m| {
                m.kind() == crate::account::ProviderKind::Generic
                    && !m.is_manually_disabled()
                    && m.generic_supports_model(id, id)
            })
        })
        .cloned()
        .collect();
    let settings = Arc::clone(&state.settings);
    let outcome = tokio::task::spawn_blocking(move || {
        settings.try_mutate(|settings| {
            let existing = settings.omo_profile.clone().unwrap_or_default();
            let max_context = settings.omo_profile_max_context;
            let servable = |model: &str| servable.contains(model);
            let generic_servable = |model: &str| generic_servable.contains(model);
            match crate::omo_profile_derive::derive_profile_with_generic(
                &snapshot,
                &existing,
                &servable,
                &generic_servable,
                max_context,
            ) {
                Some(next) => {
                    settings.omo_profile = Some(next);
                    Ok(())
                }
                // Refused edit: the stored profile already matches the registry.
                None => Err(()),
            }
        })
    })
    .await;
    match outcome {
        Ok(Ok(Ok(_))) => tracing::info!("omo profile derived from registry"),
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, "derived omo profile rejected by settings validation")
        }
        Ok(Err(())) => {}
        Err(error) => tracing::warn!(%error, "omo profile derivation task failed"),
    }
}

pub async fn refresh(state: Arc<AppState>, base: &str) -> anyhow::Result<()> {
    let members: Vec<_> = state
        .pool
        .load()
        .members
        .iter()
        .filter(|m| m.provider_name() == "cline")
        .cloned()
        .collect();
    if members.is_empty() {
        return Ok(());
    }
    let models = fetch_free_models(&state.http_client(), base).await?;
    let ids: Vec<_> = models
        .iter()
        .filter_map(|m| m.get("id")?.as_str())
        .map(str::to_string)
        .collect();
    let mut previous = BTreeSet::new();
    let mut changed = false;
    for member in members {
        let guard = Arc::clone(&member.refresh_lock).lock_owned().await;
        let ids = ids.clone();
        let (old, updated) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let _guard = guard;
            let mut value: Value = serde_json::from_slice(&std::fs::read(&member.file_path)?)?;
            let old: BTreeSet<String> = value
                .get("cline_free_models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let existing = value
                .get("models")
                .and_then(Value::as_array)
                .context("Cline models must be an array")?;
            let mut next: Vec<Value> = existing
                .iter()
                .filter(|v| {
                    v.as_str().is_some_and(|id| {
                        !id.starts_with("cline-free/")
                            && !old.contains(id)
                            && !ids.iter().any(|new| new == id)
                    })
                })
                .cloned()
                .collect();
            next.extend(ids.iter().map(|id| json!(id)));
            let managed: BTreeSet<_> = old.iter().cloned().chain(ids.iter().cloned()).collect();
            let next = Value::Array(next);
            let managed = json!(managed);
            let updated = value["models"] != next || value["cline_free_models"] != managed;
            if updated {
                value["models"] = next;
                value["cline_free_models"] = managed;
                mahoquot_providers::credential_file::write_credential_atomically(
                    &member.file_path,
                    &serde_json::to_vec_pretty(&value)?,
                )?;
            }
            Ok((old, updated))
        })
        .await??;
        previous.extend(old);
        changed |= updated;
    }
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        if changed {
            state.rescan_pool()?;
        }
        // A refused edit (`Err(())`) means the profile already matches.
        if let Ok(result) = state.settings.try_mutate(|settings| {
            let mut profile = settings.omo_profile.clone().unwrap_or_default();
            if !merge_profile(&mut profile, &models, &previous) {
                return Err(());
            }
            settings.omo_profile = Some(profile);
            Ok(())
        }) {
            result?;
        }
        Ok(())
    })
    .await??;
    Ok(())
}

pub struct ClineCatalogHandle {
    stop: Arc<tokio::sync::Notify>,
    join: tokio::task::JoinHandle<()>,
}

impl ClineCatalogHandle {
    pub async fn shutdown(self) {
        self.stop.notify_one();
        if let Err(error) = self.join.await {
            tracing::warn!(%error, "Cline catalog worker failed during shutdown");
        }
    }
}

pub fn spawn(state: Arc<AppState>) -> ClineCatalogHandle {
    let stop = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&stop);
    let join = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(300));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = signal.notified() => break,
                _ = timer.tick() => {}
            }
            // Registry derivation is a separate projection from the Cline
            // catalog: it must run even when no cline account exists, but it
            // must not ride inside `refresh`, whose contract is to touch only
            // cline-owned entries and leave every other curated model alone.
            derive_into_settings(&state).await;
            if let Err(error) = refresh(Arc::clone(&state), API).await {
                tracing::warn!(%error, "Cline free catalog refresh failed; retaining last successful catalog");
            }
        }
    });
    ClineCatalogHandle { stop, join }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> Map<String, Value> {
        json!({ "id": id }).as_object().expect("object").clone()
    }

    #[test]
    fn tombstoned_model_is_not_readmitted_by_a_catalog_refresh() {
        let mut profile = OmoProfile {
            models: vec![entry("keep-me")],
            remove: vec!["cline-free/dead".to_string()],
            ..Default::default()
        };
        let models = vec![entry("cline-free/dead"), entry("cline-free/alive")];
        merge_profile(&mut profile, &models, &BTreeSet::new());
        let ids: Vec<&str> = profile
            .models
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert!(
            !ids.contains(&"cline-free/dead"),
            "tombstone must survive a refresh"
        );
        assert!(ids.contains(&"cline-free/alive"));
        assert!(profile.remove.iter().any(|id| id == "cline-free/dead"));
    }
}
