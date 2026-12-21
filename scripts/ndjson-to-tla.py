#!/usr/bin/env python3
"""Regenerate TLA+ trace validation modules from live NDJSON evidence files."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any


def tla_str(value: Any) -> str:
    text = str(value)
    escaped = text.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def tla_bool(value: Any) -> str:
    return "TRUE" if bool(value) else "FALSE"


def tla_set(items: list[Any]) -> str:
    if not items:
        return "{}"
    return "{" + ", ".join(tla_str(item) for item in items) + "}"


def load_ndjson(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        raise FileNotFoundError(f"NDJSON trace file not found: {path}")
    events: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as handle:
        for line_no, raw in enumerate(handle, start=1):
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as exc:
                raise ValueError(f"Invalid JSON at {path}:{line_no}: {exc}") from exc
            if not isinstance(obj, dict):
                raise ValueError(f"Expected JSON object at {path}:{line_no}")
            events.append(obj)
    if not events:
        raise ValueError(f"No trace events found in {path}")
    return events


def format_trace_seq(records: list[str]) -> str:
    lines = ["Trace == <<"]
    for idx, rec in enumerate(records):
        suffix = "," if idx < len(records) - 1 else ""
        lines.append(f"    {rec}{suffix}")
    lines.append(">>")
    return "\n".join(lines)


def generate_account_quota_scheduler_trace(events: list[dict[str, Any]]) -> str:
    accounts: set[str] = set()
    records: list[str] = []
    for ev in events:
        chosen = ev["chosen"]
        available = list(ev["available"])
        unavailable = list(ev["unavailable"])
        accounts.add(str(chosen))
        accounts.update(str(a) for a in available)
        accounts.update(str(a) for a in unavailable)
        if isinstance(ev.get("last_served"), dict):
            accounts.update(str(a) for a in ev["last_served"].keys())
        records.append(
            "["
            f"event |-> {tla_str(ev['event'])}, "
            f"strategy |-> {tla_str(ev['strategy'])}, "
            f"chosen |-> {tla_str(chosen)}, "
            f"seq |-> {int(ev['seq'])}, "
            f"available |-> {tla_set(available)}, "
            f"unavailable |-> {tla_set(unavailable)}"
            "]"
        )
    accounts_literal = tla_set(sorted(accounts))
    trace_block = format_trace_seq(records)
    return f"""---- MODULE AccountQuotaSchedulerTrace ----
(*
 * Trace Validation Spec for Tier 1.1: Account & Quota Scheduler
 * Replays real NDJSON trace captured from `cargo test -p mahoquot-router --features tla-trace`
 * and verifies every observed transition refines AccountQuotaScheduler invariants:
 *   - chosen \\in available (never selects Cooldown/Disabled/AuthFailed)
 *   - chosen \\notin unavailable
 *   - seq increments strictly by 1
 *   - StrictRoundRobin chooses an eligible member with minimal prior lastServed
 *)
EXTENDS Naturals, Sequences, FiniteSets

Accounts == {accounts_literal}

{trace_block}

VARIABLES idx, seq, lastServed

vars == <<idx, seq, lastServed>>

Init ==
    /\\ idx = 0
    /\\ seq = 0
    /\\ lastServed = [a \\in Accounts |-> 0]

Step ==
    /\\ idx < Len(Trace)
    /\\ LET ev == Trace[idx + 1] IN
       /\\ ev.event = "RouterSelect"
       /\\ ev.chosen \\in ev.available
       /\\ ev.chosen \\notin ev.unavailable
       /\\ ev.seq = seq + 1
       /\\ (ev.strategy = "StrictRoundRobin" =>
             \\A b \\in ev.available : lastServed[ev.chosen] <= lastServed[b])
       /\\ seq' = ev.seq
       /\\ lastServed' = [lastServed EXCEPT ![ev.chosen] = ev.seq]
       /\\ idx' = idx + 1

Done ==
    /\\ idx = Len(Trace)
    /\\ UNCHANGED vars

Next == Step \\/ Done

TypeOK ==
    /\\ idx \\in 0..Len(Trace)
    /\\ seq = idx
    /\\ \\A a \\in Accounts : lastServed[a] <= seq

TraceComplete == <>(idx = Len(Trace))

Spec == Init /\\ [][Next]_vars /\\ WF_vars(Step)
====
"""


def generate_token_refresh_trace(events: list[dict[str, Any]]) -> str:
    records = [
        "["
        f"event |-> {tla_str(ev['event'])}, "
        f"bytes_len |-> {int(ev['bytes_len'])}, "
        f"ok |-> {tla_bool(ev['ok'])}"
        "]"
        for ev in events
    ]
    trace_block = format_trace_seq(records)
    return f"""---- MODULE TokenRefreshTrace ----
(*
 * Trace Validation Spec for Tier 1.2: Token Refresh Atomic Credential Persistence
 * Replays NDJSON trace captured from `cargo test -p mahoquot-providers --features tla-trace`.
 *)
EXTENDS Naturals, Sequences

{trace_block}

VARIABLES idx, diskVer

vars == <<idx, diskVer>>

Init == idx = 0 /\\ diskVer = 0

