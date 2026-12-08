**Languages:** English | [简体中文](README.zh-CN.md)

<p align="center">
  <img src="docs/screenshots/corral-icon.png" alt="Corral" width="112" height="112">
</p>
<h1 align="center">Corral</h1>
<p align="center"><strong>Run all your coding agents from one terminal — built in pure Rust, and pick them up anywhere.</strong></p>
<p align="center">
  Launch and supervise real <strong>Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity</strong> TUIs right inside your terminal.<br>
  No Electron, no browser, no Python runtime — ~9 ms cold start across 1,000+ sessions, sub-millisecond frame rendering, and native Mac &amp; iPhone companions.
</p>

<p align="center">
  <a href="https://github.com/corral-dev/corral-tui/releases/latest"><img src="https://img.shields.io/github/v/release/corral-dev/corral-tui?color=256B4C&label=release" alt="Latest release"></a>
  <a href="https://github.com/corral-dev/corral-tui/actions/workflows/test.yml"><img src="https://img.shields.io/github/actions/workflow/status/corral-dev/corral-tui/test.yml?label=tests" alt="Tests"></a>
  <img src="https://img.shields.io/badge/built%20with-Rust-CE422B" alt="Built with Rust">
  <a href="https://github.com/x0c/homebrew-tap"><img src="https://img.shields.io/badge/homebrew-x0c%2Ftap%2Fcorral-256B4C" alt="Homebrew"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-256B4C" alt="Platforms: macOS, Linux, and Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<h4 align="center"><a href="#install">Install CLI</a> &nbsp;·&nbsp; <a href="#pure-rust-performance">Performance</a> &nbsp;·&nbsp; <a href="https://github.com/corral-dev/corral-apple/releases/latest">Download Mac App</a> &nbsp;·&nbsp; <a href="https://github.com/corral-dev/corral-apple#iphone">iPhone Source Guide</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="Corral full terminal workflow: Ctrl+N new session, live embedded agent TUI, / sidebar quick filter, Ctrl+G Your prompts outline, side-by-side live split panes, Ctrl+T session actions & cross-agent handoff, and Ctrl+F full-text search" width="100%">
  </picture>
</p>
<p align="center">
  <sub>Full terminal workflow: <code>Ctrl+N</code> new session → live agent TUI → <code>/</code> quick filter → <code>Ctrl+G</code> prompt outline → live split view → <code>Ctrl+T</code> actions &amp; handoff → <code>Ctrl+F</code> full-text search.</sub>
</p>

## Why Terminal-First & Pure Rust

Open any terminal, type `corral` (or `corral claude`, `corral codex`, `corral pi`), and start working immediately. Every session runs as a real interactive agent TUI inside isolated `tmux` (macOS/Linux) or `psmux` (native Windows) keepalive panes—closing your terminal or dropping SSH never interrupts running agents.

### Pure Rust Performance

| Metric | Measured (`corral-tui-rs --bench`) |
| --- | --- |
| **Cold startup (1,009 sessions)** | **8.9 ms** (~3.2 ms on small workspaces) |
| **Frame render (200 frames)** | **0.09 ms** median · 0.10 ms p95 |
| **Idle CPU & flicker** | **0% idle CPU** · dirty-flag rendering + DEC 2026 synchronized output |
| **Runtime footprint** | Single native Rust binary · zero Python/Node/Electron runtime required |

---

## Features

<table>
<tr>
<td width="46%" valign="middle">

### Launch & Run Live Agent TUIs Directly

Run real **Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity** interactive terminals right inside Corral—no wrapper chat box, no static preview fallback. Sessions stay hosted in isolated `tmux` / `psmux` panes so you can close the window, reconnect over SSH, and press `Enter` to reattach anytime.

