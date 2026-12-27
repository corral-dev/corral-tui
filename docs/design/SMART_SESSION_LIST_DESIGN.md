# Corral Smart Session List Plugin Design

Status: **Backend & Client Surfaces Implemented (2026-12-09): plugin backend, Apple (Mac/iOS), and Rust TUI.**

This document specifies the backend architecture, pluginization boundaries, dynamic domain grouping algorithm ("Dynamic Domain Area"), LLM invocation pipeline, and remote RPC contract for Corral's **Smart Session List** (`smartlist`) official plugin.

Related authorities:
- [Plugin architecture & core decoupling](PLUGIN_ARCHITECTURE_DESIGN.md)
- [Shared session titles](SESSION_TITLE_DESIGN.md)
- [Session scanning knowledge base](../SESSION_SCANNING_KNOWLEDGE_BASE.md)
- [Remote protocol](../REMOTE_KNOWLEDGE_BASE.md)

---

## Table of Contents

<!-- toc:begin -->
- [1. Problem Statement, Ownership & Plugin Boundary](#1-problem-statement-ownership--plugin-boundary)
  - [1.1 Ownership & Strict Acyclic Dependencies](#11-ownership--strict-acyclic-dependencies)
- [2. Plugin Packaging, Manifest & Core Contracts](#2-plugin-packaging-manifest--core-contracts)
  - [2.1 Storage Layout](#21-storage-layout)
  - [2.2 Manifest (`plugin.json`)](#22-manifest-pluginjson)
  - [2.3 Zero-Coupling Data Ingestion from Core](#23-zero-coupling-data-ingestion-from-core)
  - [2.4 On-Demand Remote RPC Bridge & Lifecycle](#24-on-demand-remote-rpc-bridge--lifecycle)
  - [2.5 CLI Surface (`agent-friendly-cli`)](#25-cli-surface-agent-friendly-cli)
- [3. Core Backend Use Cases](#3-core-backend-use-cases)
- [4. Candidate Filtering, Recency & Activity Rules](#4-candidate-filtering-recency--activity-rules)
  - [4.1 Candidate Eligibility (Layer 1)](#41-candidate-eligibility-layer-1)
  - [4.2 Recency Timestamp & TTL Windows](#42-recency-timestamp--ttl-windows)
- [5. Dynamic Domain Area ("动态领域面积") State Machine](#5-dynamic-domain-area-动态领域面积-state-machine)
  - [5.1 Structural Invariants](#51-structural-invariants)
  - [5.2 Hysteresis & Cooldown Gates (Anti-Oscillation)](#52-hysteresis--cooldown-gates-anti-oscillation)
- [6. LLM Invocation Pipeline & Reliability Design](#6-llm-invocation-pipeline--reliability-design)
  - [6.1 Shared Channel Configuration (Same Channel as Title Generation)](#61-shared-channel-configuration-same-channel-as-title-generation)
  - [6.2 Three-Tier Task Decomposition](#62-three-tier-task-decomposition)
  - [6.3 Cold-Start Bootstrap & Stateless Title Readiness](#63-cold-start-bootstrap--stateless-title-readiness)
  - [6.4 Structured Failure Handling & Deterministic Validation](#64-structured-failure-handling--deterministic-validation)
- [7. Persistence Schema, Concurrency & Observability](#7-persistence-schema-concurrency--observability)
  - [7.1 `groups.json` Schema (v1)](#71-groupsjson-schema-v1)
  - [7.2 Locking & Concurrency](#72-locking--concurrency)
  - [7.3 Privacy-Safe Decision Audit (`audit.jsonl`)](#73-privacy-safe-decision-audit-auditjsonl)
- [8. Implementation Phases & Verification Plan](#8-implementation-phases--verification-plan)
  - [8.1 Phased Delivery](#81-phased-delivery)
  - [8.2 Acceptance Checklist](#82-acceptance-checklist)
<!-- toc:end -->

## 1. Problem Statement, Ownership & Plugin Boundary

Developers frequently work across several parallel domains simultaneously, opening multiple sessions per domain across runtimes and repositories. A chronological session list or raw directory grouping fails in two ways:
1. Related sessions spanning multiple repositories (for example `Corral/cli`, `Corral/apple`, and `SeshKit`) scatter across the list.
2. Stale sessions from days ago and dormant workstreams clutter the active workspace, while an intense sprint in one domain dumps 10+ sessions into a single undifferentiated bucket.

### 1.1 Ownership & Strict Acyclic Dependencies

Smart Session List is an **official external executable plugin** (`name: "smartlist"`, source under `cli/plugins/smartlist/`, package `corral-plugin-smartlist`) following the `gh`-style plugin model in [PLUGIN_ARCHITECTURE_DESIGN.md](PLUGIN_ARCHITECTURE_DESIGN.md):

| Layer | Responsibility |
|---|---|
| **SeshKit** | Native history parsing, real activity timestamps (`effective_session_time` → `mtime`), normalized excerpts, `cwd`/`project`, and runtime continuation metadata (`superseded_by`). |
| **Corral Core** | Session discovery (`scan_index`), liveness (`liveness.annotate`), `AttentionStore`, `TitleState` resolved titles, `infer_session_origin()`, plugin visibility (`is_hidden_session`), plugin lifecycle (`corral plugin`), and on-demand remote RPC bridge (`PluginRpcManager`). |
| **`smartlist` Plugin** | Recent-session filtering, dynamic domain taxonomy induction, adaptive split/collapse state machine, LLM classification pipeline, durable state (`groups.json`), CLI commands, and `smartlist.*` stdio JSON-RPC server. |
| **Clients (TUI / Mac / iOS)** | Read-only consumers of `smartlist.*` projection snapshots (Apple gated on `hello.capabilities.plugins.smartlist`; Rust TUI gated on local enabled `smartlist.` plugin via on-demand `--rpc-stdio`). |

**Zero reverse imports:** Corral Core never imports `corral_smartlist`, and the plugin's isolated `.venv` never installs `corral`, `textual`, or the Rust `_native` wheel. Disabling or removing `smartlist` leaves Core cold-start latency, memory footprint, and `list_snapshot` payloads completely unchanged.

---

## 2. Plugin Packaging, Manifest & Core Contracts

### 2.1 Storage Layout

```text
~/.config/corral/
├── plugins/
│   ├── .bootstrap-state.json      # Records one-time default plugin provisioning (respects user remove)
│   └── smartlist/
│       ├── plugin.json            # Authoritative manifest (schema_version: 1)
│       ├── describe.json          # Pre-generated CLI contract for `corral describe`
│       ├── bin/corral-smartlist   # Shipped zero-dependency executable wrapper (Python 3.9+ stdlib; uses .venv if present)
│       ├── src/corral_smartlist/  # Pure-stdlib plugin implementation
│       ├── .venv/                 # Optional isolated Python venv (skipped when bin/corral-smartlist is already executable)
│       └── skills/corral-smartlist/
│           └── SKILL.md           # Delegated plugin skill (synced via corral plugin enable/disable)
└── smartlist/                     # Durable plugin state (mode 0700; preserved across upgrades)
    ├── groups.json                # Atomic taxonomy + assignment state (mode 0600)
    ├── groups.lock                # Single-writer / single-worker advisory lock
    └── audit.jsonl                # Bounded privacy-safe decision ring buffer
```

Test isolation honors `CORRAL_SMARTLIST_STATE_DIR` (defaulting to `$CORRAL_CONFIG_DIR/smartlist`) and `CORRAL_CACHE_DIR` so automated tests never touch a user's live state.

### 2.2 Manifest (`plugin.json`)

```json
{
  "schema_version": 1,
  "name": "smartlist",
  "version": "0.1.0",
  "description": "LLM-powered active work-domain grouping and recent smart session list.",
  "core_api": ">=1.1,<2.0",
  "runtime": "python-venv",
  "commands": ["smartlist", "sl"],
  "entrypoint": "bin/corral-smartlist",
  "rpc_args": ["--rpc-stdio"],
  "describe_file": "describe.json",
  "skills_dir": "skills",
  "session_hide_prefixes": ["[corral-smartlist:"],
  "remote_namespaces": ["smartlist."]
}
```

### 2.3 Zero-Coupling Data Ingestion from Core

Instead of duplicating Core's scanner, liveness annotator, or `AttentionStore` inside the plugin (which causes detached-worker blindness), `smartlist` reads live session metadata through Core's existing stable CLI contract using the injected `CORRAL_BIN` environment variable:

1. **Fast-path change probe (stat-only, < 1 ms):** Before invoking `$CORRAL_BIN`, the plugin checks `(st_mtime_ns, st_size, st_ino)` on `$CORRAL_CACHE_DIR/titles.json` and the shared scan index, plus wall-clock TTL boundaries.
2. **Authoritative snapshot pull:** When changes or a refresh trigger occur, the plugin runs `$CORRAL_BIN list --json --limit 200` (fixed depth `>= 200` to avoid TUI `limit=50` vs Remote `limit=200` oscillation). This single call inherits:
   - Core's active 6-runtime allowlist and `scan_index` cache;
   - `liveness.annotate()` (`live`, `keepalive_name`);
   - `AttentionStore` (`attention_kind`);
   - `TitleState` resolved titles (`title`, `title_state`);
   - `is_hidden_session` and `is_shell_session` filtering;
   - `infer_session_origin()` attribution (`initiated_by`, `evidence`).
3. **Self-pollution protection:** Declaring `"session_hide_prefixes": ["[corral-smartlist:"]` in `plugin.json` automatically registers the prompt marker in Core's `index.json` / `state_contracts.py` with zero Core code changes. Local CLI fallback jobs also run inside a private `.seshkit-ignore` workspace.

### 2.4 On-Demand Remote RPC Bridge & Lifecycle

`smartlist` reuses `PluginRpcManager` (`cli/corral-rs/crates/corral-remote/src/plugin_rpc.rs`) with zero permanent background daemon:

- **Capability advertisement & automatic version sync:** Official packages (`install.sh`, Homebrew `pkgshare`, release tarballs, and TUI self-updater) bundle `plugins/smartlist/` with a zero-dependency executable `bin/corral-smartlist` wrapper (pure Python 3.9+ stdlib, using `.venv` if present). On first run of `corral serve`, `corral remote on/pair`, `corral` (TUI), `corral update`, or `corral smartlist`/`sl`, `corral_core::plugins::ensure_default_plugins_installed()` automatically installs `smartlist` on fresh setups (recording completion in `plugins/.bootstrap-state.json` so explicit user disable or removal is always respected) **and** automatically upgrades installed official-managed copies whenever the bundled source's content fingerprint (`bundle_fingerprint`) changes across Corral upgrades, recycling any stale stdio RPC child automatically. `corral remote` automatically advertises `hello.capabilities.plugins.smartlist` (`namespaces: ["smartlist."]`) and emits `capabilities.changed` on `plugin.set_enabled` / `install` / `remove`.
- **Resilient local CLI fallback:** When no shared gateway (`~/.config/corral/llm-gateway.json`) is configured, `LocalCliLlmTransport` probes all installed local agent CLIs in order (`claude → codex → pi → opencode`, remembering the last working runtime in memory) and automatically falls through to the next installed CLI if an earlier binary fails or returns invalid JSON, matching `titlegen.rs`.
- **Client default-on behavior (owner ruling 2026-12-13):** Smart List defaults to **ON** for fresh installations across Mac (`@AppStorage("sessions.smartlist.enabled") = true`), iOS (`@AppStorage("sessions.smartlist.enabled") = true`), and Rust TUI (`smart_list_enabled = true` when absent from `layout_meta`), automatically falling back to chronological mode if the host does not advertise `smartlist` or the user toggles Smart List off. With zero sessions, clients skip redundant initial catch-up refresh RPCs; the plugin backend skips LLM availability checks and `missing_config` failure recording whenever no LLM work is needed so fresh empty hosts never churn `groups.json` or emit repeated events.
- **Client offline SWR snapshot cache (2026-12-09 / TUI parity 2026-12-14):** All three clients persist the latest `SmartListSnapshot` atomically to local cache and hydrate it synchronously on frame 0 so cold launches and 120 s idle respawns of `corral-smartlist --rpc-stdio` (3–5 s) never flash an empty sidebar or dump all sessions into a single `Other` bucket. Apple clients cache per host under `AppStorageLocation.cachesDirectory/smartlist/snapshot-<hostID>.json` (`HostSmartListFeed`); Rust TUI caches under `$CORRAL_CACHE_DIR/smartlist-tui-snapshot.json` via an explicit runtime opt-in (`AppState::enable_smart_disk_cache()` called only in `main::run()`, never gated on `cfg!(test)` inside the lib crate because bin tests compile the lib without `cfg!(test)`).
- **Lazy execution, watch durability & memory budget:** `corral-smartlist --rpc-stdio` spawns on the first `smartlist.*` RPC from a paired client (inheriting the host's resolved shell `PATH` via `shell_env::apply_to_command` so local CLI fallback works under `launchd`), runs a lightweight internal poll timer (every 10–30 s) while at least one `smartlist.watch` subscriber is active, and exits automatically after 120 s of idle time. `[FACT]` Watch durability across transports, upgrades, and crashes is enforced at four layers:
  - **Host cross-hub subscriber aggregation & channel binding:** `SubscriptionHub::watch_plugin_channel` (`corral-rs/crates/corral-remote/src/push.rs:666`) and `unwatch_plugin_channel` (`corral-rs/crates/corral-remote/src/push.rs:675`) resolve via `control_channel_for(ch)`. Because LAN (`worker.rs`) and Relay (`relay_client.rs`) own separate `SubscriptionHub` instances sharing one `global_plugin_rpc_manager()`, `handle_plugin_namespace_rpc` (`corral-rs/crates/corral-remote/src/rpc/plugins.rs:518-526`) checks `PluginRpcManager::has_any_plugin_channel_subscribers` (`corral-rs/crates/corral-remote/src/plugin_rpc.rs:231`) across **all** hubs before forwarding `smartlist.unwatch` so iPhone backgrounding over Relay never kills Mac's LAN pushes. **Trap:** never prune attached hubs solely by `Arc::strong_count(&channels) <= 1` — callers moving a hub into `attach_hub` (e.g. `apple_protocol_e2e`) still hold active channels; only prune when `SubscriptionHub::is_orphaned_and_empty()` (`corral-rs/crates/corral-remote/src/push.rs:684`) is true.
  - **Watch E2E isolation:** Register a test channel only after a status call warms the child when testing an explicit subscription. A pre-existing subscriber triggers automatic rewatch at spawn, whose initial snapshot can race the subsequent event. Assert the watch reply separately and await the actual pushed revision with a bounded deadline.
  - **Host recycle/crash rewatch:** Whenever `PluginRpcManager` recycles a stale/upgraded child (`bundle_fingerprint` changed), completes `plugin.upgrade` (`corral-rs/crates/corral-remote/src/rpc/plugins.rs:405`), or sees an unexpected child EOF while subscribers remain (`corral-rs/crates/corral-remote/src/plugin_rpc.rs:243`, `corral-rs/crates/corral-remote/src/plugin_rpc.rs:593`), it respawns the child, replays `smartlist.watch`, and broadcasts the fresh snapshot (verify: `cargo test -p corral-remote plugin_rpc` and `cargo test -p corral-remote --test apple_protocol_e2e`).
  - **Dev delivery trap:** `find_official_plugin_source` (`corral-rs/crates/corral-core/src/plugins.rs:1380`) considers working-directory ancestors before the user data bundle. A checkout-local install or upgrade can pass while an upgrade from `~` restores the old 64-row projection. For a local official deployment, sync the committed plugin to the actual bundle (normally `~/.local/share/corral/plugins/smartlist`), then run `(cd ~ && corral plugin upgrade smartlist --json && corral sl list --json)` and check the installed `plugin.json` source path, fingerprint and Python files. Verify the original group’s session keys in both the Apple feed and `smartlist-tui-snapshot.json` after refresh: a pre-upgrade TUI stdio child can still publish the old set until it respawns. A matching plugin version or green `plugin doctor` alone cannot prove the active policy.
  - **Apple & TUI client self-healing:** Apple `HostSmartListFeed` (sibling repo `apple/Shared/UI/Sessions/HostSmartListFeed.swift` lines 12, 277, 286, 345) registers `client.addReadyHandler(onEventGap: true)` (rewatching after in-place reconnects where `ObjectIdentifier(client)` does not change), handles `resync` markers on `chSmartlist`, rewatches on foreground/wake (2 s debounce), and runs a 60 s reconciliation loop (verify: `-only-testing:CorralTests/AppModelIdentityTests`). Rust TUI `SmartListClientInner::ensure_session` (`corral-rs/crates/corral-tui/src/infra/smartlist.rs:183`, `corral-rs/crates/corral-tui/src/infra/smartlist.rs:247`) auto-respawns with bounded backoff on unexpected child exit (**trap:** clone `Arc<SmartListClientInner>` in the retry thread, never a temporary `SmartListClient`, whose `Drop` calls `deactivate()` and immediately kills the respawned child).
- **Workspace isolation:** Exclude Coco personal-agent sessions at Smart List ingestion, before classification, pinned-active selection, path hints or fallback projection. Honor explicit scope, host-forwarded `CORRAL_COCO_DIR`, and isolated workspace roots (keeping default XDG state roots excluded even when `CORRAL_STATE_DIR` is injected for plugin config state), never a project basename. A regular project named `coco` remains eligible. `[FACT]` Dual-layer defense prevents `CORRAL_STATE_DIR` (`~/.config/corral/state`) from shadowing `~/.local/state/corral/coco`: host launchers forward `CORRAL_COCO_DIR` explicitly (`corral-rs/crates/corral-core/src/plugins.rs:905`, `:929`; `corral-rs/crates/corral-remote/src/plugin_rpc.rs:432`), and `plugins/smartlist/src/corral_smartlist/ingest.py:78-122` (`_coco_workspace_roots`, `is_coco_workspace_cwd`) treats an explicit `CORRAL_COCO_DIR` as authoritative while otherwise checking both `$CORRAL_STATE_DIR/coco` and the default XDG state root.
- **Silent refresh and unified Other (Mac, iPhone, TUI):** Run `smartlist.refresh` on a single serialized worker shared with polling, off the stdio loop. Return the current snapshot with `accepted: true, running: true`; emit `refreshing: true` progress and always send the final `refreshing: false` snapshot even if output is unchanged. Never surface classifier progress. Preserve pinned active and topic sections. Merge eligible staging, optimistic new and fallback rows by session identity into one Other section, newest activity first. Interleave it by latest activity when establishing order; retain stable section positions on background updates. Omit empty Other and render a sole Other as flat rows without a collapsible header. Reveal newly created rows immediately; preserve selection and focus when a row moves to a topic. Keep distinct backend buckets and existing eligibility, filtering and path hints.
- **RPC methods:**
  - Readonly (allowed for read-only paired devices): `smartlist.snapshot`, `smartlist.watch`, `smartlist.unwatch`, `smartlist.status`.
  - Mutating (requires full access): `smartlist.refresh` (trigger immediate incremental/consolidation pass), and reserved v2 user-override actions (`smartlist.pin`, `smartlist.rename`, `smartlist.move`).
- **Silent client self-healing (owner ruling 2026-12-11):** Clients (iPhone, Mac, and TUI) **must never render a user-facing smart-group update failure banner** (e.g. `分组更新失败` / `Couldn't update smart groups` with a Retry button). Transient `smartlist.watch` / `smartlist.refresh` RPC or plugin startup errors are absorbed silently while keeping the last valid cached/projected snapshot visible, and clients automatically recover via bounded background retry and connection-change re-activation.
- **Section header status-dot rollup (owner requirement 2026-12-12):** Both Smart List groups and normal date-grouped/pinned sections follow a single two-surface presentation model across all clients (Mac, iPhone, and Rust TUI):
  - **Inline headers (`inline`):** Show at most **one** rolled-up status dot immediately to the left of the session count when **collapsed**; hide the header dot when **expanded** (member rows are directly visible below).
  - **Stacked sticky-docked headers (`stackedDock`, Mac top/bottom `MacSidebarSectionDockStack` and Rust TUI top/bottom sticky anchors):** **Always** show the rolled-up status dot immediately to the left of the session count whenever any member in the group has a status dot, regardless of whether the group is logically expanded or collapsed, because member rows can be partially or fully scrolled out of view.
  - Precedence is strictly **Red (`unread`) > Yellow (`waiting`) > Green (`working` / `recent`) > none**. Computed in each client's presentation/projection layer over the full reconciled member list (including live local unread clears and embedded fallback members outside the 80-row window) for 0 ms reactivity without wire-protocol coupling.
- **Recency-first ordering with 60 s anti-thrash debounce (owner ruling 2026-12-23):**
  - **Host-persisted canonical order:** `groups.json` persists `group_order` (`[gid, ...]`), `member_order` (`{gid: [skey, ...], "__fallback__": [skey, ...]}`), and seated timestamp tables `order_group_ts` / `order_member_ts`. Existing groups and members keep their relative slot across minor live ticks (`mtime` delta `< 60 s`) so streaming output never thrashes rows under the pointer. Any newly seen session/group or any item whose activity timestamp advances by `>= 60 s` since its last seated timestamp (for example, a resumed session after quota recovery or a new turn) promotes immediately to its true recency position; splits replace the parent in place, collapses take the earliest child slot, and merges preserve the target slot. Legacy states lacking `order_member_ts` auto-rebase once on first refresh. Explicit user refresh (`smartlist.refresh(force: true)`) unconditionally rebases all orders by current recency.
  - **Push & revision deduplication:** Volatile operational fields (`split_streaks`, `source_signature`, `order_group_ts`, `order_member_ts`, and per-group `last_active_at`) never trigger a `groups.json` revision bump on their own, and `split_streaks` in split cooldown never disable the stat-only fast path. `rpc.py` excludes sub-second live `mtime` churn and `last_active_at` from push-change signatures so unchanged taxonomy snapshots are not re-broadcast every 10 s.
  - **Zero-latency path pre-assignment:** When an unassigned new live session shares an unambiguous normalized project `cwd` with a single active group, `smartlist` pre-assigns it directly (`source: "path_hint"`, `title_state: "fallback"`) into slot 0 of that group instead of bouncing through `staging_new`, while still letting UC7 run one LLM check once the stable title arrives.
  - **Client spatial constancy (Smart + Normal lists):** `SmartListStableOrder` (Apple) and `smart_group_order` / `smart_member_order` (Rust TUI) respect the host's persisted order, inherit ranks in place across provisional → canonical `aliases`, never seed fallback-only ranks before the first real `SmartListSnapshot` arrives, and never reset on transient network reconnects or transport swaps (resetting only on host switch, toggling Smart mode off, or explicit manual refresh). Normal chronological lists across Mac, iOS (`SessionListStore`), and Rust TUI (`WorkspaceReloaded`) apply the same first-seen stability with alias inheritance (matching legacy Python `SessionStore._order`).
  - **Pointer-hover structural freeze (owner ruling 2026-12-25, Smart + Normal lists across Mac, iPadOS, and Rust TUI):** Whenever a mouse/trackpad pointer hovers over the session list container (including docked sticky section headers), clients defer all background structural updates (row/section reordering, insertions, removals, topic regrouping, TTL expirations, and structure animations) until the pointer leaves the list container (or focus/view ends in TUI). Non-shifting in-place metadata updates (title, preview, status dot, timestamp, selection highlight, unread clearing, and provisional→canonical alias substitution in place) stay live, and explicit user actions (section toggle, filter/search, Smart toggle, host switch, manual refresh, explicit delete/pin, or new-session creation) apply immediately and rebase the frozen snapshot.
  - **All active sections expanded by default, single-layer manual collapse (owner ruling 2026-12-23):** Within the 36 h focus window, all active Smart List sections expand by default and show every member directly with no 3-row preview truncation, no `Show N more` / `Show less` disclosure row, and no 4-section collapse cap across Mac, iPhone, and Rust TUI. Users may still manually collapse or expand any section header; collapsed headers surface the rolled-up status dot (`Red > Yellow > Green`), and a manually collapsed destination section auto-expands when an active or newly created session moves into it.
- **Pinning disabled in Smart List (owner requirement 2026-12-12):** While Smart List mode is active, session pinning/unpinning is hidden and disabled across all three clients (Mac context menus, iOS swipe & context menus, Rust TUI `^P` shortcut and footer).
- **Avoiding Core's 80-row phone window truncation:** Because `SessionHub.list_snapshot()` truncates to `_PHONE_LIST_LIMIT = 80`, `smartlist.snapshot` embeds compact member summaries (`key`, `title`, `runtime`, `mtime`, `live`, `attention_kind`, `project`) for every active smart-group member. Clients resolve members against live `SessionSummary` records (reconciling provisional/canonical keys via `aliases`) and synthesize lightweight fallback `SessionSummary` rows from the embedded summary when a member lies outside the 80-row window. Clients must still exclude confirmed-deleted session keys (and their aliases) from every smart-list section before applying embedded fallback, and `staging_new` never synthesizes fallback rows for sessions absent from the live session list (since newly created sessions are never truncated by the 80-row window and would otherwise appear as unselectable ghosts after deletion).

### 2.5 CLI Surface (`agent-friendly-cli`)

- `corral smartlist list [--json | --format tsv]` — Render current active domains and recent sessions (applies real-time local TTL projection; never blocks on LLM).
- `corral smartlist refresh [--consolidate] [--force] [--json]` — Trigger incremental assignment (or explicit consolidation) under the single-worker lock.
- `corral smartlist status [--json]` — Report revision, active/dormant group counts, unassigned buffer size, last LLM status/cooldown, and recent audit entries.
- `corral smartlist reset [--yes] [--json]` — Clear derived taxonomy state (preserving locked user overrides unless `--purge-locks`).

---

## 3. Core Backend Use Cases

| Use Case | Trigger | Behavior | LLM Call |
|---|---|---|---|
| **UC1 Cold-Start Bootstrap** | Empty `groups.json` or schema bump with `> 12` active sessions | Two-phase bootstrap: chunked coarse domain seeding → cross-chunk merge → post-bootstrap localized split evaluation. | Yes (bounded batches) |
| **UC2 Fast-Track Incremental Assignment** | New/eligible sessions detected (on watch poll or `refresh`) | Classify 3–5 pending sessions strictly into `{assign_active, unassigned}` against active groups only. | Yes (lightweight) |
| **UC3 Unassigned Buffer Flush** | `unflushed >= 2` or oldest unflushed age `>= 5 min` | Match buffered sessions against 14-day dormant groups (`reactivate`) first, then propose new product/domain-level groups (`create`, strictly `>= 2` sessions; singletons and fake `·` sub-group names demoted back to `keep_unassigned`). | Yes (lightweight) |
| **UC4 Real-Time Recency Decay** | Every `snapshot` / `list` read | Local projection removes sessions older than `session_ttl` (36 h) and hides domains with 0 active members (`dormant`), keeping 14 d memory for reactivation. | No (local) |
| **UC5 Dynamic Domain Area (Split / Collapse)** | Group hits `>= 9` active human sessions, or sibling sub-groups shrink to `<= 4` | Localized split of the overflowing group into 2–4 sub-groups (or `keep_unified`), or atomic collapse back to parent domain with tombstone redirects. | Split: Yes; Collapse: Local or Slow Track |
| **UC6 Periodic Consolidation** | Every 6–12 h or fragmentation threshold (30 min cooldown) | Merge overlapping root groups or shrunk same-parent sibling sub-groups, broaden overly narrow task-named groups (`name_updates`, respecting `locked_name`), reassign/evict misfits or isolated one-off singletons, and GC empty/expired dormant groups. | Yes (low-frequency) |
| **UC7 Title Upgrade & Resurrected Session** | `TitleState` upgrades fallback → stable title, or a > 36 h session becomes active again | Allow one automatic re-classification on fallback→stable title upgrade; resolve resurrected session `group_id` via `group_redirects` (re-classifying into active children if parent split). | Conditional |
| **UC8 Offline / Channel Failure** | Gateway unreachable, quota exhausted, or local CLI failure | Keep last valid `groups.json` snapshot, continue local 36 h TTL trimming, place new sessions into the unified `Other` bucket (`sections[]` `kind: "other"`), record structured failure + cooldown. | No |

---

## 4. Candidate Filtering, Recency & Activity Rules

### 4.1 Candidate Eligibility (Layer 1)

From the `$CORRAL_BIN list --json --limit 200` snapshot, exclude:
1. **System & automation noise:** Drop `origin.initiated_by == "system"` and non-handoff automation evidenced by `codex.thread_source=subagent`, `seshkit.relation=subagent`, `corral.agent_header`, or `corral.run_marker`. **Keep** human-initiated Corral handoffs (`corral.handoff_wrapper*`).
2. **Superseded continuations & provisional cards:** Drop Claude sessions with `superseded_by` set (prevents double-counting across continuation chains) and `provisional == true` hosted cards (never persisted into `groups.json`).
3. **Empty / low-intent & probe noise sessions:** Exclude shell sessions, sessions whose title/excerpt indicates no actionable intent (`insufficient`, bare commands, empty sessions), synthetic echo/probe prompts (`Reply with exactly: ...`), and isolated E2E scratch directories under system temp paths (`corral-e2e-*`, `cr-steer-accept-*`).

### 4.2 Recency Timestamp & TTL Windows

- **Effective activity timestamp:** `effective_active_at = max(float(mtime or 0), float(file_mtime or 0) if live else 0)` (requiring `mtime > 0`), handling hot sessions updated via `_freshen_from_disk`.
- **Session recency window (`session_ttl`) and dynamic working-set activation (owner ruling 2026-12-27):** Rather than relying on a flat 36 h / 64-session dump (which overwhelms active attention on high-throughput days) or a rigid hardcoded Top-K cap (which truncates intense sprints and misbehaves across quiet mornings), candidate selection combines a 36 h primary wall-clock outer bound with a **dynamic working-set activation model** (`plugins/smartlist/src/corral_smartlist/ingest.py`):
  - **Open-loop exemption:** Sessions with `attention_kind` in `{"working", "waiting", "unread"}` (plus fresh `is_staging_new` placeholders within `STAGING_PLACEHOLDER_TTL_SECONDS = 15 min`) are exempt from activation pruning and safety caps while within `session_ttl`. Empty `is_staging_new` placeholders with no user intent expire after 15 minutes so blank tabs do not linger in `Other`.
  - **Dynamic activation score:** For all other eligible sessions ordered by recency (`rank = 0, 1, 2, ...`, anchored to the newest eligible session timestamp `t_newest`):
    - `score = state_boost * rank_factor * rel_time_factor * wave_factor`
    - `state_boost`: `1.5` for `live` idle sessions, `1.0` for exited sessions.
    - `rank_factor`: event-based Mylyn DOI decay `2 ** (-rank / 12.0)` so inactivity/sleep causes zero rank decay while heavy new-session bursts push older finished sessions out naturally.
    - `rel_time_factor`: ACT-R-style relative time decay `1 / (1 + (t_newest - effective_active_at) / 10 h)` so waking up after overnight sleep retains the prior wave's tail for resumption until a new work wave advances `t_newest`.
    - `wave_factor`: natural work-wave boundary detection — scans adjacent inter-session gaps `>= 4 h`. Once the current work wave accumulates `>= 6` sessions, finished/idle sessions behind that boundary are attenuated by `0.35` so yesterday's completed wave retires cleanly as a batch.
  - **Double-threshold hysteresis:** Newly entering sessions require `score >= 0.28` (`ACTIVATION_ENTER_THRESHOLD`), while sessions already present in persisted `active_session_keys` remain until `score < 0.20` (`ACTIVATION_EXIT_THRESHOLD`), preventing boundary flicker without bumping revisions on unchanged sets.
  - **Safety guardrails & idle-host fallback:** A wide non-daily safety guardrail (`DEFAULT_MAX_ACTIVE_SESSIONS = 48`, never dropping open-loop items) protects LLM token budgets under extreme bursts. When the primary 36 h window contains **0** eligible sessions (e.g., Monday morning after a weekend or an idle secondary machine), ingestion and projection automatically widen to the **14-day fallback window** with the same dynamic activation + wave filter (capped at `DEFAULT_FALLBACK_MAX_ACTIVE_SESSIONS = 15`), and return to the 36 h window as soon as a new session appears.
- **Cold singleton folding at projection time (owner ruling 2026-12-27):** If a non-locked topic group decays to a single non-pinned, non-live session with `attention_kind == "none"` and age `>= 1 h` (`COLD_SINGLETON_FOLD_AGE_SECONDS = 3600`), `_project_buckets()` folds that row into `fallback_recent` (unified `Other`) for display without erasing its `assignments` record. If another session later joins the topic, both reappear under the preserved group name with zero extra LLM calls.
- **Domain recency:** `group.last_active_at = max(effective_active_at of active members)`. When active member count drops to `0`, the group projects as `dormant` (hidden from the active list) while retaining metadata for **`dormant_memory_ttl = 14 days`** so returning work can reactivate the same group ID and name.
- **Stale active-attention isolation:** A session older than `session_ttl` is surfaced in `pinned_active` only when it is actively working or waiting for user input (`attention_kind` in `{"working", "waiting"}`). Idle stale keepalive panes (`live == true`, `attention_kind == "none"`) and old `unread` rows are excluded rather than flooding the top of Smart List. Client-side 0 ms optimistic staging into Other only inserts unseen `live` sessions that were active within the last 5 minutes, preventing stale pinned/out-of-window live sessions from appearing in Other.
- **Canonical ordering:** `project_snapshot()` emits active domains in host-persisted `group_order` (re-seated by recency when a group is new or advances by `>= 60 s`) and emits members within each group and `fallback_recent` in host-persisted `member_order` (re-seated by recency when a member is new or advances by `>= 60 s`). The plugin owns the ordered `sections` read model (group objects with `kind` = `topic`, `other` or `pinned_active`, original topic IDs, `__other__` and `__pinned_active__` special IDs). It deduplicates, sorts merged Other by activity and interleaves it by recency whenever order initializes or any section promotes (`>= 60 s` delta). Clients must respect section and member order, including an empty array, and only overlay pending local creations until acknowledged. Legacy fields remain for old consumers; only absent sections permit legacy reconstruction.

---

## 5. Dynamic Domain Area ("动态领域面积") State Machine

A domain group is useful when a user can scan it at a glance (**target density: 2–7 active sessions**). Grouping granularity therefore expands and contracts with work density under **deterministic Python state-machine guards** (never left purely to LLM judgment).

### 5.1 Structural Invariants

1. **Flat output + lineage metadata:** Projected output is always a single-level list of active groups. Sub-groups carry `parent_domain_id` and `parent_domain_name` in metadata, while their display `name` is authored naturally by the LLM (e.g. `Corral 界面交互` or `Corral Remote Push`) with no hardcoded separator template (owner ruling 2026-12-14).
2. **Hard depth cap = 2:** Only root domains (`parent_domain_id == null`) may split. Sub-groups never split further; a busy sub-group simply orders members by recency.
3. **Parent/child mutual exclusion:** A root domain `P` and its child sub-groups are never active simultaneously.
4. **Tombstone & redirect table (`group_redirects: old_id -> current_id`):**
   - When `P` splits into children `{C1..Ck}`, `P` transitions to `status = "split"` (not `dormant`), recording `split_children: [C1..Ck]`.
   - When sibling children collapse back into `P`, every child is marked `status = "collapsed"` with `group_redirects[Ci] = P` and **removed from the dormant reactivation pool** so a later flush can never reactivate a dead child alongside active `P`.
   - Any resurrected > 36 h session resolves its stored `group_id` transitively through `group_redirects`; if it resolves to a `split` parent `P`, the session is queued for localized assignment strictly among `P`'s active children.

### 5.2 Hysteresis & Cooldown Gates (Anti-Oscillation)

| Transition | Deterministic Python Gate | LLM / State Action |
|---|---|---|
| **Localized Split (`P` → `C1..Ck`)** | `active_human_sessions(P) >= 9` **AND** persisted for `>= 2` consecutive checks (or `>= 30 min`) **AND** `now - P.last_collapse_at >= 24h` **AND** (`now >= P.split_cooldown_until` OR `count >= P.split_checked_count + 4`) | Send **only `P`'s active sessions** to LLM. Return 2–4 sub-groups (`>= 2` sessions each; optional residual `P · Other` if `>= 2` miscellaneous items) OR `keep_unified`. On `keep_unified`, set `split_checked_count = count` and `split_cooldown_until = now + 24h`. |
| **Collapse-Back (`{C1..Ck}` → `P`)** | Total active human sessions across **all** children of `P` `<= 4` **AND** `now - P.last_split_at >= 24h` | Atomically reactivate `P`, reassign remaining active sessions to `P`, write `group_redirects[Ci] = P`, retire children from dormant pool, record `P.last_collapse_at = now`. No LLM call required. |

---

## 6. LLM Invocation Pipeline & Reliability Design

### 6.1 Shared Channel Configuration (Same Channel as Title Generation)

`smartlist` reads the same user gateway configuration as `titlegen.py` without importing Core:
- Config file: `$CORRAL_CONFIG_DIR/llm-gateway.json` (`base_url`, `api_key`, optional `smartlist_model` falling back to `model` or live `/v1/models` preferring `budget-chat`).
- Environment overrides: `CORRAL_LLM_GATEWAY_URL`, `CORRAL_LLM_GATEWAY_KEY`, `CORRAL_SMARTLIST_MODEL`, `CORRAL_TITLE_MODEL`, `CORRAL_LLM_GATEWAY_CONFIG`.
- **Gateway parameters:** `temperature = 0`, `max_tokens = 8192` (configurable via `CORRAL_SMARTLIST_MAX_TOKENS`, higher than titlegen's 2048 so routed reasoning models do not exhaust output budget on structured JSON), explicit inspection of `finish_reason` and HTTP status.
- **Local CLI fallback:** When gateway URL/key is absent, reuses the same isolated one-shot ephemeral CLI subprocess pattern (private `.seshkit-ignore` workspace, `[corral-smartlist:` prompt marker, process-group kill on timeout, serial execution). Local CLI fallback ignores `max_tokens` and `smartlist_model`.

### 6.2 Three-Tier Task Decomposition

To stay reliable on `budget-chat` / routed reasoning models and serial local CLIs, taxonomy work is split into three small, bounded prompts:

1. **Fast Track (Incremental Assignment)**
   - **Input:** Active groups only (`gid`, `name`, 1-line `desc`; omit samples when `K > 10`) + micro-batch of **3–5 pending sessions** (`sid`, `title`, peeled `user_intent` from `first_user_msg`, optional `latest_msg` from `last_user` when distinct, `project`, `age`). Short IDs (`s1..s5`, `g1..gK`) prevent UUID hallucination.
   - **Prompt framing:** Classify strictly by primary work goal/product/topic (weighing `title` and `latest_msg` heavily rather than incidental keyword mentions in pasted background text). Active child sub-groups carry their `parent` domain in prompt metadata so new sessions for an already-split product route to the closest active child instead of spilling into `unassigned`; generic/empty intents or unrelated one-off chores return `unassigned`.
   - **Output:** Strict JSON mapping each `sid` to `{action: "assign_active" | "unassigned", gid?, fit: "fit" | "no_fit"}`. Only `"fit"` assigns; omitted `sid`s remain pending for retry rather than silently becoming `unassigned`.
2. **Unassigned Buffer Flush** (triggered only when **unflushed/changed** buffered sessions satisfy `len(unflushed) >= 2`, oldest unflushed age `>= 5 min`, or no active groups exist — preventing already-flushed one-offs from re-triggering immediate flushes on every new session)
   - **Input:** Buffered `unassigned` sessions + 14-day `dormant` root groups (excluding `collapsed`/`split` tombstones) + active assignable group names + any currently `split` parent domain names.
   - **Output:** `{reactivate(dormant_gid, sids[]) | create(name, desc, sids[]) | keep_unassigned(sids[])}`. Reactivate a dormant group when the session's primary product/workstream matches that domain (never force-fit on incidental tool/protocol keywords). `create` **strictly requires `>= 2` related sessions** and uses **natural product/project/broad-workstream names** (never single-task/bug titles); deterministic validation demotes any 1-session `create` or duplicate of an already-split parent cleanly into `keep_unassigned` instead of failing the batch, and deduplicates exact matches against existing active root groups.
3. **Slow Track (Periodic & Fragmentation-Triggered Consolidation, every 6 h or when active singletons exceed fragmentation threshold with 30 min cooldown)**
   - **Input:** Active groups (`gid`, `parent_domain_id`, `session_count`, `name`, `desc`, `locked_name`, active members with `sid`/`title`/`project`).
   - **Output:** `merges` (compatible root-with-root OR shrunk same-parent sibling sub-groups; collapsing a split parent automatically if merges reduce it to a single child), `desc_updates`, optional `name_updates` (to broaden narrow task-level names on non-locked root groups), and `reassignments` (`[{sid, target_gid | null}]`) to move misfits/rogue groups or dissolve isolated one-off singletons back to `fallback_recent` without touching `pinned` entries. Non-locked dormant groups with zero remaining assignments are retired immediately instead of polluting the 14-day reactivation pool.

### 6.3 Cold-Start Bootstrap & Stateless Title Readiness

- **Two-phase cold start:** When `groups.json` is empty and active sessions `> 12`, skip incremental fast track and splits:
  1. Chunk recent sessions into batches of 8–10 (capped at the most recent 20–25 under local CLI fallback to keep wall-clock under ~30 s) to seed coarse product/workstream root domains.
  2. Run one consolidation merge pass across chunks, then dissolve any remaining non-locked 1-session bootstrap root groups cleanly back into `unassigned` (`fallback_recent`) so cold start never leaves singleton clutter.
  3. Only after bootstrap settles, evaluate localized splits for any domain with `>= 9` active human sessions.
- **Stateless title readiness (zero sleep under lock):** A session becomes eligible for Fast Track immediately when any of the following holds:
  - `title_state == "stable"`, OR
  - title generation is in failed/insufficient state, OR
  - `now - effective_active_at >= 45s`.
- **Single re-evaluation on title upgrade:** Each assignment records `classified_with_title_state: "stable" | "fallback"`. If a session was classified on `"fallback"` (or left `unassigned`) and later gains a `"stable"` title, allow **one** re-classification pass (unless user-pinned).
- **Language rule:** Domain names and descriptions follow the dominant language of the user's recent conversations, never the client UI locale.

### 6.4 Structured Failure Handling & Deterministic Validation

Every LLM response is parsed and validated deterministically before touching `groups.json`:
- Strip markdown fences; classify failures into `missing_config | unreachable | auth | rate_limited | truncated | invalid_json | schema_rejected`.
- Reject unknown `sid`/`gid`, parent/child coexistence violations, unauthorized edits to `locked_name` / `pinned` entries, or destructive deletions of groups with active members. Failed validation discards the batch and preserves the previous valid snapshot without UI flicker.
- Graded cooldowns mirror `titles.py`: `missing_config` retries as soon as gateway config or a compatible local CLI appears; `transport` / `truncated` apply bounded exponential/fixed cooldowns.

---

## 7. Persistence Schema, Concurrency & Observability

### 7.1 `groups.json` Schema (v1)

```json
{
  "schema_version": 1,
  "revision": 42,
  "updated_at": 1764820000.0,
  "last_consolidation_at": 1764800000.0,
  "groups": {
    "grp_01": {
      "name": "Corral · Remote Push",
      "desc": "Relay protocol, reconnect stability, and APNs push delivery.",
      "status": "active",
      "parent_domain_id": "grp_root_corral",
      "parent_domain_name": "Corral",
      "locked_name": false,
      "created_at": 1764700000.0,
      "last_active_at": 1764819500.0,
      "split_checked_count": 0,
      "split_cooldown_until": 0.0,
      "last_split_at": 1764750000.0,
      "last_collapse_at": 0.0
    }
  },
  "group_redirects": {
    "grp_old_child": "grp_root_corral"
  },
  "group_order": ["grp_01"],
  "member_order": {
    "grp_01": ["claude:abc123"],
    "__fallback__": []
  },
  "assignments": {
    "claude:abc123": {
      "group_id": "grp_01",
      "input_fp": "v1:9f2c...",
      "title_state": "stable",
      "source": "llm",
      "pinned": false,
      "assigned_at": 1764819000.0
    }
  },
  "failure_state": {
    "reason": null,
    "failed_at": 0.0,
    "cooldown_until": 0.0
  }
}
```

### 7.2 Locking & Concurrency

- Advisory lock at `$CORRAL_SMARTLIST_STATE_DIR/groups.lock`: non-forking `LOCK_SH | LOCK_NB` pre-check before spawning work; always close the lock descriptor on contention.
- **No lost updates during long LLM calls:** Hold no exclusive lock across network/CLI LLM calls. Upon LLM completion, acquire `LOCK_EX`, re-read `groups.json`, merge only non-conflicting updates (preserving concurrent user pins/renames), increment `revision`, and atomically `os.replace`.

### 7.3 Privacy-Safe Decision Audit (`audit.jsonl`)

Append a bounded ring-buffer record (capped at e.g. 200 entries) per LLM job containing only operational metadata: `ts`, `track` (`fast | flush | split | consolidate | bootstrap`), `model`, `channel` (`gateway | local_cli`), `latency_ms`, `parse_status`, `finish_reason`, `input_sessions`, `active_groups`, `actions_summary`. Never write raw user prompts or conversation text to `audit.jsonl`.

---

## 8. Implementation Phases & Verification Plan

### 8.1 Phased Delivery

1. **Phase 1 — Plugin Skeleton & Local State Machine (`cli/plugins/smartlist/`):**
   - Manifest (`plugin.json`), `describe.json`, `SKILL.md`, `OFFICIAL_PLUGINS` registration in `src/corral/plugins.py`, CLI commands (`list`, `status`, `refresh`, `reset`), `$CORRAL_BIN list --json` ingestion, Layer 1 filtering, real-time 72 h projection, and Dynamic Domain Area state machine (split/collapse/redirects/hysteresis) with deterministic fake-LLM unit tests.
2. **Phase 2 — LLM Pipeline & Resilience:**
   - Gateway + local CLI fallback transport with `finish_reason` / truncation detection, three-tier prompts (Fast Track, Unassigned Flush, Slow Track Consolidation), two-phase cold-start bootstrap, title-upgrade re-evaluation, and `audit.jsonl` diagnostics.
3. **Phase 3 — Remote Stdio RPC Bridge (`--rpc-stdio`):**
   - `smartlist.snapshot`, `smartlist.watch`, `smartlist.unwatch`, `smartlist.refresh`, `smartlist.status` integrated with `PluginRpcManager` and `hello.capabilities.plugins.smartlist`.
4. **Phase 4 — Client Surfaces (Separate UI Design):**
   - TUI, native macOS, and iOS smart-list views consuming `smartlist.*` when the plugin capability is advertised.

### 8.2 Acceptance Checklist

- **Core isolation:** Core test suite passes with `smartlist` uninstalled or disabled; Core cold-start latency and `list_snapshot` payloads are unchanged.
- **State machine invariants:** Deterministic tests verify depth `<= 2`, 24 h split/collapse hysteresis, `keep_unified` cooldown, atomic collapse redirects preventing parent/child coexistence, resurrected > 72 h session redirection, and subagent/stale-live exclusion from split counts.
- **Transport & self-pollution:** Real-gateway smoke test on recent sessions (verifying JSON parsing and no truncation); isolated local-CLI fallback test confirming `[corral-smartlist:` sessions are hidden from `corral list` and user history is untouched.
- **Plugin lifecycle & RPC:** `corral plugin install/enable/disable/remove/doctor` pass with isolated `XDG_CONFIG_HOME`; `PluginRpcManager` lazily spawns `smartlist --rpc-stdio`, serves `smartlist.snapshot`/`watch`, and tears down after idle timeout.

<!-- 该文档整理/压缩于 2026-12-05 -->
