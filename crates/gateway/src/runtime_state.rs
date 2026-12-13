use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use mahoquot_registry::{
    CatalogSource, ModelDescriptor, ModelId, ProviderBinding, ProviderId, ProviderPolicy,
    RegistryError, RegistrySnapshot,
};

use crate::account::{AccountMember, ProviderKind};
use crate::models_route::ModelEntry;

/// Combined immutable composition holding account membership, effective model list,
/// snapshot-scoped permissions, and the catalog registry snapshot at a single monotonic generation.
#[derive(Clone)]
pub struct PoolSnapshot {
    pub generation: u64,
    pub models_created_unix: i64,
    pub members: Vec<Arc<AccountMember>>,
    pub models: Vec<ModelEntry>,
    pub registry: Arc<RegistrySnapshot>,
    pub permissions: Arc<std::collections::HashMap<String, AccountSnapshotPermissions>>,
}

impl std::fmt::Debug for PoolSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let member_ids: Vec<&str> = self.members.iter().map(|m| m.id.as_str()).collect();
        f.debug_struct("PoolSnapshot")
            .field("generation", &self.generation)
            .field("members", &member_ids)
            .field("models", &self.models)
            .field("registry", &self.registry)
            .field("permissions", &self.permissions)
            .finish()
    }
}

/// Snapshot-scoped immutable permissions and credential identity captured at a single generation.
/// This prevents in-flight requests or older snapshot holders from observing mutations in shared
/// member state across credential rotations or catalog refreshes.
#[derive(Clone, PartialEq)]
pub struct AccountSnapshotPermissions {
    pub identity_slug: String,
    pub provider_kind: ProviderKind,
    pub disabled: bool,
    pub access_token: String,
    pub effective_base_url: String,
    pub devin_models: Option<Vec<String>>,
    pub devin_discovered: Option<Vec<crate::devin_catalog::DiscoveredDevinModel>>,
    pub antigravity_models:
        Option<std::collections::BTreeMap<String, crate::usage::ModelAvailability>>,
    pub unsupported_models: Vec<String>,
}

impl std::fmt::Debug for AccountSnapshotPermissions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSnapshotPermissions")
            .field("identity_slug", &self.identity_slug)
            .field("provider_kind", &self.provider_kind)
            .field("disabled", &self.disabled)
            .field("access_token", &"[REDACTED]")
            .field("effective_base_url", &self.effective_base_url)
            .field("devin_models", &self.devin_models)
            .field("devin_discovered", &self.devin_discovered)
            .field("antigravity_models", &self.antigravity_models)
            .field("unsupported_models", &self.unsupported_models)
            .finish()
    }
}

impl AccountSnapshotPermissions {
    pub fn supports_devin_model(&self, requested: &str, canonical: &str, upstream: &str) -> bool {
        if self.provider_kind != ProviderKind::Devin || self.disabled {
            return false;
        }
        if self
            .unsupported_models
            .iter()
            .any(|m| m == requested || m == canonical || m == upstream)
        {
            return false;
        }
        match &self.devin_models {
            Some(models) => models.iter().any(|m| {
                m == requested
                    || m == canonical
                    || m == upstream
                    || m.strip_prefix("devin/").unwrap_or(m) == upstream
            }),
            None => false,
        }
    }

    pub fn supports_antigravity_model(
        &self,
        requested: &str,
        canonical: &str,
        upstream: &str,
    ) -> bool {
        if self.provider_kind != ProviderKind::Antigravity || self.disabled {
            return false;
        }
        if self
            .unsupported_models
            .iter()
            .any(|m| m == requested || m == canonical || m == upstream)
        {
            return false;
        }
        match &self.antigravity_models {
            Some(discovered) => discovered.get(upstream).and_then(|m| m.available) == Some(true),
            None => mahoquot_providers::is_antigravity_model(upstream),
        }
    }

    pub fn devin_model_supports_vision(&self, model: &str) -> bool {
        if self.provider_kind != ProviderKind::Devin || self.disabled {
            return false;
        }
        let Some(ref discovered) = self.devin_discovered else {
            return false;
        };
        discovered
            .iter()
            .any(|m| (m.public_id == model || m.model_uid == model) && m.supports_images)
    }
}

pub type RuntimeComposition = PoolSnapshot;

impl PoolSnapshot {
    pub fn new(
        generation: u64,
        members: Vec<Arc<AccountMember>>,
        models: Vec<ModelEntry>,
        registry: Arc<RegistrySnapshot>,
    ) -> Self {
        Self::new_with_created(generation, members, models, registry, 0)
    }

