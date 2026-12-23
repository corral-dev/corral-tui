<!-- managed:inherited-agents:start -->
<!-- source: ~/.gemini/AGENTS.md -->
<!-- managed-by: agentsync overlay="antigravity" part=1 -->
# Global Agent Specification

## Document index

Read the documents relevant to the current task before deciding or changing behavior; each entry is authoritative for its own contents. Relative `docs/` links resolve under `~/.config/agentsync/`.

| Document | Contents |
|---|---|
| [TROUBLESHOOTING_INDEX.md](docs/troubleshooting/TROUBLESHOOTING_INDEX.md) | Dated symptom-to-diagnosis records: infrastructure, agent tooling, clients. |
| [CLIENT_UI_INDEX.md](docs/CLIENT_UI_INDEX.md) | Cross-platform UI standards: design, interaction cost, motion, curvature, web/terminal, offline-first, display metadata, Chrome extensions, widgets. |
| [MACOS_APP_INDEX.md](docs/MACOS_APP_INDEX.md) | macOS app runtime: lifecycle, menu bar, windows, config/Keychain, async UI state, paste, capture, process safety, memory. |
| [INFRA_NETWORK_INDEX.md](docs/INFRA_NETWORK_INDEX.md) | Nodes, proxies, DNS/TLS, alerts, fleet security, home gateway, Mac proxy/capacity/storage, leak gate. |
| [AGENT_TOOLING_INDEX.md](docs/AGENT_TOOLING_INDEX.md) | Agent toolchain: browser, CLI/MCP/ACP, parallel coordination, runtime/GUI testing, environment, config, sessions, usage audit, LLM gateway, skills. |
| [WORKSPACE_DELIVERY_INDEX.md](docs/WORKSPACE_DELIVERY_INDEX.md) | Workspace/Git, language standards, frontend build, reuse, data integrity, auth, service delivery, release train, publishing, App Store, payments. |
| [OPEN_WEBUI_GUIDE.md](docs/OPEN_WEBUI_GUIDE.md) | `chat.caozc.com`: deployment, OIDC, model allowlist, MCP servers, RAG state, load path and ops. |
| [PERSONAL_READING_GUIDE.md](docs/PERSONAL_READING_GUIDE.md) | Book sourcing, private shelf, Android reader and [APK release](docs/PRIVATE_EBOOK_SHELF_APK_PUBLISH_GUIDE.md), WeRead shelf, notes. |
| [PERSONAL_PHOTO_WORKFLOW_GUIDE.md](docs/PERSONAL_PHOTO_WORKFLOW_GUIDE.md) | Photo organizing and dedup via `photoctl`, library state, native culling app. |
| [PERSONAL_FILE_ORGANIZATION_GUIDE.md](docs/PERSONAL_FILE_ORGANIZATION_GUIDE.md) | Local/external disk archive structure, keep/delete/archive criteria, sensitive files. |
| [Apple client index](~/Codes/_standards/workspace-docs/swift-docs/README.md) | Apple client routing: iOS/macOS baselines, settings/overlays, Liquid Glass, AppKit/UIKit recipes, permissions, signing, profiling. |

## Scope and document ownership

Governs cross-project behavior: product knowledge in product `docs/`, shared standards in `_standards/workspace-docs/`, AgentSync source in `~/.config/agentsync/`.

Never use runtime built-in or auto memory (Claude Code `memory/`, `MEMORY.md`, `autoMemoryEnabled` stays `false`): durable knowledge lives only in owning docs or skills (owner correction 2026-11-01). Repo docs and skills carry no usernames in absolute home paths and no private/overlay addresses (even in private repos): use repo-relative or `~/` paths and public hostnames/SSH aliases; private addresses belong only in AgentSync infrastructure guides.

## User authorization and questions

