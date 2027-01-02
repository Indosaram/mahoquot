#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
REPO_ROOT="$(pwd)"

if [[ ${MAHOQUOT_PROXY_DIR+x} ]]; then
  PROXY_DIR="$MAHOQUOT_PROXY_DIR"
else
  PROXY_DIR="."
fi
if [[ ! -f "$PROXY_DIR/Cargo.toml" ]]; then
  echo "Invalid proxy directory: $PROXY_DIR" >&2
  exit 1
fi
PROXY_DIR="$(cd "$PROXY_DIR" && pwd -P)"
echo "==> Using proxy directory: $PROXY_DIR"
# Record source provenance for standalone (release) staging; build.rs, the only
# caller that passes a profile, runs inside the edit loop and skips it.
if [[ -z "${MAHOQUOT_BUILD_PROFILE:-}" ]] && git -C "$PROXY_DIR" rev-parse --show-toplevel >/dev/null 2>&1; then
  git -C "$PROXY_DIR" rev-parse HEAD
  git -C "$PROXY_DIR" status --short
fi

BUILD_TARGET="${MAHOQUOT_BUILD_TARGET:-$(rustc -vV | awk '/^host:/{print $2}')}"
BUILD_PROFILE="${MAHOQUOT_BUILD_PROFILE:-release}"
case "$BUILD_PROFILE" in
  debug) PROFILE_ARGS=() ;;
  release) PROFILE_ARGS=(--release) ;;
  *) echo "Unsupported sidecar profile: $BUILD_PROFILE" >&2; exit 1 ;;
esac
# bash 3.2 (macOS default) treats an empty array as unbound under `set -u`.
set +u
PROFILE_EXPANDED="${PROFILE_ARGS[@]}"
set -u
case "$BUILD_TARGET" in
  aarch64-apple-darwin|x86_64-apple-darwin|x86_64-pc-windows-msvc|x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported sidecar target: $BUILD_TARGET" >&2; exit 1 ;;
esac
# Use the same absolute directory explicitly for the build and copy; never fall
# back to a stale default-target executable. An absolute CARGO_TARGET_DIR (what
# build.rs passes) is already the answer; otherwise Cargo metadata resolves a
# relative value and .cargo/config.toml.
if [[ "${CARGO_TARGET_DIR:-}" == /* ]]; then
  TARGET_DIR="$CARGO_TARGET_DIR"
else
  TARGET_DIR="$(cd "$PROXY_DIR" && cargo metadata --no-deps --format-version 1 |
    bun -e 'console.log(JSON.parse(await Bun.stdin.text()).target_directory)')"
fi
echo "==> Building mahoquot-gateway for target: $BUILD_TARGET ($BUILD_PROFILE)..."
(cd "$PROXY_DIR" && cargo build --manifest-path "$PROXY_DIR/Cargo.toml" \
  $PROFILE_EXPANDED --bin mahoquot-gateway --target "$BUILD_TARGET" --target-dir "$TARGET_DIR")

echo "==> Staging sidecar binary for Tauri bundling..."
mkdir -p crates/monitor-ui/gateways
SOURCE="$TARGET_DIR/$BUILD_TARGET/$BUILD_PROFILE/mahoquot-gateway"
DEST="crates/monitor-ui/gateways/mahoquot-gateway-$BUILD_TARGET"

case "$BUILD_TARGET" in
  *windows*)
    SOURCE="${SOURCE}.exe"
    DEST="${DEST}.exe"
    ;;
esac

# Size and mtime. GNU stat first: BSD stat rejects -c, GNU stat accepts -f.
file_id() { stat -c '%s %.Y' "$1" 2>/dev/null || stat -f '%z %Fm' "$1"; }
file_size() { stat -c '%s' "$1" 2>/dev/null || stat -f '%z' "$1"; }

# Signing changes the staged file, so it cannot be compared with the build
# output directly; the stamp records which output it came from.
STAMP="$DEST.stamp"
SOURCE_ID="$SOURCE $(file_id "$SOURCE")"
if [[ -f "$DEST" && -f "$STAMP" && "$(cat "$STAMP")" == "$SOURCE_ID $(file_size "$DEST")" ]]; then
  echo "==> Sidecar already up to date: $DEST"
  exit 0
fi

# Removing first lets cp clone on APFS and leaves a running sidecar's inode alone.
rm -f "$STAMP" "$DEST"
cp -c "$SOURCE" "$DEST" 2>/dev/null || cp "$SOURCE" "$DEST"

if [[ "$BUILD_TARGET" == *apple* ]]; then
  echo "==> Ad-hoc signing sidecar binary..."
  codesign --force --sign - "$DEST"
fi
echo "$SOURCE_ID $(file_size "$DEST")" > "$STAMP"

echo "==> Gateway sidecar ready at: $DEST"