    pub fn new_with_created(
        generation: u64,
        members: Vec<Arc<AccountMember>>,
        models: Vec<ModelEntry>,
        registry: Arc<RegistrySnapshot>,
        models_created_unix: i64,
    ) -> Self {
        let mut permissions = std::collections::HashMap::with_capacity(members.len());
        for m in &members {
            let access_token = m.access_token();
            let effective_base_url = m.effective_base_url();
            let disabled = m.is_manually_disabled();
            let unsupported = m
                .unsupported_models
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let devin_models = m.devin_models();
            let devin_discovered = m.devin_discovered_models();
            let antigravity_models = m.antigravity_discovered_models();
            permissions.insert(
                m.id.clone(),
                AccountSnapshotPermissions {
                    identity_slug: m.id.clone(),
                    provider_kind: m.kind(),
                    disabled,
                    access_token,
                    effective_base_url,
                    devin_models,
                    devin_discovered,
                    antigravity_models,
                    unsupported_models: unsupported,
                },
            );
        }

        Self {
            generation,
            models_created_unix,
            members,
            models,
            registry,
            permissions: Arc::new(permissions),
        }
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline]
    pub fn members(&self) -> &[Arc<AccountMember>] {
        &self.members
    }

    #[inline]
    pub fn models(&self) -> &[ModelEntry] {
        &self.models
    }

    #[inline]
    pub fn registry(&self) -> &Arc<RegistrySnapshot> {
        &self.registry
    }

    #[inline]
    pub fn permissions(
        &self,
    ) -> &Arc<std::collections::HashMap<String, AccountSnapshotPermissions>> {
        &self.permissions
    }

    pub fn account_permissions(&self, id: &str) -> Option<&AccountSnapshotPermissions> {
        self.permissions.get(id)
    }

    pub fn devin_account_models(&self, id: &str) -> Option<&[String]> {
        self.permissions
            .get(id)
            .and_then(|p| p.devin_models.as_deref())
    }

    pub fn is_devin_model_eligible(&self, id: &str, model: &str) -> bool {
        let canonical = if model.starts_with("devin/") {
            model.to_string()
        } else {
            format!("devin/{model}")
        };
        let upstream = model.strip_prefix("devin/").unwrap_or(model);
        self.permissions
            .get(id)
            .is_some_and(|p| p.supports_devin_model(model, &canonical, upstream))
    }

    pub fn devin_model_supports_vision(&self, id: &str, model: &str) -> bool {
        self.permissions
            .get(id)
            .is_some_and(|p| p.devin_model_supports_vision(model))
    }

    pub fn devin_credential_revision(&self, id: &str) -> Option<&str> {
        self.permissions.get(id).map(|p| p.access_token.as_str())
    }

    pub fn devin_effective_base_url(&self, id: &str) -> Option<&str> {
        self.permissions
            .get(id)
            .map(|p| p.effective_base_url.as_str())
    }

    pub fn is_antigravity_model_eligible(&self, id: &str, model: &str) -> bool {
        let stripped = model.strip_prefix("antigravity/").unwrap_or(model);
        self.permissions
            .get(id)
            .is_some_and(|p| p.supports_antigravity_model(model, stripped, stripped))
    }

    pub fn find_member(&self, id: &str) -> Option<Arc<AccountMember>> {
        self.members.iter().find(|m| m.id == id).cloned()
    }

    pub fn routable_accounts_for_model(&self, model: &str) -> Vec<Arc<AccountMember>> {
        let (prefix, _) = crate::relay::parse_model_prefix(model);
        let Ok(resolved) = crate::relay::resolve_model(self, model) else {
            return Vec::new();
        };
        let canonical = resolved.canonical_id.as_str();
        self.members
            .iter()
            .filter(|m| {
                if !m.permits_claude_lane(canonical) {
                    return false;
                }
                let kind = m.kind();
                match prefix {
                    Some(crate::relay::ModelPrefix::Anthropic)
                        if kind != ProviderKind::Claude || m.is_nekos_relay() =>
                    {
                        return false;
                    }
                    Some(crate::relay::ModelPrefix::Nekos)
                        if kind != ProviderKind::Claude || !m.is_nekos_relay() =>
                    {
                        return false;
                    }
                    None if kind == ProviderKind::Claude && m.is_nekos_relay() => {
                        return false;
                    }
                    _ => {}
                }
                let Ok(member_provider_id) = ProviderId::canonical(m.provider_name()) else {
                    return false;
                };
                resolved.eligible_bindings.iter().any(|binding| {
                    if member_provider_id != binding.provider_id {
                        return false;
                    }
                    let upstream = binding.effective_upstream_id(&resolved.canonical_id);

                    {
                        let unsupported = m
                            .unsupported_models
                            .read()
                            .unwrap_or_else(|p| p.into_inner());
                        if unsupported
                            .iter()
                            .any(|id| id == model || id == canonical || id == upstream)
                        {
                            return false;
                        }
                    }

                    if let Some(perm) = self.permissions.get(&m.id) {
                        if perm.disabled {
                            return false;
                        }
                        if perm.provider_kind == ProviderKind::Devin {
                            return perm.supports_devin_model(model, canonical, upstream);
                        }
                        if perm.provider_kind == ProviderKind::Antigravity {
                            if perm.antigravity_models.is_none() {
                                return binding.source != CatalogSource::Discovered;
                            }
                            return perm.supports_antigravity_model(model, canonical, upstream);
                        }
                    } else if kind == ProviderKind::Devin {
                        return m.supports_devin_model(model, canonical, upstream);
                    } else if kind == ProviderKind::Antigravity {
                        return m.supports_antigravity_model(model)
                            || m.supports_antigravity_model(canonical)
                            || m.supports_antigravity_model(upstream);
                    }

                    m.generic_supports_any_model(&[model, canonical, upstream])
                })
            })
            .cloned()
            .collect()
    }
}

