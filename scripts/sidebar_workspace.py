#!/usr/bin/env python3
"""Right-hand A-design session workspace preview for sidebar-demo.py.

Pure stdlib rendering + local demo handlers. This module intentionally imports
nothing from sidebar-demo.py; the host passes its existing theme/helpers/session
maps through a context object (dict or attribute object) so render_row, hit
actions and SGR output stay on the existing path.

Required context keys
---------------------
th : dict (THEMES[0])
seg, tag : segment helpers
display_width, segs_width, truncate, wrap_display, left_right, clip_segments
sessions : A_BY_KEY
Optional: status_keys, a_status_color, split_keys (A_SPLIT)

Integration points in sidebar-demo.py (later, after clearance)
--------------------------------------------------------------
- compose_frame: for design 0 use
    right_rows = build_workspace_rows(ctx, right_w, content_h, state)
  and keep build_right_panel(...) unchanged for designs 1-3.
- compose_frame footer: for design 0 use
    footer = build_workspace_footer(ctx, cols, state)
  keeping old footers/panels for B/C/D. It includes clickable A-D switches.
- dispatch_action: if atype.startswith("workspace_"):
    return handle_workspace_action(state, action)
- design-0 key handling:
    if workspace_wants_key(state, key):
        changed = handle_workspace_key(state, key)
    else:
        changed = handle_a_key(state, key)
- handle_mouse wheel: when x > layout["sidebar_w"], y < layout["content_h"]
  and state["design"] == 0:
    if handle_workspace_wheel(state, kind):
        return True
- optional: call handle_workspace_blur(state) when clicking blank right-side
  space or switching designs.

No network, no subprocess, no production files.
"""

from __future__ import annotations

MODELS = ("GPT-5.4", "Claude 4.5", "Gemini 3")
AGENT_MODEL_BASE = {
    "Claude Code": 1,
    "Codex": 0,
    "Antigravity": 2,
    "Pi": 0,
    "Cursor": 0,
    "OpenCode": 0,
}
STATUS_LABELS = {
    "working": "工作中",
    "waiting": "等待回答",
    "unread": "未读",
    "idle": "已完成",
    "stopped": "已停止",
}
STATUS_KEY_FALLBACK = {
    "working": "status_working",
    "waiting": "status_waiting",
    "unread": "status_unread",
}
_MISSING = object()


def _tool(label: str, detail: str, *result: str) -> dict:
    return {"label": label, "detail": detail, "result": list(result)}


def _q(title: str, prompt: str, *options: str) -> dict:
    return {"title": title, "prompt": prompt, "options": list(options)}


DOMAIN_DEFAULTS = {
    "Corral": {
        "user": "继续把当前 Corral 交互整理到可验收的状态。",
        "assistant": [
            "我先核对现有实现和交互边界，再补上最小改动。",
            "已定位到需要处理的几处路径：",
        ],
        "bullets": [
            "键盘与点击共用同一份可见会话顺序",
            "左右区域独立维护滚动位置",
            "中文与 emoji 按显示列宽截断",
        ],
        "tool": _tool("读取 corral-tui/src/ui/mod.rs", "+42 −8", "已读取渲染与事件入口", "命中 sidebar / pane 布局分支"),
        "code": [
            "if x < sidebar_w {",
            "    scroll_sidebar(delta);",
            "} else {",
            "    scroll_chat(delta);",
            "}",
        ],
        "followup": "改动正在收尾，下一步补窄宽度与交互回归。",
        "tui": [
            "$ cargo test -p corral-tui",
            "  sidebar",
            "running 12 tests",
            "sidebar_keyboard ... ok",
            "sidebar_mouse ... ok",
            "12 passed; 0 failed",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认交互策略",
            "窄侧栏里的标题与操作如何取舍？",
            "保留标题，操作收进菜单",
            "保留操作，标题末尾省略",
            "按当前断点调整布局",
        ),
    },
    "Shelf": {
        "user": "继续完善 Shelf 的阅读体验与数据同步。",
        "assistant": [
            "我先核对页面层级与本地阅读数据，再处理细节。",
            "当前实现里，封面、简介与阅读进度可以保持单列主次。",
        ],
        "bullets": [
            "正文按动态字体行高换行，避免固定高度截断",
            "本地阅读进度优先保留，冲突项集中提示",
            "失败提示区分可重试与不可重试",
        ],
        "tool": _tool("读取 Shelf/BookDetailView.swift", "+28 −6", "已读取详情页布局", "命中简介与批注入口"),
        "code": [
            "Text(book.summary)",
            "    .lineSpacing(4)",
            "    .fixedSize(horizontal: false, vertical: true)",
        ],
        "followup": "页面已更新，等待在手机宽度下复核。",
        "tui": [
            "$ swift test --filter Shelf",
            "Test Suite passed",
            "8 tests, 0 failures",
            "18 books synced",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认导入策略",
            "导入失败时保留哪种处理方式？",
            "自动重试两次后汇总失败",
            "立即失败并定位到条目",
            "先跳过，稍后统一重试",
        ),
    },
    "Media Lab": {
        "user": "继续处理 Media Lab 的音视频与照片工作流。",
        "assistant": [
            "我先核对素材、时间轴与输出参数，再给出可执行结果。",
            "当前素材链路已经跑通，剩下需要确认的只有处理策略。",
        ],
        "bullets": [
            "时间轴与原始素材保持逐帧对齐",
            "代理输出沿用原始色彩空间标记",
            "清理重复照片时从不直接删除原件",
        ],
        "tool": _tool("执行 media inspect --json", "8 clips", "已读取 8 段素材元数据", "时间码一致 · 色彩空间 Rec.709"),
        "code": [
            "segments = align_transcript(",
            "    audio, transcript, diarize=False",
            ")",
        ],
        "followup": "检查结果已生成，确认策略后就能继续导出。",
        "tui": [
            "$ media compare --proxy 4k",
            "clip 01: ΔE 1.2 ok",
            "clip 02: ΔE 0.8 ok",
            "timecode aligned · 8 clips",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认处理方式",
            "多人对话转写稿如何分段？",
            "按停顿自动分段",
            "整段仅标时间戳",
            "先合并再手动整理",
        ),
    },
    "Release": {
        "user": "继续跟进发布队列与安装校验。",
        "assistant": [
            "我先检查队列状态和最近一次回执，再补上可追溯日志。",
            "当前流程里，提交、等待和落盘三段边界已经清楚。",
        ],
        "bullets": [
            "每次提交都记录可追溯的请求 ID",
            "回执轮询采用退避间隔，避免刷接口",
            "失败时保留上一版本与回滚路径",
        ],
        "tool": _tool("读取 scripts/release.py", "+19 −4", "已读取发布队列分支", "命中公证等待与回滚路径"),
        "code": [
            "for delay in backoff(2, 30):",
            "    status = poll(request_id)",
            "    log(request_id, status)",
        ],
        "followup": "发布流程保持监听，收到回执后会自动继续。",
        "tui": [
            "$ release.py --dry-run",
            "notarize: waiting",
            "dmg: Corral-1.4.2.dmg",
            "status: queued",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认超时策略",
            "公证回执超时后如何处理？",
            "自动重试一次公证",
            "暂停并通知我",
            "跳过公证继续发布",
        ),
    },
    "Notes": {
        "user": "继续整理笔记、链接与导出格式。",
        "assistant": [
            "我先核对现有笔记结构和索引方式，再整理输出。",
            "已把可复用的部分收拢成统一索引：",
        ],
        "bullets": [
            "双向链接只保留标题与来源，减少噪声",
            "标签统一小写并合并同义项",
            "孤立笔记集中提示，不混进正文",
        ],
        "tool": _tool("读取 notes/index.md", "34 notes", "已建立 34 篇笔记索引", "双向链接 86 条 · 标签 21 个"),
        "code": [
            "backlinks[target].append(source)",
            "tags = normalize_tags(tags)",
        ],
        "followup": "整理结果已保存，可以继续补充或导出。",
        "tui": [
            "$ notes export --md",
            "34 notes indexed",
            "highlights: 128",
            "export written",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认导出格式",
            "高亮笔记默认导出成什么格式？",
            "Markdown，便于继续编辑",
            "JSON，保留全部结构",
            "EPUB 注释，贴近阅读器",
        ),
    },
    "Platform": {
        "user": "继续排查平台侧的运行时与路由问题。",
        "assistant": [
            "我先核对安装状态与最近一次请求日志，再收拢边界。",
            "目前问题集中在一处策略选择：",
        ],
        "bullets": [
            "活跃运行时逐一校验命令路径与版本",
            "路由回退保留请求来源与尝试次数",
            "告警在同一配额下合并静默",
        ],
        "tool": _tool("读取 gateway/router.go", "+15 −3", "已读取回退与重试逻辑", "命中超时窗口与退避分支"),
        "code": [
            "for attempt := 0; attempt < maxRetries; attempt++ {",
            "    tryFallback(ctx, backoff(attempt))",
            "}",
        ],
        "followup": "确认策略后，我会补上退避与取消测试。",
        "tui": [
            "$ corral doctor runtime",
            "claude: ok",
            "codex: ok",
            "opencode: ok",
            "cursor: ok",
            "pi: ok",
            "antigravity: ok",
        ],
        "activity": "正在处理",
        "question": _q(
            "需要确认超时策略",
            "主路由超时后，回退请求最多重试几次？",
            "最多 2 次，指数退避",
            "只重试 1 次，快速失败",
            "不重试，提示切换模型",
        ),
    },
    "Default": {
        "user": "继续处理当前工作区里的任务。",
        "assistant": ["我先核对当前状态，再整理下一步。"],
        "bullets": ["保持现有行为不回归", "只做必要的局部改动", "补上最小验证"],
        "tool": _tool("读取当前工作区", "仅演示", "工作区状态正常", "没有待处理的阻塞项"),
        "code": ["status = inspect_workspace()", "if status.clean: continue_work()"],
        "followup": "准备就绪，可以继续下一步。",
        "tui": ["$ corral status", "workspace ready"],
        "activity": "正在处理",
        "question": _q("需要确认方案", "继续之前需要确认处理方式。", "按当前方案继续", "先对比再决定", "暂停并保留现状"),
    },
}


