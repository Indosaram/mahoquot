#!/usr/bin/env python3
"""
Run the Task 17 gates for the single repository:
- cargo test --workspace
- cargo check -p mahoquot-monitor-ui
- bash scripts/verify-catalog.sh
- bun run test / build / typecheck / lint in crates/monitor-ui/frontend
Saves evidence to .omo/evidence/model-registry/task-17-gates.txt
"""

import argparse
import json
import os
import tomllib
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]


def parse_root():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true",
                        help="Print resolved paths as JSON without executing or writing evidence")
    args = parser.parse_args()
    try:
        with (REPO_ROOT / "Cargo.toml").open("rb") as manifest:
            workspace = tomllib.load(manifest)
        with (REPO_ROOT / "crates/monitor-ui/Cargo.toml").open("rb") as manifest:
            package = tomllib.load(manifest)
        valid = ("crates/monitor-ui" in workspace.get("workspace", {}).get("members", [])
                 and package.get("package", {}).get("name") == "mahoquot-monitor-ui")
    except (OSError, ValueError) as exc:
        parser.error(f"invalid workspace at {REPO_ROOT}: {exc}")
    if not valid:
        parser.error(f"invalid workspace at {REPO_ROOT}: expected mahoquot-monitor-ui")
    return args


def main():
    args = parse_root()
    frontend = REPO_ROOT / "crates/monitor-ui/frontend"
    gates = [
        {
            "name": "workspace: cargo test --workspace",
            "cwd": REPO_ROOT,
            "cmd": ["cargo", "test", "--workspace"]
        },
        {
            "name": "workspace: bash scripts/verify-catalog.sh",
            "cwd": REPO_ROOT,
            "cmd": ["bash", "scripts/verify-catalog.sh"]
        },
        {
            "name": "workspace: cargo check -p mahoquot-monitor-ui",
            "cwd": REPO_ROOT,
            "cmd": ["cargo", "check", "-p", "mahoquot-monitor-ui"]
        },
        {
            "name": "frontend: bun run test",
            "cwd": frontend,
            "cmd": ["bun", "run", "test"]
        },
        {
            "name": "frontend: bun run build",
            "cwd": frontend,
            "cmd": ["bun", "run", "build"]
        },
        {
            "name": "frontend: bun run typecheck",
            "cwd": frontend,
            "cmd": ["bun", "run", "typecheck"]
        },
        {
            "name": "frontend: bun run lint",
            "cwd": frontend,
            "cmd": ["bun", "run", "lint"]
        },
    ]

    evidence = REPO_ROOT / ".omo" / "evidence" / "model-registry" / "task-17-gates.txt"
    plan = {
        "root": str(REPO_ROOT),
        "gates": gates,
        "evidence": [str(evidence)],
    }
    if args.dry_run:
        print(json.dumps(plan, default=str))
        return 0
    print(f"Repository root: {REPO_ROOT}")

    output_lines = []
    output_lines.append("=== TASK 17 GATES VERIFICATION REPORT ===")
    output_lines.append("Timestamp: " + subprocess.check_output(["date", "-u"]).decode().strip())
    output_lines.append("")

    all_ok = True

    for gate in gates:
        name = gate["name"]
        cwd = gate["cwd"]
        header = f"--- GATE: {name} (cwd: {cwd}) ---"
        print(header)
        output_lines.append(header)
        res = subprocess.run(gate["cmd"], cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        output_lines.append(f"Exit status: {res.returncode}")
        output_lines.append(res.stdout)
        output_lines.append("")
        if res.returncode != 0:
            all_ok = False
            print(f"FAILED: {name}")
        else:
            print(f"PASSED: {name}")

    output_lines.append("=== SUMMARY ===")
    if all_ok:
        output_lines.append(f"ALL {len(gates)} GATES PASSED (EXIT CODE 0).")
        print(f"\nALL {len(gates)} GATES PASSED!")
    else:
        output_lines.append("SOME GATES FAILED.")
        print("\nSOME GATES FAILED!")

    report_text = "\n".join(output_lines)

    evidence.parent.mkdir(parents=True, exist_ok=True)

    with open(evidence, "w") as f:
        f.write(report_text)

    print(f"Wrote gates report to:\n  {evidence}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