fn registry_with_account_contributions(
    members: &[Arc<AccountMember>],
    registry: &RegistrySnapshot,
) -> Result<RegistrySnapshot, RegistryError> {
    let mut effective = registry.clone();
    effective.models.retain(|_, descriptor| {
        let discovered = descriptor
            .bindings
            .get(&ProviderId::antigravity())
            .is_some_and(|binding| binding.source == CatalogSource::Discovered);
        if discovered {
            descriptor.bindings.remove(&ProviderId::antigravity());
        }
        !discovered || !descriptor.bindings.is_empty()
    });
    for member in members {
        let Some((provider_name, models)) = member.generic_models() else {
            continue;
        };
        // An empty generic list historically meant "open", but the unified
        // registry only permits explicit Open policy. Account-declared IDs are
        // authoritative discovered bindings; empty declarations contribute no
        // catch-all binding.
        if models.is_empty() {
            continue;
        }
        let provider_id = ProviderId::canonical(provider_name)?;
        if member.is_claude_api_key() {
            for model in &models {
                let Some(upstream) = model.strip_suffix("-api") else {
                    continue;
                };
                let model_id = ModelId::new(model)?;
                let descriptor = effective
                    .models
                    .entry(model_id.clone())
                    .or_insert_with(|| ModelDescriptor::new(model_id, "anthropic"));
                descriptor.bindings.insert(
                    provider_id.clone(),
                    ProviderBinding::new(
                        provider_id.clone(),
                        ProviderPolicy::Closed,
                        CatalogSource::Discovered,
                    )
                    .with_upstream_id(upstream),
                );
            }
            continue;
        }
        match effective.providers.get(&provider_id) {
            Some(ProviderPolicy::Closed) => {
                // A closed provider owns its catalog models: an account's model
                // list cannot extend them. Skip unclaimed ids with a warning
                // instead of failing the whole composition — one stale
                // declaration must not unload every other provider from the
                // pool. Authorized models are already bound in the catalog, so
                // nothing needs to be added here.
                for model in &models {
                    let model_id = match ModelId::new(model) {
                        Ok(model_id) => model_id,
                        Err(err) => {
                            tracing::warn!(
                                provider = %provider_id,
                                model = %model,
                                "skipping unparseable generic model declaration: {err}"
                            );
                            continue;
                        }
                    };
                    let is_authorized = effective
                        .models
                        .get(&model_id)
                        .is_some_and(|desc| desc.bindings.contains_key(&provider_id));
                    if !is_authorized {
                        tracing::warn!(
                            provider = %provider_id,
                            model = %model_id,
                            "generic declaration ignored: the model belongs to a closed provider"
                        );
                    }
                }
                continue;
            }
            Some(_) => {}
            None => {
                effective
                    .providers
                    .insert(provider_id.clone(), ProviderPolicy::Discovered);
            }
        }
        for model in &models {
            let model_id = ModelId::new(model)?;
            let descriptor = effective
                .models
                .entry(model_id.clone())
                .or_insert_with(|| ModelDescriptor::new(model_id.clone(), provider_id.as_str()));
            descriptor
                .bindings
                .entry(provider_id.clone())
                .or_insert_with(|| {
                    ProviderBinding::new(
                        provider_id.clone(),
                        ProviderPolicy::Discovered,
                        CatalogSource::Discovered,
                    )
                });
        }
    }
    for member in members {
        if member.kind() == ProviderKind::Devin && !member.is_manually_disabled() {
            if let Some(models) = member.devin_discovered_models() {
                if !models.is_empty() {
                    let provider_id = ProviderId::devin();
                    if !effective.providers.contains_key(&provider_id) {
                        effective
                            .providers
                            .insert(provider_id.clone(), ProviderPolicy::Discovered);
                    }
                    for model in &models {
                        let model_id = ModelId::new(&model.public_id)?;
                        let descriptor =
                            effective.models.entry(model_id.clone()).or_insert_with(|| {
                                let mut desc = ModelDescriptor::new(model_id.clone(), "devin");
                                desc.capabilities
                                    .insert(mahoquot_registry::ModelCapability::Chat);
                                desc.capabilities
                                    .insert(mahoquot_registry::ModelCapability::Tools);
                                desc
                            });
                        descriptor
                            .bindings
                            .entry(provider_id.clone())
                            .or_insert_with(|| {
                                ProviderBinding::new(
                                    provider_id.clone(),
                                    ProviderPolicy::Discovered,
                                    CatalogSource::Discovered,
                                )
                                .with_upstream_id(&model.model_uid)
                                .with_capabilities([
                                    mahoquot_registry::ModelCapability::Chat,
                                    mahoquot_registry::ModelCapability::Tools,
                                ])
                            });
                    }
                }
            }
        }
    }
    for member in members {
        if member.kind() == ProviderKind::Antigravity && !member.is_manually_disabled() {
            if let Some(models_map) = member.antigravity_discovered_models() {
                if !models_map.is_empty() {
                    let provider_id = ProviderId::antigravity();
                    if !effective.providers.contains_key(&provider_id) {
                        effective
                            .providers
                            .insert(provider_id.clone(), ProviderPolicy::Discovered);
                    }
                    for (model_name, avail) in &models_map {
                        if !avail.available.unwrap_or(true) {
                            continue;
                        }
                        // The usage payload carries per-conversation counters under the
                        // same map; they are not models and must never be published.
                        if crate::usage::is_conversation_id(model_name) {
                            continue;
                        }
                        // Upstream marks variants this account is not entitled to
                        // with a `-disabled` suffix; every request to them is a
                        // 404, so they must not appear in `/v1/models`.
                        if crate::usage::is_disabled_variant_id(model_name) {
                            continue;
                        }
                        let model_id = match ModelId::new(model_name) {
                            Ok(id) => id,
                            Err(err) => {
                                tracing::warn!(model = %model_name, "skipping unparseable antigravity model: {err}");
                                continue;
                            }
                        };
                        let descriptor =
                            effective.models.entry(model_id.clone()).or_insert_with(|| {
                                let mut desc = ModelDescriptor::new(model_id.clone(), "google");
                                desc.capabilities
                                    .insert(mahoquot_registry::ModelCapability::Chat);
                                desc.capabilities
                                    .insert(mahoquot_registry::ModelCapability::Tools);
                                desc
                            });
                        descriptor
                            .bindings
                            .entry(provider_id.clone())
                            .or_insert_with(|| {
                                ProviderBinding::new(
                                    provider_id.clone(),
                                    ProviderPolicy::Discovered,
                                    CatalogSource::Discovered,
                                )
                                .with_capabilities([
                                    mahoquot_registry::ModelCapability::Chat,
                                    mahoquot_registry::ModelCapability::Tools,
                                ])
                                .with_priority(100)
                            });
                    }
                }
            }
        }
    }
    prune_unregistered_bindings(&mut effective);
    effective.validate()?;
    Ok(effective)
}

