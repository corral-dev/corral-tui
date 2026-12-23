#!/usr/bin/env python3
"""Interactive TUI sidebar design demo (standalone, Python 3 stdlib only).

Renders four mock Corral sidebar directions (A-D) from synthetic data only.
A design models Smart work-domain sections, normal pinned/split/time groups,
filter pickers, sticky headers and real SGR mouse input. Clicking New session
only opens a demo-only notice; nothing is created or launched.
Keys: A-D / 1-4 or Left/Right switch designs, Up/Down select, q quits.
A design: Enter toggles collapse/Show more, S toggles Smart, / or F filters,
Esc clears. Agent/Project chips open clickable pickers.
Optional positional argument a-d (or 1-4) picks the starting design.
"""

from __future__ import annotations

import atexit
import os
import select
import shutil
import signal
import sys
import termios
import tty
import unicodedata

_SCRIPT_DIR = os.path.dirname(os.path.realpath(__file__))
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)
import sidebar_workspace as workspace

SIDEBAR_WIDTH = 44
WIDE_MIN_COLS = 78
RESET = "\x1b[0m"
ENABLE_MOUSE = "\x1b[?1000h\x1b[?1006h"
DISABLE_MOUSE = "\x1b[?1006l\x1b[?1000l"
ENTER_SCREEN = "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[2J\x1b[H"
LEAVE_SCREEN = "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l"

SESSIONS = [
    {"title": "音视频异步媒体架构设计", "project": "Codes", "agent": "Antigravity", "turns": 63, "time": "7h"},
    {"title": "设计bookshelf新图标", "project": "Codes", "agent": "Pi", "turns": 315, "time": "12m"},
    {"title": "继续交接会话工作", "project": "Codes", "agent": "Pi", "turns": 52, "time": "5m"},
    {"title": "调研聊天自动折叠非最终消息", "project": "Corral", "agent": "Antigravity", "turns": 10, "time": "now"},
    {"title": "从历史会话提炼桌面移动端测试要点", "project": "Codes", "agent": "Pi", "turns": 17, "time": "3m"},
    {"title": "优化会话列表加载性能", "project": "Corral", "agent": "Codex", "turns": 28, "time": "18m"},
    {"title": "修复远程连接状态异常", "project": "Corral", "agent": "Claude", "turns": 36, "time": "24m"},
    {"title": "重新设计图书详情页", "project": "Shelf", "agent": "Pi", "turns": 92, "time": "42m"},
]
TIME_LONG = ["7h ago", "12m ago", "5m ago", "just now", "3m ago", "18m ago", "24m ago", "42m ago"]

# Design A only: synthetic workspace snapshot grouped by WORK DOMAIN (not status).
def _a_session(key, title, project, agent, turns, time, status):
    bucket = "yesterday" if ("昨天" in time or time.endswith("d")) else "today"
    return {
        "key": key,
        "title": title,
        "project": project,
        "agent": agent,
        "turns": turns,
        "time": time,
        "status": status,
        "bucket": bucket,
    }


A_SESSIONS = [
    _a_session("n1", "刚接手的会话：整理侧栏交互验收清单 🧪", "Corral", "Pi", 4, "now", "working"),
    _a_session("n2", "等待首轮回复：新会话仍在整理中", "Platform", "Codex", 1, "now", "idle"),
    _a_session("a1", "持续监听：终端实时会话与输出同步", "Corral", "Claude Code", 36, "now", "working"),
    _a_session("a2", "盯住发布队列：等待公证回执 ⏳", "Release", "Cursor", 12, "1m", "waiting"),
    _a_session("c1", "补全终端会话列表的键盘导航与鼠标点击", "Corral", "Codex", 28, "2m", "working"),
    _a_session(
        "c2",
        "从历史会话提炼桌面移动端测试要点并整理成完整验收清单",
        "Corral",
        "Pi",
        17,
        "8m",
        "idle",
    ),
    _a_session("c3", "统一 Mac 与 iPhone 的滚动粘性标题", "Corral", "Antigravity", 24, "18m", "working"),
    _a_session("c4", "整理 emoji 🧭 与会话标题中的长文本截断", "Corral", "Claude Code", 11, "21m", "waiting"),
    _a_session("c5", "修复长中文标题在窄侧栏中的截断与换行问题", "Corral", "Cursor", 9, "35m", "unread"),
    _a_session("s1", "重新设计图书详情页 📚 与批注入口", "Shelf", "Pi", 92, "12m", "working"),
    _a_session("s2", "同步微信读书书架与本地 EPUB 元数据", "Shelf", "Codex", 41, "40m", "idle"),
    _a_session("s3", "排查长篇中文简介在手机端的行高", "Shelf", "Antigravity", 15, "1h", "idle"),
    _a_session("s4", "优化离线阅读进度合并与冲突提示", "Shelf", "Claude Code", 8, "2h", "working"),
    _a_session("s5", "整理导入失败时的重试与错误提示", "Shelf", "OpenCode", 6, "3h", "idle"),
    _a_session("m1", "把播客音频转写与时间轴对齐做成自动流程 🎙️", "Media Lab", "Antigravity", 33, "3h", "waiting"),
    _a_session("m2", "验证 4K 视频素材代理剪辑的色彩一致性", "Media Lab", "Cursor", 19, "5h", "idle"),
    _a_session("m3", "清理重复照片并保留原始拍摄时间", "Media Lab", "Pi", 14, "昨天", "idle"),
    _a_session("r1", "检查 macOS 公证流程里的异步等待日志", "Release", "Codex", 22, "5m", "working"),
    _a_session("r2", "更新 Homebrew tap 下载校验与回滚路径", "Release", "Claude Code", 18, "6h", "idle"),
    _a_session("r3", "整理容器镜像发布前的健康检查清单", "Release", "OpenCode", 12, "昨天", "idle"),
    _a_session("r4", "补充 iOS 真机安装回执丢失排查", "Release", "Cursor", 7, "昨天", "working"),
    _a_session("k1", "整理读书笔记的双向链接与标签体系", "Notes", "Pi", 26, "昨天", "unread"),
    _a_session("k2", "归档本周会议记录并提取待办", "Notes", "OpenCode", 9, "昨天", "working"),
    _a_session("k3", "收集离线阅读器的高亮导出格式", "Notes", "Codex", 5, "2d", "idle"),
    _a_session("p1", "排查模型路由回退时的超时重试", "Platform", "OpenCode", 31, "2d", "waiting"),
    _a_session("p2", "校验多运行时安装状态与工具链版本", "Platform", "Codex", 20, "2d", "working"),
    _a_session("p3", "梳理网关配额告警的静默窗口", "Platform", "Antigravity", 13, "3d", "idle"),
]
A_BY_KEY = {s["key"]: s for s in A_SESSIONS}
A_ORDER = [s["key"] for s in A_SESSIONS]
A_AGENTS = ["Claude Code", "Codex", "OpenCode", "Cursor", "Pi", "Antigravity"]
A_PROJECTS = list(dict.fromkeys(s["project"] for s in A_SESSIONS))
A_PINNED = ["a1"]
A_SPLIT = ["c3", "c4"]
A_SMART_SNAPSHOT = {
    "staging_new": ["n1", "n2"],
    "pinned_active": ["a1", "a2"],
    "groups": [
        {"id": "corral", "name": "Corral 终端", "sessions": ["c1", "c2", "c3", "c4", "c5"]},
        {"id": "shelf", "name": "Shelf 书架", "sessions": ["s1", "s2", "s3", "s4", "s5"]},
        {"id": "media", "name": "媒体实验室", "sessions": ["m1", "m2", "m3"]},
        {"id": "release", "name": "发布与运维", "sessions": ["r1", "r2", "r3", "r4"]},
        {"id": "notes", "name": "个人知识库", "sessions": ["k1", "k2", "k3"]},
        {"id": "platform", "name": "Agent 平台", "sessions": ["p1", "p2", "p3"]},
    ],
}
A_DEFAULT_OPEN_DOMAINS = 4
A_STATUS_RANK = {"idle": 0, "working": 1, "waiting": 2, "unread": 3}
A_STATUS_KEYS = {
    "working": "status_working",
    "waiting": "status_waiting",
    "unread": "status_unread",
}

THEMES = [
    {
        "key": "A",
        "name": "极简精致",
        "desc": "Linear 式的安静与留白，让会话标题成为视觉重心。",
        "bg": "#191B1F",
        "footer_bg": "#131518",
        "chrome_bg": "#131518",
        "code_bg": "#14171B",
        "surface": "#1F2329",
        "surface_hi": "#262B33",
        "title": "#E4E7EB",
        "soft": "#B4BCC7",
        "fg": "#D5DAE0",
        "muted": "#858D99",
        "dim": "#5A626E",
        "rule": "#2D323A",
        "line": "#3D4550",
        "accent": "#86D9B0",
        "accent_dim": "#5C9E84",
        "danger": "#EF8585",
        "time": "#9AA3AF",
        "meta": "#858D99",
        "sel_bg": "#243B36",
        "sel_title": "#ECF6F2",
        "sel_fg": "#D7EBE4",
        "sel_soft": "#C9E5DA",
        "sel_muted": "#A6CBBB",
        "sel_time": "#A6CBBB",
        "sel_accent": "#9BE7C4",
        "status_working": "#78CAA0",
        "status_waiting": "#E8B765",
        "status_unread": "#EF8585",
        "divider": "#262A31",
    },
    {
        "key": "B",
        "name": "原生终端",
        "desc": "树形轨道与字符层次，保留原生终端的秩序感。",
        "bg": "#0C131D",
        "footer_bg": "#091018",
        "title": "#F1EADF",
        "soft": "#C9C2B6",
        "fg": "#DAD3C6",
        "muted": "#71859C",
        "dim": "#4A6078",
        "rule": "#25384D",
        "rail": "#334B63",
        "line": "#3B526B",
        "accent": "#7FC8FF",
        "accent_dim": "#4F8DBB",
        "time": "#8FA4BA",
        "meta_agent": "#93AAC1",
        "sel_bg": "#13283D",
        "sel_title": "#F5FAFF",
        "sel_fg": "#DCEAF7",
        "sel_soft": "#D3E6F8",
        "sel_muted": "#A8C4DE",
        "sel_time": "#B2CCE4",
        "sel_accent": "#8FD3FF",
        "divider": "#1B2B3D",
    },
    {
        "key": "C",
        "name": "高密度效率",
        "desc": "双行紧凑布局，同样高度多看一半会话。",
        "bg": "#15171B",
        "footer_bg": "#101216",
        "title": "#F1F3F5",
        "soft": "#BFC6CF",
        "fg": "#D8DDE3",
        "muted": "#7E8792",
        "dim": "#4C535C",
        "rule": "#2B3038",
        "line": "#3A4049",
        "accent": "#9CC5FF",
        "accent_dim": "#5E86B8",
        "time": "#8C95A0",
        "agent": {
            "Antigravity": "#9FB3DE",
            "Pi": "#D8B08A",
            "Codex": "#8FC9BA",
            "Claude": "#D7A18A",
        },
        "agent_dark": {
            "Antigravity": "#3F5C9C",
            "Pi": "#895A2B",
            "Codex": "#246B5C",
            "Claude": "#8E4F34",
        },
        "sel_bg": "#DCE2EA",
        "sel_title": "#15191E",
        "sel_fg": "#20262E",
        "sel_soft": "#2C3540",
        "sel_muted": "#45505D",
        "sel_time": "#3F4956",
        "sel_accent": "#1E7F63",
        "divider": "#22262C",
    },
    {
        "key": "D",
        "name": "工作空间",
        "desc": "按项目梳理会话，标题、归属与时间各归其位。",
        "bg": "#1B191F",
        "footer_bg": "#151318",
        "title": "#EFEAF2",
        "soft": "#C9C0CE",
        "fg": "#DCD5E0",
        "muted": "#8E8697",
        "dim": "#5B5464",
        "rule": "#39333F",
        "line": "#4C4555",
        "accent": "#E3B47C",
        "accent_dim": "#9B7650",
        "time": "#9A92A3",
        "projects": {"Codes": "#9FB9E8", "Corral": "#E3B47C", "Shelf": "#BFA9E8"},
        "sel_bg": "#2E2937",
        "sel_title": "#F5F0F7",
        "sel_fg": "#E6DFE9",
        "sel_soft": "#E5DBEB",
        "sel_muted": "#C0B5C9",
        "sel_time": "#C0B5C9",
        "sel_accent": "#EDC18C",
        "divider": "#2A2631",
    },
]


# ---------------------------------------------------------------------------
# Display width and ANSI helpers
# ---------------------------------------------------------------------------


def char_width(ch: str) -> int:
    if unicodedata.combining(ch):
        return 0
    code = ord(ch)
    if code == 0 or code < 32 or code == 0x7F:
        return 0
    if code in (0xFE0F, 0x200B, 0x200C, 0x200D, 0xFE0E):
        return 0
    if 0x1F300 <= code <= 0x1FAFF:
        return 2
    eaw = unicodedata.east_asian_width(ch)
    if eaw in ("W", "F"):
        return 2
    return 1


def display_width(text: str) -> int:
    return sum(char_width(ch) for ch in text)


def take_width(text: str, max_w: int) -> str:
    if max_w <= 0:
        return ""
    out = []
    used = 0
    for ch in text:
        w = char_width(ch)
        if used + w > max_w:
            break
        out.append(ch)
        used += w
    return "".join(out)


def truncate(text: str, max_w: int) -> str:
    if max_w <= 0:
        return ""
    if display_width(text) <= max_w:
        return text
    ell = "…"
    ell_w = display_width(ell)
    if max_w <= ell_w:
        return ell[:max_w]
    return take_width(text, max_w - ell_w) + ell


def wrap_display(text: str, max_w: int) -> list[str]:
    if max_w <= 0:
        return [text]
    lines: list[str] = []
    cur: list[str] = []
    cur_w = 0
    for ch in text:
        w = char_width(ch)
        if cur and cur_w + w > max_w:
            lines.append("".join(cur).rstrip())
            cur = []
            cur_w = 0
            if ch == " ":
                continue
        cur.append(ch)
        cur_w += w
    if cur or not lines:
        lines.append("".join(cur))
    return lines


def style(fg: str | None = None, bold: bool = False, bg: str | None = None) -> dict:
    out: dict = {}
    if fg is not None:
        out["fg"] = fg
    if bold:
        out["bold"] = True
    if bg is not None:
        out["bg"] = bg
    return out


def seg(fg: str | None = None, bold: bool = False, bg: str | None = None) -> dict:
    return style(fg=fg, bold=bold, bg=bg)


def tag(segs, action: dict) -> list:
    """Attach a click action to segments; clipped hit spans are measured at render time."""
    return [(text, {**st, "hit": action}) for text, st in segs]


def _rgb(hex_color: str) -> tuple[int, int, int]:
    h = hex_color.lstrip("#")
    return (int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16))


def sgr(fg: str, bg: str, bold: bool = False) -> str:
    fr, fg_, fb = _rgb(fg)
    br, bg_, bb = _rgb(bg)
    parts = ["0"]
    if bold:
        parts.append("1")
    parts.append(f"38;2;{fr};{fg_};{fb}")
    parts.append(f"48;2;{br};{bg_};{bb}")
    return "\x1b[" + ";".join(parts) + "m"


def segs_width(segs) -> int:
    return sum(display_width(text) for text, _ in segs)


def gap_for(layout_width: int) -> int:
    return 1 if layout_width < 34 else 2


def clip_segments(segs, max_w: int):
    if max_w <= 0:
        return []
    out = []
    used = 0
    for text, st in segs:
        w = display_width(text)
        if used + w <= max_w:
            out.append((text, st))
            used += w
        else:
            rem = max_w - used
            if rem > 0:
                piece = truncate(text, rem)
                if piece:
                    out.append((piece, st))
            break
    return out


