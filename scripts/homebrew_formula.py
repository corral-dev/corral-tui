#!/usr/bin/env python3
"""生成 Corral 的纯 Rust Homebrew 配方：预编译二进制压缩包优先，缺包平台回退 Cargo 源码编译。

支持四个平台目标（均包含 corral-rs、corral-tui-rs 与 corral -> corral-rs 软链）：
  - macOS Apple Silicon: corral-{version}-aarch64-apple-darwin.tar.gz
  - macOS Intel:         corral-{version}-x86_64-apple-darwin.tar.gz
  - Linux arm64:         corral-{version}-aarch64-unknown-linux-gnu.tar.gz
  - Linux x86_64:        corral-{version}-x86_64-unknown-linux-gnu.tar.gz

无 Python 运行时与 virtualenv 依赖，仅保留运行期依赖 `tmux`。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import sys
import urllib.request

DESC = "Terminal session handoff tool for Claude Code, Codex CLI, OpenCode, Cursor, Pi, and Antigravity"


def http_get(url: str, token: str | None = None, timeout: int = 60) -> bytes:
    """带一次重试的 GET（网络冷启动超时不算失败）。"""
    headers = {"User-Agent": "corral-formula-generator"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    last_err: Exception | None = None
    for _ in range(2):
        try:
            req = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except Exception as exc:  # noqa: BLE001
            last_err = exc
    raise RuntimeError(f"下载失败：{url}（{last_err}）")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def parse_sums(text: str) -> dict[str, str]:
    sums = {}
    for line in text.splitlines():
        parts = line.split(maxsplit=1)
        if len(parts) == 2:
            sums[parts[1].strip().lstrip("*")] = parts[0]
    return sums


class ReleaseAssets:
    """Release assets with checksums verified against actual downloaded bytes."""

    def __init__(
        self,
        repo: str,
        tag: str,
        token: str | None,
        assets_json: str | None,
        sums_file: str | None,
        source_sha: str | None,
    ):
        self.repo = repo
        self.tag = tag
        self.token = token
        self.source_sha_override = source_sha
        self.digests: dict[str, str] = {}
        self.offline = bool(assets_json)
        if assets_json:
            names = json.loads(pathlib.Path(assets_json).read_text(encoding="utf-8"))
            self.names = [n if isinstance(n, str) else n["name"] for n in names]
        else:
            self.names = self._fetch_names()
        self.sums: dict[str, str] = {}
        if sums_file:
            self.sums = parse_sums(pathlib.Path(sums_file).read_text(encoding="utf-8"))

    def _fetch_names(self) -> list[str]:
        url = f"https://api.github.com/repos/{self.repo}/releases/tags/{self.tag}"
        data = json.loads(http_get(url, self.token).decode("utf-8"))
        self.digests = {a["name"]: a["digest"] for a in data.get("assets", []) if a.get("digest")}
        return [a["name"] for a in data.get("assets", [])]

    def asset_url(self, name: str) -> str:
        return f"https://github.com/{self.repo}/releases/download/{self.tag}/{name}"

    def find(self, pattern: str) -> str | None:
        for name in self.names:
            if re.search(pattern, name):
                return name
        return None

    def asset_sha(self, name: str) -> str:
        if self.offline and name in self.sums:
            return self.sums[name]
        actual = sha256_bytes(http_get(self.asset_url(name), self.token))
        expected = self.digests.get(name)
        if expected and expected != f"sha256:{actual}":
            raise RuntimeError(f"Release asset digest mismatch: {name}")
        return actual

    def source_archive(self) -> tuple[str, str]:
        url = f"https://github.com/{self.repo}/archive/refs/tags/{self.tag}.tar.gz"
        if self.source_sha_override:
            return url, self.source_sha_override
        return url, sha256_bytes(http_get(url, self.token))


def version_parts(v: str) -> tuple[int, ...]:
    return tuple(int(x) for x in re.findall(r"\d+", v))


def existing_formula_version(formula_path: pathlib.Path) -> str | None:
    """读 tap 里现有配方的版本（version 行或 url 行里的 vX.Y.Z），用于防回退比较。"""
    if not formula_path.exists():
        return None
    text = formula_path.read_text(encoding="utf-8")
    versions = re.findall(r'^\s*version\s+"(\d+(?:\.\d+)+)"', text, re.M)
    versions += re.findall(r'^\s*url "https://github\.com/[^"]*?v(\d+(?:\.\d+)+)', text, re.M)
    return max(versions, key=version_parts) if versions else None


def build_formula(version: str, slots: dict[str, tuple[str, str, bool]], repo: str = "corral-dev/corral-tui") -> str:
    """组装纯 Rust Homebrew 配方。

    slots 键：macos_arm / macos_intel / linux_arm / linux_intel，
    值为 (url, sha256, is_prebuilt_binary_archive)。
    """

    def slot_block(indent: str, url: str, sha: str, is_binary: bool) -> str:
        lines = [f'{indent}url "{url}"', f'{indent}sha256 "{sha}"']
        if not is_binary:
            lines.append(f'{indent}depends_on "rust" => :build')
        return "\n".join(lines)

    def os_block(os_key: str, arm_slot: tuple[str, str, bool], intel_slot: tuple[str, str, bool]) -> str:
        if arm_slot == intel_slot:
            inner = slot_block("    ", arm_slot[0], arm_slot[1], arm_slot[2])
            return f"  {os_key} do\n{inner}\n  end"
        arm_body = slot_block("      ", arm_slot[0], arm_slot[1], arm_slot[2])
        intel_body = slot_block("      ", intel_slot[0], intel_slot[1], intel_slot[2])
        return (
            f"  {os_key} do\n"
            f"    on_arm do\n{arm_body}\n    end\n\n"
            f"    on_intel do\n{intel_body}\n    end\n"
            f"  end"
        )

    url_blocks = "\n\n".join([
        os_block("on_macos", slots["macos_arm"], slots["macos_intel"]),
        os_block("on_linux", slots["linux_arm"], slots["linux_intel"]),
    ])

    has_source_fallback = any(not is_bin for _url, _sha, is_bin in slots.values())

    install_lines = [
        "  def install",
    ]
    if has_source_fallback:
        install_lines += [
            '    if OS.mac? && File.directory?("CorralHost.app") && File.exist?("corral-tui-rs")',
            '      libexec.install "CorralHost.app"',
            '      bin.install_symlink libexec/"CorralHost.app/Contents/MacOS/corral" => "corral"',
            '      bin.install "corral-tui-rs"',
            '    elsif File.exist?("corral") && !File.symlink?("corral") && File.exist?("corral-tui-rs")',
            '      bin.install "corral"',
            '      bin.install "corral-tui-rs"',
            '    elsif File.exist?("corral-rs") && File.exist?("corral-tui-rs")',
            '      bin.install "corral-rs" => "corral"',
            '      bin.install "corral-tui-rs"',
            "    else",
            '      system "cargo", "build", "--release", "--manifest-path", "corral-rs/Cargo.toml", "--bin", "corral-rs", "--bin", "corral-tui-rs"',
            '      bin.install "corral-rs/target/release/corral-rs" => "corral"',
            '      bin.install "corral-rs/target/release/corral-tui-rs"',
            "    end",
            '    bin.install_symlink "corral" => "corral-rs"',
            '    pkgshare.install "plugins" if File.directory?("plugins")',
        ]
    else:
        install_lines += [
            '    if OS.mac? && File.directory?("CorralHost.app")',
            '      libexec.install "CorralHost.app"',
            '      bin.install_symlink libexec/"CorralHost.app/Contents/MacOS/corral" => "corral"',
            '    elsif File.exist?("corral") && !File.symlink?("corral")',
            '      bin.install "corral"',
            "    else",
            '      bin.install "corral-rs" => "corral"',
            "    end",
            '    bin.install "corral-tui-rs"',
            '    bin.install_symlink "corral" => "corral-rs"',
            '    pkgshare.install "plugins" if File.directory?("plugins")',
        ]
    install_lines += [
        "    if OS.mac?",
        '      if (libexec/"CorralHost.app").directory?',
        '        system "/usr/bin/codesign", "--verify", "--deep", "--strict",',
        '          "-R=identifier \\"com.caozc.corral.host\\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists",',
        '          (libexec/"CorralHost.app").to_s',
        "      else",
        '        system "/usr/bin/codesign", "--verify", "--strict",',
        '          "-R=identifier \\"com.caozc.corral.cli\\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists",',
        '          (bin/"corral").to_s',
        "      end",
        "    end",
    ]
    install_lines.append("  end")

    parts = [
        "# 由 cli/scripts/homebrew_formula.py 生成，请勿手改；改生成器后随下次发版重新生成。",
        "# 安装策略：纯 Rust 预编译二进制压缩包优先，缺包平台回退 Cargo 源码编译，零 Python 依赖。",
        "class Corral < Formula",
        f'  desc "{DESC}"',
        f'  homepage "https://github.com/{repo}"',
        f'  version "{version}"',
        '  license "MIT"',
        "",
        url_blocks,
        "",
        '  depends_on "tmux"',
        "",
        *install_lines,
        "",
        "  test do",
        '    assert_match "corral", shell_output("#{bin}/corral --version")',
        '    assert_match "corral-tui-rs", shell_output("#{bin}/corral-tui-rs --help")',
        "  end",
        "end",
        "",
    ]
    return "\n".join(parts)


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 Corral 的纯 Rust Homebrew 配方")
    parser.add_argument("--tag", required=True, help="版本标签，如 v1.1.0")
    parser.add_argument("--tap-dir", help="tap 仓库目录（写入 Formula/corral.rb，含防回退）")
    parser.add_argument("--output", help="只把配方写到该文件（不写 tap）")
    parser.add_argument("--repo", default="corral-dev/corral-tui", help="GitHub 源码仓（owner/name）")
    parser.add_argument("--assets-json", help=argparse.SUPPRESS)
    parser.add_argument("--sha256sums", help=argparse.SUPPRESS)
    parser.add_argument("--source-sha256", help=argparse.SUPPRESS)
    args = parser.parse_args()

    if not args.tap_dir and not args.output:
        parser.error("必须指定 --tap-dir 或 --output 之一")

    version = args.tag.removeprefix("v")
    token = os.environ.get("GITHUB_API_TOKEN") or os.environ.get("GH_TOKEN")

    if args.tap_dir:
        formula_path = pathlib.Path(args.tap_dir) / "Formula" / "corral.rb"
        current = existing_formula_version(formula_path)
        if current and version_parts(current) > version_parts(version):
            print(f"配方已是更新的 {current}，跳过")
            return 3

    assets = ReleaseAssets(args.repo, args.tag, token, args.assets_json, args.sha256sums, args.source_sha256)

    source_cache: tuple[str, str] | None = None

    def get_source() -> tuple[str, str]:
        nonlocal source_cache
        if source_cache is None:
            source_cache = assets.source_archive()
        return source_cache

    def slot(target: str) -> tuple[str, str, bool]:
        pattern = rf"^corral-{re.escape(version)}-{re.escape(target)}\.tar\.gz$"
        name = assets.find(pattern)
        if name:
            return assets.asset_url(name), assets.asset_sha(name), True
        if target.endswith("-apple-darwin"):
            raise RuntimeError(
                f"缺少 macOS 预编译包 corral-{version}-{target}.tar.gz；"
                "拒绝回退到未签名的源码编译（会破坏 Local Network 权限签名连续性）"
            )
        src_url, src_sha = get_source()
        return src_url, src_sha, False

    slots = {
        "macos_arm": slot("aarch64-apple-darwin"),
        "macos_intel": slot("x86_64-apple-darwin"),
        "linux_arm": slot("aarch64-unknown-linux-gnu"),
        "linux_intel": slot("x86_64-unknown-linux-gnu"),
    }

    plan = []
    for key, (url, _sha, is_binary) in slots.items():
        kind = "预编译纯 Rust 二进制" if is_binary else "源码编译（缺预编译包，Cargo 兜底）"
        plan.append(f"  {key}: {kind} <- {url.rsplit('/', 1)[-1]}")
    print("安装策略：\n" + "\n".join(plan))

    formula = build_formula(version, slots, repo=args.repo)

    if args.output:
        pathlib.Path(args.output).write_text(formula, encoding="utf-8")
        print(f"==> 配方已写入 {args.output}")
        return 0

    formula_path.parent.mkdir(parents=True, exist_ok=True)
    if formula_path.exists() and formula_path.read_text(encoding="utf-8") == formula:
        print(f"==> 配方已指向 {args.tag}，无需改动")
        return 0
    formula_path.write_text(formula, encoding="utf-8")
    print(f"==> 配方已更新到 {version}（{args.tap_dir}/Formula/corral.rb）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
