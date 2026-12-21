import type { BridgeAction, PlanSnapshot } from './types';

declare global {
  interface Window {
    webkit?: {
      messageHandlers?: {
        corralPlanner?: {
          postMessage: (payload: BridgeAction) => void;
        };
      };
    };
    __corralPlannerReceive?: (snapshot: PlanSnapshot) => void;
  }
}

export function postBridgeAction(payload: BridgeAction): void {
  const handler = window.webkit?.messageHandlers?.corralPlanner;
  if (handler) {
    handler.postMessage(payload);
    return;
  }
  // Dev / standalone preview fallback
  console.info('[corral-plan-web] bridge action:', payload);
}

export const DEMO_SNAPSHOT: PlanSnapshot = {
  summary: {
    plan_id: 'plan-corral-demo',
    project_slug: 'corral',
    title: 'Corral Plan Runner — Phase 1',
    repo_path: '~/Codes/Corral',
    initiator_session_ref: 'pi:demo',
    status: 'draft',
    plan_dir: '~/.config/corral/plans/corral/plan-corral-demo',
    updated_at: new Date().toISOString(),
  },
  spec_md: '# Corral Plan Runner\nATDD/TDD + Critical-Path DAG execution.',
  graph: {
    plan_id: 'plan-corral-demo',
    title: 'Corral Plan Runner — Phase 1',
    repo_path: '~/Codes/Corral',
    initiator_session_ref: 'pi:demo',
    nodes: [
      {
        id: 'arch',
        title: 'Architecture & Contracts',
        kind: 'agent',
        role: 'architect',
        goal: 'Define plan.json, e2e_cases.json, and Rust crate boundaries.',
        inputs: ['AGENTS.md'],
        outputs: ['spec.md', 'plan.json'],
        acceptance: { commands: ['cargo check -p corral-planner'], case_ids: [] },
        skills: [],
      },
      {
        id: 'canvas-sdk',
        title: 'Grove Canvas SDK & WebView',
        kind: 'agent',
        role: 'ui-designer',
        goal: 'Extract reusable DAG canvas SDK from Grove and build responsive Svelte 5 WebView.',
        inputs: ['spec.md'],
        outputs: ['cli/web/plan/dist/index.html'],
        acceptance: { commands: ['npm run build'], case_ids: ['e2e-01'] },
        skills: ['ui-prototyper'],
      },
      {
        id: 'rust-kernel',
        title: 'Rust Scheduler & Worktree',
        kind: 'agent',
        role: 'backend-engineer',
        goal: 'Implement DAG runner, SQLite WAL state, git worktree isolation, and CLI.',
        inputs: ['spec.md'],
        outputs: ['crates/corral-planner'],
        acceptance: { commands: ['cargo test -p corral-planner'], case_ids: ['e2e-02'] },
        skills: [],
      },
      {
        id: 'e2e-audit',
        title: 'Independent E2E Audit',
        kind: 'agent',
        role: 'evaluator',
        goal: 'Verify every e2e_cases.json entry end-to-end on real Mac & iPhone builds.',
        inputs: ['e2e_cases.json', 'cli/web/plan/dist/index.html'],
        outputs: ['nodes/e2e-audit/audit.md'],
        acceptance: { commands: [], case_ids: ['e2e-01', 'e2e-02'] },
        skills: ['frontend-e2e', 'macos-swift-e2e'],
      },
    ],
    edges: [
      { from: 'arch', to: 'canvas-sdk', kind: 'depends_on' },
      { from: 'arch', to: 'rust-kernel', kind: 'depends_on' },
      { from: 'canvas-sdk', to: 'e2e-audit', kind: 'depends_on' },
      { from: 'rust-kernel', to: 'e2e-audit', kind: 'depends_on' },
      { from: 'e2e-audit', to: 'canvas-sdk', kind: 'on_fail', max_retries: 3 },
    ],
  },
  e2e_cases: [
    {
      id: 'e2e-01',
      node_id: 'canvas-sdk',
      category: 'functional',
      description: 'Embedded WebView renders DAG layers, role badges, and E2E counts cleanly on Mac & iPhone',
      steps: [
        'Open a session with an attached plan in Corral',
        'Toggle the Plan canvas view',
        'Verify all nodes and edges render without overlap',
        'Tap a node and verify goal and E2E steps appear in the inspector',
      ],
      passes: false,
    },
    {
      id: 'e2e-02',
      node_id: 'rust-kernel',
      category: 'functional',
      description: 'Rust scheduler runs DAG nodes in topological order and enforces bounded on_fail retries',
      steps: [
        'Initialize a multi-node plan via corral planner init',
        'Execute corral planner run',
        'Verify upstream nodes complete before downstream nodes unlock',
        'Verify failed audit node routes back up to max_retries then blocks',
      ],
      passes: true,
      last_evidence: 'cargo test -p corral-planner passed 3/3',
    },
  ],
  node_runs: {
    arch: { node_id: 'arch', status: 'passed', retry_count: 0, updated_at: new Date().toISOString() },
    'canvas-sdk': { node_id: 'canvas-sdk', status: 'running', retry_count: 0, updated_at: new Date().toISOString() },
    'rust-kernel': { node_id: 'rust-kernel', status: 'passed', retry_count: 0, updated_at: new Date().toISOString() },
    'e2e-audit': { node_id: 'e2e-audit', status: 'pending', retry_count: 0, updated_at: new Date().toISOString() },
  },
  node_artifacts: {},
};
