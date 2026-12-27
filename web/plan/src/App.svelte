<script lang="ts">
  import { onMount } from 'svelte';
  import { DagCanvas, type PositionedNode } from '@caozc/grove-dag-canvas';
  import { DEMO_SNAPSHOT, postBridgeAction } from './bridge';
  import DeliverableView from './DeliverableView.svelte';
  import type { E2eCase, NodeStatus, PlanNode, PlanSnapshot } from './types';

  let snapshot = $state<PlanSnapshot>(DEMO_SNAPSHOT);
  let selectedNodeId = $state<string | null>(null);
  let isCompact = $state(false);
  let gateFeedback = $state('');
  let gateValidationError = $state<string | null>(null);

  const nodes = $derived(snapshot.graph.nodes);
  const edges = $derived(snapshot.graph.edges);
  const direction = $derived<'LR' | 'TB'>(isCompact ? 'TB' : 'LR');

  const selectedNode = $derived(
    selectedNodeId ? nodes.find((n) => n.id === selectedNodeId) ?? null : null,
  );
  const selectedRun = $derived(
    selectedNodeId ? snapshot.node_runs[selectedNodeId] ?? null : null,
  );
  const selectedArtifacts = $derived(
    selectedNodeId ? snapshot.node_artifacts[selectedNodeId] ?? null : null,
  );
  const selectedCases = $derived(
    selectedNode ? casesForNode(selectedNode) : [],
  );

  const totalPassedNodes = $derived(
    nodes.filter((n) => statusOf(n.id) === 'passed').length,
  );
  const totalPassedCases = $derived(
    snapshot.e2e_cases.filter((c) => c.passes).length,
  );
  const isRunning = $derived(snapshot.summary.status === 'running');
  const hasWaitingReview = $derived(
    nodes.some(
      (n) =>
        statusOf(n.id) === 'awaiting_review' ||
        (n.kind === 'gate' && statusOf(n.id) === 'blocked'),
    ),
  );
  const hasRealBlock = $derived(
    nodes.some(
      (n) =>
        statusOf(n.id) === 'failed' ||
        (statusOf(n.id) === 'blocked' && n.kind !== 'gate'),
    ),
  );
  const headerStatusClass = $derived(
    snapshot.summary.status === 'blocked' && hasWaitingReview && !hasRealBlock
      ? 'awaiting_review'
      : snapshot.summary.status,
  );
  const headerStatusLabel = $derived(
    headerStatusClass === 'awaiting_review'
      ? 'awaiting review'
      : snapshot.summary.status,
  );
  const isWaitingGate = $derived(
    selectedNode != null &&
      (statusOf(selectedNode.id) === 'awaiting_review' ||
        (selectedNode.kind === 'gate' && statusOf(selectedNode.id) === 'blocked')),
  );
  const selectedSlotRecord = $derived(
    selectedNode?.session_slot
      ? snapshot.plan_sessions?.[selectedNode.session_slot] ?? null
      : null,
  );
  const resolvedSessionRef = $derived(
    selectedRun?.session_ref ?? selectedSlotRecord?.session_ref ?? null,
  );

  function statusOf(nodeId: string): NodeStatus {
    return snapshot.node_runs[nodeId]?.status ?? 'pending';
  }

  function casesForNode(node: PlanNode): E2eCase[] {
    const bound = new Set(node.acceptance.case_ids);
    return snapshot.e2e_cases.filter((c) => c.node_id === node.id || bound.has(c.id));
  }

  function caseRatio(node: PlanNode): string | null {
    const list = casesForNode(node);
    if (list.length === 0) return null;
    const passed = list.filter((c) => c.passes).length;
    return `${passed}/${list.length} E2E`;
  }

  function triggerRun() {
    postBridgeAction({ action: 'run', plan_id: snapshot.summary.plan_id });
  }

  function triggerAbort() {
    postBridgeAction({ action: 'abort', plan_id: snapshot.summary.plan_id });
  }

  function triggerRerun(nodeId: string, resetSession = false) {
    postBridgeAction({
      action: 'rerun',
      plan_id: snapshot.summary.plan_id,
      node_id: nodeId,
      ...(resetSession ? { reset_session: true } : {}),
    });
  }

  function triggerGateApprove(nodeId: string) {
    gateValidationError = null;
    const note = gateFeedback.trim();
    postBridgeAction({
      action: 'gate_approve',
      plan_id: snapshot.summary.plan_id,
      node_id: nodeId,
      ...(note ? { note } : {}),
    });
    gateFeedback = '';
  }

  function triggerGateReject(nodeId: string) {
    const note = gateFeedback.trim();
    if (!note) {
      gateValidationError = 'Please add brief feedback before requesting changes.';
      return;
    }
    gateValidationError = null;
    postBridgeAction({
      action: 'gate_reject',
      plan_id: snapshot.summary.plan_id,
      node_id: nodeId,
      note,
    });
    gateFeedback = '';
  }

  function selectNode(id: string | null) {
    selectedNodeId = id;
    gateValidationError = null;
  }

  onMount(() => {
    const mq = window.matchMedia('(max-width: 760px)');
    const sync = () => {
      isCompact = mq.matches;
    };
    sync();
    mq.addEventListener('change', sync);

    window.__corralPlannerReceive = (next: PlanSnapshot) => {
      snapshot = next;
    };
    postBridgeAction({ action: 'ready' });

    return () => {
      mq.removeEventListener('change', sync);
      delete window.__corralPlannerReceive;
    };
  });
