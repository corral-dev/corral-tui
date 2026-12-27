#!/usr/bin/env python3
"""One-command Corral release for the CLI, Mac and iPhone clients.

Dependency-free maintainer tool. Every command prints one compact JSON envelope so an agent
can drive a release in a handful of calls; full logs stay in the release workspace.
Procedure and decisions: docs/RELEASE_RUNBOOK.md.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import fcntl
import json
import os
import platform
import plistlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

CLI = Path(__file__).resolve().parents[1]
WORKSPACE = CLI.parent
APPLE = WORKSPACE / "apple"
CONFIG_HOME = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
RELEASES = CONFIG_HOME / "corral/development/releases"
PRIVATE = CONFIG_HOME / "corral/release"
RELEASE_CACHE = Path(os.environ.get("CORRAL_RELEASE_CACHE") or (Path.home() / ".cache/corral-release"))
CARGO_TARGET_CACHE = RELEASE_CACHE / "cargo-target"
DERIVED_DATA_CACHE = RELEASE_CACHE / "derived-data"
CACHEDIR_TAG_CONTENT = (
    "Signature: 8a477f597d28d172789f06886806bc55\n"
    "# This file is a cache directory tag created by corral release.py.\n"
    "# For information about cache directory tags, see https://bford.info/cachedir/\n"
)


def _ensure_cache_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    tag = path / "CACHEDIR.TAG"
    if not tag.exists():
        try:
            tag.write_text(CACHEDIR_TAG_CONTENT, encoding="utf-8")
        except OSError:
            pass
    return path
HEAVY_BUILD_RESOURCE = "corral-heavy-build"
UPSTREAM_REPOS = {
    "seshkit-core": ("x0c/seshkit", WORKSPACE.parent / "SeshKit"),
    "seshctl-core": ("x0c/seshctl", WORKSPACE.parent / "SeshCtl"),
}
AGENT_WORKFLOW = CLI / "scripts/agent_workflow.py"
CLI_REPO = "corral-dev/corral-tui"
MAC_PUBLIC_REPO = "corral-dev/corral-apple"
TAP_FORMULA = "x0c/tap/corral"
REQUIRED_ARCHIVES = 4
WAIT_SECONDS = 540
RESOURCE_WAIT_SECONDS = 3600
EXCERPT_LINES = 20

COMPONENTS = ("cli", "mac", "ios")
COUPLED_COMPONENTS = ("cli", "mac", "ios")
STEP_RANK = {"patch": 0, "minor": 1, "major": 2}
PRODUCT_PATHS = {
    "cli": ("corral-rs/", "install.sh"),
    "mac": ("Shared/", "macOS/", "Configuration/", "project.yml", "Package.swift"),
    "ios": ("Shared/", "iOS/", "NotificationService/", "Configuration/", "project.yml", "Package.swift"),
}
CLI_VERSION_FILES = (
    "corral-rs/Cargo.toml",
)
# The iPhone version is the project-wide setting; the Mac target overrides it one level deeper.
APPLE_VERSION_PATTERNS = {
    "ios": re.compile(r'^    MARKETING_VERSION: "([0-9.]+)"\n    CURRENT_PROJECT_VERSION: "([0-9]+)"', re.M),
    "mac": re.compile(r'^        MARKETING_VERSION: "([0-9.]+)"\n        CURRENT_PROJECT_VERSION: "([0-9]+)"', re.M),
}
LANES = {
    "cli": ["cli.env", "cli.gate", "cli.build", "cli.linux", "cli.tag", "cli.publish", "cli.verify", "cli.install"],
    "ios": ["ios.build", "ios.deliver", "ios.push"],
    "mac": ["mac.export", "mac.public", "mac.analyze", "mac.prepare", "mac.install", "mac.notarize", "mac.publish"],
}
# Phases with external effects; rehearsals skip them.
PUBLISHING = {"cli.tag", "cli.publish", "cli.verify", "cli.install", "ios.deliver", "ios.push",
              "mac.install", "mac.notarize", "mac.publish"}
EXCERPT = re.compile(r"(?i)(error|fail|traceback|exception|warning:|denied|timed out|refus|错误|失败)")


class Failure(Exception):
    def __init__(self, message: str, *, log: Path | None = None, excerpt: list[str] | None = None, hint: str = ""):
        super().__init__(message)
        self.log, self.excerpt, self.hint = log, excerpt or [], hint


# ---------- output ----------

def emit(data=None, error=None) -> None:
    print(json.dumps({"ok": error is None, "data": data, "error": error}, ensure_ascii=False, separators=(",", ":")))


def excerpt(log: Path, limit: int = EXCERPT_LINES) -> list[str]:
    """The lines that most likely explain a failure, so agents rarely open whole logs."""
    try:
        lines = log.read_text(errors="replace").splitlines()
    except OSError:
        return []
    hits = [line.strip()[:300] for line in lines if EXCERPT.search(line) and not line.lstrip().startswith("export ")]
    tail = [line.strip()[:300] for line in lines[-8:]]
    picked = list(dict.fromkeys(hits[-(limit - len(tail)):] + tail))
    return picked[-limit:]


# ---------- versions and notes (pure helpers) ----------

def version_tuple(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def next_version(version: str, step: str) -> str:
    major, minor, patch = (int(part) for part in version.split("."))
    if step == "major":
        return f"{major + 1}.0.0"
    if step == "minor":
        return f"{major}.{minor + 1}.0"
    return f"{major}.{minor}.{patch + 1}"


def sync_next_version(cli_current: str, mac_current: str, cli_step: str, mac_step: str,
                      explicit_step: str | None = None,
                      ios_current: str | None = None, ios_step: str | None = None) -> str:
    currents = [cli_current, mac_current] + ([ios_current] if ios_current else [])
    steps = [cli_step, mac_step] + ([ios_step] if ios_step else [])
    base = max(currents, key=version_tuple)
    step = explicit_step if explicit_step else max(steps, key=lambda s: STEP_RANK.get(s, 0))
    # Converge historically diverged 1.0.x lines (CLI/Mac 1.0.34 vs iPhone 1.0.247)
    # monotonically at 1.1.0 instead of stepping to 1.0.248.
    if explicit_step is None and step == "patch" and len(set(currents)) > 1:
        tuples = [version_tuple(v) for v in currents]
        if {(t[0], t[1]) for t in tuples} == {(1, 0)} and max(t[2] for t in tuples) - min(t[2] for t in tuples) > 10:
            step = "minor"
    return next_version(base, step)


def sync_release_notes(version: str, previous: str, partner_label: str) -> str:
    # Keep ASCII semicolons out of the body so iOS AppShelf multipart uploads stay clean.
    return (
        f"## Unreleased\n\n### English\n\n"
        f"- Synchronized version {version} with {partner_label} "
        f"(previously {previous}), with no standalone code changes.\n\n"
        f"### 简体中文\n\n"
        f"- 与 {partner_label} 同步发布 {version} 版本（上一版本为 {previous}），本端无独立代码改动。\n\n"
    )


def cli_version(repo: Path) -> str:
    text = (repo / "corral-rs/Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', text)
    if not m:
        raise Failure("corral-rs/Cargo.toml does not declare [workspace.package] version")
    return m.group(1)


def tui_version(repo: Path) -> str:
    # corral-tui inherits version.workspace = true from corral-rs/Cargo.toml
    return cli_version(repo)


def apple_versions(project: str) -> dict[str, tuple[str, int]]:
    versions = {}
    for name, pattern in APPLE_VERSION_PATTERNS.items():
        matches = pattern.findall(project)
        if name == "mac":
            if len(matches) < 1:
                raise Failure("project.yml must hold at least one mac version block")
            if len(set(matches)) != 1:
                raise Failure(f"project.yml mac version blocks diverge: {matches}")
        elif len(matches) != 1:
            raise Failure(f"project.yml must hold exactly one {name} version block")
        versions[name] = (matches[0][0], int(matches[0][1]))
    return versions


def bump_cli_files(repo: Path, old: str, new: str) -> list[str]:
    changed = []
    ws_path = repo / "corral-rs/Cargo.toml"
    ws_text = ws_path.read_text(encoding="utf-8")
    old_decl = f'version = "{old}"'
    if ws_text.count(old_decl) < 1:
        raise Failure(f"corral-rs/Cargo.toml does not declare version {old}")
    ws_path.write_text(ws_text.replace(old_decl, f'version = "{new}"', 1), encoding="utf-8")
    changed.append("corral-rs/Cargo.toml")

    lock_path = repo / "corral-rs/Cargo.lock"
    if lock_path.exists():
        lock_text = lock_path.read_text(encoding="utf-8")
        updated_lock = re.sub(
            rf'(?m)(^name = "corral-[a-z0-9-]+"\nversion = "){re.escape(old)}"',
            rf'\g<1>{new}"',
            lock_text,
        )
        if updated_lock != lock_text:
            lock_path.write_text(updated_lock, encoding="utf-8")
            changed.append("corral-rs/Cargo.lock")

    return changed


def bump_apple_project(project: str, targets: dict[str, tuple[str, int]]) -> str:
    for name, (version, build) in targets.items():
        prefix = "    " if name == "ios" else "        "
        replacement = f'{prefix}MARKETING_VERSION: "{version}"\n{prefix}CURRENT_PROJECT_VERSION: "{build}"'
        project, count = APPLE_VERSION_PATTERNS[name].subn(replacement, project)
        if (name == "mac" and count < 1) or (name != "mac" and count != 1):
            raise Failure(f"project.yml {name} version block not found")
    return project


def unreleased(changelog: str) -> dict:
    """Read `## Unreleased`: notes readiness, requested step and hold."""
    match = re.search(r"^## Unreleased[ \t]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if not match:
        return {"notes": "missing", "step": "patch", "hold": None, "body": ""}
    body = match.group(1)
    hold = re.search(r"^Release: hold\b[ \t]*(.*)$", body, re.M)
    step = re.search(r"^Release: (minor|major)\b", body, re.M)
    notes = re.sub(r"^Release: .*\n?", "", body, flags=re.M).strip()
    english = re.search(r"^### English\n(.*?)(?=^### |\Z)", notes, re.M | re.S)
    chinese = re.search(r"^### 简体中文\n(.*?)(?=^### |\Z)", notes, re.M | re.S)
    ready = bool(english and chinese and "- " in english.group(1) and "- " in chinese.group(1))
    return {"notes": "ready" if ready else "missing", "step": step.group(1) if step else "patch",
            "hold": hold.group(1).strip() or "unspecified" if hold else None, "body": notes + "\n"}


def promote_unreleased(changelog: str, heading: str) -> str:
    """Turn `## Unreleased` into the version heading, dropping release-control lines."""
    match = re.search(r"^## Unreleased[ \t]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if not match:
        raise Failure("CHANGELOG.md has no ## Unreleased section")
    body = re.sub(r"^Release: .*\n?", "", match.group(1), flags=re.M).strip()
    return changelog[:match.start()] + f"## {heading}\n\n{body}\n\n" + changelog[match.end():].lstrip("\n")


def apple_heading(versions: dict[str, tuple[str, int]]) -> str:
    parts = []
    if "mac" in versions:
        parts.append("Mac {} ({})".format(*versions["mac"]))
    if "ios" in versions:
        parts.append("iPhone {} ({})".format(*versions["ios"]))
    return " / ".join(parts)


IDEAS_ARTIFACTS = {"IdeasJournal", "journal.html"}


def _reject_ideas_artifacts(root: Path, label: str) -> None:
    if not root.is_dir():
        return
    found = sorted(str(path.relative_to(root)) for path in root.rglob("*")
                   if path.name in IDEAS_ARTIFACTS)
    if found:
        raise Failure(f"{label} contains stale Ideas content: {', '.join(found[:5])}",
                      hint="rebuild without IdeasJournal or journal.html")


def changed_product_files(files: list[str], component: str) -> list[str]:
    prefixes = PRODUCT_PATHS[component]
    return [name for name in files if any(name == p or (p.endswith("/") and name.startswith(p)) for p in prefixes)]


# ---------- known issues ----------

WARNING_PATTERNS = (
    re.compile(r"^(?:.*/)?([^/\s:]+):\d+(?::\d+)?: warning: (.+)$"),
    re.compile(r"^\S+ \S+ ([A-Za-z_-]+)\[\d+:\d+\] warning: (.+)$"),
    re.compile(r"^(?:--- )?(xcodebuild): WARNING: (.+)$"),
    re.compile(r"^(cargo):warning=(.+)$"),
    re.compile(r"^(?:\S+ )?(warning): (.+)$"),
)


def warnings_in(text: str) -> list[str]:
    """Normalized, de-duplicated `origin: message` warnings; code-frame echoes are ignored."""
    found = []
    for raw in text.splitlines():
        line = raw.strip()
        for pattern in WARNING_PATTERNS:
            match = pattern.match(line)
            if match:
                found.append(f"{match.group(1)}: {match.group(2).strip()}")
                break
    return list(dict.fromkeys(found))


def load_known(paths: list[Path]) -> dict[str, list[dict]]:
    known = {"warnings": [], "test_failures": []}
    for path in paths:
        if path.exists():
            data = json.loads(path.read_text())
            for key in known:
                known[key] += data.get(key, [])
    return known


def unknown_warnings(warnings: list[str], known: list[dict], scope: str) -> tuple[list[str], list[str]]:
    rules = [entry for entry in known if scope in entry.get("scopes", [scope])]
    matched, new = [], []
    for warning in warnings:
        rule = next((entry for entry in rules if re.search(entry["match"], warning)), None)
        (matched if rule else new).append(rule["id"] if rule else warning)
    return list(dict.fromkeys(matched)), new


def unknown_failures(failed: list[str], known: list[dict], platform: str) -> tuple[list[str], list[str]]:
    ids = {entry["id"] for entry in known if entry.get("platform") == platform}
    # Subtests report as "test.id (param=...)"; the register names the test id.
    base = [(name, name.split(" (")[0]) for name in failed]
    return sorted({b for _, b in base if b in ids}), sorted(n for n, b in base if b not in ids)


def ci_report(log_text: str) -> dict | None:
    """The last machine report; trailing stderr may share its line, so decode one value only."""
    reports: list[str] = []
    for line in log_text.splitlines():
        for marker in ("CORRAL_CI_TEST_REPORT:", "CI_REPORT_JSON:"):
            if marker in line:
                reports.append(line.split(marker, 1)[1])
                break
    if not reports:
        return None
    try:
        value, _ = json.JSONDecoder().raw_decode(reports[-1].lstrip())
    except ValueError:
        return None
    return value if isinstance(value, dict) else None


# ---------- process helpers ----------

def git(repo: Path, *args: str, check: bool = True) -> str:
    result = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
    if check and result.returncode:
        raise Failure(f"git {' '.join(args[:2])} failed: {result.stderr.strip()[:300]}")
    return result.stdout.strip()


def run_logged(argv: list[str], log: Path, *, cwd: Path | None = None, env: dict | None = None,
               timeout: float = 3600, input_bytes: bytes | None = None) -> int:
    log.parent.mkdir(parents=True, exist_ok=True)
    with log.open("ab") as output:
        output.write(f"\n$ {' '.join(argv)}\n".encode())
        output.flush()
        result = subprocess.run(argv, cwd=cwd, env=env, stdout=output, stderr=subprocess.STDOUT,
                                input=input_bytes, timeout=timeout)
    return result.returncode


def must(argv: list[str], log: Path, message: str, **kwargs) -> None:
    if run_logged(argv, log, **kwargs):
        raise Failure(message, log=log, excerpt=excerpt(log))


def path_env(*front: Path, **values: str) -> dict:
    env = dict(os.environ)
    env["PATH"] = os.pathsep.join([*(str(p) for p in front), env.get("PATH", "")])
    env.update(values)
    return env


def config() -> dict:
    path = PRIVATE / "config.json"
    return json.loads(path.read_text()) if path.exists() else {}


# ---------- planning ----------

def last_version_commit(repo: Path, needle: str, path: str) -> str | None:
    return git(repo, "log", "-1", "--format=%H", "-S", needle, "--", path, check=False) or None


def published(repo_slug: str, prefix: str) -> str | None:
    result = subprocess.run(["gh", "api", f"repos/{repo_slug}/releases/latest", "--jq", ".tag_name"],
                            capture_output=True, text=True, timeout=30)
    tag = result.stdout.strip()
    return tag[len(prefix):] if result.returncode == 0 and tag.startswith(prefix) else None


def component_plan(component: str, repo: Path, current: str, needle: str, needle_path: str, changelog: dict,
                   live: str | None) -> dict:
    since = last_version_commit(repo, needle, needle_path)
    files = git(repo, "diff", "--name-only", f"{since}..HEAD").splitlines() if since else []
    product = changed_product_files(files, component)
    subjects = git(repo, "log", "--format=%s", f"{since}..HEAD", "--", *PRODUCT_PATHS[component]).splitlines() \
        if since and product else []
    info = {"current": current, "next": next_version(current, changelog["step"]),
            "product_files": len(product), "notes": changelog["notes"], "commits": subjects[:30]}
    if changelog["hold"]:
        info["hold"] = changelog["hold"]
    if live is not None and live != current:
        info["published"] = live
    info["recommended"] = bool(product) and changelog["notes"] == "ready" and not changelog["hold"]
    return info


def plan() -> dict:
    cli_notes = unreleased((CLI / "CHANGELOG.md").read_text())
    apple_notes = unreleased((APPLE / "CHANGELOG.md").read_text())
    project = (APPLE / "project.yml").read_text()
    apple = apple_versions(project)
    current = cli_version(CLI)
    current_tui = tui_version(CLI)
    components = {
        "cli": component_plan("cli", CLI, current, f'version = "{current}"', "corral-rs/Cargo.toml", cli_notes,
                              published(CLI_REPO, "v")),
        "mac": component_plan("mac", APPLE, apple["mac"][0], f'MARKETING_VERSION: "{apple["mac"][0]}"',
                              "project.yml", apple_notes, published(MAC_PUBLIC_REPO, "mac-v")),
        "ios": component_plan("ios", APPLE, apple["ios"][0], f'MARKETING_VERSION: "{apple["ios"][0]}"',
                              "project.yml", apple_notes, None),
    }
    synced_next = sync_next_version(
        current, apple["mac"][0], cli_notes["step"], apple_notes["step"],
        ios_current=apple["ios"][0], ios_step=apple_notes["step"],
    )
    for comp in COUPLED_COMPONENTS:
        components[comp]["next"] = synced_next
    if current_tui != current:
        components["cli"]["tui_version"] = current_tui
    version_mismatch = len({version_tuple(components[c]["current"]) for c in COUPLED_COMPONENTS}) > 1
    if version_mismatch:
        for comp in COUPLED_COMPONENTS:
            components[comp]["version_mismatch"] = True
    blockers = []
    # Uncommitted release files would be overwritten by the bump; block only the affected components.
    for repo, names, owners in ((CLI, [*CLI_VERSION_FILES, "CHANGELOG.md"], ("cli",)),
                                (APPLE, ["project.yml", "CHANGELOG.md"], ("mac", "ios"))):
        dirty = git(repo, "diff", "--name-only", "HEAD", "--", *names).split()
        for component in owners if dirty else ():
            components[component]["blocked"] = f"uncommitted {' '.join(dirty)} in {repo.name}"
            components[component]["recommended"] = False
    # CLI, Mac, and iPhone share one synchronized version line; any side blocks or triggers all three.
    cli_info, mac_info, ios_info = components["cli"], components["mac"], components["ios"]
    any_blocked_or_held = any(components[c].get("blocked") or components[c].get("hold") for c in COUPLED_COMPONENTS)
    if any_blocked_or_held:
        for comp in COUPLED_COMPONENTS:
            if not (components[comp].get("blocked") or components[comp].get("hold")):
                culprits = [
                    f"{other} ({components[other].get('blocked') or 'hold: ' + str(components[other]['hold'])})"
                    for other in COUPLED_COMPONENTS
                    if other != comp and (components[other].get("blocked") or components[other].get("hold"))
                ]
                if culprits:
                    components[comp]["coupled_blocked"] = "coupled with " + ", ".join(culprits)
            components[comp]["recommended"] = False
    elif any(components[c]["product_files"] > 0 for c in COUPLED_COMPONENTS) or version_mismatch:
        apple_product_files = mac_info["product_files"] + ios_info["product_files"]
        if cli_info["product_files"] == 0 and cli_info["notes"] == "missing" and apple_product_files > 0:
            cli_info["notes"] = "auto_sync"
            cli_info["sync_only"] = True
            cli_info["sync_with"] = "mac,ios"
        if apple_product_files == 0 and mac_info["notes"] == "missing" and cli_info["product_files"] > 0:
            for apple_comp in (mac_info, ios_info):
                apple_comp["notes"] = "auto_sync"
                apple_comp["sync_only"] = True
                apple_comp["sync_with"] = "cli"
        cli_ready = cli_info["notes"] in ("ready", "auto_sync")
        apple_ready = mac_info["notes"] in ("ready", "auto_sync") and ios_info["notes"] in ("ready", "auto_sync")
        if cli_ready and apple_ready:
            for comp in COUPLED_COMPONENTS:
                components[comp]["recommended"] = True
        else:
            if not cli_ready:
                for apple_comp in (mac_info, ios_info):
                    apple_comp["coupled_blocked"] = "coupled with cli (notes missing)"
            if not apple_ready:
                cli_info["coupled_blocked"] = "coupled with mac/ios (notes missing)"
            for comp in COUPLED_COMPONENTS:
                components[comp]["recommended"] = False
    active = latest_state()
    if active and active["status"] == "running" and driver_alive(active):
        blockers.append(f"release {active['id']} is still running")
    return {"components": components, "recommended": [c for c in COMPONENTS if components[c]["recommended"]],
            "blockers": blockers}


# ---------- state ----------

@contextlib.contextmanager
def locked(workspace: Path):
    """Serialize read-modify-write of state.json across the per-lane driver processes."""
    with (workspace / "state.lock").open("a+b") as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        yield


def state_path(workspace: Path) -> Path:
    return workspace / "state.json"


def read_state(workspace: Path) -> dict:
    return json.loads(state_path(workspace).read_text())


def write_state(workspace: Path, state: dict) -> None:
    fd, name = tempfile.mkstemp(dir=workspace, prefix=".state-")
    with os.fdopen(fd, "w") as stream:
        json.dump(state, stream, ensure_ascii=False, indent=1)
    os.replace(name, state_path(workspace))


def latest_state(release_id: str | None = None) -> dict | None:
    if release_id:
        path = RELEASES / release_id
        return read_state(path) if state_path(path).exists() else None
    candidates = sorted((p for p in RELEASES.glob("*") if state_path(p).exists()), key=lambda p: p.name)
    return read_state(candidates[-1]) if candidates else None


def lane_alive(state: dict, lane: str) -> bool:
    pid = (state.get("driver_pids") or {}).get(lane)
    if not pid and state.get("driver_pid"):
        # Workspaces started before per-lane drivers ran every lane in one process.
        return legacy_driver_alive(state)
    if not pid:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    if time.time() - (state.get("driver_spawned") or {}).get(lane, 0) < 10:
        return True  # A new driver may not hold its lock yet.
    with contextlib.suppress(OSError), (Path(state["workspace"]) / f"driver-{lane}.lock").open("a+b") as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False
    return False


def legacy_driver_alive(state: dict) -> bool:
    with contextlib.suppress(OSError), (Path(state["workspace"]) / "driver.lock").open("a+b") as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def lanes_of(state: dict) -> list[str]:
    return sorted({phase["lane"] for phase in state["phases"].values()})


def driver_alive(state: dict) -> bool:
    return any(lane_alive(state, lane) for lane in lanes_of(state))


def update_phase(workspace: Path, name: str, **values) -> None:
    with locked(workspace):
        state = read_state(workspace)
        state["phases"][name].update(values)
        write_state(workspace, state)


def note(workspace: Path, key: str, value) -> None:
    with locked(workspace):
        state = read_state(workspace)
        state.setdefault("results", {})[key] = value
        write_state(workspace, state)


# ---------- start ----------

def preflight(selected: list[str], *, rehearse: bool) -> None:
    """Fast (<5s) environment and credential checks before cloning or bumping versions."""
    if rehearse:
        return
    problems: list[str] = []
    cfg = config()
    if {"cli", "mac"} & set(selected):
        gh = subprocess.run(["gh", "auth", "status"], capture_output=True, text=True, timeout=15)
        if gh.returncode != 0:
            problems.append("gh auth status failed (run: gh auth login)")
    if "cli" in selected:
        host = cfg.get("linux_host")
        if host:
            ssh = subprocess.run(
                ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", host,
                 'export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"; command -v cargo >/dev/null || exit 42'],
                capture_output=True, text=True, timeout=10,
            )
            if ssh.returncode == 42:
                problems.append(f"linux_host '{host}' is missing Cargo for the release test suite")
            elif ssh.returncode != 0:
                problems.append(f"linux_host '{host}' failed the SSH preflight")
    if "mac" in selected:
        recipe = Path(cfg.get("apple_export_recipe", PRIVATE / "apple-export/recipe.json")).expanduser()
        if not recipe.is_file():
            problems.append(f"apple export recipe missing: {recipe}")
    if ({"cli", "mac"} & set(selected)) and sys.platform == "darwin":
        ident = subprocess.run(
            ["security", "find-identity", "-v", "-p", "codesigning"],
            capture_output=True, text=True, timeout=10,
        )
        if "Developer ID Application" not in ident.stdout:
            problems.append("Developer ID Application signing identity not available in Keychain")
    # Verify leakgate hook health and check for diverged remote branches before building.
    leakgate = CONFIG_HOME / "agentsync/scripts/leakgate/leakgate.py"
    if leakgate.is_file():
        lg = subprocess.run(
            [sys.executable, str(leakgate), "doctor"],
            capture_output=True, text=True, timeout=15,
        )
        if lg.returncode != 0:
            problems.append("leakgate doctor failed (run: python3 ~/.config/agentsync/scripts/leakgate/leakgate.py doctor)")
    repo_checks: list[tuple[str, Path]] = []
    if "cli" in selected:
        repo_checks.append(("cli", CLI))
    if {"mac", "ios"} & set(selected):
        repo_checks.append(("apple", APPLE))
    for label, repo_path in repo_checks:
        if not (repo_path / ".git").exists():
            continue
        for remote in ("origin",):
            ref = f"refs/remotes/{remote}/main"
            chk = subprocess.run(
                ["git", "-C", str(repo_path), "show-ref", "--verify", "--quiet", ref],
                capture_output=True, text=True, timeout=10,
            )
            if chk.returncode != 0:
                continue
            counts = subprocess.run(
                ["git", "-C", str(repo_path), "rev-list", "--left-right", "--count", f"HEAD...{remote}/main"],
                capture_output=True, text=True, timeout=10,
            )
            if counts.returncode == 0 and len(counts.stdout.split()) == 2:
                ahead, behind = (int(x) for x in counts.stdout.split())
                if ahead > 0 and behind > 0:
                    problems.append(f"{label} HEAD diverged from {remote}/main (ahead {ahead}, behind {behind})")
    if problems:
        raise Failure("preflight failed: " + "; ".join(problems), hint="fix credentials/host access or diverged branches before start")


def _resolve_upstream_rev(repo_slug: str, local_dir: Path, *, use_tag: bool, no_fetch: bool) -> tuple[str, str]:
    """Return (rev_sha, ref_label) from GitHub (or local sibling repo when --no-fetch)."""
    if not no_fetch:
        url = f"https://github.com/{repo_slug}.git"
        if use_tag:
            res = subprocess.run(
                ["git", "ls-remote", "--tags", "--sort=-v:refname", url, "v*"],
                capture_output=True, text=True, timeout=20,
            )
            if res.returncode == 0 and res.stdout.strip():
                # Prefer dereferenced annotated tag commit (^{}) when present.
                lines = [ln.split("\t") for ln in res.stdout.strip().splitlines() if "\t" in ln]
                top_tag = lines[0][1].removesuffix("^{}")
                deref = next((sha for sha, ref in lines if ref == top_tag + "^{}"), None)
                return deref or lines[0][0], top_tag.removeprefix("refs/tags/")
        res = subprocess.run(
            ["git", "ls-remote", url, "refs/heads/main"],
            capture_output=True, text=True, timeout=20,
        )
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip().split()[0], "main"
    if local_dir.is_dir():
        ref = "HEAD"
        if use_tag:
            tag = subprocess.run(
                ["git", "-C", str(local_dir), "describe", "--tags", "--abbrev=0"],
                capture_output=True, text=True,
            ).stdout.strip()
            if tag:
                ref = tag
        sha = subprocess.run(
            ["git", "-C", str(local_dir), "rev-parse", f"{ref}^{{commit}}"],
            capture_output=True, text=True, check=True,
        ).stdout.strip()
        return sha, f"local:{ref}"
    raise Failure(f"cannot resolve upstream revision for {repo_slug}")


def sync_deps(*, commit: bool = False, use_tag: bool = False, no_fetch: bool = False, dry_run: bool = False) -> dict:
    """Sync seshkit-core and seshctl-core git revisions in corral-rs/Cargo.toml and Cargo.lock."""
    cargo_toml = CLI / "corral-rs/Cargo.toml"
    original = cargo_toml.read_text(encoding="utf-8")
    updated = original
    changes: dict[str, dict[str, str]] = {}
    unchanged: dict[str, str] = {}
    cargo_pkg_ids: list[str] = []
    for crate, (slug, local_dir) in UPSTREAM_REPOS.items():
        pattern = re.compile(rf'({re.escape(crate)}\s*=\s*\{{[^}}]*\brev\s*=\s*")([0-9a-f]{{7,40}})(")')
        match = pattern.search(updated)
        if not match:
            continue
        old_rev = match.group(2)
        new_rev, ref_label = _resolve_upstream_rev(slug, local_dir, use_tag=use_tag, no_fetch=no_fetch)
        if new_rev != old_rev:
            updated = pattern.sub(rf"\g<1>{new_rev}\g<3>", updated, count=1)
            changes[crate] = {"from": old_rev[:12], "to": new_rev[:12], "ref": ref_label}
            cargo_pkg_ids.append(f"git+https://github.com/{slug}?rev={old_rev}#{crate}")
        else:
            unchanged[crate] = old_rev[:12]
    if changes and not dry_run:
        lockfile = cargo_toml.with_name("Cargo.lock")
        original_lock = lockfile.read_bytes() if lockfile.exists() else None
        cargo_toml.write_text(updated, encoding="utf-8")

        def rollback() -> None:
            cargo_toml.write_text(original, encoding="utf-8")
            if original_lock is not None:
                lockfile.write_bytes(original_lock)
            elif lockfile.exists():
                lockfile.unlink()

        env = path_env(Path.home() / ".cargo/bin")
        cargo_args = ["cargo", "update", "--manifest-path", str(cargo_toml)]
        for pkg_id in cargo_pkg_ids:
            cargo_args += ["-p", pkg_id]
        try:
            res = subprocess.run(cargo_args, cwd=CLI, env=env, capture_output=True, text=True, timeout=180)
        except Exception:
            rollback()
            raise
        if res.returncode != 0:
            rollback()
            raise Failure(f"cargo update failed: {(res.stderr or res.stdout).strip()[:300]}")
        if commit:
            summary_parts = [f"{k}@{v['to']}" for k, v in changes.items()]
            git(CLI, "commit", "-q", "-m", "chore: sync " + ", ".join(summary_parts), "--",
                "corral-rs/Cargo.toml", "corral-rs/Cargo.lock")
    return {"updated": bool(changes), "changes": changes, "unchanged": unchanged,
            "committed": bool(changes and commit and not dry_run), "dry_run": dry_run}


def _ensure_public_tag_absent(repo_slug: str, tag: str) -> None:
    url = f"https://github.com/{repo_slug}.git"
    result = subprocess.run(["git", "ls-remote", "--tags", url, f"refs/tags/{tag}"],
                            capture_output=True, text=True, timeout=30)
    if result.returncode:
        detail = (result.stderr or result.stdout).strip()[:200]
        raise Failure(f"cannot verify public tag {tag} is absent on {repo_slug}: {detail or 'ls-remote failed'}")
    if result.stdout.strip():
        raise Failure(f"public tag {tag} already exists on {repo_slug}", hint="choose a new version")


def _release_notes_for_heading(changelog: str, heading: str) -> str:
    match = re.search(r"^##[ \t]+" + re.escape(heading) + r"[ \t]*\n(.*?)(?=^## |\Z)",
                      changelog, re.M | re.S)
    if not match:
        raise Failure(f"CHANGELOG.md has no current section '## {heading}'")
    body = match.group(1).strip()
    if not body:
        raise Failure(f"CHANGELOG.md section '## {heading}' has no release notes")
    return body + "\n"


def _reissue_state(release_id: str) -> tuple[dict, str, int, int]:
    if not release_id or Path(release_id).name != release_id or release_id in {".", ".."}:
        raise Failure("invalid release id for --reissue-from")
    old_workspace = RELEASES / release_id
    if not state_path(old_workspace).is_file():
        raise Failure(f"release {release_id} was not found")
    state = read_state(old_workspace)
    if state.get("mode") != "release":
        raise Failure("--reissue-from requires a real release")
    if state.get("status") != "failed":
        raise Failure(f"release {release_id} status is {state.get('status')}; --reissue-from requires a terminal failed release")
    if driver_alive(state):
        raise Failure(f"release {release_id} still has running drivers", hint="wait for the old release to stop")
    phases = state.get("phases") or {}
    if (phases.get("cli.tag") or {}).get("status") != "pending":
        raise Failure("old release cli.tag is not pending; refusing to reissue after publication")
    if (phases.get("mac.publish") or {}).get("status") != "pending":
        raise Failure("old release mac.publish is not pending; refusing to reissue after publication")
    if (phases.get("ios.deliver") or {}).get("status") != "succeeded":
        raise Failure("old release ios.deliver has not succeeded")
    versions = state.get("versions") or {}
    for component in COMPONENTS:
        info = versions.get(component)
        if not isinstance(info, dict) or not info.get("to"):
            raise Failure(f"old release state is missing the {component} target version")
    targets = {str(versions[component]["to"]) for component in COMPONENTS}
    if len(targets) != 1:
        raise Failure("old release targets differ across cli, mac and ios")
    try:
        mac_build = int(versions["mac"]["build"])
        ios_build = int(versions["ios"]["build"])
    except (KeyError, TypeError, ValueError):
        raise Failure("old release state is missing Apple build numbers")
    return state, targets.pop(), mac_build, ios_build


def _reissue_sources(target: str) -> tuple[str, str, dict[str, tuple[str, int]]]:
    for label, repo in (("CLI", CLI), ("Apple", APPLE)):
        if git(repo, "status", "--porcelain"):
            raise Failure(f"{label} source checkout has dirty edits",
                          hint="run --reissue-from from clean staging checkouts")
    current_cli = cli_version(CLI)
    if current_cli != target:
        raise Failure(f"CLI source version is {current_cli}, expected {target}; --reissue-from does not bump versions")
    source_versions = apple_versions((APPLE / "project.yml").read_text(encoding="utf-8"))
    for component in ("mac", "ios"):
        if source_versions[component][0] != target:
            raise Failure(f"Apple source {component} version is {source_versions[component][0]}, expected {target}")
    cli_changelog = (CLI / "CHANGELOG.md").read_text(encoding="utf-8")
    apple_changelog = (APPLE / "CHANGELOG.md").read_text(encoding="utf-8")
    for label, changelog, heading in (
        ("CLI", cli_changelog, target),
        ("Apple", apple_changelog, apple_heading(source_versions)),
    ):
        first = re.search(r"^##[ \t]+(.+?)[ \t]*$", changelog, re.M)
        if not first or first.group(1).strip() != heading:
            raise Failure(f"{label} CHANGELOG current heading does not match '{heading}'")
    cli_notes = _release_notes_for_heading(cli_changelog, target)
    apple_notes = _release_notes_for_heading(apple_changelog, apple_heading(source_versions))
    for label, notes in (("CLI", cli_notes), ("Apple", apple_notes)):
        if "ideas" in notes.lower():
            raise Failure(f"{label} release notes still mention Ideas",
                          hint="remove Ideas from the current changelog notes before reissuing")
    return cli_notes, apple_notes, source_versions


def _bump_reissue_apple(target: str, source_versions: dict[str, tuple[str, int]],
                        mac_build: int, ios_build: int) -> str:
    project_path = APPLE / "project.yml"
    changelog_path = APPLE / "CHANGELOG.md"
    project_text = project_path.read_text(encoding="utf-8")
    changelog_text = changelog_path.read_text(encoding="utf-8")
    targets = {"mac": (target, mac_build), "ios": (target, ios_build)}
    old_heading = apple_heading(source_versions)
    new_heading = apple_heading(targets)
    new_project = bump_apple_project(project_text, targets)
    if apple_versions(new_project) != targets:
        raise Failure("Apple project.yml build bump did not produce the expected versions")
    heading_pattern = re.compile(r"^##[ \t]+" + re.escape(old_heading) + r"[ \t]*$", re.M)
    if len(heading_pattern.findall(changelog_text)) != 1:
        raise Failure(f"Apple CHANGELOG current heading '{old_heading}' is missing or ambiguous")
    new_changelog = heading_pattern.sub(f"## {new_heading}", changelog_text, count=1)
    project_path.write_text(new_project, encoding="utf-8")
    changelog_path.write_text(new_changelog, encoding="utf-8")
    try:
        git(APPLE, "commit", "-q", "-m", f"release: {new_heading}", "--", "project.yml", "CHANGELOG.md")
    except Failure:
        project_path.write_text(project_text, encoding="utf-8")
        changelog_path.write_text(changelog_text, encoding="utf-8")
        raise
    head = git(APPLE, "rev-parse", "HEAD")
    changed = {line for line in git(APPLE, "show", "--pretty=format:", "--name-only", head).splitlines() if line}
    if changed != {"project.yml", "CHANGELOG.md"}:
        raise Failure("reissue commit touched unexpected files: " + ", ".join(sorted(changed)))
    return head


def _start_reissue(args) -> dict:
    old_state, target, old_mac_build, old_ios_build = _reissue_state(args.reissue_from)
    cli_notes, apple_notes, source_versions = _reissue_sources(target)
    selected = list(COMPONENTS)
    preflight(selected, rehearse=False)
    _ensure_public_tag_absent(CLI_REPO, f"v{target}")
    _ensure_public_tag_absent(MAC_PUBLIC_REPO, f"mac-v{target}")
    mac_build = max(source_versions["mac"][1], old_mac_build) + 1
    ios_build = max(source_versions["ios"][1], old_ios_build) + 1
    apple_head = _bump_reissue_apple(target, source_versions, mac_build, ios_build)
    release_id = time.strftime("%Y%m%d-%H%M%S")
    workspace = RELEASES / release_id
    workspace.mkdir(parents=True)
    (workspace / "cli-notes.md").write_text(cli_notes, encoding="utf-8")
    (workspace / "apple-notes.md").write_text(apple_notes, encoding="utf-8")
    clones = {}
    for name, repo in (("cli", CLI), ("apple", APPLE)):
        clone = workspace / name
        _clone_repo(repo, clone)
        clones[name] = git(clone, "rev-parse", "HEAD")
    if clones["apple"] != apple_head:
        raise Failure("fresh Apple clone does not match the reissue commit")
    versions = {component: {"from": target, "to": target} for component in COMPONENTS}
    versions["mac"]["build"] = mac_build
    versions["ios"]["build"] = ios_build
    phases = {}
    for lane, names in LANES.items():
        for name in names:
            skip = name == "ios.push" and "mac" in selected
            phases[name] = {"lane": lane, "status": "skipped" if skip else "pending"}
    state = {"id": release_id, "mode": "release", "workspace": str(workspace), "created": time.time(),
             "status": "running", "components": selected, "versions": versions,
             "ios_upload_only": getattr(args, "ios_upload_only", False) or bool(old_state.get("ios_upload_only")),
             "commits": clones, "phases": phases, "results": {}}
    write_state(workspace, state)
    spawn_drivers(workspace, lanes_of(state))
    return status_view(read_state(workspace))


def start(args, rehearse: bool) -> dict:
    if getattr(args, "reissue_from", None):
        if rehearse:
            raise Failure("--reissue-from is only available for start")
        return _start_reissue(args)
    report = plan()
    if report["blockers"] and not rehearse:
        raise Failure("release blocked: " + "; ".join(report["blockers"]))
    selected = args.components.split(",") if args.components else report["recommended"]
    if not selected or any(c not in COMPONENTS for c in selected):
        raise Failure("choose components from cli, mac, ios; plan recommends none", hint="run plan")
    if set(selected) & set(COUPLED_COMPONENTS):
        selected = [c for c in COMPONENTS if c in set(selected) | set(COUPLED_COMPONENTS)]
    if set(COUPLED_COMPONENTS).issubset(selected):
        cli_info = report["components"]["cli"]
        mac_info = report["components"]["mac"]
        ios_info = report["components"]["ios"]
        apple_product_files = mac_info["product_files"] + ios_info["product_files"]
        if cli_info["notes"] == "missing" and cli_info["product_files"] == 0 and mac_info["notes"] == "ready":
            cli_info["notes"] = "auto_sync"
            cli_info["sync_only"] = True
            cli_info["sync_with"] = "mac,ios"
        if mac_info["notes"] == "missing" and apple_product_files == 0 and cli_info["notes"] == "ready":
            for apple_comp in (mac_info, ios_info):
                apple_comp["notes"] = "auto_sync"
                apple_comp["sync_only"] = True
                apple_comp["sync_with"] = "cli"
    for component in selected:
        info = report["components"][component]
        if not rehearse and info["notes"] not in ("ready", "auto_sync"):
            raise Failure(f"{component}: write bilingual ## Unreleased notes first", hint="see RELEASE_RUNBOOK")
        if not rehearse and info.get("blocked"):
            raise Failure(f"{component}: {info['blocked']}", hint="wait for that work to be committed")
        if not rehearse and info.get("hold"):
            raise Failure(f"{component}: release is on hold: {info['hold']}")
    preflight(selected, rehearse=rehearse)
    release_id = time.strftime("%Y%m%d-%H%M%S") + ("-rehearsal" if rehearse else "")
    workspace = RELEASES / release_id
    workspace.mkdir(parents=True)
    step = args.bump
    project = apple_versions((APPLE / "project.yml").read_text())
    cli_notes = unreleased((CLI / "CHANGELOG.md").read_text())
    apple_notes = unreleased((APPLE / "CHANGELOG.md").read_text())
    synced_to = None
    if set(selected) & set(COUPLED_COMPONENTS):
        synced_to = sync_next_version(
            report["components"]["cli"]["current"],
            report["components"]["mac"]["current"],
            cli_notes["step"],
            apple_notes["step"],
            explicit_step=step,
            ios_current=report["components"]["ios"]["current"],
            ios_step=apple_notes["step"],
        )
    versions = {}
    for component in selected:
        info = report["components"][component]
        new = synced_to if component in COUPLED_COMPONENTS else (
            next_version(info["current"], step) if step else info["next"]
        )
        versions[component] = {"from": info["current"], "to": new}
        if info.get("sync_only"):
            versions[component]["sync_only"] = True
        if component in project:
            versions[component]["build"] = project[component][1] + 1
    clones = {}
    for name, repo in (("cli", CLI), ("apple", APPLE)):
        if name == "cli" and "cli" not in selected:
            continue
        if name == "apple" and not {"mac", "ios"} & set(selected):
            continue
        clones[name] = prepare_clone(repo, workspace / name, versions, rehearse, workspace)
    phases = {}
    for lane, names in LANES.items():
        if lane not in selected:
            continue
        for name in names:
            skip = (rehearse and name in PUBLISHING) or (name == "ios.push" and "mac" in selected)
            phases[name] = {"lane": lane, "status": "skipped" if skip else "pending"}
    state = {"id": release_id, "mode": "rehearsal" if rehearse else "release", "workspace": str(workspace),
             "created": time.time(), "status": "running", "components": selected, "versions": versions,
             "ios_upload_only": getattr(args, "ios_upload_only", False),
             "commits": clones, "phases": phases, "results": {}}
    write_state(workspace, state)
    spawn_drivers(workspace, lanes_of(state))
    return status_view(read_state(workspace))


def _clone_repo(repo: Path, clone: Path) -> None:
    git(WORKSPACE, "clone", "-q", "--no-hardlinks", "--single-branch", "--branch", "main", str(repo), str(clone))
    for remote in git(repo, "remote").split():
        url = git(repo, "remote", "get-url", remote)
        if remote == "origin":
            git(clone, "remote", "set-url", "origin", url)
        else:
            git(clone, "remote", "add", remote, url)


def prepare_clone(repo: Path, clone: Path, versions: dict, rehearse: bool, workspace: Path) -> str:
    """Commit the version bump (in the clone only for rehearsals) and snapshot that commit."""
    if not rehearse:
        bump(repo, versions, workspace, rehearse=False)
    _clone_repo(repo, clone)
    if rehearse:
        bump(clone, versions, workspace, rehearse=True)
    return git(clone, "rev-parse", "HEAD")


REHEARSAL_NOTES = "## Unreleased\n\n### English\n\n- Rehearsal build.\n\n### 简体中文\n\n- 演练构建。\n\n"


def _prepend_unreleased_notes(changelog: Path, snippet: str) -> None:
    text = changelog.read_text()
    first = re.search(r"^## ", text, re.M)
    if first:
        changelog.write_text(text[:first.start()] + snippet + text[first.start():])
    else:
        changelog.write_text(text.rstrip() + "\n\n" + snippet)


def bump(repo: Path, versions: dict, workspace: Path, *, rehearse: bool) -> None:
    changelog = repo / "CHANGELOG.md"
    if rehearse and unreleased(changelog.read_text())["notes"] != "ready":
        _prepend_unreleased_notes(changelog, REHEARSAL_NOTES)
    if (repo / "corral-rs/Cargo.toml").exists():
        if not rehearse and unreleased(changelog.read_text())["notes"] != "ready" and versions["cli"].get("sync_only"):
            _prepend_unreleased_notes(
                changelog,
                sync_release_notes(versions["cli"]["to"], versions["cli"]["from"], "Corral Mac & iPhone"),
            )
        old, new = versions["cli"]["from"], versions["cli"]["to"]
        files = bump_cli_files(repo, old, new)
        notes = unreleased(changelog.read_text())["body"]
        changelog.write_text(promote_unreleased(changelog.read_text(), new))
        (workspace / "cli-notes.md").write_text(notes)
        message = f"release: v{new}"
    else:
        apple_comps = [c for c in ("mac", "ios") if c in versions]
        if (not rehearse and unreleased(changelog.read_text())["notes"] != "ready"
                and apple_comps and all(versions[c].get("sync_only") for c in apple_comps)):
            prev_vals = list(dict.fromkeys(versions[c]["from"] for c in apple_comps))
            prev_label = prev_vals[0] if len(prev_vals) == 1 else " / ".join(prev_vals)
            _prepend_unreleased_notes(
                changelog,
                sync_release_notes(versions[apple_comps[0]]["to"], prev_label, "Corral CLI"),
            )
        targets = {c: (v["to"], v["build"]) for c, v in versions.items() if c in ("mac", "ios")}
        project = repo / "project.yml"
        project.write_text(bump_apple_project(project.read_text(), targets))
        notes = unreleased(changelog.read_text())["body"]
        heading = apple_heading(targets)
        changelog.write_text(promote_unreleased(changelog.read_text(), heading))
        (workspace / "apple-notes.md").write_text(notes)
        files = ["project.yml"]
        message = f"release: {heading}"
    # Commit only the release files; other agents' staged or unstaged work stays untouched.
    git(repo, "commit", "-q", "-m", message, "--", *files, "CHANGELOG.md")


def spawn_drivers(workspace: Path, lanes: list[str]) -> None:
    """One detached driver per lane, so a failed lane can resume while the others keep running."""
    log = (workspace / "driver.log").open("ab")
    with locked(workspace):
        state = read_state(workspace)
        for key in ("driver_pids", "driver_spawned"):
            if not isinstance(state.get(key), dict):
                state[key] = {}  # Single-driver workspaces stored scalars here.
        for lane in lanes:
            process = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "_drive", str(workspace), lane],
                                       stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
            state["driver_pids"][lane] = process.pid
            state["driver_spawned"][lane] = time.time()
        state.update(status="running", finished=None)
        write_state(workspace, state)


# ---------- driver ----------

class Context:
    def __init__(self, workspace: Path):
        self.workspace = workspace
        self.state = read_state(workspace)
        self.cli = workspace / "cli"
        self.apple = workspace / "apple"
        self.logs = workspace / "logs"
        self.config = config()
        self.known = load_known([CLI / "scripts/release_known_issues.json",
                                 APPLE / "scripts/release_known_issues.json"])
        self.rehearsal = self.state["mode"] == "rehearsal"

    def version(self, component: str) -> str:
        return self.state["versions"][component]["to"]

    def log(self, phase: str) -> Path:
        # Workflow-backed phases log elsewhere; a fresh iOS-only release may
        # reach a directly written delivery log before this directory exists.
        self.logs.mkdir(parents=True, exist_ok=True)
        return self.logs / f"{phase}.log"

    def workflow(self, phase: str, repo: Path, argv: list[str], *, resource: str | None = None,
                 timeout: float = 3600) -> Path:
        """Run through agent_workflow for its machine-wide resource locks and receipts."""
        command = [sys.executable, str(AGENT_WORKFLOW), "--json", "run", "--repo", str(repo), "--require-clean",
                   "--timeout", str(int(timeout))]
        if resource:
            command += ["--resource", resource]
        deadline = time.monotonic() + RESOURCE_WAIT_SECONDS
        while True:
            result = subprocess.run([*command, "--", *argv], capture_output=True, text=True)
            envelope = json.loads(result.stdout or "{}")
            error = envelope.get("error") or {}
            if error.get("code") != "resource_busy":
                break
            if time.monotonic() >= deadline:
                raise Failure(f"resource {resource} stayed busy for an hour", hint="inspect its owner")
            update_phase(self.workspace, phase, note=f"waiting for {resource}")
            time.sleep(20)
        data = envelope.get("data") or {}
        # A failed run reports its step results, including the log path, inside the error.
        results = data.get("results") or error.get("results") or [{}]
        step_log = Path(results[0].get("log_path") or self.log(phase))
        update_phase(self.workspace, phase, log=str(step_log), note=None)
        if data.get("status") != "succeeded":
            raise Failure(error.get("message") or f"{phase} failed", log=step_log, excerpt=excerpt(step_log))
        return step_log

    def warnings_gate(self, logs: list[Path], scope: str) -> str:
        found = []
        for log in logs:
            if log.exists():
                found += warnings_in(log.read_text(errors="replace"))
        matched, new = unknown_warnings(list(dict.fromkeys(found)), self.known["warnings"], scope)
        if new:
            raise Failure(f"{len(new)} new warning(s)", excerpt=new[:EXCERPT_LINES],
                          hint="fix owned code or register an assessed entry in scripts/release_known_issues.json")
        return f"warnings: {len(matched)} known" if matched else "no warnings"


def phase_cli_env(ctx: Context) -> str:
    log = ctx.log("cli.env")
    env = path_env(Path.home() / ".cargo/bin")
    must(["cargo", "--version"], log, "cargo not found", cwd=ctx.cli, env=env)
    must(["rustc", "--version"], log, "rustc not found", cwd=ctx.cli, env=env)
    must(["tmux", "-V"], log, "tmux not found", cwd=ctx.cli, env=env)
    return "rust toolchain and tmux verified"


def phase_cli_gate(ctx: Context) -> str:
    _ensure_cache_dir(CARGO_TARGET_CACHE)
    cargo_bin = Path.home() / ".cargo/bin"
    log = ctx.workflow("cli.gate", ctx.cli, [
        "env", f"PATH={cargo_bin}{os.pathsep}{os.environ.get('PATH', '')}",
        f"CARGO_TARGET_DIR={CARGO_TARGET_CACHE}",
        sys.executable, "scripts/ci-test.py",
    ], resource="corral-cli-checks")
    report = ci_report(log.read_text(errors="replace")) or {}
    return f"{report.get('ran_tests', '?')} checks passed, 0 failed"


def phase_cli_build(ctx: Context) -> str:
    dist = ctx.workspace / "dist"
    shutil.rmtree(dist, ignore_errors=True)
    _ensure_cache_dir(CARGO_TARGET_CACHE)
    cargo_bin = Path.home() / ".cargo/bin"
    log = ctx.workflow("cli.build", ctx.cli, [
        "env", f"PATH={cargo_bin}{os.pathsep}{os.environ.get('PATH', '')}",
        f"CARGO_TARGET_DIR={CARGO_TARGET_CACHE}",
        "bash", "scripts/build-dist.sh", str(dist),
    ], resource=HEAVY_BUILD_RESOURCE, timeout=3600)
    missing = (dist / "not-built.txt").read_text().strip() if (dist / "not-built.txt").exists() else ""
    archives = sorted(p.name for p in dist.glob("corral-*.tar.gz"))
    if missing or len(archives) != REQUIRED_ARCHIVES:
        raise Failure(f"incomplete archive set ({len(archives)} archives; not built: {missing or 'none'})", log=log)
    if any(not name.startswith(f"corral-{ctx.version('cli')}-") for name in archives):
        raise Failure("archive versions differ from the release version", log=log)
    return f"{len(archives)} archives; " + ctx.warnings_gate([log], "cli.build")


def phase_cli_linux(ctx: Context) -> str:
    host = ctx.config.get("linux_host")
    if not host:
        raise Skip("no linux_host in ~/.config/corral/release/config.json")
    log = ctx.log("cli.linux")
    remote = f".cache/corral-release/{ctx.state['id']}"
    raw_arch = subprocess.run(["ssh", "-o", "ConnectTimeout=10", host, "uname -m"], capture_output=True, text=True,
                              timeout=60).stdout.strip()
    rust_arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(raw_arch, raw_arch)
    linux_pkg = next(iter(sorted((ctx.workspace / "dist").glob(f"*{rust_arch}-unknown-linux-gnu.tar.gz"))), None)
    if not linux_pkg:
        raise Failure(f"no Linux archive for {rust_arch or 'unreachable host'}")
    archive = subprocess.run(["git", "-C", str(ctx.cli), "archive", "HEAD"], capture_output=True, check=True).stdout
    must(["ssh", host, f"rm -rf {remote} && mkdir -p {remote}/source {remote}/pkg && tar -xf - -C {remote}/source"],
         log, "cannot copy the source snapshot to the Linux host", input_bytes=archive)
    must(["scp", "-q", str(linux_pkg), f"{host}:{remote}/pkg/"], log, "cannot copy the archive to the Linux host")
    script = (f'export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"; '
              f'cd {remote} && tar -xzf pkg/{linux_pkg.name} -C pkg && '
              './pkg/corral --version && ./pkg/corral describe --json >/dev/null && '
              './pkg/corral-tui-rs --demo --bench && '
              'command -v cargo >/dev/null && '
              f'cd source && CORRAL_CI_STAMP=$HOME/{remote}/corral-ci-stamp python3 scripts/ci-test.py')
    run_logged(["ssh", host, script], log, timeout=3600)
    text = log.read_text(errors="replace")
    if f"corral {ctx.version('cli')}" not in text:
        raise Failure("published Linux binary did not run or report expected version", log=log, excerpt=excerpt(log))
    report = ci_report(text)
    if not report or report.get("phase") != "final" or not report.get("coverage_ok") or not report.get("ran_tests"):
        raise Failure("Linux suite did not complete with full coverage", log=log, excerpt=excerpt(log))
    known, new = unknown_failures(report.get("failed_ids", []), ctx.known["test_failures"], "linux")
    if new:
        raise Failure(f"{len(new)} new Linux failure(s)", log=log, excerpt=new[:EXCERPT_LINES],
                      hint="fix, or reproduce on the previous tag and register the environment cause")
    subprocess.run(["ssh", host, f"rm -rf {remote}"], capture_output=True, timeout=120)
    note(ctx.workspace, "linux_known_failures", known)
    return f"{report.get('ran_tests')} tests on {rust_arch}; {len(known)} known failure(s)"


def push(repo: Path, remote: str, refs: list[str], log: Path, env: dict | None = None) -> None:
    """Push tags first; `main` may already have moved on remotely, which is fine when it contains HEAD."""
    tags = [r for r in refs if r != "main"]
    if tags:
        must(["git", "-C", str(repo), "push", remote, *tags], log, f"pushing {' '.join(tags)} to {remote} failed",
             env=env)
    if "main" in refs and run_logged(["git", "-C", str(repo), "push", remote, "main"], log, env=env):
        git(repo, "fetch", "-q", remote, "main")
        if subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", "HEAD", "FETCH_HEAD"]).returncode:
            raise Failure(f"{remote}/main has diverged from the release commit", log=log, excerpt=excerpt(log))


def phase_cli_tag(ctx: Context) -> str:
    tag = "v" + ctx.version("cli")
    log = ctx.log("cli.tag")
    existing = git(ctx.cli, "rev-parse", "-q", "--verify", f"refs/tags/{tag}^{{commit}}", check=False)
    if existing and existing != git(ctx.cli, "rev-parse", "HEAD"):
        raise Failure(f"tag {tag} already points at another commit")
    if not existing:
        git(ctx.cli, "tag", "-a", tag, "-F", str(ctx.workspace / "cli-notes.md"))
    # cli.gate already verified fmt/clippy/test on this exact commit; skip duplicate pre-push test runs
    # while keeping global leakgate hooks active.
    env = path_env(Path.home() / ".cargo/bin", CORRAL_SKIP_PUSH_GATE="1")
    remote_tag = git(ctx.cli, "ls-remote", "--tags", "origin", f"refs/tags/{tag}", check=False)
    if not remote_tag:
        push(ctx.cli, "origin", ["main", tag], log, env)
    # Publish a sanitized snapshot commit on top of public GitHub main so private
    # development history never reaches the public repository (owner decision 2026-11-27).
    public_tree = ctx.workspace / "cli-public-tree"
    shutil.rmtree(public_tree, ignore_errors=True)
    public_tree.mkdir(parents=True)
    archive = subprocess.run(["git", "-C", str(ctx.cli), "archive", "HEAD"], capture_output=True, check=True).stdout
    must(["tar", "-xf", "-", "-C", str(public_tree)], log, "cannot export CLI snapshot", input_bytes=archive)
    if (CLI / ".leakignore").is_file():
        shutil.copy2(CLI / ".leakignore", public_tree / ".leakignore")
    public = ctx.workspace / "cli-public"
    if not (public / ".git").exists():
        for attempt in range(3):
            shutil.rmtree(public, ignore_errors=True)
            if not run_logged(["git", "clone", "-q", "--depth", "1", f"git@github.com:{CLI_REPO}.git", str(public)], log):
                break
            if attempt == 2:
                raise Failure("cannot clone the public CLI repository", log=log, excerpt=excerpt(log))
            time.sleep(10)
    must(["rsync", "-a", "--delete", "--exclude", ".git", f"{public_tree}/", f"{public}/"], log,
         "cannot synchronize the public CLI tree")
    if git(public, "status", "--porcelain"):
        git(public, "add", "-A")
        git(public, "commit", "-q", "-m", f"release: {tag}")
    existing_public = git(public, "rev-parse", "-q", "--verify", f"refs/tags/{tag}^{{commit}}", check=False)
    if existing_public and existing_public != git(public, "rev-parse", "HEAD"):
        raise Failure(f"public tag {tag} already points at another commit", log=log)
    if not existing_public:
        git(public, "tag", "-a", tag, "-F", str(ctx.workspace / "cli-notes.md"))
    push(public, "origin", ["main", tag], log, env)
    return f"{tag} pushed to origin and github (sanitized snapshot)"


def phase_cli_publish(ctx: Context) -> str:
    tag = "v" + ctx.version("cli")
    cargo_bin = Path.home() / ".cargo/bin"
    ctx.workflow("cli.publish", ctx.cli, [
        "env", f"PATH={cargo_bin}{os.pathsep}{os.environ.get('PATH', '')}",
        "CORRAL_SKIP_CI_CHECK=1",
        f"RELEASE_NOTES_FILE={ctx.workspace / 'cli-notes.md'}", f"CORRAL_DIST_DIR={ctx.workspace / 'dist'}",
        f"CORRAL_REQUIRE_ARCHIVES={REQUIRED_ARCHIVES}", "bash", "scripts/publish-release.sh", tag,
    ], resource="corral-cli-publication", timeout=3600)
    return f"https://github.com/{CLI_REPO}/releases/tag/{tag}"


def gh_json(*args: str) -> dict:
    result = subprocess.run(["gh", "api", *args], capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise Failure(f"gh api {args[0]} failed: {result.stderr.strip()[:200]}")
    return json.loads(result.stdout)


def phase_cli_verify(ctx: Context) -> str:
    tag = "v" + ctx.version("cli")
    release = gh_json(f"repos/{CLI_REPO}/releases/tags/{tag}")
    names = [asset["name"] for asset in release["assets"]]
    archives = [n for n in names if n.startswith(f"corral-{ctx.version('cli')}-") and n.endswith(".tar.gz")]
    problems = []
    if release["draft"] or release["prerelease"]:
        problems.append("release is draft or prerelease")
    if gh_json(f"repos/{CLI_REPO}/releases/latest")["tag_name"] != tag:
        problems.append("release is not latest")
    if len(archives) < REQUIRED_ARCHIVES or "SHA256SUMS" not in names:
        problems.append(f"assets incomplete: {len(archives)} archives")
    if "### 简体中文" not in (release.get("body") or ""):
        problems.append("bilingual release notes missing")
    formula = gh_json("repos/x0c/homebrew-tap/contents/Formula/corral.rb")
    if f'version "{ctx.version("cli")}"' not in base64.b64decode(formula["content"]).decode():
        problems.append("Homebrew formula not updated")
    if problems:
        raise Failure("; ".join(problems))
    return f"{len(archives)} archives, checksums, notes and formula verified"


def _host_rust_target() -> str | None:
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64", "amd64": "x86_64"}.get(platform.machine().lower())
    if not arch:
        return None
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-gnu"
    return None


def phase_cli_install(ctx: Context) -> str:
    log = ctx.log("cli.install")
    version = ctx.version("cli")
    local_bin = Path.home() / ".local/bin"
    local_bin.mkdir(parents=True, exist_ok=True)
    host_target = _host_rust_target()
    prebuilt = (ctx.workspace / "dist" / f"corral-{version}-{host_target}.tar.gz") if host_target else None
    with tempfile.TemporaryDirectory(prefix="corral-install-") as tmp_dir:
        prebuilt_signed = False
        extracted_host_app: Path | None = None
        if prebuilt and prebuilt.is_file():
            with tarfile.open(prebuilt, "r:gz") as tf:
                names = set(tf.getnames())
                if sys.platform == "darwin" and any(n == "CorralHost.app" or n.startswith("CorralHost.app/") for n in names):
                    host_members = [m for m in tf.getmembers() if m.name == "CorralHost.app" or m.name.startswith("CorralHost.app/")]
                    tf.extractall(tmp_dir, members=host_members)
                    extracted_host_app = Path(tmp_dir) / "CorralHost.app"
                else:
                    cli_member = None
                    for candidate in ("corral", "corral-rs"):
                        try:
                            m = tf.getmember(candidate)
                            if m.isfile():
                                cli_member = m
                                break
                        except KeyError:
                            continue
                    if cli_member is None:
                        raise Failure("unexpected archive entry: missing corral binary", log=log)
                    extracted = tf.extractfile(cli_member)
                    assert extracted is not None
                    (Path(tmp_dir) / "corral").write_bytes(extracted.read())
                tui_member = tf.getmember("corral-tui-rs")
                if not tui_member.isfile():
                    raise Failure("unexpected archive entry: corral-tui-rs", log=log)
                extracted_tui = tf.extractfile(tui_member)
                assert extracted_tui is not None
                (Path(tmp_dir) / "corral-tui-rs").write_bytes(extracted_tui.read())
            prebuilt_signed = True
            tui_src = Path(tmp_dir) / "corral-tui-rs"
            cli_src = Path(tmp_dir) / "corral"
        else:
            env = path_env(Path.home() / ".cargo/bin")
            must(["cargo", "build", "--release", "--manifest-path", "corral-rs/Cargo.toml", "--bin", "corral-rs", "--bin", "corral-tui-rs"],
                 log, "local corral-rs + corral-tui-rs release build failed", cwd=CLI, env=env)
            cli_src = CLI / "corral-rs/target/release/corral-rs"
            tui_src = CLI / "corral-rs/target/release/corral-tui-rs"

        if sys.platform == "darwin":
            host_app_dest = Path(os.environ.get("CORRAL_HOST_APP_PATH", str(Path.home() / "Library/Application Support/Corral/CorralHost.app")))
            pkg_script = str(CLI / "corral-rs/scripts/package-macos-host-app.sh")
            if extracted_host_app is None:
                built_app = Path(tmp_dir) / "CorralHost.app"
                must(["bash", pkg_script, "build", str(cli_src), version, str(built_app), "--no-timestamp"],
                     log, "macOS CorralHost.app packaging failed")
                extracted_host_app = built_app
            must(["bash", pkg_script, "install", str(extracted_host_app), str(host_app_dest)],
                 log, "macOS CorralHost.app install failed")
            corral_link = local_bin / "corral"
            if corral_link.exists() or corral_link.is_symlink():
                corral_link.unlink()
            corral_link.symlink_to(host_app_dest / "Contents/MacOS/corral")
        else:
            dst = local_bin / "corral"
            tmp = local_bin / f".corral.tmp.{os.getpid()}"
            if tmp.exists() or tmp.is_symlink():
                tmp.unlink()
            shutil.copy2(cli_src, tmp)
            tmp.chmod(0o755)
            tmp.replace(dst)

        tui_dst = local_bin / "corral-tui-rs"
        tui_tmp = local_bin / f".corral-tui-rs.tmp.{os.getpid()}"
        if tui_tmp.exists() or tui_tmp.is_symlink():
            tui_tmp.unlink()
        shutil.copy2(tui_src, tui_tmp)
        tui_tmp.chmod(0o755)
        if sys.platform == "darwin" and shutil.which("codesign"):
            if not (prebuilt_signed and subprocess.run(
                ["codesign", "--verify", "--strict", str(tui_tmp)],
                capture_output=True,
            ).returncode == 0):
                must(["codesign", "--force", "--sign", "-", "--identifier", "com.caozc.corral.tui", str(tui_tmp)],
                     log, "ad-hoc codesign failed for corral-tui-rs")
        tui_tmp.replace(tui_dst)
    link = local_bin / "corral-rs"
    if link.exists() or link.is_symlink():
        link.unlink()
    link.symlink_to(local_bin / "corral")
    output = subprocess.run([str(local_bin / "corral"), "--version"], capture_output=True, text=True).stdout.splitlines()
    if not output or version not in output[0]:
        raise Failure(f"installed corral does not report {version}", log=log)
    result = f"local binaries {version}"
    if subprocess.run(["brew", "list", "--versions", "corral"], capture_output=True).returncode == 0:
        tap = subprocess.run(["brew", "--repo", "x0c/tap"], capture_output=True, text=True).stdout.strip()
        env = path_env(HOMEBREW_NO_AUTO_UPDATE="1")
        must(["git", "-C", tap, "pull", "-q", "--ff-only"], log, "Homebrew tap refresh failed")
        run_logged(["brew", "upgrade", TAP_FORMULA], log, env=env, timeout=1800)
        must(["brew", "test", TAP_FORMULA], log, "brew test failed", env=env, timeout=600)
        listed = subprocess.run(["brew", "list", "--versions", "corral"], capture_output=True, text=True).stdout
        if version not in listed:
            raise Failure(f"Homebrew still has {listed.strip()}", log=log, excerpt=excerpt(log))
        result += f"; Homebrew {version} upgraded and tested"
    return result


def ios_derived_data() -> Path:
    _ensure_cache_dir(DERIVED_DATA_CACHE)
    return _ensure_cache_dir(DERIVED_DATA_CACHE / "ios-release")


def phase_ios_build(ctx: Context) -> str:
    dd = ios_derived_data()
    pro_overlay = Path.home() / ".config/corral/release/apple-pro"
    overlay_backups: dict[Path, tuple[bytes, int] | None] = {}
    plist_backups: dict[Path, bytes] = {}
    if not os.environ.get("CORRAL_OPEN_SOURCE_ONLY") and (pro_overlay / "project.pro.yml").is_file():
        for plist_rel in ("iOS/Info.plist", "macOS/Info.plist", "macOS/Store-Info.plist"):
            plist_path = ctx.apple / plist_rel
            if plist_path.is_file():
                plist_backups[plist_path] = plist_path.read_bytes()
        for source_file in pro_overlay.rglob("*"):
            if not source_file.is_file():
                continue
            dest = ctx.apple / source_file.relative_to(pro_overlay)
            if dest not in overlay_backups:
                overlay_backups[dest] = ((dest.read_bytes(), dest.stat().st_mode & 0o777)
                                         if dest.is_file() else None)
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source_file, dest)
    try:
        log = ctx.workflow("ios.build", ctx.apple, ["env", "CONFIGURATION=Release", "DESTINATION=generic/platform=iOS",
                                                     f"DERIVED_DATA={dd}",
                                                     "bash", "scripts/ios_sim.sh", "build"], resource=HEAVY_BUILD_RESOURCE)
    finally:
        for plist_path, original in plist_backups.items():
            plist_path.write_bytes(original)
        for overlay_file, backup in overlay_backups.items():
            if backup is None:
                if overlay_file.exists():
                    overlay_file.unlink()
            else:
                original, mode = backup
                overlay_file.parent.mkdir(parents=True, exist_ok=True)
                overlay_file.write_bytes(original)
                overlay_file.chmod(mode)
    if not ios_app(ctx).is_dir():
        raise Failure("Release iPhone app was not produced", log=log)
    return ctx.warnings_gate([log], "apple")


def ios_app(ctx: Context) -> Path:
    cached = ios_derived_data() / "Build/Products/Release-iphoneos/Corral.app"
    if cached.is_dir():
        return cached
    return ctx.apple / ".derivedData/Build/Products/Release-iphoneos/Corral.app"


def phase_ios_deliver(ctx: Context) -> str:
    app = ios_app(ctx)
    info_path = app / "Info.plist"
    if not info_path.is_file():
        raise Failure("iPhone app Info.plist is missing", hint="rerun ios.build")
    try:
        info = plistlib.loads(info_path.read_bytes())
    except Exception as error:
        raise Failure(f"cannot read iPhone app Info.plist: {error}")
    version = ctx.version("ios")
    build = ctx.state["versions"]["ios"].get("build")
    if str(info.get("CFBundleShortVersionString")) != version or str(info.get("CFBundleVersion")) != str(build):
        raise Failure(
            f"iPhone app is {info.get('CFBundleShortVersionString')} ({info.get('CFBundleVersion')}), "
            f"expected {version} ({build}); refusing to upload a stale build", hint="rerun ios.build")
    if version == "1.2.0":
        _reject_ideas_artifacts(app, "iPhone app")
    device = ctx.config.get("ios_device")
    notes = (ctx.workspace / "apple-notes.md").read_text(encoding="utf-8").strip()
    argv = ["ios-deliver", "--json", "run", str(app), "--notes", notes, "--wait"]
    if device and not ctx.state.get("ios_upload_only"):
        argv[4:4] = ["--device", device, "--mode", "both"]
    else:
        argv[4:4] = ["--mode", "upload"]
    result = subprocess.run(argv, capture_output=True, text=True, timeout=3600, check=False)
    ctx.log("ios.deliver").write_text(result.stdout + result.stderr)
    data = (json.loads(result.stdout.splitlines()[-1]) if result.stdout.strip() else {}).get("data") or {}
    uploaded = data.get("release_id") and not data.get("upload_error")
    if not uploaded:
        raise Failure("AppShelf upload was not confirmed", log=ctx.log("ios.deliver"),
                      excerpt=[json.dumps(data.get("upload_error") or data.get("error"))])
    installation = data.get("installation")
    install_error = (data.get("install_error") or {}).get("code")
    if installation == "verified":
        install = "installed"
    elif installation == "verified_mdm":
        install = "installed on enrolled devices via MDM; target device not verified"
        if install_error:
            install += f" ({install_error})"
    else:
        install = f"target device installation unverified ({install_error or installation or 'unknown'})"
    note(ctx.workspace, "ios", {"page_url": data.get("page_url"), "install": install, "job": data.get("job_id")})
    return f"uploaded to {data.get('page_url')}; {install}"


def phase_ios_push(ctx: Context) -> str:
    push(ctx.apple, "origin", ["main"], ctx.log("ios.push"))
    return "release commit pushed to origin"


def phase_mac_export(ctx: Context) -> str:
    tree = ctx.workspace / "public-tree"
    shutil.rmtree(tree, ignore_errors=True)
    recipe = Path(ctx.config.get("apple_export_recipe", PRIVATE / "apple-export/recipe.json")).expanduser()
    log = ctx.log("mac.export")
    code = run_logged([sys.executable, str(CLI / "scripts/export_public_source.py"), "--source", str(ctx.apple),
                       "--commit", "HEAD", "--output", str(tree), "--recipe", str(recipe),
                       "--receipt", str(ctx.workspace / "export-receipt.json")], log)
    if code:
        first = log.read_text(errors="replace").split("\n$ ", 1)[-1].splitlines()[1:2]
        message = json.loads(first[0])["error"]["message"] if first and first[0].startswith("{") else "export failed"
        raise Failure(message, log=log, hint=f"update {recipe} (replace_all or a per-path rule)")
    receipt = json.loads((ctx.workspace / "export-receipt.json").read_text())
    if ((getattr(ctx, "state", {}) or {}).get("versions", {}).get("mac") or {}).get("to") == "1.2.0":
        _reject_ideas_artifacts(tree, "Mac export")
    return f"{receipt['file_count']} files, {len(receipt['transforms'])} transformed"


def phase_mac_public(ctx: Context) -> str:
    public = ctx.workspace / "public"
    log = ctx.log("mac.public")
    if not (public / ".git").exists():
        for attempt in range(3):
            shutil.rmtree(public, ignore_errors=True)
            if not run_logged(["git", "clone", "-q", f"https://github.com/{MAC_PUBLIC_REPO}.git", str(public)], log):
                break
            if attempt == 2:
                raise Failure("cannot clone the public Apple repository", log=log, excerpt=excerpt(log))
            time.sleep(10)
    must(["rsync", "-a", "--delete", "--exclude", ".git", f"{ctx.workspace / 'public-tree'}/", f"{public}/"], log,
         "cannot synchronize the public tree")
    if git(public, "status", "--porcelain"):
        git(public, "add", "-A")
        git(public, "commit", "-q", "-m", "release: " + apple_heading(
            {c: (v["to"], v.get("build", 0)) for c, v in ctx.state["versions"].items() if c == "mac"}))
        return f"public commit {git(public, 'rev-parse', '--short', 'HEAD')}"
    return "public source unchanged"


def phase_mac_analyze(ctx: Context) -> str:
    if (ctx.state.get("versions", {}).get("mac") or {}).get("sync_only"):
        raise Skip("version-sync release with no Mac code changes")
    if os.environ.get("CORRAL_RELEASE_MAC_ANALYZE") != "1":
        raise Skip("covered by mac.prepare Release warnings gate (set CORRAL_RELEASE_MAC_ANALYZE=1 to run Debug analyze)")
    _ensure_cache_dir(DERIVED_DATA_CACHE)
    dd = _ensure_cache_dir(DERIVED_DATA_CACHE / "mac-debug")
    log = ctx.workflow("mac.analyze", ctx.apple, ["bash", "-c", (
        f"xcodegen generate -q && xcodebuild -project Corral.xcodeproj -scheme CorralMac -configuration Debug "
        f"-destination platform=macOS -derivedDataPath '{dd}' -skipPackagePluginValidation build analyze")],
        resource=HEAVY_BUILD_RESOURCE)
    return ctx.warnings_gate([log], "apple")


def phase_mac_prepare(ctx: Context) -> str:
    receipt_dir = ctx.workspace / "mac"
    receipt = receipt_dir / "receipt.json"
    if receipt_dir.exists() and (not receipt.exists() or json.loads(receipt.read_text()).get("phase") not in {"prepared", "notarizing", "notarized", "publishing", "complete"}):
        shutil.rmtree(receipt_dir)  # An interrupted preparation restarts from a clean receipt directory.
    _ensure_cache_dir(DERIVED_DATA_CACHE)
    dd = _ensure_cache_dir(DERIVED_DATA_CACHE / "mac-release")
    ctx.workflow("mac.prepare", ctx.apple, [
        "python3", "scripts/publish-mac-release.py", "--prepare-only", "--public-source", str(ctx.workspace / "public"),
        "--notes-file", str(ctx.workspace / "apple-notes.md"), "--receipt-dir", str(receipt_dir),
        "--derived-data", str(dd),
    ], resource=HEAVY_BUILD_RESOURCE)
    return ctx.warnings_gate([receipt_dir / "archive.log", receipt_dir / "export.log"], "apple")


def phase_mac_install(ctx: Context) -> str:
    if ((getattr(ctx, "state", {}) or {}).get("versions", {}).get("mac") or {}).get("to") == "1.2.0":
        _reject_ideas_artifacts(ctx.workspace / "public-tree", "Mac export")
    ctx.workflow("mac.install", ctx.apple, ["python3", "scripts/publish-mac-release.py", "--install-local",
                                            str(ctx.workspace / "mac")], resource="corral-mac-acceptance")
    version, build = ctx.version("mac"), str(ctx.state["versions"]["mac"]["build"])
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        result = subprocess.run([sys.executable, str(APPLE / "scripts/client_diag.py"), "--json", "status", "--active"],
                                capture_output=True, text=True)
        with contextlib.suppress(ValueError, AttributeError):
            for client in json.loads(result.stdout)["data"]["clients"]:
                if (client.get("platform"), client.get("version"), client.get("build")) == ("macOS", version, build) \
                        and (client.get("state") or {}).get("connection") == "ready":
                    return f"installed {version} ({build}); connected to the host"
        time.sleep(5)
    note(ctx.workspace, "mac_connection", "not confirmed within 90 s")
    return f"installed {version} ({build}); host connection not confirmed"


def wait_for_cli_verify(ctx: Context, *, poll_interval: float = 5.0, timeout: float = 7200.0) -> None:
    """Ensure CLI publication is verified on GitHub & Homebrew before Mac publishes."""
    cli_verify = read_state(ctx.workspace)["phases"].get("cli.verify")
    if not cli_verify or cli_verify["status"] == "skipped":
        return
    deadline = time.monotonic() + timeout
    while True:
        state = read_state(ctx.workspace)
        verify_status = (state["phases"].get("cli.verify") or {}).get("status")
        if verify_status == "succeeded":
            update_phase(ctx.workspace, "mac.publish", note=None)
            return
        cli_failed = [
            name for name, phase in state["phases"].items()
            if phase.get("lane") == "cli" and phase.get("status") == "failed"
        ]
        if cli_failed or not lane_alive(state, "cli"):
            raise Failure(
                f"CLI lane stopped before cli.verify completed ({', '.join(cli_failed) or verify_status})",
                hint="fix CLI lane, then resume",
            )
        if time.monotonic() >= deadline:
            raise Failure("timed out waiting for cli.verify", hint="check CLI lane and resume")
        update_phase(ctx.workspace, "mac.publish", note="waiting for cli.verify")
        if poll_interval > 0:
            time.sleep(poll_interval)


def phase_mac_notarize(ctx: Context) -> str:
    """Notarize, staple and build DMG/appcast immediately after mac.install without waiting for cli.verify."""
    receipt_dir = ctx.workspace / "mac"
    ctx.workflow("mac.notarize", ctx.apple, ["python3", "scripts/publish-mac-release.py", "--notarize-prepared",
                                             str(receipt_dir)], resource="corral-mac-notarization", timeout=7200)
    return "app and dmg notarized and stapled"


def phase_mac_publish(ctx: Context) -> str:
    wait_for_cli_verify(ctx)
    receipt_dir = ctx.workspace / "mac"
    ctx.workflow("mac.publish", ctx.apple, ["python3", "scripts/publish-mac-release.py", "--publish-prepared",
                                            str(receipt_dir)], resource="corral-mac-publication", timeout=7200)
    receipt = json.loads((receipt_dir / "receipt.json").read_text())
    note(ctx.workspace, "mac", {"release": receipt.get("releaseURL"), "cask": receipt.get("homebrewCask")})
    return receipt.get("releaseURL") or "published"


class Skip(Exception):
    pass


PHASES = {name: globals()["phase_" + name.replace(".", "_")] for names in LANES.values() for name in names}


def run_lane(ctx: Context, lane: str) -> None:
    for name in LANES[lane]:
        phase = read_state(ctx.workspace)["phases"].get(name)
        if not phase or phase["status"] in {"succeeded", "skipped"}:
            continue
        update_phase(ctx.workspace, name, status="running", started=time.time(), finished=None, error=None)
        try:
            summary = PHASES[name](ctx)
        except Skip as skipped:
            update_phase(ctx.workspace, name, status="skipped", finished=time.time(), summary=str(skipped))
            continue
        except Failure as failure:
            update_phase(ctx.workspace, name, status="failed", finished=time.time(), error={
                "reason": str(failure), "log": str(failure.log) if failure.log else None,
                "excerpt": failure.excerpt, "hint": failure.hint})
            return
        except Exception as error:  # Unexpected tool errors are failures too; keep their type for diagnosis.
            update_phase(ctx.workspace, name, status="failed", finished=time.time(),
                         error={"reason": f"{type(error).__name__}: {error}"[:500]})
            return
        update_phase(ctx.workspace, name, status="succeeded", finished=time.time(), summary=summary)


def drive(workspace: Path, lane: str) -> None:
    with (workspace / f"driver-{lane}.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run_lane(Context(workspace), lane)
    finish_if_done(workspace, lane)


def finish_if_done(workspace: Path, finished_lane: str) -> None:
    with locked(workspace):
        state = read_state(workspace)
        if any(lane_alive(state, lane) for lane in lanes_of(state) if lane != finished_lane):
            return
        open_phases = [n for n, p in state["phases"].items() if p["status"] not in {"succeeded", "skipped"}]
        state.update(status="failed" if open_phases else "succeeded", finished=time.time())
        write_state(workspace, state)


def refresh(workspace: Path, repo_name: str) -> None:
    """Take committed fixes into a pinned clone before anything from its lanes is published."""
    lanes = {"cli": {"cli"}, "apple": {"ios", "mac"}}[repo_name]
    with locked(workspace):
        state = read_state(workspace)
        phases = {n: p for n, p in state["phases"].items() if p["lane"] in lanes}
        if not phases:
            raise Failure(f"this release has no {repo_name} lanes")
        if any(lane_alive(state, lane) for lane in lanes):
            raise Failure(f"{repo_name} lanes are still running", hint="wait")
        if any(n in PUBLISHING and p["status"] == "succeeded" for n, p in phases.items()):
            raise Failure("part of this lane is already published; start a new release instead")
        clone = workspace / repo_name
        source = CLI if repo_name == "cli" else APPLE
        git(clone, "fetch", "-q", str(source), "main")
        if state["mode"] == "rehearsal":
            # The scratch clone carries its own uncommitted-upstream bump; rebuild it on the fix.
            git(clone, "reset", "-q", "--hard", "FETCH_HEAD")
            bump(clone, state["versions"], workspace, rehearse=True)
        else:
            git(clone, "merge", "-q", "--ff-only", "FETCH_HEAD")
        state["commits"][repo_name] = git(clone, "rev-parse", "HEAD")
        for phase in phases.values():
            if phase["status"] != "skipped":
                phase.update(status="pending", error=None, summary=None, started=None, finished=None)
        write_state(workspace, state)


# ---------- views ----------

def duration(seconds: float) -> str:
    seconds = int(seconds)
    return f"{seconds // 60}m{seconds % 60:02d}s" if seconds >= 60 else f"{seconds}s"


def status_view(state: dict) -> dict:
    now = time.time()
    phases, failed = {}, []
    for name, phase in state["phases"].items():
        label = phase["status"]
        if phase.get("started") is not None:
            label += " " + duration((phase.get("finished") or now) - phase["started"])
        if phase.get("note") and phase["status"] == "running":
            label += f" ({phase['note']})"
        phases[name] = label
        if phase["status"] == "failed":
            failed.append({"phase": name, **{k: v for k, v in (phase.get("error") or {}).items() if v}})
    status = state["status"]
    if status == "running" and not driver_alive(state):
        status = "interrupted"
    view = {"release": state["id"], "mode": state["mode"], "status": status,
            "versions": {c: v["to"] for c, v in state["versions"].items()},
            "elapsed": duration((state.get("finished") or now) - state["created"]), "phases": phases}
    if failed:
        view["failed"] = failed
    view["next"] = {"running": "wait", "interrupted": "resume", "failed": "fix the cause, then resume",
                    "succeeded": "summary"}[status]
    return view


def wait(state: dict, timeout: float) -> dict:
    workspace = Path(state["workspace"])
    failed_before = {n for n, p in state["phases"].items() if p["status"] == "failed"}
    deadline = time.monotonic() + timeout
    while True:
        state = read_state(workspace)
        failed = {n for n, p in state["phases"].items() if p["status"] == "failed"}
        if state["status"] != "running" or not driver_alive(state) or failed - failed_before \
                or time.monotonic() >= deadline:
            return status_view(state)
        time.sleep(5)


def summary(state: dict) -> dict:
    results = state.get("results", {})
    phases = state["phases"]
    out = {"release": state["id"], "status": state["status"], "elapsed": status_view(state)["elapsed"]}
    versions = {c: v["to"] for c, v in state["versions"].items()}
    links = {}
    if "cli" in versions:
        links["cli"] = phases.get("cli.publish", {}).get("summary")
    if "mac" in versions:
        links["mac"] = (results.get("mac") or {}).get("release")
    if "ios" in versions:
        links["ios"] = (results.get("ios") or {}).get("page_url")
    out["versions"], out["links"] = versions, {k: v for k, v in links.items() if v}
    out["installed"] = {n: phases[n].get("summary") for n in ("cli.install", "mac.install", "ios.deliver")
                        if phases.get(n, {}).get("status") == "succeeded"}
    limits = [f"{n} skipped: {p.get('summary', 'rehearsal')}" for n, p in phases.items() if p["status"] == "skipped"]
    limits += [f"{n} {p['status']}" for n, p in phases.items() if p["status"] not in {"succeeded", "skipped"}]
    if results.get("linux_known_failures"):
        limits.append(f"Linux known failures matched: {len(results['linux_known_failures'])}")
    ios_install = (results.get("ios") or {}).get("install", "")
    if ios_install.startswith(("not installed", "installed on enrolled devices via MDM",
                               "target device installation unverified")):
        limits.append("iPhone target installation unverified: check the device directly or open the AppShelf link "
                      "in Safari to install")
    if results.get("mac_connection"):
        limits.append("Mac host connection " + results["mac_connection"])
    if "cli" in versions and state["mode"] == "release":
        runs = subprocess.run(["gh", "run", "list", "--repo", CLI_REPO, "--branch", "v" + versions["cli"],
                               "--json", "name,status,conclusion", "--limit", "5"], capture_output=True, text=True)
        with contextlib.suppress(ValueError):
            pending = [f"{r['name']}: {r['conclusion'] or r['status']}" for r in json.loads(runs.stdout)
                       if r.get("conclusion") != "success"]
            if pending:
                limits.append("GitHub Actions " + "; ".join(pending))
    out["limits"] = limits
    return out



SHIP_TIMEOUT_SECONDS = 1800.0


def ship(args: argparse.Namespace) -> dict:
    """Atomic single-command release: optional sync-deps -> start -> wait -> summary."""
    sync_result = None
    if getattr(args, "sync_deps", False):
        sync_result = sync_deps(
            commit=not args.rehearse,
            use_tag=getattr(args, "tag", False),
            no_fetch=getattr(args, "no_fetch", False),
            dry_run=args.rehearse,
        )
    started = start(args, rehearse=args.rehearse)
    release_id = started["release"]
    deadline = time.monotonic() + float(args.timeout)
    view = started
    state = latest_state(release_id)
    while state and view.get("status") == "running":
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        view = wait(state, remaining)
        state = latest_state(release_id)
    if state and view.get("status") == "succeeded":
        out = {**summary(state), "phases": view.get("phases", {})}
    else:
        out = dict(view)
    if sync_result is not None:
        out["sync_deps"] = sync_result
    return out

# ---------- entry ----------

def parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="command", required=True)
    sub.add_parser("plan")
    sync = sub.add_parser("sync-deps")
    sync.add_argument("--commit", action="store_true", help="Commit updated Cargo.toml and Cargo.lock")
    sync.add_argument("--tag", action="store_true", help="Pin to latest v* tag instead of main HEAD")
    sync.add_argument("--no-fetch", action="store_true", help="Read local sibling SeshKit/SeshCtl repos offline")
    sync.add_argument("--dry-run", action="store_true", help="Report available upstream rev updates without modifying files")
    for name in ("start", "rehearse"):
        s = sub.add_parser(name)
        s.add_argument("--components", help="Comma-separated subset of cli,mac,ios (default: plan recommendation)")
        s.add_argument("--bump", choices=["patch", "minor", "major"])
        if name == "start":
            s.add_argument("--ios-upload-only", action="store_true",
                           help="Use AppShelf without directly installing and launching on the iPhone")
            s.add_argument("--reissue-from", metavar="RELEASE_ID",
                           help="Fresh-start the same unpublished target from a terminal failed release")
    for name in ("wait", "status", "resume", "summary"):
        s = sub.add_parser(name)
        s.add_argument("--release", help="Release id (default: latest)")
        if name == "wait":
            s.add_argument("--timeout", type=float, default=WAIT_SECONDS)
        if name == "resume":
            s.add_argument("--refresh", choices=["cli", "apple"],
                           help="Fast-forward that pinned clone to its main checkout and rerun its lanes")
    ship_p = sub.add_parser("ship", help="Atomic single-command release: optional sync-deps, start, wait, and summary")
    ship_p.add_argument("--components", help="Comma-separated subset of cli,mac,ios (default: plan recommendation)")
    ship_p.add_argument("--bump", choices=["patch", "minor", "major"])
    ship_p.add_argument("--ios-upload-only", action="store_true",
                        help="Use AppShelf without directly installing and launching on the iPhone")
    ship_p.add_argument("--rehearse", action="store_true",
                        help="Run non-publishing rehearsal atomically end-to-end")
    ship_p.add_argument("--sync-deps", action="store_true",
                        help="Sync seshkit-core / seshctl-core git revs before starting")
    ship_p.add_argument("--tag", action="store_true", help="With --sync-deps, pin to latest v* tag instead of main HEAD")
    ship_p.add_argument("--no-fetch", action="store_true", help="With --sync-deps, read local sibling repos offline")
    ship_p.add_argument("--timeout", type=float, default=SHIP_TIMEOUT_SECONDS,
                        help="Maximum total seconds to wait for all lanes (default: 1800)")
    drive_parser = sub.add_parser("_drive")
    drive_parser.add_argument("workspace", type=Path)
    drive_parser.add_argument("lane", choices=sorted(LANES))
    return p


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    if args.command == "_drive":
        drive(args.workspace, args.lane)
        return 0
    try:
        if args.command == "plan":
            data = plan()
        elif args.command == "sync-deps":
            data = sync_deps(commit=args.commit, use_tag=args.tag, no_fetch=args.no_fetch, dry_run=args.dry_run)
        elif args.command in ("start", "rehearse"):
            data = start(args, rehearse=args.command == "rehearse")
        elif args.command == "ship":
            data = ship(args)
        else:
            state = latest_state(args.release)
            if not state:
                raise Failure("no release found", hint="run plan, then start")
            if args.command == "status":
                data = status_view(state)
            elif args.command == "wait":
                data = wait(state, args.timeout)
            elif args.command == "summary":
                data = summary(state)
            else:
                workspace = Path(state["workspace"])
                if args.refresh:
                    refresh(workspace, args.refresh)
                with locked(workspace):
                    state = read_state(workspace)
                    stopped = [lane for lane in lanes_of(state) if not lane_alive(state, lane)
                               and any(p["lane"] == lane and p["status"] in {"failed", "running", "pending"}
                                       for p in state["phases"].values())]
                    for phase in state["phases"].values():
                        if phase["lane"] in stopped and phase["status"] in {"failed", "running"}:
                            phase.update(status="pending", error=None)
                    write_state(workspace, state)
                if not stopped:
                    raise Failure("nothing to resume: every unfinished lane is still running", hint="wait")
                spawn_drivers(workspace, stopped)
                data = status_view(read_state(workspace))
    except Failure as failure:
        emit(error={"message": str(failure), **({"hint": failure.hint} if failure.hint else {}),
                    **({"log": str(failure.log)} if failure.log else {})})
        return 1
    emit(data)
    if args.command == "ship":
        return 0 if data.get("status") == "succeeded" else 1
    return 0 if data.get("status") not in {"failed", "interrupted"} else 1


if __name__ == "__main__":
    sys.exit(main())