/// A settings override can bind a model to a provider that no account
/// registers any more (a retired generic id, a deleted account). Such a binding
/// can never route, and failing validation over it would unload the whole pool,
/// so it is dropped with a warning. A model left with no binding goes too,
/// together with the aliases that pointed at it.
fn prune_unregistered_bindings(registry: &mut RegistrySnapshot) {
    let providers = &registry.providers;
    let mut orphaned = Vec::new();
    registry.models.retain(|model_id, descriptor| {
        if descriptor.bindings.is_empty() {
            return true;
        }
        descriptor.bindings.retain(|provider_id, _| {
            let registered = providers.contains_key(provider_id);
            if !registered {
                tracing::warn!(
                    model = %model_id,
                    provider = %provider_id,
                    "dropping model binding to an unregistered provider"
                );
            }
            registered
        });
        if descriptor.bindings.is_empty() {
            orphaned.push(model_id.clone());
            return false;
        }
        true
    });
    if !orphaned.is_empty() {
        registry
            .aliases
            .retain(|_, rule| !orphaned.contains(&rule.target));
    }
}

/// Computes a candidate runtime composition from candidate accounts and registry snapshot.
/// Recomputes the candidate effective model list and ensures domain invariants hold.
pub fn compute_candidate_composition(
    generation: u64,
    members: Vec<Arc<AccountMember>>,
    registry: Arc<RegistrySnapshot>,
    models_env: Option<&str>,
) -> Result<RuntimeComposition, RegistryError> {
    compute_candidate_composition_with_created(
        generation,
        members,
        registry,
        models_env,
        generation as i64,
    )
}

