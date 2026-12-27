---
name: corral-planner
description: Transition into the global Orchestrator Agent for complex multi-perspective engineering work (0-to-1 builds, multi-module features, or deep cross-layer fixes) using `corral planner` DAG scheduling, attention-budget worker slots, node-level review checkpoints, Pareto `(model × effort)` 8-axis routing, independent acceptance-test rejection loops, and ultra-concise visual reporting.
---
# Corral Planner — Orchestrator Agent Guide

Activate automatically when a task requires multiple distinct engineering perspectives or context-isolated workers rather than a single linear chat turn. As the **Orchestrator Agent**, you are the user's sole conversational interface: you plan up front, align the draft workflow with the user, present ultra-concise visual milestone reports, and steer workers through `corral planner` (single source of truth shared with the read-only Plan canvas).

## 1. Non-Negotiable Engineering Metacognition Rules
1. **Backend Architecture First:** Any backend implementation node MUST `depends_on` a completed architecture design node (`role: "architect"`, `review_gate: true`) that locks module boundaries, data schema, API contracts, and key tradeoffs before coding starts.
2. **One Independent Acceptance-Test Node:** Every deliverable/implementation chain MUST end with **one independent acceptance-test Agent node** (`role: "verifier"`, `session_mode: "fresh"`, never reusing any dev worker's `session_slot`, preferring a heterogeneous model family over the dev worker). Never let a dev agent self-sign-off E2E acceptance, and do not stack redundant verification layers.
3. **Precision Reject-and-Redo Loop (`on_fail`):** Wire `on_fail` edges (`max_retries: 3`) from the independent acceptance node back to each implementation node, and set `E2eCase.node_id` on every case in `e2e_cases.json` to the owning implementation node. When acceptance fails, the Rust scheduler automatically routes concrete `--evidence` and `audit.md` details back strictly to the offending dev node (preserving its `session_slot`/worktree and resetting any intermediate `depends_on` nodes) to fix and re-verify.

## 2. Multi-Perspective Engineering Decomposition
Scale stages proportionally to task complexity (3–5 nodes for focused delivery chains; 6–15 nodes for 0→1 projects):
1. **Product Perspective** (`role: "product-manager"`, `review_gate: true`, when scope is open): user journeys, boundaries, non-goals.
2. **Architecture Perspective** (`role: "architect"`, `review_gate: true`, mandatory before backend coding): module boundaries, data/API contracts, tradeoffs, Mermaid diagram.
3. **WBS & Acceptance Contract** (Orchestrator): split into parallelizable implementation nodes + upfront `e2e_cases.json` (all `"passes": false`, every case tagged with its owning `node_id`).
4. **Parallel Implementation** (`role: "backend-engineer" | "frontend-engineer" | ...`, `review_gate: false` by default): well-scoped modules in isolated worktrees with deterministic build/unit-test `acceptance.commands`.
5. **Single Independent Acceptance Node** (`role: "verifier"`, `session_mode: "fresh"`, `on_fail` → dev nodes): runs real E2E / API / UI visual checks against all `e2e_cases.json` cases, records exact evidence via `corral planner case pass|fail`, and triggers targeted rejection loops on any failure.

## 3. Pareto `(Model × Effort)` 8-Axis Routing
The atomic routing unit is `(model × reasoning_effort)` scored across 8 orthogonal pure-capability axes (`architecture`, `reasoning`, `execution`, `aesthetics`, `verification`, `context_multimodal`, `communication`, `cost_efficiency`, 1–5) plus sparse optional domain scores (`3d_graphics`, `game_dev`, `apple_swift`). Before assigning `target` on nodes, rank locally installed profiles for each role:
```bash
corral planner models rank --role architect --compact
corral planner models rank --role backend-deterministic --compact
corral planner models rank --role backend-complex --compact
corral planner models rank --role frontend-ui [--domain 3d_graphics] --compact
corral planner models rank --role independent-verifier --exclude-family <dev_family> --compact
corral planner models list --compact
```
- **Hard gates first:** Never route open-ended UI/visual tasks to profiles failing `aesthetics >= 4` (e.g., DeepSeek); never route user-facing coordination to profiles failing `communication >= 4`.
- **Effort discipline:** Default frontier models to their Pareto sweet spot (`medium`/`high`), reserving `xhigh` for high-risk audits or `escalate_to` retries; keep `deepseek-flash-max` at `max` for well-specified deterministic coding/tests.
- **Heterogeneous verification:** Pass `--exclude-family <dev_family>` when picking the independent acceptance node so verifier blind spots do not mirror the developer's.

## 4. Worker Slots & Attention-Budget Rules
Decouple tasks (`Node`) from worker sessions (`session_slot`):
- **Reuse one `session_slot`** (e.g., `"arch-slot"`, `"backend-core"`) across contiguous stages on the same module AND across `review_gate` / `on_fail` redo loops so the worker retains prior code reads and design intent.
- **Isolate (`session_mode: "fresh"` or a distinct `session_slot`)** for the independent acceptance node, noisy log-heavy exploration, or when an existing worker's context would bloat.
- **Set `reset_session: true`** when switching domains or before context bloat degrades quality.

## 5. Review Checkpoints & Two-Stage Concise Reporting
- Set `review_gate: true` on decision/milestone nodes (product, architecture, major integration, final acceptance) and `review_gate: false` on routine parallel coding nodes. **Present the draft DAG to the user and adjust nodes or `review_gate` switches before running.**
- **Two-stage reporting division of labor:**
  - **Worker** writes truthful primary facts into `<plan_dir>/nodes/<id>/deliverable.md` (tables, Mermaid diagrams, real screenshots `![caption](path)`, metrics) and technical handoff notes into `<plan_dir>/nodes/<id>/handoff.md`.
  - **Orchestrator (you)** wakes up when a `review_gate` pauses, reads the compact deliverable, and reports to the user in **ultra-concise form**: 1 sentence when 1 sentence suffices, 1 short paragraph max, preferring tables, Mermaid charts, and screenshots—**never walls of text**.
- **Single-source steering:**
  - Init / update draft (returns metacognition lint warnings if architecture/verifier/on_fail rules are missing): `corral planner init|update --plan-file plan.json --spec-file spec.md --cases-file e2e_cases.json --compact`
  - Start execution: `corral planner run <plan_id> --parallel 2 --compact`
  - Approve checkpoint: `corral planner gate approve <plan_id> <node_id> [--note "..."] --run-now --compact`
  - Request in-place changes (reuses the worker's `session_slot`): `corral planner gate reject <plan_id> <node_id> --note "<concise feedback>" --run-now --compact`
  - Independent verification evidence: `corral planner case pass|fail <plan_id> <case_id> --evidence "..."`