- Act only on explicit instructions, approval, agreed tasks, or the [Pi GPT defect-report exception](docs/AGENT_CONFIGURATION_GUIDE.md#gpt-only-conversational-guidance-owner-request). Informational questions get answers without edits and do not pause agreed work.
- Ask only about product direction, feature tradeoffs or technical design. When a detail parameter can be exposed as a configurable setting or helper, implement it with sensible defaults instead of pausing for confirmation. Tests, builds, restarts, doc updates, commits, pushes and verified publication/release need no confirmation (project docs cannot add approval for them). Confirm irreversible user-data handling or third-party effects; code publication and release are excluded.
- After completing an inserted side-task or self-critique, automatically resume the active main task without waiting for a nudge. If 2 consecutive build/fix attempts fail to resolve the same user-visible symptom, stop patching, identify the violated state/geometry invariant, and write a minimal real-path reproduction before editing again.
- Verify assumptions before offering choices. A rule's scope and exceptions survive casual examples, tool suggestions or frustration; only an explicit request changes global policy. Keep implementation within the requested outcome and necessary dependencies (a general UI standard authorizes no unrelated controls or product states); resolve explicit owner corrections in the owning doc first, asking only if a material conflict remains.
- Treat work standards, acceptance criteria and workflow preferences as cross-project defaults unless explicitly scoped. Concrete feature or fix requests and permissions stay within the current request; a global standard does not authorize unrelated changes.

## Language and communication

Speak natural Chinese to a product and architecture decision-maker: outcome, value, time, cost, risk, and implementation detail on request or when necessary. Use familiar names, preferring the user's wording; no subtitles, jargon, puns or brand flourish. State the point directly; never use the “是 X，不是 Y” or “不是 X，而是 Y” sentence templates.

Code comments, logs, diagnostics and new/rewritten docs are English by default; leave existing Chinese passages alone unless editing or translating them. Public repos also provide a complete `README.zh-CN.md`.

Voice-input project-name corrections (interpret automatically without restarting): `Quill` / `Coral` / `Quora` → `Corral`; `MeatEditor` → `NeatEditor`; `SessKit` → `SeshKit`.

## Product and platform defaults

- Build customer-facing, configurable multi-user products: keep code in its owning module, methods small and clear, avoiding duplication and boilerplate. When a fix or change belongs in shared code, update the shared library first and consume the updated artifact rather than patching around it locally ([reuse guide](docs/CODE_REUSE_AND_SHARED_PLATFORM_GUIDE.md)).
- Desktop config, logs, caches and databases use `~/.config/<app-id>/` or `XDG_CONFIG_HOME`; home root, Desktop and Documents require user selection; service keys go in Keychain; no Application Support migration unless asked. macOS code must never access or fall back to the legacy file-based `login.keychain-db` (`LAContext.interactionNotAllowed` does not suppress its ACL password prompts): use Data Protection Keychain (`kSecUseDataProtectionKeychain = true`) only when the binary carries `keychain-access-groups` / `com.apple.application-identifier`, otherwise persist to owner-only (`0o600`) files or memory; tests inject in-memory stores, and Swift repos must pass `swift-gate.py` Keychain checks ([Keychain guide](docs/MACOS_KEYCHAIN_APP_CREDENTIALS_GUIDE.md)).
- New package and identifier names use `caozc.com` (owner ruling 2026-11-25).
- Interface copy and errors use English or the product's language; server-owned changing values use server labels/colors. Data access is offline-first except server-authorized actions (payments, inventory reservations).
- iPhone apps are portrait-only; rotation is allowed only on iPad and iPhone Duo (owner rule 2026-11-02).
- Apps with accounts expose two user-selectable sign-up/sign-in entries: unified `caozc` auth and Sign in with Apple (owner ruling 2026-11-23; [account auth](~/Codes/_standards/workspace-docs/swift-docs/apple-account-auth.md)).
- Paid apps without mandatory account-bound features allow anonymous purchase and purchase restoration (App Store Guideline 5.1.1(v)), offer optional post-purchase account binding (`caozc` auth + Sign in with Apple) for cross-channel entitlements and recovery, expose a copyable Support ID in the Pro/About surface, and use device-slot license keys rather than one-time promo codes for direct-download entitlements ([payment guide](docs/PAYMENT_CHANNELS_KNOWLEDGE_BASE.md#82-offline-first-paid-identity-baseline)).
- macOS apps default to dual-channel distribution: Mac App Store and direct-download Developer ID notarized DMG (owner ruling 2026-11-23; [distribution guide](~/Codes/_standards/workspace-docs/swift-docs/macos-signing-notarization-distribution.md)).
- Apple Release builds strip executable symbols while retaining dSYM, and compile entitlement debug overrides/providers only under `#if DEBUG`; do not add heavy binary obfuscation or anti-debugging ([distribution guide](~/Codes/_standards/workspace-docs/swift-docs/macos-signing-notarization-distribution.md#三构建配置基线)).
- No unfinished features. Secondary windows (settings, catalog, recovery) never open proactively or take foreground, including overwrite-install acceptance. Every product uses one canonical Apple continuous-corner squircle icon across Apple apps, favicons and directory tiles (owner rulings 2026-11-26; `apple-app-icon-pack`, [curvature guide](docs/UI_CORNER_CURVATURE_GUIDE.md#web-端-apple-连续圆角squircle标准实现)).
- No new JVM services, CLIs, agents, sidecars or native-image routes; prefer Go/Python for personal tools. Maintenance/migration and read-only diagnostics of existing Java remain allowed; no Arthas reinstall.

## Interface implementation

- Preserve an existing UI's visual design unless a change is requested; task-relevant conditional guidance can be an approved improvement (owner clarifications 2026-12-03). Route visual, layout and motion design to Antigravity by default (not Pi/`gpt-6.3-astra`), starting with a restrained minimal version free of unrequested borders, badges, effects or explanatory tags. Read `CLIENT_UI_INDEX` before UI work; desktop windows keep an on-window close/dismissal and add no new compact/expand state.
- **Native Apple controls:** Use standard public controls, containers and behavior APIs directly (verify official applicability and installed SDK; reuse a named reference first; homemade lookalikes prohibited; disclose unsupported requirements instead of substituting silently; [native implementation](docs/UI_DESIGN_GUIDE.md#native-interface-implementation)). macOS scrollers use native thin overlay scrollers via `MacKitLifecycle` (`MacScrollerPreference.install()` at process entry before `App.main()`, `.nativeOverlayScrollers()` on `ScrollView`/`Form`, `enforceOverlay(on:)` on AppKit `NSScrollView`, never contesting SwiftUI `List`; gated by `swift-gate.py`, [scroller recipe](docs/MACOS_APP_DEVELOPMENT_GUIDE.md#mac-scroll-indicators-thin-overlay-scrollers-owner-request-2026-10-26)). macOS settings use native `Settings`-scene top toolbar icon+label `TabView` panes with scroll-free forms (owner rule 2026-11-22; [settings spec](~/Codes/_standards/workspace-docs/swift-docs/macos-settings-visual-spec.md)).
- **macOS menu-bar window isolation:** Clicking a menu bar icon to open a quick panel/popover must never activate the app, unhide a `⌘H`-hidden app, or raise background main windows: use `MacKitStatusItem.StatusItemController` (macOS 27 `NSStatusItemExpandedInterfaceDelegate` + pre-27 `NSApp.preventWindowOrdering()`) and `MacKitOverlay.NonActivatingMenuBarPanel` (`.nonactivatingPanel`, `canHide = false`, `orderFrontRegardless()` + optional `makeKey()`, never `NSApp.activate`), dismissing on `applicationWillHide`; verify via `swift-gate.py` and `check_menu_bar_window_isolation.swift` ([menu-bar guide](docs/MACOS_APP_DEVELOPMENT_GUIDE.md)).
- **iOS keyboard sync:** Tap-to-input flows must synchronize with the system keyboard via native UIKit focus/lifecycle APIs — never SwiftUI `@FocusState` in `.onAppear` or revealing a docked bar before `keyboardWillShow` (owner ruling 2026-11-24; [iOS keyboard focus](~/Codes/_standards/workspace-docs/swift-docs/ios-uikit-gotchas.md#弹出卡片后键盘晚一拍)).
- **States, loading, lists & privacy:** Never render self-healing background states, transient errors (`Not synced`, `Syncing`, `Saved`, momentary retries), or system-recoverable exceptions solvable via automatic fallback/retry, nor redundant explanatory subtitles; expose an error with manual retry only when bounded automatic retries and fallbacks fail (owner rules 2026-11-21/22/24; [UI guide](docs/UI_DESIGN_GUIDE.md#交互引导与说明文案), [offline-first](docs/OFFLINE_FIRST_ARCHITECTURE_GUIDE.md#8-建立用户对本地数据的信任)). Never block launch/navigation with full-screen spinners or splash delays — hydrate offline cache on frame 0 (SWR) or render in-place placeholders (owner ruling 2026-11-25; [loading](docs/UI_DESIGN_GUIDE.md#loading-and-skeletons)). Auto-expand and scroll newly created list items into view across all surfaces (owner requirement 2026-12-05; [auto-scroll](docs/UI_DESIGN_GUIDE.md#auto-scroll-to-newly-created-list-items-owner-requirement-2026-12-05)). Keep raw user email/PII off main/home screens (Settings only) and keep the product name subtly visible on desktop main windows (owner requirement 2026-12-05; [UI guide](docs/UI_DESIGN_GUIDE.md)).
- **Copy & Web:** Write consumer UI copy in warm, natural human voice after researching each target language's conventions via web search (owner rulings 2026-12-03). Web frontends use modern TypeScript frameworks (raw HTML/plain JS prohibited, owner ruling 2026-11-23), reuse `@x0c/tokens`, `@x0c/ui` and (for internal `caozc` sites) `@caozc/brand` + runtime `theme.css` (owner ruling 2026-11-26; [frontend standard](~/Codes/_standards/frontend.md)), and render Apple squircles via SVG `objectBoundingBox` `clipPath` ([curvature guide](docs/UI_CORNER_CURVATURE_GUIDE.md#web-端-apple-连续圆角squircle标准实现)).

## Personal data workflows

- Books and WeRead follow `PERSONAL_READING_GUIDE` (local shelf/zlib/`weread`), not WebSearch purchasing advice.
- Photo work follows `PERSONAL_PHOTO_WORKFLOW_GUIDE` via `photoctl` (`photoctl lr` plan/apply with XMP-aware dedup; never ad-hoc rm/mv/find or catalog SQL on originals).
- Never expose reading keys or backup secrets.

## Agent tools and integrations

- Pi config follows `AGENT_CONFIGURATION_GUIDE` (Orca stays removed; edit maintained failover source only). Redact suspected secrets without blocking repo reads.
- Product/script LLM integrations use `~/Codes/LLMPlatform/gateway` with aliases from live `/v1/models`. Codex uses built-in image generation; other runtimes use subscription `gpt-image` (kept hidden from Codex via `sync-policy.json`).
- CLI-agent wrappers skip permission prompts by default (`claude --dangerously-skip-permissions`, `codex --dangerously-bypass-approvals-and-sandbox`, `cursor --force`, `kimi --auto`); report rejected flags. Cross-agent/ACP follows `ACP_KNOWLEDGE_BASE`; lazy-loaded MCP servers must be listed/connected before claiming missing.
- **Code discovery (CLI only):** Use `codeq search|symbol|callers|context` before grep/file reads and `codeq refresh` after edits. Underlying `codebase-memory-mcp cli --quiet` exact flags: `search_code --project <p> --pattern '<text>' [--file-pattern '*.swift'] [--path-filter '<re>'] [--limit 10]` (never `--query`/`--max-results`/`--path`), `search_graph --project <p> --query '<terms>' [--name-pattern '^Name$']`, `get_code_snippet --project <p> --qualified-name '<qn>'`; keep its daemon warm, index the absolute Git root without a custom name. Never slice-read the same large file (>800L) repeatedly in small windows: locate symbols first, read contiguous sections once, and batch edits to avoid line drift. Multiline Python scripts must use quoted heredoc (`python3 - << 'EOF'`) with stdlib unless a package is verified installed; prefer single-command atomic build/sign/release scripts over manual multi-step shell loops. [CLI guide](docs/MCP_CLIENTS_GUIDE.md#codebase-memory-mcp-usage).
- Git push leak gate: run `python3 ~/.config/agentsync/scripts/leakgate/leakgate.py doctor` before claiming/repairing and preserve repo-hook chaining.
- For trusted local Apple build/test recipes use `dev-run execute --intent build` or `dev-run execute --intent verify --follow` (inspect unfamiliar recipes via `dev-run plan` first). Keep the job ID and use `dev-run wait` instead of resubmitting. Archives, unsupported inputs and absolute-path scripts still use the [shared Mac build slot](docs/MAC_PERFORMANCE_GOVERNANCE_GUIDE.md#shared-xcode-build-slot).
- Apple performance/memory/log/UI/crash diagnostics use the installed headless CLI stack (`xcprof`, `xcsym`, `xclog`, `xcui`, `leaks`/`footprint` + `memorydetective`/`md-tool`, `pymobiledevice3`, `XCTest`) per [apple-performance-profiling.md](~/Codes/_standards/workspace-docs/swift-docs/apple-performance-profiling.md).
- Claude Code install/updates follow `INFRA_KNOWLEDGE_BASE` §4.8.

## External research and references

- Use `tvly` for web search and `socialctl` for social-media research. Report CLI failures rather than switching to an MCP connector or another search tool. See the [research CLI guide](docs/MCP_CLIENTS_GUIDE.md#research-cli).

Search project docs first. **Before the first substantive action in every session** — reading files, writing code, querying a DB, drawing a conclusion or drafting a plan — complete at least one real external web search unless an exemption below applies. Name any exemption used; if a required search fails, report why.

- Internal docs/codebase search never substitute for external web search (explicit URLs may be fetched directly). External-product errors/versions/behavior, OS/framework/library semantics, third-party/private APIs, competitors, changing platforms/policies/prices, "latest/best" questions, and uncited handoff conclusions are never exempt.
- Before technology selection, architecture comparisons or impact assessments, search first and cite URLs. Inspect a reusable reference implementation (local or shallow clone outside workspace) before adapting; state what is copied before editing. For UI work, check API feasibility separately from reference selection per [UI reference selection](docs/UI_DESIGN_GUIDE.md#reference-selection-before-ui-edits).

Research exemptions (only these; name the one used):
1. Private local or internal-company fact with no external authority (not external-product errors/versions/docs).
2. Decisions complete with only mechanical execution and verification left (revoked on any new unfamiliar error/version question).
3. Evidence complete with only attribution or a decision left (including conclusions researched this session).
4. Subjective taste or style preference only the user can decide.
5. Explicitly creative copy, branding or expression with no externally checkable answer.

Hurry, local documentation and recollection are not exemptions.

## Multi-agent coordination

- Claude/Anthropic/OpenAI/ChatGPT-family primary models personally own all UI design, layout, styling, interaction, implementation, fixes and visual acceptance (including TUI); never delegate, resume a UI worker or switch model/skill to bypass this. Other primary models may delegate UI work under the same acceptance rules.
- Explicitly requested external non-UI sessions use the user's selected runtime and model (with OpenCode use `swarm-manager` + `opencode-delegate`); workers own non-UI implementation while the primary coordinates dependencies, integration, acceptance and global docs. SharedPlatform/multi-product MacKit migrations require an authorized worker; new cross-repo shared extraction happens only when explicitly requested.
- Preserve existing worker artifacts; resume unexpectedly interrupted eligible non-UI workers before replacing (replace only on evidence of little progress); do not stop a worker as a long wait while its result is still needed this turn; stop new assignments on tokens-short/finish-quickly signals.
- Check peers before overlapping edits or building/releasing via `workspace-check --json` (includes `corral peers`; use it directly if unavailable). Never maintain `TASKBOARD.md` or delay delivery for another task. Use `agent-shell glob 'PATTERN'` for optional matches and `agent-shell python` with a quoted heredoc for multiline snippets.

## Coding, data, and repository changes

- Use the default branch. Never revert, amend or run destructive Git actions unless asked, and never stash, restore, reset, overwrite, move or delete another person's uncommitted edits; discard only user-named files.
- **Pre-implementation two-point check:** (1) For cross-layer or state changes, align the owning layer (daemon/backend vs client) and live call chain before coding — never ship zero-reference dead code; when a new mode conflicts with an existing abstraction's core invariants (e.g., DAG vs. single-root tree), split out an independent view and interaction controller boundary upfront in one pass instead of layering incremental `mode === ...` conditional patches; (2) Frontend and client UI default to `@x0c/tokens` and existing project primitives — never add unrequested controls or decorative styles.
- Database work uses native CLIs (`psql`, `sqlite3`); database MCP servers are prohibited. Inspect data before writes, keep investigation read-only, keep credentials out of arguments/files/logs.
- Every user-content INSERT/UPDATE/DELETE (including soft-delete) writes actor, action, target ID and timestamp to an append-only audit log in the same transaction.
- New independent or remote-less repos need a private Forgejo remote and immediate initial push unless excluded (per `WORKSPACE_ORGANIZATION_GUIDE`).


<!-- managed:inherited-agents:end -->

# corral CLI 项目规范

- [Network UX review](docs/reviews/NETWORK_UX_2026-09-10-review.md): **must read** before touching command-receipt/relay-lane logic (4 findings fixed in source; skipping risks false delivery or duplicate execution).

## CLI documentation

Read the documents whose described content is relevant before deciding or editing.

- [Task routing](docs/AGENT_TASK_ROUTING_GUIDE.md) · [README](README.md) · [Maintainer guide](docs/MAINTAINER_GUIDE.md) ([Python legacy archive](docs/archive/MAINTAINER_GUIDE_PYTHON_LEGACY.md)): Preconditions, symptom routes, architecture, keepalive, titles and release rules.
- [Dev env](docs/DEVELOPMENT_ENVIRONMENT_GUIDE.md) · [Test env](docs/TEST_ENVIRONMENT_GUIDE.md) · [Release runbook](docs/RELEASE_RUNBOOK.md): Checkout readiness, isolated terminal fixtures and one-command releases.
- [Public presentation](docs/PUBLIC_PRESENTATION_GUIDE.md) · [Public export](docs/PUBLIC_SOURCE_EXPORT_GUIDE.md) · [Org profile](docs/organization/profile/README.md) · [Privacy](PRIVACY.md) · [Contributing](CONTRIBUTING.md): Brand, sanitized exports and licensing.
- [Terminal UI KB](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [Embedded terminal KB](docs/EMBEDDED_TERMINAL_KNOWLEDGE_BASE.md) · [Sidebar resize](docs/design/SIDEBAR_RESIZE_DESIGN.md): TUI sidebar/splits/focus/shortcuts, `tmux -C` control channels and visual acceptance.
- [Session scanning KB](docs/SESSION_SCANNING_KNOWLEDGE_BASE.md) · [Cross-runtime handoff KB](docs/CROSS_RUNTIME_HANDOFF_KNOWLEDGE_BASE.md) · [New runtime onboarding KB](docs/NEW_RUNTIME_ONBOARDING_KNOWLEDGE_BASE.md): SeshKit boundary, adapters and handoff/launch plans.
- [Performance KB](docs/PERFORMANCE_KNOWLEDGE_BASE.md) · [Memory budgets](docs/design/MEMORY_OPTIMIZATION_DESIGN.md) · [Observability KB](docs/OBSERVABILITY_KNOWLEDGE_BASE.md) · [TCC KB](docs/TCC_KNOWLEDGE_BASE.md): Latency, RSS budgets, diagnostics and macOS permissions.
- [Remote KB](docs/REMOTE_KNOWLEDGE_BASE.md) · [Mobile data plane](docs/design/MOBILE_REMOTE_DATA_PLANE_DESIGN.md) · [Mobile actions](docs/design/MOBILE_SESSION_ACTIONS_DESIGN.md) · [Remote gateway](docs/design/REMOTE_GATEWAY_ARCHITECTURE_DESIGN.md): Encrypted remote transport, streaming and gateway architecture.
- [Delegation design](docs/design/AGENT_SESSION_DELEGATION_DESIGN.md) · [Hosted lifecycle](docs/design/HOSTED_SESSION_LIFECYCLE_DESIGN.md) · [Session identity](docs/design/PI_SESSION_IDENTITY_EXTENSION_DESIGN.md) · [Bundled skills](docs/design/BUNDLED_AGENT_SKILLS_DESIGN.md) · [SKILL](docs/SKILL.md): Agent control, [model selection](docs/design/AGENT_SESSION_DELEGATION_DESIGN.md#fresh-creation-and-model-selection), lifecycle and CLI contracts.
- [Plugin architecture](docs/design/PLUGIN_ARCHITECTURE_DESIGN.md) · [Plugin dev guide](docs/PLUGIN_DEVELOPMENT_GUIDE.md) · [Workflow design](docs/design/CORRAL_WORKFLOW_DESIGN.md) · [Plan runner](docs/design/CORRAL_PLAN_RUNNER_DESIGN.md) · [Ideas mixed input](docs/design/IDEAS_MIXED_INPUT_DESIGN.md) · [Web task butler](docs/design/WEB_TASK_BUTLER_DESIGN.md): External plugins and orchestration.
- [Session title](docs/design/SESSION_TITLE_DESIGN.md) · [Windows compat](docs/design/WINDOWS_COMPATIBILITY_DESIGN.md): Title generation/sync and native Windows (`psmux`) support.

## 架构与产品硬约束

- **扫描与身份**：会话解析唯一真源在 SeshKit；全局唯一键为「运行时 + 会话 ID」（禁退回纯 ID）；保留 `PROMPT_MARKER` 原文过滤（禁翻译）。标题语言跟用户提问主语言（不跟界面语言，禁走 i18n）。
- **TUI 与会话预览**：唯一界面为左栏会话列表 + 右栏（最多 4 格内嵌终端，禁恢复全屏预览）。外部运行会话（`live` 且无托管）仅静态预览，**禁弹确认框或另起恢复进程**（2026-08-08 裁定）。共享布局库 `~/.cache/corral/sidebar-layout.sqlite3` 须事务内重读叠加，禁整份快照覆盖写。侧边栏视觉/三态筛选/关注圆点（黄>绿>红>无，同源 `resolve_active_marker`）/四档时间亮度/会话组/置顶（`Ctrl+P` 与 `Ctrl+F` 全局同级，禁恢复命令面板）/日期桶与 `OlderStackCard` 完整契约见 `docs/TERMINAL_UI_KNOWLEDGE_BASE.md`。
- **Agent 查询与控制**：只读查询（`list`/`search`/`show`/`export`/`share`/`context`/`plan continue`/`describe`/`diagnose`）禁启动会话或发指令；`--limit` 为单运行时扫描深度、`--top` 为返回条数、`--compact` 同时紧凑 JSON 与精简字段。Agent 控制与查询分离，通用控制提取至 `~/Codes/SeshCtl`（不把普通控制绕道厂商 ACP/SDK）。改命令参数须同步 `corral describe`、`docs/SKILL.md` 和 `docs/MAINTAINER_GUIDE.md`。
- **保活、内嵌与回收**：保活与内嵌（`corral-tmux` / `tmux -C` 控制通道）为运行时无关层，适配器禁感知 tmux；tmux 为 TUI/直启硬依赖（只读子命令除外）。直启子命令默认进 TUI 托管并立即登记占位卡，转正时同步迁移选中态与分屏键。环境变量新名 `CORRAL_*`，旧名 `SC_*` 一律保留兜底读取；`CORRAL_TITLE_GENERATOR` / `SC_TITLE_GENERATOR` 已退役禁加回。静默自动回收默认开启（2026-09-29 裁定，保护 working/waiting/viewed/pinned/attached；`CORRAL_RECLAIM=0` 可关）。
- **权限放行与模型默认**：默认跳过全部权限问询是既定产品默认（2026-08-01 拍板，禁改默认关或以安全为由再征询；仅运行时自身硬拒绝时省略，旧版不支持按升级处理 2026-08-04），声明于适配器 `auto_approve_args` 禁硬编码散落。模型/推理默认由用户拥有，Corral 继承运行时默认（例外：显式直启参数、Agent 新建单次指定、`CORRAL_TITLE_MODEL`）。
- **多版本兼容（永久，2026-10-31）**：核心启动路径（恢复/分叉/接力/新建/直启）不得只按单一版本 `--help` 写死 argv；新旧共存或缓存探测分流（禁每次启动 fork 探版本），注释写明实测版本并留双回归断言（2026-08-04 裁定仅限放行参数）。
- **跨语言迁移前置行为契约清单**：执行跨语言或核心运行时迁移前，先核对既有行为契约（进程自动回收、原生提问卡片契约、退出清理、静默保活），在测试矩阵补齐回归断言后再切换默认实现。
- **Coco 个人代理记忆（2026-12-18 拍板）**：记忆唯一真源在 `corral-rs` 守护进程侧（`corral-core/src/coco_memory.rs` 管 `~/.local/state/corral/coco/memory.sqlite3` WAL、`memory_audit_log`、密钥拦截、CJK bigram 检索与原子重绘只读投影 `AGENTS.md` 上限 25 条），统一经 `corral memory <remember|forget|list|search|get|audit|render>` CLI 与 `coco.memory.*` RPC 暴露给全部运行时及多端客户端；**禁止**把 Agent 记忆放在客户端 Swift 包里（`Corral/apple` 侧 `PersonalMarkdownMemory.swift` 已弃用），也禁止 Agent 直接手改 `AGENTS.md` 或全局 `~/.config/agentsync/AGENTS.md`。

## 开发、验证与发版

- **当前实现**：纯 Rust 单一 Workspace（`corral-rs/`，含 `corral-core` / `corral-tmux` / `corral-daemon` / `corral-remote` / `corral-cli` / `corral-tui`）；Python 仅保留于 `scripts/` 与 `plugins/smartlist/`。旧 Python `src/corral/`、`pickup` 入口与 `workflow` 插件已移除（禁加回）。
- **门禁验证**：改动后运行 `python3 scripts/ci-test.py`（执行 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、二进制冒烟与 `corral-tui-rs --demo --render-test 80x24 / --bench`；含源码+环境双指纹完整戳）。用户可见 UI / 终端 / 扫描改动须走真实界面/tmux/真实记录验收，截图与日志禁含真实会话正文。
- **提交与发版**：验证后提交推送自己改动至 `origin` 与 `github`，禁动其他 Agent 未提交文件；确认本机 `corral --version` 已加载新构建并在受影响端验收。发版一律走 `scripts/release.py`（[发版手册](docs/RELEASE_RUNBOOK.md)），禁手改版本文件或以 CI 队列代实际发布。
- **本地开发防 `MacCLISync` 回滚**：本机开发构建须将 `~/.local/bin/corral` 软链至 `target/release/corral-rs`（确认 `corral update --status --json` 为 `channel: "dev", editable_like: true`）；若仅通过 `install-local.sh` 复制旧版本号二进制，运行中的新版 `Corral.app` 会通过 `MacCLISync` 将其识别为旧版 `script` 渠道并在数十秒内静默覆盖回滚。

## 领域地图

<!-- 覆盖度复核基线：2026-12-14 · 纯 Rust 单一 Workspace（corral-rs）+ smartlist Python 插件 -->

| 领域 | 入口锚点 |
|------|---------|
| 终端界面（TUI） | `corral-rs/crates/corral-tui/src/{main.rs,app/,ui/,core/,infra/}` |
| 会话关注、布局与快照 | `corral-rs/crates/corral-core/src/{attention.rs,layout.rs,snapshot.rs}` · `docs/LOCAL_STATE_OWNERSHIP.md` |
| 会话全文搜索与查询 | `corral-rs/crates/corral-core/src/search.rs` · `corral-rs/crates/corral-cli/src/queries.rs` |
| 内嵌实时终端与 `tmux -C` | `corral-rs/crates/corral-tmux/src/lib.rs` · `corral-rs/crates/corral-tui/src/{infra/tmux.rs,core/vt.rs}` · `corral-rs/crates/corral-remote/src/terminal.rs` |
| 会话扫描与对话内容 | **真源 SeshKit**；`corral-rs/crates/corral-core/src/scanner.rs` · `corral-rs/crates/corral-daemon/src/lib.rs` · `docs/SESSION_SCANNING_KNOWLEDGE_BASE.md` |
| 跨助手接力、直启与控制 | `corral-rs/crates/corral-core/src/{handoff.rs,direct_launch.rs,identity.rs,control.rs,a2a.rs}` · `corral-rs/crates/corral-cli/src/{main.rs,runs.rs}` |
| 远程服务与协议 | `corral-rs/crates/corral-remote/src/` · `docs/REMOTE_KNOWLEDGE_BASE.md` |
| 后台守护（标题/回收/推送） | `corral-rs/crates/corral-daemon/src/{titlegen.rs,reclaim.rs,push.rs}` · `corral-rs/crates/corral-core/src/paths.rs` |
| 插件系统 | `corral-rs/crates/corral-core/src/plugins.rs` · `docs/design/PLUGIN_ARCHITECTURE_DESIGN.md` |
| 开源发布、CI 与隐私 | `scripts/{release.py,ci-test.py,build-dist.sh}` · `docs/RELEASE_RUNBOOK.md` · `.github/workflows/test.yml` · `PRIVACY.md` |

## 待补充知识库

（当前无待补充项；会话保活、标题补全、Agent 只读查询、直启、开源发布仍以维护指南 / SKILL 为主，需要独立知识库时再登记。）