pub fn compute_candidate_composition_with_created(
    generation: u64,
    members: Vec<Arc<AccountMember>>,
    registry: Arc<RegistrySnapshot>,
    models_env: Option<&str>,
    models_created_unix: i64,
) -> Result<RuntimeComposition, RegistryError> {
    let mut effective_registry = registry_with_account_contributions(&members, &registry)?;
    let mut registry_modified = false;

    if let Some(raw) = models_env {
        let has_active_codex = members
            .iter()
            .any(|m| m.kind() == ProviderKind::Codex && !m.is_manually_disabled());
        if has_active_codex {
            for id_str in crate::models_route::model_ids_from_env(Some(raw)) {
                let model_id = ModelId::new(&id_str)?;
                let descriptor = effective_registry
                    .models
                    .entry(model_id.clone())
                    .or_insert_with(|| {
                        registry_modified = true;
                        ModelDescriptor::new(model_id.clone(), "openai")
                    });
                descriptor
                    .bindings
                    .entry(ProviderId::codex())
                    .or_insert_with(|| {
                        registry_modified = true;
                        ProviderBinding::new(
                            ProviderId::codex(),
                            ProviderPolicy::Open,
                            CatalogSource::LocalOverride,
                        )
                        .with_capabilities([mahoquot_registry::ModelCapability::Chat])
                    });
            }
        }
    }

    let base_projected = crate::models_route::project_model_entries(&effective_registry, &members);
    let alias_pairs =
        crate::models_route::prefixed_model_aliases(&base_projected, &members, &effective_registry);
    for (prefixed_id_str, canonical_id_str, _) in &alias_pairs {
        let Ok(alias_id) = ModelId::new(prefixed_id_str) else {
            continue;
        };
        let Ok(target_id) = ModelId::new(canonical_id_str) else {
            continue;
        };
        // Do not add aliases that collide with an existing model id or alias
        if effective_registry.models().contains_key(&alias_id)
            || effective_registry.aliases().contains_key(&alias_id)
        {
            continue;
        }
        let rule = mahoquot_registry::ModelAliasRule {
            alias: alias_id.clone(),
            target: target_id,
            provider_id: None,
        };
        effective_registry.aliases.insert(alias_id, rule);
        registry_modified = true;
    }

    if registry_modified {
        effective_registry.validate()?;
    }
    let registry = Arc::new(effective_registry);

    let models = crate::models_route::expand_prefixed_models(base_projected, &members, &registry);

    Ok(RuntimeComposition::new_with_created(
        generation,
        members,
        models,
        registry,
        models_created_unix,
    ))
}

/// Serializes refresh triggers and coalesces overlapping refresh requests.
/// Readers on the relay path never acquire this coordinator lock.
pub struct RefreshCoordinator {
    mutex: std::sync::Mutex<()>,
    request_seq: AtomicU64,
    completed_seq: AtomicU64,
    published_gen: AtomicU64,
    condvar: std::sync::Condvar,
}

impl Default for RefreshCoordinator {
    fn default() -> Self {
        Self {
            mutex: std::sync::Mutex::new(()),
            request_seq: AtomicU64::new(0),
            completed_seq: AtomicU64::new(0),
            published_gen: AtomicU64::new(0),
            condvar: std::sync::Condvar::new(),
        }
    }
}

impl RefreshCoordinator {
    pub fn coordinate<F>(&self, action: F) -> Result<u64, anyhow::Error>
    where
        F: FnOnce() -> Result<u64, anyhow::Error>,
    {
        let my_req = self.request_seq.fetch_add(1, Ordering::SeqCst) + 1;

        let _lock = self.mutex.lock().unwrap_or_else(|p| p.into_inner());

        let completed = self.completed_seq.load(Ordering::SeqCst);
        if completed >= my_req {
            return Ok(self.published_gen.load(Ordering::SeqCst));
        }

        let target = self.request_seq.load(Ordering::SeqCst);
        match action() {
            Ok(new_gen) => {
                self.published_gen.store(new_gen, Ordering::SeqCst);
                self.completed_seq.store(target, Ordering::SeqCst);
                self.condvar.notify_all();
                Ok(new_gen)
            }
            Err(e) => {
                self.condvar.notify_all();
                Err(e)
            }
        }
    }

    /// Executes a parameterized mutation under the exclusive coordinator lock,
    /// ensuring it is never dropped by sequence coalescing and always executes sequentially.
    pub fn exclusive<F, R>(&self, action: F) -> Result<R, anyhow::Error>
    where
        F: FnOnce() -> Result<R, anyhow::Error>,
    {
        let _lock = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
        action()
    }
}

/// Unified runtime container that pairs account pool membership and model registry state.
/// Holds a single ArcSwap pointer so readers never observe split-brain half-states.
pub struct UnifiedRuntimeState {
    pool: Arc<arc_swap::ArcSwap<RuntimeComposition>>,
    generation_seq: AtomicU64,
    coordinator: Arc<RefreshCoordinator>,
    models_env: Option<String>,
    base_registry: Arc<arc_swap::ArcSwap<RegistrySnapshot>>,
}

pub type RuntimeState = UnifiedRuntimeState;

