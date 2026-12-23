---
name: corral-planner
description: Create, update, and run upfront ATDD/TDD plans and critical-path task dependency DAGs with attention-budget session slots, HITL gates, model-specialty routing, and conflict fusion via `corral planner`.
---
# Corral Planner

Use `corral planner` when starting or steering multi-step engineering work (small 3–5 node delivery chains or larger 10+ node builds).

## 1. Check Available Model Specialties First
Before assigning `target` on nodes, inspect locally installed profiles via:
```bash
corral planner models list --compact
```
Match each node's nature using hard dimensions (`cost_tier`, `speed_tier`, availability) and soft dimensions (`strengths`, `avoid_for`, `preconditions`). Never route open-ended UI/aesthetic work to profiles listing `ui-design`/`aesthetics` in `avoid_for`; specify explicit `runtime`/`model` only when needed or use `capability_hint`.

## 2. Context-Engineering & Attention-Budget Rules (Session Slots)
Decouple nodes from sessions using `session_mode` (`"fresh" | "slot"`), `session_slot`, and `reset_session`:
- **Reuse a named `session_slot`** (e.g., `"backend-dev"`, `"frontend-dev"`) across contiguous module stages and `on_fail` fix loops so the worker keeps prior file reads, design intent, and edits instead of cold-starting.
- **Bind `"initiator"`** only when a node genuinely benefits from the planning conversation's full global context.
- **Use `"fresh"` (isolated)** for noisy exploration, log-heavy investigation (returning only distilled summaries), and **independent verification / audit** so reviewers never grade their own work.
- **Set `reset_session: true`** when switching domains or before context bloat/anxiety degrades attention quality.

## 3. Author, Run & Steer
1. Write `spec.md`, `plan.json` (deliverable-oriented nodes, free-form `role`, `depends_on` / `on_fail` edges, optional `session_slot`, and `kind: "gate"` HITL checkpoints at tangible review milestones), and `e2e_cases.json` (all `"passes": false`).
2. Persist via `corral planner init --plan-file plan.json --spec-file spec.md --cases-file e2e_cases.json --compact` (or `update` after user feedback — edits apply to upcoming `pending` nodes).
3. Run via `corral planner run <plan_id> --compact` (or let the user click **Run** in Corral's read-only Plan canvas).
4. **HITL `gate` nodes:** Approve or reject from chat to stay unified with the canvas buttons:
   - `corral planner gate approve <plan_id> <node_id> [--note "..."] --run-now --compact`
   - `corral planner gate reject <plan_id> <node_id> --note "<feedback>" --run-now --compact` (preserves producer `session_slot`).
5. **Parallel git merge conflicts:** The kernel preserves the branch and worktree intact and submits a fusion prompt to the initiating session with conflicted files and node handoffs. Resolve semantically with global project intent, commit, verify tests, or escalate tradeoffs to a HITL `gate`.
6. Independent verification/audit nodes flip E2E cases via `corral planner case pass <plan_id> <case_id> --evidence "..."`.
