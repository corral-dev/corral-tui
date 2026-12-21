# Corral Plan Runner Design (Upfront Planning, Embedded WebView DAG & Context-Isolated Execution)

> Status: **Phase 1 implemented & verified (2026-12-19).**  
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

- **Front-loaded preparation, zero mid-flight micromanagement:** Optimize upfront planning, dependency topology, and acceptance criteria before execution; upfront PM requirements-clarification interviews are explicitly **out of scope** for V1 (planning starts directly from the given goal/context).
- **Context isolation + mechanical enforcement:** Everything deterministic (DAG unlocking, isolated session launch, `git worktree` isolation, build/test exit-code gates, bounded retries) runs in Rust CLI/scripts; every judgmental or creative step runs in a fresh, context-isolated specialist agent session.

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
Every node is an isolated execution unit—either a fresh `SeshCtl` agent session (`kind: "agent"`), a deterministic command gate (`kind: "shell"`), or an optional human checkpoint (`kind: "gate"`).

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
| `target` | `{ runtime?: string, model?: string, effort?: string, capability_hint?: string }` | Optional explicit runtime/model override or natural-language routing hint resolved via Corral's flat Skill-style capability index |

#### Generic Edge (`Edge`)
- **`depends_on` (forward dependency):** Downstream node unlocks once all upstream `depends_on` nodes reach `passed`; upstream `outputs` flow into downstream `inputs`.
- **`on_fail` (bounded feedback loop):** Connects any verification/review/audit node back to an upstream producer node (`target_node`, `max_retries`, default `3`) carrying structured failure findings.

### 2.2 Layer 2: Initiating Session as General-Purpose Planner

When the user requests planning mode or an active agent session recognizes a complex long-horizon task, **the initiating session itself acts as the Planner Agent** (preserving full conversational context with zero handoff loss). Guided by Corral's shared Skill, it inspects repository context (`agent-brief`, `corral recall`), dynamically assembles the specialist roles and 6–18 deliverable-oriented WBS nodes suited to the task (including UI/UX design & visual audit when UI is involved, protocol/perf/security roles for backend/CLI work, or impact/regression roles for refactors), and writes `spec.md`, `plan.json`, and `e2e_cases.json` via `corral planner` CLI.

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
2. **Context Reset & Native `git worktree` Isolation:** Each `kind: "agent"` node launches a fresh `SeshCtl` session with only its `goal`, `inputs`, bound `e2e_cases.json` slice, and `skills`. Whenever the Planner schedules parallel mutating nodes, the scheduler natively isolates them in `git worktree` branches and merges verified outputs back on pass.
3. **Deterministic Command Gates First:** Runs `acceptance.commands` (build, lint, unit tests) before invoking any LLM audit node; non-zero exit codes immediately feed stderr back to the producer node.
4. **Bounded Retries & Branch Isolation:** `on_fail` loops enforce `max_retries`; exhausted branches mark `blocked` with diagnostics while unrelated parallel branches continue maximizing single-run yield.
5. **Hidden Sessions & Per-Node Progress Receipts:** Child sessions stay hidden from main session lists via Corral's hidden-session contract. As each node/milestone completes (or blocks), the scheduler pushes a concise structured progress receipt back into the initiating session so the user can track progress or steer downstream nodes directly in chat.

## 5. Embedded Responsive WebView (Mac + iPhone)

Implemented as a modern **Svelte 5 + TypeScript + Vite** bundle (`cli/web/plan/`), reusing `@x0c/tokens` and a **reusable dependency-graph canvas SDK extracted from `~/Codes/Grove/web`** (`@xyflow/system` viewport engine, `src/lib/layout/` (`layout.ts`, `paintLayout.ts`, `measure.ts`, `viewport.svelte.ts`), and `DependencyGraphView.svelte` primitives) so Grove and Corral share one canvas core without duplicating pan/zoom/layout code. **Never opens in an external browser**—embedded directly via `WKWebView` inside **both `CorralMac` and iPhone** (`apple/Shared/`), responsive across desktop widescreen and mobile portrait.

- **Session-Attached Entry:** Any session that invokes `corral planner` automatically gains a quiet attached canvas entry (e.g., pane header / session action); ordinary sessions remain untouched.
- **Read-Only Visualization + Inspector:** The canvas renders the DAG, role badges, live status dots, deterministic gate results, E2E pass ratios (`3/5`), and a clickable node inspector (`goal`, `inputs`/`outputs`, `e2e_cases.json`, audit findings, jump-to-session). All plan/E2E edits happen by talking to the initiating assistant, which updates files via CLI and hot-reloads the canvas—eliminating visual-editor complexity and dual-edit conflicts.
- **Minimal Execution Controls:** Toolbar and node inspector expose concise execution controls (`Run`, `Abort`, `Re-run from node`) alongside chat/CLI control.

