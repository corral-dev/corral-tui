#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"

mkdir -p "$BIN_DIR"

echo "[1/2] Building corral-rs + corral-tui-rs (release)..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" --bin corral-rs --bin corral-tui-rs

echo "[2/2] Installing binaries into $BIN_DIR (atomic replace + ad-hoc codesign)..."
rm -f "$BIN_DIR/corral-rs" "$BIN_DIR/corral-tui-rs"
cp "$ROOT_DIR/target/release/corral-rs" "$BIN_DIR/corral-rs"
cp "$ROOT_DIR/target/release/corral-tui-rs" "$BIN_DIR/corral-tui-rs"
if command -v codesign >/dev/null 2>&1; then
  codesign --force --sign - "$BIN_DIR/corral-rs" "$BIN_DIR/corral-tui-rs"
fi
ln -sf "$BIN_DIR/corral-rs" "$BIN_DIR/corral"

echo "Installed:"
ls -la "$BIN_DIR/corral" "$BIN_DIR/corral-rs" "$BIN_DIR/corral-tui-rs"