</script>

<div class="shell" class:compact={isCompact}>
  <header class="topbar">
    <div class="title-group">
      <span class={`status-pill status-${headerStatusClass}`}>{headerStatusLabel}</span>
      <h1>{snapshot.summary.title}</h1>
      <span class="meta">
        {totalPassedNodes}/{nodes.length} nodes · {totalPassedCases}/{snapshot.e2e_cases.length} E2E
      </span>
    </div>
    <div class="actions">
      {#if isRunning}
        <button type="button" class="btn btn-danger" onclick={triggerAbort}>Abort</button>
      {:else}
        <button type="button" class="btn btn-primary" onclick={triggerRun}>Run</button>
      {/if}
    </div>
  </header>

  <main class="workspace">
    <section class="canvas-pane">
      <DagCanvas
        {nodes}
        {edges}
        {selectedNodeId}
        {direction}
        nodeWidth={isCompact ? 210 : 232}
        nodeHeight={88}
        rankGap={isCompact ? 64 : 84}
        nodeGap={28}
        graphKey={snapshot.summary.plan_id}
        onSelectNode={selectNode}
      >
        {#snippet nodeCard(item: PositionedNode<PlanNode>, selected: boolean)}
          {@const node = item.node}
          {@const st = statusOf(node.id)}
          {@const ratio = caseRatio(node)}
          <div class={`node-card st-${st}`} class:selected>
            <div class="node-head">
              <span class={`dot dot-${st}`} aria-hidden="true"></span>
              <span class="role">{node.role || node.kind}</span>
              {#if st === 'awaiting_review' || node.review_gate}
                <span class="review-badge" class:waiting={st === 'awaiting_review'}>
                  {st === 'awaiting_review' ? 'REVIEW NOW' : 'REVIEW'}
                </span>
              {/if}
              {#if ratio}
                <span class="e2e-badge">{ratio}</span>
              {/if}
            </div>
            <div class="node-title">{node.title}</div>
            <div class="node-foot">
              {#if node.session_slot}
                <span class="slot-pill">slot: {node.session_slot}</span>
              {/if}
              {#if node.target?.runtime || node.target?.model || node.target?.capability_hint}
                <span class="node-target">
                  {[node.target?.runtime, node.target?.model].filter(Boolean).join(' · ') ||
                    node.target?.capability_hint}
                </span>
              {/if}
            </div>
          </div>
        {/snippet}
      </DagCanvas>
    </section>

    {#if selectedNode}
      <aside class="inspector" aria-label="Node details">
        <div class="inspector-head">
          <div>
            <div class="inspector-role">{selectedNode.role || selectedNode.kind} · {statusOf(selectedNode.id)}</div>
            <h2>{selectedNode.title}</h2>
          </div>
          <button type="button" class="close-btn" onclick={() => (selectedNodeId = null)} aria-label="Close">×</button>
        </div>

        <div class="inspector-actions">
          <button type="button" class="btn btn-secondary" onclick={() => triggerRerun(selectedNode.id)}>
            Re-run from node
          </button>
          {#if selectedNode.session_slot && selectedNode.session_slot !== 'initiator'}
            <button
              type="button"
              class="btn btn-secondary"
              onclick={() => triggerRerun(selectedNode.id, true)}
            >
              Reset session & re-run
            </button>
          {/if}
          {#if resolvedSessionRef}
            <button
              type="button"
              class="btn btn-secondary"
              onclick={() => postBridgeAction({ action: 'open_session', session_ref: resolvedSessionRef })}
            >
              Open session
            </button>
          {/if}
        </div>

        {#if isWaitingGate}
          <div class="section gate-box">
            <h3>Human Review Checkpoint</h3>
            <textarea
              class="gate-input"
              rows="3"
              placeholder="Optional note when approving, or required feedback when requesting changes…"
              bind:value={gateFeedback}
            ></textarea>
            {#if gateValidationError}
              <div class="gate-error">{gateValidationError}</div>
            {/if}
            <div class="gate-actions">
              <button
                type="button"
                class="btn btn-primary"
                onclick={() => triggerGateApprove(selectedNode.id)}
              >
                Approve
              </button>
              <button
                type="button"
                class="btn btn-danger"
                onclick={() => triggerGateReject(selectedNode.id)}
              >
                Request Changes
              </button>
            </div>
          </div>
        {/if}

        {#if selectedArtifacts?.deliverable_md}
          <div class="section deliverable-card">
            <h3>Deliverable Report</h3>
            <DeliverableView markdown={selectedArtifacts.deliverable_md} />
          </div>
        {/if}

        {#if selectedNode.session_slot || resolvedSessionRef || selectedRun?.run_id}
          <div class="section">
            <h3>Session</h3>
            <div class="session-meta">
              {#if selectedNode.session_slot}
                <div><span class="meta-label">Slot:</span> <code>{selectedNode.session_slot}</code></div>
              {/if}
              {#if resolvedSessionRef}
                <div><span class="meta-label">Session:</span> <code>{resolvedSessionRef}</code></div>
              {/if}
              {#if selectedRun?.run_id}
                <div><span class="meta-label">Run:</span> <code>{selectedRun.run_id}</code></div>
              {/if}
            </div>
          </div>
        {/if}

        {#if selectedRun?.gate_note}
          <div class="section">
            <h3>Gate Note</h3>
            <p class="goal-text">{selectedRun.gate_note}</p>
          </div>
        {/if}

        <div class="section">
          <h3>Goal</h3>
          <p class="goal-text">{selectedNode.goal}</p>
        </div>

        {#if selectedNode.inputs.length > 0 || selectedNode.outputs.length > 0}
          <div class="section io-grid">
            {#if selectedNode.inputs.length > 0}
              <div>
                <h3>Inputs</h3>
                <ul>
                  {#each selectedNode.inputs as item}
                    <li><code>{item}</code></li>
                  {/each}
                </ul>
              </div>
            {/if}
            {#if selectedNode.outputs.length > 0}
              <div>
                <h3>Outputs</h3>
                <ul>
                  {#each selectedNode.outputs as item}
                    <li><code>{item}</code></li>
                  {/each}
                </ul>
              </div>
            {/if}
          </div>
        {/if}

        {#if selectedNode.acceptance.commands.length > 0}
          <div class="section">
            <h3>Deterministic Gates</h3>
            <ul class="cmd-list">
              {#each selectedNode.acceptance.commands as cmd}
                <li><code>{cmd}</code></li>
              {/each}
            </ul>
          </div>
        {/if}

        {#if selectedCases.length > 0}
          <div class="section">
            <h3>E2E Acceptance Cases ({selectedCases.filter((c) => c.passes).length}/{selectedCases.length})</h3>
            <div class="cases">
              {#each selectedCases as c (c.id)}
                <div class="case-card" class:passed={c.passes}>
                  <div class="case-head">
                    <span class="case-state">{c.passes ? 'PASS' : 'PENDING'}</span>
                    <span class="case-id">{c.id}</span>
                  </div>
                  <div class="case-desc">{c.description}</div>
                  {#if c.steps.length > 0}
                    <ol class="case-steps">
                      {#each c.steps as step}
                        <li>{step}</li>
                      {/each}
                    </ol>
                  {/if}
                  {#if c.last_evidence}
                    <div class="case-evidence">{c.last_evidence}</div>
                  {/if}
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if selectedArtifacts?.handoff_md}
          <details class="section fold-section">
            <summary>Worker Handoff (Technical)</summary>
            <pre class="diag">{selectedArtifacts.handoff_md}</pre>
          </details>
        {/if}

        {#if selectedRun?.last_error || selectedArtifacts?.audit_md}
          <details
            class="section fold-section"
            open={statusOf(selectedNode.id) === 'blocked' || statusOf(selectedNode.id) === 'failed'}
          >
            <summary>Audit / Diagnostics</summary>
            <pre class="diag">{selectedArtifacts?.audit_md ?? selectedRun?.last_error}</pre>
          </details>
        {/if}
      </aside>
    {/if}
  </main>
</div>

<style>
  :global(html, body, #app) {
    margin: 0;
    padding: 0;
    width: 100%;
    height: 100%;
    font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Inter', sans-serif;
    background: var(--bg, #f8fafc);
    color: var(--fg, #0f172a);
    -webkit-font-smoothing: antialiased;
  }

  @media (prefers-color-scheme: dark) {
    :global(html, body, #app) {
      --bg: #0f1115;
      --fg: #f1f5f9;
      --surface: #171a21;
      --surface-muted: #1e222b;
      --border: rgba(255, 255, 255, 0.09);
      --muted: #94a3b8;
      --dag-edge-color: #475569;
      --dag-ctrl-bg: rgba(23, 26, 33, 0.92);
      --dag-ctrl-border: rgba(255, 255, 255, 0.12);
      --dag-ctrl-fg: #f1f5f9;
      --dag-ctrl-hover: rgba(255, 255, 255, 0.08);
    }
  }

  :global(:root) {
    --surface: #ffffff;
    --surface-muted: #f1f5f9;
    --border: rgba(15, 23, 42, 0.09);
    --muted: #64748b;
  }

  .shell {
    display: flex;
    flex-direction: column;
    height: 100%;
    width: 100%;
  }

  .topbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
    background: var(--surface);
    flex-shrink: 0;
  }

  .title-group {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
    flex-wrap: wrap;
  }

  .title-group h1 {
    margin: 0;
    font-size: 14px;
    font-weight: 600;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .meta {
    font-size: 12px;
    color: var(--muted);
  }

  .status-pill {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--surface-muted);
    color: var(--muted);
  }
  .status-running { background: rgba(34, 197, 94, 0.14); color: #16a34a; }
  .status-awaiting_review { background: rgba(245, 158, 11, 0.18); color: #d97706; }
  .status-completed { background: rgba(59, 130, 246, 0.14); color: #2563eb; }
  .status-blocked, .status-aborted { background: rgba(239, 68, 68, 0.14); color: #dc2626; }

  .actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }

  .btn {
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 6px 12px;
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    background: var(--surface);
    color: var(--fg);
  }
  .btn-primary {
    background: #2563eb;
    border-color: #2563eb;
    color: #fff;
  }
  .btn-danger {
    background: #dc2626;
    border-color: #dc2626;
    color: #fff;
  }
  .btn-secondary:hover {
    background: var(--surface-muted);
  }

  .workspace {
    display: flex;
    flex: 1;
    min-height: 0;
    position: relative;
  }

  .canvas-pane {
    flex: 1;
    min-width: 0;
    min-height: 0;
  }

  .node-card {
    box-sizing: border-box;
    width: 100%;
    height: 100%;
    padding: 10px 12px;
    border-radius: 12px;
    background: var(--surface);
    border: 1.5px solid var(--border);
    box-shadow: 0 2px 8px rgba(15, 23, 42, 0.05);
    display: flex;
    flex-direction: column;
    gap: 4px;
    transition: border-color 120ms ease, box-shadow 120ms ease;
  }
  .node-card.selected {
    border-color: #2563eb;
    box-shadow: 0 0 0 3px rgba(37, 99, 235, 0.16);
  }
  .node-card.st-blocked, .node-card.st-failed {
    border-color: rgba(239, 68, 68, 0.55);
  }
  .node-card.st-awaiting_review {
    border-color: rgba(245, 158, 11, 0.72);
    box-shadow: 0 0 0 2px rgba(245, 158, 11, 0.14);
  }
  .node-card.st-running {
    border-color: rgba(34, 197, 94, 0.65);
  }

  .node-head {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 11px;
    color: var(--muted);
  }
  .role {
    font-weight: 600;
    text-transform: lowercase;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .review-badge {
    font-size: 9px;
    font-weight: 700;
    letter-spacing: 0.04em;
    padding: 1px 5px;
    border-radius: 999px;
    background: var(--surface-muted);
    color: var(--muted);
    flex-shrink: 0;
  }
  .review-badge.waiting {
    background: rgba(245, 158, 11, 0.18);
    color: #d97706;
  }
  .e2e-badge {
    margin-left: auto;
    font-size: 10px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--surface-muted);
    color: var(--fg);
  }

  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex-shrink: 0;
    background: #94a3b8;
  }
  .dot-running, .dot-ci_gate { background: #22c55e; }
  .dot-awaiting_review { background: #f59e0b; }
  .dot-passed { background: #2563eb; }
  .dot-failed, .dot-blocked { background: #ef4444; }

  .node-title {
    font-size: 13px;
    font-weight: 600;
    line-height: 1.25;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .node-foot {
    margin-top: auto;
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }

  .slot-pill {
    font-size: 10px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 6px;
    background: rgba(37, 99, 235, 0.1);
    color: #2563eb;
    white-space: nowrap;
    flex-shrink: 0;
  }

  .node-target {
    font-size: 11px;
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }

  .session-meta {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
  }
  .meta-label {
    color: var(--muted);
  }

  .gate-box {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px;
    border-radius: 10px;
    background: var(--surface-muted);
    border: 1px solid var(--border);
  }
  .gate-input {
    width: 100%;
    box-sizing: border-box;
    resize: vertical;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--fg);
    padding: 8px;
    font: inherit;
    font-size: 12px;
  }
  .gate-error {
    font-size: 11px;
    color: #dc2626;
  }
  .gate-actions {
    display: flex;
    gap: 8px;
  }

  .inspector {
    width: 372px;
    flex-shrink: 0;
    border-left: 1px solid var(--border);
    background: var(--surface);
    overflow-y: auto;
    padding: 14px 16px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .deliverable-card {
    padding: 10px 12px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--surface);
  }

  .fold-section summary {
    cursor: pointer;
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
    user-select: none;
    margin-bottom: 6px;
  }

  .compact .inspector {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    width: auto;
    max-height: 62%;
    border-left: none;
    border-top: 1px solid var(--border);
    border-radius: 16px 16px 0 0;
    box-shadow: 0 -8px 28px rgba(15, 23, 42, 0.16);
    z-index: 20;
  }

  .inspector-head {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: 8px;
  }
  .inspector-role {
    font-size: 11px;
    font-weight: 600;
    color: var(--muted);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }
  .inspector-head h2 {
    margin: 2px 0 0;
    font-size: 15px;
    font-weight: 600;
  }
  .close-btn {
    border: none;
    background: transparent;
    color: var(--muted);
    font-size: 20px;
    line-height: 1;
    cursor: pointer;
    padding: 2px 6px;
  }

  .inspector-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .section h3 {
    margin: 0 0 6px;
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  .goal-text {
    margin: 0;
    font-size: 13px;
    line-height: 1.45;
  }
  .io-grid {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 10px;
  }
  .section ul {
    margin: 0;
    padding-left: 16px;
    font-size: 12px;
  }
  .cases {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .case-card {
    padding: 8px 10px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface-muted);
    font-size: 12px;
  }
  .case-card.passed {
    border-color: rgba(34, 197, 94, 0.4);
  }
  .case-head {
    display: flex;
    justify-content: space-between;
    font-size: 10px;
    font-weight: 700;
    margin-bottom: 4px;
  }
  .case-card.passed .case-state { color: #16a34a; }
  .case-desc { font-weight: 600; margin-bottom: 4px; }
  .case-steps { margin: 4px 0 0; padding-left: 16px; color: var(--muted); }
  .case-evidence {
    margin-top: 6px;
    font-size: 11px;
    color: var(--muted);
    font-family: ui-monospace, SFMono-Regular, monospace;
  }
  .diag {
    margin: 0;
    padding: 8px;
    border-radius: 8px;
    background: var(--surface-muted);
    font-size: 11px;
    white-space: pre-wrap;
    word-break: break-word;
  }
</style>