SCENARIOS = {
    # Corral
    "n1": {
        "user": "整理一份侧栏交互验收清单，覆盖键盘、鼠标和窄宽度。",
        "assistant": ["我按交互路径先分成三组，再从当前实现核对边界。"],
        "bullets": [
            "选中、折叠与滚动保持同一套可见顺序",
            "点击区域按显示列宽计算，中文标题不越界",
            "78 列与 120 列分别检查粘性标题",
        ],
        "tool": _tool("读取 cli/scripts/sidebar-demo.py", "+24 −0", "核对 compose_frame / build_body_a_view", "提取 6 项可验收交互"),
        "code": [
            "checklist = [",
            "    'keyboard', 'mouse', 'wheel',",
            "    'sticky-header', 'responsive',",
            "]",
        ],
        "followup": "清单初稿完成，正在补齐边界用例。",
        "activity": "正在整理清单",
    },
    "n2": {
        "user": "新会话先准备好平台侧的上下文。",
        "assistant": ["首轮整理完成：工作区是干净的，可以直接开始新任务。"],
        "bullets": [
            "当前没有未提交的改动",
            "活跃运行时均已检查",
            "可以直接接收第一条指令",
        ],
        "tool": _tool("读取 workspace 状态", "ready", "branch: main", "tests: 128 passed"),
        "code": ["workspace: clean", "branch: main", "tests: 128 passed"],
        "followup": "上下文就绪，可以继续输入第一条指令。",
    },
    "a1": {
        "user": "持续监听终端实时会话，让输出同步保持低延迟。",
        "assistant": ["实时通道已接上，目前在同一屏内刷新最近的输出块。"],
        "bullets": [
            "仅推送增量输出，空闲时保持安静",
            "断线后从最后确认位置续传",
            "分屏各自维护终端缓冲区",
        ],
        "tool": _tool("执行 tmux -C capture-pane", "12 行输出", "已捕获最后一个输出块", "与上一次快照差异 4 行"),
        "code": [
            "for chunk in output_stream:",
            "    apply_delta(pane, chunk)",
            "    mark_checkpoint(pane)",
        ],
        "followup": "监听仍在运行，等待下一段输出。",
        "activity": "正在监听输出",
    },
    "a2": {
        "user": "盯住发布队列，公证回执一到就继续发布。",
        "assistant": ["公证任务已提交，当前在等待 Apple 回执。"],
        "bullets": [
            "请求 ID 已记录，便于后续追溯",
            "轮询间隔从 2s 逐步退避到 30s",
            "收到回执后会继续装订与发布",
        ],
        "tool": _tool("执行 xcrun notarytool submit --wait", "等待回执", "submission accepted", "request id: 7f3a-…-e21c"),
        "code": [
            "status = await notarize(dmg)",
            "if status == 'Accepted':",
            "    staple(dmg)",
        ],
        "followup": "队列保持监听，收到回执后自动继续。",
        "question": _q(
            "回执超时处理",
            "20 分钟仍未收到回执怎么办？",
            "自动重试公证",
            "暂停并通知我",
            "跳过公证继续",
        ),
    },
    "c1": {
        "user": "补全终端会话列表的键盘导航与鼠标点击。",
        "assistant": [
            "我先核对了会话列表和主面板的事件边界。",
            "已经定位到三处关键路径：",
        ],
        "bullets": [
            "选中态复用侧栏投影顺序，折叠分组后自动校正",
            "滚轮按指针所在区域分发，侧栏与对话独立滚动",
            "标题按显示列宽截断，中文与 emoji 不撕裂",
        ],
        "tool": _tool("读取 cli/scripts/sidebar-demo.py", "+38 −6", "已读取 compose_frame / handle_mouse", "命中滚轮隔离分支"),
        "code": [
            "if x < sidebar_w:",
            "    scroll_sidebar(delta)",
            "else:",
            "    scroll_chat(delta)",
        ],
        "followup": "回归用例已补到 78 列和 120 列，等构建结果。",
        "activity": "正在跑回归",
    },
    "c2": {
        "user": "从历史会话提炼桌面与移动端测试要点，整理成验收清单。",
        "assistant": ["已从会话记录里归纳出可复用的验收项。"],
        "bullets": [
            "启动与恢复：冷启动、断线重连、离线缓存",
            "交互：滚动、分屏、键盘与触控路径",
            "视觉：窄宽度截断与粘性标题",
        ],
        "tool": _tool("检索历史会话", "命中 14 条", "检索词：验收 / 滚动 / 分屏", "合并为 9 项可执行检查"),
        "code": [
            "cases = ['launch', 'reconnect', 'offline']",
            "assert all(run(case) for case in cases)",
        ],
        "followup": "清单已归档到笔记，可以直接复用。",
    },
    "c3": {
        "user": "统一 Mac 与 iPhone 的滚动粘性标题。",
        "assistant": ["两端目前差在标题吸顶的触发条件，我将共享同一套阈值。"],
        "bullets": [
            "吸顶区最多保留 3 行，避免遮挡内容",
            "底部粘性头只在下一分组临近时出现",
            "滚动方向变化时立即更新当前分组",
        ],
        "tool": _tool("读取 apple/Shared/SessionListView.swift", "+31 −8", "已读取两端粘性标题实现", "命中吸顶阈值与底部预留计算"),
        "code": [
            "if nextHeader <= viewport.bottom {",
            "    pinBottom(nextHeader)",
            "}",
        ],
        "followup": "共享阈值已对齐，正在跑两端快照。",
        "activity": "正在对齐阈值",
    },
    "c4": {
        "user": "整理 emoji 与会话标题中的长文本截断，先给出统一策略。",
        "assistant": ["截断策略只剩 emoji 这一处边界需要确认。"],
        "bullets": [
            "按显示列宽逐字截断，不撕裂宽字符",
            "省略号固定占 1 列，标题始终单行",
            "窄侧栏保持中文可读，不强行换行",
        ],
        "tool": _tool("读取 cli/scripts/sidebar-demo.py", "+12 −3", "已对比 6 个含 emoji 的标题", "确认 display_width / truncate 行为"),
        "code": [
            "title = truncate(raw, max_w)",
            "if display_width(title) > max_w:",
            "    title = take_width(title, max_w - 1) + '…'",
        ],
        "followup": "确认策略后我补上对应回归。",
        "question": _q(
            "需要确认截断策略",
            "窄侧栏里 emoji 标题如何取舍？",
            "保留完整 emoji",
            "按列宽截断",
            "隐藏 emoji",
        ),
    },
    "c5": {
        "user": "修复长中文标题在窄侧栏中的截断与换行问题。",
        "assistant": ["已经修好窄侧栏标题截断：中文按显示列宽换行，末尾使用单字符省略号。"],
        "bullets": [
            "标题不再越过右侧时间列",
            "emoji 与中文混排保持完整字符",
            "折叠分组后选中项自动滚入视野",
        ],
        "tool": _tool("运行 sidebar-demo.py --smoke", "通过", "sidebar-demo smoke ok", "78 列与 120 列布局正常"),
        "code": [
            "title = truncate(title, max_w - 2)",
            "rows.append(wrap_display(title, max_w))",
        ],
        "followup": "回归已通过，等你查看效果。",
    },
    # Shelf
    "s1": {
        "user": "重新设计图书详情页，让批注入口更自然。",
        "assistant": ["我保留了封面与简介的主次关系，把批注放到阅读动作旁边。"],
        "bullets": [
            "书名、作者与进度形成单列层级",
            "批注入口跟随当前阅读位置",
            "长中文简介按舒适行高换行",
        ],
        "tool": _tool("读取 Shelf/BookDetailView.swift", "+52 −18", "已渲染详情页首版", "命中封面、简介与批注入口"),
        "code": [
            "BookHeader(title: book.title)",
            "AnnotationEntry(at: progress)",
            "ReadingStats(book)",
        ],
        "followup": "详情页首版已渲染，正在核对手机宽度。",
        "activity": "正在渲染页面",
    },
    "s2": {
        "user": "同步微信读书书架与本地 EPUB 元数据。",
        "assistant": ["同步完成：本地 18 本，远端 16 本，2 本待补齐元数据。"],
        "bullets": [
            "以 ISBN 为主键合并，保留本地阅读进度",
            "缺失封面时回退到 EPUB 内嵌图",
            "冲突记录留在待确认列表",
        ],
        "tool": _tool("执行 shelf sync --dry-run", "18 books", "merged: 16 ok", "pending metadata: 2"),
        "code": ["merge(remote, local, key='isbn')", "prefer(local, 'progress')"],
        "followup": "已生成同步摘要，可继续处理 2 本缺项。",
    },
    "s3": {
        "user": "排查长篇中文简介在手机端的行高。",
        "assistant": ["问题来自固定行高覆盖了动态字体。已改为默认行距并限制最大宽度。"],
        "bullets": [
            "正文按动态字体行高自动换行",
            "最大宽度不超过 36 个中文字符",
            "小屏与超大字号下都不裁切",
        ],
        "tool": _tool("读取 BookDetailView.swift", "−6 行", "已移除固定 frame(height:)", "改为 lineSpacing + fixedSize"),
        "code": [
            "Text(book.summary)",
            "    .lineSpacing(4)",
            "    .fixedSize(horizontal: false, vertical: true)",
        ],
        "followup": "修复完成，长简介在 6.1 英寸屏上显示正常。",
    },
    "s4": {
        "user": "优化离线阅读进度的合并逻辑与冲突提示。",
        "assistant": ["正在把进度合并改成按时间戳取最新，同时保留冲突记录。"],
        "bullets": [
            "本地与远端进度以更新时间较新者为准",
            "冲突条只出现一次，可手动选择保留",
            "离线队列恢复后自动重放",
        ],
        "tool": _tool("执行 swift test --filter ReadingProgress", "3 tests", "test_merge_latest: passed", "test_offline_replay: passed"),
        "code": [
            "if local.updatedAt >= remote.updatedAt {",
            "    return local",
            "}",
        ],
        "followup": "单测通过，正在补冲突提示文案。",
        "activity": "正在补冲突提示",
    },
    "s5": {
        "user": "整理导入失败时的重试与错误提示。",
        "assistant": ["已把导入失败拆成可重试与不可重试两类，并统一错误提示。"],
        "bullets": [
            "网络与临时解析失败自动重试 2 次",
            "EPUB 损坏直接给出定位信息",
            "队列结束后汇总失败条目",
        ],
        "tool": _tool("执行 shelf import --test", "4 cases", "retryable: 2", "invalid epub: 1"),
        "code": [
            "if error.retryable {",
            "    scheduleRetry(attempt: +1)",
            "}",
        ],
        "followup": "错误提示已统一，等待你确认文案。",
    },
    # Media Lab
    "m1": {
        "user": "把播客音频转写与时间轴对齐做成自动流程。",
        "assistant": ["转写和时间轴已经能对齐，但说话人分段方式需要你定。"],
        "bullets": [
            "42 分钟音频已完整转写",
            "每段文字都带可回跳时间戳",
            "多人对话可保留说话人标记",
        ],
        "tool": _tool("执行 media transcribe --align", "42m 音频", "transcript segments: 186", "timeline aligned: 100%"),
        "code": [
            "segments = align_transcript(",
            "    audio, transcript, diarize=False",
            ")",
        ],
        "followup": "对齐结果已生成，确认分段后就能导出。",
        "question": _q(
            "需要确认分段策略",
            "多人对话转写稿如何分段？",
            "按停顿自动分段",
            "整段仅标时间戳",
            "先合并再手动整理",
        ),
    },
    "m2": {
        "user": "验证 4K 视频代理剪辑的色彩一致性。",
        "assistant": ["代理与原始素材的色差在容差内，Rec.709 输出保持一致。"],
        "bullets": [
            "8 段素材逐一比对峰值色差",
            "代理时间码与原始完全对齐",
            "仅音频电平有 −0.2 dB 偏差",
        ],
        "tool": _tool("执行 media compare --proxy", "8 clips", "max ΔE: 1.4", "timecode aligned: 8/8"),
        "code": [
            "assert max_delta_e(proxy, source) < 2.0",
            "assert proxy.timecode == source.timecode",
        ],
        "followup": "验证通过，可以继续代理剪辑。",
    },
    "m3": {
        "user": "清理重复照片并保留原始拍摄时间。",
        "assistant": ["扫描到 126 组重复照片，已优先保留含 EXIF 拍摄时间的原始文件。"],
        "bullets": [
            "每组保留画质最高且含拍摄时间的一张",
            "其余照片只移动到待清理目录",
            "清理前输出完整预演清单",
        ],
        "tool": _tool("执行 photoctl dedup --dry-run", "126 groups", "originals kept: 126", "archived candidates: 214"),
        "code": [
            "keep = max(group, key=has_original_time)",
            "archive(others)",
        ],
        "followup": "预演完成，没有删除任何原始文件。",
    },
    # Release
    "r1": {
        "user": "检查 macOS 公证流程里的异步等待日志。",
        "assistant": ["正在梳理异步等待日志，确认每次提交都有可追溯的回执 ID。"],
        "bullets": [
            "提交后记录请求 ID 与开始时间",
            "轮询间隔从 2s 退避到 30s",
            "超时前保留最后一次服务端状态",
        ],
        "tool": _tool("读取 scripts/release.py", "+19 −4", "已读取公证等待分支", "命中 request_id 与退避循环"),
        "code": [
            "for delay in backoff(2, 30):",
            "    status = poll(request_id)",
            "    log(request_id, status)",
        ],
        "followup": "日志已补全，等待下一次公证任务验证。",
        "activity": "正在检查日志",
    },
    "r2": {
        "user": "更新 Homebrew tap 的下载校验与回滚路径。",
        "assistant": ["Formula 已加入 SHA256 校验，失败时回滚到上一版本。"],
        "bullets": [
            "下载后校验 SHA256 与发布清单一致",
            "校验失败保留旧版本并提示重试",
            "回滚路径只改 tap 不碰本机二进制",
        ],
        "tool": _tool("执行 release.py --dry-run", "tap updated", "sha256: verified", "rollback target: v1.4.1"),
        "code": [
            'sha256 "9c2f…d81a"',
            'url "https://github.com/…/Corral-1.4.2.dmg"',
        ],
        "followup": "校验和回滚路径都通过了干跑。",
    },
    "r3": {
        "user": "整理容器镜像发布前的健康检查清单。",
        "assistant": ["发布前检查已收拢为 5 项，覆盖启动、探活与回滚。"],
        "bullets": [
            "镜像可启动且健康检查返回 200",
            "配置与密钥不写入镜像层",
            "回滚镜像标签保留至少 3 个版本",
        ],
        "tool": _tool("读取 deploy/healthcheck.yaml", "5 checks", "startup: ok", "probe /healthz: 200"),
        "code": ["./scripts/healthcheck.sh --image corral-relay:ci"],
        "followup": "清单已整理完成，可以并入发布流程。",
    },
    "r4": {
        "user": "补充 iOS 真机安装回执丢失的排查步骤。",
        "assistant": ["正在核对真机安装回执的写入时机，补上丢失时的恢复路径。"],
        "bullets": [
            "安装完成后立即落盘回执文件",
            "设备日志存在时从安装记录恢复",
            "两者都缺失时提示重新安装一次",
        ],
        "tool": _tool("读取 scripts/ios_deliver.py", "+27 −5", "已定位回执写入点", "补充设备日志回退读取"),
        "code": [
            "if not receipt.exists():",
            "    recover_from_device_install_log()",
        ],
        "followup": "排查步骤已补入发布手册，正在验证。",
        "activity": "正在补排查步骤",
    },
    # Notes
    "k1": {
        "user": "整理读书笔记的双向链接与标签体系。",
        "assistant": ["已把笔记里的双向链接和标签归并成两套稳定索引。"],
        "bullets": [
            "链接索引只记录标题与来源",
            "标签统一小写并合并同义项",
            "孤立笔记在周回顾里提示",
        ],
        "tool": _tool("读取 notes/links.md", "34 notes", "backlinks: 86", "tags normalized: 21"),
        "code": [
            "backlinks[target].append(source)",
            "tags = normalize_tags(tags)",
        ],
        "followup": "整理结果已保存，等你查看。",
    },
    "k2": {
        "user": "归档本周会议记录并提取待办。",
        "assistant": ["正在归档本周会议记录，并提取可以落到人的待办。"],
        "bullets": [
            "按日期归档 6 份会议记录",
            "待办自动带负责人和截止时间",
            "未指定负责人的条目单独提示",
        ],
        "tool": _tool("读取 notes/2026-w51.md", "6 meetings", "meetings parsed: 6", "actions extracted: 9"),
        "code": [
            "for item in extract_actions(notes):",
            "    todo.add(owner=item.owner)",
        ],
        "followup": "已提取 9 条待办，还剩两组会议待核对。",
        "activity": "正在提取待办",
    },
    "k3": {
        "user": "收集离线阅读器的高亮导出格式。",
        "assistant": ["已对比 Markdown、JSON 与 EPUB 注释三种导出方式，推荐 Markdown 作为默认。"],
        "bullets": [
            "Markdown 便于继续编辑和同步",
            "JSON 保留位置与颜色等完整字段",
            "EPUB 注释更贴近阅读器内查看",
        ],
        "tool": _tool("执行 notes export --formats", "3 formats", "markdown: ok", "json: ok", "epub: ok"),
        "code": ["export(highlights, format='markdown')"],
        "followup": "格式对比已完成，默认导出已设为 Markdown。",
    },
    # Platform
    "p1": {
        "user": "排查模型路由回退时的超时重试。",
        "assistant": ["已定位到回退后的重试窗口重叠，需要你确认超时策略。"],
        "bullets": [
            "回退请求之间需要保留取消信号",
            "重试窗口不应超过主请求超时",
            "每次回退记录原因与耗时",
        ],
        "tool": _tool("读取 gateway/router.go", "+15 −3", "已读取回退与重试循环", "命中超时窗口重叠分支"),
        "code": [
            "for attempt := 0; attempt < maxRetries; attempt++ {",
            "    tryFallback(ctx, backoff(attempt))",
            "}",
        ],
        "followup": "确认后我就补上退避与取消测试。",
        "question": _q(
            "需要确认超时策略",
            "主路由超时后，回退最多重试几次？",
            "最多 2 次退避",
            "只重试 1 次",
            "不重试直接切换",
        ),
    },
    "p2": {
        "user": "校验多运行时安装状态与工具链版本。",
        "assistant": ["正在逐一校验已安装运行时的命令路径与版本。"],
        "bullets": [
            "6 个活跃运行时全部纳入检查",
            "版本输出保留末行，避免噪声",
            "缺失运行时标记为未安装",
        ],
        "tool": _tool("执行 corral doctor runtime", "6 checks", "installed: 6", "version warnings: 1"),
        "code": [
            "for rt in active_runtimes:",
            "    check(rt.command, rt.version)",
        ],
        "followup": "还有两个运行时的版本输出待确认。",
        "activity": "正在校验版本",
    },
    "p3": {
        "user": "梳理网关配额告警的静默窗口。",
        "assistant": ["告警静默窗口已梳理为三级，避免同一配额反复打扰。"],
        "bullets": [
            "首次触发立即通知",
            "30 分钟内同配额合并提醒",
            "恢复后清空静默记录",
        ],
        "tool": _tool("读取 gateway/alerts.yaml", "3 windows", "dedupe: quota_id", "silence: 30m"),
        "code": ["silence: 30m", "dedupe: quota_id"],
        "followup": "策略已整理完成，可以并入告警配置。",
    },
}



