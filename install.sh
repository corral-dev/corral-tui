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

resolve_binary_path() {
  local path="$1"
  while [ -L "$path" ]; do
    local target dir
    target="$(readlink "$path")"
    case "$target" in
      /*) path="$target" ;;
      *) dir="$(cd "$(dirname "$path")" && pwd -P)"; path="${dir}/${target}" ;;
    esac
  done
  [ -f "$path" ] && printf '%s\n' "$path"
  return 0
}

codesign_metadata() {
  /usr/bin/codesign -dv --verbose=4 "$1" 2>&1 || true
}

codesign_team() {
  sed -n 's/^TeamIdentifier=//p' <<<"$1" | grep -v '^not set$' || true
}

codesign_identifier() {
  sed -n 's/^Identifier=//p' <<<"$1" | head -n 1
}

codesign_developer_id() {
  grep -q '^Authority=Developer ID Application:' <<<"$1"
}

verify_macos_bundle_continuity() {
  local candidate="$1" existing="$2"
  [ "$(uname -s)" = "Darwin" ] || return 0
  if ! command -v codesign >/dev/null 2>&1; then
    echo "错误：macOS 安装需要 codesign 校验签名连续性" >&2
    exit 1
  fi
  local new_meta new_team new_id
  new_meta="$(codesign_metadata "$candidate")"
  new_team="$(codesign_team "$new_meta")"
  new_id="$(codesign_identifier "$new_meta")"
  if codesign_developer_id "$new_meta" && [ "$new_id" = "com.caozc.corral.host" ] && \
     [ -n "$new_team" ] && \
     /usr/bin/codesign --verify --deep --strict \
       -R='identifier "com.caozc.corral.host" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' \
       "$candidate" >/dev/null 2>&1; then
    :
  elif [ "${CORRAL_CLI_ALLOW_UNSIGNED:-0}" = "1" ]; then
    echo "警告：CORRAL_CLI_ALLOW_UNSIGNED=1 允许安装未签名/ad-hoc 的 CorralHost.app；升级后 macOS 可能再次询问本地网络权限" >&2
    return 0
  else
    echo "错误：macOS 安装包中的 CorralHost.app 必须由 Developer ID 签名且 identifier 为 com.caozc.corral.host（当前：${new_id:-未签名}），拒绝替换" >&2
    exit 1
  fi
  [ -d "$existing" ] || return 0
  local old_meta old_team old_req
  old_meta="$(codesign_metadata "$existing")"
  old_team="$(codesign_team "$old_meta")"
  if codesign_developer_id "$old_meta"; then
    if [ -n "$old_team" ] && [ "$old_team" != "$new_team" ]; then
      echo "错误：拒绝用签名团队 ${new_team} 的 CorralHost.app 替换已安装的 ${old_team} 签名版本" >&2
      exit 1
    fi
    old_req="$(/usr/bin/codesign -dr- "$existing" 2>&1 | sed -n 's/^designated => //p')"
    if [ -n "$old_req" ] && \
       ! /usr/bin/codesign --verify --deep --strict -R="$old_req" "$candidate" >/dev/null 2>&1; then
      echo "错误：拒绝用不同 designated requirement 的 CorralHost.app 替换已安装版本" >&2
      exit 1
    fi
  fi
}

verify_macos_signing_continuity() {
  local candidate="$1" existing="$2"
  [ "$(uname -s)" = "Darwin" ] || return 0
  if ! command -v codesign >/dev/null 2>&1; then
    echo "错误：macOS 安装需要 codesign 校验签名连续性" >&2
    exit 1
  fi
  local new_meta new_team new_id
  new_meta="$(codesign_metadata "$candidate")"
  new_team="$(codesign_team "$new_meta")"
  new_id="$(codesign_identifier "$new_meta")"
  if codesign_developer_id "$new_meta" && [ "$new_id" = "com.caozc.corral.cli" ] && \
     [ -n "$new_team" ] && \
     /usr/bin/codesign --verify --strict \
       -R='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' \
       "$candidate" >/dev/null 2>&1; then
    :
  elif [ "${CORRAL_CLI_ALLOW_UNSIGNED:-0}" = "1" ]; then
    echo "警告：CORRAL_CLI_ALLOW_UNSIGNED=1 允许安装未签名/ad-hoc 的 corral；升级后 macOS 可能再次询问本地网络权限" >&2
    return 0
  else
    echo "错误：macOS 安装包必须由 Developer ID 签名且 identifier 为 com.caozc.corral.cli（当前：${new_id:-未签名}），拒绝替换；仅本地开发可设置 CORRAL_CLI_ALLOW_UNSIGNED=1" >&2
    exit 1
  fi
  local old_path old_meta old_team old_req
  old_path="$(resolve_binary_path "$existing")"
  [ -n "$old_path" ] || return 0
  old_meta="$(codesign_metadata "$old_path")"
  old_team="$(codesign_team "$old_meta")"
  if codesign_developer_id "$old_meta"; then
    if [ -n "$old_team" ] && [ "$old_team" != "$new_team" ]; then
      echo "错误：拒绝用签名团队 ${new_team} 的二进制替换已安装的 ${old_team} 签名 corral" >&2
      exit 1
    fi
    old_req="$(/usr/bin/codesign -dr- "$old_path" 2>&1 | sed -n 's/^designated => //p')"
    if [ -n "$old_req" ] && \
       ! /usr/bin/codesign --verify --strict -R="$old_req" "$candidate" >/dev/null 2>&1; then
      echo "错误：拒绝用不同 designated requirement 的二进制替换已安装的 corral" >&2
      exit 1
    fi
  fi
}

reconcile_remote_autostart() {
  [ "$(uname -s)" = "Darwin" ] || return 0
  [ "${CORRAL_REMOTE_NO_SPAWN:-}" = "1" ] && return 0
  local plist="${HOME}/Library/LaunchAgents/com.x0c.corral.remote.plist"
  [ -f "$plist" ] || return 0
  local status
  status="$("${LOCAL_BIN}/corral" remote status --json --compact 2>/dev/null || true)"
  [[ "$status" == *'"running":true'* ]] || return 0
  case "$status" in
    *'"wanted":true'*)
      "${LOCAL_BIN}/corral" remote on --quiet >/dev/null 2>&1 || true
      ;;
  esac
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

CORRAL_HOST_APP_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type d -name 'CorralHost.app' | head -n 1 || true)"
CORRAL_TUI_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral-tui-rs | head -n 1)"
if [ -z "$CORRAL_TUI_SRC" ]; then
  echo "错误：压缩包 ${ARCHIVE} 缺少 corral-tui-rs 二进制" >&2
  exit 1
fi

if [ "$SYSTEM" = "Darwin" ] && [ -n "$CORRAL_HOST_APP_SRC" ] && [ -f "${CORRAL_HOST_APP_SRC}/Contents/MacOS/corral" ]; then
  HOST_APP_DEST="${CORRAL_HOST_APP_PATH:-${HOME}/Library/Application Support/Corral/CorralHost.app}"
  verify_macos_bundle_continuity "$CORRAL_HOST_APP_SRC" "$HOST_APP_DEST"
  HOST_APP_PARENT="$(dirname "$HOST_APP_DEST")"
  mkdir -p "$HOST_APP_PARENT"
  STAGE_HOST_DIR="$(mktemp -d "${HOST_APP_PARENT}/.CorralHost.stage.XXXXXX")"
  BACKUP_HOST_APP="${HOST_APP_PARENT}/.CorralHost.prev.$$"
  ditto "$CORRAL_HOST_APP_SRC" "${STAGE_HOST_DIR}/CorralHost.app"
  chmod 755 "${STAGE_HOST_DIR}/CorralHost.app/Contents/MacOS/corral"
  rm -rf "$BACKUP_HOST_APP"
  if [ -e "$HOST_APP_DEST" ]; then
    mv "$HOST_APP_DEST" "$BACKUP_HOST_APP"
  fi
  if ! mv "${STAGE_HOST_DIR}/CorralHost.app" "$HOST_APP_DEST"; then
    [ -e "$BACKUP_HOST_APP" ] && mv "$BACKUP_HOST_APP" "$HOST_APP_DEST" || true
    rm -rf "$STAGE_HOST_DIR"
    echo "错误：无法将 CorralHost.app 原子替换到 ${HOST_APP_DEST}" >&2
    exit 1
  fi
  rm -rf "$STAGE_HOST_DIR" "$BACKUP_HOST_APP"
  LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
  if [ -x "$LSREGISTER" ]; then
    "$LSREGISTER" -f "$HOST_APP_DEST" >/dev/null 2>&1 || true
  fi
  rm -f "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"
  ln -sf "${HOST_APP_DEST}/Contents/MacOS/corral" "${LOCAL_BIN}/corral"
  ln -sf "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"
  install -m 755 "$CORRAL_TUI_SRC" "${LOCAL_BIN}/corral-tui-rs"
else
  CORRAL_BIN_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral | head -n 1)"
  if [ -z "$CORRAL_BIN_SRC" ]; then
    CORRAL_BIN_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type f -name corral-rs | head -n 1)"
  fi
  if [ -z "$CORRAL_BIN_SRC" ]; then
    echo "错误：压缩包 ${ARCHIVE} 缺少 corral 二进制" >&2
    exit 1
  fi
  if [ "$SYSTEM" = "Darwin" ]; then
    verify_macos_signing_continuity "$CORRAL_BIN_SRC" "${LOCAL_BIN}/corral"
  fi
  rm -f "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"
  install -m 755 "$CORRAL_BIN_SRC" "${LOCAL_BIN}/corral"
  install -m 755 "$CORRAL_TUI_SRC" "${LOCAL_BIN}/corral-tui-rs"
  ln -sf "${LOCAL_BIN}/corral" "${LOCAL_BIN}/corral-rs"
fi

PLUGINS_SRC="$(find "${TMP_DIR}/extract" -maxdepth 2 -type d -name plugins | head -n 1 || true)"
if [ -n "$PLUGINS_SRC" ] && [ -d "$PLUGINS_SRC" ]; then
  SHARE_DIR="${CORRAL_SHARE_DIR:-${XDG_DATA_HOME:-${HOME}/.local/share}/corral}"
  mkdir -p "$SHARE_DIR"
  rm -rf "${SHARE_DIR}/plugins"
  cp -R "$PLUGINS_SRC" "${SHARE_DIR}/plugins"
  "${LOCAL_BIN}/corral" plugin sync --quiet >/dev/null 2>&1 || true
fi

"${LOCAL_BIN}/corral" --version
reconcile_remote_autostart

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
