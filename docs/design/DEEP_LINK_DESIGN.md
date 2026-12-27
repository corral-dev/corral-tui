# Corral 应用超链接（Deep Link）设计

> **状态**：已定案并实施（Phase 1：`corral://` 自定义协议）
> **覆盖端**：Daemon / CLI / TUI（`cli/`）+ Mac / iPhone（`apple/`）

---

## 1. 目标

点击任意一条 Corral 超链接（来自外部笔记、文档、聊天工具、终端 OSC 8 超链接，或 Corral 内部 Agent / Coco 的 Markdown 回复），即可直接唤起 Corral 并跳转到对应开发机的目标会话；同时 CLI 子命令输出与三端界面均原生携带/支持一键复制该链接，形成完整闭环。

---

## 2. 协议与 URL 规范（Phase 1）

### 2.1 Scheme
复用全端已注册的自定义协议 `corral://`（无需公网域名与 AASA，离线及开源自建用户均可直接使用；Universal Links `https://` 作为后续按需扩展项，不纳入 Phase 1）。

### 2.2 路由结构
1. **配对链接（存量兼容）**
   - `corral://pair?v=2&n=...&k=...&c=...[&r=...][&l=...][&p=...][&pr=...]`
2. **会话直达链接（新增）**
   - 标准生成格式：`corral://session/<corral_id>?host=<host_id前8位>`
   - 示例：`corral://session/codex:nk5wt3ph?host=a1b2c3d4`
   - 兼容解析：
     - 路径支持 `<corral_id>`（如 `codex:nk5wt3ph`）或完整 `<runtime>:<session_id>`（兼容 percent-encoding）
     - 也支持通过 query `?key=<ref>` 传参
     - `host` 参数可选：支持 8 位以上前缀或完整 `host_id`；纯本地未初始化 `remote.json` 时省略 `host`
     - 预留可选查询参数：`view=chat|terminal`、`mode=split`（Mac 分屏打开）
3. **Coco 入口（新增）**
   - `corral://coco[?host=<host_id前8位>]`

### 2.3 安全边界
- `corral://session/...` 与 `corral://coco` **严格只读导航**：仅聚焦窗口、切换开发机、打开目标会话/视图，绝不通过 URL 参数自动发送消息、执行终端命令或触发修改/删除类操作。

---

## 3. 解析与路由策略

### 3.1 Daemon 侧（`session.get`）
- `corral-remote` 的 `session.get` 除现有 canonical `runtime:session_id` 与 hosted alias 外，新增对 `corral_id`（`<runtime>:<8-char Crockford Base32>`）的解析支持：
  1. 先查 `SidebarSnapshot` / `SearchService` 缓存中匹配 `corral_id` 的会话；
  2. 未命中时扫描历史会话并按 `corral_id::matches_corral_id` 精确反查；
  3. 命中后返回完整 `SessionSummary`（包含 canonical `key`、`corral_id` 等）。

### 3.2 Apple 客户端（Shared / Mac / iPhone）
- 共享解析器 `CorralDeepLink`（位于 `apple/Shared/Core/Protocol/CorralDeepLink.swift`）：
  - 统一分发 `pair(PairingPayload)`、`session(SessionTarget)`、`coco(hostHint: String?)`；
  - 提供 `CorralDeepLink.sessionURL(for:hostID:view:split:)` 统一生成标准链接（Mac / iPhone 共用）。
- **多机定位规则**：
  1. 若 URL 携带 `host`：按完整 `hostID` 或前缀（不区分大小写，至少 6 位，默认生成 8 位）匹配已配对开发机；未找到或前缀歧义时弹出明确提示，不静默失败。
  2. 若 URL 未携带 `host`：
     - 仅配对 1 台开发机 → 直接路由到该机；
     - 多台开发机 → 先查当前选中开发机的本地会话缓存；未命中则扫描其他已配对开发机的 `SessionListCache`，若唯一命中则切换至该开发机；否则在当前选中开发机走远端 `session.get` 兜底查询。
- **Mac 行为**：
  - 主窗口使用单实例 `Window(id: "main")` 并配置 `.handlesExternalEvents(matching: ["*"])`（Settings 窗不抢外部事件），确保点击外部链接始终复用主窗口而非弹出新窗口。
  - 复用通知跳转链路（收起弹窗、置顶窗口、切换开发机、缓存秒开或 `session.get` 反查）；若目标会话已在当前某个分屏打开则直接聚焦，带 `mode=split` 时尝试分屏打开，带 `view=terminal|chat` 时切到对应模式。
  - 会话右键菜单增加「复制会话链接」（含快捷键/回馈提示）。
  - 应用内聊天 Markdown 与嵌入式终端（`SwiftTerm` OSC 8）拦截 `corral://` 链接，直接走应用内路由跳转。
- **iPhone 行为**：
  - `CorralApp.onOpenURL` 统一分发 `pair` / `session` / `coco`，复用 `PushRegistrar.pendingOpen` 路由到对应开发机和 `SessionSplitView` 详情页（自动展开 compact detail、切回 chat/terminal）。
  - 会话上下文菜单及详情页操作菜单增加「复制会话链接」。
  - 应用内聊天 Markdown 与嵌入式终端拦截 `corral://` 链接，直接走应用内路由跳转。

---

## 4. CLI 与 TUI 设计

### 4.1 统一字段与只读 Host ID
- `corral-core::deep_link` 提供统一的链接构造、解析、只读读取 `~/.local/state/corral/remote/remote.json` 中 `host_id` 前 8 位（绝不写盘或初始化密钥）以及 TTY 下的 OSC 8 超链接包装。
- 所有会话级与委派任务级 CLI JSON 输出统一新增 `"link"` 字段（无 `corral_id` 时为空串 `""`）。

### 4.2 子命令输出矩阵
- `corral list`：JSON 带 `"link"`（加入 `SESSION_FIELD_NAMES`）；TSV 末列追加 `link`；Text 在 TTY 下对会话标识包 OSC 8 超链接。
- `corral search`：JSON 继承 `"link"`；TSV 末列追加 `link`；Text 在 TTY 下包 OSC 8 超链接。
- `corral show`：JSON 及 `--compact` 带 `"link"`；Text 头部打印 `link: corral://session/...`。
- `corral recall`：`RecallHit` 补齐 `"corral_id"` 与 `"link"`；TSV 末列追加 `link`；Text 在 `next:` 旁打印 `link: corral://session/...`。
- `corral peers`：每条 peer 对象带 `"link"`；Text 在 TTY 下包 OSC 8 超链接。
- `corral context`：JSON 带 `"link"`；TSV 追加 `link` 列；Text 打印 `Link: corral://session/...`。
- `corral run create / submit / status / list / wait / result` & `corral send` & `corral a2a ledger`：JSON 统一带 `"link"`；TSV 末列追加 `link`；Text 回执附带 `link: corral://session/...`。
- 新增子命令：
  - `corral link <ref> [--no-host] [--view chat|terminal] [--split] [--json]`
  - `corral open <corral://... | ref> [--view chat|terminal] [--split]`
- `corral describe` 目录及配套 `corral` Skill 同步登记 `"link"` 字段与 `link` / `open` 子命令。

### 4.3 TUI 行为
- 会话操作菜单在 `Copy Corral ID` 旁新增 `Copy Session Link`（通过 OSC 52 复制标准 `corral://session/<corral_id>?host=<8位>` 链接并提示）。
