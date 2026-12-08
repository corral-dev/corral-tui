#!/usr/bin/env bash
# 纯 Rust 发版收尾：不等 GitHub Actions 排队，直接把新版本预编译二进制送到用户手上。
#
#   1. 确保 tag 对应的 GitHub Release 存在；
#   2. 构建本机平台能出的纯 Rust 二进制压缩包（corral-rs + corral-tui-rs + corral 软链），上传并写入 SHA256SUMS；
#   3. 重新生成 Homebrew 配方（纯 Rust 预编译包优先，缺包平台回退 Cargo 源码编译）。
#
# 用法（在 cli/ 目录，或用绝对路径）：
#   bash scripts/publish-release.sh            # 版本号取 corral-rs/Cargo.toml
#   bash scripts/publish-release.sh v1.1.0     # 显式指定
#
# 可选环境变量：
#   CORRAL_SKIP_ARCHIVES=1    跳过构建/上传二进制压缩包（兼容旧变量 CORRAL_SKIP_WHEELS=1）
#   CORRAL_DIST_DIR=DIR       上传 DIR 里预构建的压缩包（scripts/build-dist.sh 产物），不再构建
#   CORRAL_REQUIRE_ARCHIVES=N 已发布压缩包少于 N 个即失败（兼容旧变量 CORRAL_REQUIRE_WHEELS=N）
#   CORRAL_SKIP_TAP=1         跳过更新 Homebrew 配方
#   HOMEBREW_TAP_TOKEN        写 tap 仓库用的令牌（默认取 `gh auth token`）
set -euo pipefail

