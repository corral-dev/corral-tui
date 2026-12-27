#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
HOST_APP="${CORRAL_HOST_APP_PATH:-${HOME}/Library/Application Support/Corral/CorralHost.app}"

mkdir -p "$BIN_DIR"

echo "[1/2] Building corral-rs + corral-tui-rs (release)..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" --bin corral-rs --bin corral-tui-rs

echo "[2/2] Installing binaries into $BIN_DIR (verify before atomic replacement)..."
tui_stage="$(mktemp "$BIN_DIR/.corral-tui.XXXXXX")"
build_tmp=""
trap 'rm -f "$tui_stage"; [[ -n "$build_tmp" ]] && rm -rf "$build_tmp"' EXIT
cp "$ROOT_DIR/target/release/corral-tui-rs" "$tui_stage"
chmod 755 "$tui_stage"

if [[ "$(uname -s)" == Darwin ]]; then
  VERSION="$(python3 - "$ROOT_DIR/Cargo.toml" <<'PY'
import pathlib, sys, tomllib
data = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
print(data["workspace"]["package"]["version"])
PY
)"
  build_tmp="$(mktemp -d)"
  bash "$ROOT_DIR/scripts/package-macos-host-app.sh" build     "$ROOT_DIR/target/release/corral-rs" "$VERSION" "$build_tmp/CorralHost.app" --no-timestamp
  bash "$ROOT_DIR/scripts/package-macos-host-app.sh" install     "$build_tmp/CorralHost.app" "$HOST_APP"
  codesign --force --sign - --identifier com.caozc.corral.tui "$tui_stage"
  rm -f "$BIN_DIR/corral" "$BIN_DIR/corral-rs"
  ln -sf "$HOST_APP/Contents/MacOS/corral" "$BIN_DIR/corral"
  ln -sf "$BIN_DIR/corral" "$BIN_DIR/corral-rs"
  mv -f "$tui_stage" "$BIN_DIR/corral-tui-rs"
else
  host_stage="$(mktemp "$BIN_DIR/.corral-host.XXXXXX")"
  cp "$ROOT_DIR/target/release/corral-rs" "$host_stage"
  chmod 755 "$host_stage"
  mv -f "$host_stage" "$BIN_DIR/corral"
  mv -f "$tui_stage" "$BIN_DIR/corral-tui-rs"
  ln -sf "$BIN_DIR/corral" "$BIN_DIR/corral-rs"
fi

echo "Installed:"
ls -la "$BIN_DIR/corral" "$BIN_DIR/corral-rs" "$BIN_DIR/corral-tui-rs"