impl UnifiedRuntimeState {
    pub fn new(initial: RuntimeComposition, models_env: Option<String>) -> Self {
        let generation_seq = AtomicU64::new(initial.generation);
        let base_registry = Arc::new(arc_swap::ArcSwap::from(Arc::clone(&initial.registry)));
        let pool = Arc::new(arc_swap::ArcSwap::from_pointee(initial));
        Self {
            pool,
            generation_seq,
            coordinator: Arc::new(RefreshCoordinator::default()),
            models_env,
            base_registry,
        }
    }

    #[inline]
    pub fn load(&self) -> arc_swap::Guard<Arc<RuntimeComposition>> {
        self.pool.load()
    }

    #[inline]
    pub fn composition(&self) -> Arc<RuntimeComposition> {
        self.pool.load_full()
    }

    #[inline]
    pub fn pool(&self) -> Arc<arc_swap::ArcSwap<RuntimeComposition>> {
        Arc::clone(&self.pool)
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.pool.load().generation
    }

    pub fn publish_candidate(
        &self,
        candidate: RuntimeComposition,
    ) -> Result<Arc<RuntimeComposition>, anyhow::Error> {
        self.coordinator.exclusive(|| {
            candidate.registry.validate()?;
            self.base_registry.store(Arc::clone(&candidate.registry));
            let arc_candidate = Arc::new(candidate);
            self.generation_seq
                .store(arc_candidate.generation, Ordering::SeqCst);
            self.pool.store(Arc::clone(&arc_candidate));
            Ok(arc_candidate)
        })
    }

    pub fn update_registry(
        &self,
        next_registry: Arc<RegistrySnapshot>,
    ) -> Result<Arc<RuntimeComposition>, anyhow::Error> {
        let models_created_unix = self.pool.load().models_created_unix;
        self.update_registry_with_created_and_commit(next_registry, models_created_unix, || Ok(()))
    }

    pub(crate) fn update_registry_with_created_and_commit(
        &self,
        next_registry: Arc<RegistrySnapshot>,
        models_created_unix: i64,
        commit: impl FnOnce() -> anyhow::Result<()>,
    ) -> Result<Arc<RuntimeComposition>, anyhow::Error> {
        let models_env = self.models_env.clone();
        let pool = Arc::clone(&self.pool);
        let gen_seq = &self.generation_seq;
        let base_reg = Arc::clone(&self.base_registry);

        self.coordinator.exclusive(|| {
            let next_gen = gen_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let current = pool.load_full();
            let current_members = current.members.clone();
            let candidate = compute_candidate_composition_with_created(
                next_gen,
                current_members,
                Arc::clone(&next_registry),
                models_env.as_deref(),
                models_created_unix,
            )?;
            commit()?;
            base_reg.store(next_registry);
            let arc_candidate = Arc::new(candidate);
            pool.store(Arc::clone(&arc_candidate));
            Ok(arc_candidate)
        })
    }

    pub fn reload_accounts(
        &self,
        new_members: Vec<Arc<AccountMember>>,
    ) -> Result<Arc<RuntimeComposition>, anyhow::Error> {
        let models_env = self.models_env.clone();
        let pool = Arc::clone(&self.pool);
        let gen_seq = &self.generation_seq;
        let base_reg = Arc::clone(&self.base_registry);

        self.coordinator.exclusive(|| {
            let next_gen = gen_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let base = Arc::clone(&base_reg.load());
            let created_unix = pool.load().models_created_unix;
            let candidate = compute_candidate_composition_with_created(
                next_gen,
                new_members,
                base,
                models_env.as_deref(),
                created_unix,
            )?;
            let arc_candidate = Arc::new(candidate);
            pool.store(Arc::clone(&arc_candidate));
            Ok(arc_candidate)
        })
    }

    pub fn trigger_coalesced_refresh(&self) -> Result<Arc<RuntimeComposition>, anyhow::Error> {
        let models_env = self.models_env.clone();
        let pool = Arc::clone(&self.pool);
        let gen_seq = &self.generation_seq;
        let base_reg = Arc::clone(&self.base_registry);

        self.coordinator.coordinate(|| {
            let next_gen = gen_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let current = pool.load_full();
            let current_members = current.members.clone();
            let base = Arc::clone(&base_reg.load());
            let candidate = compute_candidate_composition_with_created(
                next_gen,
                current_members,
                base,
                models_env.as_deref(),
                current.models_created_unix,
            )?;
            pool.store(Arc::new(candidate));
            Ok(next_gen)
        })?;

        Ok(self.composition())
    }

