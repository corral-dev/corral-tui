export type NodeKind = 'agent' | 'shell' | 'gate';
export type SessionMode = 'fresh' | 'slot';
export type RunStatus = 'draft' | 'running' | 'completed' | 'blocked' | 'aborted';
export type NodeStatus =
  | 'pending'
  | 'running'
  | 'ci_gate'
  | 'awaiting_review'
  | 'passed'
  | 'failed'
  | 'blocked';

export interface NodeAcceptance {
  commands: string[];
  case_ids: string[];
}

export interface NodeTarget {
  runtime?: string;
  model?: string;
  effort?: string;
  capability_hint?: string;
}

export interface PlanNode {
  id: string;
  title: string;
  kind: NodeKind;
  role: string;
  goal: string;
  inputs: string[];
  outputs: string[];
  acceptance: NodeAcceptance;
  skills: string[];
  target?: NodeTarget;
  session_mode?: SessionMode;
  session_slot?: string;
  reset_session?: boolean;
  review_gate?: boolean;
}

export interface PlanEdge {
  from: string;
  to: string;
  kind: 'depends_on' | 'on_fail';
  max_retries?: number;
}

export interface PlanGraph {
  plan_id: string;
  title: string;
  repo_path: string;
  initiator_session_ref?: string;
  nodes: PlanNode[];
  edges: PlanEdge[];
}

export interface E2eCase {
  id: string;
  node_id: string;
  category: string;
  description: string;
  steps: string[];
  passes: boolean;
  last_evidence?: string;
}

export interface NodeRunRecord {
  node_id: string;
  status: NodeStatus;
  retry_count: number;
  session_ref?: string;
  run_id?: string;
  worktree_path?: string;
  last_error?: string;
  gate_note?: string;
  updated_at: string;
}

export interface PlanSessionRecord {
  plan_id: string;
  slot_id: string;
  session_ref?: string;
  runtime?: string;
  model?: string;
  worktree_path?: string;
  worktree_branch?: string;
  busy_node_id?: string;
  updated_at: string;
}

export interface NodeArtifacts {
  deliverable_md?: string;
  handoff_md?: string;
  audit_md?: string;
}

export interface PlanSnapshot {
  summary: {
    plan_id: string;
    project_slug: string;
    title: string;
    repo_path: string;
    initiator_session_ref?: string;
    status: RunStatus;
    plan_dir: string;
    updated_at: string;
  };
  graph: PlanGraph;
  spec_md: string;
  e2e_cases: E2eCase[];
  node_runs: Record<string, NodeRunRecord>;
  node_artifacts: Record<string, NodeArtifacts>;
  plan_sessions?: Record<string, PlanSessionRecord>;
}

export type BridgeAction =
  | { action: 'ready' }
  | { action: 'run'; plan_id: string }
  | { action: 'abort'; plan_id: string }
  | { action: 'rerun'; plan_id: string; node_id: string; reset_session?: boolean }
  | { action: 'gate_approve'; plan_id: string; node_id: string; note?: string }
  | { action: 'gate_reject'; plan_id: string; node_id: string; note: string }
  | { action: 'open_session'; session_ref: string };