# ---------------------------------------------------------------------------
# Constants for Design-A workspace chrome, models, folds, and quotas
# ---------------------------------------------------------------------------

MODEL_CATALOG = [
    ("GPT-5.4", ("low", "medium", "high", "max")),
    ("Claude 4.5", ("medium", "high", "max")),
    ("Gemini 3", ("low", "medium", "high")),
]
AGENT_DEFAULT_MODEL = {
    "Claude Code": ("Claude 4.5", "high"),
    "Codex": ("GPT-5.4", "high"),
    "Antigravity": ("Gemini 3", "medium"),
    "Pi": ("GPT-5.4", "medium"),
    "Cursor": ("Claude 4.5", "medium"),
    "OpenCode": ("GPT-5.4", "medium"),
}
SPLIT_RUNTIMES = (
    ("Terminal", "shell"),
    ("Claude", "Claude Code"),
    ("Codex", "Codex"),
    ("Pi", "Pi"),
    ("Antigravity", "Antigravity"),
)
SPINNER_FRAMES = ("⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏")
QUOTA_FIXTURES = (
    ("Claude Code", 0.34, "5h 窗口 · 2h18m 后重置", "ok"),
    ("Codex", 0.72, "本周额度 · 1d09h 后重置", "warn"),
    ("Antigravity", 0.19, "今日额度 · 11h42m 后重置", "ok"),
    ("OpenCode", 0.56, "月度额度 · 9d 后重置", "ok"),
)
DEFAULT_STEPS_BY_DOMAIN = {
    "Corral": [
        "Read cli/corral-rs/crates/corral-tui/src/ui/pane/mod.rs",
        "Checked sidebar and pane hit-test bounds",
        "Ran 12 sidebar projection checks",
    ],
    "Shelf": [
        "Read Shelf/BookDetailView.swift",
        "Checked dynamic font line-spacing constraints",
        "Verified 8 Shelf layout snapshots",
    ],
    "Media Lab": [
        "Ran media inspect --json across 8 clips",
        "Verified Rec.709 color-space tags",
        "Checked frame-accurate transcript alignment",
    ],
    "Release": [
        "Read scripts/release.py queue loop",
        "Verified backoff intervals and receipt logs",
        "Checked rollback path to previous build",
    ],
    "Notes": [
        "Read notes/index.md (34 notes)",
        "Normalized 21 duplicate lowercase tags",
        "Rebuilt 86 backlink entries",
    ],
    "Platform": [
        "Read gateway/router.go fallback path",
        "Verified active runtime binary paths",
        "Checked quota-scoped alert silencing",
    ],
}


def _guess_code_lang(code_lines: list) -> str:
    joined = "\n".join(str(line) for line in code_lines)
    if "func " in joined or ":=" in joined or "package " in joined:
        return "go"
    if "let " in joined or "fn " in joined or "match " in joined or "unwrap" in joined:
        return "rust"
    if "Text(" in joined or ".lineSpacing" in joined or "struct " in joined:
        return "swift"
    if "def " in joined or ("if " in joined and ":" in joined) or ("for " in joined and ":" in joined):
        return "python"
    if "{" in joined and "}" in joined:
        return "rust"
    return "text"


def _scene_for(key: str, session: dict) -> dict:
    project = str(session.get("project", ""))
    base = DOMAIN_DEFAULTS.get(project, DOMAIN_DEFAULTS["Default"])
    override = SCENARIOS.get(key, {})
    scene = dict(base)
    scene.update(override)
    if "user" not in override:
        scene["user"] = f"继续处理：{session.get('title', '当前会话')}"
    scene.setdefault("assistant", [])
    scene.setdefault("bullets", [])
    scene.setdefault("tool", {})
    scene.setdefault("code", [])
    scene.setdefault("followup", "")
    scene.setdefault("tui", [])
    scene.setdefault("activity", "正在处理")
    if isinstance(scene.get("assistant"), str):
        scene["assistant"] = [scene["assistant"]]
    if isinstance(scene.get("bullets"), str):
        scene["bullets"] = [scene["bullets"]]
    if isinstance(scene.get("code"), str):
        scene["code"] = [scene["code"]]
    if isinstance(scene.get("tui"), str):
        scene["tui"] = [scene["tui"]]
    if "steps" not in scene or not scene["steps"]:
        tool_lbl = str((scene.get("tool") or {}).get("label", ""))
        default_steps = list(DEFAULT_STEPS_BY_DOMAIN.get(project, DEFAULT_STEPS_BY_DOMAIN["Corral"]))
        if tool_lbl:
            default_steps[0] = tool_lbl
        scene["steps"] = default_steps
    scene.setdefault("code_lang", _guess_code_lang(scene.get("code") or []))
    return scene


# ---------------------------------------------------------------------------
# State and context
# ---------------------------------------------------------------------------


def default_workspace_state() -> dict:
    return {
        "sidebar_hidden": False,
        "focused": False,
        "active_pane": 0,
        "active_key": None,
        "last_key": None,
        "drafts": {},
        "chat_scroll": {},
        "expanded_tools": set(),
        "expanded_folds": set(),
        "modes": {},
        "split": {},
        "answers": {},
        "question_collapsed": set(),
        "stopped": set(),
        "models": {},
        "local_echo": {},
        "hud_open": set(),
        "settings": {
            "auto_collapse_turns": True,
            "show_prompts_hud": True,
            "compact_composer": False,
        },
        "toast": None,
        "tick": 0,
        "_view": {},
        "_pane_views": [],
        "_sample_key": None,
        "_all_sessions": {},
    }


def _ensure_ws(state: dict) -> dict:
    ws = state.get("workspace")
    if not isinstance(ws, dict):
        ws = default_workspace_state()
        state["workspace"] = ws
        return ws
    defaults = default_workspace_state()
    for key, value in defaults.items():
        if key not in ws:
            ws[key] = value
    for key in ("drafts", "chat_scroll", "modes", "split", "answers", "models", "local_echo", "settings", "_view", "_all_sessions"):
        if not isinstance(ws.get(key), dict):
            ws[key] = dict(defaults[key]) if isinstance(defaults[key], dict) else {}
    for sk, sv in defaults["settings"].items():
        ws["settings"].setdefault(sk, sv)
    for key in ("expanded_tools", "expanded_folds", "question_collapsed", "stopped", "hud_open"):
        if not isinstance(ws.get(key), set):
            ws[key] = set(ws.get(key) or ())
    if not isinstance(ws.get("_pane_views"), list):
        ws["_pane_views"] = []
    if ws.get("active_pane") not in (0, 1):
        ws["active_pane"] = 0
    return ws


def _ctx_get(ctx, name: str, default=_MISSING):
    if isinstance(ctx, dict):
        if name in ctx:
            return ctx[name]
    elif hasattr(ctx, name):
        return getattr(ctx, name)
    if default is not _MISSING:
        return default
    raise KeyError(f"sidebar_workspace context missing {name!r}")


def _resolve_ctx(ctx) -> dict:
    try:
        th = _ctx_get(ctx, "th")
    except KeyError:
        th = _ctx_get(ctx, "theme")
    resolved = {"th": th}
    for name in (
        "seg",
        "tag",
        "display_width",
        "segs_width",
        "truncate",
        "wrap_display",
        "left_right",
        "clip_segments",
        "sessions",
    ):
        resolved[name] = _ctx_get(ctx, name)
    for name in ("status_keys", "a_status_color", "split_keys", "sidebar_hidden", "smart", "modal"):
        resolved[name] = _ctx_get(ctx, name, None)
    return resolved


def _tok(th: dict, name: str, fallback: str) -> str:
    return th.get(name) or th.get(fallback) or th["bg"]


def _current_key(state: dict):
    a = state.get("a")
    if not isinstance(a, dict):
        return None
    sel = a.get("sel")
    if isinstance(sel, str) and sel.startswith("s:"):
        return sel[2:]
    return None


def _split_peer_key(state: dict, key: str | None) -> str | None:
    if not key:
        return None
    ws = _ensure_ws(state)
    val = ws.get("split", {}).get(key)
    if not val:
        return None
    if isinstance(val, str):
        return val
    return _default_peer_key(ws.get("_all_sessions") or {}, key, None)


def _active_key_for_pane(state: dict) -> str | None:
    ws = _ensure_ws(state)
    primary = _current_key(state)
    if not primary:
        return None
    peer = _split_peer_key(state, primary)
    if peer and ws.get("active_pane") == 1:
        return peer
    return primary


def _status_color(res: dict, status: str) -> str:
    th = res["th"]
    fn = res.get("a_status_color")
    if fn is not None:
        try:
            return fn(th, status)
        except Exception:
            pass
    keys = res.get("status_keys") or STATUS_KEY_FALLBACK
    key = keys.get(status) or STATUS_KEY_FALLBACK.get(status)
    if key:
        return th.get(key, th["muted"])
    if status == "stopped":
        return _tok(th, "danger", "muted")
    return th.get("status_" + status, th["muted"])


def _effective_status(session: dict, key: str, ws: dict) -> str:
    base = str(session.get("status", "idle"))
    if key in ws.get("stopped", set()):
        return "stopped"
    if base == "waiting" and key in ws.get("answers", {}):
        return "working"
    return base


def _mode_for(ws: dict, key: str) -> str:
    if key == "__shell__":
        return "tui"
    mode = ws.get("modes", {}).get(key, "chat")
    return "tui" if mode == "tui" else "chat"


def _model_tuple_for(session: dict, key: str, ws: dict) -> tuple[str, str]:
    saved = ws.get("models", {}).get(key)
    if isinstance(saved, (tuple, list)) and len(saved) == 2:
        return str(saved[0]), str(saved[1])
    agent = str(session.get("agent", ""))
    return AGENT_DEFAULT_MODEL.get(agent, ("GPT-5.4", "medium"))


def _model_for(session: dict, key: str, ws: dict) -> str:
    model, effort = _model_tuple_for(session, key, ws)
    return f"{model} · {effort}"


