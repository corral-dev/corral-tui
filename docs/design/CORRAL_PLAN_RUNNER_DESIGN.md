# Corral Plan Runner Design (Upfront Planning, Embedded WebView DAG & Context-Isolated Execution)

> Status: **Phase 1 MVP (2026-12-19), Phase 2 core + closure (2026-12-23 / 2026-12-25), Phase 3 product-aligned orchestrator loop (`review_gate`, visual `deliverable.md`, orchestrator wake-up reporting, 2026-12-25), and Phase 3.5 Pareto `(Model × Effort)` 8-axis scoring matrix + precision multi-target `on_fail` rejection loop + engineering metacognition baseline (2026-12-26) implemented & verified.**  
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

- **Front-loaded preparation, flexible granularity, zero mid-flight micromanagement:** Supports both short delivery chains (15–60 min, 3–5 nodes) and multi-hour or cross-day builds (10+ nodes) without fixed templates. Complex 0→1 tasks follow phased multi-perspective decomposition (**Product → Architecture → WBS Task Split → Parallel Implementation → Multi-Dimensional Verification**: API/E2E, stress/perf, frontend UI/UX), scaled proportionally to task scope.
- **Four locked product rulings (Owner alignment 2026-12-25):**
  1. **Orchestrator-led coordination + single source of truth (zero user CLI):** The initiating Orchestrator Agent owns all human-facing communication and steering while the Rust scheduler handles deterministic execution (parallelism, worktrees, command gates, retries, recovery). Humans interact solely in natural language (or minimal read-only canvas actions)—never ask users to run `corral planner ...` CLI commands manually; the CLI is strictly agent-facing control-plane plumbing (Owner correction 2026-12-26). Canvas controls write strictly through the same single-source CLI/RPC commands to prevent chat/canvas divergence.
  2. **Node-level review checkpoints (`review_gate: bool`):** Any work node can pause upon passing its deterministic gates (`status: awaiting_review`) for human review and iterate in-place on its preserved `session_slot` when feedback requests changes (decision nodes default `review_gate: true`; routine parallel execution nodes default `false`; freely toggled before running or on pending nodes).
  3. **Ultra-concise visual-first deliverables (two-stage division of labor):** Workers produce truthful primary artifacts (`nodes/<id>/deliverable.md` for humans with tables, Mermaid diagrams, real screenshots, and key tradeoffs; `nodes/<id>/handoff.md` for downstream workers). The Orchestrator Agent reads only compact artifacts and distills them into a single-screen visual brief (1 sentence / 1 short paragraph / table / chart / image — zero walls of text).
  4. **Pure Skill-index trigger:** No separate top-level workflow mode or sidebar section; ordinary conversations automatically transition into Orchestrator mode when the task matches the `corral-planner` Skill description.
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
| `review_gate` | `boolean` | Optional (default `false`); when `true`, the node pauses in `awaiting_review` after passing deterministic gates and wakes the Orchestrator Agent with `deliverable.md` for concise human review. Approving unlocks downstream nodes; rejecting loops feedback directly back into this node preserving its `session_slot`. |

#### Generic Edge (`Edge`)
- **`depends_on` (forward dependency):** Downstream node unlocks once all upstream `depends_on` nodes reach `passed`; upstream `outputs` flow into downstream `inputs`.
- **`on_fail` (bounded feedback loop):** Connects any verification/review/audit node back to an upstream producer node (`target_node`, `max_retries`, default `3`) carrying structured failure findings.

### 2.2 Layer 2: Initiating Session as General-Purpose Planner

When the user requests planning mode or an active agent session recognizes a complex long-horizon task, **the initiating session itself acts as the Planner Agent** (preserving full conversational context with zero handoff loss). Guided by Corral's shared Skill, it inspects repository context (`agent-brief`, `corral recall`), dynamically assembles specialist roles and deliverable-oriented WBS nodes suited to the task scale, selects node targets from Corral's **shared multi-dimensional model-specialty metadata** (§4.1), and writes `spec.md`, `plan.json`, and `e2e_cases.json` via `corral planner` CLI.

