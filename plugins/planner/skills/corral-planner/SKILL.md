---
name: corral-planner
description: Create, update, and run upfront ATDD/TDD plans and critical-path task dependency DAGs with context-isolated execution via `corral planner`.
---
# Corral Planner

Use `corral planner` when starting or steering a complex, multi-module engineering task:

1. Author high-level `spec.md`, `plan.json` (6–18 deliverable-oriented nodes with free-form specialist `role`, `depends_on` / `on_fail` edges), and Anthropic-style structured `e2e_cases.json` (all `"passes": false`).
2. Persist via `corral planner init --plan-file plan.json --spec-file spec.md --cases-file e2e_cases.json --compact` (or `update` after user feedback).
3. Start execution via `corral planner run <plan_id> --compact` (or let the user click Run in Corral's embedded Plan canvas).
4. Independent verification/audit nodes flip verified E2E cases via `corral planner case pass <plan_id> <case_id> --evidence "..."`.
