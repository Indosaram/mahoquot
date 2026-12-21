---- MODULE EgressRelay ----
(*
 * Formal TLA+ Specification for Tier 1.3: Egress Supervisor & Relay Lifecycle
 *
 * Rust Source Mapping:
 *   - crates/gateway/src/relay.rs: failover loop (lines 3751-4270),
 *       max_attempts = min(eligible.len(), state.max_failover),
 *       tried set, failover_budget, CountedStream::drop (lines 288-315)
 *   - crates/gateway/src/monitor.rs: MonitorState::track_in_flight,
 *       InFlightGuard::drop (lines 123-131)
 *   - crates/gateway/src/egress_supervisor.rs: run_supervisor_loop,
 *       bounded backoff tiers (15s -> 30s -> 60s), shutdown notification
 *   - crates/gateway/src/proxy_policy.rs: ProxyRuntime::session_proxy_url
 *
 * Verified Properties:
 *   Safety:
 *     1. TypeOK
 *     2. BoundedFailover: budget[r] <= MaxFailover and tried[r] subseteq Accounts (no infinite retry loop).
 *     3. InFlightExactCount: inFlight equals exact count of active Trying/Streaming requests
 *        (zero resource/in-flight leak on success, error, cancellation, or timeout).
 *     4. NoLeakAtQuiescence: when all requests are Idle or Done, inFlight = 0.
 *     5. BoundedSupervisorBackoff: supervisor backoff always in {15, 30, 60}.
 *   Liveness:
 *     6. EventualTermination: every active request eventually reaches Done.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Requests,       \* e.g. {"r1", "r2"}
    Accounts,       \* e.g. {"a1", "a2", "a3"}
    MaxFailover,    \* e.g. 2
    InjectBug       \* FALSE for valid spec, TRUE to inject cancel in-flight leak

VARIABLES
    reqPhase,       \* [Requests -> {"Idle", "Trying", "Streaming", "Done"}]
    tried,          \* [Requests -> SUBSET Accounts]
    budget,         \* [Requests -> 0..MaxFailover]
    inFlight,       \* 0..(Cardinality(Requests) + 1)
    egressUp,       \* BOOLEAN
    supFailures     \* 0..10 (capped at 10 for finite state space; >=10 -> 60s backoff)

vars == <<reqPhase, tried, budget, inFlight, egressUp, supFailures>>

ActiveRequests == {r \in Requests : reqPhase[r] \in {"Trying", "Streaming"}}

SupervisorBackoff ==
    IF supFailures >= 10 THEN 60
    ELSE IF supFailures >= 5 THEN 30
    ELSE 15

Init ==
    /\ reqPhase = [r \in Requests |-> "Idle"]
    /\ tried = [r \in Requests |-> {}]
    /\ budget = [r \in Requests |-> 0]
    /\ inFlight = 0
    /\ egressUp = TRUE
    /\ supFailures = 0

\* Request enters relay & acquires InFlightGuard (relay.rs:3751)
StartRelay(r) ==
    /\ reqPhase[r] = "Idle"
    /\ reqPhase' = [reqPhase EXCEPT ![r] = "Trying"]
    /\ tried' = [tried EXCEPT ![r] = {}]
    /\ budget' = [budget EXCEPT ![r] = 0]
    /\ inFlight' = inFlight + 1
    /\ UNCHANGED <<egressUp, supFailures>>

\* Upstream attempt fails (429/5xx/transport) -> consume failover budget & record tried account
FailoverRetry(r) ==
    /\ reqPhase[r] = "Trying"
    /\ budget[r] < MaxFailover
    /\ \E a \in Accounts \ tried[r] :
        /\ tried' = [tried EXCEPT ![r] = tried[r] \cup {a}]
        /\ budget' = [budget EXCEPT ![r] = budget[r] + 1]
    /\ UNCHANGED <<reqPhase, inFlight, egressUp, supFailures>>

\* Upstream returns 200 stream -> move InFlightGuard into CountedStream (relay.rs:4185)
EnterStream(r) ==
    /\ reqPhase[r] = "Trying"
    /\ egressUp
    /\ reqPhase' = [reqPhase EXCEPT ![r] = "Streaming"]
    /\ UNCHANGED <<tried, budget, inFlight, egressUp, supFailures>>

\* Stream completes or errors -> CountedStream drops InFlightGuard (relay.rs:310-315)
FinishStream(r) ==
    /\ reqPhase[r] = "Streaming"
    /\ reqPhase' = [reqPhase EXCEPT ![r] = "Done"]
    /\ inFlight' = inFlight - 1
    /\ UNCHANGED <<tried, budget, egressUp, supFailures>>

\* Failover budget exhausted or all accounts tried -> return error & drop InFlightGuard
ExhaustFailover(r) ==
    /\ reqPhase[r] = "Trying"
    /\ (budget[r] >= MaxFailover \/ tried[r] = Accounts)
    /\ reqPhase' = [reqPhase EXCEPT ![r] = "Done"]
    /\ inFlight' = inFlight - 1
    /\ UNCHANGED <<tried, budget, egressUp, supFailures>>

\* Client cancels or request times out in Trying or Streaming -> RAII Drop releases InFlightGuard
CancelOrTimeout(r) ==
    /\ reqPhase[r] \in {"Trying", "Streaming"}
    /\ reqPhase' = [reqPhase EXCEPT ![r] = "Done"]
    /\ inFlight' = IF InjectBug THEN inFlight ELSE inFlight - 1
    /\ UNCHANGED <<tried, budget, egressUp, supFailures>>

\* Egress supervisor observes failure / recovery (egress_supervisor.rs:41-74)
EgressDown ==
    /\ egressUp
    /\ egressUp' = FALSE
    /\ supFailures' = IF supFailures < 10 THEN supFailures + 1 ELSE 10
    /\ UNCHANGED <<reqPhase, tried, budget, inFlight>>

EgressRecover ==
    /\ ~egressUp
    /\ egressUp' = TRUE
    /\ supFailures' = 0
    /\ UNCHANGED <<reqPhase, tried, budget, inFlight>>

\* Finite completion stutter once all requests are Done
AllDoneStutter ==
    /\ \A r \in Requests : reqPhase[r] = "Done"
    /\ UNCHANGED vars

Next ==
    \/ \E r \in Requests : StartRelay(r)
    \/ \E r \in Requests : FailoverRetry(r)
    \/ \E r \in Requests : EnterStream(r)
    \/ \E r \in Requests : FinishStream(r)
    \/ \E r \in Requests : ExhaustFailover(r)
    \/ \E r \in Requests : CancelOrTimeout(r)
    \/ EgressDown
    \/ EgressRecover
    \/ AllDoneStutter

Fairness ==
    /\ \A r \in Requests : WF_vars(FinishStream(r))
    /\ \A r \in Requests : WF_vars(ExhaustFailover(r))
    /\ \A r \in Requests : WF_vars(FailoverRetry(r))
    /\ \A r \in Requests : WF_vars(EnterStream(r))
    /\ WF_vars(EgressRecover)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ================= INVARIANTS =================
TypeOK ==
    /\ reqPhase \in [Requests -> {"Idle", "Trying", "Streaming", "Done"}]
    /\ tried \in [Requests -> SUBSET Accounts]
    /\ budget \in [Requests -> 0..MaxFailover]
    /\ inFlight \in 0..(Cardinality(Requests) + 1)
    /\ egressUp \in BOOLEAN
    /\ supFailures \in 0..10

BoundedFailover ==
    \A r \in Requests :
        /\ budget[r] <= MaxFailover
        /\ Cardinality(tried[r]) <= Cardinality(Accounts)

InFlightExactCount ==
    inFlight = Cardinality(ActiveRequests)

NoLeakAtQuiescence ==
    (\A r \in Requests : reqPhase[r] \in {"Idle", "Done"}) => inFlight = 0

BoundedSupervisorBackoff ==
    SupervisorBackoff \in {15, 30, 60}

\* ================= LIVENESS =================
EventualTermination ==
    \A r \in Requests :
        (reqPhase[r] \in {"Trying", "Streaming"}) ~> (reqPhase[r] = "Done")

====
