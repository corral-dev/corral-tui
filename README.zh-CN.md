**语言：** [English](README.md) | 简体中文

<p align="center">
  <img src="docs/screenshots/corral-icon.png" alt="Corral" width="112" height="112">
</p>
<h1 align="center">Corral</h1>
<p align="center"><strong>在一个终端里直接启动并运行所有编程助手——纯 Rust 高性能引擎。</strong></p>
<p align="center">
  在原生终端内启动、分屏、快筛、检索并跨助手接力 <strong>Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity</strong> 实时 TUI。<br>
  单一原生 Rust 二进制 · 千级会话 ~9 ms 冷启动 · 空载 0% CPU · 支持 macOS、Linux 与原生 Windows。
</p>

<p align="center">
  <a href="https://github.com/corral-dev/corral-tui/releases/latest"><img src="https://img.shields.io/github/v/release/corral-dev/corral-tui?color=256B4C&label=release" alt="最新发布"></a>
  <a href="https://github.com/corral-dev/corral-tui/actions/workflows/test.yml"><img src="https://img.shields.io/github/actions/workflow/status/corral-dev/corral-tui/test.yml?label=tests" alt="测试状态"></a>
  <img src="https://img.shields.io/badge/built%20with-Rust-CE422B" alt="纯 Rust 构建">
  <a href="https://github.com/x0c/homebrew-tap"><img src="https://img.shields.io/badge/homebrew-x0c%2Ftap%2Fcorral-256B4C" alt="Homebrew"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-256B4C" alt="支持平台：macOS、Linux 与 Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT 许可"></a>
</p>

<h4 align="center"><a href="#安装">快速安装</a> &nbsp;·&nbsp; <a href="#纯-rust-高性能表现">性能实测</a> &nbsp;·&nbsp; <a href="#核心能力">核心能力</a> &nbsp;·&nbsp; <a href="#常用快捷键与-cli-命令">快捷键与 CLI</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="Corral 终端全流程演示：Ctrl+N 新建会话、实时内嵌 Agent TUI、/ 与 Focus 侧栏快筛、Ctrl+G 提问大纲跳转、Space+Enter 双栏实时分屏、Ctrl+T 会话 Actions 与跨助手接力、Ctrl+F 全文检索、F2 实时切换深浅主题" width="100%">
  </picture>
</p>
<p align="center">
  <sub>终端完整工作流：<code>Ctrl+N</code> 新建会话 → 实时 Agent TUI → <code>/</code> 与 <code>Focus</code> 快筛 → <code>Ctrl+G</code> 提问跳转 → 双栏实时分屏 → <code>Ctrl+T</code> 会话操作与接力 → <code>Ctrl+F</code> 全文检索 → <code>F2</code> 深浅主题切换。</sub>
</p>

---

## 安装

**macOS 或 Linux（Homebrew）：**

```bash
brew install x0c/tap/corral
corral
```

请使用完整 tap 名称（`x0c/tap/corral`），直接执行 `brew install corral` 会安装另一个同名工具。Homebrew 会自动安装 `tmux`。

**Windows（原生 ConPTY 支持，无需 WSL）PowerShell：**

```powershell
irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex
corral
```

自动将原生 `corral-tui-rs.exe` 与 `psmux.exe` 安装至 `%LOCALAPPDATA%\Corral\bin` 并写入用户 `PATH`。

<details>
<summary>不使用 Homebrew（macOS / Linux 安装脚本）与升级方式</summary>

```bash
curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash
corral
```

仅依赖 **tmux 3.2+**（macOS 未安装时脚本会自动补全）。日常更新可执行 `brew update && brew upgrade x0c/tap/corral` 或 `corral update`。从源码编译需要 Rust（`cargo`）。

</details>

请单独安装并登录至少一个支持的编程助手 CLI（`Claude Code`、`Codex`、`OpenCode`、`Cursor`、`Pi` 或 `Antigravity`）。Corral 在允许的范围内默认携带自动授权参数，让后台任务顺畅运行不卡住。

---

## 纯 Rust 高性能表现

打开任意终端，敲下 `corral`（或直接 `corral claude`、`corral codex`、`corral pi`）即可开跑。所有会话托管在独立隔离的 `tmux`（macOS / Linux）或 `psmux`（原生 Windows）保活窗格中，关闭终端或 SSH 断线都不会中断运行中的任务。

| 指标 | 实测数据（`corral-tui-rs --bench`） |
| --- | --- |
| **冷启动耗时（1,009 个会话）** | **8.9 ms**（常规工作区约 3.2 ms） |
| **单帧渲染耗时（连续 200 帧）** | 中位 **0.09 ms** · P95 0.10 ms |
| **空载开销与流畅度** | **0% 空载 CPU** · 缩放窗口与高频流式输出零闪烁 |
| **运行依赖** | 单一原生 Rust 二进制 · 无需 Python、Node 或 Electron |

---

## 核心能力

<table>
<tr>
<td width="44%" valign="middle">

