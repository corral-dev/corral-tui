# Custom Runtimes Design

> Status: Active · Effective date: 2026-12-24 · Scope: `corral-core`, `corral-cli`, `corral-remote`, `corral-tui`, Apple (`Shared`, `CorralMac`, `Corral` iOS).

## 1. Purpose

Users can define short-named **custom runtimes** that bind one of Corral's 6 active built-in runtimes (`claude`, `codex`, `opencode`, `cursor`, `pi`, `antigravity`) to a specific `model`, optional `effort`, and optional `extra_args`. Custom runtimes are launch presets exposed across direct CLI launch (`corral <short-name>`), delegation (`corral run create --runtime <short-name>`), handoff (`corral handoff --to <short-name>` / `session.handoff`), remote creation (`session.new`), TUI new-session/handoff/split pickers, and Mac/iPhone UI.

## 2. Canonical-Runtime Identity Invariant

Custom runtimes expand to `(base_runtime, model, effort, extra_args)` **only at launch, create, and handoff time**. Once spawned:
- The hosted tmux session name uses `corral-<base_runtime>-<ident>`.
- `CORRAL_RUNTIME` and identity bindings use `<base_runtime>`.
- History scanning, SeshKit parsing, `session_ref` (`<base_runtime>:<id>`), attention state, and sidebar runtime filters continue to use the canonical `<base_runtime>`.
- Dormant runtimes (`kimi`) and unknown runtimes are never allowed as `base_runtime`.

## 3. Configuration File & Ownership

- Path: `$XDG_CONFIG_HOME/corral/custom-runtimes.json` (fallback: `~/.config/corral/custom-runtimes.json`).
- Atomic writes via sibling `.json.tmp`, mode `0o600` on Unix, then `fs::rename`.
- Single authoritative module: `corral-core::custom_runtimes`.
- Missing or empty file is treated as an empty list.

```json
{
  "schema_version": 1,
  "runtimes": [
    {
      "id": "ds",
      "name": "DeepSeek Flash",
      "base_runtime": "pi",
      "model": "subswap-opencode-go/deepseek-v4.1-flash",
      "effort": "max",
      "extra_args": [],
      "enabled": true
    }
  ]
}
```

### Validation & Reserved Names
- `id`: trimmed lowercase ASCII matching `^[a-z0-9][a-z0-9_-]{0,31}$`.
- Reject collisions with:
  - Built-in runtimes & aliases: `claude`, `codex`, `opencode`, `cursor`, `cursor-agent`, `agent`, `pi`, `agy`, `antigravity`, `kimi`, `shell`, `coco`.
  - Built-in CLI top-level subcommands (`version`, `doctor`, `scan`, `peers`, `list`, `recall`, `search`, `show`, `share`, `export`, `context`, `describe`, `diagnose`, `run`, `runs`, `send`, `a2a`, `plugin`, `memory`, `coco`, `flex`, `internal`, `control`, `daemon`, `gateway`, `worker`, `reclaim`, `remote`, `plan`, `cache`, `shim`, `skills`, `remote-status`, `remote-pair`, `serve`, `tui`, `login`, `logout`, `whoami`, `handoff`, `update`, `models`, `runtime`, `runtimes`, `help`).
  - Installed external plugin command names (checked on upsert when using the default config).
- `base_runtime`: normalized via `canonical_direct_runtime` (`agy` -> `antigravity`, `cursor-agent` -> `cursor`); must be one of the 6 active runtimes.
- `model`: required, non-empty, no control characters/newlines, must not start with `-`.
- `effort`: optional; when present, non-empty, no whitespace/control characters, must not start with `-`.
- `extra_args`: no empty strings and no NUL bytes.

## 4. Launch Resolution & Precedence

`plan_runtime_create(config_path, target, cwd, override_model, override_effort, extra_args)`:
1. Resolve `target`: built-in alias first, then custom runtime by `id` (error if disabled or unknown).
2. Build base argv via `corral_core::control::build_create_argv(&base_runtime, cwd)`.
3. Effective model = `override_model` else `custom.model` (suppressed if caller `extra_args` already passes `--model`, `-m`, or `--model=`).
4. Effective effort = `override_effort` else `custom.effort` (suppressed if caller `extra_args` already passes `--effort`, `--thinking`, `--effort=`, or `--thinking=`).
5. Apply model/effort flags via `model_switch::build_resume_extra_argv` + `apply_switch_argv_to_plan` (including `opencode --model <model>`).
6. Append `custom.extra_args`, then caller `extra_args`.

In remote `session.new`: only fall back to `load_runtime_default(&base_runtime)` when **both** effective model and effective effort are `None`.

## 5. CLI Contract

- `corral runtime list [--all] [--format json|tsv|text] [--json] [--compact]` (`runtimes` and `ls` aliases)
- `corral runtime add <id> --base <runtime> --model <model> [--name <label>] [--effort <level>] [--arg <arg>...] [--disabled] [--force] [--dry-run] [--json] [--compact] [-- <extra_args...>]`
- `corral runtime set <id> ...` (same flags, always upserts)
- `corral runtime show <id> [--cwd <dir>] [--json] [--compact]`
- `corral runtime remove <id> [--json] [--compact]` (`rm` alias)
- Direct launch: `corral <short-name> [OPTIONS] [--] [ARGS...]` (reuses keepalive, `--cwd`, `--project`, `--dry-run`, `--no-keepalive`, identity bindings).

## 6. Remote RPC Contract

- `hello.features` includes `"custom_runtimes"`; `hello.capabilities.custom_runtimes = true`.
- `runtimes.list` (readonly): returns `runtimes` (installed built-ins followed by enabled custom runtimes whose `base_runtime` is installed, with `custom`, `base_runtime`, `model`, `effort`, `extra_args`) and `custom_runtimes` (effective list).
- `custom_runtimes.list` (readonly): returns `{ custom_runtimes, base_runtimes }`.
- `custom_runtimes.set` (write): upserts a custom runtime and returns `{ custom_runtime, custom_runtimes }`.
- `custom_runtimes.remove` (write): removes by `id` and returns `{ id, removed, custom_runtimes }`.
- `runtime.models` (readonly): returns cached/discovered models for a built-in active runtime via `model_switch::discover_runtime_models`.
- `session.new` / `session.handoff`: accept built-in or custom runtime IDs (plus optional `effort` on `session.new`); return canonical `session.runtime = base_runtime`.

## 7. Multi-Platform UI Parity

- **TUI**: `NewSessionModalState`, handoff `AgentPicker`, and `NewPaneMenu` list enabled custom runtimes whose `base_runtime` is installed, showing the base runtime color dot, label, and truncated `model`/`effort` suffix. Creating/editing uses a 3-step picker wizard (`66cc4d1e`) with auto-prefilled short-name suggestions (`6407bbc1`), an in-place `+ Custom` creation entry inside `New Session` (`0a4bc733`), and right-aligned clickable Edit/Delete actions (`0b96e914`).
- **Mac (`CorralMac`) & iPhone (`Corral` iOS)**: `Settings -> Runtimes` (`Mac`) and `HostSettingsView -> Runtimes` (`iOS`) manage custom runtimes via `CustomRuntimeEditorSheet` with auto-prefilled short-name suggestions (`3fdd64fa`); `NewSessionSheet` exposes an in-place `+ Custom` creation entry (`81d4990f`) alongside `SessionActionsMenu` Handoff. Keep `Shared/Core` strictly free of UI type references so SwiftPM builds remain clean (`fa1716af`).
- Sidebar runtime filter chips and session ownership stay strictly on canonical built-in runtimes.
