# Windows 兼容性设计（2026-12-07 正式立项）

> 触发词：Windows 兼容、win32、ConPTY、psmux、无 WSL、本机安装包、install.ps1。
> 本文件是 Corral 原生 Windows 支持的架构裁定与实现边界权威记录。

## 裁定（2026-12-07 机主正式立项，推翻 2026-08-27 不做裁定）

机主在 Windows 11 实机验证纯 Rust `corral-tui-rs.exe` + `psmux`（原生 ConPTY）全链路跑通后，正式决定：**立项支持原生 Windows（x86_64），不走 WSL 路线**。

- **技术路线**：纯 Rust `corral-rs`（`corral-core` / `corral-tmux` / `corral-tui` / `corral-cli`）+ **`psmux`（MIT 协议原生 Windows Rust tmux 兼容宿主，基于 ConPTY）**。
- **交付形态**：一键原生安装（`install.ps1` / 便携压缩包），随包分发 `corral.exe`、`corral-tui-rs.exe` 与 `psmux.exe`，用户开箱即用，无需 WSL 或手动配置 tmux。
- **不采用方案**：
  - 不走 WSL2 包装方案（普通 Windows 用户门槛高、与原生 PowerShell 助手环境割裂）；
  - 不使用 MSYS2 / Cygwin 版 tmux（Cygwin PTY 与原生 ConPTY 冲突，会导致 Claude Code / Codex 等原生 TUI 卡死）。

## 已验证架构决策与关键适配点

1. **会话宿主层（`corral-tmux` + `psmux`）**
   - `psmux`（v3.4.0+）原生支持 `-L` 独立隔离、`-C` 控制模式（`%output` 事件流）、`capture-pane -p -e`、`send-keys -H/-l`、`resize-window`、`load-buffer`/`paste-buffer`。
   - **二进制发现顺序（Windows）**：`CORRAL_TMUX_BIN` → 当前可执行文件同目录 `psmux.exe` / `tmux.exe` → PATH 中的 `psmux` / `tmux`，保证随包分发零配置生效。
   - **控制通道握手差异**：`psmux -C attach-session` 启动时不发送原版 tmux 的自发初始 `%begin/%end` 块；Windows 下在 `ControlChannel::open_on_socket_with_stream` 建立子进程后立即主动发送 `display-message -p ok` 完成握手（~1ms 建连，避免 800ms 超时退化为逐键 spawn 子进程）。
   - **控制模式 `send-keys -H` 回执怪癖**：实测 `psmux 3.4.0` 在 `-C` 模式下执行 `send-keys -H` / `-l` 时 0.7ms 内即完整送达中英文字节，但会错误返回 `%error ... command timed out`；`corral-tmux` 必须经 fire-and-forget 的 `ControlChannel::command()` 发送按键，不可依赖 `request()` 等待 `%end` 回执，否则会触发重复 fallback spawn 并阻塞输入。
   - **npm / 脚本包装兼容（`os error 193` 避坑）**：Windows 上 `npm` 全局安装的 CLI（如 `pi`/`claude`/`codex`）会在 `AppData\Roaming\npm` 同时生成无扩展名 POSIX sh shim、`.cmd` 与 `.ps1`；`psmux new-session` 底层直接调 `CreateProcessW`，传无扩展名或 `.cmd`/`.ps1` 会报 `os error 193 (%1 不是有效的 Win32 应用程序)`。`shell_env::which` 在 Windows 上跳过无扩展名文件，且 `spawn_tmux_argv` 自动将 `.cmd`/`.bat` 包装为 `cmd.exe /C <path>`、将 `.ps1` 包装为 `pwsh -NoProfile -File <path>`，并用 `.output()` 捕获子进程输出防止污染 TUI 屏幕。
   - **硬件光标兼容**：`psmux 3.4.0` 的 `#{cursor_flag}` 已知可能恒返回 `0`（upstream Issue #810）；Windows 下默认保持光标可见性兼容，确保中文 IME 候选框定位正常。
   - **terminfo 探测**：Windows 无 `infocmp`，`terminfo_exists` 直接返回 `true`。
