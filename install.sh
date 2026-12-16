#!/usr/bin/env bash
# 一键安装纯 Rust 版 corral（无需 Homebrew，零 Python 依赖；适用于 macOS 或 Linux）。
# 用法：curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash
set -euo pipefail

REPO="${CORRAL_REPO:-corral-dev/corral-tui}"
LOCAL_BIN="${CORRAL_BIN_DIR:-${HOME}/.local/bin}"
TMUX_VERSION="3.8"
TMUX_SHA256_ARM64="ec926bbf28ddf55d0dc7c9791d43e03e251ddab392d763f7fbb38d4b8408d051"
TMUX_SHA256_X86_64="e7b92e51d9e9610ce80d1c477da1e6ff6a6398ea6b6b4d4ff7b19cf60f594555"

ORIG_PATH="${PATH}"
mkdir -p "$LOCAL_BIN"
export PATH="${LOCAL_BIN}:${PATH}"

for cmd in curl tar; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "错误：未找到 $cmd，无法下载或解压安装包" >&2
    exit 1
  fi
done

SYSTEM="$(uname -s)"
RAW_ARCH="$(uname -m)"
case "$RAW_ARCH" in
  arm64|aarch64) ARCH="aarch64" ;;
  x86_64|amd64) ARCH="x86_64" ;;
  *)
    echo "错误：暂不支持当前 CPU 架构：${RAW_ARCH}" >&2
    exit 1
    ;;
esac

case "$SYSTEM" in
  Darwin)
    TARGET="${ARCH}-apple-darwin"
    ;;
  Linux)
    TARGET="${ARCH}-unknown-linux-gnu"
    ;;
  *)
    echo "错误：暂不支持当前操作系统：${SYSTEM}" >&2
    exit 1
    ;;
esac

sha256_file() {
  local file="$1"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  else
    echo "错误：未找到 shasum 或 sha256sum，无法校验安装包" >&2
    exit 1
  fi
}

install_macos_tmux() {
  local tmux_arch expected_sha url tmp
  case "$ARCH" in
    aarch64) tmux_arch="arm64"; expected_sha="$TMUX_SHA256_ARM64" ;;
    x86_64) tmux_arch="x86_64"; expected_sha="$TMUX_SHA256_X86_64" ;;
    *)
      echo "错误：无法为架构 ${ARCH} 自动安装 tmux，请手动安装后重试" >&2
      exit 1
      ;;
  esac
  url="https://github.com/mjakob-gh/build-static-tmux/releases/download/v${TMUX_VERSION}/tmux.macos-${tmux_arch}.gz"
  echo "正在下载运行依赖 tmux ${TMUX_VERSION} (macOS ${tmux_arch}) ..."
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN
  curl -fsSL "$url" -o "${tmp}/tmux.gz"
  local actual_sha
  actual_sha="$(sha256_file "${tmp}/tmux.gz")"
  if [ "$actual_sha" != "$expected_sha" ]; then
    echo "错误：tmux 校验和不匹配（期望 ${expected_sha}，实际 ${actual_sha}）" >&2
    exit 1
  fi
  gzip -dc "${tmp}/tmux.gz" > "${LOCAL_BIN}/tmux"
  chmod 755 "${LOCAL_BIN}/tmux"
  "${LOCAL_BIN}/tmux" -V >/dev/null
}

# tmux 是硬依赖（会话托管、内嵌面板、断线保活全部建立在 tmux 之上）
if ! command -v tmux >/dev/null 2>&1; then
  if [ "$SYSTEM" = "Darwin" ]; then
    install_macos_tmux
  else
    echo "错误：corral 需要 tmux 才能运行，请先安装" >&2
    echo "  Debian/Ubuntu:  sudo apt install tmux" >&2
    echo "  Fedora:         sudo dnf install tmux" >&2
    exit 1
  fi
fi

VERSION="${CORRAL_VERSION:-}"
if [ -n "$VERSION" ] && [ "${VERSION#v}" = "$VERSION" ]; then VERSION="v${VERSION}"; fi
if [ -z "$VERSION" ]; then
  VERSION="$(
    curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1
  )"
fi
if [ -z "$VERSION" ]; then
  echo "错误：无法从 GitHub Releases 解析最新版本号（可手动指定 CORRAL_VERSION=vX.Y.Z）" >&2
  exit 1
fi

VERSION_NUMBER="${VERSION#v}"
ARCHIVE="corral-${VERSION_NUMBER}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
ARCHIVE_URL="${CORRAL_ARCHIVE_URL:-${BASE_URL}/${ARCHIVE}}"
SUMS_URL="${CORRAL_SUMS_URL:-${BASE_URL}/SHA256SUMS}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "正在下载 corral ${VERSION} (${TARGET}) ..."
curl -fsSL "$ARCHIVE_URL" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "$SUMS_URL" -o "${TMP_DIR}/SHA256SUMS"

EXPECTED_SHA="$(awk -v name="$ARCHIVE" '$2 == name || $2 == "*" name {print $1; exit}' "${TMP_DIR}/SHA256SUMS")"
if [ -z "$EXPECTED_SHA" ]; then
  echo "错误：SHA256SUMS 中未找到 ${ARCHIVE} 的校验记录" >&2
  exit 1
fi
ACTUAL_SHA="$(sha256_file "${TMP_DIR}/${ARCHIVE}")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  echo "错误：${ARCHIVE} SHA-256 校验失败（期望 ${EXPECTED_SHA}，实际 ${ACTUAL_SHA}）" >&2
  exit 1
fi

echo "校验通过，正在安装到 ${LOCAL_BIN} ..."
mkdir -p "${TMP_DIR}/extract"
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}/extract"

CORRAL_BIN_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral | head -n 1)"
if [ -z "$CORRAL_BIN_SRC" ]; then
  CORRAL_BIN_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral-rs | head -n 1)"
fi
CORRAL_TUI_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral-tui-rs | head -n 1)"
if [ -z "$CORRAL_BIN_SRC" ] || [ -z "$CORRAL_TUI_SRC" ]; then
  echo "错误：压缩包 ${ARCHIVE} 缺少 corral 或 corral-tui-rs 二进制" >&2
  exit 1
fi

rm -f "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"
install -m 755 "$CORRAL_BIN_SRC" "${LOCAL_BIN}/corral"
install -m 755 "$CORRAL_TUI_SRC" "${LOCAL_BIN}/corral-tui-rs"
ln -sf "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"

PLUGINS_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type d -name plugins | head -n 1 || true)"
if [ -n "$PLUGINS_SRC" ] && [ -d "$PLUGINS_SRC" ]; then
  SHARE_DIR="${CORRAL_SHARE_DIR:-${XDG_DATA_HOME:-${HOME}/.local/share}/corral}"
  mkdir -p "$SHARE_DIR"
  rm -rf "${SHARE_DIR}/plugins"
  cp -R "$PLUGINS_SRC" "${SHARE_DIR}/plugins"
  "${LOCAL_BIN}/corral" plugin sync --quiet >/dev/null 2>&1 || true
fi

"${LOCAL_BIN}/corral" --version

case ":${ORIG_PATH}:" in
  *":${LOCAL_BIN}:"*)
    echo "安装完成，运行 corral 或 corral tui 开始使用。"
    ;;
  *)
    echo ""
    echo "安装完成，但 ${LOCAL_BIN} 不在 PATH 中。"
    echo "请将以下内容加入你的 shell 配置文件（如 ~/.bashrc 或 ~/.zshrc）后重新打开终端："
    echo "  export PATH=\"${LOCAL_BIN}:\$PATH\""
    ;;
esac
