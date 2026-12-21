# Formal Verification Module Coverage Matrix (`mahoquot-proxy`)
- **Total `src/**/*.rs` modules covered**: `93` / `93` (**100%**, `64,135` LOC across 5 crates)
- **Verification Layers**:
  - **Tier 1 (TLA+ Primary + Trace Validation + Kani)**: Distributed concurrency, quota/account scheduling, token refresh races, egress/relay lifecycle, and management auth/scoped-key enforcement.
  - **Tier 2 (TLA+ Secondary — Cache & Catalog Consistency)**: Atomic cache invalidation, LKG fallback, signed envelope verification.
  - **Tier 3 (Code-Level — `cargo-kani` + Unit/Property Tests)**: Protocol adapters (`compat/*`), URL/inbound/config/type parsers, provider adapters, and HTTP/management plumbing.

## Tier 1 (29 modules, 30,279 LOC)
| Module | LOC | Subsystem / Category | Verification Method | Key Properties / Scope |
|---|---:|---|---|---|
| `crates/gateway/src/account.rs` | 2775 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace + Kani | Account pool, cooldown/exhaustion/disabled states, selection & reset |
| `crates/gateway/src/claude_reset_order.rs` | 316 | Tier 1.1: Account & Quota Scheduler | TLA+ + Kani | Deterministic Claude reset-time priority sorting |
| `crates/gateway/src/cline_usage.rs` | 621 | Tier 1.1: Account & Quota Scheduler | Kani / Unit | Cline-specific usage accounting & quota parsing |
| `crates/gateway/src/egress_supervisor.rs` | 262 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ + Trace | Inflight tracking, supervision, cancellation & leak prevention |
| `crates/gateway/src/management/accounts.rs` | 1152 | Tier 1.1: Account & Quota Scheduler | TLA+ (admin transitions) | Management endpoints mutating account enable/disable/cooldown |
| `crates/gateway/src/management/apikeys.rs` | 214 | Tier 1.4: Management Auth & Scoped Keys Gate | TLA+ + Trace | API key CRUD, revocation propagation, secret handling |
| `crates/gateway/src/management/creds.rs` | 1914 | Tier 1.2: Token Refresh Concurrency | TLA+ (abstracted) | Credential management, import/export, atomic store updates |
| `crates/gateway/src/management/gate.rs` | 38 | Tier 1.4: Management Auth & Scoped Keys Gate | TLA+ + Trace + Kani | Management API authorization gate & access enforcement |
| `crates/gateway/src/management/oauth.rs` | 3064 | Tier 1.2: Token Refresh Concurrency | TLA+ + Trace | OAuth flow & concurrent refresh/re-auth state transitions |
| `crates/gateway/src/management/scheduler.rs` | 135 | Tier 1.1: Account & Quota Scheduler | TLA+ (policy transitions) | Management endpoints mutating scheduler strategy/state |
| `crates/gateway/src/management/scoped_keys.rs` | 308 | Tier 1.4: Management Auth & Scoped Keys Gate | TLA+ + Trace + Kani | Scoped API key model/endpoint scope matching & revocation |
| `crates/gateway/src/management/store.rs` | 681 | Tier 1.4: Management Auth & Scoped Keys Gate | TLA+ + Trace | Atomic management config/key persistence & reload visibility |
| `crates/gateway/src/management/warmup.rs` | 76 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ (trigger) | Management trigger/status for warmup supervisor |
| `crates/gateway/src/monitor.rs` | 451 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ (health probe) | Background health monitor updating account availability |
| `crates/gateway/src/proxy_policy.rs` | 487 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ + Kani | Proxy routing/egress policy decisions and fallback rules |
| `crates/gateway/src/quota.rs` | 1544 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace + Kani | Quota snapshots, exhaustion detection, window budgets, reset ordering |
| `crates/gateway/src/realtime.rs` | 178 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ (stream lifecycle) | WebSocket/realtime relay lifecycle & teardown |
| `crates/gateway/src/relay.rs` | 5691 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ + Trace | Upstream relay loop, retry/failover bounds, stream lifecycle |
| `crates/gateway/src/runtime_state.rs` | 913 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace | Shared runtime state, account health/inflight/cooldown transitions |
| `crates/gateway/src/scheduler/algorithm.rs` | 203 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace + Kani | Core scheduling algorithm, tie-breaking, eligibility filtering |
| `crates/gateway/src/scheduler/mod.rs` | 610 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace | Scheduler orchestration, policy selection, runtime integration |
| `crates/gateway/src/state.rs` | 1535 | Tier 1.1: Account & Quota Scheduler | TLA+ (shared state) + Integration | Gateway AppState aggregating pool, scheduler, store, and registry |
| `crates/gateway/src/usage.rs` | 3932 | Tier 1.1: Account & Quota Scheduler | TLA+ (abstracted) + Unit | Usage accounting & token/quota deduction feeding scheduler |
| `crates/gateway/src/warmup.rs` | 1483 | Tier 1.3: Egress Supervisor & Relay Lifecycle | TLA+ + Trace | Account warmup lifecycle, concurrency caps, termination |
| `crates/providers/src/account.rs` | 160 | Tier 1.2: Token Refresh Concurrency | TLA+ (data model) + Kani | Provider account credential representation & identity |
| `crates/providers/src/credential_file.rs` | 179 | Tier 1.2: Token Refresh Concurrency | TLA+ + Trace | Atomic credential file write/rename & lost-update prevention |
| `crates/providers/src/refresh.rs` | 167 | Tier 1.2: Token Refresh Concurrency | TLA+ + Trace + Kani | Refresh coordination, expiry windows, single-flight/dedup logic |
| `crates/providers/src/refresh_exec.rs` | 587 | Tier 1.2: Token Refresh Concurrency | TLA+ + Trace | Async refresh execution, retry/error handling, token update |
| `crates/router/src/lib.rs` | 603 | Tier 1.1: Account & Quota Scheduler | TLA+ + Trace + Kani | Pure routing/selection state machine (RR/weighted/health-aware) |

