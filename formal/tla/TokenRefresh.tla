---- MODULE TokenRefresh ----
(*
 * Formal TLA+ Specification for Tier 1.2: Token Refresh Concurrency
 *
 * Rust Source Mapping:
 *   - crates/gateway/src/account.rs: AccountMember::refresh (lines 2232-2317),
 *       refresh_lock: Arc<tokio::sync::Mutex<()>>, double-check (lines 2250-2256)
 *   - crates/providers/src/refresh.rs: build_*_refresh_request, parse_refresh_response
 *   - crates/providers/src/refresh_exec.rs: execute_refresh_spec, apply_refresh_to_file
 *   - crates/providers/src/credential_file.rs: write_credential_atomically (tmp+fsync+rename)
 *
 * Verified Properties:
 *   Safety:
 *     1. TypeOK
 *     2. MutualExclusion: At most 1 worker executes upstream refresh at any time
 *        (prevents thundering herd on the same account).
 *     3. NoLostUpdate: diskVer never regresses (stale token never overwrites newer token).
 *     4. SingleFlightCoalescing: At most 1 IdP call per expiry epoch.
 *     5. AtomicDiskConsistency: memVer <= diskVer <= idpVer always holds.
 *   Liveness:
 *     6. EventualRecovery: When token expires, eventually a fresh token is loaded.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Workers,    \* e.g. {"w1", "w2", "w3"}
    MaxEpoch,   \* e.g. 2
    InjectBug   \* FALSE for valid spec, TRUE to omit lock/double-check

VARIABLES
    pc,             \* [Workers -> {"Idle", "WaitLock", "Check", "CallIdP", "WriteDisk", "Reload"}]
    lockHolder,     \* Workers \cup {"None"}
    presentedVer,   \* [Workers -> 0..MaxEpoch]
    fetchedVer,     \* [Workers -> 0..MaxEpoch]
    memVer,         \* 0..MaxEpoch (in-memory access_token version)
    diskVer,        \* 0..MaxEpoch (credential file version on disk)
    idpVer,         \* 0..MaxEpoch (latest token minted by upstream IdP)
    expired,        \* BOOLEAN (whether current memVer is expired)
    epoch,          \* 0..MaxEpoch (number of expiry epochs)
    idpCalls,       \* Nat (total upstream IdP calls)
    lostUpdate      \* BOOLEAN (latch set if diskVer ever regresses)

vars == <<pc, lockHolder, presentedVer, fetchedVer, memVer, diskVer, idpVer,
          expired, epoch, idpCalls, lostUpdate>>

Init ==
    /\ pc = [w \in Workers |-> "Idle"]
    /\ lockHolder = "None"
    /\ presentedVer = [w \in Workers |-> 0]
    /\ fetchedVer = [w \in Workers |-> 0]
    /\ memVer = 0
    /\ diskVer = 0
    /\ idpVer = 0
    /\ expired = TRUE
    /\ epoch = 1
    /\ idpCalls = 0
    /\ lostUpdate = FALSE

\* Worker observes expired/401 token and enters refresh() capturing presented_token
RequestRefresh(w) ==
    /\ pc[w] = "Idle"
    /\ expired
    /\ pc' = [pc EXCEPT ![w] = "WaitLock"]
    /\ presentedVer' = [presentedVer EXCEPT ![w] = memVer]
    /\ UNCHANGED <<lockHolder, fetchedVer, memVer, diskVer, idpVer,
                   expired, epoch, idpCalls, lostUpdate>>

\* Acquire per-account refresh_lock (account.rs:2243)
AcquireLock(w) ==
    /\ pc[w] = "WaitLock"
    /\ IF InjectBug THEN
         \* BUGGY PATH: no mutex exclusion -> thundering herd & race!
         /\ pc' = [pc EXCEPT ![w] = "Check"]
         /\ UNCHANGED <<lockHolder, presentedVer, fetchedVer, memVer, diskVer,
                        idpVer, expired, epoch, idpCalls, lostUpdate>>
       ELSE
         /\ lockHolder = "None"
         /\ lockHolder' = w
         /\ pc' = [pc EXCEPT ![w] = "Check"]
         /\ UNCHANGED <<presentedVer, fetchedVer, memVer, diskVer,
                        idpVer, expired, epoch, idpCalls, lostUpdate>>

\* Double-check inside lock: if memVer # presentedVer or ~expired, coalesce & exit (account.rs:2250-2256)
DoubleCheck(w) ==
    /\ pc[w] = "Check"
    /\ IF ~InjectBug /\ (memVer # presentedVer[w] \/ ~expired) THEN
         /\ pc' = [pc EXCEPT ![w] = "Idle"]
         /\ lockHolder' = IF lockHolder = w THEN "None" ELSE lockHolder
         /\ UNCHANGED <<presentedVer, fetchedVer, memVer, diskVer,
                        idpVer, expired, epoch, idpCalls, lostUpdate>>
       ELSE
         /\ idpVer < MaxEpoch
         /\ pc' = [pc EXCEPT ![w] = "CallIdP"]
         /\ UNCHANGED <<lockHolder, presentedVer, fetchedVer, memVer, diskVer,
                        idpVer, expired, epoch, idpCalls, lostUpdate>>

\* Execute upstream refresh call (refresh_exec.rs:execute_refresh_spec)
CallIdP(w) ==
    /\ pc[w] = "CallIdP"
    /\ idpVer < MaxEpoch
    /\ LET newV == idpVer + 1 IN
       /\ idpVer' = newV
       /\ fetchedVer' = [fetchedVer EXCEPT ![w] = newV]
       /\ idpCalls' = idpCalls + 1
       /\ pc' = [pc EXCEPT ![w] = "WriteDisk"]
       /\ UNCHANGED <<lockHolder, presentedVer, memVer, diskVer,
                      expired, epoch, lostUpdate>>

\* Atomic temp-file + fsync + rename (credential_file.rs:write_credential_atomically)
WriteDisk(w) ==
    /\ pc[w] = "WriteDisk"
    /\ LET v == fetchedVer[w] IN
       /\ lostUpdate' = (lostUpdate \/ v < diskVer)
       /\ diskVer' = v
       /\ pc' = [pc EXCEPT ![w] = "Reload"]
       /\ UNCHANGED <<lockHolder, presentedVer, fetchedVer, memVer, idpVer,
                      expired, epoch, idpCalls>>

\* Reload in-memory token from credential file and release lock (account.rs:2312)
ReloadAndRelease(w) ==
    /\ pc[w] = "Reload"
    /\ memVer' = diskVer
    /\ expired' = FALSE
    /\ pc' = [pc EXCEPT ![w] = "Idle"]
    /\ lockHolder' = IF lockHolder = w THEN "None" ELSE lockHolder
    /\ UNCHANGED <<presentedVer, fetchedVer, diskVer, idpVer, epoch, idpCalls, lostUpdate>>

\* Token eventually expires again up to MaxEpoch
ExpireToken ==
    /\ ~expired
    /\ epoch < MaxEpoch
    /\ \A w \in Workers : pc[w] = "Idle"
    /\ expired' = TRUE
    /\ epoch' = epoch + 1
    /\ UNCHANGED <<pc, lockHolder, presentedVer, fetchedVer, memVer, diskVer,
                   idpVer, idpCalls, lostUpdate>>

\* Finite horizon stutter once all epochs refreshed and workers idle
DoneStutter ==
    /\ ~expired
    /\ epoch = MaxEpoch
    /\ \A w \in Workers : pc[w] = "Idle"
    /\ UNCHANGED vars

Next ==
    \/ \E w \in Workers : RequestRefresh(w)
    \/ \E w \in Workers : AcquireLock(w)
    \/ \E w \in Workers : DoubleCheck(w)
    \/ \E w \in Workers : CallIdP(w)
    \/ \E w \in Workers : WriteDisk(w)
    \/ \E w \in Workers : ReloadAndRelease(w)
    \/ ExpireToken
    \/ DoneStutter

Fairness ==
    /\ \A w \in Workers : WF_vars(RequestRefresh(w))
    /\ \A w \in Workers : WF_vars(AcquireLock(w))
    /\ \A w \in Workers : WF_vars(DoubleCheck(w))
    /\ \A w \in Workers : WF_vars(CallIdP(w))
    /\ \A w \in Workers : WF_vars(WriteDisk(w))
    /\ \A w \in Workers : WF_vars(ReloadAndRelease(w))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ================= INVARIANTS =================
TypeOK ==
    /\ pc \in [Workers -> {"Idle", "WaitLock", "Check", "CallIdP", "WriteDisk", "Reload"}]
    /\ lockHolder \in Workers \cup {"None"}
    /\ memVer \in 0..MaxEpoch
    /\ diskVer \in 0..MaxEpoch
    /\ idpVer \in 0..MaxEpoch
    /\ expired \in BOOLEAN
    /\ epoch \in 1..MaxEpoch
    /\ lostUpdate \in BOOLEAN

MutualExclusion ==
    Cardinality({w \in Workers : pc[w] \in {"Check", "CallIdP", "WriteDisk", "Reload"}}) <= 1

NoLostUpdate ==
    ~lostUpdate

SingleFlightCoalescing ==
    idpCalls <= epoch

AtomicDiskConsistency ==
    /\ memVer <= diskVer
    /\ diskVer <= idpVer

\* ================= LIVENESS =================
EventualRecovery ==
    expired ~> ~expired

====
