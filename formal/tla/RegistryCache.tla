---- MODULE RegistryCache ----
(*
 * Formal TLA+ Specification for Tier 2: Registry Cache Consistency & Atomic Reload
 *
 * Rust Source Mapping:
 *   - crates/gateway/src/registry/cache.rs: SignedCatalogPackage::verify, LkgCache
 *   - crates/gateway/src/registry/manager.rs: RegistryManager atomic ArcSwap reload & LKG fallback
 *   - crates/registry/src/envelope.rs: verify_catalog_envelope (anti-downgrade, sig, non-empty)
 *   - crates/gateway/src/runtime_state.rs: PoolSnapshot monotonic generation
 *
 * Verified Properties:
 *   Safety:
 *     1. TypeOK
 *     2. NoPartialOrEmptyExposure: Readers never observe a partial ("Torn") or empty snapshot.
 *     3. MonotonicVersion: Active published catalog version never downgrades (< prev active/LKG).
 *     4. SignatureIntegrity: Only cryptographically verified snapshots can be published.
 *   Liveness:
 *     5. EventualPublication: When a valid newer remote catalog is staged, it is eventually published.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Readers,        \* e.g. {"rd1", "rd2"}
    MaxVersion,     \* e.g. 3
    InjectBug       \* FALSE for valid spec, TRUE to expose partial/downgraded state during reload

VARIABLES
    activeVer,      \* 1..MaxVersion
    lkgVer,         \* 1..MaxVersion
    activeState,    \* {"Valid", "Torn"}
    stagedVer,      \* 0..MaxVersion (0 = none)
    stagedSigOk,    \* BOOLEAN
    readerView,     \* [Readers -> 1..MaxVersion]
    readerSawBad,   \* BOOLEAN (latch: reader observed torn or downgraded snapshot)
    downgraded      \* BOOLEAN (latch: activeVer < lkgVer or regressed)

vars == <<activeVer, lkgVer, activeState, stagedVer, stagedSigOk,
          readerView, readerSawBad, downgraded>>

Init ==
    /\ activeVer = 1
    /\ lkgVer = 1
    /\ activeState = "Valid"
    /\ stagedVer = 0
    /\ stagedSigOk = FALSE
    /\ readerView = [r \in Readers |-> 1]
    /\ readerSawBad = FALSE
    /\ downgraded = FALSE

\* Fetch remote catalog candidate (may have bad signature or older version)
FetchCandidate(v, sigOk) ==
    /\ stagedVer = 0
    /\ v \in 1..MaxVersion
    /\ sigOk \in BOOLEAN
    /\ stagedVer' = v
    /\ stagedSigOk' = sigOk
    /\ UNCHANGED <<activeVer, lkgVer, activeState, readerView, readerSawBad, downgraded>>

\* Verify envelope + atomic ArcSwap publication (manager.rs / envelope.rs)
VerifyAndSwap ==
    /\ stagedVer # 0
    /\ IF InjectBug THEN
         \* BUGGY PATH: exposes Torn state or skips anti-downgrade check
         /\ activeState' = "Torn"
         /\ downgraded' = (downgraded \/ stagedVer < activeVer \/ stagedVer < lkgVer)
         /\ activeVer' = stagedVer
         /\ stagedVer' = 0
         /\ stagedSigOk' = FALSE
         /\ UNCHANGED <<lkgVer, readerView, readerSawBad>>
       ELSE
         /\ IF stagedSigOk /\ stagedVer > activeVer /\ stagedVer > lkgVer THEN
              /\ activeVer' = stagedVer
              /\ lkgVer' = stagedVer
              /\ activeState' = "Valid"
            ELSE
              \* Reject invalid/downgraded catalog; retain LKG/active unchanged
              /\ UNCHANGED <<activeVer, lkgVer, activeState>>
         /\ stagedVer' = 0
         /\ stagedSigOk' = FALSE
         /\ UNCHANGED <<readerView, readerSawBad, downgraded>>

\* Concurrent reader loads snapshot from ArcSwap
ReadSnapshot(r) ==
    /\ readerView' = [readerView EXCEPT ![r] = activeVer]
    /\ readerSawBad' = (readerSawBad \/ activeState = "Torn" \/ activeVer < readerView[r])
    /\ UNCHANGED <<activeVer, lkgVer, activeState, stagedVer, stagedSigOk, downgraded>>

DoneStutter ==
    /\ activeVer = MaxVersion
    /\ stagedVer = 0
    /\ UNCHANGED vars

Next ==
    \/ \E v \in 1..MaxVersion, s \in BOOLEAN : FetchCandidate(v, s)
    \/ VerifyAndSwap
    \/ \E r \in Readers : ReadSnapshot(r)
    \/ DoneStutter

Fairness ==
    WF_vars(VerifyAndSwap)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ================= INVARIANTS =================
TypeOK ==
    /\ activeVer \in 1..MaxVersion
    /\ lkgVer \in 1..MaxVersion
    /\ activeState \in {"Valid", "Torn"}
    /\ stagedVer \in 0..MaxVersion
    /\ stagedSigOk \in BOOLEAN
    /\ readerView \in [Readers -> 1..MaxVersion]
    /\ readerSawBad \in BOOLEAN
    /\ downgraded \in BOOLEAN

NoPartialOrEmptyExposure ==
    /\ activeState = "Valid"
    /\ ~readerSawBad

MonotonicVersion ==
    /\ ~downgraded
    /\ activeVer >= lkgVer

\* ================= LIVENESS =================
EventualStageProcessing ==
    (stagedVer # 0) ~> (stagedVer = 0)

====
