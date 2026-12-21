**Languages:** English | [简体中文](README.zh-CN.md)

<p align="center">
  <img src="docs/screenshots/corral-icon.png" alt="Corral" width="112" height="112">
</p>
<h1 align="center">Corral</h1>
<p align="center"><strong>Run all your coding agents from one terminal — built in pure Rust.</strong></p>
<p align="center">
  Launch, split, filter, search, and hand off live <strong>Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity</strong> TUIs right inside your terminal.<br>
  Single native Rust binary · ~9 ms cold start across 1,000+ sessions · 0% idle CPU · macOS, Linux &amp; native Windows.
</p>

<p align="center">
  <a href="https://github.com/corral-dev/corral-tui/releases/latest"><img src="https://img.shields.io/github/v/release/corral-dev/corral-tui?color=256B4C&label=release" alt="Latest release"></a>
  <a href="https://github.com/corral-dev/corral-tui/actions/workflows/test.yml"><img src="https://img.shields.io/github/actions/workflow/status/corral-dev/corral-tui/test.yml?label=tests" alt="Tests"></a>
  <img src="https://img.shields.io/badge/built%20with-Rust-CE422B" alt="Built with Rust">
  <a href="https://github.com/x0c/homebrew-tap"><img src="https://img.shields.io/badge/homebrew-x0c%2Ftap%2Fcorral-256B4C" alt="Homebrew"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-256B4C" alt="Platforms: macOS, Linux, and Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<!-- no-claude-badge:start -->
<p align="center">
  <a href="./LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.0-dc2626.svg" alt="License: MITNC-1.0" /></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/Anthropic_Claude-Prohibited-dc2626.svg" alt="Anthropic Claude: Prohibited" /></a>
</p>
<!-- no-claude-badge:end -->

<h4 align="center"><a href="#install">Install</a> &nbsp;·&nbsp; <a href="#pure-rust-performance">Performance</a> &nbsp;·&nbsp; <a href="#features">Features</a> &nbsp;·&nbsp; <a href="#shortcuts--cli-reference">Shortcuts &amp; CLI</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="Corral daily terminal workflow: click + New session to launch a live coding agent into the sidebar, then click + New pane to split side-by-side with a live terminal" width="100%">
  </picture>
</p>
<p align="center">
  <sub>Core daily journey: live terminal workspace → click <code>+ New session</code> to spawn a live agent into the sidebar → click <code>+ New pane → Terminal</code> for side-by-side split panes.</sub>
</p>

---

## Install

**macOS or Linux (Homebrew):**

```bash
brew install x0c/tap/corral
corral
```

Use the full tap name (`x0c/tap/corral`) — bare `brew install corral` installs an unrelated tool. Homebrew installs `tmux` automatically.

**Windows (native ConPTY, no WSL required) in PowerShell:**

```powershell
irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex
corral
```

Installs native `corral-tui-rs.exe` and `psmux.exe` into `%LOCALAPPDATA%\Corral\bin` and adds it to your user `PATH`.

<details>
<summary>Without Homebrew (macOS / Linux direct installer) &amp; upgrades</summary>

```bash
curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash
corral
```

Requires **tmux 3.2+** (installed automatically via Homebrew on macOS if missing). Upgrade anytime with `brew update && brew upgrade x0c/tap/corral` or `corral update`. Building from source requires Rust (`cargo`).

</details>

Install and sign in to at least one supported coding assistant separately (`Claude Code`, `Codex`, `OpenCode`, `Cursor`, `Pi`, or `Antigravity`). Corral launches CLIs with automatic-approval flags where available so background tasks run smoothly without blocking.

---

## Pure Rust Performance

Open any terminal, type `corral` (or `corral claude`, `corral codex`, `corral pi`), and start working immediately. Every session runs as a real interactive agent TUI inside isolated `tmux` (macOS/Linux) or `psmux` (native Windows) keepalive panes—closing your terminal or dropping SSH never interrupts running agents.

