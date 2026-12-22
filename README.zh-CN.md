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
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.0-dc2626.svg" alt="MITNC-1.0 许可"></a>
</p>

<h4 align="center"><a href="#安装">快速安装</a> &nbsp;·&nbsp; <a href="#纯-rust-高性能表现">性能实测</a> &nbsp;·&nbsp; <a href="#核心能力">核心能力</a> &nbsp;·&nbsp; <a href="#常用快捷键与-cli-命令">快捷键与 CLI</a></h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/demo-dark.gif">
    <img src="docs/screenshots/demo-light.gif" alt="输入 login 筛选会话，选中 Claude 和 Codex，按回车在 Corral 里并排打开两个会话。" width="100%">
  </picture>
</p>
<p align="center">
  <strong>一个终端，两个助手，一起排查登录问题。</strong><br>
  <sub>有声版 MP4（15 秒）：<a href="https://raw.githubusercontent.com/corral-dev/corral-tui/main/docs/screenshots/demo-dark.mp4">深色</a> · <a href="https://raw.githubusercontent.com/corral-dev/corral-tui/main/docs/screenshots/demo-light.mp4">浅色</a></sub>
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

### 终端内直接运行实时 Agent TUI 与多路并排分屏

无需切窗口或退回静态聊天预览，直接在 Corral 右栏里实时操控 **Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity** 原生终端。在侧栏用 `Space` 勾选同仓库 2～4 个会话按 `Enter` 即可**并排同屏监督多路实时 Agent**，或随时点顶栏 **`+ New pane`** 追加终端与助手窗格；所有会话托管在隔离的 `tmux` / `psmux` 中持续保活。

