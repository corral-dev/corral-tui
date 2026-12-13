# Corral 本地状态文件所有权与并发契约

> 生效日期：2026-12-05 · 适用于纯 Rust 单一工作区（`corral-rs`：`corral-core` / `corral-tmux` / `corral-daemon` / `corral-remote` / `corral-cli` / `corral-tui`）与上游 `seshkit-core` / `seshctl-core`。

## 1. 单一写入者所有权表

| 文件路径 | 逻辑用途 | 单一写入者（权威写路径） | 只读消费者 | 并发 / 原子性约定 |
|---|---|---|---|---|
| `~/.cache/seshkit/session-list-v1.sqlite` | SeshKit 跨 6 运行时 `SessionMetaCache` 派生元数据索引 | `seshkit-core`（由 `corral-daemon` / `corral-cli` 扫描调用触发） | `corral-core::scanner`、`corral-tui`、`corral-remote`、`agentflex` | SQLite `journal_mode=WAL` + `synchronous=NORMAL` + `busy_timeout >= 1500ms`；禁止 Corral 直接写表 |
| `~/.cache/corral/sessions.sqlite3` | Corral 历史/派生会话索引缓存（兼容旧路径） | `corral-core::scanner` / `corral-daemon` | `corral-cli`、`corral-remote` | SQLite `WAL` + `busy_timeout >= 1500ms`；以 `session-list-v1.sqlite` + `sidebar-snapshot.json` 为主真源 |
| `~/.config/corral/control/runs.sqlite3` | `seshctl-core` 托管执行与 A2A 委派 Run 状态机 | `seshctl-core`（经 `corral-cli run ...` / `corral-core::control` / `corral-remote`） | `corral-tui::infra::control`、`corral-cli`、`corral-daemon` | SQLite `WAL` + `BEGIN IMMEDIATE` + `busy_timeout >= 1500ms`；外部仅允许 `SQLITE_OPEN_READ_ONLY` 查询 |
| `~/.cache/corral/sidebar-layout.sqlite3` | 侧栏置顶、分屏分组（`split_group`）、TUI 侧栏宽度/可见性偏好与 `revision` | `corral-core::layout::LayoutStore`（`corral-tui`、`corral-remote` 与 `corral-daemon` provisional→canonical 键迁移统一复用同一写路径） | `corral-tui`、`corral-remote`（`layout.*` RPC） | SQLite `WAL` + `synchronous=NORMAL` + `BEGIN IMMEDIATE` + `busy_timeout = 1500ms`；每次变更递增 `layout_meta.revision` |
| `~/.cache/corral/session-attention.sqlite3` | 会话关注态（`waiting`/`working`/`unread`）、已读水位（`session_views`）、冷历史尾部证据签名缓存（`attention_evidence_cache`）与去重通知状态 | `corral-core::attention` + `corral-core::attention_signals`（`corral-daemon` 同步快照状态；`corral-tui`/`corral-remote` 通过 `mark_session_read` 写已读） | `corral-tui`、`corral-remote`、`corral-cli` | SQLite `WAL` + `synchronous=NORMAL` + `busy_timeout >= 1500ms`；读路径统一使用 `SQLITE_OPEN_READ_ONLY` |
| `~/.cache/corral/host-viewers.sqlite3` | 多端共享托管 tmux pane 的视口租约（桌面 TUI / Mac / iOS 活跃尺寸仲裁，最新 `used_at` 胜出，同值取更宽更高） | `corral-core::host_viewers`（`corral-tui` 与 `corral-remote` 统一复用，按 `viewer_id` 分行隔离；后台续租传 `bump_used_at = false` 绝不抢焦点，断连/退出自动归还给剩余活跃客户端） | `corral-daemon::reclaim`、`corral-remote`、`corral-tui` | SQLite `WAL` + `synchronous=NORMAL` + `busy_timeout = 500ms`；自动清理死 PID 与超时租约（30s），小于 `40×10` 撤回投票 |
| `~/.cache/corral/sidebar-snapshot.json` | 侧栏最新会话快照（供 TUI kqueue 监听与快速冷启动） | `corral-daemon`（与 `corral-cli scan --write` 显式刷新） | `corral-tui`、`corral-remote`、`corral-cli` | 原子写（同目录临时文件 + `fs::rename`），避免读者看到半截 JSON |
| `~/.cache/corral/search-index.sqlite3` | 全文搜索持久化派生正文索引（压缩清理后消息行 + 文件/会话签名，供 `ConversationIndex` 重启秒恢复） | `corral-core::search_index::SearchCacheDb`（`corral-rs serve` 后台预热与增量刷新、`corral-tui` 复用） | `corral-remote`、`corral-tui`、`corral-cli` | SQLite `WAL` + `synchronous=NORMAL` + `BEGIN IMMEDIATE` + `busy_timeout >= 1500ms`；遵循 `CORRAL_CACHE_DIR` / `CORRAL_CACHE=0` / `CORRAL_CACHE_MAX_MB`（默认 128 MiB LRU），损坏/锁竞争自动降级为未命中 |
| `~/.cache/corral/agent-search-v1.sqlite3` | Agent 混合会话检索派生索引（Turn-Pair 分块 + CJK/Code FTS5 + `model2vec-rs` int8 本地向量） | `corral-core::recall::RecallStore`（由 `corral recall index` / 后台增量索引写入） | `corral-cli`（`corral recall` / `status`） | SQLite `WAL` + `synchronous=NORMAL` + `BEGIN IMMEDIATE` + `busy_timeout = 3000ms`；读路径严格 `SQLITE_OPEN_READ_ONLY`；本地模型缓存隔离在 `~/.cache/corral/models/` |
| `~/.cache/corral/titles.json` | 后台生成的会话人类可读标题缓存 | `corral-daemon::titlegen` | `corral-tui`、`corral-remote`、`corral-cli` | 原子写（同目录临时文件 + `fs::rename`），读者缺省容错 |
| `~/.config/corral/model-overrides.json` / `model-runtime-defaults.json` / `model-pending-switches.json` | 单会话模型覆盖、按运行时记住的默认模型/推理档位与工作态延迟收敛队列 | `corral-remote::model_switch`（`session.setModel` / `session.new` / `push.rs` / `session_actions.rs`） | `corral-remote`（`session.get`/`watch`/`models`/`new`/`input.*`） | JSON 键值表，缺省容错；离线优先期望态：`working` 态先落盘延迟队列并在空闲或下轮输入前自动收敛 |

