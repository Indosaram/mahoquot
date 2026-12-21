---- MODULE EgressRelayTrace ----
EXTENDS Naturals, Sequences

Trace == <<
    [event |-> "InFlightEnter", in_flight |-> 1],
    [event |-> "InFlightEnter", in_flight |-> 2],
    [event |-> "InFlightLeave", in_flight |-> 1],
    [event |-> "InFlightLeave", in_flight |-> 0]
>>

VARIABLES idx, inFlight
vars == <<idx, inFlight>>

Init == idx = 0 /\ inFlight = 0

Step ==
    /\ idx < Len(Trace)
    /\ LET ev == Trace[idx + 1] IN
       /\ IF ev.event = "InFlightEnter" THEN
            /\ ev.in_flight = inFlight + 1
            /\ inFlight' = ev.in_flight
          ELSE
            /\ ev.event = "InFlightLeave"
            /\ inFlight > 0
            /\ ev.in_flight = inFlight - 1
            /\ inFlight' = ev.in_flight
       /\ idx' = idx + 1

Done == idx = Len(Trace) /\ inFlight = 0 /\ UNCHANGED vars
Next == Step \/ Done

TypeOK == idx \in 0..Len(Trace) /\ inFlight >= 0
NoLeakAtEnd == (idx = Len(Trace)) => (inFlight = 0)
TraceComplete == <>(idx = Len(Trace))
Spec == Init /\ [][Next]_vars /\ WF_vars(Step)
====