    pub fn publish_devin_member_catalog(
        &self,
        target_id: &str,
        target_revision: &str,
        new_catalog: Arc<crate::devin_catalog::DevinAccountCatalogState>,
        cache: &crate::devin_catalog::DevinDiscoveryCache,
    ) -> Result<Arc<RuntimeComposition>, crate::devin_catalog::DevinDiscoveryError> {
        self.coordinator
            .exclusive(|| {
                let current_snapshot = self.pool.load();
                let member = current_snapshot.find_member(target_id).ok_or_else(|| {
                    anyhow::Error::new(crate::devin_catalog::DevinDiscoveryError::StalePublication)
                })?;

                if member.kind() != ProviderKind::Devin || member.is_manually_disabled() {
                    return Err(anyhow::Error::new(
                        crate::devin_catalog::DevinDiscoveryError::StalePublication,
                    ));
                }

                let current_token = member.access_token();
                let current_base_url = member.effective_base_url();
                let current_rev = crate::devin_catalog::compute_credential_revision(&current_token);
                if current_rev != target_revision {
                    return Err(anyhow::Error::new(
                        crate::devin_catalog::DevinDiscoveryError::StalePublication,
                    ));
                }

                let expected_key = crate::devin_catalog::DevinCacheKey {
                    identity_slug: target_id.to_string(),
                    credential_revision: current_rev,
                    credential_token: current_token,
                    base_url: current_base_url,
                };

                // Full key validation: token, identity, and effective base URL must match
                if new_catalog.key != expected_key {
                    return Err(anyhow::Error::new(
                        crate::devin_catalog::DevinDiscoveryError::StalePublication,
                    ));
                }

                // Monotonicity / out-of-order rejection:
                // Pre-RPC monotonic request sequencing takes strict precedence over completion timestamps.
                // An older in-flight request finishing late has new_catalog.sequence <= existing.sequence
                // and is immediately rejected as StalePublication.
                if let Some(existing) = member.devin_catalog_state() {
                    if existing.key == expected_key {
                        if new_catalog.sequence > 0 && existing.sequence > 0 {
                            if new_catalog.sequence <= existing.sequence {
                                return Err(anyhow::Error::new(
                                    crate::devin_catalog::DevinDiscoveryError::StalePublication,
                                ));
                            }
                        } else if let (Some(existing_ts), Some(new_ts)) =
                            (existing.last_refresh_at, new_catalog.last_refresh_at)
                        {
                            if new_ts < existing_ts {
                                return Err(anyhow::Error::new(
                                    crate::devin_catalog::DevinDiscoveryError::StalePublication,
                                ));
                            }
                        }
                    }
                }

                let new_members: Vec<Arc<AccountMember>> = current_snapshot
                    .members
                    .iter()
                    .map(|m| {
                        if m.id == target_id {
                            Arc::new(m.clone_for_snapshot(Some(Arc::clone(&new_catalog))))
                        } else {
                            Arc::clone(m)
                        }
                    })
                    .collect();

                let next_gen = self.generation_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let base = Arc::clone(&self.base_registry.load());
                let candidate = compute_candidate_composition_with_created(
                    next_gen,
                    new_members,
                    base,
                    self.models_env.as_deref(),
                    current_snapshot.models_created_unix,
                )
                .map_err(|_| {
                    crate::devin_catalog::DevinDiscoveryError::Internal(
                        "failed to compute composition",
                    )
                })?;

                // Deferred publication: cache is only populated AFTER candidate composition succeeds
                cache.insert(new_catalog.key.clone(), Arc::clone(&new_catalog));

                let arc_candidate = Arc::new(candidate);
                self.pool.store(Arc::clone(&arc_candidate));
                Ok(arc_candidate)
            })
            .map_err(|e| {
                if let Some(err) = e.downcast_ref::<crate::devin_catalog::DevinDiscoveryError>() {
                    match err {
                        crate::devin_catalog::DevinDiscoveryError::StalePublication => {
                            crate::devin_catalog::DevinDiscoveryError::StalePublication
                        }
                        _ => crate::devin_catalog::DevinDiscoveryError::Internal(
                            "publication coordinator failed",
                        ),
                    }
                } else {
                    crate::devin_catalog::DevinDiscoveryError::Internal(
                        "publication coordinator failed",
                    )
                }
            })
    }
}

#[cfg(test)]
mod closed_contribution_tests {
    use super::*;
    use crate::account::{AccountMember, GenericAccount, ProviderAccount};

    fn generic_member(provider: &str, models: &[&str]) -> Arc<AccountMember> {
        Arc::new(AccountMember::for_test(ProviderAccount::Generic(
            GenericAccount {
                identity_slug: format!("slug-{provider}"),
                provider: provider.to_string(),
                label: provider.to_string(),
                email: String::new(),
                adapter: "openai-chat".to_string(),
                base_url: "http://127.0.0.1:9".to_string(),
                api_key: "fixture".to_string(),
                auth_mode: "key".to_string(),
                refresh_token: String::new(),
                expired: String::new(),
                token_url: String::new(),
                client_id: String::new(),
                project_id: String::new(),
                models: models.iter().map(|m| m.to_string()).collect(),
                static_headers: Default::default(),
                disabled: false,
            },
        )))
    }

