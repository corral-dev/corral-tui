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
| `~/.config/corral/model-overrides.json` / `model-runtime-defaults.json` / `model-pending-switches.json` | 单会话模型覆盖、按运行时记住的默认模型/推理档位与工作态延迟收敛队列 | `corral-remote::model_switch`（`session.setModel` / `session.new` / `push.rs` / `session_actions.rs`） | `corral-remote`（`session.get`/`watch`/`models`/`new`/`input.*`） | JSON 键值表，缺省容错；离线优先期望态：`working` 态先落盘延迟队列并在空闲或下轮输入前自动收敛。当前模型只认结构化会话级证据（运行时历史和已确认切换；Pi session identity 的 active claim 在启动、model/effort 变更与心跳中通过 `ctx` 可选上报 `modelProvider` / `modelId` / `thinkingLevel`，精确绑定实例与会话），禁止终端文本、默认值或目录猜测；pending 期望态不是活跃模型，全局默认仅用于启动/选择器，未知时统一显示中性的可点击 `Model` / `模型` 入口 |

## 2. SQLite 统一约定

1. **读写分离与零写放大只读打开**：所有只读查询（尤其是 TUI 渲染/刷新、扫描与注意力信号检测路径）必须使用 `OpenFlags::SQLITE_OPEN_READ_ONLY`，不触发文件创建或 schema 写锁；当目标库不存在非空 `-wal`/`-journal` 侧车文件（包含 0 字节残余 `-wal`）时，统一以 `mode=ro&immutable=1` 打开（`seshkit-core::parsers::open_sqlite_ro_low_io`、`corral-core::attention_signals::open_sqlite_ro`），避免 macOS APFS 上每次冷开重写 32 KB `-shm` 导致 ~36 KB/次写放大。
2. **WAL、连接复用、事务化冷初始化与超时**：所有写入连接必须先设 `busy_timeout >= 500ms`（布局/关注/元数据缓存库 `>= 1500ms`），写事务使用 `BEGIN IMMEDIATE` 避免读写升级死锁，空 diff 轮询跳过空写事务；常驻后台路径（`SessionMetaCache`、`SearchCacheDb`）按 `(dev, ino)` 校验复用连接，避免每次轮询关闭最后连接触发 WAL close-checkpoint 删除重建 `-wal`/`-shm`；冷库建表遵循共享 [Concurrent SQLite cold-start initialization](~/.config/agentsync/docs/BACKEND_DATA_INTEGRITY_GUIDE.md#concurrent-sqlite-cold-start-initialization)。
3. **单一逻辑入口与快照落盘节流**：`corral-tui` 与 `corral-remote` 统一复用 `corral-core::layout::LayoutStore`、`corral-core::attention`、`corral-core::host_viewers` 和 `corral-core::paths`；`corral-daemon` 将 `sidebar-snapshot.json` 拆分为 UI 可见字段哈希（立即原子写）与纯字节数/亚分钟 mtime 漂移（立即更新进程内缓存，磁盘落盘按 30s 节流），外部共享库缓存键（`antigravity_cache_stamp`、`evidence_cache_sig`）严格按单会话行状态计算，禁止混入全局 `-wal` mtime 触发全量级联失效。

## 3. 托管回收保护与 Socket 隔离

- `corral-daemon::reclaim` 遵守 `CORRAL_RECLAIM=0` / `SC_RECLAIM=0` 禁用开关，并保护活跃视口租约（`host-viewers.sqlite3`）、已附着会话（`#{session_attached}`）、置顶会话（`sidebar-layout.sqlite3`）以及 `working`/`waiting` 关注态会话（`session-attention.sqlite3`）。
- 当环境变量 `CORRAL_TMUX_SOCKET` 非空时，`corral-core::scanner::list_hosted_tmux_sessions()` 与 `corral-daemon::reclaim` 均严格仅操作该显式 socket，不再追加默认 `corral`/`session-control` socket，避免隔离环境读取或回收宿主会话。

<!-- 该文档整理/压缩于 2026-12-06 -->