Step ==
    /\\ idx < Len(Trace)
    /\\ LET ev == Trace[idx + 1] IN
       /\\ ev.event = "WriteCredentialAtomic"
       /\\ ev.bytes_len > 0
       /\\ ev.ok = TRUE
       /\\ diskVer' = diskVer + 1
       /\\ idx' = idx + 1

Done == idx = Len(Trace) /\\ UNCHANGED vars

Next == Step \\/ Done

TypeOK == idx \\in 0..Len(Trace) /\\ diskVer = idx
TraceComplete == <>(idx = Len(Trace))

Spec == Init /\\ [][Next]_vars /\\ WF_vars(Step)
====
"""


def generate_egress_relay_trace(events: list[dict[str, Any]]) -> str:
    records = [
        "["
        f"event |-> {tla_str(ev['event'])}, "
        f"in_flight |-> {int(ev['in_flight'])}"
        "]"
        for ev in events
    ]
    trace_block = format_trace_seq(records)
    return f"""---- MODULE EgressRelayTrace ----
EXTENDS Naturals, Sequences

{trace_block}

VARIABLES idx, inFlight
vars == <<idx, inFlight>>

Init == idx = 0 /\\ inFlight = 0

Step ==
    /\\ idx < Len(Trace)
    /\\ LET ev == Trace[idx + 1] IN
       /\\ IF ev.event = "InFlightEnter" THEN
            /\\ ev.in_flight = inFlight + 1
            /\\ inFlight' = ev.in_flight
          ELSE
            /\\ ev.event = "InFlightLeave"
            /\\ inFlight > 0
            /\\ ev.in_flight = inFlight - 1
            /\\ inFlight' = ev.in_flight
       /\\ idx' = idx + 1

Done == idx = Len(Trace) /\\ inFlight = 0 /\\ UNCHANGED vars
Next == Step \\/ Done

TypeOK == idx \\in 0..Len(Trace) /\\ inFlight >= 0
NoLeakAtEnd == (idx = Len(Trace)) => (inFlight = 0)
TraceComplete == <>(idx = Len(Trace))
Spec == Init /\\ [][Next]_vars /\\ WF_vars(Step)
====
"""


def generate_auth_gate_trace(events: list[dict[str, Any]]) -> str:
    records = [
        "["
        f"event |-> {tla_str(ev['event'])}, "
        f"kind |-> {tla_str(ev['kind'])}, "
        f"target |-> {tla_str(ev['target'])}, "
        f"usable |-> {tla_bool(ev['usable'])}, "
        f"admitted |-> {tla_bool(ev['admitted'])}"
        "]"
        for ev in events
    ]
    trace_block = format_trace_seq(records)
    return f"""---- MODULE AuthGateTrace ----
EXTENDS Naturals, Sequences

{trace_block}

VARIABLES idx, violation
vars == <<idx, violation>>

Init == idx = 0 /\\ violation = FALSE

Step ==
    /\\ idx < Len(Trace)
    /\\ LET ev == Trace[idx + 1]
           badMgmt == (ev.kind = "Scoped" /\\ ev.target = "Management" /\\ ev.admitted)
           badScope == (ev.kind = "Scoped" /\\ ev.target = "DisallowedModel" /\\ ev.admitted)
           badRevoked == (~ev.usable /\\ ev.admitted)
       IN
       /\\ violation' = (violation \\/ badMgmt \\/ badScope \\/ badRevoked)
       /\\ idx' = idx + 1

Done == idx = Len(Trace) /\\ UNCHANGED vars
Next == Step \\/ Done

TypeOK == idx \\in 0..Len(Trace) /\\ violation \\in BOOLEAN
NoGateViolation == ~violation
TraceComplete == <>(idx = Len(Trace))
Spec == Init /\\ [][Next]_vars /\\ WF_vars(Step)
====
"""


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Regenerate formal/tla/*Trace.tla from formal/evidence/*.trace.ndjson"
    )
    parser.add_argument(
        "--evidence-dir",
        type=Path,
        default=repo_root / "formal" / "evidence",
        help="Directory containing *.trace.ndjson files",
    )
    parser.add_argument(
        "--tla-dir",
        type=Path,
        default=repo_root / "formal" / "tla",
        help="Directory to write *Trace.tla files",
    )
    args = parser.parse_args()

    mappings = [
        (
            "AccountQuotaScheduler.trace.ndjson",
            "AccountQuotaSchedulerTrace.tla",
            generate_account_quota_scheduler_trace,
        ),
        (
            "TokenRefresh.trace.ndjson",
            "TokenRefreshTrace.tla",
            generate_token_refresh_trace,
        ),
        (
            "EgressRelay.trace.ndjson",
            "EgressRelayTrace.tla",
            generate_egress_relay_trace,
        ),
        (
            "AuthGate.trace.ndjson",
            "AuthGateTrace.tla",
            generate_auth_gate_trace,
        ),
    ]

    args.tla_dir.mkdir(parents=True, exist_ok=True)
    for src_name, dst_name, generator in mappings:
        src = args.evidence_dir / src_name
        dst = args.tla_dir / dst_name
        events = load_ndjson(src)
        content = generator(events)
        dst.write_text(content, encoding="utf-8")
        rel = dst.relative_to(repo_root) if dst.is_relative_to(repo_root) else dst
        print(f"[GEN] {src.name} ({len(events)} events) -> {rel}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