def _wrap_lines(res: dict, text: str, max_w: int) -> list[str]:
    wrap = res["wrap_display"]
    out: list[str] = []
    for para in str(text).split("\n"):
        out.extend(wrap(para, max(1, max_w)))
    return out or [""]


def _tail_to_width(res: dict, text: str, max_w: int) -> str:
    if max_w <= 0:
        return ""
    display_width = res["display_width"]
    if display_width(text) <= max_w:
        return text
    ell = "…"
    budget = max(0, max_w - display_width(ell))
    used = 0
    tail: list[str] = []
    for ch in reversed(text):
        w = display_width(ch)
        if used + w > budget:
            break
        tail.append(ch)
        used += w
    return ell + "".join(reversed(tail))


def _time_label(value: str) -> str:
    return "刚刚" if value == "now" else str(value)


def _pad_to_col(segs: list, col_w: int, bg: str, fg: str, res: dict) -> list:
    clip = res["clip_segments"]
    sw = res["segs_width"]
    clipped = clip(segs, col_w)
    pad = max(0, col_w - sw(clipped))
    if pad > 0:
        return list(clipped) + [(" " * pad, {"fg": fg, "bg": bg})]
    return list(clipped)


def _tag_untagged(segs: list, action: dict) -> list:
    """Attach fallback hit action only to segments that lack an explicit hit."""
    out = []
    for text, st in segs:
        if st and st.get("hit") is not None:
            out.append((text, st))
        else:
            out.append((text, {**(st or {}), "hit": action}))
    return out


def _fill_row_bg(segs: list, bg: str) -> list:
    out = []
    for text, st in segs:
        if not text:
            continue
        nst = dict(st) if st else {}
        if "bg" not in nst:
            nst["bg"] = bg
        out.append((text, nst))
    return out


def _center_col(col_segs: list, pw: int, col_w: int, pad_l: int, pad_r: int, canvas_bg: str, card_bg: str, fg: str, res: dict, *, right_gutter: list | None = None) -> tuple:
    padded_col = _pad_to_col(_fill_row_bg(col_segs, card_bg), col_w, card_bg, fg, res)
    left = [(" " * pad_l, {"fg": fg, "bg": canvas_bg})] if pad_l > 0 else []
    if right_gutter is not None and pad_r > 0:
        gw = res["segs_width"](right_gutter)
        rem_r = max(0, pad_r - gw)
        right = list(right_gutter) + ([(" " * rem_r, {"fg": fg, "bg": canvas_bg})] if rem_r > 0 else [])
    else:
        right = [(" " * pad_r, {"fg": fg, "bg": canvas_bg})] if pad_r > 0 else []
    return (left + padded_col + right, canvas_bg, fg)


def _default_peer_key(sessions: dict, key: str, split_keys: list | None) -> str | None:
    if split_keys and key in split_keys:
        for cand in split_keys:
            if cand != key and cand in sessions:
                return cand
    project = (sessions.get(key) or {}).get("project")
    for cand, item in sessions.items():
        if cand != key and item.get("project") == project:
            return cand
    for cand in sessions:
        if cand != key:
            return cand
    return None


def _session_for_key(sessions: dict, key: str | None) -> dict | None:
    if key == "__shell__":
        return {
            "key": "__shell__",
            "title": "Terminal",
            "project": "Corral",
            "agent": "Shell",
            "turns": 0,
            "time": "now",
            "status": "idle",
        }
    if not key:
        return None
    return sessions.get(key)


def _scene_for_key(key: str, session: dict) -> dict:
    if key == "__shell__":
        return {
            "tui": [
                "$ pwd",
                "/Users/demo/Codes/Corral",
                "$ git status --short",
                " M scripts/sidebar-demo.py",
                " M scripts/sidebar_workspace.py",
                "$ python3 scripts/sidebar-demo.py --smoke",
                "sidebar-demo smoke ok",
            ],
            "activity": "交互式终端就绪",
        }
    return _scene_for(key, session)


# ---------------------------------------------------------------------------
# Row 0: Top runtime chrome bar
# ---------------------------------------------------------------------------


def _top_chrome_row(res: dict, w: int, state: dict, key: str | None, split_open: bool, sidebar_hidden: bool) -> tuple:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    sw = res["segs_width"]
    lr = res["left_right"]
    truncate = res["truncate"]
    chrome_bg = _tok(th, "chrome_bg", "footer_bg")
    chip_bg = _tok(th, "surface", "footer_bg")
    chip_hi_bg = th["sel_bg"]
    fg = th["fg"]

    toggle_glyph = " ▶ " if sidebar_hidden else " ◀ "
    toggle = tag(
        [(toggle_glyph, seg(th["soft"] if not sidebar_hidden else th["accent"], bg=chrome_bg))],
        {"type": "workspace_toggle_sidebar"},
    )
    ws = _ensure_ws(state)
    sessions = res["sessions"]
    peer_key = _split_peer_key(state, key)
    peer_sess = _session_for_key(sessions, peer_key) if peer_key else None
    active_rt = None
    if peer_key == "__shell__":
        active_rt = "shell"
    elif peer_sess:
        active_rt = peer_sess.get("agent")

    right: list = []
    if w >= 72:
        right.append(("Split ", seg(th["dim"], bg=chrome_bg)))
        for idx, (label, rt) in enumerate(SPLIT_RUNTIMES):
            if idx:
                right.append((" ", {"bg": chrome_bg}))
            is_on = split_open and active_rt == rt
            cbg = chip_hi_bg if is_on else chip_bg
            cfg = th["accent"] if is_on else th["soft"]
            chip = tag(
                [(f" {label} ", seg(cfg, bold=is_on, bg=cbg))],
                {"type": "workspace_split_runtime", "runtime": rt, "key": key},
            )
            right.extend(chip)
        right.append((" ", {"bg": chrome_bg}))
    else:
        lbl = " － Split " if split_open else " ＋ Split "
        cbg = chip_hi_bg if split_open else chip_bg
        cfg = th["accent"] if split_open else th["soft"]
        right = tag(
            [(lbl, seg(cfg, bold=split_open, bg=cbg))],
            {"type": "workspace_split_toggle", "key": key},
        ) + [(" ", {"bg": chrome_bg})]

    toast = ws.get("toast")
    left = list(toggle)
    if toast:
        budget = max(0, w - sw(left) - sw(right) - 4)
        if budget >= 6:
            left.append(("  ", {"bg": chrome_bg}))
            left.append((truncate(str(toast), budget), seg(th["accent"], bg=chrome_bg)))
    row_segs = lr(left, right, w, 1)
    return (None, _fill_row_bg(row_segs, chrome_bg), chrome_bg, fg)


# ---------------------------------------------------------------------------
# Transcript builders (bounded to col_w inside centered canvas)
# ---------------------------------------------------------------------------


def _build_chat_transcript(
    res: dict,
    pw: int,
    col_w: int,
    pad_l: int,
    pad_r: int,
    key: str,
    session: dict,
    scene: dict,
    ws: dict,
    eff_status: str,
) -> tuple[list[tuple], list[tuple[int, str]]]:
    """Return (transcript_rows, prompt_anchors[(row_idx, preview_text)])."""
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    canvas = th["bg"]
    surface = _tok(th, "surface", "footer_bg")
    code_bg = _tok(th, "code_bg", "footer_bg")
    fg = th["fg"]
    rows: list[tuple] = []
    prompts: list[tuple[int, str]] = []

    def blank():
        rows.append(([], canvas, fg))

    def user_bubble(text: str):
        prompts.append((len(rows), str(text).strip().splitlines()[0] if str(text).strip() else ""))
        inner = max(4, col_w - 4)
        lines = _wrap_lines(res, text, inner)
        for i, line in enumerate(lines):
            rail = "▎ " if i == 0 else "  "
            segs = [
                (rail, seg(th["accent_dim"], bg=surface)),
                (line, seg(th["title"], bold=(i == 0), bg=surface)),
            ]
            rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, surface, fg, res))

    def text_block(text: str, color: str):
        for line in _wrap_lines(res, text, max(4, col_w - 2)):
            segs = [(line, seg(color, bg=canvas))]
            rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, canvas, fg, res))

    def bullet_line(text: str):
        lines = _wrap_lines(res, text, max(4, col_w - 4))
        for i, line in enumerate(lines):
            prefix = ("· ", seg(th["muted"], bg=canvas)) if i == 0 else ("  ", {"bg": canvas})
            segs = [prefix, (line, seg(th["soft"], bg=canvas))]
            rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, canvas, fg, res))

    def turn_fold_block():
        steps = scene.get("steps") or []
        if not steps:
            return
        auto_fold = bool(ws.get("settings", {}).get("auto_collapse_turns", True))
        if not auto_fold or eff_status == "working":
            return
        expanded = key in ws.get("expanded_folds", set())
        glyph = "▾ " if expanded else "▸ "
        label = f"{len(steps)} steps · Read 1, Checked 1, Ran 1" if len(steps) >= 3 else f"{len(steps)} steps"
        header = tag(
            [
                (glyph, seg(th["accent_dim"], bg=canvas)),
                (truncate(label, max(4, col_w - 4)), seg(th["muted"], bg=canvas)),
            ],
            {"type": "workspace_toggle_fold", "key": key},
        )
        rows.append(_center_col(header, pw, col_w, pad_l, pad_r, canvas, canvas, fg, res))
        if expanded:
            for step in steps:
                for line in _wrap_lines(res, str(step), max(4, col_w - 6)):
                    segs = [
                        ("  │ ", seg(th["rule"], bg=code_bg)),
                        ("✓ ", seg(th["accent_dim"], bg=code_bg)),
                        (line, seg(th["muted"], bg=code_bg)),
                    ]
                    rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, code_bg, fg, res))

    def tool_block():
        tool = scene.get("tool") or {}
        if not tool:
            return
        label = str(tool.get("label", "读取文件"))
        detail = str(tool.get("detail", ""))
        expanded = f"{key}:0" in ws.get("expanded_tools", set())
        glyph = "▾ " if expanded else "▸ "
        dw = res["display_width"](detail)
        max_lbl = max(4, col_w - 11 - dw)
        left = [
            (" ", {"bg": code_bg}),
            (glyph, seg(th["muted"], bg=code_bg)),
            ("工具", seg(th["muted"], bg=code_bg)),
            (" · ", seg(th["dim"], bg=code_bg)),
            (truncate(label, max_lbl), seg(th["soft"], bg=code_bg)),
        ]
        right = [(detail + " ", seg(th["muted"], bg=code_bg))] if detail else []
        bar = lr(left, right, col_w, 2)
        bar = tag(_fill_row_bg(bar, code_bg), {"type": "workspace_toggle_tool", "key": key})
        rows.append(_center_col(bar, pw, col_w, pad_l, pad_r, canvas, code_bg, fg, res))
        if expanded:
            for item in tool.get("result") or []:
                for line in _wrap_lines(res, str(item), max(4, col_w - 5)):
                    segs = [
                        (" │ ", seg(th["line"], bg=code_bg)),
                        (line, seg(th["muted"], bg=code_bg)),
                    ]
                    rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, code_bg, fg, res))

    def code_block():
        code = scene.get("code") or []
        if not code:
            return
        lang = str(scene.get("code_lang") or "text")
        header = [(" ", {"bg": code_bg}), (lang, seg(th["dim"], bg=code_bg))]
        rows.append(_center_col(header, pw, col_w, pad_l, pad_r, canvas, code_bg, fg, res))
        for raw in code:
            for line in _wrap_lines(res, str(raw), max(4, col_w - 4)):
                segs = [
                    ("│ ", seg(th["line"], bg=code_bg)),
                    (line, seg(th["soft"], bg=code_bg)),
                ]
                rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, code_bg, fg, res))

    user_bubble(scene.get("user", ""))
    blank()
    if scene.get("steps") and bool(ws.get("settings", {}).get("auto_collapse_turns", True)) and eff_status != "working":
        turn_fold_block()
        blank()
    for idx, para in enumerate(scene.get("assistant") or []):
        if idx > 0:
            blank()
        text_block(str(para), th["fg"])
    for item in scene.get("bullets") or []:
        bullet_line(str(item))
    if scene.get("tool"):
        blank()
        tool_block()
    if scene.get("code"):
        blank()
        code_block()
    followup = scene.get("followup") or ""
    if followup:
        blank()
        text_block(str(followup), th["fg"])

    for echo in ws.get("local_echo", {}).get(key, []):
        blank()
        user_bubble(str(echo))
        blank()
        reply = f"已收到（本地演示）：{truncate(str(echo), max(8, col_w - 16))}"
        text_block(reply, th["muted"])
    return rows, prompts


