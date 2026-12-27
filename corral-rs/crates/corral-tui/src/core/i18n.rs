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

impl UiLang {
    #[inline]
    pub const fn is_zh(self) -> bool {
        matches!(self, Self::Zh)
    }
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

    pub fn prompts_label(self) -> &'static str {
        match self {
            Self::En => "prompts",
            Self::Zh => "提示词",
            Self::Ja => "プロンプト",
        }
    }

    pub fn your_prompts_label(self) -> &'static str {
        match self {
            Self::En => "Your prompts",
            Self::Zh => "本会话提示词",
            Self::Ja => "このセッションのプロンプト",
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
            Self::En => "Plugins",
            Self::Zh => "插件管理",
            Self::Ja => "プラグイン",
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

    pub fn smart_pinned_active_title(self) -> &'static str {
        match self {
            Self::En => "Active",
            Self::Zh => "进行中",
            Self::Ja => "進行中",
        }
    }

    pub fn smart_fallback_title(self) -> &'static str {
        match self {
            Self::En => "Other",
            Self::Zh => "其他",
            Self::Ja => "その他",
        }
    }

    pub fn plugins_hints_with_open(self) -> &'static str {
        match self {
            Self::En => {
                " o Open Quotas · Space Toggle · u Upgrade · x Remove · d Doctor · r Refresh · Esc Close"
            }
            Self::Zh => " o 查看额度 · Space 开关 · u 升级 · x 移除 · d 诊断 · r 刷新 · Esc 关闭",
            Self::Ja => " o 残量表示 · Space 切替 · u 更新 · x 削除 · d 診断 · r 再読込 · Esc 閉じる",
        }
    }

    pub fn footer_quotas(self) -> &'static str {
        match self {
            Self::En => "Quotas",
            Self::Zh => "额度",
            Self::Ja => "クォータ",
        }
    }

    pub fn settings_quotas_label(self) -> &'static str {
        match self {
            Self::En => "Account Quotas",
            Self::Zh => "账号额度",
            Self::Ja => "アカウント残量",
        }
    }

    pub fn settings_quotas_value(self) -> &'static str {
        match self {
            Self::En => "Subswap ▸",
            Self::Zh => "Subswap ▸",
            Self::Ja => "Subswap ▸",
        }
    }

    pub fn quotas_title(self) -> &'static str {
        match self {
            Self::En => "Account Quotas",
            Self::Zh => "账号额度",
            Self::Ja => "アカウント残量",
        }
    }

    pub fn quotas_updated_just_now(self) -> &'static str {
        match self {
            Self::En => "Updated just now",
            Self::Zh => "刚刚更新",
            Self::Ja => "たった今更新",
        }
    }

    pub fn quotas_updated_minutes_ago(self, mins: i64) -> String {
        match self {
            Self::En => format!("Updated {mins}m ago"),
            Self::Zh => format!("{mins} 分钟前更新"),
            Self::Ja => format!("{mins}分前に更新"),
        }
    }

    pub fn quotas_updated_hours_ago(self, hours: i64) -> String {
        match self {
            Self::En => format!("Updated {hours}h ago"),
            Self::Zh => format!("{hours} 小时前更新"),
            Self::Ja => format!("{hours}時間前に更新"),
        }
    }

    pub fn quotas_auto_swap(self, pct: u8) -> String {
        match self {
            Self::En => format!("Auto-swap {pct}%"),
            Self::Zh => format!("自动切换 {pct}%"),
            Self::Ja => format!("自動切替 {pct}%"),
        }
    }

    pub fn quotas_metered_manual(self) -> &'static str {
        match self {
            Self::En => "metered · manual only",
            Self::Zh => "按量计费 · 手动切换",
            Self::Ja => "従量課金 · 手動切替",
        }
    }

    pub fn quotas_metered(self) -> &'static str {
        match self {
            Self::En => "metered",
            Self::Zh => "按量计费",
            Self::Ja => "従量課金",
        }
    }

    pub fn quotas_needs_attention(self) -> &'static str {
        match self {
            Self::En => "needs attention",
            Self::Zh => "需要关注",
            Self::Ja => "要確認",
        }
    }

    pub fn quotas_no_windows(self) -> &'static str {
        match self {
            Self::En => "no quota data",
            Self::Zh => "暂无额度数据",
            Self::Ja => "残量データなし",
        }
    }

    pub fn quotas_empty_title(self) -> &'static str {
        match self {
            Self::En => "No accounts configured in Subswap",
            Self::Zh => "Subswap 中暂无已配置账号",
            Self::Ja => "Subswap に登録されたアカウントがありません",
        }
    }

    pub fn quotas_empty_hint(self) -> &'static str {
        match self {
            Self::En => "Run `subswap add` in a terminal to add accounts.",
            Self::Zh => "可在终端运行 `subswap add` 添加账号。",
            Self::Ja => "ターミナルで `subswap add` を実行して追加してください。",
        }
    }

    pub fn quotas_not_installed_title(self) -> &'static str {
        match self {
            Self::En => "Subswap CLI is not installed",
            Self::Zh => "尚未安装 Subswap CLI",
            Self::Ja => "Subswap CLI が未インストールです",
        }
    }

    pub fn quotas_not_installed_hint(self) -> &'static str {
        match self {
            Self::En => "Press c to copy the install command, then r to retry.",
            Self::Zh => "按 c 复制安装命令，安装完成后按 r 重试。",
            Self::Ja => "c でインストールコマンドをコピーし、r で再試行できます。",
        }
    }

    pub fn quotas_error_title(self) -> &'static str {
        match self {
            Self::En => "Unable to load Subswap quotas",
            Self::Zh => "无法获取 Subswap 额度",
            Self::Ja => "Subswap 残量を読み込めません",
        }
    }

    pub fn quotas_retry_hint(self) -> &'static str {
        match self {
            Self::En => "Press r to retry.",
            Self::Zh => "按 r 重试。",
            Self::Ja => "r で再試行できます。",
        }
    }

    pub fn quotas_hint(self) -> &'static str {
        match self {
            Self::En => " ↑/↓ Scroll · r Refresh · Esc Close",
            Self::Zh => " ↑/↓ 滚动 · r 刷新 · Esc 关闭",
            Self::Ja => " ↑/↓ スクロール · r 更新 · Esc 閉じる",
        }
    }

    pub fn quotas_copied_install_toast(self) -> &'static str {
        match self {
            Self::En => "Copied install command",
            Self::Zh => "已复制安装命令",
            Self::Ja => "インストールコマンドをコピーしました",
        }
    }

    pub fn quotas_col_account(self) -> &'static str {
        match self {
            Self::En => "ACCOUNT",
            Self::Zh => "账号",
            Self::Ja => "アカウント",
        }
    }

    pub fn quotas_col_window(self) -> &'static str {
        match self {
            Self::En => "WIN",
            Self::Zh => "窗口",
            Self::Ja => "枠",
        }
    }

    pub fn quotas_col_remaining(self) -> &'static str {
        match self {
            Self::En => "REMAINING",
            Self::Zh => "剩余额度",
            Self::Ja => "残量",
        }
    }

    pub fn quotas_col_resets(self) -> &'static str {
        match self {
            Self::En => "RESETS",
            Self::Zh => "重置",
            Self::Ja => "リセット",
        }
    }

    pub fn quotas_key_scroll(self) -> &'static str {
        match self {
            Self::En => "Scroll",
            Self::Zh => "滚动",
            Self::Ja => "スクロール",
        }
    }

    pub fn quotas_key_refresh(self) -> &'static str {
        match self {
            Self::En => "Refresh",
            Self::Zh => "刷新",
            Self::Ja => "更新",
        }
    }

    pub fn quotas_key_close(self) -> &'static str {
        match self {
            Self::En => "Close",
            Self::Zh => "关闭",
            Self::Ja => "閉じる",
        }
    }

    pub fn chat_mode_label(self) -> &'static str {
        match self {
            Self::En => "Chat",
            Self::Zh => "聊天",
            Self::Ja => "チャット",
        }
    }

    pub fn tui_mode_label(self) -> &'static str {
        match self {
            Self::En => "TUI",
            Self::Zh => "终端",
            Self::Ja => "端末",
        }
    }

    pub fn switch_to_terminal_action(self) -> &'static str {
        match self {
            Self::En => "Switch to Agent Terminal",
            Self::Zh => "切换到 Agent 终端",
            Self::Ja => "Agent 端末に切り替え",
        }
    }

    pub fn switch_to_chat_action(self) -> &'static str {
        match self {
            Self::En => "Switch to Chat View",
            Self::Zh => "切换到聊天模式",
            Self::Ja => "チャット表示に切り替え",
        }
    }

    pub fn settings_default_view_label(self) -> &'static str {
        match self {
            Self::En => "Default view",
            Self::Zh => "默认视图",
            Self::Ja => "既定の表示",
        }
    }

    pub fn settings_show_activity_label(self) -> &'static str {
        match self {
            Self::En => "Agent activity",
            Self::Zh => "助手操作记录",
            Self::Ja => "ツール操作表示",
        }
    }

    pub fn settings_auto_collapse_turns_label(self) -> &'static str {
        match self {
            Self::En => "Auto-collapse steps",
            Self::Zh => "自动折叠已完成步骤",
            Self::Ja => "完了手順を自動折りたたみ",
        }
    }

    pub fn settings_coco_label(self) -> &'static str {
        match self {
            Self::En => "Coco assistant",
            Self::Zh => "Coco 个人助手",
            Self::Ja => "Coco アシスタント",
        }
    }

    pub fn toggle_collapse_on_label(self) -> &'static str {
        match self {
            Self::En => "On",
            Self::Zh => "开启",
            Self::Ja => "オン",
        }
    }

    pub fn toggle_collapse_off_label(self) -> &'static str {
        match self {
            Self::En => "Off",
            Self::Zh => "关闭",
            Self::Ja => "オフ",
        }
    }

    pub fn toggle_on_label(self) -> &'static str {
        match self {
            Self::En => "Shown",
            Self::Zh => "显示",
            Self::Ja => "表示",
        }
    }

    pub fn toggle_off_label(self) -> &'static str {
        match self {
            Self::En => "Hidden",
            Self::Zh => "隐藏",
            Self::Ja => "非表示",
        }
    }

    pub fn chat_composer_placeholder(self, runtime: &str) -> String {
        match self {
            Self::En => format!("Message {runtime}… (Enter send · Alt+Enter newline)"),
            Self::Zh => format!("给 {runtime} 发消息… (Enter 发送 · Alt+Enter 换行)"),
            Self::Ja => format!("{runtime} にメッセージ… (Enter 送信)"),
        }
    }

    pub fn chat_composer_short_placeholder(self, runtime: &str) -> String {
        match self {
            Self::En => format!("Message {runtime}…"),
            Self::Zh => format!("给 {runtime} 发消息…"),
            Self::Ja => format!("{runtime} へ入力…"),
        }
    }

    pub fn chat_external_readonly_hint(self) -> &'static str {
        match self {
            Self::En => "Running in another terminal · Read-only",
            Self::Zh => "正在外部终端运行 · 只读",
            Self::Ja => "外部ターミナルで実行中 · 読み取り専用",
        }
    }

    pub fn chat_model_label(self) -> &'static str {
        match self {
            Self::En => "Model",
            Self::Zh => "模型",
            Self::Ja => "モデル",
        }
    }

    pub fn chat_slash_model_desc(self) -> &'static str {
        match self {
            Self::En => "Switch model & reasoning effort",
            Self::Zh => "切换模型与推理强度",
            Self::Ja => "モデルと推論強度を切り替え",
        }
    }

    pub fn chat_stop_btn(self) -> &'static str {
        match self {
            Self::En => "■ Stop",
            Self::Zh => "■ 停止",
            Self::Ja => "■ 停止",
        }
    }

    pub fn chat_latest_btn(self) -> &'static str {
        match self {
            Self::En => "↓ Latest",
            Self::Zh => "↓ 回到最新",
            Self::Ja => "↓ 最新へ",
        }
    }

    pub fn chat_activity_working(self) -> &'static str {
        match self {
            Self::En => "Working…",
            Self::Zh => "处理中…",
            Self::Ja => "処理中…",
        }
    }

    pub fn chat_activity_waiting(self) -> &'static str {
        match self {
            Self::En => "Waiting for your reply",
            Self::Zh => "等待你的回复",
            Self::Ja => "返信待ち",
        }
    }

    pub fn chat_tool_steps_label(self, count: usize) -> String {
        match self {
            Self::En => {
                if count == 1 {
                    "1 step".to_string()
                } else {
                    format!("{count} steps")
                }
            }
            Self::Zh => format!("{count} 步操作"),
            Self::Ja => format!("{count} ステップ"),
        }
    }

    pub fn chat_turn_fold_label(self, duration_s: Option<f64>) -> String {
        if let Some(d) = duration_s.filter(|v| v.is_finite() && *v >= 0.0) {
            let secs = (d.round() as u64).max(1);
            let dur_str = if secs >= 3600 {
                let h = secs / 3600;
                let m = (secs % 3600) / 60;
                if m > 0 {
                    format!("{h}h {m}m")
                } else {
                    format!("{h}h")
                }
            } else if secs >= 60 {
                let m = secs / 60;
                let s = secs % 60;
                if s > 0 {
                    format!("{m}m {s}s")
                } else {
                    format!("{m}m")
                }
            } else {
                format!("{secs}s")
            };
            match self {
                Self::En => format!("Worked for {dur_str}"),
                Self::Zh => format!("用时 {dur_str}"),
                Self::Ja => format!("処理時間 {dur_str}"),
            }
        } else {
            match self {
                Self::En => "Steps".to_string(),
                Self::Zh => "执行过程".to_string(),
                Self::Ja => "実行経過".to_string(),
            }
        }
    }

    pub fn chat_turn_fold_collapse_label(self) -> &'static str {
        match self {
            Self::En => "Collapse",
            Self::Zh => "收起",
            Self::Ja => "折りたたむ",
        }
    }

    pub fn chat_tool_modal_title(self, count: usize) -> String {
        match self {
            Self::En => format!("Agent activity ({})", self.chat_tool_steps_label(count)),
            Self::Zh => format!("助手操作 ({})", self.chat_tool_steps_label(count)),
            Self::Ja => format!("操作履歴 ({})", self.chat_tool_steps_label(count)),
        }
    }

    pub fn chat_tool_back_label(self) -> &'static str {
        match self {
            Self::En => "← Back",
            Self::Zh => "← 返回列表",
            Self::Ja => "← 戻る",
        }
    }

    pub fn chat_tool_list_hint(self) -> &'static str {
        match self {
            Self::En => " ↑/↓ Select · Enter Details · y Copy · Esc Close",
            Self::Zh => " ↑/↓ 选择 · Enter 详情 · y 复制 · Esc 关闭",
            Self::Ja => " ↑/↓ 選択 · Enter 詳細 · y コピー · Esc 閉じる",
        }
    }

    pub fn chat_tool_detail_hint(self) -> &'static str {
        match self {
            Self::En => " ↑/↓ Scroll · y Copy · Esc Back",
            Self::Zh => " ↑/↓ 滚动 · y 复制 · Esc 返回",
            Self::Ja => " ↑/↓ スクロール · y コピー · Esc 戻る",
        }
    }

    pub fn chat_transcript_mode_hint(self) -> &'static str {
        match self {
            Self::En => "Browse: ↑/↓ Scroll · Tab Tools · i Type · Esc Sidebar",
            Self::Zh => "浏览中: ↑/↓ 滚动 · Tab 选工具 · i 输入 · Esc 侧栏",
            Self::Ja => "閲覧中: ↑/↓ スクロール · Tab ツール · i 入力 · Esc サイドバー",
        }
    }

    pub fn chat_question_title(self) -> &'static str {
        match self {
            Self::En => "Question",
            Self::Zh => "提问",
            Self::Ja => "質問",
        }
    }

    pub fn chat_question_submit(self) -> &'static str {
        match self {
            Self::En => "Submit",
            Self::Zh => "提交",
            Self::Ja => "送信",
        }
    }

    pub fn chat_question_sending(self) -> &'static str {
        match self {
            Self::En => "Sending…",
            Self::Zh => "提交中…",
            Self::Ja => "送信中…",
        }
    }

    pub fn chat_question_custom_placeholder(self) -> &'static str {
        match self {
            Self::En => "Type a custom answer…",
            Self::Zh => "输入自定义回答…",
            Self::Ja => "自由入力…",
        }
    }

    pub fn chat_question_note_placeholder(self) -> &'static str {
        match self {
            Self::En => "Add a note…",
            Self::Zh => "补充说明…",
            Self::Ja => "補足を入力…",
        }
    }

    pub fn chat_question_blocked_hint(self) -> &'static str {
        match self {
            Self::En => "Answer the active question first",
            Self::Zh => "请先回答上方提问",
            Self::Ja => "先に上の質問に回答してください",
        }
    }

    pub fn chat_question_sent(self) -> &'static str {
        match self {
            Self::En => "Answer submitted",
            Self::Zh => "已提交回答",
            Self::Ja => "回答を送信しました",
        }
    }

    pub fn chat_question_stale(self) -> &'static str {
        match self {
            Self::En => "This question is no longer active",
            Self::Zh => "该提问已失效",
            Self::Ja => "この質問は既に終了しています",
        }
    }

    pub fn chat_question_open_tui_hint(self) -> &'static str {
        match self {
            Self::En => "Switch to >_ TUI to answer",
            Self::Zh => "请切换到 >_ 终端模式作答",
            Self::Ja => ">_ 端末モードで回答してください",
        }
    }

    pub fn chat_question_keys_hint(self) -> &'static str {
        match self {
            Self::En => "↑/↓ · 1-9 · Tab Next · Ctrl+Enter Submit",
            Self::Zh => "↑/↓ 选择 · 1-9 快选 · Tab 切题 · Ctrl+Enter 提交",
            Self::Ja => "↑/↓ · 1-9 · Tab 次へ · Ctrl+Enter 送信",
        }
    }

    pub fn notification_kind_title(
        self,
        kind: crate::app::notifications::NotificationKind,
    ) -> &'static str {
        use crate::app::notifications::NotificationKind;
        match (self, kind) {
            (Self::En, NotificationKind::Completed) => "Work finished",
            (Self::Zh, NotificationKind::Completed) => "工作已完成",
            (Self::Ja, NotificationKind::Completed) => "処理が完了しました",
            (Self::En, NotificationKind::Waiting) => "Waiting for your reply",
            (Self::Zh, NotificationKind::Waiting) => "等待你的回复",
            (Self::Ja, NotificationKind::Waiting) => "返信を待っています",
            (Self::En, NotificationKind::Aborted) => "Work interrupted",
            (Self::Zh, NotificationKind::Aborted) => "工作已中断",
            (Self::Ja, NotificationKind::Aborted) => "処理が中断されました",
        }
    }

    pub fn notification_fallback_body(
        self,
        kind: crate::app::notifications::NotificationKind,
    ) -> &'static str {
        use crate::app::notifications::NotificationKind;
        match (self, kind) {
            (Self::En, NotificationKind::Completed) => "Session finished",
            (Self::Zh, NotificationKind::Completed) => "会话已完成",
            (Self::Ja, NotificationKind::Completed) => "セッションが完了しました",
            (Self::En, NotificationKind::Waiting) => "Assistant is waiting for your reply",
            (Self::Zh, NotificationKind::Waiting) => "助手正在等待你的回复",
            (Self::Ja, NotificationKind::Waiting) => "アシスタントが返信を待っています",
            (Self::En, NotificationKind::Aborted) => "Session stopped with an error",
            (Self::Zh, NotificationKind::Aborted) => "会话因错误已中断",
            (Self::Ja, NotificationKind::Aborted) => "エラーでセッションが中断されました",
        }
    }

    pub fn notification_session_missing(self) -> &'static str {
        match self {
            Self::En => "That session is no longer in the list",
            Self::Zh => "该会话已不在列表中",
            Self::Ja => "そのセッションはリストにありません",
        }
    }

    pub fn chat_image_fullscreen_btn(self, compact: bool) -> &'static str {
        match (self, compact) {
            (Self::En, false) => "Full screen",
            (Self::En, true) => "Full",
            (Self::Zh, false) => "全屏查看",
            (Self::Zh, true) => "全屏",
            (Self::Ja, _) => "全画面",
        }
    }

    pub fn chat_image_open_system_btn(self, compact: bool) -> &'static str {
        match (self, compact) {
            (Self::En, false) => "Open original",
            (Self::En, true) => "Open",
            (Self::Zh, false) => "打开原图",
            (Self::Zh, true) => "原图",
            (Self::Ja, false) => "元の画像",
            (Self::Ja, true) => "開く",
        }
    }

    pub fn search_placeholder(self) -> &'static str {
        match self {
            Self::En => "Search sessions & messages…",
            Self::Zh => "搜索会话标题与历史消息…",
            Self::Ja => "セッションと履歴を検索…",
        }
    }

    pub fn search_indexing_label(self) -> &'static str {
        match self {
            Self::En => "indexing",
            Self::Zh => "索引中",
            Self::Ja => "索引中",
        }
    }

    pub fn search_searching_label(self) -> &'static str {
        match self {
            Self::En => "searching…",
            Self::Zh => "检索中…",
            Self::Ja => "検索中…",
        }
    }

    pub fn search_matches_badge(self, count_str: &str, total: usize) -> String {
        match self {
            Self::En if total == 1 => format!("{count_str} session"),
            Self::En => format!("{count_str} sessions"),
            Self::Zh => format!("{count_str} 个会话"),
            Self::Ja => format!("{count_str} 件"),
        }
    }

    pub fn search_hit_count(self, n: usize) -> String {
        match self {
            Self::En if n == 1 => "1 hit".to_string(),
            Self::En => format!("{n} hits"),
            Self::Zh => format!("{n} 处"),
            Self::Ja => format!("{n} 件"),
        }
    }

    pub fn search_searching_empty(self) -> &'static str {
        match self {
            Self::En => "Searching full history…",
            Self::Zh => "正在检索完整历史…",
            Self::Ja => "履歴を検索中…",
        }
    }

    pub fn search_no_results(self) -> &'static str {
        match self {
            Self::En => "No matching sessions",
            Self::Zh => "未找到匹配的会话",
            Self::Ja => "一致するセッションがありません",
        }
    }

    pub fn search_no_results_hint(self) -> &'static str {
        match self {
            Self::En => "Try another keyword or press Esc to close",
            Self::Zh => "换个关键词试试，或按 Esc 关闭",
            Self::Ja => "別のキーワードを試すか Esc で閉じます",
        }
    }

    pub fn search_no_sessions(self) -> &'static str {
        match self {
            Self::En => "No sessions yet",
            Self::Zh => "暂无会话",
            Self::Ja => "セッションはまだありません",
        }
    }

    pub fn modal_hint_select(self) -> &'static str {
        match self {
            Self::En => "Select",
            Self::Zh => "选择",
            Self::Ja => "選択",
        }
    }

    pub fn modal_hint_open(self) -> &'static str {
        match self {
            Self::En => "Open",
            Self::Zh => "打开",
            Self::Ja => "開く",
        }
    }

    pub fn modal_hint_close(self) -> &'static str {
        match self {
            Self::En => "Close",
            Self::Zh => "关闭",
            Self::Ja => "閉じる",
        }
    }

    pub fn new_session_quick_start_header(self) -> &'static str {
        match self {
            Self::En => "QUICK START",
            Self::Zh => "快速启动",
            Self::Ja => "クイック起動",
        }
    }

    pub fn new_session_quick_start_hint(self) -> &'static str {
        match self {
            Self::En => "Tab · Right-click remove",
            Self::Zh => "Tab 切换 · 右键移除",
            Self::Ja => "Tab 切替 · 右クリック削除",
        }
    }

    pub fn new_session_filter_placeholder(self) -> &'static str {
        match self {
            Self::En => "Filter projects…",
            Self::Zh => "筛选项目…",
            Self::Ja => "プロジェクトを絞り込み…",
        }
    }

    pub fn new_session_assistant_header(self) -> &'static str {
        match self {
            Self::En => "ASSISTANT",
            Self::Zh => "选择助手",
            Self::Ja => "アシスタント",
        }
    }

    pub fn new_session_no_projects(self) -> &'static str {
        match self {
            Self::En => "No matching projects",
            Self::Zh => "无匹配项目",
            Self::Ja => "一致するプロジェクトなし",
        }
    }

    pub fn new_session_open_folder_label(self) -> &'static str {
        match self {
            Self::En => "+ Open Folder…",
            Self::Zh => "+ 打开目录…",
            Self::Ja => "+ フォルダを開く…",
        }
    }

    pub fn new_session_add_runtime_label(self) -> &'static str {
        match self {
            Self::En => "+ Custom runtime…",
            Self::Zh => "+ 自定义运行时…",
            Self::Ja => "+ カスタムランタイム…",
        }
    }

    pub fn new_session_hint_custom_runtime(self) -> &'static str {
        match self {
            Self::En => "Custom",
            Self::Zh => "自定义",
            Self::Ja => "カスタム",
        }
    }

    pub fn custom_runtime_title(self) -> &'static str {
        match self {
            Self::En => "Custom runtime",
            Self::Zh => "自定义运行时",
            Self::Ja => "カスタムランタイム",
        }
    }

    pub fn custom_runtime_field_id(self) -> &'static str {
        match self {
            Self::En => "Short name",
            Self::Zh => "短名",
            Self::Ja => "ショート名",
        }
    }

    pub fn custom_runtime_field_base(self) -> &'static str {
        match self {
            Self::En => "Base",
            Self::Zh => "底层",
            Self::Ja => "ベース",
        }
    }

    pub fn custom_runtime_field_model(self) -> &'static str {
        match self {
            Self::En => "Model",
            Self::Zh => "模型",
            Self::Ja => "モデル",
        }
    }

    pub fn custom_runtime_field_effort(self) -> &'static str {
        match self {
            Self::En => "Effort",
            Self::Zh => "思考",
            Self::Ja => "推論",
        }
    }

    pub fn custom_runtime_field_name(self) -> &'static str {
        match self {
            Self::En => "Label",
            Self::Zh => "显示名",
            Self::Ja => "表示名",
        }
    }

    pub fn custom_runtime_field_args(self) -> &'static str {
        match self {
            Self::En => "Args",
            Self::Zh => "参数",
            Self::Ja => "引数",
        }
    }

    pub fn custom_runtime_save_label(self) -> &'static str {
        match self {
            Self::En => "Save",
            Self::Zh => "保存",
            Self::Ja => "保存",
        }
    }

    pub fn custom_runtime_effort_default(self) -> &'static str {
        match self {
            Self::En => "Default",
            Self::Zh => "默认",
            Self::Ja => "デフォルト",
        }
    }

    pub fn custom_runtime_hint_field(self) -> &'static str {
        match self {
            Self::En => "Field",
            Self::Zh => "切换项",
            Self::Ja => "項目",
        }
    }

    pub fn custom_runtime_hint_pick(self) -> &'static str {
        match self {
            Self::En => "Pick",
            Self::Zh => "选择",
            Self::Ja => "選択",
        }
    }

    pub fn custom_runtime_hint_fill(self) -> &'static str {
        match self {
            Self::En => "Fill",
            Self::Zh => "填入",
            Self::Ja => "補完",
        }
    }

    pub fn custom_runtime_hint_delete(self) -> &'static str {
        match self {
            Self::En => "Delete",
            Self::Zh => "删除",
            Self::Ja => "削除",
        }
    }

    pub fn custom_runtime_optional_placeholder(self) -> &'static str {
        match self {
            Self::En => "optional",
            Self::Zh => "可选",
            Self::Ja => "任意",
        }
    }

    pub fn custom_runtime_edit_title(self) -> &'static str {
        match self {
            Self::En => "Edit custom runtime",
            Self::Zh => "编辑自定义运行时",
            Self::Ja => "カスタムランタイムを編集",
        }
    }

    pub fn custom_runtime_step_base_title(self) -> &'static str {
        match self {
            Self::En => "Choose runtime",
            Self::Zh => "选择底层运行时",
            Self::Ja => "ランタイムを選択",
        }
    }

    pub fn custom_runtime_step_model_title(self) -> &'static str {
        match self {
            Self::En => "Choose model",
            Self::Zh => "选择模型与思考强度",
            Self::Ja => "モデルと推論を選択",
        }
    }

    pub fn custom_runtime_step_name_title(self) -> &'static str {
        match self {
            Self::En => "Name custom runtime",
            Self::Zh => "命名自定义运行时",
            Self::Ja => "ショート名を設定",
        }
    }

    pub fn custom_runtime_filter_placeholder(self) -> &'static str {
        match self {
            Self::En => "Filter or type model ID…",
            Self::Zh => "筛选或输入模型 ID…",
            Self::Ja => "モデルを検索または入力…",
        }
    }

    pub fn custom_runtime_reasoning_header(self) -> &'static str {
        match self {
            Self::En => "Reasoning",
            Self::Zh => "思考强度",
            Self::Ja => "推論",
        }
    }

    pub fn custom_runtime_use_custom_model(self) -> &'static str {
        match self {
            Self::En => "Use model",
            Self::Zh => "使用模型",
            Self::Ja => "モデルを使用",
        }
    }

    pub fn custom_runtime_empty_model_hint(self) -> &'static str {
        match self {
            Self::En => "Type a model ID and press Enter",
            Self::Zh => "输入模型 ID 后按 Enter",
            Self::Ja => "モデル ID を入力して Enter",
        }
    }

    pub fn custom_runtime_loading_models(self) -> &'static str {
        match self {
            Self::En => "Loading models… (or type a model ID)",
            Self::Zh => "正在加载模型…（也可直接输入模型 ID）",
            Self::Ja => "モデルを読み込み中…（直接入力可）",
        }
    }

    pub fn custom_runtime_hint_next(self) -> &'static str {
        match self {
            Self::En => "Next",
            Self::Zh => "下一步",
            Self::Ja => "次へ",
        }
    }

    pub fn custom_runtime_hint_back(self) -> &'static str {
        match self {
            Self::En => "Back",
            Self::Zh => "返回",
            Self::Ja => "戻る",
        }
    }

    pub fn custom_runtime_hint_column(self) -> &'static str {
        match self {
            Self::En => "Column",
            Self::Zh => "切列",
            Self::Ja => "列切替",
        }
    }

    pub fn custom_runtime_hint_clear(self) -> &'static str {
        match self {
            Self::En => "Clear",
            Self::Zh => "清空",
            Self::Ja => "クリア",
        }
    }

    pub fn custom_runtime_hint_next_or_done(self) -> &'static str {
        match self {
            Self::En => "Confirm",
            Self::Zh => "确认",
            Self::Ja => "決定",
        }
    }

    pub fn new_session_hint_edit_runtime(self) -> &'static str {
        match self {
            Self::En => "Edit",
            Self::Zh => "编辑",
            Self::Ja => "編集",
        }
    }

    pub fn new_session_hint_column(self) -> &'static str {
        match self {
            Self::En => "Column",
            Self::Zh => "切换栏",
            Self::Ja => "列切替",
        }
    }

    pub fn new_session_hint_folder(self) -> &'static str {
        match self {
            Self::En => "Folder",
            Self::Zh => "目录",
            Self::Ja => "フォルダ",
        }
    }

    pub fn new_session_hint_launch(self) -> &'static str {
        match self {
            Self::En => "Launch",
            Self::Zh => "启动",
            Self::Ja => "起動",
        }
    }

    pub fn new_session_hint_cancel(self) -> &'static str {
        match self {
            Self::En => "Cancel",
            Self::Zh => "取消",
            Self::Ja => "キャンセル",
        }
    }

    pub fn open_folder_path_label(self) -> &'static str {
        match self {
            Self::En => "Path",
            Self::Zh => "路径",
            Self::Ja => "パス",
        }
    }

    pub fn open_folder_tilde_hint(self) -> &'static str {
        match self {
            Self::En => "supports ~",
            Self::Zh => "支持 ~",
            Self::Ja => "~ 対応",
        }
    }

    pub fn open_folder_hint_switch(self) -> &'static str {
        match self {
            Self::En => "Input/Tree",
            Self::Zh => "输入/目录",
            Self::Ja => "入力/一覧",
        }
    }

    pub fn open_folder_hint_fold(self) -> &'static str {
        match self {
            Self::En => "Fold",
            Self::Zh => "折叠",
            Self::Ja => "開閉",
        }
    }

    pub fn open_folder_hint_select(self) -> &'static str {
        match self {
            Self::En => "Select",
            Self::Zh => "确认",
            Self::Ja => "選択",
        }
    }

    pub fn open_folder_hint_back(self) -> &'static str {
        match self {
            Self::En => "Back",
            Self::Zh => "返回",
            Self::Ja => "戻る",
        }
    }
}
