//! Pure TEA `Action` (inputs) and `Effect` (side-effect intents) definitions.
//!
//! Keeping all IO/tmux/SQLite side effects out of `AppState::update()` makes the
//! entire state machine 100% deterministic and unit-testable without a terminal.

use crate::app::modal::{PluginRow, SearchHit};
use crate::core::theme::ThemeMode;
use crate::infra::data::{ConversationMessage, PaneViewMode, SessionItem, WorkspaceData};
use crate::infra::interactive_update::{InstallGate, ReadyToRestart, UpdatePhase, UpdateResult};
use crate::infra::quotas::QuotaFetchResult;
use crate::infra::smartlist::SmartListSnapshot;
use crate::infra::tmux::PaneState;
use crate::infra::updater::UpdateOffer;
use crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionConvStamp {
    pub path: String,
    pub mtime_bits: u64,
    pub loop_count: Option<u64>,
    pub last_user_msg: String,
    pub last_agent_msg: String,
}

impl SessionConvStamp {
    pub fn from_session(s: &SessionItem) -> Self {
        Self {
            path: s.path.clone(),
            mtime_bits: s.mtime.to_bits(),
            loop_count: s.loop_count,
            last_user_msg: s.last_user_msg.clone(),
            last_agent_msg: s.last_agent_msg.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    ChatImageSaved {
        key: String,
        id: u64,
        result: Result<String, String>,
    },
    ChatImageRendered {
        key: crate::ui::pane::chat_image::ChatImageCacheKey,
        result: Option<std::sync::Arc<crate::ui::pane::chat_image::RenderedChatImage>>,
    },
    Resize,
    FocusChanged(bool),
    // Background completion events
    ConversationLoaded {
        key: String,
        messages: Vec<ConversationMessage>,
        stamp: SessionConvStamp,
        file_fp: u64,
    },
    SessionPromptsLoaded {
        key: String,
        prompts: Vec<corral_core::questions::PendingPrompt>,
    },
    LiveStreamEvent {
        key: String,
        payload: serde_json::Value,
    },
    LiveStreamTurnActivity {
        key: String,
    },
    ChatQuestionAnswered {
        key: String,
        request_id: String,
        status: String,
        detail: Option<String>,
    },
    LiveSnapshot {
        tmux_name: String,
        raw_ansi: String,
        state: PaneState,
        history_offset: usize,
        gen: u64,
    },
    LiveCaptureFailed {
        tmux_name: String,
    },
    LivePromptJumped {
        tmux_name: String,
        prompt_idx: usize,
        history_offset: usize,
        raw_ansi: String,
        state: PaneState,
    },
    PromptLocateFailed {
        tmux_name: String,
        prompt_idx: usize,
        reason: String,
    },
    WorkspaceReloaded(WorkspaceData),
    LayoutReloaded(WorkspaceData),
    HostedCreated {
        key: String,
        pending_key: Option<String>,
        tmux_name: String,
        runtime: String,
        cwd: String,
        as_split: bool,
    },
    HostedFailed {
        pending_key: String,
        runtime: String,
        error: String,
    },
    ChatMessageSent {
        key: String,
        tmux_name: String,
        text: String,
    },
    ChatSendFailed {
        key: String,
        opt_id: u64,
        text: String,
        error: String,
    },
    StartupProcessExited {
        key: String,
        runtime: String,
        exit_code: Option<i32>,
        output_tail: Vec<String>,
    },
    FulltextResults {
        query: String,
        hits: Vec<SearchHit>,
        extra_sessions: Vec<SessionItem>,
        total_matched: usize,
        index_progress: Option<(usize, usize)>,
        append: bool,
    },
    SidebarCatalogResults {
        query: String,
        extra_sessions: Vec<SessionItem>,
    },
    DeleteFailed {
        sessions: Vec<SessionItem>,
        error: String,
    },
    RestartFailed {
        key: String,
        error: String,
    },
    PluginsLoaded {
        rows: Vec<PluginRow>,
        status: String,
    },
    QuotasLoaded(QuotaFetchResult),
    CocoSnapshotLoaded {
        coco_enabled: bool,
        summary: corral_core::coco_frontoffice::CocoSummarySnapshot,
        messages: Vec<ConversationMessage>,
        latest_proactive_seq: Option<i64>,
        latest_proactive_text: Option<String>,
    },
    CocoTurnFinished {
        ok: bool,
        error: Option<String>,
    },
    CocoMemoryLoaded {
        records: Vec<corral_core::coco_memory::MemoryRecord>,
        status: String,
    },
    CocoJobsLoaded {
        jobs: Vec<corral_core::coco_timeline::CocoJob>,
        status: String,
    },
    SmartListSnapshot {
        snapshot: SmartListSnapshot,
        refreshing: bool,
    },
    SmartListError(String),
    SmartListAvailability(bool),
    UpdateChecked(Option<UpdateOffer>),
    UpgradePhase {
        job: InstallGate,
        phase: UpdatePhase,
    },
    UpgradeFinished {
        job: InstallGate,
        result: UpdateResult,
    },
    SessionModelLoaded {
        started: std::time::Instant,
        key: String,
        model: Option<String>,
        effort: Option<String>,
        catalog: Option<serde_json::Value>,
    },
    SessionModelSwitched {
        key: String,
        model: Option<String>,
        effort: Option<String>,
        catalog: Option<serde_json::Value>,
        error: Option<String>,
    },
    ComposerCompletionsLoaded {
        key: String,
        kind: crate::app::chat_features::CompletionKind,
        query: String,
        items: Vec<crate::app::chat_features::CompletionItem>,
    },
    ThemeChanged(ThemeMode),
    RefreshSessionModels,
    Tick,
    Toast(String),
}

#[derive(Clone, Debug)]
pub enum Effect {
    Quit,
    StartUpdate {
        offer: UpdateOffer,
        gate: InstallGate,
    },
    RestartUpdated(ReadyToRestart),
    DismissUpdate(String),
    LoadConversation(SessionItem),
    LoadSessionPrompts(SessionItem),
    AnswerChatQuestion {
        session: SessionItem,
        tmux_name: Option<String>,
        request_id: String,
        answers: Vec<corral_core::questions::QuestionAnswerInput>,
    },
    MarkSessionRead {
        runtime: String,
        session_id: String,
    },
    SetFocusMeta {
        project_cwd: String,
        focus_key: String,
    },
    CaptureSnapshot {
        tmux_name: String,
        history_offset: usize,
        height: u16,
    },
    JumpToPrompt {
        tmux_name: String,
        runtime: String,
        prompt_idx: usize,
        prompt_text: String,
        occurrence: usize,
        total: usize,
        prompt_texts: Vec<String>,
        height: u16,
        cancel: Arc<AtomicBool>,
    },
    ReturnToLatest {
        tmux_name: String,
        runtime: String,
        height: u16,
    },
    SyncLivePaneSize {
        tmux_name: String,
        width: u16,
        height: u16,
        history_offset: usize,
    },
    HealLivePaneSize {
        tmux_name: String,
        width: u16,
        height: u16,
        history_offset: usize,
        actual_width: u16,
        actual_height: u16,
    },
    #[allow(dead_code)]
    EnsureHostViewActive {
        tmux_name: String,
        width: u16,
        height: u16,
        history_offset: usize,
    },
    ReleaseHostView(String),
    ForwardKey {
        tmux_name: String,
        key: KeyEvent,
    },
    ForwardPaste {
        tmux_name: String,
        text: String,
    },
    SaveChatImage {
        key: String,
        id: u64,
        cwd: String,
        image_bytes: Vec<u8>,
    },
    ForwardPastedImage {
        tmux_name: String,
        image_bytes: Vec<u8>,
    },
    ForwardMouseButton {
        tmux_name: String,
        button: MouseButton,
        kind: MouseEventKind,
        mods: KeyModifiers,
        col: u16,
        row: u16,
    },
    ForwardMouseWheel {
        tmux_name: String,
        up: bool,
        col: u16,
        row: u16,
    },
    SpawnHosted {
        pending_key: Option<String>,
        runtime: String,
        cwd: String,
        width: u16,
        height: u16,
        as_split: bool,
    },
    ResumeSession {
        session: SessionItem,
        width: u16,
        height: u16,
    },
    SendChatMessage {
        session: SessionItem,
        tmux_name: Option<String>,
        opt_id: u64,
        text: String,
        attention_hint: Option<String>,
        width: u16,
        height: u16,
    },
    InterruptSession {
        key: String,
        runtime: String,
        tmux_name: String,
    },
    LoadSessionModel {
        key: String,
        runtime: String,
        id: String,
        path: String,
        allow_blocking: bool,
    },
    SwitchSessionModel {
        session: SessionItem,
        tmux_name: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        width: u16,
        height: u16,
    },
    LoadComposerCompletions {
        key: String,
        kind: crate::app::chat_features::CompletionKind,
        runtime: String,
        cwd: String,
        query: String,
    },
    RestartSession {
        session: SessionItem,
        width: u16,
        height: u16,
    },
    CopySession {
        source: SessionItem,
        width: u16,
        height: u16,
    },
    HandoffSession {
        target_runtime: String,
        source: SessionItem,
        messages: Vec<ConversationMessage>,
        width: u16,
        height: u16,
    },
    DeleteSessions {
        sessions: Vec<SessionItem>,
    },
    RunFulltextSearch {
        query: String,
    },
    LoadMoreFulltextSearch {
        query: String,
        offset: usize,
    },
    RunSidebarCatalogSearch {
        query: String,
    },
    SyncSplitGroup {
        member_keys: Vec<String>,
        project_cwd: String,
        focus_key: Option<String>,
    },
    RemoveFromSplitGroup(String),
    TogglePinSession(String),
    TogglePinGroup(String),
    SetGroupCollapsed {
        group_id: String,
        collapsed: bool,
    },
    SetSidebarWidth(u16),
    SetSidebarVisible(bool),
    SetSmartListEnabled(bool),
    SetDefaultPaneMode(PaneViewMode),
    SetShowAgentActivity(bool),
    SetAutoCollapseCompletedTurns(bool),
    SetCocoEnabled(bool),
    SetUiLang(crate::core::i18n::UiLangPref),
    ActivateSmartList,
    DeactivateSmartList,
    RefreshSmartList {
        force: bool,
    },
    RemoveQuickStart {
        runtime_id: String,
        cwd: String,
        label: String,
    },
    ExportJsonl {
        session: SessionItem,
        messages: Vec<ConversationMessage>,
    },
    CopyClipboard(String),
    RevealPath(PathBuf),
    ResolveAndOpenPanePath {
        tmux_name: Option<String>,
        line_text: String,
        click_col: usize,
        cwd: String,
    },
    OpenUrl(String),
    LoadPlugins,
    TogglePlugin {
        name: String,
        enabled: bool,
    },
    InstallPlugin(String),
    UpgradePlugin(String),
    RemovePlugin(String),
    DoctorPlugins,
    RefreshPlugins,
    LoadQuotas {
        refresh: bool,
    },
    InjectAllPaneThemes {
        is_dark: bool,
        tmux_names: Vec<String>,
    },
    SaveScreenshot,
    RenderChatImage(crate::ui::pane::chat_image::ChatImageLoadReq),
    OpenExternalPath(PathBuf),
    CheckWorkspaceChanged,
    CheckConversationFreshness,
    KillTmuxSession(String),
    ColdScanWorkspace,
    LoadCocoState,
    SendCocoMessage {
        text: String,
    },
    CancelCocoTurn,
    MarkCocoRead,
    LoadCocoMemory,
    DeleteCocoMemory(String),
    LoadCocoJobs,
    CancelCocoJob(String),
}
