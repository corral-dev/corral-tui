**语言：** [English](README.md) | 简体中文

<p align="center">
  <img src="docs/screenshots/corral-icon.png" alt="Corral" width="112" height="112">
</p>
<h1 align="center">Corral</h1>
<p align="center"><strong>在一个终端里直接启动并运行所有编程助手——纯 Rust 高性能引擎，随时在 Mac 与 iPhone 接手。</strong></p>
<p align="center">
  在原生终端里同屏运行 <strong>Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity</strong> 实时 TUI。<br>
  零 Electron、零浏览器、零 Python 依赖——千级会话 9 ms 冷启动、亚毫秒级帧渲染，并可联动原生 Mac 与 iPhone 客户端。
</p>

<p align="center">
  <a href="https://github.com/corral-dev/corral-tui/releases/latest"><img src="https://img.shields.io/github/v/release/corral-dev/corral-tui?color=256B4C&label=release" alt="最新发布"></a>
  <a href="https://github.com/corral-dev/corral-tui/actions/workflows/test.yml"><img src="https://img.shields.io/github/actions/workflow/status/corral-dev/corral-tui/test.yml?label=tests" alt="测试状态"></a>
  <img src="https://img.shields.io/badge/built%20with-Rust-CE422B" alt="纯 Rust 构建">
  <a href="https://github.com/x0c/homebrew-tap"><img src="https://img.shields.io/badge/homebrew-x0c%2Ftap%2Fcorral-256B4C" alt="Homebrew"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-256B4C" alt="支持平台：macOS、Linux 与 Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT 许可"></a>
</p>

<h4 align="center"><a href="#安装">安装 CLI</a> &nbsp;·&nbsp; <a href="#纯-rust-高性能表现">性能实测</a> &nbsp;·&nbsp; <a href="https://github.com/corral-dev/corral-apple/releases/latest">下载 Mac 应用</a> &nbsp;·&nbsp; <a href="https://github.com/corral-dev/corral-apple/blob/main/README.zh-CN.md#iphone">iPhone 编译指南</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="Corral 终端完整用户旅程演示：Ctrl+N 新建会话、实时内嵌 Agent TUI、/ 侧栏快筛、Ctrl+G 悬浮提问大纲、双栏实时分屏、Ctrl+T 会话 Actions 与跨助手接力、Ctrl+F 跨千级会话全文检索" width="100%">
  </picture>
</p>
<p align="center">
  <sub>终端完整工作流：<code>Ctrl+N</code> 新建会话 → 实时 Agent TUI → <code>/</code> 侧栏快筛 → <code>Ctrl+G</code> 提问大纲 → 双栏实时分屏 → <code>Ctrl+T</code> 会话操作与接力 → <code>Ctrl+F</code> 全文检索。</sub>
</p>

## 终端即刻开跑，纯 Rust 高性能

打开任意终端，敲下 `corral`（或直接 `corral claude`、`corral codex`、`corral pi`），立即在终端里启动并操作真实的编程助手 TUI。所有会话托管在独立隔离的 `tmux`（macOS / Linux）或 `psmux`（原生 Windows）保活窗格中，关掉窗口或 SSH 断线都不会中断运行中的任务。

### 纯 Rust 高性能表现

| 指标 | 实测数据（`corral-tui-rs --bench`） |
| --- | --- |
| **冷启动耗时（1,009 个会话）** | **8.9 ms**（常规工作区约 3.2 ms） |
| **单帧渲染耗时（连续 200 帧）** | 中位 **0.09 ms** · P95 0.10 ms |
| **空载开销与画面撕裂** | **0% 空载 CPU** · 脏标记按需重绘 + DEC 2026 同步帧输出 |
| **运行依赖** | 单一原生 Rust 二进制 · 无需 Python、Node 或 Electron |

---

## 核心能力

<table>
<tr>
<td width="46%" valign="middle">

### 终端内直接启动与交互实时 Agent TUI

无需切窗口或退回静态聊天预览，直接在 Corral 右栏里实时操控 **Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity** 的原生终端界面。所有会话在隔离的 `tmux` / `psmux` 中持续保活，关闭终端或 SSH 重连后按 `Enter` 立即无缝接回。