def left_right(left, right, width: int, min_gap: int = 2):
    if width <= 0:
        return []
    rw = segs_width(right)
    if rw > width:
        right = clip_segments(right, width)
        rw = segs_width(right)
    lw = segs_width(left)
    max_left = width - rw - min_gap
    if max_left < 0:
        max_left = max(0, width - rw - min_gap)
    if lw > max_left:
        left = clip_segments(left, max_left)
        lw = segs_width(left)
    gap = max(0, width - lw - rw)
    return list(left) + [(" " * gap, {})] + list(right)


def render_row(
    segs,
    width: int,
    base_bg: str,
    base_fg: str,
    *,
    x0: int = 0,
    y: int = 0,
    hits: list | None = None,
    layer: str = "base",
) -> str:
    if width <= 0:
        return ""
    clipped = clip_segments(segs, width)
    out: list[str] = []
    used = 0
    cur_key = None
    for text, st in clipped:
        w = display_width(text)
        if w <= 0:
            continue
        action = st.get("hit")
        if hits is not None and action is not None:
            hits.append(
                {
                    "x": x0 + used,
                    "y": y,
                    "w": w,
                    "h": 1,
                    "action": action,
                    "layer": layer,
                    "priority": 1,
                }
            )
        used += w
        fg = st.get("fg", base_fg)
        bg = st.get("bg", base_bg)
        bold = bool(st.get("bold", False))
        key = (fg, bg, bold)
        if key != cur_key:
            out.append(sgr(fg, bg, bold))
            cur_key = key
        out.append(text)
    pad = width - used
    if pad > 0:
        key = (base_fg, base_bg, False)
        if key != cur_key:
            out.append(sgr(base_fg, base_bg, False))
        out.append(" " * pad)
    out.append(RESET)
    return "".join(out)


# ---------------------------------------------------------------------------
# Design A state and projection
# ---------------------------------------------------------------------------


def a_title(key: str) -> str:
    return A_BY_KEY[key]["title"]


def a_status(key: str) -> str:
    return A_BY_KEY[key]["status"]


def a_status_color(th: dict, status: str) -> str:
    key = A_STATUS_KEYS.get(status)
    return th.get(key, th["muted"]) if key else th["muted"]


def a_rollup(keys: list[str]) -> str | None:
    best: str | None = None
    best_rank = 0
    for key in keys:
        st = a_status(key)
        rank = A_STATUS_RANK.get(st, 0)
        if rank > best_rank:
            best = st
            best_rank = rank
    return best


def default_a_state(selected="c1") -> dict:
    if isinstance(selected, int):
        selected = A_ORDER[selected % len(A_ORDER)]
    key = selected[2:] if isinstance(selected, str) and selected.startswith("s:") else selected
    if key not in A_BY_KEY:
        key = "c1"
    smart_collapsed = {
        f"smart.group.{grp['id']}"
        for idx, grp in enumerate(A_SMART_SNAPSHOT["groups"])
        if idx >= A_DEFAULT_OPEN_DOMAINS
    }
    return {
        "sel": f"s:{key}",
        "smart": True,
        "smart_collapsed": smart_collapsed,
        "smart_show_all": set(),
        "normal_collapsed": set(),
        "filter": "",
        "filter_mode": False,
        "agent": None,
        "project": None,
    }


def a_query(a_state: dict) -> str:
    return str(a_state.get("filter", "")).strip().lower()


def a_scope_active(a_state: dict) -> bool:
    return bool(a_state.get("agent")) or bool(a_state.get("project"))


def a_mode(a_state: dict) -> str:
    if a_query(a_state):
        return "search"
    if not a_state.get("smart", True):
        return "normal"
    if a_scope_active(a_state):
        return "smart_scoped"
    return "smart"


def a_session_matches(key: str, a_state: dict) -> bool:
    s = A_BY_KEY[key]
    if a_state.get("agent") and s["agent"] != a_state["agent"]:
        return False
    if a_state.get("project") and s["project"] != a_state["project"]:
        return False
    query = a_query(a_state)
    if not query:
        return True
    haystack = f"{s['title']} {s['project']} {s['agent']} {s['key']}".lower()
    return query in haystack


def a_status_counts(keys: list[str]) -> dict:
    counts = {"working": 0, "waiting": 0, "unread": 0, "idle": 0}
    for key in keys:
        st = a_status(key)
        counts[st] = counts.get(st, 0) + 1
    return counts


def a_smart_projection(a_state: dict) -> list[dict]:
    scoped = a_scope_active(a_state)
    collapsed_set = a_state.setdefault("smart_collapsed", set())
    show_all_set = a_state.setdefault("smart_show_all", set())
    raw_sections = [
        {
            "id": "smart.staging",
            "label": "New & Organizing",
            "sessions": A_SMART_SNAPSHOT["staging_new"],
            "is_smart_group": False,
        },
        {
            "id": "smart.pinned_active",
            "label": "Active",
            "sessions": A_SMART_SNAPSHOT["pinned_active"],
            "is_smart_group": False,
        },
    ]
    for idx, project_group in enumerate(A_SMART_SNAPSHOT["groups"]):
        raw_sections.append(
            {
                "id": f"smart.group.{project_group['id']}",
                "label": project_group["name"],
                "sessions": project_group["sessions"],
                "is_smart_group": True,
                "default_collapsed": idx >= A_DEFAULT_OPEN_DOMAINS,
            }
        )
    groups: list[dict] = []
    for raw in raw_sections:
        keys = [key for key in raw["sessions"] if a_session_matches(key, a_state)]
        if not keys:
            continue
        gid = raw["id"]
        is_smart_group = bool(raw.get("is_smart_group"))
        if scoped:
            collapsed = False
            show_all = True
        else:
            collapsed = gid in collapsed_set
            show_all = (
                not is_smart_group
                or gid in show_all_set
                or len(keys) <= 3
            )
        visible = keys if show_all else keys[:3]
        hidden_count = max(0, len(keys) - 3)
        has_show_more = is_smart_group and not scoped and len(keys) > 3
        show_more_dot = a_rollup(keys[3:]) if has_show_more and not show_all else None
        status_dot = a_rollup(keys)
        groups.append(
            {
                "kind": "smart",
                "id": gid,
                "label": raw["label"],
                "suffix": "",
                "style": "smart",
                "sessions": keys,
                "visible": visible,
                "is_smart_group": is_smart_group,
                "collapsed": collapsed,
                "show_all": show_all,
                "hidden_count": hidden_count,
                "has_show_more": has_show_more,
                "show_more_dot": show_more_dot,
                "status_dot": status_dot,
                "header_dot": status_dot if collapsed else None,
            }
        )
    return groups


def a_normal_projection(a_state: dict) -> list[dict]:
    matches = [key for key in A_ORDER if a_session_matches(key, a_state)]
    if not matches:
        return []
    match_set = set(matches)
    forced_open = a_scope_active(a_state)
    collapsed_set = a_state.setdefault("normal_collapsed", set())

    def normal_group(gid, label, suffix, style, sessions):
        collapsed = False if forced_open else gid in collapsed_set
        return {
            "kind": "normal",
            "id": gid,
            "label": label,
            "suffix": suffix,
            "style": style,
            "sessions": sessions,
            "visible": sessions,
            "is_smart_group": False,
            "collapsed": collapsed,
            "show_all": True,
            "hidden_count": 0,
            "has_show_more": False,
            "show_more_dot": None,
            "status_dot": a_rollup(sessions),
            "header_dot": None,
            "counts": a_status_counts(sessions),
        }

    groups: list[dict] = []
    pinned = [key for key in A_PINNED if key in match_set]
    if pinned:
        groups.append(normal_group("normal.pinned", "PINNED", "", "rule", pinned))

    split = [key for key in A_SPLIT if key in match_set]
    split_grouped: set[str] = set()
    if len(split) >= 2:
        project = A_BY_KEY[split[0]]["project"]
        groups.append(
            normal_group("normal.split", "Split view", f" · {project}", "split", split)
        )
        split_grouped = set(split)

    claimed = set(pinned) | split_grouped
    for bucket, label, gid in (
        ("today", "TODAY", "normal.today"),
        ("yesterday", "YESTERDAY", "normal.yesterday"),
    ):
        sessions = [
            key
            for key in matches
            if key not in claimed and A_BY_KEY[key]["bucket"] == bucket
        ]
        if sessions:
            groups.append(normal_group(gid, label, "", "rule", sessions))
    return groups


def a_projection(a_state: dict) -> list[dict]:
    if a_mode(a_state) in ("search", "normal"):
        return a_normal_projection(a_state)
    return a_smart_projection(a_state)


def a_matched_count(a_state: dict, groups: list[dict] | None = None) -> int:
    groups = groups if groups is not None else a_projection(a_state)
    return sum(len(grp["sessions"]) for grp in groups)


def a_nav_keys(a_state: dict) -> list[str]:
    keys: list[str] = []
    for grp in a_projection(a_state):
        gid = grp["id"]
        keys.append(f"h:{gid}")
        if grp["collapsed"]:
            continue
        keys.extend(f"s:{key}" for key in grp["visible"])
        if grp.get("has_show_more"):
            keys.append(f"m:{gid}")
    return keys


def normalize_a_state(a_state: dict) -> None:
    keys = a_nav_keys(a_state)
    if a_state.get("sel") in keys:
        return
    session_keys = [key for key in keys if key.startswith("s:")]
    if session_keys:
        a_state["sel"] = session_keys[0]
    elif keys:
        a_state["sel"] = keys[0]
    else:
        a_state["sel"] = None


def a_selected_group(a_state: dict, groups: list[dict] | None = None) -> dict | None:
    groups = groups if groups is not None else a_projection(a_state)
    sel = a_state.get("sel")
    if not sel:
        return None
    if sel.startswith(("h:", "m:")):
        gid = sel[2:]
        for grp in groups:
            if grp["id"] == gid:
                return grp
        return None
    if sel.startswith("s:"):
        key = sel[2:]
        for grp in groups:
            if key in grp["sessions"]:
                return grp
    return None


def a_move_selection(a_state: dict, delta: int) -> None:
    keys = a_nav_keys(a_state)
    if not keys:
        a_state["sel"] = None
        return
    cur = a_state.get("sel")
    if cur in keys:
        idx = (keys.index(cur) + delta) % len(keys)
    else:
        idx = 0 if delta > 0 else len(keys) - 1
    a_state["sel"] = keys[idx]


def a_toggle_group_collapse(a_state: dict, grp: dict) -> bool:
    if a_scope_active(a_state):
        return False
    gid = grp["id"]
    if grp["kind"] == "smart":
        collapsed_set = a_state.setdefault("smart_collapsed", set())
    else:
        collapsed_set = a_state.setdefault("normal_collapsed", set())
    if gid in collapsed_set:
        collapsed_set.discard(gid)
        return False
    collapsed_set.add(gid)
    return True


def a_toggle_show_more(a_state: dict, gid: str) -> bool:
    show_all = a_state.setdefault("smart_show_all", set())
    if gid in show_all:
        show_all.discard(gid)
    else:
        show_all.add(gid)
    return True


def a_toggle_collapse(a_state: dict) -> bool:
    groups = a_projection(a_state)
    sel = a_state.get("sel")
    if not sel:
        return False
    if sel.startswith("m:"):
        gid = sel[2:]
        if any(grp["id"] == gid for grp in groups):
            before = set(a_state.get("smart_show_all", set()))
            a_toggle_show_more(a_state, gid)
            return before != a_state.get("smart_show_all", set())
        return False
    if sel.startswith("h:"):
        gid = sel[2:]
        grp = next((g for g in groups if g["id"] == gid), None)
        if not grp or a_scope_active(a_state):
            return False
        before = grp["collapsed"]
        now_collapsed = a_toggle_group_collapse(a_state, grp)
        return before != now_collapsed
    if sel.startswith("s:"):
        grp = a_selected_group(a_state, groups)
        if not grp or a_scope_active(a_state):
            return False
        now_collapsed = a_toggle_group_collapse(a_state, grp)
        if now_collapsed:
            a_state["sel"] = f"h:{grp['id']}"
        return True
    return False


# ---------------------------------------------------------------------------
# Sidebar layout builders
# ---------------------------------------------------------------------------


def _top_controls(th: dict, w: int, plus: str, filter_label: str) -> list:
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    filter_gap = "    " if lw >= 36 else " "
    rows = []

    def add(owner, segs):
        rows.append((owner, segs, bg, fg))

    add(
        {"type": "new_session"},
        left_right(
            [("  ", {}), (plus, seg(th["accent"])), (" New session", seg(th["title"]))],
            [("⌃N", seg(th["muted"]))],
            lw,
            g,
        ),
    )
    add(None, [])
    add(
        None,
        left_right(
            [("  ", {}), ("/", seg(th["dim"])), (f" {filter_label}", seg(th["soft"]))],
            [(str(len(SESSIONS)), seg(th["muted"]))],
            lw,
            g,
        ),
    )
    add(
        None,
        left_right(
            [
                ("  ", {}),
                ("Agent", seg(th["muted"])),
                (" ▾", seg(th["dim"])),
                (filter_gap, {}),
                ("Project", seg(th["muted"])),
                (" ▾", seg(th["dim"])),
            ],
            [("✦ Smart", seg(th["accent"]))],
            lw,
            g,
        ),
    )
    add(None, [])
    return rows


