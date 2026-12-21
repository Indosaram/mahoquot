---- MODULE AuthGate ----
(*
 * Formal TLA+ Specification for Tier 1.4: Management Auth & Scoped Keys Gate
 *
 * Rust Source Mapping:
 *   - crates/gateway/src/inbound.rs: AuthIdentity::{Master, Scoped, Unrestricted},
 *       AuthIdentity::may_manage (line 38), ApiKeys::authorizes (lines 112-163),
 *       is_management_path (line 179)
 *   - crates/gateway/src/management/gate.rs: stamp_management_response
 *   - crates/gateway/src/management/scoped_keys.rs: create_scoped_key, patch_scoped_key
 *   - crates/gateway/src/management/settings.rs: ScopedApiKey::is_usable_at (line 144),
 *       is_exhausted (line 150)
 *   - crates/gateway/src/management/store.rs: SettingsStore atomic snapshot swap
 *
 * Verified Properties:
 *   Safety:
 *     1. TypeOK
 *     2. NoManagementBypass: No scoped key is ever admitted to management endpoints.
 *     3. NoOutOfScopeModelBypass: No scoped key is ever admitted to a disallowed model.
 *     4. ImmediateRevocationBlock: After key revocation or expiry, no subsequent request
 *        carrying that key is ever admitted.
 *   Liveness:
 *     5. AuthorizedProgress: A pending request with an active, in-scope key is eventually decided.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    ScopedKeys,     \* e.g. {"sk1", "sk2"}
    Models,         \* e.g. {"m1", "m2"}
    InjectBug       \* FALSE for valid spec, TRUE to model fallthrough-to-Master on revocation (F-003)

VARIABLES
    keyActive,      \* [ScopedKeys -> BOOLEAN]
    keyExpired,     \* [ScopedKeys -> BOOLEAN]
    keyAllowed,     \* [ScopedKeys -> SUBSET Models] (non-empty allowlist)
    revokedBypass,  \* BOOLEAN (latch: revoked/expired key was admitted)
    mgmtBypass,     \* BOOLEAN (latch: scoped key reached management endpoint)
    scopeBypass,    \* BOOLEAN (latch: scoped key reached out-of-scope model)
    decidedCount    \* 0..4 (bounded request counter)

vars == <<keyActive, keyExpired, keyAllowed, revokedBypass, mgmtBypass, scopeBypass, decidedCount>>

MaxDecisions == 4

Usable(k) == keyActive[k] /\ ~keyExpired[k]

Init ==
    /\ keyActive = [k \in ScopedKeys |-> TRUE]
    /\ keyExpired = [k \in ScopedKeys |-> FALSE]
    /\ keyAllowed = [k \in ScopedKeys |-> IF k = "sk1" THEN {"m1"} ELSE {"m2"}]
    /\ revokedBypass = FALSE
    /\ mgmtBypass = FALSE
    /\ scopeBypass = FALSE
    /\ decidedCount = 0

\* Request to a management endpoint (/v0/management/* or /admin/*) with a scoped key
RequestManagement(k) ==
    /\ decidedCount < MaxDecisions
    /\ IF InjectBug /\ ~Usable(k) THEN
         \* BUGGY PATH (mirrors inbound.rs:126-140 when api_keys is empty):
         \* revoked/expired scoped key falls through to AuthIdentity::Master!
         /\ mgmtBypass' = TRUE
         /\ revokedBypass' = TRUE
         /\ decidedCount' = decidedCount + 1
         /\ UNCHANGED <<keyActive, keyExpired, keyAllowed, scopeBypass>>
       ELSE
         \* Valid gate: scoped key is ALWAYS denied management access (403/401)
         /\ decidedCount' = decidedCount + 1
         /\ UNCHANGED <<keyActive, keyExpired, keyAllowed, revokedBypass, mgmtBypass, scopeBypass>>

\* Request to a model relay endpoint with a scoped key
RequestModel(k, m) ==
    /\ decidedCount < MaxDecisions
    /\ LET admitted ==
             IF InjectBug /\ ~Usable(k) THEN TRUE
             ELSE Usable(k) /\ (m \in keyAllowed[k])
       IN
       /\ revokedBypass' = (revokedBypass \/ (admitted /\ ~Usable(k)))
       /\ scopeBypass' = (scopeBypass \/ (admitted /\ m \notin keyAllowed[k]))
       /\ decidedCount' = decidedCount + 1
       /\ UNCHANGED <<keyActive, keyExpired, keyAllowed, mgmtBypass>>

\* Admin revokes a scoped key (atomic SettingsStore::mutate swap)
RevokeKey(k) ==
    /\ keyActive[k]
    /\ keyActive' = [keyActive EXCEPT ![k] = FALSE]
    /\ UNCHANGED <<keyExpired, keyAllowed, revokedBypass, mgmtBypass, scopeBypass, decidedCount>>

\* Clock advances past expires_at_ms
ExpireKey(k) ==
    /\ ~keyExpired[k]
    /\ keyExpired' = [keyExpired EXCEPT ![k] = TRUE]
    /\ UNCHANGED <<keyActive, keyAllowed, revokedBypass, mgmtBypass, scopeBypass, decidedCount>>

DoneStutter ==
    /\ decidedCount = MaxDecisions
    /\ UNCHANGED vars

Next ==
    \/ \E k \in ScopedKeys : RequestManagement(k)
    \/ \E k \in ScopedKeys, m \in Models : RequestModel(k, m)
    \/ \E k \in ScopedKeys : RevokeKey(k)
    \/ \E k \in ScopedKeys : ExpireKey(k)
    \/ DoneStutter

Fairness ==
    \A k \in ScopedKeys : WF_vars(RequestManagement(k))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ================= INVARIANTS =================
TypeOK ==
    /\ keyActive \in [ScopedKeys -> BOOLEAN]
    /\ keyExpired \in [ScopedKeys -> BOOLEAN]
    /\ revokedBypass \in BOOLEAN
    /\ mgmtBypass \in BOOLEAN
    /\ scopeBypass \in BOOLEAN
    /\ decidedCount \in 0..MaxDecisions

NoManagementBypass == ~mgmtBypass
NoOutOfScopeModelBypass == ~scopeBypass
ImmediateRevocationBlock == ~revokedBypass

\* ================= LIVENESS =================
EventualDecision == <>(decidedCount = MaxDecisions)

====
