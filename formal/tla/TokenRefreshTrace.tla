---- MODULE TokenRefreshTrace ----
(*
 * Trace Validation Spec for Tier 1.2: Token Refresh Atomic Credential Persistence
 * Replays NDJSON trace captured from `cargo test -p mahoquot-providers --features tla-trace`.
 *)
EXTENDS Naturals, Sequences

Trace == <<
    [event |-> "WriteCredentialAtomic", bytes_len |-> 21, ok |-> TRUE],
    [event |-> "WriteCredentialAtomic", bytes_len |-> 42, ok |-> TRUE]
>>

VARIABLES idx, diskVer

vars == <<idx, diskVer>>

Init == idx = 0 /\ diskVer = 0

Step ==
    /\ idx < Len(Trace)
    /\ LET ev == Trace[idx + 1] IN
       /\ ev.event = "WriteCredentialAtomic"
       /\ ev.bytes_len > 0
       /\ ev.ok = TRUE
       /\ diskVer' = diskVer + 1
       /\ idx' = idx + 1

Done == idx = Len(Trace) /\ UNCHANGED vars

Next == Step \/ Done

TypeOK == idx \in 0..Len(Trace) /\ diskVer = idx
TraceComplete == <>(idx = Len(Trace))

Spec == Init /\ [][Next]_vars /\ WF_vars(Step)
====
