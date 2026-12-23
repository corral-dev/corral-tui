# Corral Plan Runner Design (Upfront Planning, Embedded WebView DAG & Context-Isolated Execution)

> Status: **Phase 1 MVP implemented & verified (2026-12-19); Phase 2 architecture rulings adopted (2026-12-23).**  
> Scope: `cli/plugins/planner/` (Rust plugin in `corral-rs` stack), `cli/web/plan/` (responsive Svelte 5 + TypeScript WebView consuming a reusable canvas SDK extracted from `~/Codes/Grove/web`), and session-attached `WKWebView` entry across **Mac and iPhone** (`apple/Shared/`).  
> Layering: Strictly preserves `Corral → SeshCtl` (session control) and `Corral → SeshKit` (history & turn evidence), adheres to Corral's runtime-agnostic middle-layer boundary (zero runtime-specific hooks/extensions), and keeps `cli/web/ideas/` completely separate.  
> Relation to retired workflow: Replaces the retired `corral-workflow` direction ([CORRAL_WORKFLOW_DESIGN.md](CORRAL_WORKFLOW_DESIGN.md) §0, removed 2026-12-14) by inverting authoring from user-written Python DSL scripts to AI-generated high-level plans + upfront E2E acceptance contracts rendered in an embedded read-only WebView.

## Contents

