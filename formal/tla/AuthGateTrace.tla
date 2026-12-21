---- MODULE AuthGateTrace ----
EXTENDS Naturals, Sequences

Trace == <<
    [event |-> "AuthCheck", kind |-> "Scoped", target |-> "Management", usable |-> TRUE, admitted |-> FALSE],
    [event |-> "AuthCheck", kind |-> "Scoped", target |-> "AllowedModel", usable |-> TRUE, admitted |-> TRUE],
    [event |-> "AuthCheck", kind |-> "Scoped", target |-> "DisallowedModel", usable |-> TRUE, admitted |-> FALSE],
    [event |-> "AuthCheck", kind |-> "Scoped", target |-> "AllowedModel", usable |-> FALSE, admitted |-> FALSE],
    [event |-> "AuthCheck", kind |-> "Scoped", target |-> "AllowedModel", usable |-> FALSE, admitted |-> FALSE]
>>

VARIABLES idx, violation
vars == <<idx, violation>>

Init == idx = 0 /\ violation = FALSE

Step ==
    /\ idx < Len(Trace)
    /\ LET ev == Trace[idx + 1]
           badMgmt == (ev.kind = "Scoped" /\ ev.target = "Management" /\ ev.admitted)
           badScope == (ev.kind = "Scoped" /\ ev.target = "DisallowedModel" /\ ev.admitted)
           badRevoked == (~ev.usable /\ ev.admitted)
       IN
       /\ violation' = (violation \/ badMgmt \/ badScope \/ badRevoked)
       /\ idx' = idx + 1

Done == idx = Len(Trace) /\ UNCHANGED vars
Next == Step \/ Done

TypeOK == idx \in 0..Len(Trace) /\ violation \in BOOLEAN
NoGateViolation == ~violation
TraceComplete == <>(idx = Len(Trace))
Spec == Init /\ [][Next]_vars /\ WF_vars(Step)
====
