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

<h4 align="center"><a href="#install">Install</a> &nbsp;·&nbsp; <a href="#pure-rust-performance">Performance</a> &nbsp;·&nbsp; <a href="#features">Features</a> &nbsp;·&nbsp; <a href="#shortcuts--cli-reference">Shortcuts &amp; CLI</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="Corral full terminal workflow: Ctrl+N new session, live embedded agent TUI, / sidebar filter, Focus & Agent filters, Ctrl+G Your prompts jump, Space+Enter live split panes, Ctrl+T session actions & handoff, Ctrl+F full-text search, and F2 live theme switch" width="100%">
  </picture>
</p>
<p align="center">
  <sub>Real terminal workflow: live workspace → <code>Space + ↵</code> side-by-side live agents &amp; <code>+ New pane</code> → <code>⌃G</code> prompt jump → <code>⌃T</code> cross-agent handoff → <code>Focus</code> &amp; <code>/</code> quick filter → <code>⌃F</code> full-text search → <code>⌃N</code> new session.</sub>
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

### Launch & Run Live Agent TUIs Directly

Run real **Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity** interactive terminals right inside Corral—no wrapper chat box, no static preview fallback. Sessions stay hosted in isolated `tmux` / `psmux` panes so you can close the window, reconnect over SSH, and press `Enter` to reattach anytime.