    #[test]
    fn a_binding_to_an_unregistered_provider_is_dropped_instead_of_failing() {
        let mut registry = mahoquot_registry::embedded_snapshot().clone();
        let stale = ProviderId::new("claude-api").unwrap();
        let only_stale = ModelId::new("stale-only-model").unwrap();
        let mut descriptor = ModelDescriptor::new(only_stale.clone(), "claude-api");
        descriptor.bindings.insert(
            stale.clone(),
            ProviderBinding::new(
                stale.clone(),
                ProviderPolicy::Closed,
                CatalogSource::LocalOverride,
            ),
        );
        registry.models.insert(only_stale.clone(), descriptor);
        let gemini = ModelId::new("gemini-3-pro").unwrap();
        registry
            .models
            .get_mut(&gemini)
            .expect("embedded gemini model")
            .bindings
            .insert(
                stale.clone(),
                ProviderBinding::new(
                    stale.clone(),
                    ProviderPolicy::Closed,
                    CatalogSource::LocalOverride,
                ),
            );

        let composition = compute_candidate_composition(
            1,
            vec![generic_member("vertex", &["gemini-3-pro"])],
            Arc::new(registry),
            None,
        )
        .expect("a stale binding must not unload the pool");

        let models = composition.registry.models();
        assert!(!models.contains_key(&only_stale));
        let gemini = models.get(&gemini).expect("gemini survives");
        assert!(!gemini.bindings.contains_key(&stale));
        assert!(gemini.bindings.contains_key(&ProviderId::vertex()));
    }

    #[test]
    fn registry_publication_captures_registry_and_created_time_in_one_pool_snapshot() {
        let old_registry = Arc::new(mahoquot_registry::embedded_snapshot().clone());
        let mut next_registry = (*old_registry).clone();
        next_registry.version = mahoquot_registry::CatalogVersion::new(
            next_registry.version.as_u64().saturating_add(1),
        );
        let registry = Arc::new(next_registry);
        let initial = compute_candidate_composition_with_created(
            1,
            Vec::new(),
            Arc::clone(&old_registry),
            None,
            100,
        )
        .expect("initial composition");
        let runtime = UnifiedRuntimeState::new(initial, None);
        let timeout = std::time::Duration::from_secs(5);
        let (committing_tx, committing_rx) = std::sync::mpsc::sync_channel(1);
        let (observed_tx, observed_rx) = std::sync::mpsc::sync_channel(1);
        let reader_runtime = runtime.pool();
        let old_version = old_registry.version();
        let reader = std::thread::spawn(move || {
            committing_rx
                .recv_timeout(timeout)
                .expect("publication reached commit barrier");
            let before = reader_runtime.load_full();
            let old_coherent =
                before.models_created_unix == 100 && before.registry.version() == old_version;
            let _ = observed_tx.send(old_coherent);
        });

        let update_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime
                .update_registry_with_created_and_commit(Arc::clone(&registry), 200, || {
                    let _ = committing_tx.send(());
                    let observed = observed_rx
                        .recv_timeout(timeout)
                        .expect("reader observed pre-publication snapshot");
                    assert!(observed);
                    Ok(())
                })
                .expect("registry publication");
        }));
        let reader_res = reader.join();
        if let Err(panic_payload) = update_res {
            std::panic::resume_unwind(panic_payload);
        }
        reader_res.expect("reader thread completed");

        let published = runtime.composition();
        assert_eq!(published.models_created_unix, 200);
        assert_eq!(published.registry.version(), registry.version());
    }

    #[test]
    fn a_closed_provider_declaration_skips_unclaimed_models_instead_of_failing() {
        let members = vec![generic_member(
            "vertex",
            &["gemini-3-pro", "brand-new-gemini"],
        )];
        let composition = compute_candidate_composition(
            1,
            members,
            std::sync::Arc::new(mahoquot_registry::embedded_snapshot().clone()),
            None,
        )
        .expect("an unauthorized declaration must not unload the pool");

        // The catalog-authorized model keeps its closed binding untouched.
        let gemini = ModelId::new("gemini-3-pro").unwrap();
        assert!(composition
            .registry
            .models()
            .get(&gemini)
            .is_some_and(|desc| desc.bindings.contains_key(&ProviderId::vertex())));

        // The unclaimed declaration is skipped, not fatal.
        assert!(!composition
            .registry
            .models()
            .contains_key(&ModelId::new("brand-new-gemini").unwrap()));

        // The member still advertises the authorized model for routing.
        let entries =
            crate::models_route::project_model_entries(&composition.registry, &composition.members);
        assert!(
            entries.iter().any(|entry| entry.id == "gemini-3-pro"),
            "the authorized model must stay routable after the skip"
        );
        assert!(!entries.iter().any(|entry| entry.id == "brand-new-gemini"));
    }
}