def _build_tui_transcript(res: dict, pw: int, scene: dict) -> list[tuple]:
    th = res["th"]
    seg = res["seg"]
    code_bg = _tok(th, "code_bg", "footer_bg")
    fg = th["fg"]
    rows: list[tuple] = []
    wrap_w = max(4, pw - 4)
    raw_lines = scene.get("tui") or ["$ corral status", "workspace ready"]
    for raw in raw_lines:
        line = str(raw)
        if line.startswith("$ "):
            parts = _wrap_lines(res, line[2:], max(4, pw - 6))
            for idx, part in enumerate(parts):
                lead = ("  $ ", seg(th["accent_dim"], bg=code_bg)) if idx == 0 else ("    ", {"bg": code_bg})
                rows.append(([lead, (part, seg(th["title"], bg=code_bg))], code_bg, fg))
        else:
            ok = any(tok in line for tok in ("passed", "ok", "0 failed", "aligned", "smoke ok"))
            color = th["status_working"] if ok else th["muted"]
            for part in _wrap_lines(res, line, wrap_w):
                rows.append(([("  ", {"bg": code_bg}), (part, seg(color, bg=code_bg))], code_bg, fg))
    rows.append(([("  $ ", seg(th["accent_dim"], bg=code_bg)), ("▌", seg(th["accent"], bg=code_bg))], code_bg, fg))
    return rows


# ---------------------------------------------------------------------------
# Floating Prompts HUD & Scrollbar / Latest pill overlay helpers
# ---------------------------------------------------------------------------


def _trim_cols_plain(segs: list, max_w: int, bg: str, fg: str, res: dict) -> list:
    if max_w <= 0:
        return []
    dw = res["display_width"]
    out: list = []
    used = 0
    for text, st in segs:
        w = dw(text)
        if used + w <= max_w:
            out.append((text, st))
            used += w
            continue
        piece = ""
        for ch in text:
            cw = dw(ch)
            if used + cw > max_w:
                if piece:
                    out.append((piece, st))
                if used < max_w and cw == 2:
                    out.append((" ", {"fg": fg, "bg": bg}))
                return out
            piece += ch
            used += cw
        if piece:
            out.append((piece, st))
        break
    return out


def _overlay_right(base_row: tuple, overlay_segs: list, pw: int, right_margin: int, res: dict) -> tuple:
    segs, bg, fg = base_row
    ow = res["segs_width"](overlay_segs)
    keep = max(0, pw - ow - right_margin)
    left = _trim_cols_plain(segs, keep, bg, fg, res)
    pad = max(0, keep - res["segs_width"](left))
    mid = [(" " * pad, {"fg": fg, "bg": bg})] if pad > 0 else []
    tail = [(" " * right_margin, {"fg": fg, "bg": bg})] if right_margin > 0 else []
    return (list(left) + mid + list(overlay_segs) + tail, bg, fg)


def _apply_hud_overlay(
    res: dict,
    visible: list[tuple],
    pw: int,
    pad_r: int,
    key: str,
    prompts: list[tuple[int, str]],
    expanded: bool,
) -> list[tuple]:
    if not prompts or not visible or pw < 48 or len(visible) < 5:
        return visible
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    truncate = res["truncate"]
    surface = _tok(th, "surface", "footer_bg")
    border_fg = th["rule"]
    margin = max(1, min(2, pad_r)) if pad_r > 0 else 1

    out = list(visible)
    if not expanded:
        chip = tag(
            [
                (f" Prompts · {len(prompts)} ", seg(th["soft"], bg=surface)),
                ("▾ ", seg(th["accent_dim"], bg=surface)),
            ],
            {"type": "workspace_toggle_hud", "key": key},
        )
        out[0] = _overlay_right(out[0], chip, pw, margin, res)
        return out

    card_w = min(30, max(20, pw // 2))
    inner_w = card_w - 2
    title = " Prompts "
    ctrl = " ▴ "
    dash = max(0, inner_w - 1 - res["display_width"](title) - res["display_width"](ctrl))
    top_line = [
        ("╭─", seg(border_fg, bg=surface)),
        (title, seg(th["soft"], bold=True, bg=surface)),
        ("─" * dash, seg(border_fg, bg=surface)),
    ] + tag(
        [(ctrl, seg(th["accent"], bg=surface))],
        {"type": "workspace_toggle_hud", "key": key},
    ) + [("╮", seg(border_fg, bg=surface))]

    card_rows = [top_line]
    shown = prompts[: min(3, max(1, len(visible) - 3))]
    for idx, (row_idx, preview) in enumerate(shown):
        label = f" {idx + 1}. {truncate(preview or 'Prompt', max(4, inner_w - 5))}"
        pad = max(0, inner_w - res["display_width"](label))
        item = [
            ("│", seg(border_fg, bg=surface)),
        ] + tag(
            [
                (label + " " * pad, seg(th["fg"], bg=surface)),
            ],
            {"type": "workspace_jump_prompt", "key": key, "line": row_idx},
        ) + [("│", seg(border_fg, bg=surface))]
        card_rows.append(item)
    bot_line = [("╰" + "─" * inner_w + "╯", seg(border_fg, bg=surface))]
    card_rows.append(bot_line)

    for i, csegs in enumerate(card_rows):
        if i < len(out):
            out[i] = _overlay_right(out[i], csegs, pw, margin, res)
    return out


def _apply_scrollbar_gutter(
    res: dict,
    visible: list[tuple],
    pw: int,
    col_w: int,
    pad_l: int,
    pad_r: int,
    scroll: int,
    max_scroll: int,
    viewport_h: int,
) -> list[tuple]:
    if max_scroll <= 0 or pad_r < 1 or viewport_h <= 0:
        return visible
    th = res["th"]
    seg = res["seg"]
    canvas = th["bg"]
    total = max_scroll + viewport_h
    thumb_len = max(1, round(viewport_h * viewport_h / max(1, total)))
    thumb_len = min(viewport_h, thumb_len)
    max_top = max(0, viewport_h - thumb_len)
    thumb_top = round((scroll / max(1, max_scroll)) * max_top) if max_scroll > 0 else 0
    gutter_x = pad_l + col_w
    out = []
    for i, (segs, bg, fg) in enumerate(visible):
        in_thumb = thumb_top <= i < thumb_top + thumb_len
        glyph = "┃" if in_thumb else "│"
        gcolor = th["muted"] if in_thumb else th["rule"]
        left = res["clip_segments"](segs, gutter_x)
        pad = max(0, gutter_x - res["segs_width"](left))
        rem_r = max(0, pw - gutter_x - 1)
        new_segs = (
            list(left)
            + ([(" " * pad, {"fg": fg, "bg": bg})] if pad > 0 else [])
            + [(glyph, seg(gcolor, bg=canvas))]
            + ([(" " * rem_r, {"fg": fg, "bg": canvas})] if rem_r > 0 else [])
        )
        out.append((new_segs, bg, fg))
    return out


# ---------------------------------------------------------------------------
# Docked question card, status/model row, hairline composer, pane bottom bar
# ---------------------------------------------------------------------------


def _question_rows(res: dict, pw: int, col_w: int, pad_l: int, pad_r: int, key: str, scene: dict, ws: dict) -> list[tuple]:
    q = scene.get("question") or {}
    if not q:
        return []
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    canvas = th["bg"]
    surface = _tok(th, "surface", "footer_bg")
    accent = _tok(th, "status_waiting", "accent")
    fg = th["fg"]
    collapsed = key in ws.get("question_collapsed", set())
    rows: list[tuple] = []

    title = str(q.get("title", "需要确认"))
    arrow = "▸ " if collapsed else "▾ "
    left = [
        ("▎ ", seg(accent, bg=surface)),
        (truncate(title, max(4, col_w - 8)), seg(th["title"], bold=True, bg=surface)),
    ]
    right = [(arrow, seg(th["muted"], bg=surface))]
    hdr = tag(_fill_row_bg(lr(left, right, col_w, 1), surface), {"type": "workspace_question_toggle", "key": key})
    rows.append(_center_col(hdr, pw, col_w, pad_l, pad_r, canvas, surface, fg, res))

    if not collapsed:
        prompt = str(q.get("prompt", ""))
        for line in _wrap_lines(res, prompt, max(4, col_w - 4)):
            segs = [("▎ ", seg(accent, bg=surface)), (line, seg(th["fg"], bg=surface))]
            rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, surface, fg, res))
        for idx, opt in enumerate(q.get("options") or []):
            opt_txt = f"○ {idx + 1}. {opt}"
            segs = tag(
                [
                    ("▎ ", seg(accent, bg=surface)),
                    (truncate(opt_txt, max(4, col_w - 4)), seg(th["soft"], bg=surface)),
                ],
                {"type": "workspace_answer", "key": key, "index": idx},
            )
            rows.append(_center_col(segs, pw, col_w, pad_l, pad_r, canvas, surface, fg, res))
    rows.append(([], canvas, fg))
    return rows


def _answered_rows(res: dict, pw: int, col_w: int, pad_l: int, pad_r: int, key: str, scene: dict, ws: dict) -> list[tuple]:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    canvas = th["bg"]
    surface = _tok(th, "surface", "footer_bg")
    fg = th["fg"]
    idx = ws.get("answers", {}).get(key)
    options = (scene.get("question") or {}).get("options") or []
    try:
        label = str(options[int(idx)])
    except Exception:
        label = "已确认"
    reset_btn = tag(
        [("[重选] ", seg(th["accent"], bg=surface))],
        {"type": "workspace_answer_reset", "key": key},
    )
    left = [
        ("▎ ", seg(th["accent_dim"], bg=surface)),
        ("✓ ", seg(th["accent"], bg=surface)),
        ("已选择：", seg(th["muted"], bg=surface)),
        (truncate(label, max(4, col_w - 20)), seg(th["soft"], bg=surface)),
    ]
    bar = lr(left, reset_btn, col_w, 1)
    return [_center_col(_fill_row_bg(bar, surface), pw, col_w, pad_l, pad_r, canvas, surface, fg, res), ([], canvas, fg)]


def _composer_top_row(res: dict, pw: int, col_w: int, pad_l: int, pad_r: int, key: str, session: dict, scene: dict, ws: dict, eff_status: str) -> tuple:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    canvas = th["bg"]
    fg = th["fg"]
    base_status = str(session.get("status", "idle"))
    if eff_status == "stopped":
        glyph, act_txt, g_col = "■ ", "已停止生成", _tok(th, "danger", "muted")
    elif base_status == "waiting" and key in ws.get("answers", {}):
        tick = int(ws.get("tick", 0)) % len(SPINNER_FRAMES)
        glyph, act_txt, g_col = SPINNER_FRAMES[tick] + " ", "继续处理中", _tok(th, "status_working", "accent")
    elif base_status == "waiting" and eff_status == "waiting":
        glyph, act_txt, g_col = "● ", "等待你的回答", _tok(th, "status_waiting", "accent")
    elif eff_status == "working":
        tick = int(ws.get("tick", 0)) % len(SPINNER_FRAMES)
        glyph, act_txt, g_col = SPINNER_FRAMES[tick] + " ", str(scene.get("activity", "正在处理")), _tok(th, "status_working", "accent")
    else:
        glyph, act_txt, g_col = "✓ ", "已完成", th["dim"]

    model_name, effort = _model_tuple_for(session, key, ws)
    model_chip = tag(
        [
            ("◇ ", seg(th["accent_dim"], bg=canvas)),
            (model_name, seg(th["title"], bold=True, bg=canvas)),
            (" · ", seg(th["dim"], bg=canvas)),
            (effort, seg(th["accent"], bg=canvas)),
            (" ▾", seg(th["muted"], bg=canvas)),
        ],
        {"type": "open_modal", "kind": "model", "key": key},
    )
    rw = res["segs_width"](model_chip)
    max_act = max(4, col_w - rw - 4)
    left = [
        (glyph, seg(g_col, bg=canvas)),
        (truncate(act_txt, max_act), seg(th["muted"] if eff_status == "idle" else th["soft"], bg=canvas)),
    ]
    bar = lr(left, model_chip, col_w, 2)
    return _center_col(bar, pw, col_w, pad_l, pad_r, canvas, canvas, fg, res)


def _composer_rows(
    res: dict,
    pw: int,
    col_w: int,
    pad_l: int,
    pad_r: int,
    key: str,
    session: dict,
    ws: dict,
    eff_status: str,
    pane_active: bool,
    focused: bool,
    use_hairline: bool,
) -> list[tuple]:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    canvas = th["bg"]
    surface = _tok(th, "surface", "footer_bg")
    danger = _tok(th, "danger", "muted")
    fg = th["fg"]
    is_foc = pane_active and focused
    rule_col = th["accent_dim"] if is_foc else th["rule"]
    draft = str(ws.get("drafts", {}).get(key, ""))

    right: list = []
    if eff_status == "working":
        right = tag(
            [("[ Stop ]", seg(danger, bold=True, bg=surface))],
            {"type": "workspace_stop", "key": key},
        )
    elif eff_status == "stopped":
        right = tag(
            [("[ Resume ]", seg(th["accent"], bold=True, bg=surface))],
            {"type": "workspace_resume", "key": key},
        )
    elif draft.strip():
        right = tag(
            [("[ ↵ Send ]", seg(th["accent"], bold=True, bg=surface))],
            {"type": "workspace_send", "key": key},
        )

    rw = res["segs_width"](right)
    text_w = max(2, col_w - 4 - (rw + 2 if rw else 0))
    prompt = ("› ", seg(th["accent"] if is_foc else th["dim"], bold=is_foc, bg=surface))
    if draft:
        shown = _tail_to_width(res, draft, text_w - (1 if is_foc else 0))
        body = [(shown, seg(th["title"], bg=surface))]
    else:
        ph = f"给 {session.get('agent', '助手')} 发送消息…"
        ph = truncate(ph, max(1, text_w - (1 if is_foc else 0)))
        body = [(ph, seg(th["dim"], bg=surface))]
    if is_foc:
        body.append(("▌", seg(th["accent"], bg=surface)))

    left = [(" ", {"bg": surface}), prompt] + body
    input_segs = lr(left, right + [(" ", {"bg": surface})] if right else [], col_w, 1)
    input_segs = _tag_untagged(_fill_row_bg(input_segs, surface), {"type": "workspace_composer_focus", "key": key})
    input_row = _center_col(input_segs, pw, col_w, pad_l, pad_r, canvas, surface, fg, res)

    if not use_hairline:
        return [input_row]
    rule_row = _center_col([("─" * col_w, seg(rule_col, bg=canvas))], pw, col_w, pad_l, pad_r, canvas, canvas, fg, res)
    return [rule_row, input_row, rule_row]