## Tier 2 (10 modules, 6,078 LOC)
| Module | LOC | Subsystem / Category | Verification Method | Key Properties / Scope |
|---|---:|---|---|---|
| `crates/gateway/src/capability.rs` | 305 | Tier 2: Registry Cache Consistency | Kani / Unit | Model capability resolution from registry snapshot |
| `crates/gateway/src/devin_catalog.rs` | 718 | Tier 2: Registry Cache Consistency | TLA+ (cached catalog) + Unit | Devin dynamic catalog cache & LKG recovery |
| `crates/gateway/src/management/registry.rs` | 576 | Tier 2: Registry Cache Consistency | TLA+ (reload trigger) | Management endpoints triggering registry refresh/override |
| `crates/gateway/src/models_route.rs` | 1269 | Tier 2: Registry Cache Consistency | TLA+ (reader view) | Read-only `/v1/models` snapshot view over registry cache |
| `crates/gateway/src/registry/cache.rs` | 225 | Tier 2: Registry Cache Consistency | TLA+ + Unit | Model registry cache, atomic swap, invalidation/reload |
| `crates/gateway/src/registry/error.rs` | 30 | Tier 2: Registry Cache Consistency | TLA+ (error states) | Registry error taxonomy driving fallback transitions |
| `crates/gateway/src/registry/manager.rs` | 843 | Tier 2: Registry Cache Consistency | TLA+ + Unit | Catalog fetch, LKG fallback, atomic publication lifecycle |
| `crates/gateway/src/registry/mod.rs` | 15 | Tier 2: Registry Cache Consistency | TLA+ (module boundary) | Registry module wiring |
| `crates/registry/src/envelope.rs` | 398 | Tier 2: Registry Cache Consistency | TLA+ + Kani | Signed catalog envelope verification & version monotonicity |
| `crates/registry/src/lib.rs` | 1699 | Tier 2: Registry Cache Consistency | TLA+ (catalog model) + Kani | Core model registry resolution & domain authority |

