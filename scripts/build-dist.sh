#!/usr/bin/env bash
# Build pure-Rust release tarballs (corral-rs + corral-tui-rs + corral symlink)
# for every target this host can produce.
#
# Output archive naming:
#   corral-${VERSION}-${TARGET}.tar.gz  (macOS / Linux)
#   corral-${VERSION}-x86_64-pc-windows-gnu.zip  (Windows native TUI)
# where TARGET is one of:
#   - aarch64-apple-darwin
#   - x86_64-apple-darwin
#   - x86_64-unknown-linux-gnu
#   - aarch64-unknown-linux-gnu
#   - x86_64-pc-windows-gnu
#
# Targets that could not be built on this host are listed in OUT/not-built.txt.
#
# Usage: bash scripts/build-dist.sh OUT_DIR
set -euo pipefail

OUT="${1:?usage: build-dist.sh OUT_DIR}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [ -x "$HOME/.cargo/bin/rustc" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

command -v cargo >/dev/null || { echo "error: cargo not found; install Rust toolchain" >&2; exit 1; }
mkdir -p "$OUT"

VERSION="$(python3 - <<'PY'
import pathlib, tomllib
data = tomllib.loads(pathlib.Path("corral-rs/Cargo.toml").read_text(encoding="utf-8"))
print(data["workspace"]["package"]["version"])
PY
)"

NOT_BUILT=()
BUILT=0

stage_official_plugins() {
  local dest="$1/plugins"
  mkdir -p "$dest"
  for name in workflow smartlist subswap a2a; do
    if [ -f "plugins/${name}/plugin.json" ]; then
      mkdir -p "${dest}/${name}"
      tar -C "plugins/${name}" \
        --exclude='.venv' \
        --exclude='__pycache__' \
        --exclude='.pytest_cache' \
        --exclude='tests' \
        --exclude='*.pyc' \
        --exclude='.DS_Store' \
        -cf - . | tar -C "${dest}/${name}" -xf -
    fi
  done
}

package_target() {
  local target="$1"
  local builder="${2:-cargo}"
  echo "==> Building ${target} (via ${builder})"
  if [ "$builder" = "cargo-zigbuild" ]; then
    cargo zigbuild --release --manifest-path corral-rs/Cargo.toml --bin corral-rs --bin corral-tui-rs --target "$target"
  else
    cargo build --release --manifest-path corral-rs/Cargo.toml --bin corral-rs --bin corral-tui-rs --target "$target"
  fi
  local target_dir="${CARGO_TARGET_DIR:-corral-rs/target}"
  local stage
  stage="$(mktemp -d)"
  cp "${target_dir}/${target}/release/corral-rs" "$stage/corral"
  cp "${target_dir}/${target}/release/corral-tui-rs" "$stage/corral-tui-rs"
  chmod 755 "$stage/corral" "$stage/corral-tui-rs"
  if [[ "$target" == *-apple-darwin ]] && command -v codesign >/dev/null 2>&1; then
    local sign_id="${CORRAL_CLI_CODESIGN_IDENTITY:-Developer ID Application}"
    if security find-identity -v -p codesigning 2>/dev/null | grep -q "$sign_id"; then
      codesign --force --options runtime --timestamp --identifier com.caozc.corral.cli --sign "$sign_id" "$stage/corral"
      codesign --force --options runtime --timestamp --identifier com.caozc.corral.tui --sign "$sign_id" "$stage/corral-tui-rs"
    fi
  fi
  ln -s corral "$stage/corral-rs"
  stage_official_plugins "$stage"
  tar -C "$stage" -czf "${OUT}/corral-${VERSION}-${target}.tar.gz" corral corral-rs corral-tui-rs plugins
  rm -rf "$stage"
  BUILT=$((BUILT + 1))
}

package_windows_tui() {
  local target="x86_64-pc-windows-gnu"
  echo "==> Building ${target} (corral-tui-rs.exe via mingw-w64)"
  CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    cargo build --release --manifest-path corral-rs/Cargo.toml -p corral-tui --bin corral-tui-rs --target "$target"
  local target_dir="${CARGO_TARGET_DIR:-corral-rs/target}"
  local stage
  stage="$(mktemp -d)"
  cp "${target_dir}/${target}/release/corral-tui-rs.exe" "$stage/corral-tui-rs.exe"
  printf '@echo off\r\n"%%~dp0corral-tui-rs.exe" %%*\r\n' > "$stage/corral.cmd"
  (cd "$stage" && zip -q -r "${OUT}/corral-${VERSION}-${target}.zip" corral-tui-rs.exe corral.cmd)
  rm -rf "$stage"
  BUILT=$((BUILT + 1))
}

have_rustup_target() {
  local target="$1"
  if command -v rustup >/dev/null 2>&1; then
    rustup target list --installed | grep -qx "$target" && return 0
    rustup target add "$target" >/dev/null 2>&1 && return 0
  fi
  return 1
}

have_zigbuild() {
  command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1
}

case "$(uname -s)" in
  Darwin)
    for target in aarch64-apple-darwin x86_64-apple-darwin; do
      if have_rustup_target "$target"; then
        package_target "$target" cargo
      else
        NOT_BUILT+=("$target (install rustup target $target)")
      fi
    done
    if have_zigbuild; then
      for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
        if have_rustup_target "$target"; then
          package_target "$target" cargo-zigbuild
        else
          NOT_BUILT+=("$target (install rustup target $target)")
        fi
      done
    else
      NOT_BUILT+=("x86_64-unknown-linux-gnu (install zig + cargo-zigbuild or build in CI)")
      NOT_BUILT+=("aarch64-unknown-linux-gnu (install zig + cargo-zigbuild or build in CI)")
    fi
    if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1 && command -v zip >/dev/null 2>&1; then
      if have_rustup_target "x86_64-pc-windows-gnu"; then
        package_windows_tui
      else
        NOT_BUILT+=("x86_64-pc-windows-gnu (install rustup target x86_64-pc-windows-gnu)")
      fi
    else
      NOT_BUILT+=("x86_64-pc-windows-gnu (install mingw-w64 + zip)")
    fi
    ;;
  Linux)
    HOST_ARCH="$(uname -m)"
    case "$HOST_ARCH" in
      x86_64|amd64) HOST_TARGET="x86_64-unknown-linux-gnu"; OTHER_TARGET="aarch64-unknown-linux-gnu" ;;
      aarch64|arm64) HOST_TARGET="aarch64-unknown-linux-gnu"; OTHER_TARGET="x86_64-unknown-linux-gnu" ;;
      *) echo "error: unsupported Linux arch $HOST_ARCH" >&2; exit 1 ;;
    esac
    package_target "$HOST_TARGET" cargo
    if have_zigbuild && have_rustup_target "$OTHER_TARGET"; then
      package_target "$OTHER_TARGET" cargo-zigbuild
    else
      NOT_BUILT+=("$OTHER_TARGET (install zig + cargo-zigbuild or build in CI)")
    fi
    NOT_BUILT+=("aarch64-apple-darwin (build on macOS)")
    NOT_BUILT+=("x86_64-apple-darwin (build on macOS)")
    ;;
  *)
    echo "error: unsupported build platform $(uname -s)" >&2
    exit 1
    ;;
esac

if [ "${#NOT_BUILT[@]}" -gt 0 ]; then
  printf '%s\n' "${NOT_BUILT[@]}" > "$OUT/not-built.txt"
else
  : > "$OUT/not-built.txt"
fi
echo "==> Built ${BUILT} pure-Rust archive(s) in ${OUT}${NOT_BUILT:+; not built: ${#NOT_BUILT[@]} target(s)}"