[Terminal guide →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/live-tui-dark.png">
    <img src="docs/screenshots/live-tui-light.png" alt="Corral running a live coding-agent TUI directly inside the terminal beside a 1,009-session six-assistant sidebar" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Side-by-Side Live Multi-Agent Splits

Select 2–4 sessions in the same repository (`Space`, then `Enter`) to supervise multiple live agent TUIs side by side in one terminal—run tests in one pane while auditing concurrency in the next, with `Ctrl+\` returning focus to the sidebar anytime.

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-panes-dark.png">
    <img src="docs/screenshots/split-panes-light.png" alt="Corral running two live coding-agent TUIs side by side inside split panes with the unified project sidebar" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Sidebar Quick Filter & Floating "Your Prompts" Outline

Tame 1,000+ sessions without leaving the keyboard: press `/` to filter projects and titles as you type, toggle **Focus / Active / All** or filter by assistant, and press `Ctrl+G` to expand the floating **Your prompts** card directly over a live agent TUI (`Back to latest` snaps back to live output).

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/filter-dark.gif">
    <img src="docs/screenshots/filter-light.gif" alt="Animated demo of Corral sidebar quick filter typing nexus and expanding the floating Your prompts (4) jump outline over a live coding-agent TUI" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Session Actions & Cross-Agent Context Handoff

Want Codex to review what Pi or Claude built, or hit a rate limit mid-task? Press `Ctrl+T` to open **Session actions**—export transcripts, fork with the same assistant, restart in place, copy canonical IDs, or pick **New session from this history** to transfer context and working directory cleanly across all six assistants.

[CLI & handoff guide →](docs/SKILL.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/actions-dark.gif">
    <img src="docs/screenshots/actions-light.gif" alt="Animated demo of Corral Ctrl+T Session actions stepping through Export, Copy, Restart, and Cross-Agent Handoff across all six coding assistants" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Instant Full-Text Search Across 1,000+ Sessions

Press `Ctrl+F` to search across user prompts and assistant replies from every coding CLI and repository in milliseconds—powered by an in-process Rust index with highlighted excerpts and direct jump without disturbing running panes.

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/search-dark.png">
    <img src="docs/screenshots/search-light.png" alt="Corral Ctrl+F full-text search modal showing highlighted matches across Pi, Codex, OpenCode, Cursor, and Antigravity" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Quick Start, Direct CLI & Shell Shims

Press `Ctrl+N` to launch from your recent **Assistant × Project** combos or pick any folder (`Ctrl+O`). Prefer the shell? Run `corral claude`, `corral codex`, `corral pi`, or `corral antigravity` directly—or enable shell shims so standalone runs stay tracked automatically.

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/new-session-dark.png">
    <img src="docs/screenshots/new-session-light.png" alt="Corral Ctrl+N New session modal with Quick Start presets, repository filter, and all six coding assistants" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Agent-to-Agent (A2A) Peer Coordination

Coordinate parallel agents safely from one workspace: discover sibling sessions (`corral peers`), send non-polling questions (`corral send <id> "..." --ask`, auto-tagged `[from <agent> · peer, not user]`), enforce 4-hop chain & concurrency limits, freeze peer sends anytime (`corral a2a pause`), and audit pair telemetry (`corral a2a ledger`).

</td>
<td width="54%">
  <img src="docs/screenshots/a2a.png" alt="Corral A2A peer coordination running corral peers, corral send --ask, corral a2a status, and corral a2a ledger" width="100%">
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Background Workflows & Quota Fallback

Orchestrate multi-stage Python playbooks (`corral workflow`) with capability routing, automatic rate-limit fallback (`claude` → `codex`), and resumable checkpoints in the background—without cluttering your interactive session list—and inspect live task DAGs on macOS.

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-workflows-dark.png">
    <img src="docs/screenshots/mac-workflows-light.png" alt="Live 24-module workflow DAG graph showing capability routing, automatic fallback routing from quota limits, step JSON details, and resume button" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Real-Time Multi-Assistant Quotas

Inspect read-only 5-hour and 7-day remaining quotas and countdowns across Claude Code, Codex, Antigravity, OpenCode, and Pi via `corral quotas` and the official [subswap](https://github.com/x0c/subswap) plugin—in the CLI as well as Mac and iPhone dashboards.

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-quotas-dark.png">
    <img src="docs/screenshots/mac-quotas-light.png" alt="Real-time account quota dashboard showing 5-hour and 7-day ring gauges across Claude, Codex, and Antigravity accounts" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Chat UI <-> Metal Terminal on Mac

Pair with `corral remote pair` and open the native Mac companion (`corral-apple`) to toggle any pane cleanly between rendered Markdown code cards (with drag-selection, Copy, and `:line` Finder links) and a Metal-backed live agent terminal.

[corral-apple →](https://github.com/corral-dev/corral-apple) · [Remote guide →](docs/REMOTE_KNOWLEDGE_BASE.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-terminal-dark.png">
    <img src="docs/screenshots/mac-terminal-light.png" alt="Corral for Mac displaying rendered Markdown chat on the left beside a live Metal-rendered Codex agent terminal on the right" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Pick Up from Your iPhone

Leave your desk without stopping your agents. Connect over local Wi-Fi or your self-hosted E2EE [corral-relay](https://github.com/corral-dev/corral-relay) to triage waiting (`?`) and unread (`●`) sessions, read syntax-highlighted code cards, queue follow-ups, answer questions, and get APNs alerts. (iPhone currently requires building from source with Xcode; no public App Store or TestFlight download yet.)

</td>
<td width="54%" align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/iphone-sessions-dark.png">
    <img src="docs/screenshots/iphone-sessions-light.png" alt="Corral for iPhone session list with unread and waiting status indicators across assistants" width="48%">
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/iphone-chat-dark.png">
    <img src="docs/screenshots/iphone-chat-light.png" alt="Corral for iPhone conversation view with code cards and tool activity" width="48%">
  </picture>
</td>
</tr>
</table>

**Also in the box:**

- **Weekly activity card (`corral flex`):** Generate an animated local summary or 1200×630 PNG across all six assistants—powered by [agentflex](https://github.com/corral-dev/agentflex).
- **Scriptable automation contract:** `corral list --compact`, `corral search "term" --deep`, and `corral show <id>` emit clean JSON/TSV/JSONL for scripts and coding agents.
- **Official plugin runtime (`corral plugin`):** Bundles `workflow`, `a2a`, and `subswap` cleanly with zero lock-in and automatic dependency checks.
- **Concise generated titles:** Optional local-gateway or installed-CLI title summaries keep long histories recognizable at a glance.

---

## Supported Coding Agents

Bring your own local CLI installations and subscriptions—no proxy billing, no cloud sandbox lock-in:

<p align="center">
  <kbd>Claude Code</kbd> &nbsp;
  <kbd>Codex</kbd> &nbsp;
  <kbd>OpenCode</kbd> &nbsp;
  <kbd>Cursor</kbd> &nbsp;
  <kbd>Pi</kbd> &nbsp;
  <kbd>Antigravity</kbd>
</p>

---

## Corral Suite

| Component | Role | Platform & Availability |
| --- | --- | --- |
| **[corral-tui](https://github.com/corral-dev/corral-tui)** | Pure-Rust terminal workspace, live TUI host, A2A, workflows & CLI | macOS / Linux / Windows · MIT |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | Native Mac (`macOS 26 (Tahoe)+`) & iPhone (`iOS 17+`) companions | Mac: [signed DMG](https://github.com/corral-dev/corral-apple/releases/latest) / Homebrew Cask · iPhone: Xcode source build · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | Self-hosted, E2EE WebSocket relay + optional APNs bridge | macOS / Linux / Windows · AGPL-3.0-only |

---

## Install

On **macOS or Linux with Homebrew**:

```bash
brew install x0c/tap/corral
corral
```

Use the full tap name: bare `brew install corral` installs an unrelated tool. Homebrew installs `tmux` automatically.

On **Windows (native ConPTY, no WSL required)** in PowerShell:

```powershell
irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex
corral
```

Installs native `corral-tui-rs.exe` and `psmux.exe` into `%LOCALAPPDATA%\Corral\bin` and adds it to your user `PATH`.

Upgrade with `brew update && brew upgrade x0c/tap/corral`, or run `corral update` for interactive self-updates (keeps `/Applications/Corral.app` aligned unless `--no-mac` is passed).

<details>
<summary>Without Homebrew (macOS / Linux direct installer)</summary>

Ships as native **Rust** binaries (`corral`, `corral-tui-rs`) and requires **tmux 3.2+** (installed automatically via Homebrew on macOS if missing):

```bash
curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash
corral
```

Follow the printed `PATH` guidance if needed. Building from source requires Rust (`cargo`).

</details>

Install and sign in to at least one supported coding assistant separately. Corral launches CLIs with automatic-approval flags where available so background tasks run without blocking.

### Pair Mac & iPhone

```bash
brew install --cask x0c/tap/corral-mac   # installs signed & notarized Mac app + synced corral CLI
corral remote pair                        # run on your agent host machine
```

Scan or paste the pairing code over your LAN (`--readonly` for view-only access). Outside LAN, deploy your own [corral-relay](https://github.com/corral-dev/corral-relay#quick-start); Corral bundles no shared hosted relay.

---

## Shortcuts & CLI Reference

| Key | Action |
| --- | --- |
| `/` | Filter project names and session titles |
| `Ctrl+F` | Full-text search across conversation history |
| `Enter` | Attach to live Agent TUI or resume ended session |
| `Ctrl+G` | Expand / collapse floating **Your prompts** outline |
| `Ctrl+N` | Start new session (`Quick Start` combos & directory picker) |
| `Ctrl+P` | Pin or unpin session |
| `Space`, then `Enter` | Open 2–4 same-project sessions in split view |
| `Ctrl+T` | Session actions: export, fork, restart, or cross-agent handoff |
| `Ctrl+\` | Return focus to the sidebar |
| `F2` | Toggle Light / Dark theme live (auto-detected via OSC 11) |
| `Esc` | Dismiss modal or quit (hosted `tmux` / `psmux` agents keep running) |

```bash
corral claude                      # direct launch (codex / opencode / cursor / pi / antigravity)
corral peers --project . --active  # list active sibling sessions on the same repo
corral send <id> "question" --ask  # A2A message with auto report-back
corral a2a status && corral a2a ledger --hours 24
corral quotas                      # read-only Subswap quota check
corral flex                        # animated 7-day activity card (`s` saves PNG)
```

See [docs/SKILL.md](docs/SKILL.md) for JSON/TSV/JSONL schemas and workflow/A2A contracts.

---

## Privacy & Help

- Session browsing, full-text search, and `corral flex` read local history strictly on-device.
- Optional title generation calls your configured gateway or installed assistant login; update checks query GitHub.
- Paired Apple devices use end-to-end encryption. See [PRIVACY.md](PRIVACY.md).
- **Links:** [Command reference](docs/SKILL.md) · [Terminal guide](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [Remote guide](docs/REMOTE_KNOWLEDGE_BASE.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/corral-dev/corral-tui/issues/new/choose)

## Related Tools

| Repository | Description |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | Native Mac (`macOS 26 (Tahoe)+`) and iPhone (`iOS 17+`) clients for live terminal/chat splits, workflow DAGs, quotas, and remote triage. |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | Self-hosted, end-to-end encrypted WebSocket relay and optional APNs bridge for Corral. |
| **[subswap](https://github.com/x0c/subswap)** | Check remaining quota and switch Claude Code, Codex, Cursor, Kimi Code, OpenCode, Command Code, and Antigravity accounts without logging out. |
| **[agentsync](https://github.com/x0c/agentsync)** | Sync `AGENTS.md`, `CLAUDE.md`, skills, and MCP configs across coding agents from one local source of truth. |
| **[agent-doc-skills](https://github.com/x0c/agent-doc-skills)** | Navigable project knowledge base skills (`doc-init`, `doc-update`, `doc-compact`) so coding agents do not rediscover your repo every session. |
| **[seshkit](https://github.com/x0c/seshkit)** | Parse and export local session transcripts from Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity. |

[MIT License](LICENSE)