[终端交互指南 →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/live-tui-dark.png">
    <img src="docs/screenshots/live-tui-light.png" alt="Corral 在终端右栏直接运行实时编程助手 TUI，左侧统一管理 1,009 个六大助手会话" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 多路实时 Agent TUI 并排分屏

在侧栏用 `Space` 勾选同仓库下 2～4 个会话后按 `Enter`，即可在同一终端内**并排同屏运行多路实时 Agent TUI**——一边跑测试验证，一边同步做并发代码审查，按 `Ctrl+\` 随时收回焦点至侧栏。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-panes-dark.png">
    <img src="docs/screenshots/split-panes-light.png" alt="Corral 双栏并排分屏：同一终端内左右同时运行两路实时编程助手 TUI" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 侧栏毫秒级快筛与悬浮「Your prompts」大纲

千级会话也能一手掌控：按 `/` 键入即刻过滤项目名与标题，切换 **Focus / Active / All** 或按助手筛选；按 `Ctrl+G` 直接在**实时 Agent TUI 上方**展开 **Your prompts** 历史提问大纲，一键定位跳转并可随时点「Back to latest」回到最新输出。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/filter-dark.gif">
    <img src="docs/screenshots/filter-light.gif" alt="Corral 侧栏实时快筛键入 nexus 与在实时 Agent TUI 上方展开 Your prompts (4) 大纲动图演示" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 会话 Actions 与跨助手无缝上下文接力

写到一半想让 Codex 审查，或中途触发限流？按 `Ctrl+T` 打开 **Session actions** 菜单：一键导出全文、同助手分叉、原地重启、复制规范 ID，或选中「**New session from this history**」将完整上下文连同工作目录无损转交给六大助手中的任意一位。

[命令与接力参考 →](docs/SKILL.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/actions-dark.gif">
    <img src="docs/screenshots/actions-light.gif" alt="Corral Ctrl+T 会话 Actions 与跨助手接力动图演示：依次展示导出、分叉、重启与六大助手接力选择" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 毫秒级跨助手全文搜索

按 `Ctrl+F` 直接穿透本机 1,000+ 历史会话的提问与回复正文——基于进程内 Rust 索引毫秒级高亮命中摘录并回车直达原会话，不打扰当前正在运行的实时窗格。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/search-dark.png">
    <img src="docs/screenshots/search-light.png" alt="Corral Ctrl+F 全文搜索弹窗：跨 Pi、Codex、OpenCode、Cursor 与 Antigravity 高亮命中摘要" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Quick Start 快捷启动与 Shell 直启 / Shim

按 `Ctrl+N` 从最近常用的「**助手 × 项目**」一键启动新会话，或按 `Ctrl+O` 选择任意目录；也可以在命令行直接敲 `corral claude`、`corral codex`、`corral pi`、`corral antigravity`，或开启 Shell Shim 自动纳管普通终端里拉起的助手。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/new-session-dark.png">
    <img src="docs/screenshots/new-session-light.png" alt="Corral Ctrl+N 新建会话弹窗：Quick Start 快捷组合、项目检索与六大编程助手选择" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### A2A 多助手通信与安全治理

让多路并发的助手在同一开发机上有序协同：通过 `corral peers` 发现活跃同伴，`corral send <id> "…" --ask` 发起免轮询点对点询问（消息自动带 `[from <agent> · peer, not user]` 来源声明），内置 4 跳链预算、并发配额、`corral a2a pause/resume` 急停开关与 `corral a2a ledger` 账本审计。

</td>
<td width="54%">
  <img src="docs/screenshots/a2a.png" alt="Corral A2A 协同演示：展示同行探测、带 --ask 自动回传的 corral send、状态流控开关与 24 小时往来账本" width="100%">
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 后台工作流编排与限流自动降级

使用 `corral workflow` 运行多阶段 Python DAG 编排任务，支持按能力路由、触发限流后自动跨助手降级切换（如 `claude` → `codex`）及检查点续跑；编排过程与主会话列表干净隔离，并可在 Mac 上直观查看执行拓扑图。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-workflows-dark.png">
    <img src="docs/screenshots/mac-workflows-light.png" alt="Mac 端 24 节点并行工作流 DAG 拓扑图：展示限流自动切换路由、JSON 步骤输出详情与断点续跑" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 多助手配额余量实时查询

通过官方 `subswap` 插件与 `corral quotas`，无需切窗口即可实时掌握 Claude Code、Codex、Antigravity、OpenCode 与 Pi 等账号的 5 小时/7 天剩余配额百分比与重置倒计时，并在 Mac 与 iPhone 面板同步呈现只读环形仪表盘。

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-quotas-dark.png">
    <img src="docs/screenshots/mac-quotas-light.png" alt="多助手配额余量查询面板：展示 Claude、Codex 与 Antigravity 账号的 5 小时及 7 天剩余环形配额" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### Mac 端精排 Chat 与 Metal 实时终端互切

宿主运行 `corral remote pair` 配对后，即可在原生 Mac 应用（[corral-apple](https://github.com/corral-dev/corral-apple)）内随意切换窗格形态：左栏看可划选的高亮代码块与 `:line` Finder 跳转，右栏直接操控原生 Metal 渲染的实时 Agent TUI。

[corral-apple →](https://github.com/corral-dev/corral-apple) · [远程协议文档 →](docs/REMOTE_KNOWLEDGE_BASE.md)

</td>
<td width="54%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mac-terminal-dark.png">
    <img src="docs/screenshots/mac-terminal-light.png" alt="Corral Mac 客户端左右并排：左侧为精排代码对话流，右侧为原生 Metal 实时 Agent TUI 终端" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="46%" valign="middle">

### 出门在外用 iPhone 随时推进

离开开发机后，通过局域网或自建端到端加密的 [corral-relay](https://github.com/corral-dev/corral-relay) 在 iPhone 上优先处理等待回答（`?`）与未读结果（`●`），查看代码卡片、追加后续指令排队，并接收 APNs 通知直达会话。（iPhone 端目前需用 Xcode 从源码自编译，暂无 App Store 或 TestFlight 公开下载。）

</td>
<td width="54%" align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/iphone-sessions-dark.png">
    <img src="docs/screenshots/iphone-sessions-light.png" alt="Corral iPhone 会话列表：清晰展示各助手等待与未读角标" width="48%">
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/iphone-chat-dark.png">
    <img src="docs/screenshots/iphone-chat-light.png" alt="Corral iPhone 对话页：清晰代码块与工具调用反馈" width="48%">
  </picture>
</td>
</tr>
</table>

**更多内建能力：**

- **每周工作战报（`corral flex`）：** 本地汇总六大助手 Token 用量、峰值并发与活跃时段热力图并保存 1200×630 PNG 分享卡（由 [agentflex](https://github.com/corral-dev/agentflex) 驱动）。
- **面向脚本与智能体的只读/执行契约：** `corral list --compact`、`corral search "…" --deep` 与 `corral show <id>` 提供稳定 JSON/TSV/JSONL 输出。
- **官方插件生态（`corral plugin`）：** 内置 `workflow`、`a2a`、`subswap` 三大官方插件并支持自动依赖校验修复。
- **智能摘要标题：** 可调用本机网关或安装助手为无标题长会话生成简明标题。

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

## Corral 全家桶组件

| 组件 | 定位 | 平台与协议 |
| --- | --- | --- |
| **[corral-tui](https://github.com/corral-dev/corral-tui)** | 纯 Rust 终端工作台、实时 TUI 托管、A2A、工作流与宿主 CLI | macOS / Linux / Windows · MIT |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | 原生 Mac（`macOS 26 (Tahoe)+`）与 iPhone（`iOS 17+`）伴侣端 | Mac：[公证 DMG](https://github.com/corral-dev/corral-apple/releases/latest) / Homebrew Cask · iPhone：Xcode 源码构建 · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | 可自建的端到端加密 WebSocket 中继及 APNs 推送桥 | macOS / Linux / Windows · AGPL-3.0-only |

---

## 安装

在 **macOS 或 Linux（Homebrew）** 下：

```bash
brew install x0c/tap/corral
corral
```

请使用完整 tap 名称：直接运行 `brew install corral` 会安装另一个同名工具。Homebrew 会自动补全 `tmux`。

在 **Windows（原生 ConPTY 支持，无需 WSL）** PowerShell 下：

```powershell
irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex
corral
```

自动将原生 `corral-tui-rs.exe` 与 `psmux.exe` 安装至 `%LOCALAPPDATA%\Corral\bin` 并写入用户 `PATH`，安装完直接敲 `corral` 即可使用。

更新执行 `brew update && brew upgrade x0c/tap/corral`，或运行 `corral update` 交互升级（会联动保持 `/Applications/Corral.app` 主版本一致，加 `--no-mac` 可跳过）。

<details>
<summary>不使用 Homebrew（macOS / Linux 安装脚本）</summary>

发布为原生 **Rust** 二进制（`corral`、`corral-tui-rs`），仅依赖 **tmux 3.2+**（macOS 若未安装脚本会自动通过 Homebrew 安装）：

```bash
curl -fsSL https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.sh | bash
corral
```

若提示找不到 `corral`，请按脚本结尾输出补充 `PATH`。从源码编译需要 Rust（`cargo`）。

</details>

请单独安装并登录至少一个支持的编程助手 CLI。Corral 在允许的范围内默认携带自动授权模式以便后台顺畅运行。

### 配对 Mac 与 iPhone

```bash
brew install --cask x0c/tap/corral-mac   # 安装已签名公证的 Mac 客户端并同步 corral CLI
corral remote pair                        # 在开发机上执行配对
```

同局域网扫码或粘贴配对码直连（可加 `--readonly` 设成只读模式）。外网使用请自建 [corral-relay](https://github.com/corral-dev/corral-relay#quick-start)；开源版不提供公共中继。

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
| `F2` | 实时切换浅色 / 深色主题（默认通过 OSC 11 自动跟随终端） |
| `Esc` | 关闭当前弹窗或退出（托管中的 `tmux` / `psmux` 会话持续运行） |

```bash
corral claude                      # 直启新会话（支持 codex / opencode / cursor / pi / antigravity）
corral peers --project . --active  # 查看同项目当前活跃同伴
corral send <id> "question" --ask  # 发送 A2A 询问并自动接收回复
corral a2a status && corral a2a ledger --hours 24
corral quotas                      # 只读查询各助手配额余量
corral flex                        # 打开近 7 天活动统计动效卡（按 `s` 存 PNG）
```

完整 JSON/TSV/JSONL 输出规范与编排协议见 [docs/SKILL.md](docs/SKILL.md)。

---

## 隐私与支持

- 会话浏览、全文检索与 `corral flex` 全部只在本机读取，不上传任何源码与会话内容。
- 可选自动标题会经本地配置的模型网关或已有助手登录态请求摘要；更新检查请求 GitHub。
- 与 Apple 客户端间传输全程端到端加密。详情见 [隐私声明](PRIVACY.md)。
- **文档与反馈：** [命令参考](docs/SKILL.md) · [终端使用指南](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [远程指南](docs/REMOTE_KNOWLEDGE_BASE.md) · [参与贡献](CONTRIBUTING.md) · [问题反馈](https://github.com/corral-dev/corral-tui/issues/new/choose)

## 相关工具

| 仓库 | 说明 |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | 原生 Mac（`macOS 26 (Tahoe)+`）与 iPhone（`iOS 17+`）伴侣客户端，支持多栏分屏、实时 Metal 终端、工作流拓扑与配额仪表盘。 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | 可自建的端到端加密 WebSocket 中继及 APNs 推送桥接服务。 |
| **[subswap](https://github.com/x0c/subswap)** | 无需退出登录，一站式查看剩余额度并切换 Claude Code、Codex、Cursor、Kimi Code、OpenCode、Command Code 与 Antigravity 账号。 |
| **[agentsync](https://github.com/x0c/agentsync)** | 从单一真实来源向各编程助手统一同步 `AGENTS.md`、`CLAUDE.md`、Skills 与 MCP 配置。 |
| **[agent-doc-skills](https://github.com/x0c/agent-doc-skills)** | 为仓库构建可导航文档体系的技能集（`doc-init`、`doc-update`、`doc-compact`），减少助手每次重新摸索仓库。 |
| **[seshkit](https://github.com/x0c/seshkit)** | 解析并导出 Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity 的本地历史记录。 |

[MIT 许可协议](LICENSE)
