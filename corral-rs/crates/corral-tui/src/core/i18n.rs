//! Lightweight English / Simplified Chinese / Japanese localization for `corral-tui-rs`.
//!
//! Resolution order at startup:
//! 1. Explicit `CORRAL_LANG` / `SC_LANG` environment override (if recognized).
//! 2. Persisted manual preference from Settings (`ui_lang` in `layout_meta`).
//! 3. System locale (`LC_ALL` / `LC_MESSAGES` / `LANG`), falling back to English.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiLang {
    En,
    Zh,
    Ja,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiLangPref {
    #[default]
    Auto,
    En,
    Zh,
    Ja,
}

impl UiLangPref {
    pub const ALL: [Self; 4] = [Self::Auto, Self::En, Self::Zh, Self::Ja];

    pub fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::En => 1,
            Self::Zh => 2,
            Self::Ja => 3,
        }
    }

    pub fn as_storage_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::En => "en",
            Self::Zh => "zh",
            Self::Ja => "ja",
        }
    }

    pub fn from_storage_str(val: &str) -> Self {
        let v = val.trim().to_ascii_lowercase();
        if v.starts_with("zh") {
            Self::Zh
        } else if v.starts_with("ja") {
            Self::Ja
        } else if v.starts_with("en") {
            Self::En
        } else {
            Self::Auto
        }
    }

    pub fn resolve(self) -> UiLang {
        match self {
            Self::Auto => UiLang::detect_system(),
            Self::En => UiLang::En,
            Self::Zh => UiLang::Zh,
            Self::Ja => UiLang::Ja,
        }
    }
}

impl UiLang {
    pub fn parse_code(val: &str) -> Option<Self> {
        let v = val.trim().to_ascii_lowercase();
        if v.is_empty() {
            return None;
        }
        if v.starts_with("zh") {
            return Some(Self::Zh);
        }
        if v.starts_with("ja") {
            return Some(Self::Ja);
        }
        if v.starts_with("en") || v == "c" || v == "posix" {
            return Some(Self::En);
        }
        None
    }

    pub fn detect_env_override() -> Option<Self> {
        for var in ["CORRAL_LANG", "SC_LANG"] {
            if let Ok(val) = std::env::var(var) {
                if let Some(lang) = Self::parse_code(&val) {
                    return Some(lang);
                }
            }
        }
        None
    }