## 6. Storage Layout & Plugin Integration

- **Plugin package:** `cli/plugins/planner/` (command prefix `corral planner ...`, avoiding collision with Corral's built-in read-only `corral plan continue`) following `PLUGIN_ARCHITECTURE_DESIGN.md` and `agent-friendly-cli`.
- **Readable plan artifacts:** `~/.config/corral/plans/<project_slug>/<plan_id>/` (`spec.md`, `plan.json`, `e2e_cases.json`, `nodes/<node_id>/handoff.md`, `nodes/<node_id>/audit.md`), with optional `--export` sync to `<repo>/.corral-plan/`.
- **Execution state:** Lightweight SQLite (WAL) at `~/.config/corral/plans/state.sqlite3` storing `runs`, `node_runs`, `retry_counts`, `worktree_paths`, and `session_refs`.
- **Core CLI surface:** `corral planner init|update|run|abort|rerun|status` and `corral planner case pass|fail <case_id> [--evidence "..."]`.

## 7. Phased Delivery Plan

1. **Phase 1 — Rust Core + Embedded WebView MVP (Mac + iPhone):** `plan.json` & `e2e_cases.json` schemas, Rust `corral planner` plugin CLI & scheduler (`seshctl-core` / `seshkit-core`, native `git worktree` isolation, deterministic shell gates, bounded `on_fail` retries, hidden child sessions, per-node progress receipts to initiating session), extract reusable graph-canvas SDK from `~/Codes/Grove/web` + build responsive read-only Svelte 5 WebView (`cli/web/plan/`), and session-attached `WKWebView` integration in `apple/Shared/` (Mac + iPhone) with `Run / Abort / Re-run` controls.
2. **Phase 2 — Routing & Ecosystem Depth:** Flat Skill-style capability-to-model routing index integration, automatic `corral recall` pitfall injection, curated skill bindings (`ui-prototyper`, `frontend-e2e`, `macos-swift-e2e`, `audit`), and push notifications on completion/gate/block.

### 7.1 Phase 1 Verified Entrypoints (`[FACT]`)

- **Rust kernel & CLI:** `corral-rs/crates/corral-planner/src/{schema,store,worktree,scheduler,cli}.rs`; dispatched via `InternalCommands::PlannerDispatch` in `corral-rs/crates/corral-cli/src/main.rs` and plugin shim `plugins/planner/`.
- **Remote RPC:** `corral-rs/crates/corral-remote/src/rpc/planner.rs` (`planner.list` and `planner.get` read-only safe; `planner.run`, `planner.abort`, `planner.rerun` background-spawned) + `OFFICIAL_CATALOG` entry in `corral-rs/crates/corral-remote/src/rpc/plugins.rs`.
- **Embedded WebView & SDK:** `web/plan/` (Svelte 5 + TS + Vite consuming `@caozc/grove-dag-canvas` from `~/Codes/Grove/packages/dag-canvas/`) built and synced to `../apple/Shared/Resources/PlanRunner/`.
- **Apple Mac + iPhone host:** `../apple/Shared/Core/Models/PlannerModels.swift` (`nonisolated struct` required under Swift 6 default `MainActor` for `Sendable & Decodable` RPC calls), `../apple/Shared/Core/Network/RemoteClient+Planner.swift`, `../apple/Shared/UI/Chat/PlannerWebView.swift` (`corral-plan://` `WKURLSchemeHandler` + `corralPlanner` JS bridge), and quiet session-attached badge in `../apple/Shared/UI/Chat/SessionDetailView.swift`.

## 8. References

- Anthropic Engineering, *Effective harnesses for long-running agents* (Nov 26, 2025): https://www.anthropic.com/research/effective-harnesses-for-long-running-agents
- Anthropic Engineering, *Harness design for long-running application development* (Mar 24, 2026): https://www.anthropic.com/research/harness-design-long-running-apps
- Corral retired workflow post-mortem & Skill-style capability index: [CORRAL_WORKFLOW_DESIGN.md](CORRAL_WORKFLOW_DESIGN.md) §0
- Corral plugin contract: [PLUGIN_ARCHITECTURE_DESIGN.md](PLUGIN_ARCHITECTURE_DESIGN.md)
- Corral delegation & `SeshCtl` boundary: [AGENT_SESSION_DELEGATION_DESIGN.md](AGENT_SESSION_DELEGATION_DESIGN.md)
