#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"

mkdir -p "$BIN_DIR"

echo "[1/2] Building corral-rs + corral-tui-rs (release)..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" --bin corral-rs --bin corral-tui-rs

echo "[2/2] Installing binaries into $BIN_DIR (verify before atomic replacement)..."
host_stage="$(mktemp "$BIN_DIR/.corral-host.XXXXXX")"
tui_stage=""
trap 'rm -f "$host_stage" ${tui_stage:+"$tui_stage"}' EXIT
tui_stage="$(mktemp "$BIN_DIR/.corral-tui.XXXXXX")"
cp "$ROOT_DIR/target/release/corral-rs" "$host_stage"
cp "$ROOT_DIR/target/release/corral-tui-rs" "$tui_stage"
chmod 755 "$host_stage" "$tui_stage"
if [[ "$(uname -s)" == Darwin ]]; then
  bash "$ROOT_DIR/scripts/sign-local-host.sh" "$host_stage" "$BIN_DIR/corral"
  codesign --force --sign - --identifier com.caozc.corral.tui "$tui_stage"
fi
mv -f "$host_stage" "$BIN_DIR/corral-rs"
mv -f "$tui_stage" "$BIN_DIR/corral-tui-rs"
ln -sf "$BIN_DIR/corral-rs" "$BIN_DIR/corral"

echo "Installed:"
ls -la "$BIN_DIR/corral" "$BIN_DIR/corral-rs" "$BIN_DIR/corral-tui-rs"
