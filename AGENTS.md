<!-- managed:inherited-agents:start -->
<!-- source: ~/Codes/Corral/AGENTS.md -->
# Corral

终端会话接力 CLI，支持跨 Claude Code / Codex / OpenCode / Cursor / Pi / Antigravity 会话恢复与接力（Kimi 兼容实现 dormant：保留、不维护、无界面入口）。

通用工程规范：[Swift 规范](~/Codes/_standards/swift.md) · [Go 规范](~/Codes/_standards/go.md) · [Python 规范](~/Codes/_standards/python.md)（脚本与 Python 插件）

## 文档导航

Read only the relevant section (via TOC/anchor) of documents whose described content applies before deciding or changing behavior; do not read 200+ KB knowledge bases end-to-end for localized fixes.

- [Agent workflow](~/Codes/Corral/cli/docs/AGENT_WORKFLOW_GUIDE.md): Readiness, resource ownership, resumable delivery and checkpoints.
- [Corral workflow orchestration](~/Codes/Corral/cli/docs/design/CORRAL_WORKFLOW_DESIGN.md): **Removed** workflow direction (plugin + Mac DAG UI deleted 2026-12-14), Skill-style capability-to-model index, and sleep-time memory pivot notes.
- [Corral plan runner](~/Codes/Corral/cli/docs/design/CORRAL_PLAN_RUNNER_DESIGN.md): Upfront general-purpose planning (`corral planner`), dynamic role DAG, Anthropic-style JSON E2E acceptance cases, Rust control plane (`corral-planner` + `planner.*` RPC), and embedded responsive `WKWebView` (Mac + iPhone, consuming `@caozc/grove-dag-canvas`).
- [Plugin architecture & core decoupling](~/Codes/Corral/cli/docs/design/PLUGIN_ARCHITECTURE_DESIGN.md): External plugin model (`plugin.json`, `corral plugin`, Homebrew-safe storage), Core extension contracts, client UI and `plugin.*` RPC.
- [Smart session list plugin](~/Codes/Corral/cli/docs/design/SMART_SESSION_LIST_DESIGN.md): `smartlist` external plugin backend, dynamic domain areas with hysteresis, three-tier LLM pipeline and `smartlist.*` stdio RPC.
- [Product task routing](~/Codes/Corral/cli/docs/PROJECT_TASK_ROUTING_GUIDE.md): Cross-component preconditions and investigation routes.
- [Release runbook](~/Codes/Corral/cli/docs/RELEASE_RUNBOOK.md): One-command CLI, Mac and iPhone releases: scope, gates, failure recovery and private config.
- [CLI instructions](~/Codes/Corral/cli/AGENTS.md): Terminal UI, runtime integration, local development and CLI delivery.
- [Local state ownership](~/Codes/Corral/cli/docs/LOCAL_STATE_OWNERSHIP.md): Single-writer ownership table and SQLite WAL / `busy_timeout` conventions for local cache/control files.
- [Agent recall search engine](~/Codes/Corral/cli/docs/design/AGENT_RECALL_SEARCH_DESIGN.md): Local-first hybrid (CJK+Code FTS5 BM25 + `model2vec-rs` int8 vectors) agent session recall (`corral recall`), Turn-Pair chunking, pitfall boosting and `agent-search-v1.sqlite3`.
- [Apple instructions](~/Codes/Corral/apple/AGENTS.md): Shared iPhone/Mac client, native UI, signing and device delivery.
- [App Store checklist](~/Codes/Corral/docs/APP_STORE_CHECKLIST.md): iOS & Mac App Store readiness, CorralMacStore sandbox target, privacy manifest and review prep.
- [Relay instructions](~/Codes/Corral/relay/AGENTS.md): Encrypted relay service, APNs and self-hosting.
- [Public presentation](~/Codes/Corral/cli/docs/PUBLIC_PRESENTATION_GUIDE.md): Approved identity, brand assets and sanitized captures.
- [Independent UI annotation](~/Codes/_standards/workspace-docs/IOS_UI_ANNOTATION_COMPONENT_DESIGN.md): Independent EditHere core and optional Corral adapter boundary.
- [Remote protocol](~/Codes/Corral/cli/docs/REMOTE_KNOWLEDGE_BASE.md): Pairing, relay/security boundaries, message delivery and multi-runtime acceptance.
- [Mobile data plane](~/Codes/Corral/cli/docs/design/MOBILE_REMOTE_DATA_PLANE_DESIGN.md): History loading, live data isolation, chat streaming, question state and reconnect recovery.
- [Managed session identity](~/Codes/Corral/cli/docs/design/PI_SESSION_IDENTITY_EXTENSION_DESIGN.md): Pi/Codex ownership, claims, plugins and legacy migration.
- [Completion notifications](~/Codes/Corral/cli/docs/design/AGENT_COMPLETION_NOTIFICATIONS_DESIGN.md): Completed/interrupted evidence, preferences/sounds, deduplication and delivery.
- [Deep links](~/Codes/Corral/cli/docs/design/DEEP_LINK_DESIGN.md): `corral://session/<corral_id>?host=<8-char>` URL routing across Mac, iPhone, CLI (`link`/`open`/outputs), TUI, and `session.get`.
- [Coco personal assistant](~/Codes/Corral/apple/docs/design/PERSONAL_AGENT_PROACTIVE_COMMUNICATION.md): Coco full-autonomy architecture, single-thread/multi-loop timeline, daemon proactive triage & push, shared memory, legacy retirement, and Mac/iPhone/MAS parity.
- [Activity card (agentflex)](~/Codes/Corral/cli/docs/design/SHAREABLE_WRAP_CARD_DESIGN.md): `corral wrap` history, owner decisions, standalone agentflex card (npx/Rust/SeshKit/Windows) and `corral flex`.
- [Historical multi-agent report](~/Codes/Corral/docs/2026-08-16-多助手会话专项汇报.md): Single-day archive, not current behavior authority.
- [UI change-request adapter](~/Codes/Corral/docs/design/IOS_UI_CHANGE_REQUEST_DESIGN.md): Corral's optional adapter for independent UI annotation.