def _fit_filter_pair(agent_val: str | None, project_val: str | None, avail: int) -> tuple[str, str]:
    avail = max(0, avail)
    suffix = " ▾"
    a_raw = agent_val if agent_val else "Agent"
    p_raw = project_val if project_val else "Project"
    full_a = a_raw + suffix
    full_p = p_raw + suffix
    if display_width(full_a) + display_width(full_p) + 2 <= avail:
        return full_a, full_p
    if display_width(full_a) + display_width(full_p) + 1 <= avail:
        return full_a, full_p
    overhead = 2 * display_width(suffix) + 1
    if avail < overhead + 2:
        suffix = ""
        overhead = 1
    budget = max(0, avail - overhead)
    if display_width(a_raw) + display_width(p_raw) <= budget:
        a_out, p_out = a_raw, p_raw
    elif budget <= 0:
        a_out, p_out = "", ""
    elif budget == 1:
        a_out, p_out = truncate(a_raw, 1), ""
    else:
        a_w = max(1, min(display_width(a_raw), budget // 2))
        a_out = truncate(a_raw, a_w)
        rem = max(0, budget - display_width(a_out))
        p_out = truncate(p_raw, rem)
        rem -= display_width(p_out)
        if rem > 0 and display_width(a_out) < display_width(a_raw):
            a_out = truncate(a_raw, display_width(a_out) + rem)
    return a_out + suffix, p_out + suffix


def build_top_a(w: int, a_state: dict | None = None) -> list:
    th = THEMES[0]
    a_state = a_state or default_a_state()
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    rows = []

    def add(owner, segs):
        rows.append((owner, segs, bg, fg))

    add(
        {"type": "new_session"},
        left_right(
            [("  ", {}), ("＋", seg(th["accent"])), (" New session", seg(th["title"]))],
            [("⌃N", seg(th["muted"]))],
            lw,
            g,
        ),
    )
    add(None, [])
    query = str(a_state.get("filter", ""))
    mode = bool(a_state.get("filter_mode"))
    groups = a_projection(a_state)
    matched = a_matched_count(a_state, groups)
    total = len(A_ORDER)
    filtered = bool(query.strip()) or a_scope_active(a_state)
    count_text = f"{matched}/{total}" if filtered else str(total)
    right_segs = [(count_text, seg(th["accent"] if mode else th["muted"]))]
    if query:
        right_segs.extend(
            tag(
                [(" ×", seg(th["title"] if mode else th["soft"]))],
                {"type": "filter_clear"},
            )
        )
    prefix_label = " Filter: " if query or mode else " Filter sessions"
    prefix_w = 2 + 1 + display_width(prefix_label)
    cursor_w = 1 if mode else 0
    max_q = max(0, lw - prefix_w - cursor_w - segs_width(right_segs) - g)
    q_text = truncate(query, max_q) if query else ""
    left = [
        ("  ", {}),
        ("/", seg(th["accent"] if mode else th["dim"])),
        (prefix_label, seg(th["soft"] if mode else th["muted"])),
    ]
    if query or mode:
        left.append((q_text, seg(th["title"] if mode else th["soft"])))
    if mode:
        left.append(("▌", seg(th["accent"])))
    add({"type": "filter_focus"}, left_right(left, right_segs, lw, g))

    smart = a_state.get("smart", True)
    smart_label = "✦ Smart" if smart else "◇ Smart off"
    smart_segs = tag(
        [(smart_label, seg(th["accent"] if smart else th["muted"]))],
        {"type": "smart_toggle"},
    )
    avail = max(0, lw - 2 - display_width(smart_label) - g)
    agent_val = a_state.get("agent")
    project_val = a_state.get("project")
    agent_label, project_label = _fit_filter_pair(agent_val, project_val, avail)
    agent_fg = th["accent"] if agent_val else th["muted"]
    project_fg = th["accent"] if project_val else th["muted"]
    agent_segs = tag(
        [(agent_label, seg(agent_fg, bold=bool(agent_val)))],
        {"type": "picker_open", "kind": "agent"},
    )
    project_segs = tag(
        [(project_label, seg(project_fg, bold=bool(project_val)))],
        {"type": "picker_open", "kind": "project"},
    )
    chip_gap = "  " if display_width(agent_label) + display_width(project_label) + 2 <= avail else " "
    chips_left = [("  ", {})] + agent_segs + [(chip_gap, {})] + project_segs
    add(None, left_right(chips_left, smart_segs, lw, g))
    add(None, [])
    return rows


def build_top_b(w: int) -> list:
    th = THEMES[1]
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    rows = []

    def add(segs, owner=None):
        rows.append((owner, segs, bg, fg))

    add(
        left_right(
            [("  ", {}), ("Corral", seg(th["title"], bold=True))],
            [(str(len(SESSIONS)), seg(th["muted"]))],
            lw,
            g,
        )
    )
    add([("  ", {}), ("─" * max(0, lw - 2), seg(th["rule"]))])
    add(
        left_right(
            [("  ", {}), ("+", seg(th["accent"])), (" New session", seg(th["soft"]))],
            [("^N", seg(th["muted"]))],
            lw,
            g,
        ),
        {"type": "new_session"},
    )
    add([("  ", {}), ("/", seg(th["dim"])), (" Filter sessions", seg(th["soft"]))])
    agents_label = "All agents" if lw >= 36 else "Agents"
    projects_label = "All projects" if lw >= 36 else "Projects"
    add(
        left_right(
            [
                ("  ", {}),
                (agents_label, seg(th["muted"])),
                (" ▾", seg(th["dim"])),
                ("  ", {}),
                (projects_label, seg(th["muted"])),
                (" ▾", seg(th["dim"])),
            ],
            [("✦", seg(th["accent"]))],
            lw,
            g,
        )
    )
    add([])
    return rows


def build_top_c(w: int) -> list:
    th = THEMES[2]
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    filter_gap = "    " if lw >= 36 else " "
    rows = []

    def add(segs, owner=None):
        rows.append((owner, segs, bg, fg))

    add(
        left_right(
            [("  ", {}), ("+", seg(th["accent"])), (" New session", seg(th["title"]))],
            [("^N", seg(th["muted"]))],
            lw,
            g,
        ),
        {"type": "new_session"},
    )
    add(
        left_right(
            [("  ", {}), ("/", seg(th["dim"])), (" Search", seg(th["soft"]))],
            [(str(len(SESSIONS)), seg(th["muted"]))],
            lw,
            g,
        )
    )
    add(
        left_right(
            [
                ("  ", {}),
                ("Agent", seg(th["soft"])),
                (" ▾", seg(th["muted"])),
                (filter_gap, {}),
                ("Project", seg(th["soft"])),
                (" ▾", seg(th["muted"])),
            ],
            [("✦ Smart", seg(th["accent"]))],
            lw,
            g,
        )
    )
    add([("  ", {}), ("─" * max(0, lw - 2), seg(th["rule"]))])
    add([])
    return rows


def build_top_d(w: int) -> list:
    return _top_controls(THEMES[3], w, "＋", "Filter sessions")


def build_top(design: int, w: int, a_state: dict | None = None) -> list:
    if design == 0:
        return build_top_a(w, a_state)
    if design == 1:
        return build_top_b(w)
    if design == 2:
        return build_top_c(w)
    return build_top_d(w)


def build_body_a_view(w: int, a_state: dict | None = None) -> tuple[list, list[dict]]:
    th = THEMES[0]
    a_state = a_state or default_a_state()
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    sel = a_state.get("sel")
    groups = a_projection(a_state)
    body: list = []
    anchors: list[dict] = []

    def row(owner, segs, base_bg=None, base_fg=None):
        body.append((owner, segs, base_bg or bg, base_fg or fg))

    def blank(owner="_gap"):
        row(owner, [])

    def status_prefix(key: str) -> list:
        st = a_status(key)
        if st == "idle":
            return [("  ", {})]
        return [("● ", seg(a_status_color(th, st)))]

    def session_block(key: str, split_mode: str | None = None):
        s = A_BY_KEY[key]
        owner = f"s:{key}"
        hi = sel == owner
        base_bg = th["sel_bg"] if hi else bg
        base_fg = th["sel_title"] if hi else fg
        title_fg = th["sel_title"] if hi else th["title"]
        meta_fg = th["sel_muted"] if hi else th["meta"]
        time_fg = th["sel_time"] if hi else th["time"]
        bar = [("▎", seg(th["accent"])), (" ", {})] if hi else [("  ", {})]
        if split_mode:
            glyph = "├ " if split_mode == "first" else "└ "
            tree_fg = th["sel_accent"] if hi else th["line"]
            title_segs = (
                bar
                + [(glyph, seg(tree_fg))]
                + status_prefix(key)
                + [(a_title(key), seg(title_fg, bold=hi))]
            )
            if split_mode == "first":
                tree_meta = [
                    ("│", seg(th["accent_dim"] if hi else th["line"])),
                    ("   ", {}),
                ]
            else:
                tree_meta = [("    ", {})]
            meta_prefix = bar + tree_meta
            meta_segs = left_right(
                meta_prefix
                + [(f"{s['agent']} · ↻{s['turns']}", seg(meta_fg))],
                [(s["time"], seg(time_fg))],
                lw,
                g,
            )
        else:
            title_segs = (
                bar
                + status_prefix(key)
                + [(a_title(key), seg(title_fg, bold=hi))]
            )
            full_meta = f"{s['project']} · {s['agent']} · ↻{s['turns']}"
            short_meta = f"{s['agent']} · ↻{s['turns']}"
            need = (
                segs_width(bar)
                + display_width(full_meta)
                + g
                + display_width(s["time"])
            )
            meta_text = full_meta if need <= lw else short_meta
            meta_prefix = (
                [("▎", seg(th["accent"])), ("   ", {})]
                if hi
                else [("    ", {})]
            )
            meta_segs = left_right(
                meta_prefix + [(meta_text, seg(meta_fg))],
                [(s["time"], seg(time_fg))],
                lw,
                g,
            )
        row(owner, left_right(title_segs, [], lw, 0), base_bg, base_fg)
        row(owner, meta_segs, base_bg, base_fg)

    def header_segs(grp: dict, hi: bool, sticky: bool = False) -> list:
        collapsed = grp["collapsed"]
        label = grp["label"]
        suffix = grp.get("suffix", "")
        count_text = str(len(grp["sessions"]))
        glyph = "▸ " if collapsed else "▾ "
        if sticky:
            bar = [("  ", {})]
            glyph_fg = th["muted"]
            label_fg = th["soft"]
            suffix_fg = th["muted"]
            count_fg = th["muted"]
            dot_status = grp["status_dot"]
        else:
            if hi:
                bar = [("▎", seg(th["accent"])), (" ", {})]
                glyph_fg = th["sel_accent"]
                label_fg = th["sel_title"]
                suffix_fg = th["sel_muted"]
                count_fg = th["sel_muted"]
            else:
                bar = [("  ", {})]
                glyph_fg = th["muted"]
                label_fg = th["soft"] if grp.get("style") == "split" else th["muted"]
                suffix_fg = th["muted"]
                count_fg = th["muted"]
            if grp["kind"] == "smart":
                dot_status = grp["status_dot"] if collapsed else None
            else:
                dot_status = None
        right_segs: list = []
        if dot_status:
            right_segs.append(("●", seg(a_status_color(th, dot_status))))
            right_segs.append((" ", {}))
        right_segs.append((count_text, seg(count_fg)))
        left = bar + [
            (glyph, seg(glyph_fg)),
            (
                label,
                seg(label_fg, bold=(hi or sticky or grp.get("style") != "split")),
            ),
        ]
        if suffix:
            left.append((suffix, seg(suffix_fg)))
        is_split = grp.get("style") == "split" and not sticky
        if not is_split:
            label_w = segs_width(left)
            right_w = segs_width(right_segs)
            fill = max(0, lw - label_w - right_w - g - 1)
            if fill > 0:
                left.append((" ", {}))
                left.append(("─" * fill, seg(th["rule"])))
        return left_right(left, right_segs, lw, g)

    def stats_row(grp: dict):
        counts = grp.get("counts") or a_status_counts(grp["sessions"])
        owner = f"h:{grp['id']}"
        stats = [("    ", {})]
        active = False
        for st in ("working", "waiting", "unread"):
            c = counts.get(st, 0)
            if c <= 0:
                continue
            if active:
                stats.append(("  ", {}))
            active = True
            stats.append(("●", seg(a_status_color(th, st))))
            stats.append((" " + str(c), seg(th["muted"])))
        if not active:
            stats.append(("All read", seg(th["muted"])))
        elif counts.get("idle", 0):
            stats.append(("  ·  ", seg(th["dim"])))
            stats.append((f"{counts['idle']} read", seg(th["dim"])))
        row(owner, left_right(stats, [], lw, 0))

    def show_more_row(grp: dict):
        gid = grp["id"]
        owner = f"m:{gid}"
        hi = sel == owner
        expanded = grp["show_all"]
        hidden = grp["hidden_count"]
        label = "Show less" if expanded else f"Show {hidden} more"
        glyph = "▴ " if expanded else "▾ "
        base_bg = th["sel_bg"] if hi else bg
        base_fg = th["sel_title"] if hi else fg
        bar = [("▎", seg(th["accent"])), (" ", {})] if hi else [("  ", {})]
        left = (
            bar
            + [
                ("  ", {}),
                (glyph, seg(th["sel_accent"] if hi else th["dim"])),
                (label, seg(th["sel_title"] if hi else th["soft"])),
            ]
        )
        right: list = []
        dot = grp.get("show_more_dot")
        if not expanded and dot:
            right.append(("●", seg(a_status_color(th, dot))))
        row(owner, left_right(left, right, lw, g), base_bg, base_fg)

    if not groups:
        query = str(a_state.get("filter", ""))
        if query.strip():
            msg = f"No sessions match “{query.strip()}”"
            hint = (
                "Keep typing · Esc clears filter"
                if a_state.get("filter_mode")
                else "Esc clears filter"
            )
        elif a_scope_active(a_state):
            msg = "No sessions match this filter"
            hint = "Esc / picker clears scope"
        else:
            msg = "No sessions"
            hint = "Adjust the filter"
        row(None, left_right([("  ", {}), (msg, seg(th["soft"]))], [], lw, 0))
        row(None, left_right([("  ", {}), (hint, seg(th["dim"]))], [], lw, 0))
        return body, anchors

    for gi, grp in enumerate(groups):
        if gi > 0:
            blank()
        gid = grp["id"]
        owner = f"h:{gid}"
        hi = sel == owner
        start_line = len(body)
        row(
            owner,
            header_segs(grp, hi),
            th["sel_bg"] if hi else bg,
            th["sel_title"] if hi else fg,
        )
        if grp["collapsed"]:
            if grp["kind"] == "normal":
                stats_row(grp)
        elif grp["kind"] == "smart":
            if grp["visible"]:
                blank()
                for pos, key in enumerate(grp["visible"]):
                    if pos > 0:
                        blank()
                    session_block(key)
            if grp.get("has_show_more"):
                show_more_row(grp)
        elif grp.get("style") == "split":
            row(None, [("  ", {}), ("│", seg(th["line"]))])
            for pos, key in enumerate(grp["sessions"]):
                mode = "last" if pos == len(grp["sessions"]) - 1 else "first"
                session_block(key, mode)
        else:
            blank()
            for pos, key in enumerate(grp["sessions"]):
                if pos > 0:
                    blank()
                session_block(key)
        anchors.append(
            {
                "id": gid,
                "label": grp["label"],
                "count": len(grp["sessions"]),
                "start_line": start_line,
                "end_line": len(body),
                "first_row_idx": start_line,
                "collapsed": grp["collapsed"],
                "status_dot": grp["status_dot"],
                "header_owner": owner,
            }
        )
    return body, anchors


def build_body_a(w: int, a_state: dict | None = None) -> list:
    return build_body_a_view(w, a_state)[0]


def build_body_b(w: int, selected: int) -> list:
    th = THEMES[1]
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    body = []

    def row(owner, segs, base_bg=None, base_fg=None):
        body.append((owner, segs, base_bg or bg, base_fg or fg))

    def choose_meta(prefix_w, variants, time_w):
        for variant in variants:
            if prefix_w + segs_width(variant) + g + time_w <= lw:
                return variant
        return variants[-1]

    def rail_blank(_owner):
        row(None, [("  ", {}), ("│", seg(th["rail"]))])

    def frame_header(_owner, label):
        lead = "  ┌─ "
        fill = max(0, lw - display_width(lead) - display_width(label) - 1)
        row(
            None,
            [
                ("  ", {}),
                ("┌─ ", seg(th["rail"])),
                (label, seg(th["soft"])),
                (" ", {}),
                ("─" * fill, seg(th["rule"])),
            ],
        )

    def session_b(i: int, mode: str):
        s = SESSIONS[i]
        hi = i == selected
        base_bg = th["sel_bg"] if hi else bg
        base_fg = th["sel_title"] if hi else fg
        if mode == "normal":
            if hi:
                tprefix = [("  ", {}), ("◆ ", seg(th["accent"]))]
                mprefix = [("  ", {}), ("│", seg(th["accent"])), (" ", {})]
                title_fg = th["sel_title"]
                proj_fg = th["sel_soft"]
                agent_fg = th["sel_soft"]
                turns_fg = th["sel_muted"]
                time_fg = th["sel_time"]
            else:
                tprefix = [("  ", {}), ("│", seg(th["rail"])), (" ", {})]
                mprefix = [("  ", {}), ("│", seg(th["rail"])), (" ", {})]
                title_fg = th["title"]
                proj_fg = th["soft"]
                agent_fg = th["meta_agent"]
                turns_fg = th["muted"]
                time_fg = th["time"]
            title_segs = tprefix + [(s["title"], seg(title_fg, bold=hi))]
            turns_text = f"↻{s['turns']}"
            variants = [
                [
                    (s["project"].ljust(10), seg(proj_fg)),
                    (s["agent"].ljust(15), seg(agent_fg)),
                    (turns_text, seg(turns_fg)),
                ],
                [
                    (s["project"] + " ", seg(proj_fg)),
                    (s["agent"] + " ", seg(agent_fg)),
                    (turns_text, seg(turns_fg)),
                ],
                [(s["agent"] + " ", seg(agent_fg)), (turns_text, seg(turns_fg))],
            ]
            meta_parts = choose_meta(segs_width(mprefix), variants, display_width(s["time"]))
            meta_left = mprefix + meta_parts
            meta_segs = left_right(meta_left, [(s["time"], seg(time_fg))], lw, g)
            row(i, title_segs, base_bg, base_fg)
            row(i, meta_segs, base_bg, base_fg)
            return

        glyph = "├─ " if mode == "split_first" else "└─ "
        tree_fg = th["accent"] if hi else th["rail"]
        tprefix = [("  ", {}), ("│", seg(tree_fg)), ("   ", {}), (glyph, seg(tree_fg))]
        if mode == "split_first":
            mprefix = [
                ("  ", {}),
                ("│", seg(tree_fg)),
                ("   ", {}),
                ("│", seg(tree_fg)),
                ("  ", {}),
            ]
        else:
            mprefix = [("  ", {}), ("│", seg(tree_fg)), ("      ", {})]
        title_fg = th["sel_title"] if hi else th["title"]
        agent_fg = th["sel_soft"] if hi else th["meta_agent"]
        turns_fg = th["sel_muted"] if hi else th["muted"]
        time_fg = th["sel_time"] if hi else th["time"]
        title_segs = tprefix + [(s["title"], seg(title_fg, bold=hi))]
        turns_text = f"↻{s['turns']}"
        variants = [
            [(s["agent"].ljust(19), seg(agent_fg)), (turns_text, seg(turns_fg))],
            [(s["agent"] + "  ", seg(agent_fg)), (turns_text, seg(turns_fg))],
        ]
        meta_parts = choose_meta(segs_width(mprefix), variants, display_width(s["time"]))
        meta_left = mprefix + meta_parts
        meta_segs = left_right(meta_left, [(s["time"], seg(time_fg))], lw, g)
        row(i, title_segs, base_bg, base_fg)
        row(i, meta_segs, base_bg, base_fg)

    frame_header(0, "Pinned")
    rail_blank(0)
    session_b(0, "normal")

    rail_blank(1)
    row(
        None,
        [
            ("  ", {}),
            ("│", seg(th["rail"])),
            (" ", {}),
            ("▾ ", seg(th["muted"])),
            ("Split view", seg(th["soft"])),
            (" · Codes", seg(th["muted"])),
        ],
    )
    session_b(1, "split_first")
    session_b(2, "split_last")

    rail_blank(3)
    frame_header(3, "Today")
    rail_blank(3)
    session_b(3, "normal")
    for i in range(4, 8):
        rail_blank(i)
        session_b(i, "normal")
    return body


def build_body_c(w: int, selected: int) -> list:
    th = THEMES[2]
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    body = []

    def row(owner, segs, base_bg=None, base_fg=None):
        body.append((owner, segs, base_bg or bg, base_fg or fg))

    def blank(_owner):
        row(None, [])

    def group_header(_owner, label, suffix=""):
        segs = [("  ", {}), ("▾ ", seg(th["accent_dim"])), (label, seg(th["soft"]))]
        if suffix:
            segs.append((suffix, seg(th["muted"])))
        row(None, segs)

    def session_c(i: int, mode: str):
        s = SESSIONS[i]
        hi = i == selected
        base_bg = th["sel_bg"] if hi else bg
        base_fg = th["sel_title"] if hi else fg
        title_fg = th["sel_title"] if hi else th["title"]
        time_fg = th["sel_time"] if hi else th["time"]
        if mode == "normal":
            if hi:
                tprefix = [("  ", {}), ("● ", seg(th["sel_accent"]))]
            else:
                tprefix = [("    ", {})]
            mprefix = [("    ", {})]
            proj_fg = th["sel_soft"] if hi else th["soft"]
            agent_fg = th["agent_dark"].get(s["agent"], th["sel_soft"]) if hi else th["agent"].get(s["agent"], th["soft"])
            turns_fg = th["sel_muted"] if hi else th["muted"]
            turns_text = f"↻{s['turns']}"
            variants = [
                [
                    (s["project"].ljust(8), seg(proj_fg)),
                    (s["agent"].ljust(14), seg(agent_fg)),
                    (turns_text, seg(turns_fg)),
                ],
                [
                    (s["project"] + " ", seg(proj_fg)),
                    (s["agent"] + " ", seg(agent_fg)),
                    (turns_text, seg(turns_fg)),
                ],
                [(s["agent"] + " ", seg(agent_fg)), (turns_text, seg(turns_fg))],
            ]
            meta_parts = variants[-1]
            for variant in variants:
                if segs_width(mprefix) + segs_width(variant) <= lw:
                    meta_parts = variant
                    break
            meta_left = mprefix + meta_parts
        else:
            glyph = "├" if mode == "split_first" else "└"
            glyph_fg = th["sel_accent"] if hi else th["line"]
            tprefix = [("    ", {}), (glyph, seg(glyph_fg)), (" ", {})]
            if mode == "split_first":
                mprefix = [("    ", {}), ("│", seg(glyph_fg)), (" ", {})]
            else:
                mprefix = [("      ", {})]
            agent_fg = th["agent_dark"].get(s["agent"], th["sel_soft"]) if hi else th["agent"].get(s["agent"], th["soft"])
            turns_fg = th["sel_muted"] if hi else th["muted"]
            turns_text = f"↻{s['turns']}"
            variants = [
                [(s["agent"].ljust(5), seg(agent_fg)), (turns_text, seg(turns_fg))],
                [(s["agent"] + "  ", seg(agent_fg)), (turns_text, seg(turns_fg))],
            ]
            meta_parts = variants[-1]
            for variant in variants:
                if segs_width(mprefix) + segs_width(variant) <= lw:
                    meta_parts = variant
                    break
            meta_left = mprefix + meta_parts
        title_segs = left_right(
            tprefix + [(s["title"], seg(title_fg, bold=hi))],
            [(s["time"], seg(time_fg))],
            lw,
            gap_for(lw),
        )
        row(i, title_segs, base_bg, base_fg)
        row(i, meta_left, base_bg, base_fg)

    group_header(0, "Pinned")
    session_c(0, "normal")
    group_header(1, "Split view", " · Codes")
    session_c(1, "split_first")
    session_c(2, "split_last")
    blank(3)
    group_header(3, "Today")
    session_c(3, "normal")
    for i in range(4, 8):
        session_c(i, "normal")
    return body


def build_body_d(w: int, selected: int) -> list:
    th = THEMES[3]
    bg = th["bg"]
    fg = th["fg"]
    lw = max(4, w - 2)
    g = gap_for(lw)
    body = []
    projects = th["projects"]

    def row(owner, segs, base_bg=None, base_fg=None):
        body.append((owner, segs, base_bg or bg, base_fg or fg))

    def blank(_owner):
        row(None, [])

    def rule_header(_owner, label):
        lead_w = 5  # "  ── "
        fill = max(0, lw - lead_w - display_width(label) - 1)
        row(
            None,
            [
                ("  ", {}),
                ("── ", seg(th["line"])),
                (label, seg(th["muted"], bold=True)),
                (" ", {}),
                ("─" * fill, seg(th["rule"])),
            ],
        )

    def meta_segments(agent: str, turns: int, hi: bool):
        agent_fg = th["sel_soft"] if hi else th["soft"]
        sep_fg = th["sel_muted"] if hi else th["muted"]
        turns_fg = th["sel_muted"] if hi else th["muted"]
        return [
            (agent, seg(agent_fg)),
            (" · ", seg(sep_fg)),
            (f"↻{turns}", seg(turns_fg)),
        ]

    def session_d(i: int, mode: str):
        s = SESSIONS[i]
        hi = i == selected
        base_bg = th["sel_bg"] if hi else bg
        base_fg = th["sel_title"] if hi else fg
        proj_fg = projects.get(s["project"], th["soft"])
        title_fg = th["sel_title"] if hi else th["title"]
        time_fg = th["sel_time"] if hi else th["time"]
        if mode == "normal":
            if hi:
                p_left = [("▎", seg(th["accent"])), (" ", {}), (s["project"], seg(proj_fg))]
                time_text = TIME_LONG[i]
            else:
                p_left = [("  ", {}), (s["project"], seg(proj_fg))]
                time_text = TIME_LONG[i]
            p_segs = left_right(p_left, [(time_text, seg(time_fg))], lw, g)
            if hi:
                tprefix = [("▎", seg(th["accent"])), (" ", {})]
                mprefix = [("▎", seg(th["accent"])), (" ", {}), ("● ", seg(th["accent"]))]
            else:
                tprefix = [("  ", {})]
                mprefix = [("  ", {})]
            title_segs = tprefix + [(s["title"], seg(title_fg, bold=hi))]
            meta_segs = mprefix + meta_segments(s["agent"], s["turns"], hi)
            row(i, p_segs, base_bg, base_fg)
            row(i, title_segs, base_bg, base_fg)
            row(i, meta_segs, base_bg, base_fg)
            return

        glyph = "├" if mode == "split_first" else "└"
        glyph_fg = th["accent"] if hi else th["line"]
        if hi:
            tprefix = [
                ("▎", seg(th["accent"])),
                (" ", {}),
                (glyph, seg(glyph_fg)),
                ("─ ", seg(glyph_fg)),
            ]
            if mode == "split_first":
                mprefix = [
                    ("▎", seg(th["accent"])),
                    (" ", {}),
                    ("│", seg(th["accent_dim"])),
                    ("  ", {}),
                ]
            else:
                mprefix = [("▎", seg(th["accent"])), ("    ", {})]
        else:
            tprefix = [("  ", {}), (glyph, seg(glyph_fg)), ("─ ", seg(glyph_fg))]
            if mode == "split_first":
                mprefix = [("  ", {}), ("│", seg(glyph_fg)), ("  ", {})]
            else:
                mprefix = [("     ", {})]
        title_segs = left_right(
            tprefix + [(s["title"], seg(title_fg, bold=hi))],
            [(s["time"], seg(time_fg))],
            lw,
            g,
        )
        meta_segs = mprefix + meta_segments(s["agent"], s["turns"], hi)
        row(i, title_segs, base_bg, base_fg)
        row(i, meta_segs, base_bg, base_fg)

    rule_header(0, "PINNED")
    blank(0)
    session_d(0, "normal")

    blank(1)
    row(
        None,
        left_right(
            [
                ("  ", {}),
                ("Codes", seg(projects["Codes"])),
                (" / Split view", seg(th["muted"])),
            ],
            [("2", seg(th["muted"]))],
            lw,
            g,
        ),
    )
    session_d(1, "split_first")
    session_d(2, "split_last")

    blank(3)
    rule_header(3, "TODAY")
    blank(3)
    session_d(3, "normal")
    for i in range(4, 8):
        blank(i)
        session_d(i, "normal")
    return body


def build_body(design: int, w: int, selected: int, a_state: dict | None = None) -> list:
    if design == 0:
        return build_body_a(w, a_state)
    if design == 1:
        return build_body_b(w, selected)
    if design == 2:
        return build_body_c(w, selected)
    return build_body_d(w, selected)


# ---------------------------------------------------------------------------
# Right quiet panel and footer
# ---------------------------------------------------------------------------


def build_right_panel(
    th: dict, design: int, w: int, h: int, a_state: dict | None = None
) -> list:
    bg = th["bg"]
    fg = th["fg"]
    inner = max(8, w - 4)
    items: list[tuple] = []

    def add(segs, owner=None, required: bool = True):
        items.append((owner, segs, required))

    add([])
    add([("  ", {}), ("CORRAL · SIDEBAR DEMO", seg(th["dim"]))])
    add([("  ", {}), ("仅演示 · 不创建真实会话", seg(th["muted"]))])
    add([])
    for i, t in enumerate(THEMES):
        owner = {"type": "design_select", "index": i}
        if i == design:
            segs = [
                ("  ", {}),
                ("▸ ", seg(th["accent"])),
                (t["key"], seg(th["accent"], bold=True)),
                ("   ", {}),
                (t["name"], seg(th["title"], bold=True)),
            ]
        else:
            segs = [
                ("    ", {}),
                (t["key"], seg(th["dim"])),
                ("   ", {}),
                (t["name"], seg(th["muted"])),
            ]
        add(segs, owner)
    add([])
    add([("  ", {}), ("─" * min(14, inner), seg(th["rule"]))], required=False)
    add(
        [("  ", {}), (truncate(th["desc"], inner), seg(th["muted"]))],
        required=False,
    )

    if design == 0:
        a_state = a_state or default_a_state()
        add([])
        add([("  ", {}), ("A · 交互", seg(th["accent"], bold=True))])
        mode = a_mode(a_state)
        mode_label = {
            "smart": "Smart · 按工作域",
            "smart_scoped": "范围筛选 · 全部展开",
            "search": "搜索中 · Smart 暂停",
            "normal": "普通视图 · Smart 关",
        }[mode]
        add(
            [
                ("  ", {}),
                ("模式：", seg(th["muted"])),
                (mode_label, seg(th["title"])),
            ]
        )
        key_w = 15

        def control(key: str, text, key_fg: str | None = None):
            pad = max(1, key_w - display_width(key))
            segs = [("  ", {}), (key, seg(key_fg or th["accent"])), (" " * pad, {})]
            if isinstance(text, list):
                segs.extend(text)
            else:
                segs.append((text, seg(th["muted"])))
            add(segs)

        smart = a_state.get("smart", True)
        control(
            "S",
            [
                ("Smart：", seg(th["muted"])),
                ("开" if smart else "关", seg(th["accent"] if smart else th["dim"])),
            ],
        )
        control("/", "筛选 · Esc 清除")
        control("Agent / Project", "点击筛选")
        control("Enter", "折叠 · 更多/收起")
        control("↑↓ / ←→", "选择 · 切换设计")
        control("滚轮 / 点击", "滚动 · 选中会话")
        control("New session", "仅演示提示")
        control("点击设计", "切换右侧 A–D")
        control("q", "退出")
    else:
        add([])
        add([("  ", {}), (f"{th['key']} · 预览", seg(th["accent"], bold=True))])
        key_w = 10

        def control(key: str, text):
            pad = max(1, key_w - display_width(key))
            add(
                [
                    ("  ", {}),
                    (key, seg(th["accent"])),
                    (" " * pad, {}),
                    (text, seg(th["muted"])),
                ]
            )

        control("↑↓", "选择会话")
        control("点击行", "选中会话")
        control("滚轮", "滚动列表")
        control("←→", "切换设计")
        control("完整交互", "见 A 设计")

    while len(items) > h:
        drop = None
        for idx in range(len(items) - 1, -1, -1):
            if not items[idx][2]:
                drop = idx
                break
        if drop is None:
            break
        items.pop(drop)
    out = []
    for r in range(h):
        if r < len(items):
            owner, segs, _ = items[r]
            out.append((owner, segs, bg, fg))
        else:
            out.append((None, [], bg, fg))
    return out


def _hint_segments(items, th: dict):
    segs = []
    for idx, (key, label) in enumerate(items):
        if idx:
            segs.append(("  ", {}))
        segs.append((key, seg(th["accent"])))
        if label:
            segs.append((" " + label, seg(th["muted"])))
    return segs


def build_footer_a(th: dict, cols: int, a_state: dict | None = None) -> list:
    fw = max(1, cols - 1)
    a_state = a_state or default_a_state()
    left = [
        (" ", {}),
        ("A", seg(th["accent"], bold=True)),
        (" ", {}),
        ("极简精致", seg(th["soft"])),
    ]
    if a_state.get("filter_mode"):
        tiers = [
            [("键入", "筛选"), ("Enter", "应用"), ("Esc", "清除"), ("⌫", "删除"), ("Ctrl-C", "退出")],
            [("键入", "筛选"), ("Enter", "应用"), ("Esc", "清除"), ("Ctrl-C", "退出")],
            [("Enter", "应用"), ("Esc", "清除"), ("⌫", "删除")],
            [("Enter", "应用"), ("Esc", "清除")],
            [("Esc", "退出")],
        ]
    elif a_state.get("filter"):
        tiers = [
            [("Esc", "清除筛选"), ("Enter", "折叠"), ("S", "Smart"), ("/", "改写"), ("←→", "设计"), ("q", "退出")],
            [("Esc", "清除"), ("Enter", "折叠"), ("S", "Smart"), ("/", "改写"), ("q", "退出")],
            [("Esc", "清除"), ("Enter", "折叠"), ("/", "筛选"), ("q", "退出")],
            [("Esc", "清除"), ("q", "退出")],
            [("Esc", "清除")],
        ]
    else:
        tiers = [
            [("Enter", "折叠"), ("S", "Smart"), ("/", "筛选"), ("↑↓", "选择"), ("←→", "设计"), ("q", "退出")],
            [("Enter", "折叠"), ("S", "Smart"), ("/", "筛选"), ("↑↓", "选择"), ("q", "退出")],
            [("Enter", "折叠"), ("S", "Smart"), ("/", "筛选"), ("q", "退出")],
            [("S", "Smart"), ("/", "筛选"), ("q", "退出")],
            [("/", "筛选"), ("q", "退出")],
            [("q", "退出")],
        ]
    lw = segs_width(left)
    for items in tiers:
        right = _hint_segments(items, th)
        if lw + 2 + segs_width(right) <= fw:
            return left_right(left, right, fw, 2)
    for items in tiers:
        right = _hint_segments(items, th)
        if segs_width(right) <= fw:
            return left_right(right, [], fw, 0)
        clipped = clip_segments(right, fw)
        if clipped and segs_width(clipped) >= fw - 2:
            return left_right(clipped, [], fw, 0)
    return clip_segments(left, fw)


def build_footer(th: dict, design: int, cols: int, a_state: dict | None = None) -> list:
    if design == 0:
        return build_footer_a(th, cols, a_state)
    fw = max(1, cols - 1)
    left = [(" ", {}), (th["key"], seg(th["accent"], bold=True)), (" ", {}), (th["name"], seg(th["soft"]))]
    tiers = [
        [("←/→", "切换设计"), ("↑/↓", "选择会话"), ("A–D / 1–4", "直达"), ("q", "退出")],
        [("←→", "切换设计"), ("↑↓", "选择会话"), ("A–D/1–4", "直达"), ("q", "退出")],
        [("←→/A–D", "切换"), ("↑↓", "选择"), ("1–4", "直达"), ("q", "退出")],
        [("←→/A–D", "切换"), ("↑↓", "选择"), ("q", "退出")],
        [("←→", "切换"), ("↑↓", "选择"), ("q", "退出")],
        [("←→", ""), ("↑↓", ""), ("q", "")],
    ]
    lw = segs_width(left)
    for items in tiers:
        right = _hint_segments(items, th)
        if lw + 2 + segs_width(right) <= fw:
            return left_right(left, right, fw, 2)
    for items in tiers:
        right = _hint_segments(items, th)
        if segs_width(right) <= fw:
            return left_right(right, [], fw, 0)
        clipped = clip_segments(right, fw)
        if clipped and segs_width(clipped) >= fw - 2:
            return left_right(clipped, [], fw, 0)
    return clip_segments(left, fw)


# ---------------------------------------------------------------------------
# Scrolling, sticky headers, modal overlays and frame composition
# ---------------------------------------------------------------------------


def compute_sticky_sections(
    anchors: list[dict], scroll_top: int, total_view_h: int
) -> tuple[list[int], list[int]]:
    if len(anchors) < 2 or total_view_h < 12:
        return [], []
    min_body = max(total_view_h // 2, 6)
    budget = total_view_h - min_body
    if budget == 0:
        return [], []
    max_top = min(3, budget)
    max_bot = min(3, budget)
    top = [i for i, sec in enumerate(anchors) if sec["end_line"] <= scroll_top]
    if len(top) > max_top:
        top = top[-max_top:]
    top_n = len(top)
    avail_bot = min(max_bot, budget - top_n)
    bot: list[int] = []
    if avail_bot > 0:
        bot_n = 0
        for _ in range(avail_bot + 1):
            body_h = max(0, total_view_h - top_n - bot_n)
            vis_end = scroll_top + body_h
            nxt = [
                i
                for i, sec in enumerate(anchors)
                if i not in top and sec["start_line"] >= vis_end
            ][:avail_bot]
            bot = nxt
            if len(nxt) == bot_n:
                break
            bot_n = len(nxt)
    return top, bot


def layout_a_viewport(
    body: list,
    anchors: list[dict],
    scroll: int,
    follow: bool,
    selected_key,
    view_h: int,
) -> tuple[int, list[int], list[int], list, int]:
    if view_h <= 0:
        return 0, [], [], [], 0
    total = len(body)
    scroll = max(0, scroll)
    for _ in range(5):
        top, bot = compute_sticky_sections(anchors, scroll, view_h)
        inner = max(0, view_h - len(top) - len(bot))
        max_scroll = max(0, total - inner)
        new_scroll = max(0, min(scroll, max_scroll))
        if follow and selected_key is not None:
            idxs = [i for i, r in enumerate(body) if r[0] == selected_key]
            if idxs:
                start, end = idxs[0], idxs[-1]
                if end - start + 1 > inner:
                    new_scroll = end - inner + 1
                elif start < new_scroll:
                    new_scroll = start
                elif end >= new_scroll + inner:
                    new_scroll = end - inner + 1
                new_scroll = max(0, min(new_scroll, max_scroll))
        if new_scroll == scroll:
            break
        scroll = new_scroll
    top, bot = compute_sticky_sections(anchors, scroll, view_h)
    inner = max(0, view_h - len(top) - len(bot))
    max_scroll = max(0, total - inner)
    scroll = max(0, min(scroll, max_scroll))
    top, bot = compute_sticky_sections(anchors, scroll, view_h)
    inner = max(0, view_h - len(top) - len(bot))
    max_scroll = max(0, total - inner)
    visible = body[scroll : scroll + inner]
    return scroll, top, bot, visible, max_scroll


def adjust_bcd_scroll(
    prev: int, body: list, owner, height: int, follow: bool
) -> int:
    if height <= 0 or not body:
        return 0
    max_scroll = max(0, len(body) - height)
    scroll = max(0, min(prev, max_scroll))
    if not follow or owner is None:
        return scroll
    idxs = [i for i, r in enumerate(body) if r[0] == owner]
    if not idxs:
        return scroll
    start, end = idxs[0], idxs[-1]
    if end - start + 1 > height:
        scroll = end - height + 1
    elif start < scroll:
        scroll = start
    elif end >= scroll + height:
        scroll = end - height + 1
    return max(0, min(scroll, max_scroll))


def adjust_scroll(prev: int, body: list, selected: int, height: int) -> int:
    return adjust_bcd_scroll(prev, body, selected, height, True)


def owner_to_action(owner):
    if isinstance(owner, dict):
        return owner
    if isinstance(owner, int) and not isinstance(owner, bool):
        return {"type": "select_session_bcd", "index": owner}
    if isinstance(owner, str):
        if owner.startswith("s:"):
            return {"type": "select_session", "key": owner[2:]}
        if owner.startswith("h:"):
            return {"type": "toggle_header", "id": owner[2:]}
        if owner.startswith("m:"):
            return {"type": "toggle_show_more", "id": owner[2:]}
    return None


def a_sticky_row(th: dict, anchor: dict, w: int) -> tuple:
    lw = max(4, w - 2)
    g = gap_for(lw)
    glyph = "▸ " if anchor["collapsed"] else "▾ "
    label = anchor["label"]
    count_text = str(anchor["count"])
    left = [
        ("  ", {}),
        (glyph, seg(th["muted"])),
        (label, seg(th["soft"], bold=True)),
    ]
    right: list = []
    dot_status = anchor["status_dot"]
    if dot_status:
        right.append(("●", seg(a_status_color(th, dot_status))))
        right.append((" ", {}))
    right.append((count_text, seg(th["muted"])))
    fill = max(0, lw - segs_width(left) - segs_width(right) - g - 1)
    if fill > 0:
        left.append((" ", {}))
        left.append(("─" * fill, seg(th["rule"])))
    segs = left_right(left, right, lw, g)
    action = {
        "type": "sticky_jump",
        "line": anchor["start_line"],
        "sel_key": anchor["header_owner"],
    }
    sticky_bg = th.get("chrome_bg", th["bg"])
    return (action, segs, sticky_bg, th["fg"])


def picker_options(kind: str) -> list[tuple[str, str | None]]:
    if kind == "agent":
        return [("All agents", None)] + [(name, name) for name in A_AGENTS]
    return [("All projects", None)] + [(name, name) for name in A_PROJECTS]


def build_modal_rows(
    th: dict, w: int, a_state: dict | None, modal: dict, content_h: int
) -> list:
    if content_h <= 0:
        return []
    panel_bg = th.get("surface", th["footer_bg"])
    border_fg = th["rule"]
    fg = th["fg"]
    card_w = max(8, w - 2)
    inner_w = max(4, card_w - 2)
    rows: list = []

    def wrap_border(owner, segs, base_bg=None):
        bg_c = base_bg or panel_bg
        clipped = clip_segments(segs, inner_w)
        pad = max(0, inner_w - segs_width(clipped))
        full = (
            [(" ", {})]
            + [("│", seg(border_fg, bg=panel_bg))]
            + clipped
            + [(" " * pad, seg(fg, bg=bg_c))]
            + [("│", seg(border_fg, bg=panel_bg))]
        )
        rows.append((owner, full, bg_c, fg))

    def top_border(title: str):
        label = f" {title} "
        clipped = truncate(label, max(1, inner_w - 2))
        fill = max(0, inner_w - 1 - display_width(clipped))
        line = [
            (" ", {}),
            ("╭─", seg(border_fg, bg=th["bg"])),
            (clipped, seg(th["accent"], bold=True, bg=th["bg"])),
            ("─" * fill + "╮", seg(border_fg, bg=th["bg"])),
        ]
        rows.append((None, line, th["bg"], fg))

    def bot_border(hint: str = ""):
        if hint and display_width(hint) + 4 <= inner_w:
            label = f" {hint} "
            fill = max(0, inner_w - 1 - display_width(label))
            line = [
                (" ", {}),
                ("╰─", seg(border_fg, bg=th["bg"])),
                (label, seg(th["muted"], bg=th["bg"])),
                ("─" * fill + "╯", seg(border_fg, bg=th["bg"])),
            ]
        else:
            line = [(" ", {}), ("╰" + "─" * inner_w + "╯", seg(border_fg, bg=th["bg"]))]
        rows.append((None, line, th["bg"], fg))

    if modal.get("type") == "notice":
        top_border("新建会话 · 仅演示")
        max_lines = max(1, content_h - 3)
        message = "仅演示：不会创建真实会话或工作区。当前会话与数据保持不变。"
        lines = wrap_display(message, max(6, inner_w - 4))[:max_lines]
        for line in lines:
            wrap_border(None, [("  ", {}), (line, seg(th["soft"], bg=panel_bg))])
        if len(rows) < content_h - 1:
            close_segs = left_right(
                [("  ", {}), ("关闭", seg(th["sel_title"], bold=True, bg=th["sel_bg"]))],
                [("Enter / Esc ", seg(th["sel_muted"], bg=th["sel_bg"]))],
                inner_w,
                1,
            )
            wrap_border({"type": "modal_close"}, close_segs, th["sel_bg"])
        if len(rows) < content_h:
            bot_border()
        return rows[:content_h]

    kind = modal.get("kind", "agent")
    options = picker_options(kind)
    cursor = max(0, min(int(modal.get("cursor", 0)), len(options) - 1))
    current = a_state.get(kind) if a_state else None
    title = "Agent 筛选" if kind == "agent" else "Project 筛选"
    top_border(title)
    max_opts = max(1, content_h - 2)
    if len(options) <= max_opts:
        start, end = 0, len(options)
    else:
        start = max(0, cursor - max_opts // 2)
        start = min(start, len(options) - max_opts)
        end = start + max_opts
    for idx in range(start, end):
        label, value = options[idx]
        is_cursor = idx == cursor
        is_current = value == current
        rbg = th["sel_bg"] if is_cursor else panel_bg
        bar = [("▎", seg(th["accent"], bg=rbg)), (" ", seg(fg, bg=rbg))] if is_cursor else [("  ", seg(fg, bg=rbg))]
        left = bar + [
            (label, seg(th["sel_title"] if is_cursor else th["soft"], bold=is_cursor, bg=rbg))
        ]
        right = [("✓ ", seg(th["sel_accent"] if is_cursor else th["accent"], bg=rbg))] if is_current else []
        segs = left_right(left, right, inner_w, 1)
        wrap_border({"type": "modal_pick", "index": idx}, segs, rbg)
    if len(rows) < content_h:
        bot_border("↑↓ · Enter · Esc")
    return rows[:content_h]


def _ensure_demo_workspace(state: dict) -> dict:
    ws = state.get("workspace")
    if not isinstance(ws, dict):
        ws = workspace.default_workspace_state()
        state["workspace"] = ws
    return ws


def build_workspace_ctx(state: dict) -> dict:
    ws = _ensure_demo_workspace(state)
    return {
        "th": THEMES[0],
        "seg": seg,
        "tag": tag,
        "display_width": display_width,
        "segs_width": segs_width,
        "truncate": truncate,
        "wrap_display": wrap_display,
        "left_right": left_right,
        "clip_segments": clip_segments,
        "sessions": A_BY_KEY,
        "status_keys": A_STATUS_KEYS,
        "a_status_color": a_status_color,
        "split_keys": A_SPLIT,
        "sidebar_hidden": bool(ws.get("sidebar_hidden")),
        "smart": bool((state.get("a") or {}).get("smart", True)),
        "modal": state.get("modal"),
    }


def _drop_leading_cols(segs, drop_w: int, pad_bg: str, pad_fg: str):
    """Drop the first `drop_w` display columns from segments, keeping wide chars aligned."""
    if drop_w <= 0:
        return list(segs)
    skipped = 0
    out = []
    started = False
    for text, st in segs:
        if started:
            out.append((text, st))
            continue
        w = display_width(text)
        if skipped + w <= drop_w:
            skipped += w
            continue
        rem = ""
        for ch in text:
            cw = char_width(ch)
            if not started:
                if skipped + cw <= drop_w:
                    skipped += cw
                    continue
                if skipped < drop_w and cw == 2:
                    # Half-cut wide char: emit 1 space to stay column-aligned.
                    skipped = drop_w
                    out.append((" ", {"fg": pad_fg, "bg": pad_bg}))
                    started = True
                    continue
                started = True
            rem += ch
        if rem:
            out.append((rem, st))
    return out


def _trim_cols_no_ellipsis(segs, max_w: int, pad_bg: str, pad_fg: str):
    """Trim segments to at most `max_w` display columns without emitting '…'."""
    if max_w <= 0:
        return []
    out = []
    used = 0
    for text, st in segs:
        w = display_width(text)
        if used + w <= max_w:
            out.append((text, st))
            used += w
            continue
        piece = ""
        for ch in text:
            cw = char_width(ch)
            if used + cw > max_w:
                if used < max_w and cw == 2:
                    out.append((piece, st)) if piece else None
                    out.append((" ", {"fg": pad_fg, "bg": pad_bg}))
                    used = max_w
                break
            piece += ch
            used += cw
        if piece and used <= max_w:
            out.append((piece, st))
        break
    return out


def _pad_segs_exact(segs, target_w: int, bg: str, fg: str):
    clipped = _trim_cols_no_ellipsis(segs, target_w, bg, fg)
    pad = max(0, target_w - segs_width(clipped))
    if pad > 0:
        return list(clipped) + [(" " * pad, {"fg": fg, "bg": bg})]
    return list(clipped)


def _splice_modal_row(base_segs, base_bg: str, base_fg: str, modal_segs, modal_bg: str, modal_fg: str, x0: int, mw: int, cols: int, th: dict):
    left = _pad_segs_exact(base_segs, x0, base_bg, base_fg) if x0 > 0 else []
    mid = _pad_segs_exact(modal_segs, mw, modal_bg, modal_fg)
    right_w = max(0, cols - x0 - mw)
    right_raw = _drop_leading_cols(base_segs, x0 + mw, base_bg, base_fg)
    right = _pad_segs_exact(right_raw, right_w, base_bg, base_fg) if right_w > 0 else []
    # Strip hit tags from background left/right so underlying clicks cannot leak.
    def strip_hit(items):
        return [(t, {k: v for k, v in s.items() if k != "hit"}) for t, s in items]
    return strip_hit(left), mid, strip_hit(right)


def compose_frame(cols: int, rows: int, state: dict) -> tuple[list[str], list[dict], dict]:
    cols = max(1, int(cols))
    rows = max(1, int(rows))
    design = state.get("design", 0)
    th = THEMES[design]
    wide = cols >= WIDE_MIN_COLS
    content_h = rows - 1
    a_state = state.get("a")
    if design == 0 and a_state is None:
        a_state = default_a_state()
        state["a"] = a_state
    ws = _ensure_demo_workspace(state) if design == 0 else None
    sidebar_hidden = bool(design == 0 and wide and ws.get("sidebar_hidden"))
    if sidebar_hidden:
        sidebar_w = 0
        right_w = cols
    elif wide:
        sidebar_w = SIDEBAR_WIDTH
        right_w = cols - SIDEBAR_WIDTH - 1
    else:
        sidebar_w = cols
        right_w = 0

    if sidebar_w > 0:
        top = build_top(design, sidebar_w, a_state)
        top_used = top
        if content_h - len(top) < 4:
            compact = [r for r in top if segs_width(r[1]) > 0]
            if compact and len(compact) < len(top):
                top_used = compact
        if content_h - len(top_used) < 2 and top_used:
            while top_used and content_h - len(top_used) < 2:
                top_used = top_used[:-1]
        avail = max(0, content_h - len(top_used))

        max_scroll = 0
        if design == 0:
            body, anchors = build_body_a_view(sidebar_w, a_state)
            selected_key = a_state.get("sel")
            scroll, top_idxs, bot_idxs, visible_body, max_scroll = layout_a_viewport(
                body,
                anchors,
                state["scroll"][design],
                state["follow"][design],
                selected_key,
                avail,
            )
            state["scroll"][design] = scroll
            body_rows: list = []
            for sec_idx in top_idxs:
                body_rows.append(a_sticky_row(th, anchors[sec_idx], sidebar_w))
            body_rows.extend(visible_body)
            for sec_idx in bot_idxs:
                body_rows.append(a_sticky_row(th, anchors[sec_idx], sidebar_w))
        else:
            body = build_body(design, sidebar_w, state.get("selected", 0), None)
            scroll = adjust_bcd_scroll(
                state["scroll"][design],
                body,
                state.get("selected", 0),
                avail,
                state["follow"][design],
            )
            state["scroll"][design] = scroll
            max_scroll = max(0, len(body) - avail)
            body_rows = body[scroll : scroll + avail] if avail > 0 else []
        state["follow"][design] = False

        sidebar_rows = list(top_used) + list(body_rows)
        while len(sidebar_rows) < content_h:
            sidebar_rows.append((None, [], th["bg"], th["fg"]))
        sidebar_rows = sidebar_rows[:content_h]
    else:
        top_used = []
        avail = content_h
        max_scroll = 0
        sidebar_rows = []
        state["follow"][design] = False

    modal_rect = None
    modal = state.get("modal")
    modal_type = modal.get("type") if isinstance(modal, dict) else None
    is_ws_modal = design == 0 and modal_type in ("actions", "settings", "quotas", "model")
    if modal and not is_ws_modal and content_h > 0 and sidebar_w > 0:
        overlay = build_modal_rows(
            th, sidebar_w, a_state if design == 0 else None, modal, content_h
        )
        if overlay:
            oh = len(overlay)
            y0 = max(0, min((content_h - oh) // 2, content_h - oh))
            sidebar_rows[y0 : y0 + oh] = overlay[: content_h - y0]
            modal_rect = (0, y0, sidebar_w, min(oh, content_h - y0))

    ctx = build_workspace_ctx(state) if design == 0 else None
    if wide:
        if design == 0:
            right_rows = workspace.build_workspace_rows(ctx, right_w, content_h, state)
        else:
            right_rows = build_right_panel(th, design, right_w, content_h, None)
    else:
        right_rows = None

    ws_modal_rows: list = []
    ws_modal_w = 0
    ws_modal_x0 = 0
    ws_modal_y0 = 0
    if is_ws_modal and content_h > 0:
        ws_modal_rows, ws_modal_w, ws_modal_x0 = workspace.build_workspace_modal(
            ctx, cols, content_h, state, modal
        )
        if ws_modal_rows:
            oh = len(ws_modal_rows)
            ws_modal_y0 = max(0, min((content_h - oh) // 2, content_h - oh))
            modal_rect = (ws_modal_x0, ws_modal_y0, ws_modal_w, oh)

    hits: list[dict] = []
    frame: list[str] = []

    def row_hit(owner, x0: int, y: int, width: int, *, force_layer: str | None = None):
        action = owner_to_action(owner)
        if action is None or width <= 0:
            return None
        layer = force_layer or (
            "modal" if str(action.get("type", "")).startswith("modal_") else "base"
        )
        hits.append(
            {
                "x": x0,
                "y": y,
                "w": width,
                "h": 1,
                "action": action,
                "layer": layer,
                "priority": 0,
            }
        )
        return layer

    for y in range(content_h):
        if ws_modal_rows and ws_modal_y0 <= y < ws_modal_y0 + len(ws_modal_rows):
            if sidebar_w > 0 and wide:
                _, s_segs, s_bg, s_fg = sidebar_rows[y]
                _, r_segs, r_bg, r_fg = right_rows[y]
                base_segs = (
                    _pad_segs_exact(s_segs, sidebar_w, s_bg, s_fg)
                    + [("│", {"fg": th["divider"], "bg": th["bg"]})]
                    + _pad_segs_exact(r_segs, right_w, r_bg, r_fg)
                )
                base_bg, base_fg = th["bg"], th["fg"]
            elif sidebar_w > 0:
                _, base_segs, base_bg, base_fg = sidebar_rows[y]
            else:
                _, base_segs, base_bg, base_fg = right_rows[y]
            m_owner, m_segs, m_bg, m_fg = ws_modal_rows[y - ws_modal_y0]
            left_s, mid_s, right_s = _splice_modal_row(
                base_segs, base_bg, base_fg, m_segs, m_bg, m_fg, ws_modal_x0, ws_modal_w, cols, th
            )
            row_hit(m_owner, ws_modal_x0, y, ws_modal_w, force_layer="modal")
            line = (
                render_row(left_s, ws_modal_x0, base_bg, base_fg, x0=0, y=y)
                + render_row(mid_s, ws_modal_w, m_bg, m_fg, x0=ws_modal_x0, y=y, hits=hits, layer="modal")
                + render_row(right_s, max(0, cols - ws_modal_x0 - ws_modal_w), base_bg, base_fg, x0=ws_modal_x0 + ws_modal_w, y=y)
            )
            frame.append(line)
            continue

        if sidebar_w > 0:
            owner, segs, rbg, rfg = sidebar_rows[y]
            layer = row_hit(owner, 0, y, sidebar_w) or "base"
            line = render_row(
                segs,
                sidebar_w,
                rbg,
                rfg,
                x0=0,
                y=y,
                hits=hits,
                layer=layer,
            )
            if wide:
                row_hit(right_rows[y][0], sidebar_w + 1, y, right_w)
                divider = render_row(
                    [("│", {"fg": th["divider"]})],
                    1,
                    th["bg"],
                    th["fg"],
                    x0=sidebar_w,
                    y=y,
                )
                _, r_segs, r_bg, r_fg = right_rows[y]
                right_line = render_row(
                    r_segs,
                    right_w,
                    r_bg,
                    r_fg,
                    x0=sidebar_w + 1,
                    y=y,
                    hits=hits,
                    layer="base",
                )
                line += divider + right_line
        else:
            row_hit(right_rows[y][0], 0, y, right_w)
            _, r_segs, r_bg, r_fg = right_rows[y]
            line = render_row(
                r_segs,
                right_w,
                r_bg,
                r_fg,
                x0=0,
                y=y,
                hits=hits,
                layer="base",
            )
        frame.append(line)

    if design == 0:
        footer = workspace.build_workspace_footer(ctx, cols, state)
    else:
        footer = build_footer(th, design, cols, None)
    frame.append(
        render_row(
            footer,
            cols,
            th.get("chrome_bg", th["footer_bg"]),
            th["muted"],
            x0=0,
            y=content_h,
            hits=hits,
            layer="base",
        )
    )
    while len(frame) < rows:
        frame.append(render_row([], cols, th["bg"], th["fg"]))
    frame = frame[:rows]
    layout = {
        "cols": cols,
        "rows": rows,
        "design": design,
        "wide": wide,
        "sidebar_hidden": sidebar_hidden,
        "sidebar_w": sidebar_w,
        "right_w": right_w,
        "content_h": content_h,
        "top_h": len(top_used),
        "avail": avail,
        "max_scroll": max_scroll,
        "modal_rect": modal_rect,
    }
    return frame, hits, layout


def build_frame(
    cols: int,
    rows: int,
    design: int,
    selected: int,
    scroll_state: list[int],
    a_state: dict | None = None,
) -> list[str]:
    if design == 0 and a_state is None:
        a_state = default_a_state(selected)
    tmp_state = {
        "design": design,
        "selected": selected,
        "scroll": list(scroll_state),
        "follow": [True, True, True, True],
        "a": a_state if a_state is not None else default_a_state(selected),
        "modal": None,
    }
    frame, _, _ = compose_frame(cols, rows, tmp_state)
    scroll_state[design] = tmp_state["scroll"][design]
    return frame


# ---------------------------------------------------------------------------
# Terminal runtime
# ---------------------------------------------------------------------------


def terminal_size():
    try:
        size = os.get_terminal_size(1)
        cols, rows = size.columns, size.lines
    except OSError:
        fallback = shutil.get_terminal_size((80, 24))
        cols, rows = fallback.columns, fallback.lines
    return max(1, cols), max(1, rows)


def write_fd(text: str):
    data = text.encode("utf-8", "replace")
    while data:
        try:
            n = os.write(1, data)
        except InterruptedError:
            continue
        if n <= 0:
            break
        data = data[n:]


def draw_frame(frame: list[str], clear: bool = False):
    parts = ["\x1b[2J" if clear else "", "\x1b[H"]
    for idx, line in enumerate(frame):
        if idx > 0:
            parts.append(f"\x1b[{idx + 1};1H")
        parts.append(line)
    parts.append("\x1b[0m")
    write_fd("".join(parts))


def parse_sgr_mouse(cb: int, x: int, y: int, final: str):
    if x < 0 or y < 0:
        return None
    if cb & 64:
        if final != "M":
            return None
        btn = cb & 3
        if btn == 0:
            return ("mouse", "wheel_up", x, y)
        if btn == 1:
            return ("mouse", "wheel_down", x, y)
        return None
    if cb & 32:
        return None
    if final == "m":
        return None
    if final != "M":
        return None
    if (cb & 3) == 0:
        return ("mouse", "left_click", x, y)
    return None


def parse_input(data: bytes) -> tuple[list[tuple], bytes]:
    events: list[tuple] = []
    i = 0
    n = len(data)
    arrows = {
        ord("A"): "up",
        ord("B"): "down",
        ord("C"): "right",
        ord("D"): "left",
    }
    while i < n:
        b = data[i]
        if b == 0x1B:
            if i + 1 >= n:
                break
            nxt = data[i + 1]
            if nxt == ord("["):
                if i + 2 >= n:
                    break
                if data[i + 2] == ord("<"):
                    j = i + 3
                    while j < n and data[j] not in (ord("M"), ord("m")):
                        if not (48 <= data[j] <= 57 or data[j] == 59):
                            break
                        j += 1
                    if j >= n:
                        break
                    if data[j] in (ord("M"), ord("m")):
                        parts = data[i + 3 : j].split(b";")
                        if (
                            len(parts) == 3
                            and all(part.isdigit() for part in parts)
                        ):
                            cb = int(parts[0])
                            x = int(parts[1]) - 1
                            y = int(parts[2]) - 1
                            event = parse_sgr_mouse(cb, x, y, chr(data[j]))
                            if event is not None:
                                events.append(event)
                            i = j + 1
                            continue
                    events.append(("key", "esc"))
                    i += 1
                    continue
                j = i + 2
                while j < n and not (0x40 <= data[j] <= 0x7E):
                    j += 1
                if j >= n:
                    break
                final = data[j]
                if final in arrows:
                    events.append(("key", arrows[final]))
                i = j + 1
                continue
            if nxt == ord("O"):
                if i + 2 >= n:
                    break
                final = data[i + 2]
                if final in arrows:
                    events.append(("key", arrows[final]))
                i += 3
                continue
            events.append(("key", "esc"))
            i += 1
            continue
        if b == 0x02:
            events.append(("key", "ctrl-b"))
            i += 1
            continue
        if b == 0x03:
            events.append(("key", "ctrl-c"))
            i += 1
            continue
        if b == 0x06:
            events.append(("key", "ctrl-f"))
            i += 1
            continue
        if b == 0x0E:
            events.append(("key", "ctrl-n"))
            i += 1
            continue
        if b == 0x10:
            events.append(("key", "ctrl-p"))
            i += 1
            continue
        if b == 0x11:
            events.append(("key", "ctrl-q"))
            i += 1
            continue
        if b == 0x13:
            events.append(("key", "ctrl-s"))
            i += 1
            continue
        if b == 0x14:
            events.append(("key", "ctrl-t"))
            i += 1
            continue
        if b in (0x0D, 0x0A):
            events.append(("key", "enter"))
            i += 1
            continue
        if b in (0x7F, 0x08):
            events.append(("key", "backspace"))
            i += 1
            continue
        if b == 0x09:
            events.append(("key", "tab"))
            i += 1
            continue
        if b < 0x20:
            i += 1
            continue
        if b < 0x7F:
            events.append(("key", "char:" + chr(b)))
            i += 1
            continue
        if b >= 0xC2:
            if b < 0xE0:
                need = 2
            elif b < 0xF0:
                need = 3
            elif b < 0xF8:
                need = 4
            else:
                i += 1
                continue
            if i + need > n:
                break
            try:
                ch = data[i : i + need].decode("utf-8")
            except UnicodeDecodeError:
                i += 1
                continue
            events.append(("key", "char:" + ch))
            i += need
            continue
        i += 1
    return events, data[i:]


def encode_key(data: bytes) -> tuple[list[str], bytes]:
    events, remaining = parse_input(data)
    return [event[1] for event in events if event[0] == "key"], remaining


def switch_design(state: dict, new_design: int) -> bool:
    if new_design == state["design"]:
        return False
    if state["design"] == 0 and new_design != 0:
        state["a"]["filter_mode"] = False
        ws = _ensure_demo_workspace(state)
        workspace.handle_workspace_blur(state)
        ws["sidebar_hidden"] = False
    state["design"] = new_design
    normalize_a_state(state["a"])
    return True


def _toggle_pin_selected(state: dict) -> bool:
    a = state["a"]
    ws = _ensure_demo_workspace(state)
    if a.get("smart", True):
        ws["toast"] = "Smart 模式下不显示置顶分组"
        return True
    sel = a.get("sel") or ""
    if not sel.startswith("s:"):
        return False
    key = sel[2:]
    if key in A_PINNED:
        A_PINNED.remove(key)
        ws["toast"] = "已取消置顶（演示）"
    else:
        A_PINNED.insert(0, key)
        ws["toast"] = "已置顶（演示）"
    normalize_a_state(a)
    state["follow"][0] = True
    return True


def apply_picker_value(state: dict, index: int) -> bool:
    modal = state.get("modal") or {}
    kind = modal.get("kind")
    if kind not in ("agent", "project"):
        return False
    options = picker_options(kind)
    if not (0 <= index < len(options)):
        return False
    value = options[index][1]
    a = state["a"]
    a[kind] = value
    state["modal"] = None
    normalize_a_state(a)
    state["follow"][0] = True
    return True


def handle_modal_key(state: dict, key: str) -> bool:
    modal = state.get("modal")
    if not modal:
        return False
    mtype = modal.get("type")
    if mtype in ("notice", "quotas"):
        if key in ("esc", "enter", "char:q"):
            state["modal"] = None
            return True
        return False
    if mtype in ("actions", "settings", "model"):
        count = workspace.workspace_modal_option_count(modal)
        cursor = int(modal.get("cursor", 0))
        if key in ("up", "char:k") and count > 0:
            modal["cursor"] = (cursor - 1) % count
            return True
        if key in ("down", "char:j") and count > 0:
            modal["cursor"] = (cursor + 1) % count
            return True
        if key == "enter":
            return workspace.apply_workspace_modal_pick(state, cursor % max(1, count))
        if key == "esc":
            state["modal"] = None
            return True
        return False
    kind = modal.get("kind", "agent")
    options = picker_options(kind)
    cursor = int(modal.get("cursor", 0))
    if key in ("up", "char:k"):
        modal["cursor"] = (cursor - 1) % len(options)
        return True
    if key in ("down", "char:j"):
        modal["cursor"] = (cursor + 1) % len(options)
        return True
    if key == "enter":
        return apply_picker_value(state, cursor)
    if key == "esc":
        state["modal"] = None
        return True
    return False


def handle_a_key(state: dict, key: str) -> bool:
    a = state["a"]
    ws = _ensure_demo_workspace(state)
    if key in ("ctrl-c", "ctrl-q"):
        state["quit"] = True
        return False
    if key == "ctrl-b":
        return workspace.handle_workspace_action(state, {"type": "workspace_toggle_sidebar"})
    if key == "ctrl-f":
        workspace.handle_workspace_blur(state)
        ws["sidebar_hidden"] = False
        a["filter_mode"] = True
        return True
    if key == "ctrl-p":
        return _toggle_pin_selected(state)
    if key == "ctrl-t":
        workspace.handle_workspace_blur(state)
        state["modal"] = {"type": "actions", "cursor": 0}
        return True
    if key == "ctrl-s":
        workspace.handle_workspace_blur(state)
        state["modal"] = {"type": "settings", "cursor": 0}
        return True
    if a.get("filter_mode"):
        if key == "esc":
            a["filter"] = ""
            a["filter_mode"] = False
            normalize_a_state(a)
            state["follow"][0] = True
            return True
        if key == "enter":
            a["filter_mode"] = False
            return True
        if key == "backspace":
            if a.get("filter"):
                a["filter"] = a["filter"][:-1]
                normalize_a_state(a)
                state["follow"][0] = True
                return True
            return False
        if key == "up":
            a_move_selection(a, -1)
            state["follow"][0] = True
            return True
        if key == "down":
            a_move_selection(a, 1)
            state["follow"][0] = True
            return True
        if key.startswith("char:"):
            ch = key[5:]
            if ch.isprintable():
                a["filter"] = a.get("filter", "") + ch
                normalize_a_state(a)
                state["follow"][0] = True
                return True
        return False
    if key.startswith("char:"):
        ch = key[5:]
        low = ch.lower()
        if low in ("a", "b", "c", "d"):
            return switch_design(state, "abcd".index(low))
        if ch in "1234":
            return switch_design(state, int(ch) - 1)
        if low == "h":
            return switch_design(state, (state["design"] - 1) % 4)
        if low == "l":
            return switch_design(state, (state["design"] + 1) % 4)
        if low == "k":
            a_move_selection(a, -1)
            state["follow"][0] = True
            return True
        if low == "j":
            a_move_selection(a, 1)
            state["follow"][0] = True
            return True
        if low == "q":
            state["quit"] = True
            return False
        if low == "s":
            a["smart"] = not a.get("smart", True)
            normalize_a_state(a)
            state["follow"][0] = True
            return True
        if ch == "/" or low == "f":
            a["filter_mode"] = True
            return True
        if low == "i":
            return workspace.handle_workspace_action(state, {"type": "workspace_composer_focus"})
        return False
    if key == "left":
        return switch_design(state, (state["design"] - 1) % 4)
    if key == "right":
        return switch_design(state, (state["design"] + 1) % 4)
    if key == "up":
        a_move_selection(a, -1)
        state["follow"][0] = True
        return True
    if key == "down":
        a_move_selection(a, 1)
        state["follow"][0] = True
        return True
    if key == "enter":
        changed = a_toggle_collapse(a)
        if changed:
            normalize_a_state(a)
            state["follow"][0] = True
        return changed
    if key == "esc":
        if a.get("filter"):
            a["filter"] = ""
            a["filter_mode"] = False
            normalize_a_state(a)
            state["follow"][0] = True
            return True
        if a.get("filter_mode"):
            a["filter_mode"] = False
            return True
        return False
    if key == "backspace":
        if a.get("filter"):
            a["filter"] = a["filter"][:-1]
            normalize_a_state(a)
            state["follow"][0] = True
            return True
        return False
    return False


def handle_other_key(state: dict, key: str) -> bool:
    if key in ("ctrl-c", "ctrl-q"):
        state["quit"] = True
        return False
    if key.startswith("char:"):
        ch = key[5:]
        low = ch.lower()
        if low in ("a", "b", "c", "d"):
            return switch_design(state, "abcd".index(low))
        if ch in "1234":
            return switch_design(state, int(ch) - 1)
        if low == "h":
            return switch_design(state, (state["design"] - 1) % 4)
        if low == "l":
            return switch_design(state, (state["design"] + 1) % 4)
        if low == "k":
            state["selected"] = (state["selected"] - 1) % len(SESSIONS)
            state["follow"][state["design"]] = True
            return True
        if low == "j":
            state["selected"] = (state["selected"] + 1) % len(SESSIONS)
            state["follow"][state["design"]] = True
            return True
        if low == "q":
            state["quit"] = True
            return False
        return False
    if key == "left":
        return switch_design(state, (state["design"] - 1) % 4)
    if key == "right":
        return switch_design(state, (state["design"] + 1) % 4)
    if key == "up":
        state["selected"] = (state["selected"] - 1) % len(SESSIONS)
        state["follow"][state["design"]] = True
        return True
    if key == "down":
        state["selected"] = (state["selected"] + 1) % len(SESSIONS)
        state["follow"][state["design"]] = True
        return True
    return False


def find_hit(hits: list[dict], x: int, y: int, layer: str) -> dict | None:
    matches = []
    for idx, hit in enumerate(hits):
        if hit.get("layer") != layer:
            continue
        if hit["x"] <= x < hit["x"] + hit["w"] and hit["y"] <= y < hit["y"] + hit["h"]:
            matches.append((idx, hit))
    if not matches:
        return None
    matches.sort(
        key=lambda pair: (
            pair[1].get("priority", 0),
            -(pair[1]["w"] * pair[1]["h"]),
            pair[0],
        )
    )
    return matches[-1][1]


def dispatch_action(state: dict, action: dict, layout: dict) -> bool:
    atype = str(action.get("type", ""))
    if atype == "quit":
        state["quit"] = True
        return False
    if atype == "open_modal":
        kind = str(action.get("kind", "actions"))
        if state["design"] == 0:
            workspace.handle_workspace_blur(state)
            state["a"]["filter_mode"] = False
            modal_payload = {"type": kind, "cursor": 0}
            if action.get("key"):
                modal_payload["key"] = action["key"]
            state["modal"] = modal_payload
            return True
        return False
    if atype == "toggle_pin" and state["design"] == 0:
        return _toggle_pin_selected(state)
    if atype in ("modal_pick", "modal_close"):
        if atype == "modal_pick":
            mtype = (state.get("modal") or {}).get("type")
            if mtype in ("actions", "settings", "model"):
                return workspace.apply_workspace_modal_pick(state, int(action.get("index", 0)))
            return apply_picker_value(state, int(action.get("index", 0)))
        state["modal"] = None
        return True
    if atype == "design_select":
        return switch_design(state, int(action.get("index", 0)))
    if atype == "new_session":
        if state["design"] == 0:
            workspace.handle_workspace_blur(state)
        state["modal"] = {"type": "notice"}
        return True
    if state["design"] == 0 and atype.startswith("workspace_"):
        return workspace.handle_workspace_action(state, action)
    if state["design"] != 0:
        if atype == "select_session_bcd":
            idx = int(action.get("index", 0))
            if 0 <= idx < len(SESSIONS):
                state["selected"] = idx
                state["follow"][state["design"]] = True
                return True
        return False
    a = state["a"]
    workspace.handle_workspace_blur(state)
    if a.get("filter_mode") and atype not in ("filter_focus", "filter_clear", "picker_open"):
        a["filter_mode"] = False
    if atype == "select_session":
        key = action.get("key")
        if key in A_BY_KEY:
            a["sel"] = f"s:{key}"
            state["follow"][0] = True
            return True
        return False
    if atype == "toggle_header":
        gid = action.get("id")
        groups = a_projection(a)
        grp = next((g for g in groups if g["id"] == gid), None)
        if not grp:
            return False
        a["sel"] = f"h:{gid}"
        if not a_scope_active(a):
            a_toggle_group_collapse(a, grp)
        normalize_a_state(a)
        state["follow"][0] = True
        return True
    if atype == "toggle_show_more":
        gid = action.get("id")
        grp = next(
            (g for g in a_projection(a) if g["id"] == gid and g.get("has_show_more")),
            None,
        )
        if not grp:
            return False
        a["sel"] = f"m:{gid}"
        a_toggle_show_more(a, gid)
        normalize_a_state(a)
        state["follow"][0] = True
        return True
    if atype == "sticky_jump":
        sel_key = action.get("sel_key")
        if sel_key in a_nav_keys(a):
            a["sel"] = sel_key
        state["scroll"][0] = max(0, int(action.get("line", 0)))
        state["follow"][0] = False
        return True
    if atype == "smart_toggle":
        a["smart"] = not a.get("smart", True)
        normalize_a_state(a)
        state["follow"][0] = True
        return True
    if atype == "filter_focus":
        a["filter_mode"] = True
        return True
    if atype == "filter_clear":
        a["filter"] = ""
        a["filter_mode"] = False
        normalize_a_state(a)
        state["follow"][0] = True
        return True
    if atype == "picker_open":
        kind = action.get("kind")
        if kind not in ("agent", "project"):
            return False
        options = picker_options(kind)
        current = a.get(kind)
        cursor = next(
            (idx for idx, (_, value) in enumerate(options) if value == current), 0
        )
        a["filter_mode"] = False
        state["modal"] = {"type": "picker", "kind": kind, "cursor": cursor}
        return True
    return False


def handle_mouse(
    state: dict,
    kind: str,
    x: int,
    y: int,
    hits: list[dict],
    layout: dict,
) -> bool:
    if kind in ("wheel_up", "wheel_down"):
        if state.get("modal"):
            return False
        sidebar_w = int(layout.get("sidebar_w", 0))
        content_h = int(layout.get("content_h", 0))
        if y < content_h and x < sidebar_w:
            design = state["design"]
            delta = -3 if kind == "wheel_up" else 3
            max_scroll = max(0, int(layout.get("max_scroll", 0)))
            old = state["scroll"][design]
            new = max(0, min(old + delta, max_scroll))
            state["follow"][design] = False
            if new != old:
                state["scroll"][design] = new
                return True
            return False
        if state["design"] == 0 and layout.get("wide") and y < content_h:
            div = 1 if sidebar_w > 0 else 0
            if x >= sidebar_w + div:
                rel_x = x - (sidebar_w + div)
                return workspace.handle_workspace_wheel(state, kind, rel_x, y)
        return False
    if kind != "left_click":
        return False
    if state.get("modal"):
        hit = find_hit(hits, x, y, "modal")
        if hit is not None:
            return dispatch_action(state, hit["action"], layout)
        rect = layout.get("modal_rect")
        if rect and rect[0] <= x < rect[0] + rect[2] and rect[1] <= y < rect[1] + rect[3]:
            return False
        state["modal"] = None
        return True
    hit = find_hit(hits, x, y, "base")
    if hit is None:
        if state["design"] == 0:
            return workspace.handle_workspace_blur(state)
        return False
    return dispatch_action(state, hit["action"], layout)


def run_smoke() -> int:
    state = {
        "design": 0,
        "selected": 3,
        "scroll": [0, 0, 0, 0],
        "follow": [True, True, True, True],
        "a": default_a_state("c1"),
        "modal": None,
    }
    groups = a_projection(state["a"])
    assert [g["label"] for g in groups[:2]] == ["New & Organizing", "Active"]
    domains = groups[2:]
    assert len(domains) == 6
    assert [g["collapsed"] for g in domains] == [
        False,
        False,
        False,
        False,
        True,
        True,
    ]
    corral = next(g for g in groups if g["id"] == "smart.group.corral")
    assert corral["has_show_more"] and corral["hidden_count"] == 2
    assert corral["show_more_dot"] == "unread"
    assert corral["header_dot"] is None
    notes = next(g for g in groups if g["id"] == "smart.group.notes")
    platform = next(g for g in groups if g["id"] == "smart.group.platform")
    shelf = next(g for g in groups if g["id"] == "smart.group.shelf")
    assert notes["collapsed"] and notes["header_dot"] == "unread"
    assert platform["collapsed"] and platform["header_dot"] == "waiting"
    assert shelf["show_more_dot"] == "working"

    frame, hits, layout = compose_frame(100, 30, state)
    assert len(frame) == 30 and hits
    assert any("▎" in line or "●" in line for line in frame)
    header_hit = next(
        h
        for h in hits
        if h["action"] == {"type": "toggle_header", "id": "smart.group.corral"}
    )
    assert handle_mouse(
        state, "left_click", header_hit["x"] + 2, header_hit["y"], hits, layout
    )
    corral = next(
        g for g in a_projection(state["a"]) if g["id"] == "smart.group.corral"
    )
    assert corral["collapsed"] and corral["header_dot"] == "unread"
    frame, hits, layout = compose_frame(100, 30, state)
    header_hit = next(
        h
        for h in hits
        if h["action"] == {"type": "toggle_header", "id": "smart.group.corral"}
    )
    handle_mouse(
        state, "left_click", header_hit["x"] + 2, header_hit["y"], hits, layout
    )
    for _ in range(6):
        frame, hits, layout = compose_frame(100, 30, state)
        more_hit = next(
            (
                h
                for h in hits
                if h["action"] == {"type": "toggle_show_more", "id": "smart.group.corral"}
            ),
            None,
        )
        if more_hit is not None:
            break
        handle_mouse(state, "wheel_down", 4, layout["top_h"], hits, layout)
    assert more_hit is not None, "Show more hit should appear after wheel scroll"
    handle_mouse(state, "left_click", more_hit["x"] + 2, more_hit["y"], hits, layout)
    corral = next(
        g for g in a_projection(state["a"]) if g["id"] == "smart.group.corral"
    )
    assert corral["show_all"] and corral["show_more_dot"] is None

    state["a"]["filter"] = "EPUB"
    normalize_a_state(state["a"])
    assert a_mode(state["a"]) == "search"
    assert "New & Organizing" not in [g["label"] for g in a_projection(state["a"])]
    state["a"]["filter"] = ""
    normalize_a_state(state["a"])
    assert a_projection(state["a"])[0]["label"] == "New & Organizing"

    state["a"]["agent"] = "Codex"
    normalize_a_state(state["a"])
    scoped_groups = a_projection(state["a"])
    assert a_mode(state["a"]) == "smart_scoped"
    assert all(not g["collapsed"] and not g["has_show_more"] for g in scoped_groups)
    state["a"]["agent"] = None
    normalize_a_state(state["a"])

    state["a"]["smart"] = False
    normal_labels = [g["label"] for g in a_projection(state["a"])]
    assert "PINNED" in normal_labels and "Split view" in normal_labels
    assert "TODAY" in normal_labels
    state["a"]["smart"] = True

    events, rem = parse_input(b"\x1b[<0;10;5M\x1b[<0;10;5mab")
    assert rem == b""
    assert events == [
        ("mouse", "left_click", 9, 4),
        ("key", "char:a"),
        ("key", "char:b"),
    ]
    events, rem = parse_input(b"\x1b[<0;10;")
    assert events == [] and rem == b"\x1b[<0;10;"
    events, rem = parse_input(rem + b"5M\x1b[<65;20;8M")
    assert rem == b""
    assert events == [("mouse", "left_click", 9, 4), ("mouse", "wheel_down", 19, 7)]

    state.update(
        {
            "design": 0,
            "selected": 3,
            "scroll": [0, 0, 0, 0],
            "follow": [True, True, True, True],
            "a": default_a_state("c1"),
            "modal": None,
        }
    )
    before = len(A_ORDER)
    frame, hits, layout = compose_frame(100, 30, state)
    ns_hit = next(h for h in hits if h["action"] == {"type": "new_session"})
    handle_mouse(state, "left_click", ns_hit["x"] + 1, ns_hit["y"], hits, layout)
    assert state["modal"] == {"type": "notice"}
    assert len(A_ORDER) == before
    frame, hits, layout = compose_frame(100, 30, state)
    assert layout["modal_rect"] is not None
    assert handle_modal_key(state, "esc") and state["modal"] is None

    chip_hit = None
    frame, hits, layout = compose_frame(100, 30, state)
    chip_hit = next(
        h for h in hits if h["action"] == {"type": "picker_open", "kind": "agent"}
    )
    handle_mouse(state, "left_click", chip_hit["x"], chip_hit["y"], hits, layout)
    assert state["modal"]["type"] == "picker"
    frame, hits, layout = compose_frame(100, 30, state)
    codex_idx = [value for _, value in picker_options("agent")].index("Codex")
    opt_hit = next(
        h
        for h in hits
        if h["action"] == {"type": "modal_pick", "index": codex_idx}
    )
    handle_mouse(state, "left_click", opt_hit["x"] + 1, opt_hit["y"], hits, layout)
    assert state["a"]["agent"] == "Codex" and state["modal"] is None
    state["a"]["agent"] = None
    normalize_a_state(state["a"])

    frame, hits, layout = compose_frame(100, 24, state)
    sticky_hits = [h for h in hits if h["action"].get("type") == "sticky_jump"]
    assert sticky_hits, "expected bottom sticky header at 100x24"
    jump = sticky_hits[0]
    assert handle_mouse(state, "left_click", jump["x"] + 1, jump["y"], hits, layout)
    assert state["scroll"][0] == jump["action"]["line"]
    assert state["follow"][0] is False

    for design in (1, 2, 3):
        state["design"] = design
        state["selected"] = 3
        state["scroll"][design] = 0
        state["follow"][design] = True
        state["modal"] = None
        frame, hits, layout = compose_frame(100, 30, state)
        sess_hit = next(
            h
            for h in hits
            if h["action"] == {"type": "select_session_bcd", "index": 5}
        )
        assert handle_mouse(
            state, "left_click", sess_hit["x"] + 2, sess_hit["y"], hits, layout
        )
        assert state["selected"] == 5
        old_selected = state["selected"]
        handle_mouse(state, "wheel_down", 4, layout["top_h"], hits, layout)
        assert state["selected"] == old_selected
        frame, hits, layout = compose_frame(100, 30, state)
        assert len(frame) == 30

    state["design"] = 0
    state["modal"] = None
    state["scroll"] = [0, 0, 0, 0]
    state["follow"] = [True, True, True, True]
    state["a"] = default_a_state("c1")
    state["workspace"] = workspace.default_workspace_state()
    frame, hits, layout = compose_frame(100, 30, state)
    design_hit = next(
        h for h in hits if h["action"] == {"type": "design_select", "index": 2}
    )
    assert handle_mouse(
        state, "left_click", design_hit["x"] + 1, design_hit["y"], hits, layout
    )
    assert state["design"] == 2

    # --- Extended width & state matrix verification ---
    import re
    ansi_strip = re.compile(r"\x1b\[[0-9;]*m")

    def assert_frame_exact(st: dict, cols: int, rows: int, label: str):
        fr, hs, lay = compose_frame(cols, rows, st)
        assert len(fr) == rows, f"{label}: rows {len(fr)} != {rows}"
        for ry, line in enumerate(fr):
            plain = ansi_strip.sub("", line)
            dw = display_width(plain)
            assert dw == cols, f"{label} ({cols}x{rows}) row {ry}: width {dw} != {cols} | {plain!r}"
        return fr, hs, lay

    for sz in ((140, 38), (120, 34), (100, 30), (78, 24), (60, 18)):
        cols, rows = sz
        # Design A default Chat
        st = {
            "design": 0, "selected": 3, "scroll": [0, 0, 0, 0],
            "follow": [True] * 4, "a": default_a_state("c1"),
            "workspace": workspace.default_workspace_state(), "modal": None,
        }
        assert_frame_exact(st, cols, rows, "A-chat")
        # Split view (wide side-by-side or narrow strip)
        st["workspace"]["split"]["c1"] = "c2"
        assert_frame_exact(st, cols, rows, "A-split")
        # TUI mode
        st["workspace"]["split"]["c1"] = None
        st["workspace"]["modes"]["c1"] = "tui"
        assert_frame_exact(st, cols, rows, "A-tui")
        # Waiting question card + answer reset
        st["a"] = default_a_state("c2")
        st["workspace"]["modes"]["c2"] = "chat"
        assert_frame_exact(st, cols, rows, "A-waiting")
        st["workspace"]["answers"]["c2"] = 0
        assert_frame_exact(st, cols, rows, "A-answered")
        # Collapsed sidebar
        st["workspace"]["sidebar_hidden"] = True
        assert_frame_exact(st, cols, rows, "A-collapsed")
        st["workspace"]["sidebar_hidden"] = False
        # Prompts HUD expanded
        st["workspace"]["hud_open"].add("c2")
        assert_frame_exact(st, cols, rows, "A-hud")
        # All 4 Design-A modals
        for mtype in ("actions", "settings", "quotas", "model"):
            st["modal"] = {"type": mtype, "cursor": 0}
            assert_frame_exact(st, cols, rows, f"A-modal-{mtype}")
        st["modal"] = None
        # Designs B/C/D
        for d in (1, 2, 3):
            st["design"] = d
            assert_frame_exact(st, cols, rows, f"design-{d}")

    # --- Interactive workspace transition checks ---
    st = {
        "design": 0, "selected": 3, "scroll": [0, 0, 0, 0],
        "follow": [True] * 4, "a": default_a_state("c1"),
        "workspace": workspace.default_workspace_state(), "modal": None, "quit": False,
    }
    fr, hs, lay = assert_frame_exact(st, 136, 36, "int-start")
    comp_hit = next(h for h in hs if h["action"].get("type") == "workspace_composer_focus")
    assert handle_mouse(st, "left_click", comp_hit["x"] + 2, comp_hit["y"], hs, lay)
    assert st["workspace"]["focused"] is True
    for ch in ("q", "s", "b", "a"):
        assert workspace.workspace_wants_key(st, f"char:{ch}")
        assert workspace.handle_workspace_key(st, f"char:{ch}")
    assert st["quit"] is False
    assert st["a"]["smart"] is True
    assert st["workspace"]["sidebar_hidden"] is False
    assert st["workspace"]["drafts"]["c1"] == "qsba"
    assert workspace.handle_workspace_key(st, "enter")
    assert st["workspace"]["local_echo"]["c1"] == ["qsba"]
    assert st["workspace"]["drafts"]["c1"] == ""
    assert workspace.handle_workspace_key(st, "esc")
    assert st["workspace"]["focused"] is False
    assert workspace.workspace_wants_key(st, "tab")
    assert workspace.handle_workspace_key(st, "tab")
    assert st["workspace"]["modes"]["c1"] == "tui"
    assert workspace.handle_workspace_key(st, "tab")
    assert st["workspace"]["modes"]["c1"] == "chat"

    # Independent wheel scrolling: sidebar vs pane 0 vs pane 1
    st["workspace"]["split"]["c1"] = "c2"
    st["workspace"]["chat_scroll"]["c1"] = None
    st["workspace"]["chat_scroll"]["c2"] = None
    fr, hs, lay = assert_frame_exact(st, 140, 26, "int-split")
    old_sb = st["scroll"][0]
    handle_mouse(st, "wheel_down", 5, 10, hs, lay)
    assert st["scroll"][0] > old_sb
    assert st["workspace"]["chat_scroll"]["c1"] is None
    assert st["workspace"]["chat_scroll"]["c2"] is None
    # Scroll pane 0 up, verify pane 1 unchanged
    p0_x = lay["sidebar_w"] + 1 + 6
    p1_x = lay["cols"] - 6
    assert handle_mouse(st, "wheel_up", p0_x, 10, hs, lay)
    assert st["workspace"]["chat_scroll"]["c1"] is not None
    assert st["workspace"]["chat_scroll"]["c2"] is None
    # Scroll pane 1 up, verify pane 0 unchanged
    p0_val = st["workspace"]["chat_scroll"]["c1"]
    assert handle_mouse(st, "wheel_up", p1_x, 10, hs, lay)
    assert st["workspace"]["chat_scroll"]["c1"] == p0_val
    assert st["workspace"]["chat_scroll"]["c2"] is not None

    print("sidebar-demo smoke ok")
    return 0


def parse_args(argv: list[str]) -> tuple[int | None, int]:
    usage = (
        "Usage: sidebar-demo.py [a|b|c|d|1|2|3|4]\n\n"
        "Interactive Corral sidebar design demo (default A), synthetic data only.\n"
        "Keys: A-D or 1-4 / Left-Right switch design, Up-Down select, q quit.\n"
        "A design: Enter collapse/expand or Show more, S Smart groups, / or F filter, Esc clear.\n"
        "Mouse: click rows/headers/chips/designs, wheel scrolls; New session is simulated only.\n"
    )
    if not argv:
        return 0, 0
    arg = argv[0].lower()
    if arg in ("-h", "--help"):
        sys.stdout.write(usage)
        return None, 0
    if len(argv) > 1:
        sys.stderr.write("sidebar-demo.py: too many arguments\n" + usage)
        return None, 2
    if arg in ("a", "b", "c", "d"):
        return "abcd".index(arg), 0
    if arg in ("1", "2", "3", "4"):
        return int(arg) - 1, 0
    sys.stderr.write(f"sidebar-demo.py: unknown design {argv[0]!r}\n" + usage)
    return None, 2


def main(argv: list[str]) -> int:
    if argv == ["--smoke"]:
        return run_smoke()
    start_design, code = parse_args(argv)
    if start_design is None:
        return code
    if not (sys.stdin.isatty() and sys.stdout.isatty()):
        sys.stderr.write("sidebar-demo.py: requires an interactive terminal (TTY)\n")
        return 1

    state = {
        "design": start_design,
        "selected": 3,
        "scroll": [0, 0, 0, 0],
        "follow": [True, True, True, True],
        "a": default_a_state("c1"),
        "workspace": workspace.default_workspace_state(),
        "modal": None,
        "quit": False,
        "resize": False,
        "hits": [],
        "layout": {},
    }

    def on_winch(_signum, _frame):
        state["resize"] = True

    def on_quit(_signum, _frame):
        state["quit"] = True

    fd = sys.stdin.fileno()
    old_attrs = termios.tcgetattr(fd)
    cleaned = False

    def cleanup():
        nonlocal cleaned
        if cleaned:
            return
        cleaned = True
        try:
            write_fd(DISABLE_MOUSE + LEAVE_SCREEN)
        except OSError:
            pass

    atexit.register(cleanup)
    try:
        tty.setraw(fd)
        signal.signal(signal.SIGWINCH, on_winch)
        signal.signal(signal.SIGTERM, on_quit)
        signal.signal(signal.SIGHUP, on_quit)
        signal.signal(signal.SIGINT, on_quit)
        write_fd(ENABLE_MOUSE + ENTER_SCREEN)

        size = terminal_size()
        frame, hits, layout = compose_frame(size[0], size[1], state)
        state["hits"] = hits
        state["layout"] = layout
        draw_frame(frame, clear=True)
        buf = b""

        while not state["quit"]:
            timeout = 0.03 if buf == b"\x1b" else 0.1
            try:
                ready, _, _ = select.select([fd], [], [], timeout)
            except InterruptedError:
                ready = []
            except OSError:
                break
            if state["quit"]:
                break

            need_render = False
            clear = False
            cur_size = terminal_size()
            if state["resize"] or cur_size != size:
                state["resize"] = False
                size = cur_size
                need_render = True
                clear = True

            if ready:
                try:
                    chunk = os.read(fd, 1024)
                except (InterruptedError, BlockingIOError):
                    chunk = b""
                except OSError:
                    break
                if chunk == b"":
                    break
                buf += chunk
                events, buf = parse_input(buf)
                for event in events:
                    if event[0] == "key":
                        key = event[1]
                        if key in ("ctrl-c", "ctrl-q"):
                            state["quit"] = True
                            break
                        if state.get("modal"):
                            changed = handle_modal_key(state, key)
                        elif key == "ctrl-n":
                            if state["design"] == 0:
                                workspace.handle_workspace_blur(state)
                            state["modal"] = {"type": "notice"}
                            changed = True
                        elif state["design"] == 0:
                            if workspace.workspace_wants_key(state, key):
                                changed = workspace.handle_workspace_key(state, key)
                            else:
                                changed = handle_a_key(state, key)
                        else:
                            changed = handle_other_key(state, key)
                    else:
                        _, kind, x, y = event
                        changed = handle_mouse(
                            state,
                            kind,
                            x,
                            y,
                            state.get("hits", []),
                            state.get("layout", {}),
                        )
                    if changed:
                        need_render = True
                    if state["quit"]:
                        break
            elif buf == b"\x1b":
                buf = b""
                if state.get("modal"):
                    changed = handle_modal_key(state, "esc")
                elif state["design"] == 0:
                    if workspace.workspace_wants_key(state, "esc"):
                        changed = workspace.handle_workspace_key(state, "esc")
                    else:
                        changed = handle_a_key(state, "esc")
                else:
                    changed = handle_other_key(state, "esc")
                if changed:
                    need_render = True

            if need_render and not state["quit"]:
                frame, hits, layout = compose_frame(size[0], size[1], state)
                state["hits"] = hits
                state["layout"] = layout
                draw_frame(frame, clear=clear)
    finally:
        cleanup()
        try:
            termios.tcsetattr(fd, termios.TCSANOW, old_attrs)
        except termios.error:
            pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
