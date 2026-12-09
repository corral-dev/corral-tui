//! Lightweight English / Simplified Chinese localization for `corral-tui-rs`.
//!
//! Follows `CORRAL_LANG` first, then `LC_ALL` / `LC_MESSAGES` / `LANG`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiLang {
    En,
    Zh,
}

impl UiLang {
    pub fn detect() -> Self {
        for var in ["CORRAL_LANG", "SC_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(var) {
                let v = val.trim().to_ascii_lowercase();
                if v.is_empty() {
                    continue;
                }
                if v.starts_with("zh") {
                    return Self::Zh;
                }
                if v.starts_with("en") || v == "c" || v == "posix" {
                    return Self::En;
                }
            }
        }
        Self::En
    }

    pub fn is_zh(self) -> bool {
        matches!(self, Self::Zh)
    }

    pub fn new_session(self) -> &'static str {
        if self.is_zh() {
            "新建会话"
        } else {
            "New session"
        }
    }

    pub fn filter_placeholder(self) -> &'static str {
        if self.is_zh() {
            "筛选会话：项目、标题"
        } else {
            "Filter sessions"
        }
    }

    pub fn agent_prefix(self) -> &'static str {
        if self.is_zh() {
            "助手"
        } else {
            "Agent"
        }
    }

    pub fn project_prefix(self) -> &'static str {
        if self.is_zh() {
            "项目"
        } else {
            "Project"
        }
    }

    pub fn all_word(self) -> &'static str {
        if self.is_zh() {
            "全部"
        } else {
            "All"
        }
    }

    pub fn focus_word(self) -> &'static str {
        if self.is_zh() {
            "关注"
        } else {
            "Focus"
        }
    }

    pub fn active_word(self) -> &'static str {
        if self.is_zh() {
            "活跃"
        } else {
            "Active"
        }
    }

    pub fn new_pane_label(self) -> &'static str {
        if self.is_zh() {
            "+ 新分屏"
        } else {
            "+ New pane"
        }
    }

    pub fn terminal_label(self) -> &'static str {
        if self.is_zh() {
            "终端"
        } else {
            "Terminal"
        }
    }

    pub fn split_view(self) -> &'static str {
        if self.is_zh() {
            "分屏"
        } else {
            "Split view"
        }
    }

    pub fn pinned_label(self) -> &'static str {
        if self.is_zh() {
            "置顶↑"
        } else {
            "Pinned↑"
        }
    }

    pub fn today_label(self) -> &'static str {
        if self.is_zh() {
            "今天↑"
        } else {
            "Today↑"
        }
    }

    pub fn yesterday_label(self) -> &'static str {
        if self.is_zh() {
            "昨天↑"
        } else {
            "Yesterday↑"
        }
    }

    pub fn pinned_section_name(self) -> &'static str {
        if self.is_zh() {
            "置顶"
        } else {
            "Pinned"
        }
    }

    pub fn today_section_name(self) -> &'static str {
        if self.is_zh() {
            "今天"
        } else {
            "Today"
        }
    }

    pub fn yesterday_section_name(self) -> &'static str {
        if self.is_zh() {
            "昨天"
        } else {
            "Yesterday"
        }
    }

    pub fn older_section_name(self) -> &'static str {
        if self.is_zh() {
            "更早"
        } else {
            "Older"
        }
    }

    pub fn older_count(self, count: usize) -> String {
        if self.is_zh() {
            format!("更早 · {count} 个会话")
        } else if count == 1 {
            "Older · 1 session".to_string()
        } else {
            format!("Older · {count} sessions")
        }
    }

    pub fn older_hint(self, expanded: bool) -> &'static str {
        match (self.is_zh(), expanded) {
            (true, true) => "Space / Enter 收起",
            (true, false) => "Space / Enter 展开",
            (false, true) => "Space / Enter to collapse",
            (false, false) => "Space / Enter to expand",
        }
    }

    pub fn sessions_count(self, count: usize) -> String {
        if self.is_zh() {
            format!("{count} 个会话")
        } else if count == 1 {
            "1 session".to_string()
        } else {
            format!("{count} sessions")
        }
    }

    pub fn footer_new(self) -> &'static str {
        if self.is_zh() {
            "新建"
        } else {
            "New"
        }
    }

    pub fn footer_search(self) -> &'static str {
        if self.is_zh() {
            "搜索"
        } else {
            "Search"
        }
    }

    pub fn footer_pin(self) -> &'static str {
        if self.is_zh() {
            "置顶"
        } else {
            "Pin"
        }
    }

    pub fn footer_actions(self) -> &'static str {
        if self.is_zh() {
            "操作"
        } else {
            "Actions"
        }
    }

    pub fn loading_conversation(self) -> &'static str {
        if self.is_zh() {
            "正在加载对话…"
        } else {
            "Loading conversation…"
        }
    }

    pub fn your_prompts(self, count: usize) -> String {
        if self.is_zh() {
            format!("本会话提示词（{count}）")
        } else {
            format!("Your prompts ({count})")
        }
    }

    pub fn prompts_short(self, count: usize) -> String {
        if self.is_zh() {
            format!("{count} 条提示词")
        } else if count == 1 {
            "1 prompt".to_string()
        } else {
            format!("{count} prompts")
        }
    }

    pub fn back_to_latest(self) -> &'static str {
        if self.is_zh() {
            "↓ 回到最新"
        } else {
            "↓ Back to latest"
        }
    }

    pub fn hud_collapse_hint(self) -> &'static str {
        if self.is_zh() {
            "点标题收起"
        } else {
            "Click header to collapse"
        }
    }

    pub fn first_label(self) -> &'static str {
        if self.is_zh() {
            "最初 "
        } else {
            "First  "
        }
    }

    pub fn latest_label(self) -> &'static str {
        if self.is_zh() {
            "最近 "
        } else {
            "Latest "
        }
    }

    pub fn session_actions_title(self) -> &'static str {
        if self.is_zh() {
            "会话操作"
        } else {
            "Session actions"
        }
    }

    pub fn delete_session_title(self) -> &'static str {
        if self.is_zh() {
            "删除会话"
        } else {
            "Delete session"
        }
    }

    pub fn delete_group_title(self) -> &'static str {
        if self.is_zh() {
            "删除分屏会话组"
        } else {
            "Delete session group"
        }
    }

    pub fn empty_no_sessions(self) -> &'static str {
        if self.is_zh() {
            "暂无会话。按 Ctrl+N 新建会话，或点击右上角 + 新分屏 打开终端。"
        } else {
            "No sessions yet. Press Ctrl+N to start a new session, or open Terminal from + New pane."
        }
    }

    pub fn empty_pick_session(self) -> &'static str {
        if self.is_zh() {
            "在左侧选择会话，或按 Ctrl+F 搜索、Ctrl+T 打开操作、Ctrl+N 新建会话。"
        } else {
            "Pick a session on the left, press Ctrl+F to search, Ctrl+T for actions, or Ctrl+N for a new session."
        }
    }

    pub fn running_hosted(self) -> &'static str {
        if self.is_zh() {
            "托管中"
        } else {
            "Hosted"
        }
    }

    pub fn running_external(self) -> &'static str {
        if self.is_zh() {
            "外部终端运行中"
        } else {
            "Running externally"
        }
    }

    pub fn ended_status(self) -> &'static str {
        if self.is_zh() {
            "已结束"
        } else {
            "Ended"
        }
    }

    pub fn attention_waiting(self) -> &'static str {
        if self.is_zh() {
            "等待输入"
        } else {
            "Waiting for input"
        }
    }

    pub fn attention_working(self) -> &'static str {
        if self.is_zh() {
            "运行中"
        } else {
            "Working"
        }
    }

    pub fn attention_unread(self) -> &'static str {
        if self.is_zh() {
            "未读"
        } else {
            "Unread"
        }
    }

    pub fn attention_idle(self) -> &'static str {
        if self.is_zh() {
            "空闲"
        } else {
            "Idle"
        }
    }

    pub fn locating_prompt(self) -> &'static str {
        if self.is_zh() {
            "定位中…"
        } else {
            "Locating…"
        }
    }

    pub fn prompt_not_in_terminal(self) -> &'static str {
        if self.is_zh() {
            "不在当前终端视野"
        } else {
            "Not in terminal"
        }
    }

    pub fn prompt_locate_failed(self) -> &'static str {
        if self.is_zh() {
            "定位失败"
        } else {
            "Locate failed"
        }
    }

    pub fn open_directory_title(self) -> &'static str {
        if self.is_zh() {
            "新建会话 — 选择目录"
        } else {
            "New session — Open Folder"
        }
    }

    pub fn open_folder_row(self) -> &'static str {
        if self.is_zh() {
            " + 打开目录… (^O)"
        } else {
            " + Open Folder… (^O)"
        }
    }

    pub fn weekday_label(self, weekday_from_mon_0: u32) -> &'static str {
        match (self.is_zh(), weekday_from_mon_0) {
            (true, 0) => "周一",
            (true, 1) => "周二",
            (true, 2) => "周三",
            (true, 3) => "周四",
            (true, 4) => "周五",
            (true, 5) => "周六",
            (true, 6) => "周日",
            (false, 0) => "Monday",
            (false, 1) => "Tuesday",
            (false, 2) => "Wednesday",
            (false, 3) => "Thursday",
            (false, 4) => "Friday",
            (false, 5) => "Saturday",
            (false, 6) => "Sunday",
            _ => "Older",
        }
    }

    pub fn update_available_label(self, version: &str) -> String {
        if self.is_zh() {
            format!("发现新版 v{version} · 点击升级")
        } else {
            format!("Update v{version} available · Click to upgrade")
        }
    }

    pub fn update_ready_label(self, version: &str) -> String {
        if self.is_zh() {
            format!("v{version} 已就绪 · 点击升级重启")
        } else {
            format!("v{version} ready · Click to upgrade & restart")
        }
    }

    pub fn plugins_title(self) -> &'static str {
        if self.is_zh() {
            "插件管理 (F8)"
        } else {
            "Plugins (F8)"
        }
    }

    pub fn plugins_hints(self) -> &'static str {
        if self.is_zh() {
            " Space 开关 · i 安装 · u 升级 · x 移除 · d 诊断修复 · r 刷新 · Esc 关闭"
        } else {
            " Space Toggle · i Install · u Upgrade · x Remove · d Doctor · r Refresh · Esc Close"
        }
    }

    pub fn all_agents_clear(self) -> &'static str {
        if self.is_zh() {
            "全部助手（清除）"
        } else {
            "All agents (Clear)"
        }
    }

    pub fn all_projects_clear(self) -> &'static str {
        if self.is_zh() {
            "全部项目（清除）"
        } else {
            "All projects (Clear)"
        }
    }

    pub fn startup_failed_headline(self, runtime: &str) -> String {
        if self.is_zh() {
            format!("{runtime} 启动失败并退出")
        } else {
            format!("{runtime} exited during startup")
        }
    }

    pub fn startup_last_output(self) -> &'static str {
        if self.is_zh() {
            "最近输出："
        } else {
            "Last output:"
        }
    }

    pub fn startup_no_output(self) -> &'static str {
        if self.is_zh() {
            "（无输出）"
        } else {
            "(no output captured)"
        }
    }

    pub fn startup_restart_hint(self) -> &'static str {
        if self.is_zh() {
            "修复环境后按 Enter 重新启动"
        } else {
            "Fix the environment and press Enter to retry"
        }
    }

    pub fn starting_pending(self, runtime: &str) -> String {
        if self.is_zh() {
            format!("正在启动 {runtime}…")
        } else {
            format!("Starting {runtime}…")
        }
    }

    pub fn footer_settings(self) -> &'static str {
        if self.is_zh() {
            "设置"
        } else {
            "Settings"
        }
    }

    pub fn footer_quit(self) -> &'static str {
        if self.is_zh() {
            "退出"
        } else {
            "Quit"
        }
    }

    pub fn settings_title(self) -> &'static str {
        if self.is_zh() {
            "设置"
        } else {
            "Settings"
        }
    }

    pub fn settings_theme_label(self) -> &'static str {
        if self.is_zh() {
            "外观主题"
        } else {
            "Appearance"
        }
    }

    pub fn settings_plugins_label(self) -> &'static str {
        if self.is_zh() {
            "插件管理"
        } else {
            "Plugins"
        }
    }

    pub fn smart_word(self) -> &'static str {
        if self.is_zh() {
            "智能"
        } else {
            "Smart"
        }
    }

    pub fn smart_staging_title(self) -> &'static str {
        if self.is_zh() {
            "新会话 · 整理中"
        } else {
            "New & Organizing"
        }
    }

    pub fn smart_pinned_active_title(self) -> &'static str {
        if self.is_zh() {
            "进行中"
        } else {
            "Active"
        }
    }

    pub fn smart_fallback_title(self) -> &'static str {
        if self.is_zh() {
            "近期其他"
        } else {
            "Recent Other"
        }
    }

    pub fn smart_show_more(self, hidden: usize) -> String {
        if self.is_zh() {
            format!("展开其余 {hidden} 条")
        } else {
            format!("Show {hidden} more")
        }
    }

    pub fn smart_show_less(self) -> &'static str {
        if self.is_zh() {
            "收起部分"
        } else {
            "Show less"
        }
    }

    pub fn smart_organizing_initial(self) -> &'static str {
        if self.is_zh() {
            "正在整理近期会话…"
        } else {
            "Organizing recent sessions…"
        }
    }

    pub fn smart_organizing_new(self, count: usize) -> String {
        if self.is_zh() {
            format!("正在归类 {count} 条新会话…")
        } else {
            format!("Organizing {count} new sessions…")
        }
    }

    pub fn smart_refreshing(self) -> &'static str {
        if self.is_zh() {
            "正在整理智能分组…"
        } else {
            "Refreshing Smart Groups…"
        }
    }

    pub fn smart_update_failed(self) -> &'static str {
        if self.is_zh() {
            "分组更新失败"
        } else {
            "Couldn't update smart groups"
        }
    }

    pub fn retry_word(self) -> &'static str {
        if self.is_zh() {
            "重试"
        } else {
            "Retry"
        }
    }
}
