---- MODULE AccountQuotaSchedulerTrace ----
(*
 * Trace Validation Spec for Tier 1.1: Account & Quota Scheduler
 * Replays real NDJSON trace captured from `cargo test -p mahoquot-router --features tla-trace`
 * and verifies every observed transition refines AccountQuotaScheduler invariants:
 *   - chosen \in available (never selects Cooldown/Disabled/AuthFailed)
 *   - chosen \notin unavailable
 *   - seq increments strictly by 1
 *   - StrictRoundRobin chooses an eligible member with minimal prior lastServed
 *)
EXTENDS Naturals, Sequences, FiniteSets

Accounts == {"a1", "a2"}

Trace == <<
    [event |-> "RouterSelect", strategy |-> "StrictRoundRobin", chosen |-> "a1", seq |-> 1, available |-> {"a1", "a2"}, unavailable |-> {}],
    [event |-> "RouterSelect", strategy |-> "StrictRoundRobin", chosen |-> "a2", seq |-> 2, available |-> {"a1", "a2"}, unavailable |-> {}],
    [event |-> "RouterSelect", strategy |-> "StrictRoundRobin", chosen |-> "a2", seq |-> 3, available |-> {"a2"}, unavailable |-> {"a1"}],
    [event |-> "RouterSelect", strategy |-> "StrictRoundRobin", chosen |-> "a1", seq |-> 4, available |-> {"a1"}, unavailable |-> {"a2"}],
    [event |-> "RouterSelect", strategy |-> "StrictRoundRobin", chosen |-> "a2", seq |-> 5, available |-> {"a2"}, unavailable |-> {"a1"}]
>>

VARIABLES idx, seq, lastServed

vars == <<idx, seq, lastServed>>

Init ==
    /\ idx = 0
    /\ seq = 0
    /\ lastServed = [a \in Accounts |-> 0]

Step ==
    /\ idx < Len(Trace)
    /\ LET ev == Trace[idx + 1] IN
       /\ ev.event = "RouterSelect"
       /\ ev.chosen \in ev.available
       /\ ev.chosen \notin ev.unavailable
       /\ ev.seq = seq + 1
       /\ (ev.strategy = "StrictRoundRobin" =>
             \A b \in ev.available : lastServed[ev.chosen] <= lastServed[b])
       /\ seq' = ev.seq
       /\ lastServed' = [lastServed EXCEPT ![ev.chosen] = ev.seq]
       /\ idx' = idx + 1

Done ==
    /\ idx = Len(Trace)
    /\ UNCHANGED vars

Next == Step \/ Done

TypeOK ==
    /\ idx \in 0..Len(Trace)
    /\ seq = idx
    /\ \A a \in Accounts : lastServed[a] <= seq

TraceComplete == <>(idx = Len(Trace))

Spec == Init /\ [][Next]_vars /\ WF_vars(Step)
====