### 终端内直接启动与交互实时 Agent TUI

无需切窗口或退回静态聊天预览，直接在 Corral 右栏里实时操控 **Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity** 的原生终端界面。所有会话在隔离的 `tmux` / `psmux` 中持续保活，关闭终端或 SSH 重连后按 `Enter` 立即无缝接回。

[终端交互指南 →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/live-tui-dark.png">
    <img src="docs/screenshots/live-tui-light.png" alt="Corral 在终端右栏直接运行实时编程助手 TUI，左侧统一管理 1,009 个六大助手会话" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 多路实时 Agent TUI 并排分屏与 `+ New pane`

在侧栏用 `Space` 勾选同仓库下 2～4 个会话后按 `Enter`，即可在同一终端内**并排同屏运行多路实时 Agent TUI**；也可随时点击顶栏 **`+ New pane`** 直接在旁边追加新终端或助手窗格，按 `Ctrl+\` 一键收回焦点至侧栏。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-demo-dark.gif">
    <img src="docs/screenshots/split-demo-light.gif" alt="动图演示：用 Space 勾选两个会话按 Enter 打开双栏实时 Agent 分屏，并展开顶栏 + New pane 菜单" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 侧栏毫秒级快筛、聚焦模式、置顶与折叠

千级会话全键盘掌控：按 `/` 键入即刻过滤项目与标题，循环切换 **Focus / Active / All**，按助手下拉筛选并点 `×` 一键清空；按 `Ctrl+P` 置顶关键会话，展开 `Older` 历史分组，或点 `◀` 收起侧栏专注全屏终端。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/filter-dark.gif">
    <img src="docs/screenshots/filter-light.gif" alt="动图演示：/ 实时输入筛选、Focus 与 Active 三态切换、Agent 下拉筛选与 × 一键清除、Ctrl+P 置顶与侧栏收起展开" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 实时终端上方悬浮「Your prompts」提问跳转

长会话不再迷路：按 `Ctrl+G` 直接在**实时 Agent TUI 上方**展开右上角 **Your prompts** 大纲，点选任意历史提问即刻定位回看，点 **`Back to latest`** 一键回到最新输出。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/prompts-dark.gif">
    <img src="docs/screenshots/prompts-light.gif" alt="动图演示：在实时 Agent TUI 上方展开 Your prompts (4) 大纲、点击历史提问跳转并回到最新输出" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 会话 Actions 与跨助手无缝上下文接力

写到一半想让 Codex 审查，或中途触发限流？按 `Ctrl+T` 打开 **Session actions** 菜单：一键导出全文、同助手分叉、原地重启、复制规范 ID，或选中「**New session from this history**」将完整上下文连同工作目录无损转交给六大助手中的任意一位。

[命令与接力参考 →](docs/SKILL.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/actions-dark.gif">
    <img src="docs/screenshots/actions-light.gif" alt="动图演示：Ctrl+T 打开 Session actions 菜单，依次浏览导出、分叉、重启、复制 ID 与六大助手上下文接力" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 毫秒级跨千级会话全文搜索

按 `Ctrl+F` 直接穿透本机 1,000+ 历史会话的提问与回复正文——进程内 Rust 索引实时统计命中数、高亮上下文摘录并回车直达原会话，不打扰当前正在运行的实时窗格。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/search-dark.gif">
    <img src="docs/screenshots/search-light.gif" alt="动图演示：Ctrl+F 逐字键入 refresh 实时刷新命中条数并高亮展示跨 Pi、Codex、OpenCode、Cursor 与 Antigravity 的摘录" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### Quick Start 快捷启动与 Shell 直启 / Shim

按 `Ctrl+N` 切换最近常用的「**助手 × 项目**」快捷组合、浏览仓库列表或按 `Ctrl+O` 挑选任意目录启动六大助手；也可以在命令行直接敲 `corral claude`、`corral codex`、`corral pi`、`corral antigravity`，或开启 Shell Shim 自动纳管普通终端里拉起的助手。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/new-session-dark.gif">
    <img src="docs/screenshots/new-session-light.gif" alt="动图演示：Ctrl+N 新建会话弹窗切换 Quick Start 快捷组合、浏览 ~/workspace 仓库列表并在六大助手间切换" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### A2A 多助手通信与配额查询 CLI

让并发助手在同一开发机上有序协同：用 `corral peers` 发现活跃同伴，`corral send <id> "…" --ask` 发起免轮询点对点询问（自动标注 `[from <agent> · peer, not user]`），内置 4 跳链预算、`corral a2a pause` 急停开关、`corral a2a ledger` 账本审计与 `corral quotas` 5 小时/7 天余量查询。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/a2a-dark.png">
    <img src="docs/screenshots/a2a-light.png" alt="终端中运行 corral peers、corral send --ask、corral a2a status、corral a2a ledger 与 corral quotas 的实时输出" width="100%">
  </picture>
</td>
</tr>
</table>

**更多内建能力：**

- **后台工作流编排（`corral workflow`）：** 多阶段 Python DAG 编排，支持能力路由、触发限流自动跨助手降级切换（如 `claude` → `codex`）及检查点续跑，与主会话列表干净隔离。
- **每周工作战报（`corral flex`）：** 本地汇总六大助手近 7 天 Token 与活跃热力图（按 `s` 存 1200×630 PNG），由 [agentflex](https://github.com/corral-dev/agentflex) 驱动。
- **面向脚本与智能体的只读/执行契约：** `corral list --compact`、`corral search "…" --deep` 与 `corral show <id>` 提供稳定 JSON/TSV/JSONL 输出。
- **官方插件生态（`corral plugin`）：** 内置 `workflow`、`a2a`、`subswap` 三大官方插件并自动校验依赖。

---

## 支持的编程助手

直接使用本机已安装的命令行工具与现有订阅账号，不绑定中间代理计费：

<p align="center">
  <kbd>Claude Code</kbd> &nbsp;
  <kbd>Codex</kbd> &nbsp;
  <kbd>OpenCode</kbd> &nbsp;
  <kbd>Cursor</kbd> &nbsp;
  <kbd>Pi</kbd> &nbsp;
  <kbd>Antigravity</kbd>
</p>

---

## 常用快捷键与 CLI 命令

| 快捷键 | 操作 |
| --- | --- |
| `/` | 按项目名或标题即时筛选列表 |
| `Ctrl+F` | 跨助手全文搜索历史内容 |
| `Enter` | 接入活跃托管 Agent TUI 或恢复已结束会话 |
| `Ctrl+G` | 展开 / 收起 **Your prompts** 提问跳转浮窗 |
| `Ctrl+N` | 新建会话（Quick Start 快捷组合 / 挑目录） |
| `Ctrl+P` | 置顶或取消置顶会话 |
| `Space` 后按 `Enter` | 同仓库 2～4 个会话并排分屏（支持多路实时 TUI） |
| `Ctrl+T` | 会话菜单：导出、分叉、重启或跨助手上下文接力 |
| `Ctrl+\` | 焦点一键切回侧边栏 |
| `F2` | 实时切换浅色 / 深色主题（默认自动跟随终端配色） |
| `Esc` | 关闭当前弹窗或退出（托管中的 `tmux` / `psmux` 会话持续运行） |

```bash
corral claude                      # 直启新会话（支持 codex / opencode / cursor / pi / antigravity）
corral peers --project . --active  # 查看同项目当前活跃同伴
corral send <id> "question" --ask  # 发送 A2A 询问并自动接收回复
corral a2a status && corral a2a ledger --hours 24
corral quotas                      # 只读查询各助手配额余量
corral flex                        # 打开近 7 天活动统计动效卡（按 `s` 存 PNG）
corral remote pair                 # 与可选的原生 Mac / iPhone 客户端配对
```

完整 JSON/TSV/JSONL 输出规范与编排协议见 [docs/SKILL.md](docs/SKILL.md)。

---

## 隐私与支持

- 会话浏览、全文检索与 `corral flex` 全部只在本机读取，不上传任何源码与会话内容。
- 可选自动标题会经本地配置的模型网关或已有助手登录态请求摘要；更新检查请求 GitHub。
- 与远程客户端间传输全程端到端加密。详情见 [隐私声明](PRIVACY.md)。
- **文档与反馈：** [命令参考](docs/SKILL.md) · [终端使用指南](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [远程指南](docs/REMOTE_KNOWLEDGE_BASE.md) · [参与贡献](CONTRIBUTING.md) · [问题反馈](https://github.com/corral-dev/corral-tui/issues/new/choose)

## 生态与相关工具

| 仓库 | 说明 |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | 可选原生 Mac（`macOS 26 (Tahoe)+`，[签名公证 DMG](https://github.com/corral-dev/corral-apple/releases/latest)）与 iPhone（`iOS 17+`，Xcode 源码构建）伴侣客户端 · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | 可自建的端到端加密 WebSocket 中继及 APNs 推送桥接服务，用于外网远程接手 · AGPL-3.0-only |
| **[subswap](https://github.com/x0c/subswap)** | 无需退出登录，一站式查看剩余额度并切换 Claude Code、Codex、Cursor、Kimi Code、OpenCode、Command Code 与 Antigravity 账号。 |
| **[agentsync](https://github.com/x0c/agentsync)** | 从单一真实来源向各编程助手统一同步 `AGENTS.md`、`CLAUDE.md`、Skills 与 MCP 配置。 |
| **[agent-doc-skills](https://github.com/x0c/agent-doc-skills)** | 为仓库构建可导航文档体系的技能集（`doc-init`、`doc-update`、`doc-compact`），减少助手每次重新摸索仓库。 |
| **[seshkit](https://github.com/x0c/seshkit)** | 解析并导出 Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity 的本地历史记录。 |

[MIT 许可协议](LICENSE)