def _pane_bottom_bar(res: dict, pw: int, key: str, session: dict, mode: str, eff_status: str, pane_active: bool, split_open: bool, pane_idx: int) -> tuple:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    bar_bg = _tok(th, "surface", "footer_bg") if pane_active else _tok(th, "chrome_bg", "footer_bg")
    fg = th["fg"]

    right_parts: list = []
    if key != "__shell__":
        chat_on = mode == "chat"
        if pw >= 44:
            right_parts.extend([("[", seg(th["dim"], bg=bar_bg))])
            right_parts.extend(
                tag(
                    [(" Chat ", seg(th["accent"] if chat_on else th["muted"], bold=chat_on, bg=bar_bg))],
                    {"type": "workspace_mode", "key": key, "mode": "chat", "pane": pane_idx},
                )
            )
            right_parts.append(("│", seg(th["dim"], bg=bar_bg)))
            right_parts.extend(
                tag(
                    [(" TUI ", seg(th["accent"] if not chat_on else th["muted"], bold=not chat_on, bg=bar_bg))],
                    {"type": "workspace_mode", "key": key, "mode": "tui", "pane": pane_idx},
                )
            )
            right_parts.append(("]", seg(th["dim"], bg=bar_bg)))
        else:
            target = "tui" if chat_on else "chat"
            lbl = "[ TUI ]" if chat_on else "[ Chat ]"
            right_parts.extend(
                tag(
                    [(lbl, seg(th["accent"], bg=bar_bg))],
                    {"type": "workspace_mode", "key": key, "mode": target, "pane": pane_idx},
                )
            )
    if split_open or pane_idx == 1:
        right_parts.append((" ", {"bg": bar_bg}))
        right_parts.extend(
            tag(
                [("×", seg(th["muted"], bg=bar_bg))],
                {"type": "workspace_close_pane", "pane": pane_idx},
            )
        )
    right_parts.append((" ", {"bg": bar_bg}))

    left: list = []
    if pane_active:
        left.append(("▎ ", seg(th["accent"], bg=bar_bg)))
    else:
        left.append(("  ", {"bg": bar_bg}))
    if eff_status != "idle":
        left.append(("● ", seg(_status_color(res, eff_status), bg=bar_bg)))
    rw = res["segs_width"](right_parts)
    meta = f" · {session.get('project', '')} · {session.get('agent', '')}"
    lw = res["segs_width"](left)
    avail = max(4, pw - lw - rw - 2)
    title_str = str(session.get("title", key))
    if pw >= 68 and res["display_width"](meta) + 12 <= avail:
        t_budget = avail - res["display_width"](meta)
        left.append((truncate(title_str, t_budget), seg(th["title"] if pane_active else th["muted"], bold=pane_active, bg=bar_bg)))
        left.append((meta, seg(th["dim"], bg=bar_bg)))
    else:
        left.append((truncate(title_str, avail), seg(th["title"] if pane_active else th["muted"], bold=pane_active, bg=bar_bg)))

    row_segs = lr(left, right_parts, pw, 1)
    return (_fill_row_bg(row_segs, bar_bg), bar_bg, fg)


def _compact_split_strip(res: dict, w: int, key: str, peer_key: str, peer_session: dict, ws: dict) -> tuple:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    bg = _tok(th, "surface", "footer_bg")
    fg = th["fg"]
    pstatus = _effective_status(peer_session, peer_key, ws)
    pcol = _status_color(res, pstatus)
    right = (
        tag([("[⇄ Switch]", seg(th["accent"], bg=bg))], {"type": "workspace_swap_split"})
        + [(" ", {"bg": bg})]
        + tag([("[×]", seg(th["muted"], bg=bg))], {"type": "workspace_split_close", "key": key})
        + [(" ", {"bg": bg})]
    )
    rw = res["segs_width"](right)
    left = [
        (" ├─ ", seg(th["line"], bg=bg)),
        ("● ", seg(pcol, bg=bg)),
        (truncate(str(peer_session.get("title", peer_key)), max(4, w - rw - 10)), seg(th["soft"], bg=bg)),
    ]
    return (None, _fill_row_bg(lr(left, right, w, 1), bg), bg, fg)


