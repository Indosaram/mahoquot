#!/usr/bin/env bash
set -euo pipefail

export TMPDIR="${TLA_TMP_DIR:-$HOME/tmp}"
export PATH="$HOME/.cargo/bin:$PATH"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

mkdir -p "$TMPDIR/tlc-meta" formal/evidence

echo "=== [1/4] TLA+ Model Checking (Positive + Negative Specs) ==="
./scripts/verify-tla.sh

echo "=== [2/4] Trace Validation (Live Rust Tests -> NDJSON -> TLA+ Gen -> TLC Replay) ==="
MAHOQUOT_TLA_TRACE="$ROOT_DIR/formal/evidence/AccountQuotaScheduler.trace.ndjson" \
  cargo test -p mahoquot-router --features tla-trace emit_account_quota_scheduler_trace --quiet
MAHOQUOT_TLA_TRACE="$ROOT_DIR/formal/evidence/TokenRefresh.trace.ndjson" \
  cargo test -p mahoquot-providers --features tla-trace emit_token_refresh_trace --quiet
MAHOQUOT_TLA_TRACE_EGRESS="$ROOT_DIR/formal/evidence/EgressRelay.trace.ndjson" \
MAHOQUOT_TLA_TRACE_AUTH="$ROOT_DIR/formal/evidence/AuthGate.trace.ndjson" \
  cargo test -p mahoquot-gateway --test tla_trace_validation --features tla-trace -- --test-threads=1 --quiet

python3 "$ROOT_DIR/scripts/ndjson-to-tla.py"

TLC_DEADLOCK=0 ./scripts/verify-tla.sh AccountQuotaSchedulerTrace.tla AccountQuotaSchedulerTrace.cfg formal/evidence/AccountQuotaScheduler.trace.log 0
TLC_DEADLOCK=0 ./scripts/verify-tla.sh TokenRefreshTrace.tla TokenRefreshTrace.cfg formal/evidence/TokenRefresh.trace.log 0
TLC_DEADLOCK=0 ./scripts/verify-tla.sh EgressRelayTrace.tla EgressRelayTrace.cfg formal/evidence/EgressRelay.trace.log 0
TLC_DEADLOCK=0 ./scripts/verify-tla.sh AuthGateTrace.tla AuthGateTrace.cfg formal/evidence/AuthGate.trace.log 0

echo "=== [3/4] Regression Tests ==="
cargo test -p mahoquot-gateway \
  --test f001_scheduler_reservation \
  --test f002_minimum_hold \
  --test f003_revoked_scoped_key \
  --test f004_proxy_overflow \
  --test t27_scoped_key_enforcement \
  -- --test-threads=1 --quiet

echo "=== [4/4] Kani Code-Level Formal Verification ==="
cargo kani -p mahoquot-types --output-format terse > formal/evidence/kani-types.log 2>&1
echo "[PASS] Kani mahoquot-types -> formal/evidence/kani-types.log"
cargo kani -p mahoquot-router --output-format terse > formal/evidence/kani-router.log 2>&1
echo "[PASS] Kani mahoquot-router -> formal/evidence/kani-router.log"
cargo kani -p mahoquot-providers --harness kani_refresh_error_is_auth_failure --output-format terse > formal/evidence/kani-providers.log 2>&1
echo "[PASS] Kani mahoquot-providers -> formal/evidence/kani-providers.log"
cargo kani -p mahoquot-gateway --lib --output-format terse > formal/evidence/kani-gateway.log 2>&1
echo "[PASS] Kani mahoquot-gateway -> formal/evidence/kani-gateway.log"

echo "=== ALL FORMAL VERIFICATION GATES PASSED ==="