    pub fn detect_system() -> Self {
        for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(var) {
                if let Some(lang) = Self::parse_code(&val) {
                    return lang;
                }
            }
        }
        Self::En
    }

    pub fn detect() -> Self {
        Self::detect_env_override().unwrap_or_else(Self::detect_system)
    }

    pub fn resolve_startup(pref: UiLangPref) -> Self {
        Self::detect_env_override().unwrap_or_else(|| pref.resolve())
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Zh => "简体中文",
            Self::Ja => "日本語",
        }
    }

    pub fn new_session(self) -> &'static str {
        match self {
            Self::En => "New session",
            Self::Zh => "新建会话",
            Self::Ja => "新規セッション",
        }
    }

    pub fn filter_placeholder(self) -> &'static str {
        match self {
            Self::En => "Filter sessions",
            Self::Zh => "筛选会话：项目、标题",
            Self::Ja => "セッションを絞り込み",
        }
    }

    pub fn agent_prefix(self) -> &'static str {
        match self {
            Self::En => "Agent",
            Self::Zh => "助手",
            Self::Ja => "AI",
        }
    }

    pub fn project_prefix(self) -> &'static str {
        match self {
            Self::En => "Project",
            Self::Zh => "项目",
            Self::Ja => "場所",
        }
    }

    pub fn all_word(self) -> &'static str {
        match self {
            Self::En => "All",
            Self::Zh => "全部",
            Self::Ja => "すべて",
        }
    }

    pub fn focus_word(self) -> &'static str {
        match self {
            Self::En => "Focus",
            Self::Zh => "关注",
            Self::Ja => "注目",
        }
    }

    pub fn active_word(self) -> &'static str {
        match self {
            Self::En => "Active",
            Self::Zh => "活跃",
            Self::Ja => "稼働中",
        }
    }

    pub fn new_pane_label(self) -> &'static str {
        match self {
            Self::En => "+ New pane",
            Self::Zh => "+ 新分屏",
            Self::Ja => "+ 新規ペイン",
        }
    }

    pub fn terminal_label(self) -> &'static str {
        match self {
            Self::En => "Terminal",
            Self::Zh => "终端",
            Self::Ja => "ターミナル",
        }
    }

    pub fn split_view(self) -> &'static str {
        match self {
            Self::En => "Split view",
            Self::Zh => "分屏",
            Self::Ja => "分割表示",
        }
    }

    pub fn pinned_label(self) -> &'static str {
        match self {
            Self::En => "Pinned↑",
            Self::Zh => "置顶↑",
            Self::Ja => "ピン留め↑",
        }
    }

    pub fn today_label(self) -> &'static str {
        match self {
            Self::En => "Today↑",
            Self::Zh => "今天↑",
            Self::Ja => "今日↑",
        }
    }

    pub fn yesterday_label(self) -> &'static str {
        match self {
            Self::En => "Yesterday↑",
            Self::Zh => "昨天↑",
            Self::Ja => "昨日↑",
        }
    }

    pub fn pinned_section_name(self) -> &'static str {
        match self {
            Self::En => "Pinned",
            Self::Zh => "置顶",
            Self::Ja => "ピン留め",
        }
    }

    pub fn today_section_name(self) -> &'static str {
        match self {
            Self::En => "Today",
            Self::Zh => "今天",
            Self::Ja => "今日",
        }
    }

    pub fn yesterday_section_name(self) -> &'static str {
        match self {
            Self::En => "Yesterday",
            Self::Zh => "昨天",
            Self::Ja => "昨日",
        }
    }

    pub fn older_section_name(self) -> &'static str {
        match self {
            Self::En => "Older",
            Self::Zh => "更早",
            Self::Ja => "それ以前",
        }
    }

    pub fn older_count(self, count: usize) -> String {
        match self {
            Self::En if count == 1 => "Older · 1 session".to_string(),
            Self::En => format!("Older · {count} sessions"),
            Self::Zh => format!("更早 · {count} 个会话"),
            Self::Ja => format!("それ以前 · {count} 件"),
        }
    }

    pub fn older_hint(self, expanded: bool) -> &'static str {
        match (self, expanded) {
            (Self::En, true) => "Space / Enter to collapse",
            (Self::En, false) => "Space / Enter to expand",
            (Self::Zh, true) => "Space / Enter 收起",
            (Self::Zh, false) => "Space / Enter 展开",
            (Self::Ja, true) => "Space / Enter で折りたたむ",
            (Self::Ja, false) => "Space / Enter で展開",
        }
    }

    pub fn sessions_count(self, count: usize) -> String {
        match self {
            Self::En if count == 1 => "1 session".to_string(),
            Self::En => format!("{count} sessions"),
            Self::Zh => format!("{count} 个会话"),
            Self::Ja => format!("{count} 件のセッション"),
        }
    }

    pub fn group_all_read(self, count: usize) -> String {
        match self {
            Self::En => format!("{count} read"),
            Self::Zh => format!("{count} 已读"),
            Self::Ja => format!("{count} 既読"),
        }
    }

    pub fn footer_new(self) -> &'static str {
        match self {
            Self::En => "New",
            Self::Zh => "新建",
            Self::Ja => "新規",
        }
    }

    pub fn footer_search(self) -> &'static str {
        match self {
            Self::En => "Search",
            Self::Zh => "搜索",
            Self::Ja => "検索",
        }
    }

    pub fn footer_pin(self) -> &'static str {
        match self {
            Self::En => "Pin",
            Self::Zh => "置顶",
            Self::Ja => "ピン留め",
        }
    }

    pub fn footer_actions(self) -> &'static str {
        match self {
            Self::En => "Actions",
            Self::Zh => "操作",
            Self::Ja => "操作",
        }
    }

    pub fn loading_conversation(self) -> &'static str {
        match self {
            Self::En => "Loading conversation…",
            Self::Zh => "正在加载对话…",
            Self::Ja => "会話を読み込み中…",
        }
    }

    pub fn preview_resume(self) -> (&'static str, &'static str) {
        match self {
            Self::En => ("Click to resume", "Resume"),
            Self::Zh => ("点击恢复会话", "恢复"),
            Self::Ja => ("クリックで再開", "再開"),
        }
    }

    pub fn your_prompts(self, count: usize) -> String {
        match self {
            Self::En => format!("Your prompts ({count})"),
            Self::Zh => format!("本会话提示词（{count}）"),
            Self::Ja => format!("このセッションのプロンプト（{count}）"),
        }
    }

    pub fn prompts_short(self, count: usize) -> String {
        match self {
            Self::En if count == 1 => "1 prompt".to_string(),
            Self::En => format!("{count} prompts"),
            Self::Zh => format!("{count} 条提示词"),
            Self::Ja => format!("プロンプト {count} 件"),
        }
    }

    pub fn back_to_latest(self) -> &'static str {
        match self {
            Self::En => "↓ Back to latest",
            Self::Zh => "↓ 回到最新",
            Self::Ja => "↓ 最新へ戻る",
        }
    }

    pub fn hud_collapse_hint(self) -> &'static str {
        match self {
            Self::En => "Click header to collapse",
            Self::Zh => "点标题收起",
            Self::Ja => "タイトルをクリックして折りたたむ",
        }
    }

    pub fn first_label(self) -> &'static str {
        match self {
            Self::En => "First  ",
            Self::Zh => "最初 ",
            Self::Ja => "最初 ",
        }
    }

    pub fn latest_label(self) -> &'static str {
        match self {
            Self::En => "Latest ",
            Self::Zh => "最近 ",
            Self::Ja => "最新 ",
        }
    }

    pub fn session_actions_title(self) -> &'static str {
        match self {
            Self::En => "Session actions",
            Self::Zh => "会话操作",
            Self::Ja => "セッション操作",
        }
    }

    pub fn delete_session_title(self) -> &'static str {
        match self {
            Self::En => "Delete session",
            Self::Zh => "删除会话",
            Self::Ja => "セッションを削除",
        }
    }

    pub fn delete_group_title(self) -> &'static str {
        match self {
            Self::En => "Delete session group",
            Self::Zh => "删除分屏会话组",
            Self::Ja => "分割グループを削除",
        }
    }

    pub fn empty_no_sessions(self) -> &'static str {
        match self {
            Self::En => {
                "No sessions yet. Press Ctrl+N to start a new session, or open Terminal from + New pane."
            }
            Self::Zh => "暂无会话。按 Ctrl+N 新建会话，或点击右上角 + 新分屏 打开终端。",
            Self::Ja => {
                "セッションがありません。Ctrl+N で新規作成するか、+ 新規ペイン からターミナルを開いてください。"
            }
        }
    }

    pub fn empty_pick_session(self) -> &'static str {
        match self {
            Self::En => {
                "Pick a session on the left, press Ctrl+F to search, Ctrl+T for actions, or Ctrl+N for a new session."
            }
            Self::Zh => "在左侧选择会话，或按 Ctrl+F 搜索、Ctrl+T 打开操作、Ctrl+N 新建会话。",
            Self::Ja => {
                "左側からセッションを選択するか、Ctrl+F で検索、Ctrl+T で操作、Ctrl+N で新規作成できます。"
            }
        }
    }

    pub fn running_hosted(self) -> &'static str {
        match self {
            Self::En => "Hosted",
            Self::Zh => "托管中",
            Self::Ja => "管理中",
        }
    }

    pub fn running_external(self) -> &'static str {
        match self {
            Self::En => "Running externally",
            Self::Zh => "外部终端运行中",
            Self::Ja => "外部ターミナルで実行中",
        }
    }

    pub fn ended_status(self) -> &'static str {
        match self {
            Self::En => "Ended",
            Self::Zh => "已结束",
            Self::Ja => "終了",
        }
    }

    pub fn attention_waiting(self) -> &'static str {
        match self {
            Self::En => "Waiting for input",
            Self::Zh => "等待输入",
            Self::Ja => "入力待ち",
        }
    }

    pub fn attention_working(self) -> &'static str {
        match self {
            Self::En => "Working",
            Self::Zh => "运行中",
            Self::Ja => "実行中",
        }
    }

    pub fn attention_unread(self) -> &'static str {
        match self {
            Self::En => "Unread",
            Self::Zh => "未读",
            Self::Ja => "未読",
        }
    }

    pub fn attention_idle(self) -> &'static str {
        match self {
            Self::En => "Idle",
            Self::Zh => "空闲",
            Self::Ja => "待機中",
        }
    }

    pub fn locating_prompt(self) -> &'static str {
        match self {
            Self::En => "Locating…",
            Self::Zh => "定位中…",
            Self::Ja => "位置を検索中…",
        }
    }

    pub fn prompt_not_in_terminal(self) -> &'static str {
        match self {
            Self::En => "Not in terminal",
            Self::Zh => "不在当前终端视野",
            Self::Ja => "現在のターミナル表示外です",
        }
    }

    pub fn prompt_locate_failed(self) -> &'static str {
        match self {
            Self::En => "Locate failed",
            Self::Zh => "定位失败",
            Self::Ja => "位置の取得に失敗しました",
        }
    }

    pub fn open_directory_title(self) -> &'static str {
        match self {
            Self::En => "New session — Open Folder",
            Self::Zh => "新建会话 — 选择目录",
            Self::Ja => "新規セッション — フォルダを開く",
        }
    }

    pub fn open_folder_row(self) -> &'static str {
        match self {
            Self::En => " + Open Folder… (^O)",
            Self::Zh => " + 打开目录… (^O)",
            Self::Ja => " + フォルダを開く… (^O)",
        }
    }

    pub fn weekday_label(self, weekday_from_mon_0: u32) -> &'static str {
        match (self, weekday_from_mon_0) {
            (Self::En, 0) => "Monday",
            (Self::En, 1) => "Tuesday",
            (Self::En, 2) => "Wednesday",
            (Self::En, 3) => "Thursday",
            (Self::En, 4) => "Friday",
            (Self::En, 5) => "Saturday",
            (Self::En, 6) => "Sunday",
            (Self::Zh, 0) => "周一",
            (Self::Zh, 1) => "周二",
            (Self::Zh, 2) => "周三",
            (Self::Zh, 3) => "周四",
            (Self::Zh, 4) => "周五",
            (Self::Zh, 5) => "周六",
            (Self::Zh, 6) => "周日",
            (Self::Ja, 0) => "月曜日",
            (Self::Ja, 1) => "火曜日",
            (Self::Ja, 2) => "水曜日",
            (Self::Ja, 3) => "木曜日",
            (Self::Ja, 4) => "金曜日",
            (Self::Ja, 5) => "土曜日",
            (Self::Ja, 6) => "日曜日",
            (Self::En, _) => "Older",
            (Self::Zh, _) => "更早",
            (Self::Ja, _) => "それ以前",
        }
    }

    pub fn update_available_label(self, version: &str) -> String {
        match self {
            Self::En => format!("Update v{version} available · Click to upgrade"),
            Self::Zh => format!("发现新版 v{version} · 点击升级"),
            Self::Ja => format!("新バージョン v{version} あり · クリックで更新"),
        }
    }

    pub fn update_ready_label(self, version: &str) -> String {
        match self {
            Self::En => format!("v{version} ready · Click to upgrade & restart"),
            Self::Zh => format!("v{version} 已就绪 · 点击升级重启"),
            Self::Ja => format!("v{version} 準備完了 · クリックで更新して再起動"),
        }
    }

    pub fn plugins_title(self) -> &'static str {
        match self {
            Self::En => "Plugins (F8)",
            Self::Zh => "插件管理 (F8)",
            Self::Ja => "プラグイン (F8)",
        }
    }

    pub fn plugins_hints(self) -> &'static str {
        match self {
            Self::En => {
                " Space Toggle · i Install · u Upgrade · x Remove · d Doctor · r Refresh · Esc Close"
            }
            Self::Zh => " Space 开关 · i 安装 · u 升级 · x 移除 · d 诊断修复 · r 刷新 · Esc 关闭",
            Self::Ja => " Space 切替 · i 追加 · u 更新 · x 削除 · d 診断 · r 再読込 · Esc 閉じる",
        }
    }

    pub fn all_agents_clear(self) -> &'static str {
        match self {
            Self::En => "All agents (Clear)",
            Self::Zh => "全部助手（清除）",
            Self::Ja => "すべてのエージェント（解除）",
        }
    }

    pub fn all_projects_clear(self) -> &'static str {
        match self {
            Self::En => "All projects (Clear)",
            Self::Zh => "全部项目（清除）",
            Self::Ja => "すべてのプロジェクト（解除）",
        }
    }

    pub fn startup_failed_headline(self, runtime: &str) -> String {
        match self {
            Self::En => format!("{runtime} exited during startup"),
            Self::Zh => format!("{runtime} 启动失败并退出"),
            Self::Ja => format!("{runtime} の起動中に終了しました"),
        }
    }

    pub fn startup_last_output(self) -> &'static str {
        match self {
            Self::En => "Last output:",
            Self::Zh => "最近输出：",
            Self::Ja => "直前の出力：",
        }
    }

    pub fn startup_no_output(self) -> &'static str {
        match self {
            Self::En => "(no output captured)",
            Self::Zh => "（无输出）",
            Self::Ja => "（出力なし）",
        }
    }

    pub fn startup_restart_hint(self) -> &'static str {
        match self {
            Self::En => "Fix the environment and press Enter to retry",
            Self::Zh => "修复环境后按 Enter 重新启动",
            Self::Ja => "環境を修正して Enter で再試行",
        }
    }

    pub fn starting_pending(self, runtime: &str) -> String {
        match self {
            Self::En => format!("Starting {runtime}…"),
            Self::Zh => format!("正在启动 {runtime}…"),
            Self::Ja => format!("{runtime} を起動中…"),
        }
    }

    pub fn footer_settings(self) -> &'static str {
        match self {
            Self::En => "Settings",
            Self::Zh => "设置",
            Self::Ja => "設定",
        }
    }

    pub fn footer_quit(self) -> &'static str {
        match self {
            Self::En => "Quit",
            Self::Zh => "退出",
            Self::Ja => "終了",
        }
    }

    pub fn settings_title(self) -> &'static str {
        match self {
            Self::En => "Settings",
            Self::Zh => "设置",
            Self::Ja => "設定",
        }
    }

    pub fn settings_theme_label(self) -> &'static str {
        match self {
            Self::En => "Appearance",
            Self::Zh => "外观主题",
            Self::Ja => "外観",
        }
    }

    pub fn settings_theme_value(self, is_dark: bool) -> &'static str {
        match (self, is_dark) {
            (Self::En, true) => "Dark · Enter to toggle",
            (Self::En, false) => "Light · Enter to toggle",
            (Self::Zh, true) => "深色 · 回车切换",
            (Self::Zh, false) => "浅色 · 回车切换",
            (Self::Ja, true) => "ダーク · Enter で切替",
            (Self::Ja, false) => "ライト · Enter で切替",
        }
    }

    pub fn settings_language_label(self) -> &'static str {
        match self {
            Self::En => "Language",
            Self::Zh => "界面语言",
            Self::Ja => "言語",
        }
    }

    pub fn settings_language_value(self, pref: UiLangPref) -> String {
        match pref {
            UiLangPref::Auto => {
                let sys = UiLang::detect_system();
                match self {
                    Self::En => format!("Auto ({})", sys.native_name()),
                    Self::Zh => format!("跟随系统（{}）", sys.native_name()),
                    Self::Ja => format!("自動（{}）", sys.native_name()),
                }
            }
            UiLangPref::En => Self::En.native_name().to_string(),
            UiLangPref::Zh => Self::Zh.native_name().to_string(),
            UiLangPref::Ja => Self::Ja.native_name().to_string(),
        }
    }

    pub fn settings_language_row_value(self, pref: UiLangPref) -> String {
        format!("{} ▸", self.settings_language_value(pref))
    }

    pub fn settings_language_picker_hint(self) -> &'static str {
        match self {
            Self::En => " ↑/↓ Select · Enter Confirm · Esc Back",
            Self::Zh => " ↑/↓ 选择 · Enter 确认 · Esc 返回",
            Self::Ja => " ↑/↓ 選択 · Enter 決定 · Esc 戻る",
        }
    }

    pub fn settings_language_toast(self, pref: UiLangPref) -> String {
        let val = self.settings_language_value(pref);
        match self {
            Self::En => format!("Language: {val}"),
            Self::Zh => format!("界面语言：{val}"),
            Self::Ja => format!("言語：{val}"),
        }
    }

    pub fn settings_plugins_label(self) -> &'static str {
        match self {
            Self::En => "Plugins",
            Self::Zh => "插件管理",
            Self::Ja => "プラグイン",
        }
    }

    pub fn settings_plugins_value(self) -> &'static str {
        match self {
            Self::En => "Manage official & local plugins",
            Self::Zh => "管理官方与本地插件",
            Self::Ja => "公式・ローカルプラグインを管理",
        }
    }

    pub fn settings_hint(self) -> &'static str {
        match self {
            Self::En => " ↑/↓ Select · Enter Confirm · Esc Close",
            Self::Zh => " ↑/↓ 选择 · Enter 确认 · Esc 关闭",
            Self::Ja => " ↑/↓ 選択 · Enter 決定 · Esc 閉じる",
        }
    }

    pub fn theme_toast(self, is_dark: bool) -> &'static str {
        match (self, is_dark) {
            (Self::En, true) => "Dark theme",
            (Self::En, false) => "Light theme",
            (Self::Zh, true) => "已切换为深色主题",
            (Self::Zh, false) => "已切换为浅色主题",
            (Self::Ja, true) => "ダークテーマに切り替えました",
            (Self::Ja, false) => "ライトテーマに切り替えました",
        }
    }

    pub fn smart_word(self) -> &'static str {
        match self {
            Self::En => "Smart",
            Self::Zh => "智能",
            Self::Ja => "スマート",
        }
    }

    pub fn smart_staging_title(self) -> &'static str {
        match self {
            Self::En => "New & Organizing",
            Self::Zh => "新会话 · 整理中",
            Self::Ja => "新規・整理中",
        }
    }

    pub fn smart_pinned_active_title(self) -> &'static str {
        match self {
            Self::En => "Active",
            Self::Zh => "进行中",
            Self::Ja => "進行中",
        }
    }

    pub fn smart_fallback_title(self) -> &'static str {
        match self {
            Self::En => "Recent Other",
            Self::Zh => "近期其他",
            Self::Ja => "最近のその他",
        }
    }

    pub fn smart_show_more(self, hidden: usize) -> String {
        match self {
            Self::En => format!("Show {hidden} more"),
            Self::Zh => format!("展开其余 {hidden} 条"),
            Self::Ja => format!("ほか {hidden} 件を表示"),
        }
    }

    pub fn smart_show_less(self) -> &'static str {
        match self {
            Self::En => "Show less",
            Self::Zh => "收起部分",
            Self::Ja => "表示を減らす",
        }
    }

    pub fn smart_organizing_initial(self) -> &'static str {
        match self {
            Self::En => "Organizing recent sessions…",
            Self::Zh => "正在整理近期会话…",
            Self::Ja => "最近のセッションを整理中…",
        }
    }

    pub fn smart_organizing_new(self, count: usize) -> String {
        match self {
            Self::En => format!("Organizing {count} new sessions…"),
            Self::Zh => format!("正在归类 {count} 条新会话…"),
            Self::Ja => format!("新しいセッション {count} 件を分類中…"),
        }
    }

    pub fn smart_refreshing(self) -> &'static str {
        match self {
            Self::En => "Refreshing Smart Groups…",
            Self::Zh => "正在整理智能分组…",
            Self::Ja => "スマートグループを更新中…",
        }
    }
}
