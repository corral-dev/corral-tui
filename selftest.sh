#!/usr/bin/env bash
# 纯 Rust 本机自检：构建并验证 corral-rs、corral-tui-rs、corral 软链、无头渲染/性能基线与基础 tmux 冒烟。
set -euo pipefail

REPO="$(cd "$(dirname "$0")" && pwd)"
if [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

command -v cargo >/dev/null 2>&1 || { echo "错误：未找到 cargo" >&2; exit 1; }

PASS=0
ok() { PASS=$((PASS + 1)); echo "  ✓ $1"; }

echo "==> 1. 构建纯 Rust 二进制（corral-rs + corral-tui-rs）"
(cd "$REPO/corral-rs" && cargo build --quiet --bin corral-rs --bin corral-tui-rs)

TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

ln -sf "$REPO/corral-rs/target/debug/corral-rs" "$TMP/corral-rs"
ln -sf "$REPO/corral-rs/target/debug/corral-tui-rs" "$TMP/corral-tui-rs"
ln -sf "$TMP/corral-rs" "$TMP/corral"
export PATH="$TMP:$PATH"

echo "==> 2. CLI 二进制冒烟"
ver_out="$("$TMP/corral" --version)"
[[ "$ver_out" == corral* ]] || { echo "corral --version 异常: $ver_out" >&2; exit 1; }
ok "corral -> corral-rs 软链与 --version 正常（${ver_out}）"

"$TMP/corral" --help | grep -q "Pure-Rust Corral CLI"
ok "corral --help 正常"

list_json="$("$TMP/corral" list --json --limit 5)"
python3 -c 'import json, sys; json.loads(sys.argv[1])' "$list_json"
ok "corral list --json 输出合法 JSON"

"$TMP/corral" doctor >/dev/null
ok "corral doctor 执行通过"

echo "==> 3. TUI 无头渲染与性能基线"
render_out="$("$TMP/corral-tui-rs" --demo --render-test 120x36)"
[[ -n "$render_out" ]] || { echo "corral-tui-rs --render-test 输出为空" >&2; exit 1; }
ok "corral-tui-rs --demo --render-test 120x36 通过"

bench_out="$("$TMP/corral-tui-rs" --demo --bench)"
echo "$bench_out" | grep -q "render ("
ok "corral-tui-rs --demo --bench 通过"

if command -v tmux >/dev/null 2>&1; then
  echo "==> 4. 隔离 tmux 冒烟"
  OUTER="corral-selftest-$$"
  tmux -L "$OUTER" -f /dev/null new-session -d -s smoke -x 120 -y 36 \
    "env PATH='$TMP:$PATH' '$TMP/corral-tui-rs' --demo"
  sleep 0.5
  captured="$(tmux -L "$OUTER" capture-pane -p -t smoke 2>/dev/null || true)"
  tmux -L "$OUTER" kill-server 2>/dev/null || true
  [[ -n "$captured" ]] || { echo "tmux 内启动 corral-tui-rs 画面为空" >&2; exit 1; }
  ok "tmux 隔离会话启动 corral-tui-rs --demo 正常"
fi

echo "==== $PASS passed, 0 failed ===="