if [ -x "$HOME/.cargo/bin/rustc" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TAP_REPO="${CORRAL_TAP_REPO:-x0c/homebrew-tap}"
SOURCE_REPO="${CORRAL_REPO:-corral-dev/corral-tui}"

die() { echo "错误：$*" >&2; exit 1; }

command -v gh >/dev/null || die "未找到 gh 命令，无法操作 GitHub Release"
gh auth status >/dev/null 2>&1 || die "gh 未登录，先执行 gh auth login"

read_cargo_version() {
  python3 - "$1" "$2" <<'PY'
import pathlib, sys, tomllib
data = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
if sys.argv[2] == "workspace":
    print(data["workspace"]["package"]["version"])
else:
    print(data["package"]["version"])
PY
}

TAG="${1:-}"
if [ -z "$TAG" ]; then
  TAG="v$(read_cargo_version corral-rs/Cargo.toml workspace)"
fi
VERSION="${TAG#v}"
echo "==> 发布 ${TAG}"

[ -z "$(git status --porcelain)" ] || die "工作区尚未提交；先提交完整可发布状态再收尾"
[ "$(git rev-parse HEAD)" = "$(git rev-parse "${TAG}^{commit}")" ] \
  || die "当前提交与 ${TAG} 不一致；请发布当前完整提交对应的标签"

# 发版硬门槛：纯 Rust fmt + clippy + test + 冒烟。
if [ "${CORRAL_SKIP_CI_CHECK:-0}" = "1" ]; then
  echo "==> 上游发布门禁已通过（CORRAL_SKIP_CI_CHECK=1），跳过重复检查"
elif python3 scripts/ci-test.py --check-stamp >/dev/null; then
  echo "==> 完整检查已在本工作区跑过（产品代码未改），跳过重复"
else
  echo "==> 发版前强制跑 CI 同源检查"
  python3 scripts/ci-test.py || die "CI 同源检查未过，禁止发版收尾"
fi

git rev-parse -q --verify "refs/tags/${TAG}" >/dev/null \
  || die "本地没有 ${TAG} 标签，先打好标签再跑本脚本"
tag_on_github=0
for attempt in 1 2 3; do
  if git ls-remote --exit-code --tags github "refs/tags/${TAG}" >/dev/null; then tag_on_github=1; break; fi
  sleep $((attempt * 5))
done
[ "$tag_on_github" = 1 ] || die "${TAG} 还没推到 github 远端，先 git push github --tags"

WT_VER="$(read_cargo_version corral-rs/Cargo.toml workspace)"
if [ "$WT_VER" != "$VERSION" ]; then
  die "corral-rs/Cargo.toml 版本是 ${WT_VER}，与 ${TAG} 不一致。"
fi

# ---- 1. Release 本体 ----
if gh release view "$TAG" --repo "$SOURCE_REPO" >/dev/null 2>&1; then
  echo "==> Release ${TAG} 已存在"
else
  echo "==> 创建 Release ${TAG}"
  notes_args=(--generate-notes)
  if [[ -n "${RELEASE_NOTES_FILE:-}" && -f "${RELEASE_NOTES_FILE}" ]]; then
    notes_args=(--notes-file "$RELEASE_NOTES_FILE")
  fi
  gh release create "$TAG" --repo "$SOURCE_REPO" --title "$TAG" "${notes_args[@]}" --latest
fi
gh release edit "$TAG" --repo "$SOURCE_REPO" --latest

# ---- 2. 纯 Rust 预编译二进制压缩包 ----
SKIP_ARCHIVES="${CORRAL_SKIP_ARCHIVES:-${CORRAL_SKIP_WHEELS:-0}}"
REQUIRE_ARCHIVES="${CORRAL_REQUIRE_ARCHIVES:-${CORRAL_REQUIRE_WHEELS:-0}}"
if [ "$SKIP_ARCHIVES" = "1" ]; then
  echo "==> 跳过二进制压缩包构建（CORRAL_SKIP_ARCHIVES=1）"
else
  if [ -n "${CORRAL_DIST_DIR:-}" ]; then
    DIST="$CORRAL_DIST_DIR"
    [ -d "$DIST" ] || die "CORRAL_DIST_DIR 不存在：$DIST"
    echo "==> 使用预构建压缩包：$DIST"
  else
    DIST="$(mktemp -d)"
    trap 'rm -rf "$DIST"' EXIT
    bash scripts/build-dist.sh "$DIST"
  fi
  SKIPPED="$(cat "$DIST/not-built.txt" 2>/dev/null || true)"

  echo "==> 上传缺失压缩包并校验已发布附件"
  if ! python3 scripts/publish_assets.py --repo "$SOURCE_REPO" --tag "$TAG" --dist "$DIST" \
      --require-archives "$REQUIRE_ARCHIVES"; then
    UPLOAD_FAILED=1
    echo "!!  附件发布未完成；继续同步现有附件的配方，最终以非零状态退出"
  fi
  [ -z "$SKIPPED" ] || echo "==> 本轮未覆盖：${SKIPPED}（CI 会补齐）"
fi

# ---- 3. Homebrew 配方 ----
if [ "${CORRAL_SKIP_TAP:-0}" = "1" ]; then
  echo "==> 跳过 Homebrew 配方（CORRAL_SKIP_TAP=1）"
else
  TOKEN="${HOMEBREW_TAP_TOKEN:-$(gh auth token)}"
  [ -n "$TOKEN" ] || die "拿不到可写 ${TAP_REPO} 的令牌"
  WORK="$(mktemp -d)"
  git clone -q "https://x-access-token:${TOKEN}@github.com/${TAP_REPO}.git" "$WORK/tap"
  rc=0
  SOURCE_TOKEN="${GITHUB_API_TOKEN:-$(gh auth token)}"
  GITHUB_API_TOKEN="$SOURCE_TOKEN" python3 scripts/homebrew_formula.py \
    --tag "$TAG" --tap-dir "$WORK/tap" --repo "${SOURCE_REPO}" || rc=$?
  if [ "$rc" -eq 0 ]; then
    if git -C "$WORK/tap" diff --quiet -- Formula/corral.rb; then
      echo "==> 配方已经指向 ${TAG}，无需改动"
    else
      git -C "$WORK/tap" -c user.name="x0c" -c user.email="x0c@users.noreply.github.com" \
        commit -q -am "corral ${VERSION}"
      git -C "$WORK/tap" push -q origin main
      echo "==> 配方已更新到 ${VERSION}"
    fi
  elif [ "$rc" -ne 3 ]; then
    rm -rf "$WORK"; die "生成配方失败"
  fi
  rm -rf "$WORK"
fi

echo
echo "==> 收尾核对"
gh release view "$TAG" --repo "$SOURCE_REPO" --json tagName,assets \
  --jq '"Release \(.tagName)：\(.assets | length) 个附件"'
gh api "repos/${TAP_REPO}/contents/Formula/corral.rb" --jq .content \
  | python3 -c 'import base64,sys; text=base64.b64decode(sys.stdin.read()).decode(); print("\n".join("配方 " + line.strip() for line in text.splitlines() if line.lstrip().startswith("url ")))'
LATEST_TAG=$(gh api "repos/${SOURCE_REPO}/releases/latest" --jq .tag_name)
[ "$LATEST_TAG" = "$TAG" ] || die "最新 Release 是 ${LATEST_TAG}，不是本次 ${TAG}"
echo "最新 Release：${LATEST_TAG}"
if [ "${UPLOAD_FAILED:-0}" = "1" ]; then
  echo "!!  注意：本机这轮附件上传失败过，请对照上面的附件数量确认是否需要重跑本脚本"
  exit 1
fi