## Tier 3 (54 modules, 27,778 LOC)
| Module | LOC | Subsystem / Category | Verification Method | Key Properties / Scope |
|---|---:|---|---|---|
| `crates/gateway/src/compat/claude.rs` | 1853 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/cursor.rs` | 733 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/cursor_proto.rs` | 405 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/devin.rs` | 851 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/devin_proto.rs` | 319 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/events.rs` | 419 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/gemini.rs` | 2145 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/kiro.rs` | 775 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/mimo.rs` | 78 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/mod.rs` | 1076 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/render.rs` | 872 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/request.rs` | 296 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/responses.rs` | 1110 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/signature_ledger/mod.rs` | 334 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/signature_ledger/persist.rs` | 53 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/signature_ledger/store.rs` | 195 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/signature_ledger/tests.rs` | 356 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/tool_schema.rs` | 398 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/compat/zcode.rs` | 272 | Tier 3: Code-Level Verification (compat/*) | Kani + Proptest/Unit | Protocol request/response/SSE/schema conversion & panic-freedom |
| `crates/gateway/src/config.rs` | 231 | Tier 3: Code-Level Verification | Kani + Unit | Config parsing, defaults, bounds validation |
| `crates/gateway/src/cp_routes.rs` | 1094 | Tier 3: Code-Level Verification | Integration / Unit | Control-plane HTTP route dispatch |
| `crates/gateway/src/inbound.rs` | 268 | Tier 3: Code-Level Verification | Kani + Unit | Inbound auth header parsing, request classification |
| `crates/gateway/src/lib.rs` | 32 | Tier 3: Code-Level Verification | Module root | Gateway crate module exports |
| `crates/gateway/src/main.rs` | 378 | Tier 3: Code-Level Verification | CLI / Integration | Binary entrypoint & signal handling |
| `crates/gateway/src/management/core.rs` | 399 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/history.rs` | 586 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/lists.rs` | 156 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/mod.rs` | 59 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/observability.rs` | 647 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/plugins.rs` | 136 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/scalar_table.rs` | 282 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/scalars.rs` | 405 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/management/settings.rs` | 1090 | Tier 3: Management CRUD & Plumbing | Unit / Integration | Management API handler/settings/history/observability plumbing |
| `crates/gateway/src/metrics.rs` | 158 | Tier 3: Code-Level Verification | Unit | Prometheus/internal metric counters |
| `crates/gateway/src/plan_captcha.rs` | 273 | Tier 3: Code-Level Verification | Integration | External captcha solver bridge |
| `crates/gateway/src/request_history.rs` | 3087 | Tier 3: Code-Level Verification | Kani / Unit | Bounded ring-buffer request history storage |
| `crates/gateway/src/routes.rs` | 728 | Tier 3: Code-Level Verification | Integration / Unit | Main HTTP router wiring |
| `crates/gateway/src/server.rs` | 20 | Tier 3: Code-Level Verification | Integration | Axum server bootstrap |
| `crates/gateway/src/static_pages.rs` | 54 | Tier 3: Code-Level Verification | Static assets | Embedded static UI page handlers |
| `crates/gateway/src/telemetry.rs` | 556 | Tier 3: Code-Level Verification | Unit | Tracing subscriber & telemetry helpers |
| `crates/gateway/src/url.rs` | 209 | Tier 3: Code-Level Verification | Kani + Unit | URL normalization, path joining, SSRF/boundary safety |
| `crates/gateway/src/v1beta.rs` | 205 | Tier 3: Code-Level Verification | Kani / Unit | Gemini v1beta route/path parsing |
| `crates/providers/src/antigravity.rs` | 360 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/claude.rs` | 228 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/codex.rs` | 30 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/cursor.rs` | 179 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/devin.rs` | 562 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/kiro.rs` | 237 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/lib.rs` | 339 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/mimo.rs` | 150 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/vertex.rs` | 282 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/providers/src/zcode.rs` | 1168 | Tier 3: Provider Adapters | Kani (parsers) + Integration | Provider-specific HTTP/token/payload adapter |
| `crates/registry/src/bin/catalog-tool.rs` | 584 | Tier 3: Code-Level Verification | CLI / Unit | Offline catalog signing & inspection CLI |
| `crates/types/src/lib.rs` | 66 | Tier 3: Code-Level Verification | Kani + Unit | Shared domain types, enums, invariants |