## 2. SQLite 统一约定

1. **读写分离**：所有只读查询（尤其是 TUI 渲染/刷新路径）必须使用 `OpenFlags::SQLITE_OPEN_READ_ONLY`，不触发文件创建或 schema 写锁。
2. **WAL、事务化冷初始化与超时**：所有写入连接必须先设 `busy_timeout >= 500ms`（布局/关注库 `>= 1500ms`），写事务使用 `BEGIN IMMEDIATE` 避免读写升级死锁；冷库建表遵循共享 [Concurrent SQLite cold-start initialization](~/.config/agentsync/docs/BACKEND_DATA_INTEGRITY_GUIDE.md#concurrent-sqlite-cold-start-initialization)（先查 `journal_mode` 再切 WAL、检查最后一张表 `pinned_session`、DDL 包裹在 `BEGIN IMMEDIATE ... COMMIT` 并对 `SQLITE_BUSY`/`SQLITE_LOCKED` 有限退避重试，`LayoutStore::open_rw` 已通过 6 线程 × 8 写并发回归验证）。
3. **单一逻辑入口**：`corral-tui` 与 `corral-remote` 不再各自手写 `sidebar-layout.sqlite3`、`session-attention.sqlite3` 或 `host-viewers.sqlite3` 的 SQL；统一复用 `corral-core::layout::LayoutStore`、`corral-core::attention`、`corral-core::host_viewers` 和 `corral-core::paths`。

## 3. 托管回收保护与 Socket 隔离

- `corral-daemon::reclaim` 遵守 `CORRAL_RECLAIM=0` / `SC_RECLAIM=0` 禁用开关，并保护活跃视口租约（`host-viewers.sqlite3`）、已附着会话（`#{session_attached}`）、置顶会话（`sidebar-layout.sqlite3`）以及 `working`/`waiting` 关注态会话（`session-attention.sqlite3`）。
- 当环境变量 `CORRAL_TMUX_SOCKET` 非空时，`corral-core::scanner::list_hosted_tmux_sessions()` 与 `corral-daemon::reclaim` 均严格仅操作该显式 socket，不再追加默认 `corral`/`session-control` socket，避免隔离环境读取或回收宿主会话。

<!-- 该文档整理/压缩于 2026-12-06 -->
