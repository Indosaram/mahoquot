---- MODULE AccountQuotaScheduler ----
(*
 * Formal TLA+ Specification for Tier 1.1: Account & Quota Scheduler
 *
 * Rust Source Mapping:
 *   - crates/types/src/lib.rs: Health::{Available, Cooldown, AuthFailed, Disabled},
 *       Health::is_available(now_unix_ms)
 *   - crates/router/src/lib.rs: Router::select (StrictRoundRobin, last_served, seq)
 *   - crates/gateway/src/scheduler/algorithm.rs: select_candidate,
 *       EXHAUSTION_ENTER_PERCENT (3), EXHAUSTION_RECOVER_PERCENT (5)
 *   - crates/gateway/src/scheduler/mod.rs: SchedulerRegistry::reconcile, permits
 *   - crates/gateway/src/account.rs: AccountMember::health, set_health, set_usage
 *   - crates/gateway/src/runtime_state.rs: PoolSnapshot
 *
 * Verified Properties:
 *   Safety:
 *     1. TypeOK: All variables stay within finite domains.
 *     2. QuotaNonNegative: Account quota never drops below 0 under concurrent requests.
 *     3. QuotaConservation: Sum(quota) + consumed = InitTotal + replenished (no double-deduction).
 *     4. NoInvalidAccountSelected: No active request is ever dispatched to a Cooldown,
 *        AuthFailed, Disabled, or exhausted account.
 *     5. RoundRobinSeqBound: lastServed[a] <= seq for all accounts.
 *   Liveness:
 *     6. EventualScheduling: Whenever a request is Pending and an eligible account exists,
 *        the request is eventually scheduled (under weak fairness).
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Accounts,       \* e.g. {"a1", "a2"}
    Requests,       \* e.g. {"r1", "r2"}
    MaxQuota,       \* e.g. 3
    ExhaustEnter,   \* e.g. 0 (abstracted threshold <= ExhaustEnter enters exhaustion)
    ExhaustRecover, \* e.g. 1 (abstracted threshold > ExhaustRecover recovers)
    MaxSeq,         \* e.g. 4
    InjectBug       \* FALSE for valid spec, TRUE for negative test

VARIABLES
    health,         \* [Accounts -> {"Available", "Cooldown", "AuthFailed", "Disabled"}]
    quota,          \* [Accounts -> 0..MaxQuota]
    exhausted,      \* [Accounts -> BOOLEAN]
    lastServed,     \* [Accounts -> 0..MaxSeq]
    seq,            \* 0..MaxSeq
    reqState,       \* [Requests -> {"Pending", "InFlight", "Done"}]
    assigned,       \* [Requests -> Accounts \cup {"None"}]
    dispatchedBad,  \* BOOLEAN (latch set if an ineligible account was ever dispatched)
    consumed,       \* Nat (total quota units atomically deducted)
    replenished     \* Nat (total quota units replenished on window reset)

vars == <<health, quota, exhausted, lastServed, seq, reqState, assigned,
          dispatchedBad, consumed, replenished>>

HealthStates == {"Available", "Cooldown", "AuthFailed", "Disabled"}

RECURSIVE SumQuota(_)
SumQuota(S) ==
    IF S = {} THEN 0
    ELSE LET a == CHOOSE x \in S : TRUE
         IN quota[a] + SumQuota(S \ {a})

Eligible(a) ==
    /\ health[a] = "Available"
    /\ ~exhausted[a]
    /\ quota[a] > ExhaustEnter

\* StrictRoundRobin tie-break: smallest lastServed among eligible accounts
IsBestRR(a) ==
    /\ Eligible(a)
    /\ \A b \in Accounts : Eligible(b) => lastServed[a] <= lastServed[b]

Init ==
    /\ health = [a \in Accounts |-> "Available"]
    /\ quota = [a \in Accounts |-> MaxQuota]
    /\ exhausted = [a \in Accounts |-> FALSE]
    /\ lastServed = [a \in Accounts |-> 0]
    /\ seq = 0
    /\ reqState = [r \in Requests |-> "Pending"]
    /\ assigned = [r \in Requests |-> "None"]
    /\ dispatchedBad = FALSE
    /\ consumed = 0
    /\ replenished = 0

\* Atomic dispatch: Router::select + quota deduction (1 unit) + hysteresis update
Dispatch(r) ==
    /\ reqState[r] = "Pending"
    /\ seq < MaxSeq
    /\ IF InjectBug THEN
         \* BUGGY PATH (for negative test): ignores health/exhausted and deducts 2 units
         \E a \in Accounts :
            /\ reqState' = [reqState EXCEPT ![r] = "InFlight"]
            /\ assigned' = [assigned EXCEPT ![r] = a]
            /\ dispatchedBad' = (dispatchedBad \/ ~Eligible(a))
            /\ quota' = [quota EXCEPT ![a] = IF quota[a] >= 2 THEN quota[a] - 2 ELSE 0]
            /\ consumed' = consumed + 1
            /\ seq' = seq + 1
            /\ lastServed' = [lastServed EXCEPT ![a] = seq + 1]
            /\ UNCHANGED <<health, exhausted, replenished>>
       ELSE
         \E a \in Accounts :
            /\ IsBestRR(a)
            /\ reqState' = [reqState EXCEPT ![r] = "InFlight"]
            /\ assigned' = [assigned EXCEPT ![r] = a]
            /\ dispatchedBad' = (dispatchedBad \/ ~Eligible(a))
            /\ LET newQ == quota[a] - 1 IN
               /\ quota' = [quota EXCEPT ![a] = newQ]
               /\ exhausted' = [exhausted EXCEPT ![a] = (exhausted[a] \/ newQ <= ExhaustEnter)]
            /\ consumed' = consumed + 1
            /\ seq' = seq + 1
            /\ lastServed' = [lastServed EXCEPT ![a] = seq + 1]
            /\ UNCHANGED <<health, replenished>>

\* Request completes (either success, or rate-limited -> cooldown)
CompleteSuccess(r) ==
    /\ reqState[r] = "InFlight"
    /\ reqState' = [reqState EXCEPT ![r] = "Done"]
    /\ assigned' = [assigned EXCEPT ![r] = "None"]
    /\ UNCHANGED <<health, quota, exhausted, lastServed, seq, dispatchedBad, consumed, replenished>>

CompleteRateLimited(r) ==
    /\ reqState[r] = "InFlight"
    /\ LET a == assigned[r] IN
       /\ health' = [health EXCEPT ![a] = "Cooldown"]
       /\ reqState' = [reqState EXCEPT ![r] = "Done"]
       /\ assigned' = [assigned EXCEPT ![r] = "None"]
       /\ UNCHANGED <<quota, exhausted, lastServed, seq, dispatchedBad, consumed, replenished>>

\* Cooldown expires -> Available (Health::is_available when until_unix_ms <= now)
CooldownExpire(a) ==
    /\ health[a] = "Cooldown"
    /\ health' = [health EXCEPT ![a] = "Available"]
    /\ UNCHANGED <<quota, exhausted, lastServed, seq, reqState, assigned, dispatchedBad, consumed, replenished>>

\* Admin disables or re-enables an account
AdminDisable(a) ==
    /\ health[a] = "Available"
    /\ health' = [health EXCEPT ![a] = "Disabled"]
    /\ UNCHANGED <<quota, exhausted, lastServed, seq, reqState, assigned, dispatchedBad, consumed, replenished>>

AdminEnable(a) ==
    /\ health[a] \in {"Disabled", "AuthFailed"}
    /\ health' = [health EXCEPT ![a] = "Available"]
    /\ UNCHANGED <<quota, exhausted, lastServed, seq, reqState, assigned, dispatchedBad, consumed, replenished>>

\* Quota window resets: replenish to MaxQuota and clear exhaustion hysteresis
WindowReset(a) ==
    /\ quota[a] < MaxQuota
    /\ LET delta == MaxQuota - quota[a] IN
       /\ quota' = [quota EXCEPT ![a] = MaxQuota]
       /\ replenished' = replenished + delta
       /\ exhausted' = [exhausted EXCEPT ![a] = IF MaxQuota > ExhaustRecover THEN FALSE ELSE exhausted[a]]
    /\ UNCHANGED <<health, lastServed, seq, reqState, assigned, dispatchedBad, consumed>>

\* New request arrives once previous request is Done (keeps model deadlock-free)
RecycleRequest(r) ==
    /\ reqState[r] = "Done"
    /\ seq < MaxSeq
    /\ reqState' = [reqState EXCEPT ![r] = "Pending"]
    /\ UNCHANGED <<health, quota, exhausted, lastServed, seq, assigned, dispatchedBad, consumed, replenished>>

\* Finite horizon stutter step once seq reaches MaxSeq and no InFlight requests remain
TerminateStutter ==
    /\ seq = MaxSeq
    /\ \A r \in Requests : reqState[r] # "InFlight"
    /\ UNCHANGED vars

Next ==
    \/ \E r \in Requests : Dispatch(r)
    \/ \E r \in Requests : CompleteSuccess(r)
    \/ \E r \in Requests : CompleteRateLimited(r)
    \/ \E a \in Accounts : CooldownExpire(a)
    \/ \E a \in Accounts : AdminDisable(a)
    \/ \E a \in Accounts : AdminEnable(a)
    \/ \E a \in Accounts : WindowReset(a)
    \/ \E r \in Requests : RecycleRequest(r)
    \/ TerminateStutter

Fairness ==
    /\ \A r \in Requests : WF_vars(Dispatch(r))
    /\ \A r \in Requests : WF_vars(CompleteSuccess(r))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ================= INVARIANTS =================
TypeOK ==
    /\ health \in [Accounts -> HealthStates]
    /\ quota \in [Accounts -> 0..MaxQuota]
    /\ exhausted \in [Accounts -> BOOLEAN]
    /\ lastServed \in [Accounts -> 0..MaxSeq]
    /\ seq \in 0..MaxSeq
    /\ reqState \in [Requests -> {"Pending", "InFlight", "Done"}]
    /\ assigned \in [Requests -> Accounts \cup {"None"}]
    /\ dispatchedBad \in BOOLEAN

QuotaNonNegative ==
    \A a \in Accounts : quota[a] >= 0

QuotaConservation ==
    SumQuota(Accounts) + consumed = Cardinality(Accounts) * MaxQuota + replenished

NoInvalidAccountSelected ==
    ~dispatchedBad

RoundRobinSeqBound ==
    \A a \in Accounts : lastServed[a] <= seq

\* ================= LIVENESS =================
EventualScheduling ==
    \A r \in Requests :
        (reqState[r] = "Pending" /\ seq < MaxSeq /\ \E a \in Accounts : Eligible(a))
            ~> (reqState[r] # "Pending" \/ seq = MaxSeq \/ ~(\E a \in Accounts : Eligible(a)))

====