## 组件一览

| 目录 | 技术栈 | 状态 |
|---|---|---|
| `cli/` | Rust（`corral-rs` 单一 Workspace，含 TUI/Daemon/Remote/CLI） | 活跃 |
| `apple/` | SwiftUI | 活跃 |
| `relay/` | Go | 活跃（零知识中继 + APNs）Remote：`ssh://git@forgejo.caozc.top:2222/Max/corral-relay.git` |

## SeshKit and Corral ownership

- Before changing session behavior, identify the owning layer; a symptom in Corral does not make it Corral-owned.
- **SeshKit (`~/Codes/SeshKit`) owns native history & session semantics:** runtime formats, session/message extraction, real timestamps, native completion/error evidence, normalized schemas, projections and incremental readers. Fix upstream with tests; never duplicate in Corral or Apple clients.
- **Corral owns product behavior:** target selection, launch/resume/handoff policy, managed-session claims, hosting, titles, attention/notification policy, product caches, remote transport, and client UI/filtering/grouping. Generic launch/input/lifecycle/durable execution extracts to `~/Codes/SeshCtl` via explicit host adapters ([delegation design](~/Codes/Corral/cli/docs/design/AGENT_SESSION_DELEGATION_DESIGN.md#reusable-control-extraction-and-acp-owner-approved-2026-10-30)). Consume SeshKit's normalized evidence; never add a second parser/executor.
- Keep dependency direction **Corral → SeshKit** (never reverse); Corral's allowlist does not narrow SeshKit's runtime support.
- Upstream fix flow: publish versioned SeshKit artifact, update Corral pin, invalidate derived caches via provider version, verify host + clients ([session scanning KB](~/Codes/Corral/cli/docs/SESSION_SCANNING_KNOWLEDGE_BASE.md)).

## 领域地图

<!-- 覆盖度复核基线：2026-12-05 · 纯 Rust 单一 Workspace（corral-rs）+ SwiftUI（apple）+ Go（relay） -->

| 领域 | 入口锚点 |
|------|---------|
| 终端界面（TUI） | `cli/corral-rs/crates/corral-tui/src/{main.rs,app/,ui/,core/,infra/}` |
| 会话关注状态与布局 | `cli/corral-rs/crates/corral-core/src/{attention.rs,layout.rs,snapshot.rs}` · `cli/docs/LOCAL_STATE_OWNERSHIP.md` |
| 会话全文搜索 | `cli/corral-rs/crates/corral-core/src/search.rs` · `cli/corral-rs/crates/corral-cli/src/queries.rs` |
| 内嵌实时终端与 `tmux -C` | `cli/corral-rs/crates/corral-tmux/src/lib.rs` · `cli/corral-rs/crates/corral-tui/src/{infra/tmux.rs,core/vt.rs}` · `cli/corral-rs/crates/corral-remote/src/terminal.rs` |
| 会话扫描与对话内容 | **真源 SeshKit**（`~/Codes/SeshKit` / `seshkit-core`）；`cli/corral-rs/crates/corral-core/src/scanner.rs` · `cli/corral-rs/crates/corral-daemon/src/lib.rs` · `cli/docs/SESSION_SCANNING_KNOWLEDGE_BASE.md` |
| 跨助手接力与直启 | `cli/corral-rs/crates/corral-core/src/{handoff.rs,direct_launch.rs}` · `cli/corral-rs/crates/corral-cli/src/main.rs` |
| 托管会话身份与控制 | `cli/corral-rs/crates/corral-core/src/{identity.rs,control.rs,a2a.rs}` · `cli/corral-rs/crates/corral-cli/src/runs.rs` · `cli/docs/design/PI_SESSION_IDENTITY_EXTENSION_DESIGN.md` |
| 路径、缓存与标题补全 | `cli/corral-rs/crates/corral-core/src/paths.rs` · `cli/corral-rs/crates/corral-daemon/src/{titlegen.rs,reclaim.rs,push.rs}` |
| 插件系统 | `cli/corral-rs/crates/corral-core/src/plugins.rs` · `cli/docs/design/PLUGIN_ARCHITECTURE_DESIGN.md` |
| 手机远程接力（开发机侧） | `cli/corral-rs/crates/corral-remote/src/` · `cli/docs/REMOTE_KNOWLEDGE_BASE.md`（公开默认关中继、无维护者域名） |
| Apple 客户端（iPhone + Mac） | `apple/` · `apple/AGENTS.md` · `apple/{Shared/,macOS/}` · `apple/docs/UI_DESIGN_KNOWLEDGE_BASE.md` · `apple/docs/design/MACOS_CLIENT_DESIGN.md`（局域网优先；开源/自编译版禁内置共享中继） |
| 零知识中继与 APNs | `relay/` · `relay/docs/PROTOCOL_V2.md` · 自建见 `relay/README.md`；多租户公网运维仅在私有 agentsync |
| 原生 Windows 支持（`psmux`） | `cli/docs/design/WINDOWS_COMPATIBILITY_DESIGN.md` · `cli/install.ps1` |
| 开源发布、安装与版本同步 | `cli/scripts/{release.py,build-dist.sh,publish-release.sh}` · `cli/docs/RELEASE_RUNBOOK.md` · `cli/install.sh` · `apple/macOS/Updates/MacCLISync.swift` |
| CI 流水线与自检 | `cli/.github/workflows/test.yml` · `cli/scripts/ci-test.py` · `cli/.githooks/pre-push` · `cli/selftest.sh` |
| 隐私与本地数据边界 | `cli/PRIVACY.md` |

## 待补充知识库

（当前无待补充项；开源自建中继看 `relay/README.md`；维护者公网运维只在私有 agentsync，禁止当开源默认地址。覆盖度扫描必须跳过 `apple/.derivedData*`。）

<!-- project-owned: runtime-support -->
## 三端行为同步与分级闭环

Mac、iPhone、TUI 三端共享同一套产品行为契约。按改动影响面分两档执行同步与验收：

- **T1 纯单端外壳 / 局部样式改动**（仅改 `apple/macOS/`、`apple/iOS/`、`corral-tui/` 单个外壳视图的布局、配色或平台专属交互，不改变任何跨端产品规则、共享逻辑、协议或状态机）：仅对受影响端编译、跑对应单测并做真实窗口验收交付（Mac 优先走 `dev-run plan --intent build` + `python3 scripts/mac_verify.py --scenario <name>`），免除三端同步与全 6 运行时矩阵验。
- **T2 跨端行为、共享层、协议与状态机改动**（凡新增/修改/重构/修复任一端的功能逻辑、列表投影/排序/分组/折叠/筛选、状态圆点、关注与未读、会话/分屏操作，或改动 `cli/`、`SeshKit`、`apple/Shared/`）：**默认必须在同回合同步覆盖 Mac、iPhone、TUI 三端**，仅在用户显式限定单端或某端无此能力时例外：
  - **逐端代码对照与回归**：Apple（`apple/Shared/`、`apple/macOS/`、`apple/iOS/`）与 TUI（`cli/corral-rs/crates/corral-tui/`）分属两套实现，改动或重构一端时必须打开另一端对应实现逐项核对行为等价性，并在各改动端补齐对应回归测试，禁止只改一端或假设另一端天然一致。
  - **分层交付与逐端结论**：`cli/` / `SeshKit` 改动须在受影响端验收；`apple/Shared/` 改动覆盖 iPhone 与 Mac，两端均须真机/真窗验收并一起安装（iPhone 走 `ios-deliver`，Mac 本机安装；`#if os(...)` 与 `Shared/UI/Platform/` 仅影响单端）。所有 T2 交付必须逐一写明 **Mac / iPhone / TUI** 三端结论（已同步 / 已一致 / 无此功能 / 用户限定单端）。

## 运行时支持（Corral 产品边界，永久）

- **活跃 allowlist（仅 6 个）**：Claude Code、Codex、OpenCode、Cursor、Pi、Antigravity；新增须用户显式决策。
- **全运行时排查、修复与闭环验收（适用于 T2 运行时控制/扫描/投递/模型切换改动）**：Corral 中任一运行时出现同类问题时，必须先全量排查全部 6 个活跃运行时并一并修复，修复完成后对全部已安装的活跃运行时逐一做实机端到端验证；纯单端外壳 UI 修复（T1）不触发全运行时矩阵。个别运行时无对应能力或未安装时写明原因。
- **Kimi dormant**：源码/磁盘/历史文件保留不删，但不维护、不新增功能、不在任何用户可见入口出现（新建/选择器/筛选/接力/恢复/列表/详情均隐藏）；程序化兼容调用可保留。
- **中间层边界（永久，2026-11-27 机主裁定）**：Corral 作为运行时无关中间层，**禁止把 Corral 能力做成各运行时的插件、Hook 或扩展**（Claude Code Hook / Pi Extension / OpenCode Plugin 等）；唯一存量例外是 Pi 的 `corral-session-identity`（见 `PI_SESSION_IDENTITY_EXTENSION_DESIGN.md`）。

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
- [Plugin architecture](docs/design/PLUGIN_ARCHITECTURE_DESIGN.md) · [Plugin dev guide](docs/PLUGIN_DEVELOPMENT_GUIDE.md) · [Workflow design](docs/design/CORRAL_WORKFLOW_DESIGN.md) · [Plan runner](docs/design/CORRAL_PLAN_RUNNER_DESIGN.md) · [Web task butler](docs/design/WEB_TASK_BUTLER_DESIGN.md): External plugins and orchestration.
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
- **macOS 本地安装与防本地网络权限反复弹窗（硬约束）**：禁止直接复制或软链未签名的 `target/release/corral-rs` 到 `~/.local/bin/corral`（Cargo 每次编译都会生成随机 `adhoc,linker-signed` 哈希 `corral_rs-<hash>`，导致 macOS 每次更新必重弹本地网络权限）。本地构建安装必须统一走 `bash scripts/dev-install.sh`（经 `corral-rs/scripts/package-macos-host-app.sh` 组装并 Developer ID 签名 `~/Library/Application Support/Corral/CorralHost.app`，Bundle ID `com.caozc.corral.host`，注册 LaunchServices，并由 LaunchAgent 固定指向该 `.app` 内的 `Contents/MacOS/corral`）。如需开发态防 `MacCLISync` 回滚，请确保本地 `Cargo.toml` 版本不低于运行中的 `Corral.app` 或在环境中显式设置 `CORRAL_CHANNEL=dev`。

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