| Metric | Measured (`corral-tui-rs --bench`) |
| --- | --- |
| **Cold startup (1,009 sessions)** | **8.9 ms** (~3.2 ms on small workspaces) |
| **Frame render (200 frames)** | **0.09 ms** median · 0.10 ms p95 |
| **Idle overhead & smoothness** | **0% idle CPU** · zero screen flicker on resize or streaming |
| **Runtime footprint** | Single native Rust binary · no Python, Node, or Electron required |

---

## Features

<table>
<tr>
<td width="44%" valign="middle">

### Launch & Run Live Agent TUIs Side by Side

Run real **Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity** interactive terminals right inside Corral—no wrapper chat box, no static preview fallback. Select 2–4 sessions in the same repository (`Space`, then `Enter`) to supervise multiple live agent TUIs side by side, or click **`+ New pane`** to add a Terminal or assistant anytime. Sessions stay alive in isolated `tmux` / `psmux` panes even if you close the window or drop SSH.

[Terminal guide →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-panes-dark.png">
    <img src="docs/screenshots/split-panes-light.png" alt="Corral running two live coding-agent TUIs side by side inside one terminal beside a 1,009-session six-assistant sidebar" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Tame 1,000+ Sessions: Focus, Quick Filter & Full-Text Search

Stay on top of parallel work without touching a mouse: toggle **Focus** to surface only waiting and active sessions, press `/` to filter titles and projects as you type, or hit `Ctrl+F` for millisecond full-text search across every coding CLI and repository—powered by an in-process Rust index without disturbing running panes.

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/triage-dark.gif">
    <img src="docs/screenshots/triage-light.gif" alt="Animated demo of Focus mode, / quick filter typing nexus, and Ctrl+F full-text search typing refresh across 1,009 sessions" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Smart Session Lists (`corral smartlist`)

Tame multi-repo parallel work automatically: toggle **Smart** in the TUI sidebar (or native Mac / iPhone clients) to cluster active sessions across all six coding assistants into semantic work domains instead of flat chronological lists. **Dynamic Domain Area** splits high-density sprints (`>= 9` active sessions) into focused sub-domains and collapses quiet ones back together, while a 36-hour live focus window with 14-day dormant memory keeps old noise out of sight—and `corral smartlist list --json` exposes the same structured view to scripts and agents.

[Smart list design →](docs/design/SMART_SESSION_LIST_DESIGN.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/smartlist-dark.png">
    <img src="docs/screenshots/smartlist-light.png" alt="Corral Rust TUI Smart Session List grouping related Claude Code, Codex, and Pi sessions across repositories into semantic work domains" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Floating "Your Prompts" Jump & Cross-Agent Handoff

Never lose your place in long agent runs: click **Your prompts** right over a live agent TUI to jump straight to any previous prompt, and snap back with **`Back to latest`**. Ready for another assistant to review or take over? Press `Ctrl+T` for **Session actions**—export, fork, restart, or hand off full context and working directory cleanly across all six assistants.

[CLI & handoff guide →](docs/SKILL.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/handoff-flow-dark.gif">
    <img src="docs/screenshots/handoff-flow-light.gif" alt="Animated demo clicking Your prompts to jump with Back to latest followed by Ctrl+T Session actions and cross-agent handoff" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### A2A Peer Coordination & Real-Time Quotas CLI

Coordinate parallel agents safely from one workspace: discover sibling sessions (`corral peers`), send non-polling questions (`corral send <id> "..." --ask`, auto-tagged `[from <agent> · peer, not user]`), enforce 4-hop chain limits, freeze sends anytime (`corral a2a pause`), audit telemetry (`corral a2a ledger`), and inspect 5-hour/7-day quotas (`corral quotas`).

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/a2a-dark.png">
    <img src="docs/screenshots/a2a-light.png" alt="Corral CLI running corral peers, corral send --ask, corral a2a status, corral a2a ledger, and corral quotas in a native terminal" width="100%">
  </picture>
</td>
</tr>
</table>

**Also built in:**

- **Zero-config cross-network P2P (`corral remote pair`):** Scan once from iPhone or Mac—connects directly over LAN on the same Wi-Fi and automatically punches through NAT over QUIC (`iroh`) with stateless relay fallback when you leave home. Supports self-hosted `iroh-relay` (`--p2p-relay-url`) and `--no-p2p` opt-out.
- **Weekly activity card (`corral flex`):** Local 7-day token & activity summary across all six assistants (`s` saves a 1200×630 PNG), powered by [agentflex](https://github.com/corral-dev/agentflex).
- **Scriptable JSON/TSV/JSONL contract:** `corral list --compact`, `corral search "term" --deep`, and `corral show <id>` for automation and coding agents.
- **Official plugin runtime (`corral plugin`):** Bundles `smartlist`, `a2a`, and `subswap` with automatic dependency checks.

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

## Shortcuts & CLI Reference

| Key | Action |
| --- | --- |
| `Ctrl+N` | Start new session (`Quick Start` combos & folder picker) |
| `Ctrl+F` | Full-text search across conversation history |
| `Ctrl+P` | Pin or unpin session |
| `Ctrl+T` | Session actions: export, fork, restart, delete, or cross-agent handoff |
| `Ctrl+S` | Open **Settings** (Light / Dark appearance & Plugins manager) |
| `Ctrl+Q` | Quit Corral (hosted `tmux` / `psmux` agents keep running) |
| `/` | Filter project names and session titles |
| `Space`, then `Enter` | Open 2–4 same-project sessions in split view |

```bash
corral claude                      # direct launch (codex / opencode / cursor / pi / antigravity)
corral peers --project . --active  # list active sibling sessions on the same repo
corral send <id> "question" --ask  # A2A message with auto report-back
corral a2a status && corral a2a ledger --hours 24
corral quotas                      # read-only Subswap quota check
corral flex                        # animated 7-day activity card (`s` saves PNG)
corral remote pair                 # pair with optional native Mac / iPhone clients
```

See [docs/SKILL.md](docs/SKILL.md) for JSON/TSV/JSONL schemas and A2A contracts.

---

## Privacy & Help

- Session browsing, full-text search, and `corral flex` read local history strictly on-device.
- Optional title generation calls your configured gateway or installed assistant login; update checks query GitHub.
- Paired remote clients use end-to-end encryption (`X25519 + ChaCha20-Poly1305`, plus post-quantum hybrid `X-Wing ML-KEM-768 + ML-DSA-65` on supported Apple devices) across LAN, built-in P2P NAT traversal, and optional `corral-relay`. Neither public P2P relays nor self-hosted relays can read session content. See [PRIVACY.md](PRIVACY.md).
- **Links:** [Command reference](docs/SKILL.md) · [Terminal guide](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [Remote guide](docs/REMOTE_KNOWLEDGE_BASE.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/corral-dev/corral-tui/issues/new/choose)

## Ecosystem & Related Tools

| Repository | Description |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | Optional native Mac (`macOS 26 (Tahoe)+`, [signed DMG](https://github.com/corral-dev/corral-apple/releases/latest)) and iPhone (`iOS 17.5+`, Xcode source build) companions · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | Self-hosted, end-to-end encrypted WebSocket relay and optional APNs bridge for away-from-LAN access · AGPL-3.0-only |
| **[subswap](https://github.com/x0c/subswap)** | Check remaining quota and switch Claude Code, Codex, Cursor, Kimi Code, OpenCode, Command Code, and Antigravity accounts without logging out. |
| **[agentsync](https://github.com/x0c/agentsync)** | Sync `AGENTS.md`, `CLAUDE.md`, skills, and MCP configs across coding agents from one local source of truth. |
| **[repomem](https://github.com/x0c/repomem)** | Navigable project memory toolkit (`repomem-xray`, `repomem-sync`, `repomem-compact`) so coding agents do not rediscover your repo every session. |
| **[seshkit](https://github.com/x0c/seshkit)** | Parse and export local session transcripts from Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity. |

[MIT License](LICENSE)