def _empty_rows(res: dict, w: int, h: int) -> list[tuple]:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    canvas = th["bg"]
    fg = th["fg"]
    inner = max(8, w - 6)

    def centered(segs):
        used = res["segs_width"](segs)
        pad = max(0, (w - used) // 2)
        return ([(" " * pad, {"bg": canvas}), *segs, (" " * max(0, w - pad - used), {"bg": canvas})], canvas, fg)

    content = [
        centered([("◇", seg(th["accent_dim"], bg=canvas))]),
        centered([("选择一个会话", seg(th["title"], bold=True, bg=canvas))]),
    ]
    for line in _wrap_lines(res, "从左侧打开会话，继续对话或查看终端。", inner):
        content.append(centered([(line, seg(th["muted"], bg=canvas))]))
    if h >= 12:
        content.append(([], canvas, fg))
    btn = tag(
        [("打开最近会话", seg(th["soft"], bg=canvas)), ("  →", seg(th["accent"], bg=canvas))],
        {"type": "workspace_empty_open"},
    )
    content.append(centered(btn))
    top_pad = max(0, (h - len(content)) // 2)
    rows = [([], canvas, fg) for _ in range(top_pad)] + content
    while len(rows) < h:
        rows.append(([], canvas, fg))
    return [(None, s, b, f) for s, b, f in rows[:h]]


# ---------------------------------------------------------------------------
# Single-pane layout engine
# ---------------------------------------------------------------------------


def _render_pane_rows(
    res: dict,
    pw: int,
    ph: int,
    x0: int,
    pane_idx: int,
    key: str,
    session: dict,
    ws: dict,
    pane_active: bool,
    split_open: bool,
) -> tuple[list[tuple], dict]:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    canvas = th["bg"]
    fg = th["fg"]
    scene = _scene_for_key(key, session)
    eff_status = _effective_status(session, key, ws)
    mode = _mode_for(ws, key)
    focused = bool(ws.get("focused")) and pane_active
    owner = {"type": "workspace_focus_pane", "pane": pane_idx} if split_open and not pane_active else None

    if pw >= 26:
        col_w = min(max(18, pw - 4), 82)
    else:
        col_w = max(4, pw)
    pad_l = max(0, (pw - col_w) // 2)
    pad_r = max(0, pw - pad_l - col_w)

    pane_bar = [_pane_bottom_bar(res, pw, key, session, mode, eff_status, pane_active, split_open, pane_idx)]
    question_rows: list[tuple] = []
    status_rows: list[tuple] = []
    comp_rows: list[tuple] = []
    if mode == "chat" and key != "__shell__" and ph >= 6:
        use_hairline = (not bool(ws.get("settings", {}).get("compact_composer"))) and ph >= 14
        status_rows = [_composer_top_row(res, pw, col_w, pad_l, pad_r, key, session, scene, ws, eff_status)]
        comp_rows = _composer_rows(res, pw, col_w, pad_l, pad_r, key, session, ws, eff_status, pane_active, focused, use_hairline)
        base_status = str(session.get("status", "idle"))
        if base_status == "waiting" and key in ws.get("answers", {}):
            question_rows = _answered_rows(res, pw, col_w, pad_l, pad_r, key, scene, ws)
        elif base_status == "waiting" and eff_status == "waiting":
            question_rows = _question_rows(res, pw, col_w, pad_l, pad_r, key, scene, ws)

    top_pad = 1 if ph >= 12 and mode == "chat" else 0
    while top_pad + len(question_rows) + len(status_rows) + len(comp_rows) + len(pane_bar) + 2 > ph:
        if top_pad:
            top_pad = 0
        elif len(question_rows) > 2:
            question_rows.pop(-2)
        elif status_rows:
            status_rows = []
        elif len(comp_rows) > 1:
            comp_rows = [comp_rows[1]]
        else:
            break

    if mode == "chat":
        transcript, prompts = _build_chat_transcript(res, pw, col_w, pad_l, pad_r, key, session, scene, ws, eff_status)
    else:
        transcript = _build_tui_transcript(res, pw, scene)
        prompts = []

    fixed = top_pad + len(question_rows) + len(status_rows) + len(comp_rows) + len(pane_bar)
    viewport_h = max(0, ph - fixed)
    max_scroll = max(0, len(transcript) - viewport_h)
    raw_scroll = ws.get("chat_scroll", {}).get(key)
    if raw_scroll is None:
        scroll = max_scroll
    else:
        try:
            scroll = max(0, min(int(raw_scroll), max_scroll))
        except Exception:
            scroll = max_scroll

    visible = list(transcript[scroll : scroll + viewport_h]) if viewport_h > 0 else []
    while len(visible) < viewport_h:
        visible.append(([], canvas if mode == "chat" else _tok(th, "code_bg", "footer_bg"), fg))

    if mode == "chat" and viewport_h > 0:
        if max_scroll > 0:
            visible = _apply_scrollbar_gutter(res, visible, pw, col_w, pad_l, pad_r, scroll, max_scroll, viewport_h)
        if scroll < max_scroll and viewport_h >= 2:
            pill = tag(
                [(" ↓ Latest ", seg(th["accent"], bold=True, bg=th["sel_bg"]))],
                {"type": "workspace_jump_latest", "key": key},
            )
            margin = max(1, pad_r)
            visible[-1] = _overlay_right(visible[-1], pill, pw, margin, res)
    bg_fill = canvas if mode == "chat" else _tok(th, "code_bg", "footer_bg")
    rows = ([([], bg_fill, fg)] * top_pad) + visible + question_rows + status_rows + comp_rows + pane_bar
    # Place the collapsed Prompts HUD on the top breathing row when available so
    # it never clips or overlaps the user prompt bubble on row 0 of transcript.
    if mode == "chat" and pane_active and bool(ws.get("settings", {}).get("show_prompts_hud", True)):
        hud_exp = key in ws.get("hud_open", set())
        if hud_exp:
            vis_slice = _apply_hud_overlay(res, rows[: top_pad + viewport_h], pw, pad_r, key, prompts, True)
            rows[: top_pad + viewport_h] = vis_slice
        elif top_pad >= 1:
            rows[0] = _apply_hud_overlay(res, rows[: max(5, top_pad + viewport_h)], pw, pad_r, key, prompts, False)[0]
        else:
            vis_slice = _apply_hud_overlay(res, rows[:viewport_h], pw, pad_r, key, prompts, False)
            rows[:viewport_h] = vis_slice
    rows = rows[:ph]
    while len(rows) < ph:
        rows.append(([], canvas, fg))

    view = {
        "pane": pane_idx,
        "x0": x0,
        "w": pw,
        "key": key,
        "kind": mode,
        "max_scroll": max_scroll,
        "viewport": viewport_h,
        "scroll": scroll,
        "total": len(transcript),
    }
    return [(owner, s, b, f) for s, b, f in rows], view


def build_workspace_rows(ctx, w: int, h: int, state: dict) -> list[tuple]:
    """Build right-panel rows: [(owner, segs, bg, fg)] of exact height h."""
    res = _resolve_ctx(ctx)
    th = res["th"]
    sessions = res["sessions"]
    w = max(1, int(w))
    h = max(0, int(h))
    if h <= 0:
        return []
    ws = _ensure_ws(state)
    ws["_all_sessions"] = sessions
    sidebar_hidden = bool(res.get("sidebar_hidden")) if res.get("sidebar_hidden") is not None else bool(ws.get("sidebar_hidden"))
    primary = _current_key(state)
    if primary not in sessions:
        primary = None
        ws["focused"] = False
        ws["active_key"] = None
        ws["active_pane"] = 0

    peer_key = _split_peer_key(state, primary) if primary else None
    split_open = bool(peer_key and _session_for_key(sessions, peer_key) is not None)
    if not split_open:
        ws["active_pane"] = 0

    chrome_row = _top_chrome_row(res, w, state, primary, split_open, sidebar_hidden)
    body_h = h - 1
    if body_h <= 0:
        return [chrome_row]

    if primary is None:
        if sessions:
            ws["_sample_key"] = next(iter(sessions))
        ws["_view"] = {"kind": "empty", "key": None, "max_scroll": 0, "viewport": body_h, "scroll": 0}
        ws["_pane_views"] = []
        return [chrome_row] + _empty_rows(res, w, body_h)

    if ws.get("active_key") != primary:
        if ws.get("active_key") is not None:
            ws["focused"] = False
        ws["active_key"] = primary
        ws["active_pane"] = 0
    ws["last_key"] = primary

    if split_open and w >= 82:
        left_w = (w - 1) // 2
        right_w = w - 1 - left_w
        left_rows, v0 = _render_pane_rows(
            res, left_w, body_h, 0, 0, primary, sessions[primary], ws, ws["active_pane"] == 0, True
        )
        peer_sess = _session_for_key(sessions, peer_key)
        right_rows, v1 = _render_pane_rows(
            res, right_w, body_h, left_w + 1, 1, peer_key, peer_sess, ws, ws["active_pane"] == 1, True
        )
        ws["_pane_views"] = [v0, v1]
        ws["_view"] = v1 if ws["active_pane"] == 1 else v0
        div_seg = [("│", {"fg": th["divider"], "bg": th["bg"]})]
        merged: list[tuple] = [chrome_row]
        for y in range(body_h):
            o0, s0, b0, f0 = left_rows[y]
            o1, s1, b1, f1 = right_rows[y]
            # Pane-level row owner maps clicks to focusing that pane (tags inside still win).
            p0 = res["clip_segments"](_fill_row_bg(s0, b0), left_w)
            pad0 = max(0, left_w - res["segs_width"](p0))
            if pad0:
                p0 = list(p0) + [(" " * pad0, {"fg": f0, "bg": b0})]
            p1 = res["clip_segments"](_fill_row_bg(s1, b1), right_w)
            pad1 = max(0, right_w - res["segs_width"](p1))
            if pad1:
                p1 = list(p1) + [(" " * pad1, {"fg": f1, "bg": b1})]
            if o0 is not None:
                p0 = _tag_untagged(p0, o0)
            if o1 is not None:
                p1 = _tag_untagged(p1, o1)
            merged.append((None, list(p0) + div_seg + list(p1), th["bg"], th["fg"]))
        return merged[:h]

    if split_open and body_h >= 6:
        peer_sess = _session_for_key(sessions, peer_key)
        strip = _compact_split_strip(res, w, primary, peer_key, peer_sess, ws)
        pane_rows, view = _render_pane_rows(
            res, w, body_h - 1, 0, 0, primary, sessions[primary], ws, True, True
        )
        ws["_pane_views"] = [view]
        ws["_view"] = view
        return ([chrome_row, strip] + pane_rows)[:h]

    pane_rows, view = _render_pane_rows(
        res, w, body_h, 0, 0, primary, sessions[primary], ws, True, False
    )
    ws["_pane_views"] = [view]
    ws["_view"] = view
    return ([chrome_row] + pane_rows)[:h]


# ---------------------------------------------------------------------------
# Design-A rounded overlay modals (Actions / Settings / Quotas / Model)
# ---------------------------------------------------------------------------


def build_workspace_modal(ctx, cols: int, rows: int, state: dict, modal: dict) -> tuple[list[tuple], int, int]:
    """Return (modal_rows, modal_w, x0) for centered rounded modal card."""
    res = _resolve_ctx(ctx)
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    truncate = res["truncate"]
    surface = _tok(th, "surface", "footer_bg")
    border_fg = th["rule"]
    fg = th["fg"]
    ws = _ensure_ws(state)
    mtype = str(modal.get("type", ""))
    cursor = int(modal.get("cursor", 0))
    key = modal.get("key") or _active_key_for_pane(state) or _current_key(state)
    sessions = res["sessions"]
    session = _session_for_key(sessions, key) if key else None
    smart = bool((state.get("a") or {}).get("smart", True))

    card_w = min(56, max(28, cols - 6))
    inner_w = card_w - 2
    out: list[tuple] = []

    def top(title: str):
        lbl = f" {title} "
        esc = " Esc "
        dash = max(0, inner_w - 1 - res["display_width"](lbl) - res["display_width"](esc))
        line = [
            ("╭─", seg(border_fg, bg=surface)),
            (lbl, seg(th["accent"], bold=True, bg=surface)),
            ("─" * dash, seg(border_fg, bg=surface)),
            (esc, seg(th["muted"], bg=surface)),
            ("╮", seg(border_fg, bg=surface)),
        ]
        out.append((None, line, surface, fg))

    def body_row(owner, segs, row_bg=None):
        bg_c = row_bg or surface
        filled = _pad_to_col(_fill_row_bg(segs, bg_c), inner_w, bg_c, fg, res)
        line = [("│", seg(border_fg, bg=surface))] + filled + [("│", seg(border_fg, bg=surface))]
        out.append((owner, line, bg_c, fg))

    def bot(hint: str = "↑↓ Select · Enter Apply · Esc Close"):
        if res["display_width"](hint) + 4 <= inner_w:
            lbl = f" {hint} "
            dash = max(0, inner_w - 1 - res["display_width"](lbl))
            line = [
                ("╰─", seg(border_fg, bg=surface)),
                (lbl, seg(th["muted"], bg=surface)),
                ("─" * dash + "╯", seg(border_fg, bg=surface)),
            ]
        else:
            line = [("╰" + "─" * inner_w + "╯", seg(border_fg, bg=surface))]
        out.append((None, line, surface, fg))

    if mtype == "actions":
        items = [
            ("Toggle Chat / TUI", "Tab"),
            ("Toggle Split View", "Split"),
            ("Toggle Sidebar", "^b"),
            ("Smart Grouping", "ON" if smart else "OFF"),
            ("Expand / Collapse Tools", "Tool"),
            ("Clear Composer Draft", "Clear"),
        ]
        top("Actions")
        for idx, (label, badge) in enumerate(items):
            hi = idx == cursor % len(items)
            rbg = th["sel_bg"] if hi else surface
            rail = [("▎ ", seg(th["accent"], bg=rbg))] if hi else [("  ", {"bg": rbg})]
            left = rail + [(label, seg(th["sel_title"] if hi else th["soft"], bold=hi, bg=rbg))]
            right = [(badge + " ", seg(th["sel_accent"] if hi else th["muted"], bg=rbg))]
            body_row({"type": "modal_pick", "index": idx}, lr(left, right, inner_w, 1), rbg)
        bot()
    elif mtype == "settings":
        st_cfg = ws.get("settings", {})
        items = [
            ("Auto-collapse completed turns", "auto_collapse_turns"),
            ("Show Prompts HUD", "show_prompts_hud"),
            ("Compact composer (1 row)", "compact_composer"),
        ]
        top("Settings")
        for idx, (label, skey) in enumerate(items):
            on = bool(st_cfg.get(skey))
            hi = idx == cursor % len(items)
            rbg = th["sel_bg"] if hi else surface
            rail = [("▎ ", seg(th["accent"], bg=rbg))] if hi else [("  ", {"bg": rbg})]
            left = rail + [(truncate(label, inner_w - 10), seg(th["sel_title"] if hi else th["soft"], bold=hi, bg=rbg))]
            badge = " ON " if on else " OFF "
            right = [(badge, seg(th["accent"] if on else th["dim"], bold=on, bg=rbg))]
            body_row({"type": "modal_pick", "index": idx}, lr(left, right, inner_w, 1), rbg)
        bot("↑↓ Select · Enter Toggle · Esc Close")
    elif mtype == "quotas":
        top("Quotas")
        body_row(None, [], surface)
        bar_w = max(8, min(18, inner_w - 30))
        for i, (name, used, reset, level) in enumerate(QUOTA_FIXTURES):
            if i:
                body_row(None, [], surface)
            filled_n = max(1, round(used * bar_w))
            pct = f"{int(used * 100):3d}%"
            bcol = _tok(th, "status_waiting", "accent") if level == "warn" else th["accent"]
            left = [
                ("  ", {"bg": surface}),
                (name.ljust(13), seg(th["title"], bg=surface)),
                ("━" * filled_n, seg(bcol, bg=surface)),
                ("─" * (bar_w - filled_n), seg(th["rule"], bg=surface)),
                (" " + pct, seg(th["soft"], bg=surface)),
            ]
            body_row(None, left, surface)
            body_row(None, [("               ", {"bg": surface}), (reset, seg(th["muted"], bg=surface))], surface)
        body_row(None, [], surface)
        bot("Esc Close")
    elif mtype == "model":
        cur_model, cur_effort = _model_tuple_for(session or {}, key or "", ws)
        options = []
        for mname, efforts in MODEL_CATALOG:
            for eff in efforts:
                options.append((mname, eff))
        top(f"Model · {truncate((session or {}).get('agent', 'Session'), 14)}")
        max_opts = max(3, min(len(options), rows - 6))
        cidx = cursor % len(options)
        start = max(0, min(cidx - max_opts // 2, len(options) - max_opts))
        for idx in range(start, start + max_opts):
            mname, eff = options[idx]
            hi = idx == cidx
            is_cur = (mname == cur_model and eff == cur_effort)
            rbg = th["sel_bg"] if hi else surface
            rail = [("▎ ", seg(th["accent"], bg=rbg))] if hi else [("  ", {"bg": rbg})]
            left = rail + [
                (mname, seg(th["sel_title"] if hi else th["soft"], bold=hi, bg=rbg)),
                (" · ", seg(th["dim"], bg=rbg)),
                (eff, seg(th["sel_accent"] if hi else th["accent"], bg=rbg)),
            ]
            right = [("✓ ", seg(th["accent"], bg=rbg))] if is_cur else []
            body_row({"type": "modal_pick", "index": idx}, lr(left, right, inner_w, 1), rbg)
        bot()
    else:
        return [], 0, 0

    x0 = max(0, (cols - card_w) // 2)
    return out[: max(1, rows - 2)], card_w, x0


def workspace_modal_option_count(modal: dict) -> int:
    mtype = str(modal.get("type", ""))
    if mtype == "actions":
        return 6
    if mtype == "settings":
        return 3
    if mtype == "model":
        return sum(len(effs) for _, effs in MODEL_CATALOG)
    return 0


def apply_workspace_modal_pick(state: dict, index: int) -> bool:
    modal = state.get("modal") or {}
    mtype = str(modal.get("type", ""))
    ws = _ensure_ws(state)
    key = modal.get("key") or _active_key_for_pane(state) or _current_key(state)
    if mtype == "actions":
        if index == 0 and key:
            handle_workspace_action(state, {"type": "workspace_mode_toggle", "key": key})
        elif index == 1 and key:
            handle_workspace_action(state, {"type": "workspace_split_toggle", "key": key})
        elif index == 2:
            handle_workspace_action(state, {"type": "workspace_toggle_sidebar"})
        elif index == 3:
            a = state.setdefault("a", {})
            a["smart"] = not a.get("smart", True)
            ws["toast"] = "Smart 分组：开" if a["smart"] else "Smart 分组：关"
        elif index == 4 and key:
            handle_workspace_action(state, {"type": "workspace_toggle_tool", "key": key})
        elif index == 5 and key:
            handle_workspace_action(state, {"type": "workspace_clear_draft", "key": key})
        state["modal"] = None
        return True
    if mtype == "settings":
        keys = ("auto_collapse_turns", "show_prompts_hud", "compact_composer")
        if 0 <= index < len(keys):
            sk = keys[index]
            ws["settings"][sk] = not bool(ws["settings"].get(sk))
            ws["toast"] = f"{sk}: {'ON' if ws['settings'][sk] else 'OFF'}"
            return True
        return False
    if mtype == "model" and key:
        options = [(m, e) for m, effs in MODEL_CATALOG for e in effs]
        if 0 <= index < len(options):
            ws.setdefault("models", {})[key] = options[index]
            ws["toast"] = f"模型已切换为 {options[index][0]} · {options[index][1]}"
            state["modal"] = None
            return True
    return False


# ---------------------------------------------------------------------------
# Global footer: real Corral shortcuts + ◎ Quotas │ A B C D
# ---------------------------------------------------------------------------


def _hints_segments(res: dict, items: list[tuple[str, str, dict | None]]) -> list:
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    bg = _tok(th, "chrome_bg", "footer_bg")
    out: list = []
    for idx, (k, label, action) in enumerate(items):
        if idx:
            out.append(("  ", {"bg": bg}))
        piece = [(k, seg(th["accent"], bold=True, bg=bg))]
        if label:
            piece.append((" " + label, seg(th["muted"], bg=bg)))
        if action:
            piece = tag(piece, action)
        out.extend(piece)
    return out


def build_workspace_footer(ctx, cols: int, state: dict) -> list:
    """Return footer segments for Design A matching Corral TUI shortcuts + A-D switcher."""
    res = _resolve_ctx(ctx)
    th = res["th"]
    seg = res["seg"]
    tag = res["tag"]
    lr = res["left_right"]
    sw = res["segs_width"]
    bg = _tok(th, "chrome_bg", "footer_bg")
    fw = max(1, int(cols) - 1)
    ws = _ensure_ws(state)
    a_state = state.get("a") or {}
    smart = bool(a_state.get("smart", True))
    modal = state.get("modal")

    right: list = []
    if not modal and cols >= 72:
        right.extend(
            tag(
                [("◎ ", seg(th["accent"], bg=bg)), ("Quotas", seg(th["soft"], bg=bg))],
                {"type": "open_modal", "kind": "quotas"},
            )
        )
        right.append(("  │ ", seg(th["rule"], bg=bg)))
    for idx, letter in enumerate(("A", "B", "C", "D")):
        active = idx == 0
        sbg = th["sel_bg"] if active else bg
        sfg = th["accent"] if active else th["muted"]
        right.extend(
            tag(
                [(f" {letter} ", seg(sfg, bold=active, bg=sbg))],
                {"type": "design_select", "index": idx},
            )
        )
    right.append((" ", {"bg": bg}))

    if modal:
        tiers = [
            [("↑↓", "Select", None), ("Enter", "Apply", None), ("Esc", "Close", {"type": "modal_close"})],
            [("Esc", "Close", {"type": "modal_close"})],
        ]
    elif ws.get("focused"):
        tiers = [
            [
                ("Enter", "Send", None),
                ("Esc", "Blur", None),
                ("Tab", "Chat/TUI", None),
                ("^q", "Quit", {"type": "quit"}),
            ],
            [("Esc", "Blur", None), ("^q", "Quit", {"type": "quit"})],
        ]
    else:
        base_items = [
            ("^n", "New", {"type": "new_session"}),
            ("^f", "Search", {"type": "filter_focus"}),
        ]
        if not smart:
            base_items.append(("^p", "Pin", {"type": "toggle_pin"}))
        base_items.extend([
            ("^t", "Actions", {"type": "open_modal", "kind": "actions"}),
            ("^s", "Settings", {"type": "open_modal", "kind": "settings"}),
            ("^q", "Quit", {"type": "quit"}),
        ])
        tiers = [
            base_items,
            base_items[:2] + base_items[-3:],
            [("^f", "Search", {"type": "filter_focus"}), ("^t", "Actions", {"type": "open_modal", "kind": "actions"}), ("^q", "Quit", {"type": "quit"})],
            [("^t", "Actions", {"type": "open_modal", "kind": "actions"}), ("^q", "Quit", {"type": "quit"})],
            [("^q", "Quit", {"type": "quit"})],
        ]

    max_left = max(0, fw - sw(right) - 2)
    left: list = [(" ", {"bg": bg})]
    for tier in tiers:
        cand = _hints_segments(res, tier)
        if sw(cand) <= max_left:
            left = [(" ", {"bg": bg})] + cand
            break
    return _fill_row_bg(lr(left, right, fw, 1), bg)


# ---------------------------------------------------------------------------
# Local demo handlers (no network / no subprocess)
# ---------------------------------------------------------------------------


def _draft_for(ws: dict, key: str) -> str:
    return str(ws.setdefault("drafts", {}).get(key, ""))


def _send_local_echo(state: dict, key: str) -> bool:
    ws = _ensure_ws(state)
    draft = _draft_for(ws, key).strip()
    if not draft:
        return False
    ws.setdefault("local_echo", {}).setdefault(key, []).append(draft)
    ws["drafts"][key] = ""
    ws.setdefault("chat_scroll", {})[key] = None
    ws["toast"] = "已发送（本地演示）"
    return True


def handle_workspace_action(state: dict, action: dict) -> bool:
    atype = str(action.get("type", ""))
    if not atype.startswith("workspace_"):
        return False
    ws = _ensure_ws(state)
    primary = _current_key(state)
    active = _active_key_for_pane(state)
    key = action.get("key") or active or primary

    if atype == "workspace_toggle_sidebar":
        ws["sidebar_hidden"] = not bool(ws.get("sidebar_hidden"))
        ws["toast"] = "侧边栏已隐藏" if ws["sidebar_hidden"] else "侧边栏已显示"
        return True
    if atype == "workspace_focus_pane":
        pane = int(action.get("pane", 0))
        if pane in (0, 1):
            ws["active_pane"] = pane
            ws["focused"] = False
            return True
        return False
    if atype == "workspace_close_pane":
        pane = int(action.get("pane", 0))
        if primary and _split_peer_key(state, primary):
            if pane == 1:
                ws.setdefault("split", {})[primary] = None
                ws["active_pane"] = 0
                ws["toast"] = "已关闭分屏"
                return True
            if pane == 0:
                peer = _split_peer_key(state, primary)
                ws.setdefault("split", {})[primary] = None
                ws["active_pane"] = 0
                if peer and peer != "__shell__":
                    state.setdefault("a", {})["sel"] = f"s:{peer}"
                ws["toast"] = "已关闭当前分屏"
                return True
        ws["toast"] = "单窗格预览 · 可点击顶部 Split 打开分屏"
        return True
    if atype == "workspace_swap_split":
        if primary:
            peer = _split_peer_key(state, primary)
            if peer and peer != "__shell__":
                ws.setdefault("split", {})[peer] = primary
                ws["split"][primary] = None
                state.setdefault("a", {})["sel"] = f"s:{peer}"
                ws["active_pane"] = 0
                return True
        return False
    if atype == "workspace_empty_open":
        pick = ws.get("last_key") or ws.get("_sample_key")
        if not pick:
            return False
        a = state.setdefault("a", {})
        a["sel"] = f"s:{pick}"
        a["filter"] = ""
        a["filter_mode"] = False
        ws["focused"] = False
        return True
    if not primary:
        return False
    if atype == "workspace_split_toggle":
        split = ws.setdefault("split", {})
        if split.get(primary):
            split[primary] = None
            ws["active_pane"] = 0
            ws["toast"] = "已关闭分屏"
        else:
            peer = _default_peer_key(ws.get("_all_sessions") or {}, primary, None)
            split[primary] = peer
            ws["active_pane"] = 1 if peer else 0
            ws["toast"] = "已开启并排分屏"
        return True
    if atype == "workspace_split_runtime":
        rt = str(action.get("runtime", ""))
        split = ws.setdefault("split", {})
        if rt == "shell":
            if split.get(primary) == "__shell__":
                split[primary] = None
                ws["active_pane"] = 0
                ws["toast"] = "已关闭终端分屏"
            else:
                split[primary] = "__shell__"
                ws["active_pane"] = 1
                ws["toast"] = "已打开 Terminal 分屏"
            return True
        sessions = ws.get("_all_sessions") or {}
        cur_peer = split.get(primary)
        cur_agent = (sessions.get(cur_peer) or {}).get("agent") if cur_peer else None
        if cur_agent == rt:
            split[primary] = None
            ws["active_pane"] = 0
            ws["toast"] = f"已关闭 {rt} 分屏"
            return True
        target = next((k for k, s in sessions.items() if k != primary and s.get("agent") == rt), None)
        if not target:
            target = _default_peer_key(sessions, primary, None)
        split[primary] = target
        ws["active_pane"] = 1 if target else 0
        ws["toast"] = f"已分屏打开 {rt}"
        return True
    if atype == "workspace_split_close":
        ws.setdefault("split", {})[primary] = None
        ws["active_pane"] = 0
        ws["toast"] = "已关闭分屏"
        return True
    if not key:
        return False
    if atype == "workspace_mode":
        mode = "tui" if action.get("mode") == "tui" else "chat"
        ws.setdefault("modes", {})[key] = mode
        if "pane" in action:
            ws["active_pane"] = int(action["pane"])
        ws["focused"] = False
        ws.setdefault("chat_scroll", {})[key] = None
        return True
    if atype == "workspace_mode_toggle":
        new_mode = "tui" if _mode_for(ws, key) == "chat" else "chat"
        ws.setdefault("modes", {})[key] = new_mode
        ws["focused"] = False
        ws.setdefault("chat_scroll", {})[key] = None
        return True
    if atype == "workspace_composer_focus":
        if _mode_for(ws, key) != "chat":
            return False
        if _split_peer_key(state, primary) == key:
            ws["active_pane"] = 1
        elif primary == key:
            ws["active_pane"] = 0
        ws["focused"] = True
        a = state.get("a")
        if isinstance(a, dict):
            a["filter_mode"] = False
        return True
    if atype == "workspace_send":
        sent = _send_local_echo(state, key)
        if sent:
            ws["focused"] = True
        return sent
    if atype == "workspace_stop":
        ws.setdefault("stopped", set()).add(key)
        ws["toast"] = "已停止生成"
        return True
    if atype == "workspace_resume":
        ws.setdefault("stopped", set()).discard(key)
        ws["toast"] = "已继续生成"
        return True
    if atype == "workspace_toggle_tool":
        tid = f"{key}:0"
        s = ws.setdefault("expanded_tools", set())
        if tid in s:
            s.discard(tid)
        else:
            s.add(tid)
        return True
    if atype == "workspace_toggle_fold":
        s = ws.setdefault("expanded_folds", set())
        if key in s:
            s.discard(key)
        else:
            s.add(key)
        return True
    if atype == "workspace_toggle_hud":
        s = ws.setdefault("hud_open", set())
        if key in s:
            s.discard(key)
        else:
            s.add(key)
        return True
    if atype == "workspace_jump_prompt":
        ws.setdefault("chat_scroll", {})[key] = max(0, int(action.get("line", 0)))
        ws.setdefault("hud_open", set()).discard(key)
        return True
    if atype == "workspace_jump_latest":
        ws.setdefault("chat_scroll", {})[key] = None
        return True
    if atype == "workspace_question_toggle":
        s = ws.setdefault("question_collapsed", set())
        if key in s:
            s.discard(key)
        else:
            s.add(key)
        return True
    if atype == "workspace_clear_draft":
        ws.setdefault("drafts", {})[key] = ""
        ws["focused"] = False
        ws["toast"] = "已清空草稿"
        return True
    if atype == "workspace_answer":
        try:
            idx = int(action.get("index", 0))
        except Exception:
            return False
        ws.setdefault("answers", {})[key] = idx
        ws.setdefault("stopped", set()).discard(key)
        ws.setdefault("chat_scroll", {})[key] = None
        ws["toast"] = "已提交选择"
        return True
    if atype == "workspace_answer_reset":
        ws.setdefault("answers", {}).pop(key, None)
        ws["toast"] = "已重新打开问题"
        return True
    return False


def workspace_wants_key(state: dict, key: str) -> bool:
    """True when Design A should route key to workspace before sidebar keys."""
    if key in ("ctrl-c", "ctrl-q"):
        return False
    ws = _ensure_ws(state)
    active = _active_key_for_pane(state)
    if ws.get("focused") and active is not None:
        return True
    if key == "tab" and active is not None:
        return True
    if key == "esc":
        primary = _current_key(state)
        if primary and ws.get("hud_open", set()) and active in ws["hud_open"]:
            return True
        if primary and _split_peer_key(state, primary):
            a = state.get("a")
            if not (isinstance(a, dict) and a.get("filter_mode")):
                return True
    return False


def handle_workspace_key(state: dict, key: str) -> bool:
    if key in ("ctrl-c", "ctrl-q"):
        return False
    ws = _ensure_ws(state)
    active = _active_key_for_pane(state)
    if key == "tab" and active is not None:
        ws["focused"] = False
        if active != "__shell__":
            new_mode = "tui" if _mode_for(ws, active) == "chat" else "chat"
            ws.setdefault("modes", {})[active] = new_mode
            ws.setdefault("chat_scroll", {})[active] = None
        return True
    if ws.get("focused") and active is not None:
        if key == "esc":
            ws["focused"] = False
            return True
        if key == "enter":
            _send_local_echo(state, active)
            return True
        if key == "backspace":
            drafts = ws.setdefault("drafts", {})
            text = str(drafts.get(active, ""))
            if text:
                drafts[active] = text[:-1]
            return True
        if key.startswith("char:"):
            ch = key[5:]
            if ch.isprintable():
                drafts = ws.setdefault("drafts", {})
                drafts[active] = str(drafts.get(active, "")) + ch
            return True
        if key in ("left", "right", "up", "down"):
            return True
        return False
    if key == "esc":
        if active and active in ws.get("hud_open", set()):
            ws["hud_open"].discard(active)
            return True
        primary = _current_key(state)
        if primary and _split_peer_key(state, primary):
            a = state.get("a")
            if not (isinstance(a, dict) and a.get("filter_mode")):
                ws["split"][primary] = None
                ws["active_pane"] = 0
                ws["toast"] = "已关闭分屏"
                return True
    return False


def handle_workspace_wheel(state: dict, kind: str, rel_x: int | None = None, y: int | None = None) -> bool:
    """Scroll whichever workspace pane the pointer is over independently."""
    if kind not in ("wheel_up", "wheel_down"):
        return False
    if state.get("design", 0) != 0:
        return False
    ws = _ensure_ws(state)
    pane_views = ws.get("_pane_views") or []
    view = None
    if rel_x is not None and pane_views:
        for pv in pane_views:
            if pv["x0"] <= rel_x < pv["x0"] + pv["w"]:
                view = pv
                break
    if view is None:
        view = ws.get("_view") or {}
    if view.get("kind") not in ("chat", "tui") or not view.get("key"):
        return False
    key = view["key"]
    max_scroll = max(0, int(view.get("max_scroll", 0)))
    current = ws.setdefault("chat_scroll", {}).get(key)
    if current is None:
        current = max_scroll
        ws["chat_scroll"][key] = current
    delta = -3 if kind == "wheel_up" else 3
    new_scroll = max(0, min(int(current) + delta, max_scroll))
    ws["chat_scroll"][key] = new_scroll
    return True


def handle_workspace_blur(state: dict) -> bool:
    ws = _ensure_ws(state)
    changed = False
    if ws.get("focused"):
        ws["focused"] = False
        changed = True
    return changed