2. **进程判活与扫描（`corral-core`）**
   - `host_viewers.rs`：单调时钟使用 `Instant`，进程判活使用 Win32 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess`。
   - `scanner.rs`：进程父子关系树使用 Win32 `CreateToolhelp32Snapshot` + `Process32FirstW`/`Process32NextW` 替代 `/bin/ps -eo pid=,ppid=`。
   - `paths.rs`：`home_dir()` 支持 `HOME` → `USERPROFILE` 回退；`resolve_tmux_bin()` 统一解析 `psmux.exe`/`tmux.exe`。
   - `shell_env.rs`：Windows `PATH` 严禁按 `:` 切分（会截断 `C:\...` 盘符冒号并破坏子进程 `PATH`），必须使用 `std::env::split_paths` / `join_paths` 与 `PATHEXT`（`.exe`/`.cmd`/`.bat`/`.ps1`）。
   - `codex_proxy.rs`：Unix-domain socket 代理仅在 `#[cfg(unix)]` 启用，Windows 走直接启动路径。
3. **TUI 交互与系统集成（`corral-tui`）**
   - 终端主题探测（`terminal/proto.rs`）：Windows 跳过 POSIX `poll`/`tcflush` OSC 11 探针（默认 Dark，支持 `--theme` 与 F2 切换）。
   - 退出信号（`main.rs`）：Windows 使用 `tokio::signal::ctrl_c()` 替代 POSIX `SIGTERM`/`SIGHUP` pipe。
   - 默认内置 Shell：Windows 优先 `pwsh`，回退 `powershell.exe` / `COMSPEC`。
   - 路径与外部打开：支持 `USERPROFILE` 与 `\` 分隔符；打开文件/目录使用 `cmd /c start ""`。
   - 运行时探测：Windows 按 `PATHEXT`（`.exe` / `.cmd` / `.bat` / `.ps1`）探测 `claude`、`codex`、`opencode`、`cursor`、`pi`、`agy`。
   - **PATH 插件过滤（`[FACT]`）**：`corral-rs/crates/corral-tui/src/helpers.rs:142`（`parse_path_plugin_name`）过滤 `.old`/`.new`/`.bak`/`.tmp` 升级残留文件，Windows 下仅接受并剥离 `.exe`/`.cmd`/`.bat`/`.com` 扩展名，且排除核心保留名（`rs`/`tui`/`tui-rs`/`daemon`/`remote`/`host`），防止 `corral-tui-rs.exe` 与 `corral-tui-rs.exe.old.*` 误显为 `[PATH]` 插件。
4. **分发、自更新、构建与验证**
   - 提供原生 PowerShell 安装脚本 `cli/install.ps1`（将 `corral.exe`、`corral-tui-rs.exe`、`psmux.exe` 安装到 `%LOCALAPPDATA%\Corral\bin` 并加入用户 `PATH`），支持 `-Version`、`SHA256SUMS` 校验以及运行中二进制的 rename-then-replace（重命名旧 `.exe` 为 `.old.<pid>` 再写入新二进制，避免 Windows 文件锁导致覆盖失败）。
   - **TUI 内置自更新全链路（`corral-tui/src/infra/updater.rs`）**：启动及每 6 小时后台检查 GitHub Releases（默认 `corral-dev/corral-tui`），发现新版本后先展示升级提示，再后台静默拉取平台压缩包与 `SHA256SUMS` 并用内置 `sha2` 校验解压到 `~/.cache/corral/update-staging/<version>/`，就绪后自动切换为 `ready` 提示；点击升级时无需依赖外部 `corral` 命令（Windows 仅分发 `corral-tui-rs.exe` + `corral.cmd`），直接原地执行 rename-then-replace（失败自动回滚）并用原路径拉起新版本，下次启动时自动清理残留 `.old*` 文件。
   - **Windows 官方插件随包分发与同步（`[FACT]`）**：`scripts/build-dist.sh:124`（`package_windows_tui`）随 Windows 压缩包打入 `plugins/`，`install.ps1:212`（`Install-BundledPlugins`）与 `corral-rs/crates/corral-tui/src/infra/updater.rs:380,1096`（`bin` 大小写不敏感匹配，插件同步移出 Unix 分支）同步到 `%LOCALAPPDATA%\Corral\share\corral\plugins`，保障启动时 `ensure_default_plugins_installed()` 自动安装启用 `smartlist` 及按需安装 `subswap`/`a2a`（早期漏打 `plugins/` 会导致静默跳过引导且弹窗报 `plugin source directory not found`）。
   - **Windows 插件执行与 `smartlist` 适配（`[FACT]`）**：`corral-rs/crates/corral-core/src/plugins.rs:935`（`build_plugin_command`）绕开 Windows 无法直接执行 POSIX shebang 脚本（`os error 193`），按 `.exe`/`.com` → `.cmd`/`.bat` → 同目录 `.exe`/`.cmd` 包装 → Python shebang → `python-venv` `src/<module>`（`.venv/Scripts/python.exe` > `python` > `python3` > `py -3`）分流，并注入 `PYTHONUTF8=1`、`PYTHONIOENCODING=utf-8`（防中文 Windows 默认 GBK 编码错误）及 RPC `CREATE_NO_WINDOW`（`0x0800_0000`）；`corral-rs/crates/corral-tui/src/infra/smartlist.rs:253` 复用该入口且 Windows 下无 `corral.exe` 时不向 `CORRAL_BIN` 传递 `corral.cmd`（避免误调 `corral-tui-rs.exe`）。`plugins/smartlist` 侧：`storage.py:11,238,277`（`msvcrt.locking` 替代 `fcntl`）、`llm.py:328`（Windows 用 `CREATE_NO_WINDOW` + `proc.kill()` 替代 `start_new_session`/`os.killpg`）、`ingest.py:181,243`（纯 TUI 安装下回退读取 `sidebar-snapshot.json`）。
   - macOS 交叉编译命令：`CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo build --release --target x86_64-pc-windows-gnu -p corral-tui --bin corral-tui-rs`（0 warnings，约 12 MB）。
   - 代码锚点：`corral-core/src/{paths.rs,shell_env.rs,host_viewers.rs,scanner.rs,direct_launch.rs}`、`corral-tmux/src/lib.rs`、`corral-tui/src/{main.rs,infra/tmux.rs,infra/updater.rs,terminal/proto.rs}`、`cli/install.ps1`。
   - 实机验收基线（2026-12-07，Windows 11 x64 `win`）：`corral-tui-rs.exe`（12.1 MB Release，200 帧中位 0.204 ms）+ `psmux 3.4.0` + `pi 1.8.0` + `subswap 1.17.4`（`subswap-opencode-go/deepseek-v4.1-flash`），已通过空格+中文目录启动、特殊字符/中文流式问答、`Ctrl+\`/`Ctrl+N`/`Ctrl+F`/`F2`/`Space` 多选、动态 Resize（`130×32`→`86×22`→`146×36`）及 `Ctrl+Q` 退出后 `corral-keepalive` 保活重连验收。

## 已知边界（分阶段完善）

- `corral-remote` / `corral-daemon` 的 Windows 服务化在后续迭代补齐；首期聚焦 `corral` CLI + `corral-tui` 本地托管、自更新与跨助手接力主路径。
- Shell 命令拦截 shim 暂保持 Unix only，后续按需补充 PowerShell profile 函数。

## 历史记录

- **2026-08-27**：Python/Textual 时期评估因缺乏原生 Windows tmux 替代方案而裁定不做 Windows 兼容；2026-12-07 完成纯 Rust `corral-rs` 重构并在 Windows 11 实机验证 `psmux` 后正式推翻并立项。
