#!/usr/bin/env bash
# 从本仓库编译并安装纯 Rust 版 corral（corral-rs + corral-tui-rs）到 ~/.local/bin。
# 同步更新本地 skills，并在远程服务运行中时无损重启。
#
# 用法（在任意目录）：
#   bash /path/to/corral/cli/scripts/dev-install.sh
# 或：
#   cd cli && bash scripts/dev-install.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [[ ! -f "$ROOT/corral-rs/Cargo.toml" || ! -f "$ROOT/corral-rs/scripts/install-local.sh" ]]; then
  echo "错误：未找到 corral-rs 源码树（需要 corral-rs/Cargo.toml 与 corral-rs/scripts/install-local.sh）: $ROOT" >&2
  exit 1
fi

if [[ -d "${HOME}/.cargo/bin" ]]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi
if ! command -v cargo >/dev/null 2>&1; then
  echo "错误：未找到 cargo，请先安装 Rust 工具链。" >&2
  exit 1
fi

BIN_DIR="${HOME}/.local/bin"
bash "$ROOT/corral-rs/scripts/install-local.sh"

CORRAL_BIN="${BIN_DIR}/corral"
echo ""
echo "校验已安装版本："
"$CORRAL_BIN" --version

echo ""
echo "==> 同步 Corral Skills..."
if ! "$CORRAL_BIN" skills install; then
  echo "警告：corral skills install 执行失败（可稍后手动重试）" >&2
fi

REMOTE_RUNNING="$("$CORRAL_BIN" remote status --json 2>/dev/null | python3 -c '
import json, sys
try:
    payload = json.load(sys.stdin)
    data = payload.get("data") if isinstance(payload, dict) and isinstance(payload.get("data"), dict) else payload
    print("1" if isinstance(data, dict) and data.get("running") else "")
except Exception:
    pass
' || true)"

if [[ -n "$REMOTE_RUNNING" ]]; then
  echo "==> 重启运行中的 remote 服务（不影响保活 tmux 会话）..."
  if [[ "$(uname -s)" == "Darwin" ]] && launchctl kickstart -k "gui/$(id -u)/com.x0c.corral.remote" >/dev/null 2>&1; then
    echo "  已通过 launchd 重启 com.x0c.corral.remote。"
  else
    "$CORRAL_BIN" remote on --force --quiet --no-relay || true
  fi
fi

echo ""
echo "完成。已安装纯 Rust 二进制到 ${BIN_DIR}（corral -> corral-rs, corral-tui-rs）。"