[Terminal guide →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/live-tui-dark.png">
    <img src="docs/screenshots/live-tui-light.png" alt="Corral running a live coding-agent TUI directly inside the terminal beside a 1,009-session six-assistant sidebar" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Side-by-Side Live Multi-Agent Splits & `+ New pane`

Mark 2–4 sessions in the same repository (`Space`, then `Enter`) to supervise multiple live agent TUIs side by side in one terminal—or click **`+ New pane`** in the top bar to open a fresh Terminal or assistant pane right alongside your active session (`Ctrl+\` returns focus to the sidebar anytime).

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-demo-dark.gif">
    <img src="docs/screenshots/split-demo-light.gif" alt="Animated demo selecting two sessions with Space and Enter to open side-by-side live agent split panes and opening the + New pane bar" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Quick Filter, Focus Mode, Pinning & Sidebar Toggle

Tame 1,000+ sessions without leaving the keyboard: press `/` to filter titles and projects as you type, cycle **Focus / Active / All**, filter by assistant with one-click `×` reset, pin key sessions (`Ctrl+P`), expand `Older` history buckets, or collapse the sidebar (`◀`) for full-width focus.

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/filter-dark.gif">
    <img src="docs/screenshots/filter-light.gif" alt="Animated demo of / live typing filter, Focus and Active filter cycling, Agent dropdown chip with click-to-clear, Ctrl+P pinning, and sidebar collapse/expand" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Floating "Your Prompts" Outline & Instant Jump

Never lose your place in long agent runs: press `Ctrl+G` to expand the floating **Your prompts** card directly over a live agent TUI, jump straight to any previous prompt in scrollback, and snap back with **`Back to latest`**.

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/prompts-dark.gif">
    <img src="docs/screenshots/prompts-light.gif" alt="Animated demo expanding Your prompts (4) over a live coding-agent TUI, jumping to a previous prompt, and returning with Back to latest" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Session Actions & Cross-Agent Context Handoff

Want Codex to review what Pi or Claude built, or hit a rate limit mid-task? Press `Ctrl+T` to open **Session actions**—export transcripts, fork with the same assistant, restart in place, copy canonical IDs, or pick **New session from this history** to transfer context and working directory cleanly across all six assistants.

[CLI & handoff guide →](docs/SKILL.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/actions-dark.gif">
    <img src="docs/screenshots/actions-light.gif" alt="Animated demo of Corral Ctrl+T Session actions stepping through Export, Copy, Restart, Copy Corral ID, and Cross-Agent Handoff across all six installed assistants" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Instant Full-Text Search Across 1,000+ Sessions

Press `Ctrl+F` to search across user prompts and assistant replies from every coding CLI and repository in milliseconds—powered by an in-process Rust index with live match counts, highlighted excerpts, and direct jump without disturbing running panes.

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/search-dark.gif">
    <img src="docs/screenshots/search-light.gif" alt="Animated demo of Ctrl+F full-text search typing refresh live with instant match counts and highlighted excerpts across Pi, Codex, OpenCode, Cursor, and Antigravity" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Quick Start, Direct CLI & Shell Shims

Press `Ctrl+N` to cycle recent **Assistant × Project** Quick Start combos, browse repositories, or pick any folder (`Ctrl+O`) and launch any of the six assistants. Prefer the shell? Run `corral claude`, `corral codex`, `corral pi`, or `corral antigravity` directly—or enable shell shims so standalone runs stay tracked automatically.

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/new-session-dark.gif">
    <img src="docs/screenshots/new-session-light.gif" alt="Animated demo of Ctrl+N New session modal cycling Quick Start presets, browsing ~/workspace repositories, and selecting across all six assistants" width="100%">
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

- **Background workflows (`corral workflow`):** Multi-stage Python DAG playbooks with capability routing, automatic rate-limit fallback (`claude` → `codex`), and resumable checkpoints isolated from your interactive session list.
- **Weekly activity card (`corral flex`):** Local 7-day token & activity summary across all six assistants (`s` saves a 1200×630 PNG), powered by [agentflex](https://github.com/corral-dev/agentflex).
- **Scriptable JSON/TSV/JSONL contract:** `corral list --compact`, `corral search "term" --deep`, and `corral show <id>` for automation and coding agents.
- **Official plugin runtime (`corral plugin`):** Bundles `workflow`, `a2a`, and `subswap` with automatic dependency checks.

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
| `/` | Filter project names and session titles |
| `Ctrl+F` | Full-text search across conversation history |
| `Enter` | Attach to live Agent TUI or resume ended session |
| `Ctrl+G` | Expand / collapse floating **Your prompts** outline |
| `Ctrl+N` | Start new session (`Quick Start` combos & folder picker) |
| `Ctrl+P` | Pin or unpin session |
| `Space`, then `Enter` | Open 2–4 same-project sessions in split view |
| `Ctrl+T` | Session actions: export, fork, restart, or cross-agent handoff |
| `Ctrl+\` | Return focus to the sidebar |
| `F2` | Toggle Light / Dark theme live (auto-matches your terminal theme) |
| `Esc` | Dismiss modal or quit (hosted `tmux` / `psmux` agents keep running) |

```bash
corral claude                      # direct launch (codex / opencode / cursor / pi / antigravity)
corral peers --project . --active  # list active sibling sessions on the same repo
corral send <id> "question" --ask  # A2A message with auto report-back
corral a2a status && corral a2a ledger --hours 24
corral quotas                      # read-only Subswap quota check
corral flex                        # animated 7-day activity card (`s` saves PNG)
corral remote pair                 # pair with optional native Mac / iPhone clients
```

See [docs/SKILL.md](docs/SKILL.md) for JSON/TSV/JSONL schemas and workflow/A2A contracts.

---

## Privacy & Help

- Session browsing, full-text search, and `corral flex` read local history strictly on-device.
- Optional title generation calls your configured gateway or installed assistant login; update checks query GitHub.
- Paired remote clients use end-to-end encryption. See [PRIVACY.md](PRIVACY.md).
- **Links:** [Command reference](docs/SKILL.md) · [Terminal guide](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [Remote guide](docs/REMOTE_KNOWLEDGE_BASE.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/corral-dev/corral-tui/issues/new/choose)

## Ecosystem & Related Tools

| Repository | Description |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | Optional native Mac (`macOS 26 (Tahoe)+`, [signed DMG](https://github.com/corral-dev/corral-apple/releases/latest)) and iPhone (`iOS 17+`, Xcode source build) companions · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | Self-hosted, end-to-end encrypted WebSocket relay and optional APNs bridge for away-from-LAN access · AGPL-3.0-only |
| **[subswap](https://github.com/x0c/subswap)** | Check remaining quota and switch Claude Code, Codex, Cursor, Kimi Code, OpenCode, Command Code, and Antigravity accounts without logging out. |
| **[agentsync](https://github.com/x0c/agentsync)** | Sync `AGENTS.md`, `CLAUDE.md`, skills, and MCP configs across coding agents from one local source of truth. |
| **[agent-doc-skills](https://github.com/x0c/agent-doc-skills)** | Navigable project knowledge base skills (`doc-init`, `doc-update`, `doc-compact`) so coding agents do not rediscover your repo every session. |
| **[seshkit](https://github.com/x0c/seshkit)** | Parse and export local session transcripts from Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity. |

[MIT License](LICENSE)
