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
  console.info('[corral-plan-web] bridge action:', payload);
}

export const DEMO_SNAPSHOT: PlanSnapshot = {
  summary: {
    plan_id: 'plan-corral-demo',
    project_slug: 'corral',
    title: 'Corral Plan Runner — Phase 2',
    repo_path: '~/Codes/Corral',
    initiator_session_ref: 'pi:demo',
    status: 'blocked',
    plan_dir: '~/.config/corral/plans/corral/plan-corral-demo',
    updated_at: new Date().toISOString(),
  },
  spec_md: '# Corral Plan Runner\nSession slots, HITL gates, model specialties, and conflict fusion.',
  graph: {
    plan_id: 'plan-corral-demo',
    title: 'Corral Plan Runner — Phase 2',
    repo_path: '~/Codes/Corral',
    initiator_session_ref: 'pi:demo',
    nodes: [
      {
        id: 'arch',
        title: 'Architecture & Contracts',
        kind: 'agent',
        role: 'architect',
        goal: 'Define session slots, HITL gates, and shared model-specialty metadata.',
        inputs: ['AGENTS.md'],
        outputs: ['spec.md', 'plan.json'],
        acceptance: { commands: ['cargo check -p corral-planner'], case_ids: [] },
        skills: [],
        session_mode: 'slot',
        session_slot: 'initiator',
      },
      {
        id: 'backend-core',
        title: 'Rust Scheduler & Slots',
        kind: 'agent',
        role: 'backend-engineer',
        goal: 'Implement slot-scoped worktrees, session continuation, and conflict fusion.',
        inputs: ['spec.md'],
        outputs: ['crates/corral-planner'],
        acceptance: { commands: ['cargo test -p corral-planner'], case_ids: ['e2e-02'] },
        skills: [],
        target: { capability_hint: 'backend rust implementation' },
        session_mode: 'slot',
        session_slot: 'backend-dev',
      },
      {
        id: 'backend-tests',
        title: 'Unit & Integration Tests',
        kind: 'agent',
        role: 'backend-engineer',
        goal: 'Add regression coverage reusing the backend-dev session context.',
        inputs: ['crates/corral-planner'],
        outputs: ['crates/corral-planner/src/lib.rs'],
        acceptance: { commands: ['cargo test -p corral-planner'], case_ids: [] },
        skills: [],
        session_mode: 'slot',
        session_slot: 'backend-dev',
      },
      {
        id: 'design-gate',
        title: 'Review UI & Flow',
        kind: 'gate',
        role: 'owner',
        goal: 'Inspect the slot pills and HITL approval panel before final E2E audit.',
        inputs: ['cli/web/plan/dist/index.html'],
        outputs: [],
        acceptance: { commands: [], case_ids: [] },
        skills: [],
      },
      {
        id: 'e2e-audit',
        title: 'Independent E2E Audit',
        kind: 'agent',
        role: 'evaluator',
        goal: 'Verify every e2e_cases.json entry in a fresh isolated session.',
        inputs: ['e2e_cases.json', 'cli/web/plan/dist/index.html'],
        outputs: ['nodes/e2e-audit/audit.md'],
        acceptance: { commands: [], case_ids: ['e2e-01', 'e2e-02'] },
        skills: ['frontend-e2e', 'macos-swift-e2e'],
        target: { capability_hint: 'code-review audit' },
        session_mode: 'fresh',
      },
    ],
    edges: [
      { from: 'arch', to: 'backend-core', kind: 'depends_on' },
      { from: 'backend-core', to: 'backend-tests', kind: 'depends_on' },
      { from: 'backend-tests', to: 'design-gate', kind: 'depends_on' },
      { from: 'design-gate', to: 'e2e-audit', kind: 'depends_on' },
      { from: 'design-gate', to: 'backend-core', kind: 'on_fail', max_retries: 3 },
    ],
  },
  e2e_cases: [
    {
      id: 'e2e-01',
      node_id: 'e2e-audit',
      category: 'functional',
      description: 'Embedded WebView shows session slots, HITL gate controls, and E2E counts on Mac & iPhone',
      steps: [
        'Open a session with an attached plan in Corral',
        'Toggle the Plan canvas view',
        'Select a waiting gate node and verify Approve / Request Changes actions appear',
      ],
      passes: false,
    },
    {
      id: 'e2e-02',
      node_id: 'backend-core',
      category: 'functional',
      description: 'Nodes sharing a session_slot reuse the same session and serialize cleanly',
      steps: [
        'Run a plan with two nodes bound to backend-dev',
        'Verify the first calls run create and the second calls run submit',
      ],
      passes: true,
      last_evidence: 'cargo test -p corral-planner passed',
    },
  ],
  node_runs: {
    arch: { node_id: 'arch', status: 'passed', retry_count: 0, session_ref: 'pi:demo', run_id: 'run_01', updated_at: new Date().toISOString() },
    'backend-core': { node_id: 'backend-core', status: 'passed', retry_count: 0, session_ref: 'pi:backend1', run_id: 'run_02', updated_at: new Date().toISOString() },
    'backend-tests': { node_id: 'backend-tests', status: 'passed', retry_count: 0, session_ref: 'pi:backend1', run_id: 'run_03', updated_at: new Date().toISOString() },
    'design-gate': { node_id: 'design-gate', status: 'blocked', retry_count: 0, last_error: 'Waiting for human gate approval', updated_at: new Date().toISOString() },
    'e2e-audit': { node_id: 'e2e-audit', status: 'pending', retry_count: 0, updated_at: new Date().toISOString() },
  },
  node_artifacts: {},
  plan_sessions: {
    'backend-dev': {
      plan_id: 'plan-corral-demo',
      slot_id: 'backend-dev',
      session_ref: 'pi:backend1',
      runtime: 'pi',
      updated_at: new Date().toISOString(),
    },
  },
};