The Planner Skill embeds **context-engineering, attention-budget, and software-engineering metacognition** (Owner alignment 2026-12-26):
- **Backend architecture first:** Any backend implementation node must depend on a completed architecture design node (module boundaries, data/API contracts, tradeoffs) before coding begins.
- **One independent acceptance-test node:** Every deliverable/implementation chain must end with one clean independent acceptance-test Agent node (`session_mode: "fresh"`, never reusing a producer's `session_slot`, preferring a heterogeneous model family over producers) without stacking redundant verification layers.
- **Precision reject-and-redo loop (`on_fail`):** Connect the acceptance node to each implementation node via `on_fail` edges (`max_retries: 3`). Failed `e2e_cases.json` cases route back strictly to the owning producer node(s) (by `E2eCase.node_id`) carrying full `case fail --evidence` + `audit.md` details, cascading resets to any intermediate `depends_on` nodes between target and verifier, preserving the producer's `session_slot`/worktree, and optionally escalating along `escalate_to` on repeated failure.
- **Session topology discipline:** Reuse one `session_slot` across contiguous module stages and `review_gate`/`on_fail` fix loops; isolate noisy exploration or independent audits on a separate fresh slot; and set `reset_session: true` before context rot or context anxiety degrades quality.

#### Future metacognition direction: experience from user behavioral sequences (Owner direction 2026-12-27, not yet implemented)
- **Primary source:** Future work on Corral workflow metacognition should primarily summarize empirical experience from the **temporal sequence of the user's own behaviors across their agent sessions** (leveraging SeshKit's timestamped cross-runtime session history), rather than relying solely on static hand-authored rules.
- **Focus:** Distill recurring real-world working order, steering/correction triggers, task-decomposition patterns, model/runtime switching habits, and review/verification cadence from actual user action timelines.
- **Governance boundary:** Keep extracted metacognition local, transparent, and explicitly user-controlled, respecting the prohibition on opaque runtime auto-memory (`MEMORY.md` / `autoMemoryEnabled=false`).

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
2. **Session Slots, Context Continuation & Slot-Scoped `git worktree` Isolation:** Target architecture decouples nodes from sessions. The first node on a `session_slot` launches via `corral run create` and persists `session_ref` in `plan_sessions(plan_id, slot_id, session_ref, runtime, model, worktree_path, worktree_branch, busy_node_id)`; subsequent nodes and `on_fail` retries on that slot continue via `corral run submit <session_ref>`. Four invariants apply:
   - *Per-slot mutual exclusion:* nodes sharing a slot execute strictly serially; distinct slots run in parallel.
   - *Slot-scoped & upstream-parallel worktrees:* worktree lifecycle binds to the slot rather than an individual node so reused sessions retain continuous `cwd` and git state until merge/slot completion. Any upstream single-agent wave (e.g., `arch`, excluding `"initiator"`) that feeds two or more incomparable downstream agent nodes (`PlanGraph::has_downstream_parallel_agents`) also runs in an isolated worktree and merges committed outputs into `HEAD` before downstream parallel worktrees branch off, preventing missing uncommitted files or cross-directory merge collisions; purely serial plans and terminal single-node verifiers stay worktree-free.
   - *Git-environment isolation for fixtures & hooks:* corral-planner worktree test fixtures invoke git only through `worktree::git_cmd`, which strips inherited repository-local variables (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`, object/path overrides), and `.githooks/pre-push` clears every variable returned by `git rev-parse --local-env-vars` after `cd` to the repo root before running cargo. Without this, a hook-inherited `GIT_DIR` redirects temporary fixture repos into the real linked worktree's `HEAD` or parent config.
   - *Traceable anchors & reset semantics:* `node_runs` records each node's `run_id` / turn anchor alongside `session_ref`, and `rerun` distinguishes continuing the existing slot from resetting it fresh.
3. **Deterministic Command Gates First:** Runs `acceptance.commands` (build, lint, unit tests) before invoking any LLM audit node; non-zero exit codes immediately feed stderr back to the producer node.
4. **Bounded Retries & Branch Isolation:** `on_fail` loops enforce `max_retries`; exhausted branches mark `blocked` with diagnostics while unrelated parallel branches continue maximizing single-run yield.
5. **Hidden Sessions & Per-Node Progress Receipts:** Child sessions stay hidden from main session lists via Corral's hidden-session contract. As each node/milestone completes (or blocks), the scheduler pushes a concise structured progress receipt back into the initiating session so the user can track progress or steer downstream nodes directly in chat.
6. **Three-Tier Git Merge Conflict Resolution (Initiating-Agent Fusion):**
   1. *Clean merge:* the Rust kernel auto-merges the verified worktree branch and cleans it up.
   2. *Conflict:* never discard edits—preserve the branch and worktree intact, and escalate the conflicted file list plus both nodes' `handoff.md` summaries to the **initiating Planner Agent** (which holds global, user-aligned context) for semantic fusion followed by deterministic build/test gates.
   3. *Unresolved tradeoff or gate failure:* escalate to a HITL `gate` checkpoint for user decision.

### 4.1 Shared Pareto `(Model × Effort)` 8-Axis Capability Matrix

Model selection reads a single Corral-owned shared metadata catalog (reused by both `corral planner` and single-session delegation). It lives as readable local config (`~/.config/corral/model-profiles.json`) seeded from a Pareto-pruned built-in baseline, auto-filtered to locally installed runtimes, and editable directly or via CLI/chat.

Each entry represents a concrete **`(runtime, model, effort)` execution tier** (pruning dominated tiers such as `Opus @ low`, `Fable @ max`, `Astra @ max`, or `DeepSeek @ low`), combining:
- **Hard dimensions (machine-filterable):** `(runtime, model, effort)`, `model_family` (for heterogeneous verification bonus), `cost_tier` (`low | medium | high`), `speed_tier` (`fast | medium | slow`), `escalate_to` (next higher profile on repeated `on_fail` rejection), and live runtime availability.
- **8 orthogonal capability axes (1–5 anchored scale, strictly domain-free):** `architecture`, `reasoning`, `execution`, `aesthetics`, `verification`, `context_multimodal`, `communication`, `cost_efficiency`. `cost_efficiency` uses logarithmic $/task brackets (`5: <$0.60`, `4: $0.60–$2`, `3: $2–$5`, `2: $5–$10`, `1: >$10`) so 10×–15× cost differences are not compressed into a 1-point gap.
- **Sparse domain bonus (`domain_scores`):** Optional domain-specific 1–5 scores (e.g., `3d_graphics`, `game_dev`, `apple_swift`) that remain weight `0` unless explicitly requested by the task.
- **Role routing (`corral planner models rank --role <role> [--domain <d>] [--exclude-family <f>]`):** Applies role **hard gates** (`min_scores` + `avoid_for` disqualifiers) strictly before weighted scoring, adds a heterogeneous-family bonus for independent verification, and optionally incorporates local empirical pass-rate feedback from `PlanStore` (`node_runs`) following the `ACRouter` prior + verifier-feedback pattern.
- **Soft guidance:** Concise `strengths`, `avoid_for`, `preconditions`, and `notes`.

## 5. Embedded Responsive WebView (Mac + iPhone)

Implemented as a modern **Svelte 5 + TypeScript + Vite** bundle (`cli/web/plan/`), reusing `@x0c/tokens` and a **reusable dependency-graph canvas SDK extracted from `~/Codes/Grove/web`** (`@xyflow/system` viewport engine, `src/lib/layout/` (`layout.ts`, `paintLayout.ts`, `measure.ts`, `viewport.svelte.ts`), and `DependencyGraphView.svelte` primitives) so Grove and Corral share one canvas core without duplicating pan/zoom/layout code. **Never opens in an external browser**—embedded directly via `WKWebView` inside **both `CorralMac` and iPhone** (`apple/Shared/`), responsive across desktop widescreen and mobile portrait.

- **Session-Attached Entry:** Any session that invokes `corral planner` automatically gains a quiet attached canvas entry (e.g., pane header / session action); ordinary sessions remain untouched.
- **Read-Only Visualization + Inspector (Owner Ruling 2026-12-23):** The canvas stays **read-only** for global visualization and lightweight execution controls—no drag-and-drop graph editor or bidirectional sync burden. It renders the DAG, role badges, live status dots, deterministic gate results, E2E pass ratios (`3/5`), and a clickable node inspector (`goal`, `inputs`/`outputs`, `e2e_cases.json`, audit findings, jump-to-session). Structural plan/E2E edits happen by talking to the initiating assistant, which updates files via CLI and hot-reloads the canvas.
- **Minimal Execution Controls & Dual-Channel HITL (`gate`):** Toolbar and node inspector expose `Run`, `Abort`, and `Re-run from node`. `gate` checkpoints pause at tangible milestones for human review and support **both** one-click `Approve` / `Reject (with note)` in the canvas and conversational feedback in the initiating chat, unified on the same CLI/RPC commands (`corral planner gate approve|reject`, `planner.gate.approve|reject`).

## 6. Storage Layout & Plugin Integration

- **Plugin package:** `cli/plugins/planner/` (command prefix `corral planner ...`, avoiding collision with Corral's built-in read-only `corral plan continue`) following `PLUGIN_ARCHITECTURE_DESIGN.md` and `agent-friendly-cli`.
- **Readable plan artifacts:** `~/.config/corral/plans/<project_slug>/<plan_id>/` (`spec.md`, `plan.json`, `e2e_cases.json`, `nodes/<node_id>/deliverable.md`, `nodes/<node_id>/handoff.md`, `nodes/<node_id>/audit.md`), with optional `--export` sync to `<repo>/.corral-plan/`. `PlanStore::snapshot` safely inlines local PNG/JPEG/WebP/SVG images referenced in `deliverable.md` (strictly contained in `plan_dir` or `repo_path`, `<= 512 KiB`, max 6 per node) as data URIs so real screenshots render identically on Mac and remote iPhone `WKWebView`s.
- **Execution state:** Lightweight SQLite (WAL) at `~/.config/corral/plans/state.sqlite3` storing `plans` (with single-flight `owner_pid`), `node_runs`, `plan_sessions` (slot bindings), `plan_events` (append-only milestone outbox for completion / HITL gate / blocked push notifications, read strictly `SQLITE_OPEN_READ_ONLY` by the daemon push tick), and `profile_feedback` (`(profile_id, role)` empirical pass/reject counts for `ACRouter`-style calibration).
- **Core CLI surface (agent-facing plumbing):** `corral planner init|update|list|status|run|abort|rerun`, `corral planner gate approve|reject <plan_id> <node_id> [--note "..."] [--run-now]`, `corral planner models list|set|remove|resolve|rank`, and `corral planner case pass|fail <plan_id> <case_id> [--evidence "..."]`.

## 7. Phased Delivery Plan

1. **Phase 1 — Rust Core + Embedded WebView MVP (Mac + iPhone):** `plan.json` & `e2e_cases.json` schemas, Rust `corral planner` plugin CLI & scheduler (`seshctl-core` / `seshkit-core`, native `git worktree` isolation, deterministic shell gates, bounded `on_fail` retries, hidden child sessions, per-node progress receipts to initiating session), extract reusable graph-canvas SDK from `~/Codes/Grove/web` + build responsive read-only Svelte 5 WebView (`cli/web/plan/`), and session-attached `WKWebView` integration in `apple/Shared/` (Mac + iPhone) with `Run / Abort / Re-run` controls.
2. **Phase 2 — Decoupled Execution, HITL & Routing:** `SessionSlot` decoupling (`plan_sessions`, `corral run submit` continuation, slot-scoped worktrees) + Planner context-engineering Skill, dual-channel HITL `gate approve|reject` (CLI + RPC + canvas), shared multi-dimensional model-specialty metadata (§4.1), initiating-agent git merge conflict fusion, fixes for Phase 1 reliability gaps (§7.2), automatic `corral recall` pitfall injection, curated skill bindings, and push notifications on completion/gate/block.
3. **Future Direction — Behavioral-Sequence Workflow Metacognition (Owner note 2026-12-27, unscheduled):** Evolve workflow metacognition primarily by summarizing empirical experience from the temporal sequence of the user's own behaviors across cross-runtime agent sessions (see §2.2).

### 7.1 Verified Implementation Entrypoints (`[FACT]`, updated 2026-12-26)

- **Rust kernel & CLI:** `corral-rs/crates/corral-planner/src/{schema,store,worktree,scheduler,context,cli}.rs`; dispatched via `InternalCommands::PlannerDispatch` in `corral-rs/crates/corral-cli/src/main.rs` and plugin shim `plugins/planner/`. Includes `SessionSlot` continuation (`corral run submit` with `ses_*` managed-session lookup, `--dry-run` → `--if-version` handshake, and `--from-agent none`) + slot-scoped `git worktree` (auto-syncing `main` into reused slot worktrees via `worktree::sync_from_main`, isolating upstream single-agent waves feeding downstream parallel agents via `PlanGraph::has_downstream_parallel_agents` at `schema.rs:312` & `scheduler.rs:243`, preserving worktrees across `on_fail`/HITL retries, and cleaning up on plan completion), PID single-flight lock, three-tier initiator git conflict fusion, dual-channel HITL `gate approve|reject`, `corral run create --effort` passthrough, automatic `corral recall` pitfall injection into node prompts (strictly read-only best-effort against `agent-search-v1.sqlite3`), curated local `SKILL.md` path + description resolution for `node.skills`, and `plan_events` milestone outbox.
- **Shared model-specialty catalog:** `corral-rs/crates/corral-core/src/model_profiles.rs` (`rank_profiles_for_role` at `model_profiles.rs:1035`, `corral planner models list|set|remove|resolve|rank` + `planner.models` RPC): Pareto-pruned `(model × effort)` 8-axis orthogonal capability matrix (log-scaled `cost_efficiency` by $/task), sparse optional `domain_scores`, role hard-gate + weighted ranker, heterogeneous verification bonus (`--exclude-family`), `escalate_to` retry chain, and SQLite `profile_feedback` (`ACRouter`-style empirical calibration).
- **Precision rejection & metacognition linting:** `corral-rs/crates/corral-planner/src/{schema,scheduler,cli}.rs` (`handle_node_failure_with_targets` at `scheduler.rs:1321`, `lint_metacognition` at `schema.rs:345`) supports multi-target `on_fail` routing by failing `E2eCase.node_id` (preserving sibling `passed` nodes), rich `case fail --evidence` + verifier `deliverable.md`/`audit.md` injection into retried producer prompts, intermediate `depends_on` cascade resets across multi-hop rejections, automatic `escalate_to` upgrade on fresh retries, and non-blocking `lint_metacognition()` warnings in `corral planner init|update` (checking backend-architecture-first, isolated verifier slot, and `on_fail` wiring).
- **Push notifications:** `corral-planner` writes completion (`completed`), HITL gate (`waiting`), and blocked/conflict (`aborted`) rows into `plan_events`; `corral-cli/src/dispatch.rs` polls `PlanStore::default_recent_events_readonly` strictly read-only and dispatches via `corral_daemon::push::PushEngine::emit_planner_event` (E2E APNs to iPhone with retry plaintext preservation + desktop `LocalNotificationEvent` to Mac anchored on the initiating session).
- **Remote RPC:** `corral-rs/crates/corral-remote/src/rpc/planner.rs` (`planner.list`, `planner.get` with read-only `ses_*` → `<runtime>:<native_id>` resolution for Apple `Open session`, `planner.models`, `planner.run`, `planner.abort`, `planner.rerun`, `planner.gate.approve`, `planner.gate.reject`, all background-spawned via detached `corral internal planner-dispatch` child processes) + `OFFICIAL_CATALOG` entry in `corral-rs/crates/corral-remote/src/rpc/plugins.rs`.
- **Embedded WebView & SDK:** `web/plan/` (Svelte 5 + TS + Vite consuming `@caozc/grove-dag-canvas` from `~/Codes/Grove/packages/dag-canvas/`) built and synced to `../apple/Shared/Resources/PlanRunner/` (read-only DAG, slot badges, HITL Approve/Request Changes box, `Reset session & re-run`, and `Open session`).
- **Apple Mac + iPhone host:** `../apple/Shared/Core/Models/PlannerModels.swift`, `../apple/Shared/Core/Network/RemoteClient+Planner.swift`, `../apple/Shared/UI/Chat/PlannerWebView.swift` (`corral-plan://` `WKURLSchemeHandler` + `corralPlanner` JS bridge), and session-attached badge + `openPlannerSession` wiring in `../apple/Shared/UI/Chat/SessionDetailView.swift`.

### 7.2 Remaining Known Limits (`[FACT]`, 2026-12-26)

- Canvas updates still rely on 2 s full-snapshot polling (`../apple/Shared/UI/Chat/PlannerWebView.swift:300-306`) rather than delta push events.
- TUI (`corral-tui`) does not yet include an interactive planner canvas view (CLI commands remain usable from any terminal).

## 8. References

- Anthropic Engineering, *Effective context engineering for AI agents*: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- Anthropic Engineering, *Effective harnesses for long-running agents* (Nov 26, 2025): https://www.anthropic.com/research/effective-harnesses-for-long-running-agents
- Anthropic Engineering, *Harness design for long-running application development* (Mar 24, 2026): https://www.anthropic.com/research/harness-design-long-running-apps
- *RouteMatrix: Do Routers Adapt to Different Model Pools in Agentic Coding?* (arXiv:2612.09311, Dec 2026): https://arxiv.org/pdf/2612.09311
- *Agent-as-a-Router (ACRouter)* (prior + verifier-feedback memory loop): https://dimensionstp.github.io/study-concept/agent_as_a_router
- Corral retired workflow post-mortem & Skill-style capability index: [CORRAL_WORKFLOW_DESIGN.md](CORRAL_WORKFLOW_DESIGN.md) §0
- Corral plugin contract: [PLUGIN_ARCHITECTURE_DESIGN.md](PLUGIN_ARCHITECTURE_DESIGN.md)
- Corral delegation & `SeshCtl` boundary: [AGENT_SESSION_DELEGATION_DESIGN.md](AGENT_SESSION_DELEGATION_DESIGN.md)