[终端交互指南 →](docs/TERMINAL_UI_KNOWLEDGE_BASE.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/split-panes-dark.png">
    <img src="docs/screenshots/split-panes-light.png" alt="Corral 在一个终端内并排运行两路实时编程助手 TUI，左侧统一管理 1,009 个六大助手会话" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 千级会话秒级掌控：Focus 聚焦、实时快筛与全文检索

全键盘管理 1,000+ 历史会话：点击 **Focus** 只看待回复与运行中的任务，按 `/` 键入即刻过滤项目名与标题，或按 `Ctrl+F` 基于进程内 Rust 索引毫秒级穿透全部助手正文并高亮定位，不打扰运行中的实时窗格。

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/triage-dark.gif">
    <img src="docs/screenshots/triage-light.gif" alt="动图演示：点击 Focus 聚焦模式、/ 实时键入 nexus 筛选、以及 Ctrl+F 毫秒级全文搜索 refresh" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 智能会话列表（`corral smartlist`）

多仓库并行冲刺时告别按时间平铺的混乱列表：在 TUI 侧栏（以及 Mac / iPhone 客户端）一键开启 **Smart（智能列表）**，即可将跨仓库、跨六大编程助手的活跃会话按真实工作领域自动聚类。**动态领域面积（Dynamic Domain Area）**在单个方向密集推进（`>= 9` 个活跃会话）时自动拆分为子主题、静默后平滑合回父领域，配合 **36 小时活跃窗口 + 14 天休眠记忆**自动过滤陈旧噪音；终端与自动化脚本同样可通过 `corral smartlist list --json` 直接消费结构化分组视图。

[智能列表设计文档 →](docs/design/SMART_SESSION_LIST_DESIGN.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/smartlist-dark.png">
    <img src="docs/screenshots/smartlist-light.png" alt="Corral Rust TUI 智能会话列表：将跨仓库、跨助手的 Claude Code、Codex 与 Pi 会话按语义工作领域自动分组" width="100%">
  </picture>
</td>
</tr>
<tr>
<td width="44%" valign="middle">

### 悬浮「Your prompts」秒跳与跨助手上下文接力

长会话不再迷路：直接点击实时 Agent TUI 右上角的 **Your prompts** 大纲，点选任意历史提问秒跳回看，点 **`Back to latest`** 即回最新输出。写完想让另一位助手审查或接力？按 `Ctrl+T` 打开 **Session actions**，一键导出、分叉、重启或将完整上下文与工作目录无损交给六大助手中的任意一位。

[命令与接力参考 →](docs/SKILL.md)

</td>
<td width="56%">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/handoff-flow-dark.gif">
    <img src="docs/screenshots/handoff-flow-light.gif" alt="动图演示：点击展开 Your prompts 跳转与 Back to latest，随后 Ctrl+T 打开 Session actions 并跨助手接力" width="100%">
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

- **零配置跨网 P2P 直连（`corral remote pair`）：** 用 iPhone 或 Mac 扫一次码即可连通——同局域网毫秒直连，外出切蜂窝网络自动经内置 QUIC（`iroh`）NAT 打洞端到端直连并在复杂防火墙下自动走无状态中继兜底，无需公网 IP、VPN 或自建服务器；也支持 `--p2p-relay-url` 接入自建 `iroh-relay` 或 `--no-p2p` 关闭。
- **每周工作战报（`corral flex`）：** 本地汇总六大助手近 7 天 Token 与活跃热力图（按 `s` 存 1200×630 PNG），由 [agentflex](https://github.com/corral-dev/agentflex) 驱动。
- **面向脚本与智能体的只读/执行契约：** `corral list --compact`、`corral search "…" --deep` 与 `corral show <id>` 提供稳定 JSON/TSV/JSONL 输出。
- **官方插件生态（`corral plugin`）：** 内置 `smartlist`、`a2a`、`subswap` 官方插件并自动校验依赖。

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
| `Ctrl+N` | 新建会话（Quick Start 快捷组合 / 挑目录） |
| `Ctrl+F` | 跨助手全文搜索历史内容 |
| `Ctrl+P` | 置顶或取消置顶会话 |
| `Ctrl+T` | 会话菜单：导出、分叉、重启、删除或跨助手上下文接力 |
| `Ctrl+S` | 打开 **设置**（浅色/深色主题切换与插件管理） |
| `Ctrl+Q` | 退出 Corral（托管中的 `tmux` / `psmux` 会话持续运行） |
| `/` | 按项目名或标题即时筛选列表 |
| `Space` 后按 `Enter` | 同仓库 2～4 个会话并排分屏（支持多路实时 TUI） |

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
- 与远程客户端间在局域网、内置 P2P NAT 打洞及可选 `corral-relay` 上全程端到端加密（`X25519 + ChaCha20-Poly1305`，并支持后量子混合加密 `X-Wing ML-KEM-768 + ML-DSA-65`），任何中继节点均无法读取会话明文。详情见 [隐私声明](PRIVACY.md)。
- **文档与反馈：** [命令参考](docs/SKILL.md) · [终端使用指南](docs/TERMINAL_UI_KNOWLEDGE_BASE.md) · [远程指南](docs/REMOTE_KNOWLEDGE_BASE.md) · [参与贡献](CONTRIBUTING.md) · [问题反馈](https://github.com/corral-dev/corral-tui/issues/new/choose)

## 生态与相关工具

| 仓库 | 说明 |
| :--- | :--- |
| **[corral-apple](https://github.com/corral-dev/corral-apple)** | 可选原生 Mac（`macOS 26 (Tahoe)+`，[签名公证 DMG](https://github.com/corral-dev/corral-apple/releases/latest)）与 iPhone（`iOS 17.5+`，Xcode 源码构建）伴侣客户端 · GPL-3.0 |
| **[corral-relay](https://github.com/corral-dev/corral-relay)** | 可自建的端到端加密 WebSocket 中继及 APNs 推送桥接服务，用于外网远程接手 · AGPL-3.0-only |
| **[subswap](https://github.com/x0c/subswap)** | 无需退出登录，一站式查看剩余额度并切换 Claude Code、Codex、Cursor、Kimi Code、OpenCode、Command Code 与 Antigravity 账号。 |
| **[agentsync](https://github.com/x0c/agentsync)** | 从单一真实来源向各编程助手统一同步 `AGENTS.md`、`CLAUDE.md`、Skills 与 MCP 配置。 |
| **[repomem](https://github.com/x0c/repomem)** | 为仓库构建可导航记忆体系的工具套件（`repomem-xray`、`repomem-sync`、`repomem-compact`），减少助手每次重新摸索仓库。 |
| **[seshkit](https://github.com/x0c/seshkit)** | 解析并导出 Claude Code、Codex、OpenCode、Cursor、Pi 与 Antigravity 的本地历史记录。 |

[MITNC-1.0 许可协议](LICENSE)