- [1. Problem Statement & Core Thesis](#1-problem-statement--core-thesis)
- [2. Two-Layer Architecture: Domain-Agnostic Kernel & Dynamic Planner](#2-two-layer-architecture-domain-agnostic-kernel--dynamic-planner)
- [3. Upfront E2E Acceptance Contract (Anthropic Harness Pattern)](#3-upfront-e2e-acceptance-contract-anthropic-harness-pattern)
- [4. Mechanical Control Plane (Rust CLI & Scheduler)](#4-mechanical-control-plane-rust-cli--scheduler)
- [5. Embedded Responsive WebView (Mac + iPhone)](#5-embedded-responsive-webview-mac--iphone)
- [6. Storage Layout & Plugin Integration](#6-storage-layout--plugin-integration)
- [7. Phased Delivery Plan](#7-phased-delivery-plan)
- [8. References](#8-references)

## 1. Problem Statement & Core Thesis

Long-horizon, multi-component engineering tasks routinely degrade in single-session runs due to under-planning, context dilution, and self-evaluation bias.

**Core thesis:** At its core, Corral Plan Runner boils down to two foundational engineering pillars—**(1) Test/Acceptance-Driven Development (ATDD/TDD)** (upfront verifiable E2E cases before code) and **(2) Critical-Path Task Dependency Management** (high-level WBS dependency DAG with dynamic specialist roles)—operationalized with strict product boundaries:

- **Front-loaded preparation, flexible granularity, zero mid-flight micromanagement:** Supports both short delivery chains (15–60 min, 3–5 nodes) and multi-hour or cross-day builds (10+ nodes) without fixed templates. Upfront PM requirements-clarification interviews are explicitly **out of scope** for V1 (planning starts directly from the given goal/context).
- **Attention-budget session management + mechanical enforcement:** Everything deterministic (DAG unlocking, session lifecycle, `git worktree` isolation, build/test exit-code gates, bounded retries) runs in Rust CLI/scripts. Rather than hardcoding blanket isolation, the kernel provides both session-reuse and clean-isolation primitives while the Planner Agent allocates fresh vs. reused sessions based on attention budget (Anthropic *Effective context engineering for AI agents*; *Harness design for long-running application development*).

### Why this avoids the pitfalls of retired `corral-workflow`

| Dimension | Retired `corral-workflow` (removed 2026-12-14) | Corral Plan Runner |
|---|---|---|
| Authoring model | User/agent writes Python orchestration scripts | Initiating session directly authors high-level DAG + E2E JSON via CLI |
| UI surface | 75 KB native SwiftUI `Canvas` DAG | Embedded responsive read-only `WKWebView` (Grove canvas SDK on Svelte 5 + `@xyflow/system`) on Mac + iPhone |
| Modification model | Heavyweight visual editor / script-change guards | User talks to the initiating session → CLI updates → live canvas hot-reload |
| Role model | Fixed capability profiles + cloud registry + circuit breaker | Free-form roles dynamically assembled by Planner + flat Skill-style routing index |
| Verification | Self-reported JSON schemas | Anthropic-style upfront `e2e_cases.json` + deterministic CI gates + independent audit |

## 2. Two-Layer Architecture: Domain-Agnostic Kernel & Dynamic Planner

The system strictly separates a minimal, domain-agnostic Rust execution kernel from dynamic role planning. **No fixed set of roles is hardcoded into the kernel.**

### 2.1 Layer 1: Domain-Agnostic Execution Kernel (Rust CLI + Scheduler)

The kernel understands only two universal graph primitives:

#### Generic Node (`Node`)
Every node is an execution unit decoupled from session lifecycle—either an agent step (`kind: "agent"`, running in a fresh session or reusing a named `session_slot` / existing session such as `"initiator"`), a deterministic command gate (`kind: "shell"`), or a human-in-the-loop checkpoint (`kind: "gate"`).

| Field | Type | Responsibility |
|---|---|---|
| `id` | `string` | Unique node identifier within the plan |
| `title` | `string` | Human-readable deliverable title |
| `kind` | `"agent" \| "shell" \| "gate"` | Execution mechanism |
| `role` | `string` | Free-form specialist role (e.g., `architect`, `ui-designer`, `qa-designer`, `backend-engineer`, `security-auditor`, `evaluator`); open string, never a closed enum |
| `goal` | `string` | High-level deliverable objective (specifies *what* and constraints without brittle low-level micromanagement) |
| `inputs` | `string[]` | Explicit allowlist of upstream artifact files / repo paths injected into the node's fresh context |
| `outputs` | `string[]` | Declared deliverable files/artifacts (e.g., `nodes/<id>/handoff.md`, design spec, code changes) |
| `acceptance` | `{ commands?: string[], case_ids?: string[] }` | Deterministic shell gates to run first + bound E2E case IDs from `e2e_cases.json` |
| `skills` | `string[]` | Optional host global skills referenced by this role (e.g., `ui-prototyper`, `frontend-e2e`, `macos-swift-e2e`, `audit`) |
| `target` | `{ runtime?: string, model?: string, effort?: string, capability_hint?: string }` | Optional explicit runtime/model override or natural-language routing hint resolved via Corral's shared model-specialty metadata (§4.1) |
| `session_mode` | `"fresh" \| "slot"` | Optional; selects whether the node starts in a clean context or reuses a named session slot |
| `session_slot` | `string` | Optional logical slot identifier (e.g., `"backend-dev"`, `"auditor"`, `"initiator"`); nodes sharing a slot reuse the same underlying session (optional `reset_session: true` forces a fresh start) |

#### Generic Edge (`Edge`)
- **`depends_on` (forward dependency):** Downstream node unlocks once all upstream `depends_on` nodes reach `passed`; upstream `outputs` flow into downstream `inputs`.
- **`on_fail` (bounded feedback loop):** Connects any verification/review/audit node back to an upstream producer node (`target_node`, `max_retries`, default `3`) carrying structured failure findings.

### 2.2 Layer 2: Initiating Session as General-Purpose Planner

When the user requests planning mode or an active agent session recognizes a complex long-horizon task, **the initiating session itself acts as the Planner Agent** (preserving full conversational context with zero handoff loss). Guided by Corral's shared Skill, it inspects repository context (`agent-brief`, `corral recall`), dynamically assembles specialist roles and deliverable-oriented WBS nodes suited to the task scale, selects node targets from Corral's **shared multi-dimensional model-specialty metadata** (§4.1), and writes `spec.md`, `plan.json`, and `e2e_cases.json` via `corral planner` CLI.

The Planner Skill embeds **context-engineering and attention-budget metacognition** so the Planner decides session topology per node: reuse one `session_slot` across contiguous module stages and `on_fail` fix loops; isolate noisy exploration or log-heavy subtasks returning distilled summaries; place independent review/audit on a separate fresh slot; and set `reset_session: true` before context rot or context anxiety degrades quality.

## 3. Upfront E2E Acceptance Contract (Anthropic Harness Pattern)

Following Anthropic's long-running agent harness research (*Effective harnesses for long-running agents*, Nov 2025; *Harness design for long-running application development*, Mar 2026), upfront acceptance criteria are stored as structured JSON (`e2e_cases.json`):

```json
{
  "id": "e2e-01",
  "node_id": "session-manager",
  "category": "functional",
  "description": "Creating a new session appears in the sidebar and exchanges a live message",
  "steps": [
    "Launch the application and open the main workspace",
    "Click New Session and select a configured agent runtime",
    "Submit a test prompt and wait for completion",
    "Verify the assistant response renders in the conversation view",
    "Verify the session appears in the sidebar with accurate status"
  ],
  "passes": false,
  "last_evidence": null
}
```

- Every case initializes with `"passes": false`.
- Producer nodes read bound cases as their Definition of Done; **only independent verification/audit nodes** run the real application (e.g., `agent-browser` / Playwright, `macos-swift-e2e`, real CLI commands) and flip status via `corral planner case pass|fail <id>`.
- Improper test weakening or deletion by a producer is caught directly by independent audit inspecting `git diff`—no custom SHA-256 tamper engine or immutable baseline-freeze machinery.

## 4. Mechanical Control Plane (Rust CLI & Scheduler)

Implemented in **Rust** (`cli/plugins/planner/`), directly reusing `corral-rs`, `seshctl-core`, and `seshkit-core`:

1. **Live DAG Scheduling:** Reads the latest `plan.json` on each dispatch so modifications made via the initiating session take effect naturally on upcoming `pending` nodes.
2. **Session Slots, Context Continuation & Slot-Scoped `git worktree` Isolation:** Target architecture decouples nodes from sessions. The first node on a `session_slot` launches via `corral run create` and persists `session_ref` in `plan_sessions(plan_id, slot_id, session_ref, runtime, model, worktree_path, worktree_branch, busy_node_id)`; subsequent nodes and `on_fail` retries on that slot continue via `corral run submit <session_ref>`. Three invariants apply:
   - *Per-slot mutual exclusion:* nodes sharing a slot execute strictly serially; distinct slots run in parallel.
   - *Slot-scoped worktrees:* worktree lifecycle binds to the slot rather than an individual node so reused sessions retain continuous `cwd` and git state until merge/slot completion.
   - *Traceable anchors & reset semantics:* `node_runs` records each node's `run_id` / turn anchor alongside `session_ref`, and `rerun` distinguishes continuing the existing slot from resetting it fresh.
3. **Deterministic Command Gates First:** Runs `acceptance.commands` (build, lint, unit tests) before invoking any LLM audit node; non-zero exit codes immediately feed stderr back to the producer node.
4. **Bounded Retries & Branch Isolation:** `on_fail` loops enforce `max_retries`; exhausted branches mark `blocked` with diagnostics while unrelated parallel branches continue maximizing single-run yield.
5. **Hidden Sessions & Per-Node Progress Receipts:** Child sessions stay hidden from main session lists via Corral's hidden-session contract. As each node/milestone completes (or blocks), the scheduler pushes a concise structured progress receipt back into the initiating session so the user can track progress or steer downstream nodes directly in chat.
6. **Three-Tier Git Merge Conflict Resolution (Initiating-Agent Fusion):**
   1. *Clean merge:* the Rust kernel auto-merges the verified worktree branch and cleans it up.
   2. *Conflict:* never discard edits—preserve the branch and worktree intact, and escalate the conflicted file list plus both nodes' `handoff.md` summaries to the **initiating Planner Agent** (which holds global, user-aligned context) for semantic fusion followed by deterministic build/test gates.
   3. *Unresolved tradeoff or gate failure:* escalate to a HITL `gate` checkpoint for user decision.

### 4.1 Shared Multi-Dimensional Model-Specialty Metadata

Model selection reads a single Corral-owned shared metadata catalog (reused by both `corral planner` and single-session delegation). It lives as readable local config seeded from a built-in baseline, auto-filtered to locally installed runtimes/models, and editable directly or via chat. Each entry uses a two-tier schema (**hard metrics + soft profile**):

- **Hard dimensions (machine-filterable):** `(runtime, model, optional effort)`, cost tier (`low | medium | high`), speed tier, and live availability.
- **Soft dimensions (semantic prose for Planner routing):**
  - *Strengths:* e.g., GPT series for rigorous code review and 3D/geometric reasoning; Anthropic for frontend and UI aesthetics; cost-effective domestic models for well-specified routine backend and batch implementation.
  - *Weaknesses / anti-patterns:* e.g., weak-aesthetic models excluded from open-ended UI work; robotic tone excluded from user-facing coordination.
  - *Preconditions:* e.g., concrete spec and interfaces required before dispatch.

## 5. Embedded Responsive WebView (Mac + iPhone)

Implemented as a modern **Svelte 5 + TypeScript + Vite** bundle (`cli/web/plan/`), reusing `@x0c/tokens` and a **reusable dependency-graph canvas SDK extracted from `~/Codes/Grove/web`** (`@xyflow/system` viewport engine, `src/lib/layout/` (`layout.ts`, `paintLayout.ts`, `measure.ts`, `viewport.svelte.ts`), and `DependencyGraphView.svelte` primitives) so Grove and Corral share one canvas core without duplicating pan/zoom/layout code. **Never opens in an external browser**—embedded directly via `WKWebView` inside **both `CorralMac` and iPhone** (`apple/Shared/`), responsive across desktop widescreen and mobile portrait.

- **Session-Attached Entry:** Any session that invokes `corral planner` automatically gains a quiet attached canvas entry (e.g., pane header / session action); ordinary sessions remain untouched.
- **Read-Only Visualization + Inspector (Owner Ruling 2026-12-23):** The canvas stays **read-only** for global visualization and lightweight execution controls—no drag-and-drop graph editor or bidirectional sync burden. It renders the DAG, role badges, live status dots, deterministic gate results, E2E pass ratios (`3/5`), and a clickable node inspector (`goal`, `inputs`/`outputs`, `e2e_cases.json`, audit findings, jump-to-session). Structural plan/E2E edits happen by talking to the initiating assistant, which updates files via CLI and hot-reloads the canvas.
- **Minimal Execution Controls & Dual-Channel HITL (`gate`):** Toolbar and node inspector expose `Run`, `Abort`, and `Re-run from node`. `gate` checkpoints pause at tangible milestones for human review and support **both** one-click `Approve` / `Reject (with note)` in the canvas and conversational feedback in the initiating chat, unified on the same CLI/RPC commands (`corral planner gate approve|reject`, `planner.gate.approve|reject`).

## 6. Storage Layout & Plugin Integration

- **Plugin package:** `cli/plugins/planner/` (command prefix `corral planner ...`, avoiding collision with Corral's built-in read-only `corral plan continue`) following `PLUGIN_ARCHITECTURE_DESIGN.md` and `agent-friendly-cli`.
- **Readable plan artifacts:** `~/.config/corral/plans/<project_slug>/<plan_id>/` (`spec.md`, `plan.json`, `e2e_cases.json`, `nodes/<node_id>/handoff.md`, `nodes/<node_id>/audit.md`), with optional `--export` sync to `<repo>/.corral-plan/`.
- **Execution state:** Lightweight SQLite (WAL) at `~/.config/corral/plans/state.sqlite3` storing `runs`, `node_runs`, `plan_sessions` (Phase 2 slot bindings), `retry_counts`, `worktree_paths`, and `session_refs`.
- **Core CLI surface:** `corral planner init|update|run|abort|rerun|status`, `corral planner gate approve|reject <plan_id> <node_id> [--note "..."]` (Phase 2), and `corral planner case pass|fail <case_id> [--evidence "..."]`.

## 7. Phased Delivery Plan

1. **Phase 1 — Rust Core + Embedded WebView MVP (Mac + iPhone):** `plan.json` & `e2e_cases.json` schemas, Rust `corral planner` plugin CLI & scheduler (`seshctl-core` / `seshkit-core`, native `git worktree` isolation, deterministic shell gates, bounded `on_fail` retries, hidden child sessions, per-node progress receipts to initiating session), extract reusable graph-canvas SDK from `~/Codes/Grove/web` + build responsive read-only Svelte 5 WebView (`cli/web/plan/`), and session-attached `WKWebView` integration in `apple/Shared/` (Mac + iPhone) with `Run / Abort / Re-run` controls.
2. **Phase 2 — Decoupled Execution, HITL & Routing:** `SessionSlot` decoupling (`plan_sessions`, `corral run submit` continuation, slot-scoped worktrees) + Planner context-engineering Skill, dual-channel HITL `gate approve|reject` (CLI + RPC + canvas), shared multi-dimensional model-specialty metadata (§4.1), initiating-agent git merge conflict fusion, fixes for Phase 1 reliability gaps (§7.2), automatic `corral recall` pitfall injection, curated skill bindings, and push notifications on completion/gate/block.

### 7.1 Phase 1 Verified Entrypoints (`[FACT]`)

- **Rust kernel & CLI:** `corral-rs/crates/corral-planner/src/{schema,store,worktree,scheduler,cli}.rs`; dispatched via `InternalCommands::PlannerDispatch` in `corral-rs/crates/corral-cli/src/main.rs` and plugin shim `plugins/planner/`.
- **Remote RPC:** `corral-rs/crates/corral-remote/src/rpc/planner.rs` (`planner.list` and `planner.get` read-only safe; `planner.run`, `planner.abort`, `planner.rerun` background-spawned) + `OFFICIAL_CATALOG` entry in `corral-rs/crates/corral-remote/src/rpc/plugins.rs`.
- **Embedded WebView & SDK:** `web/plan/` (Svelte 5 + TS + Vite consuming `@caozc/grove-dag-canvas` from `~/Codes/Grove/packages/dag-canvas/`) built and synced to `../apple/Shared/Resources/PlanRunner/`.
- **Apple Mac + iPhone host:** `../apple/Shared/Core/Models/PlannerModels.swift` (`nonisolated struct` required under Swift 6 default `MainActor` for `Sendable & Decodable` RPC calls), `../apple/Shared/Core/Network/RemoteClient+Planner.swift`, `../apple/Shared/UI/Chat/PlannerWebView.swift` (`corral-plan://` `WKURLSchemeHandler` + `corralPlanner` JS bridge), and quiet session-attached badge in `../apple/Shared/UI/Chat/SessionDetailView.swift`.

### 7.2 Phase 1 Known Gaps (`[FACT]`, audited against `HEAD` 2026-12-23)

- `gate` nodes block waiting for approval without any `approve` / `reject` CLI or RPC (`corral-rs/crates/corral-planner/src/scheduler.rs:118-141`).
- Canvas `Open session` button triggers `onOpenSession`, which is unwired at the call site (`../apple/Shared/UI/Chat/SessionDetailView.swift:340`).
- Agent nodes hardcode fresh `corral run create` per node (`corral-rs/crates/corral-planner/src/scheduler.rs:317-343`); `NodeTarget.effort` and `capability_hint` (`corral-rs/crates/corral-planner/src/schema.rs:22-31`) are unread, and unset runtime defaults to `"pi"`.
- `planner.run` / `planner.rerun` spawn detached OS threads inside `corral-remote` with no crash recovery or per-`plan_id` concurrency lock (`corral-rs/crates/corral-remote/src/rpc/planner.rs:130-134,188-192`).
- Worktree merge conflicts run `merge --abort` and subsequently delete the worktree, discarding node edits (`corral-rs/crates/corral-planner/src/worktree.rs:140-154`, `corral-rs/crates/corral-planner/src/scheduler.rs:617-628`).
- `reset_from_node` resets `node_runs` without resetting bound `e2e_cases.json` `passes` flags (`corral-rs/crates/corral-planner/src/store.rs:559-584`).
- Canvas updates rely on 2 s full-snapshot polling (`../apple/Shared/UI/Chat/PlannerWebView.swift:272-278`); TUI (`corral-tui`) has no planner integration.

## 8. References

- Anthropic Engineering, *Effective context engineering for AI agents*: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- Anthropic Engineering, *Effective harnesses for long-running agents* (Nov 26, 2025): https://www.anthropic.com/research/effective-harnesses-for-long-running-agents
- Anthropic Engineering, *Harness design for long-running application development* (Mar 24, 2026): https://www.anthropic.com/research/harness-design-long-running-apps
- Corral retired workflow post-mortem & Skill-style capability index: [CORRAL_WORKFLOW_DESIGN.md](CORRAL_WORKFLOW_DESIGN.md) §0
- Corral plugin contract: [PLUGIN_ARCHITECTURE_DESIGN.md](PLUGIN_ARCHITECTURE_DESIGN.md)
- Corral delegation & `SeshCtl` boundary: [AGENT_SESSION_DELEGATION_DESIGN.md](AGENT_SESSION_DELEGATION_DESIGN.md)
