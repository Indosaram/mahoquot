#!/usr/bin/env bash
# Deploy mahoquot-gateway to the remote host from a commit that is on origin.
#
#   scripts/remote-gateway/deploy.sh [ref]     # default ref: origin/main
#
# The remote builds from its own clean clone checked out at that exact commit,
# so the running binary can always be traced back to history. A clone with local
# edits is refused: hand edits on the host are how production drifted from the
# repository before. The deployed commit is written next to the binary
# (`mahoquot-gateway.commit`), the previous binary is kept as a backup, and a
# failed health check restores it.
#
# Env: MAHOQUOT_REMOTE_HOST (default 100.91.254.71, also the gateway bind address)
#      MAHOQUOT_REMOTE_PORT (default 18801)
set -euo pipefail
cd "$(dirname "$0")/../.."

host="${MAHOQUOT_REMOTE_HOST:-100.91.254.71}"
port="${MAHOQUOT_REMOTE_PORT:-18801}"
ref="${1:-origin/main}"

git fetch -q origin
sha="$(git rev-parse --verify "$ref^{commit}")"
if [[ -z "$(git branch -r --contains "$sha")" ]]; then
  echo "refusing: $sha is not on any origin branch; push it first" >&2
  exit 1
fi
url="$(git remote get-url origin)"
echo "==> deploying $(git log -1 --format='%h %s' "$sha") to $host"

ssh -o BatchMode=yes "$host" bash -s -- "$sha" "$url" "$host" "$port" <<'REMOTE'
set -euo pipefail
sha="$1" url="$2" host="$3" port="$4"
src="$HOME/mahoquot"
bin="$HOME/.local/bin/mahoquot-gateway"

[[ -d "$src/.git" ]] || git clone -q "$url" "$src"
cd "$src"
if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
  echo "refusing: $src has local edits; land them in the repository instead" >&2
  git status --short >&2
  exit 1
fi
git fetch -q origin
git checkout -q --detach "$sha"
RUSTC_WRAPPER="" cargo build --release --locked -p mahoquot-gateway

previous="$(cat "$bin.commit" 2>/dev/null || echo unknown)"
backup="$bin.bak-$(date +%Y%m%d-%H%M%S)-${previous:0:7}"
cp -p "$bin" "$backup"
install -m 755 target/release/mahoquot-gateway "$bin.new"
mv -f "$bin.new" "$bin"
if [[ -f scripts/remote-gateway/claude-oauth-reauth.mjs ]]; then
  install -m 755 scripts/remote-gateway/claude-oauth-reauth.mjs "$HOME/.local/bin/claude-oauth-reauth.mjs.new"
  mv -f "$HOME/.local/bin/claude-oauth-reauth.mjs.new" "$HOME/.local/bin/claude-oauth-reauth.mjs"
fi
echo "$sha" > "$bin.commit"
systemctl --user restart mahoquot-gateway

healthy() {
  for _ in $(seq 30); do
    [[ "$(curl -s -o /dev/null -w '%{http_code}' -m 2 "http://$host:$port/healthz")" == 200 ]] && return 0
    sleep 1
  done
  return 1
}
if ! healthy; then
  echo "health check failed; restoring $backup" >&2
  cp -p "$backup" "$bin"
  echo "$previous" > "$bin.commit"
  systemctl --user restart mahoquot-gateway
  exit 1
fi

# Keep the five newest backups; each is a full binary.
ls -1t "$bin".bak-* 2>/dev/null | tail -n +6 | xargs -r rm -f
echo "==> $host is serving $sha (backup: $(basename "$backup"))"
REMOTE
