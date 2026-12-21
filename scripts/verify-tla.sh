#!/usr/bin/env bash
set -euo pipefail

export TMPDIR="${TLA_TMP_DIR:-$HOME/tmp}"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TLA_DIR="$ROOT_DIR/formal/tla"
EVIDENCE_DIR="$ROOT_DIR/formal/evidence"
TLA_JAR="${TLA_JAR:-$HOME/.local/lib/tla/tla2tools.jar}"
TMP_DIR="${TLA_TMP_DIR:-$HOME/tmp}"
META_DIR="${TLA_META_DIR:-$TMP_DIR/tlc-meta}"
WORKERS="${TLC_WORKERS:-6}"

mkdir -p "$TMP_DIR" "$META_DIR" "$EVIDENCE_DIR"

if [[ ! -f "$TLA_JAR" ]]; then
  echo "ERROR: tla2tools.jar not found at $TLA_JAR" >&2
  exit 1
fi

run_tlc() {
  local spec="$1"
  local cfg="$2"
  local log="$3"
  local expect_fail="${4:-0}"
  local extra_flags=()
  if [[ "${TLC_DEADLOCK:-1}" == "0" ]]; then
    extra_flags+=("-deadlock")
  fi

  local run_meta="$META_DIR/$(basename "$spec" .tla)-$(basename "$cfg" .cfg)-$$"
  mkdir -p "$run_meta"

  set +e
  (
    cd "$TLA_DIR"
    java -XX:-UsePerfData -Djava.io.tmpdir="$TMP_DIR" -Xmx4g \
      -cp "$TLA_JAR" tlc2.TLC \
      -workers "$WORKERS" \
      -metadir "$run_meta" \
      -cleanup \
      "${extra_flags[@]}" \
      -config "$cfg" \
      "$spec"
  ) > "$log" 2>&1
  local rc=$?
  set -e
  rm -rf "$run_meta" "$TMP_DIR"/tlc-[0-9]*
  rm -f "$TLA_DIR"/*_TTrace_*.tla "$TLA_DIR"/*_TTrace_*.bin

  if [[ "$expect_fail" == "1" ]]; then
    if [[ "$rc" -ne 0 ]]; then
      echo "[PASS-NEG] $spec ($cfg) caught expected violation (exit=$rc) -> $log"
      return 0
    else
      echo "[FAIL-NEG] $spec ($cfg) unexpectedly passed with exit=0 -> $log" >&2
      return 1
    fi
  else
    if [[ "$rc" -eq 0 ]]; then
      echo "[PASS] $spec ($cfg) -> $log"
      return 0
    else
      echo "[FAIL] $spec ($cfg) failed with exit=$rc -> $log" >&2
      tail -n 40 "$log" >&2
      return "$rc"
    fi
  fi
}

if [[ $# -ge 2 ]]; then
  SPEC="$1"
  CFG="$2"
  LOG="${3:-$EVIDENCE_DIR/$(basename "$SPEC" .tla).tlc.log}"
  EXPECT_FAIL="${4:-0}"
  run_tlc "$SPEC" "$CFG" "$LOG" "$EXPECT_FAIL"
  exit $?
fi

FAILED=0
for cfg in "$TLA_DIR"/*.cfg; do
  [[ -e "$cfg" ]] || continue
  base="$(basename "$cfg" .cfg)"
  if [[ "$base" == *_Neg ]]; then
    mod="${base%_Neg}"
    if [[ -f "$TLA_DIR/${mod}.tla" ]]; then
      run_tlc "${mod}.tla" "${base}.cfg" "$EVIDENCE_DIR/${base}.tlc.log" 1 || FAILED=1
    fi
  elif [[ "$base" == *Trace ]]; then
    if [[ -f "$TLA_DIR/${base}.tla" ]]; then
      TLC_DEADLOCK=0 run_tlc "${base}.tla" "${base}.cfg" "$EVIDENCE_DIR/${base}.trace.log" 0 || FAILED=1
    fi
  else
    if [[ -f "$TLA_DIR/${base}.tla" ]]; then
      run_tlc "${base}.tla" "${base}.cfg" "$EVIDENCE_DIR/${base}.tlc.log" 0 || FAILED=1
    fi
  fi
done
exit "$FAILED"
