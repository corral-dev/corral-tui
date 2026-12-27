use corral_tui::{app, core, infra, terminal, ui};

use crate::event_loop::EffectExecCtx;
use crate::helpers::*;
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use app::action::{Action, Effect, SessionConvStamp};
#[allow(unused_imports)]
use app::state::{hit, AppState};
#[allow(unused_imports)]
use core::theme::{Palette, ThemeMode};
#[allow(unused_imports)]
use crossterm::event::{Event, EventStream, MouseEventKind};
#[allow(unused_imports)]
use futures::StreamExt;
#[allow(unused_imports)]
use infra::data::{self, SidebarLayoutDb};
#[allow(unused_imports)]
use infra::tmux::{self, TmuxStreamEvent};
#[allow(unused_imports)]
use infra::watcher::{CacheWatcher, WatchEvent};
#[allow(unused_imports)]
use ratatui::backend::TestBackend;
#[allow(unused_imports)]
use ratatui::Terminal;
#[allow(unused_imports)]
use std::collections::{HashMap, HashSet};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use terminal::proto::{self, PointerShape, PointerTracker};
#[allow(unused_imports)]
use terminal::TerminalSession;
#[allow(unused_imports)]
use tokio::sync::mpsc::{self, UnboundedSender};

pub(crate) fn enqueue_ordered_key(tmux_name: String, key: crossterm::event::KeyEvent) {
    static KEY_TX: std::sync::OnceLock<
        std::sync::mpsc::Sender<(String, crossterm::event::KeyEvent)>,
    > = std::sync::OnceLock::new();
    let tx = KEY_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, crossterm::event::KeyEvent)>();
        let _ = std::thread::Builder::new()
            .name("corral-tui-key-worker".into())
            .spawn(move || {
                while let Ok((name, ev)) = rx.recv() {
                    tmux::forward_key_event(&name, ev);
                }
            });
        tx
    });
    let _ = tx.send((tmux_name, key));
}

pub(crate) fn save_pasted_image(
    cwd: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    let ext = app::state::supported_image_ext(bytes)
        .ok_or_else(|| std::io::Error::other("Unsupported image"))?;
    let dir = cwd.join(".corral-pastes");
    std::fs::create_dir_all(&dir)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!("paste-{ts}.{ext}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(&path)?;
    if let Err(error) = file.write_all(bytes) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Executes side-effect intents emitted by `AppState::update()`. Returns `true` if quitting.
pub(crate) fn execute_effects(
    effects: Vec<Effect>,
    app: &mut AppState,
    tx: &UnboundedSender<Action>,
    ctx: &mut EffectExecCtx<'_>,
) -> bool {
    let mut should_quit = false;
    for effect in effects {
        match effect {
            Effect::Quit => {
                should_quit = true;
            }
            Effect::StartUpdate { offer, gate } => {
                let tx = tx.clone();
                let plan = infra::updater::UpgradeRestartPlan {
                    version: offer.latest,
                    channel: offer.channel,
                };
                tokio::task::spawn_blocking(move || {
                    let result = infra::interactive_update::run(&plan, &gate, |phase| {
                        let _ = tx.send(Action::UpgradePhase {
                            job: gate.clone(),
                            phase,
                        });
                    });
                    let _ = tx.send(Action::UpgradeFinished { job: gate, result });
                });
            }
            Effect::RestartUpdated(ready) => {
                *ctx.upgrade_plan = Some(ready);
                should_quit = true;
            }
            Effect::DismissUpdate(version) => {
                tokio::task::spawn_blocking(move || {
                    infra::updater::mark_dismissed_today(&version);
                });
            }
            Effect::LoadConversation(session) => {
                let tx_c = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let stamp = SessionConvStamp::from_session(&session);
                    // Sample per-session fingerprint before reading so any write landing
                    // mid-read is still detected on the next freshness check.
                    let file_fp = data::conversation_session_fingerprint(&session);
                    let (messages, prompts) = data::load_conversation_with_prompts(&session);
                    if !ro {
                        data::mark_session_read(&session.runtime, &session.id);
                    }
                    let key = session.key.clone();
                    let _ = tx_c.send(Action::ConversationLoaded {
                        key: key.clone(),
                        messages,
                        stamp,
                        file_fp,
                    });
                    let _ = tx_c.send(Action::SessionPromptsLoaded { key, prompts });
                });
            }
            Effect::LoadSessionPrompts(session) => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let wire_msgs = data::load_wire_messages_for_questions(&session);
                    let qs = corral_core::questions::QuestionSession {
                        key: session.key.clone(),
                        runtime: session.runtime.clone(),
                        id: session.id.clone(),
                        cwd: session.cwd.clone(),
                        path: session.path.clone(),
                        pane: session.hosted_tmux_name.clone(),
                        live: session.live,
                    };
                    let prompts = corral_core::questions::pending_prompts_typed(&qs, &wire_msgs);
                    let _ = tx_c.send(Action::SessionPromptsLoaded {
                        key: session.key,
                        prompts,
                    });
                });
            }
            Effect::AnswerChatQuestion {
                session,
                tmux_name,
                request_id,
                answers,
            } => {
                let tx_c = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let wire_msgs = data::load_wire_messages_for_questions(&session);
                    let qs = corral_core::questions::QuestionSession {
                        key: session.key.clone(),
                        runtime: session.runtime.clone(),
                        id: session.id.clone(),
                        cwd: session.cwd.clone(),
                        path: session.path.clone(),
                        pane: tmux_name.or_else(|| session.hosted_tmux_name.clone()),
                        live: session.live,
                    };
                    let prompts = corral_core::questions::pending_prompts(&qs, &wire_msgs);
                    let wire_answers = corral_core::questions::answers_to_wire(&answers);
                    let resp =
                        corral_core::questions::answer(&qs, &prompts, &request_id, &wire_answers);
                    let status = resp
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unavailable")
                        .to_string();
                    let detail = resp
                        .get("detail")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    if status == "delivered" && !ro {
                        let now = corral_core::attention::now_unix_f64();
                        let _ = corral_core::attention::mark_turn_submitted(
                            &corral_core::paths::attention_db_path(),
                            &session.runtime,
                            &session.id,
                            now,
                        );
                        corral_core::attention::notify_daemon_wake();
                    }
                    let _ = tx_c.send(Action::ChatQuestionAnswered {
                        key: session.key,
                        request_id,
                        status,
                        detail,
                    });
                });
            }
            Effect::MarkSessionRead {
                runtime,
                session_id,
            } => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        data::mark_session_read(&runtime, &session_id);
                    });
                }
            }
            Effect::SetFocusMeta {
                project_cwd,
                focus_key,
            } => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_focus(&project_cwd, &focus_key);
                    });
                }
            }
            Effect::CaptureSnapshot {
                tmux_name,
                history_offset,
                height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::capture_pane(&tmux_name, history_offset, height)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::JumpToPrompt {
                tmux_name,
                runtime,
                prompt_idx,
                prompt_text,
                occurrence,
                total,
                prompt_texts,
                height,
                cancel,
            } => {
                let tx_c = tx.clone();
                let lang = app.lang;
                tokio::task::spawn_blocking(move || {
                    let req = tmux::PromptJumpRequest {
                        tmux_name: &tmux_name,
                        runtime: &runtime,
                        prompt_text: &prompt_text,
                        pane_height: height,
                        occurrence,
                        total,
                        prompt_ordinal: Some(prompt_idx),
                        prompt_count: Some(prompt_texts.len()),
                        prompt_texts: Some(&prompt_texts),
                        allow_escape: true,
                    };
                    match tmux::jump_to_prompt(&req, &cancel) {
                        tmux::PromptJumpResult::Found {
                            history_offset,
                            raw_ansi,
                            state,
                        } => {
                            let _ = tx_c.send(Action::LivePromptJumped {
                                tmux_name,
                                prompt_idx,
                                history_offset,
                                raw_ansi,
                                state,
                            });
                        }
                        tmux::PromptJumpResult::NotInTerminal => {
                            let reason = if cancel.load(Ordering::Relaxed) {
                                String::new()
                            } else {
                                lang.prompt_not_in_terminal().to_string()
                            };
                            let _ = tx_c.send(Action::PromptLocateFailed {
                                tmux_name,
                                prompt_idx,
                                reason,
                            });
                        }
                        tmux::PromptJumpResult::Failed(err) => {
                            let reason = if cancel.load(Ordering::Relaxed) {
                                String::new()
                            } else if err.is_empty() {
                                lang.prompt_locate_failed().to_string()
                            } else {
                                err
                            };
                            let _ = tx_c.send(Action::PromptLocateFailed {
                                tmux_name,
                                prompt_idx,
                                reason,
                            });
                        }
                    }
                });
            }
            Effect::ReturnToLatest {
                tmux_name,
                runtime,
                height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    let cancel = AtomicBool::new(false);
                    if let Some((raw_ansi, state)) =
                        tmux::return_to_latest_cancellable(&tmux_name, &runtime, height, &cancel)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset: 0,
                            gen,
                        });
                    }
                });
            }
            Effect::ReleaseHostView(tmux_name) => {
                if !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        data::release_host_view(&tmux_name);
                    });
                }
            }
            Effect::HealLivePaneSize {
                tmux_name,
                width,
                height,
                history_offset,
                actual_width,
                actual_height,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) = tmux::heal_pane_size_and_capture(
                        &tmux_name,
                        width,
                        height,
                        history_offset,
                        (actual_width, actual_height),
                    ) {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::SyncLivePaneSize {
                tmux_name,
                width,
                height,
                history_offset,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::sync_pane_size_and_capture(&tmux_name, width, height, history_offset)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::EnsureHostViewActive {
                tmux_name,
                width,
                height,
                history_offset,
            } => {
                let tx_c = tx.clone();
                let gen = ctx.capture_sched.next_gen(&tmux_name);
                tokio::task::spawn_blocking(move || {
                    if let Some((raw_ansi, state)) =
                        tmux::ensure_host_view_active(&tmux_name, width, height, history_offset)
                    {
                        let _ = tx_c.send(Action::LiveSnapshot {
                            tmux_name,
                            raw_ansi,
                            state,
                            history_offset,
                            gen,
                        });
                    }
                });
            }
            Effect::ForwardKey { tmux_name, key } => {
                enqueue_ordered_key(tmux_name, key);
            }
            Effect::ForwardPaste { tmux_name, text } => {
                tokio::task::spawn_blocking(move || {
                    tmux::send_paste(&tmux_name, &text);
                });
            }
            Effect::SaveChatImage {
                key,
                id,
                cwd,
                image_bytes,
            } => {
                let tx = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let dir = std::path::Path::new(&cwd);
                    let result = if dir.is_absolute() && dir.is_dir() {
                        save_pasted_image(dir, &image_bytes)
                    } else {
                        save_pasted_image(&std::env::temp_dir(), &image_bytes)
                    };
                    let _ = tx.send(Action::ChatImageSaved {
                        key,
                        id,
                        result: result
                            .map(|p| p.display().to_string())
                            .map_err(|e| e.to_string()),
                    });
                });
            }
            Effect::ForwardPastedImage {
                tmux_name,
                image_bytes,
            } => {
                let tx_i = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let cwd = tmux::query_pane_current_path(&tmux_name)
                        .or_else(|| std::env::current_dir().ok())
                        .unwrap_or_else(std::env::temp_dir);
                    if let Ok(file_path) = save_pasted_image(&cwd, &image_bytes) {
                        tmux::send_paste(&tmux_name, &format!("{} ", file_path.display()));
                        let _ = tx_i.send(Action::Toast(format!(
                            "Pasted image: {}",
                            file_path.display()
                        )));
                    }
                });
            }
            Effect::ForwardMouseButton {
                tmux_name,
                button,
                kind,
                mods,
                col,
                row,
            } => {
                tmux::send_mouse_button(&tmux_name, button, kind, mods, col, row);
            }
            Effect::ForwardMouseWheel {
                tmux_name,
                up,
                col,
                row,
            } => {
                tmux::send_mouse_wheel(&tmux_name, up, col, row);
            }
            Effect::SpawnHosted {
                pending_key,
                runtime,
                cwd,
                width,
                height,
                as_split,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    if let Some((key, tmux_name, base_runtime)) =
                        tmux::host_new_session_with_base(&runtime, &cwd, width, height)
                    {
                        if !ro && base_runtime != "shell" {
                            let label = cwd
                                .trim_end_matches('/')
                                .rsplit('/')
                                .next()
                                .unwrap_or("project");
                            data::record_recent_combo(&runtime, &cwd, label);
                        }
                        let _ = tx_h.send(Action::HostedCreated {
                            key: key.clone(),
                            pending_key,
                            tmux_name: tmux_name.clone(),
                            runtime: base_runtime.clone(),
                            cwd,
                            as_split,
                        });
                        spawn_early_exit_monitor(tx_h, key, base_runtime, tmux_name);
                    } else if let Some(pk) = pending_key {
                        let _ = tx_h.send(Action::HostedFailed {
                            pending_key: pk,
                            runtime: runtime.clone(),
                            error: format!("Failed to launch {runtime}"),
                        });
                    } else {
                        let _ = tx_h.send(Action::Toast(format!("Failed to launch {runtime}")));
                    }
                });
            }
            Effect::ResumeSession {
                session,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    tui_resume_session_blocking(session, width, height, tx_h);
                });
            }
            Effect::RestartSession {
                session,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(ref tname) = session.hosted_tmux_name {
                        if tname != "__demo_live__" {
                            tmux::kill_session_and_wait(tname, Duration::from_millis(1500));
                        }
                    }
                    if let Some((key, tmux_name)) = tmux::host_resume_session(
                        &session.runtime,
                        &session.id,
                        &session.path,
                        &session.cwd,
                        width,
                        height,
                    ) {
                        let _ = tx_h.send(Action::HostedCreated {
                            key: key.clone(),
                            pending_key: None,
                            tmux_name: tmux_name.clone(),
                            runtime: session.runtime.clone(),
                            cwd: session.cwd,
                            as_split: false,
                        });
                        spawn_early_exit_monitor(tx_h, key, session.runtime, tmux_name);
                    } else {
                        let _ = tx_h.send(Action::RestartFailed {
                            key: session.key,
                            error: format!("Failed to restart {}", session.runtime),
                        });
                    }
                });
            }
            Effect::CopySession {
                source,
                width,
                height,
            } => {
                *ctx.launch_cooldown_until = Some(Instant::now() + Duration::from_secs(6));
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    match tmux::host_copy_session(
                        &source.runtime,
                        &source.id,
                        &source.path,
                        &source.title,
                        &source.cwd,
                        width,
                        height,
                    ) {
                        Ok((key, tmux_name)) => {
                            let _ = tx_h.send(Action::HostedCreated {
                                key,
                                pending_key: None,
                                tmux_name,
                                runtime: source.runtime,
                                cwd: source.cwd,
                                as_split: true,
                            });
                        }
                        Err(err) => {
                            let _ = tx_h.send(Action::Toast(format!("Copy failed: {err}")));
                        }
                    }
                });
            }
            Effect::HandoffSession {
                target_runtime,
                source,
                messages,
                width,
                height,
            } => {
                let tx_h = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let plan_res = corral_core::handoff::prepare_handoff(
                        &source.key,
                        &target_runtime,
                        Some(&source.cwd),
                    );
                    let (package_path, inline_prompt, cwd) = match plan_res {
                        Ok(plan) => (plan.package_path, plan.inline_prompt, plan.cwd),
                        Err(_) => {
                            let msgs = if messages.is_empty() {
                                data::load_conversation(&source)
                            } else {
                                messages
                            };
                            let core_msgs: Vec<seshkit_core::models::ConversationMessage> = msgs
                                .iter()
                                .map(|m| seshkit_core::models::ConversationMessage {
                                    role: if m.role == "user" {
                                        "user"
                                    } else {
                                        "assistant"
                                    },
                                    text: m.text.clone(),
                                    timestamp: None,
                                })
                                .collect();
                            match corral_core::handoff::write_handoff_package_in(
                                &corral_core::handoff::handoff_package_dir(),
                                &source.runtime,
                                &source.id,
                                &source.path,
                                &source.cwd,
                                &core_msgs,
                            ) {
                                Ok(pkg) => {
                                    let prompt = format!(
                                        "Continue the work handed off from {} session `{}`.\nRead the handoff package at `{}` first (authoritative history: `{}`), verify the workspace state in `{}`, and continue seamlessly.",
                                        source.runtime,
                                        source.id,
                                        pkg.display(),
                                        source.path,
                                        source.cwd
                                    );
                                    (pkg, prompt, source.cwd.clone())
                                }
                                Err(e) => {
                                    let _ = tx_h.send(Action::Toast(format!(
                                        "Handoff package failed: {e}"
                                    )));
                                    return;
                                }
                            }
                        }
                    };
                    let source_pane = source.hosted_tmux_name.clone();
                    if let Some((key, tmux_name)) = tmux::host_handoff_session(
                        &target_runtime,
                        &package_path,
                        &inline_prompt,
                        &cwd,
                        width,
                        height,
                    ) {
                        if let Some(ref src_tmux) = source_pane {
                            if src_tmux != "__demo_live__" {
                                let _ = corral_core::handoff::notify_handoff_source(
                                    src_tmux,
                                    &target_runtime,
                                );
                            }
                        }
                        let _ = tx_h.send(Action::HostedCreated {
                            key,
                            pending_key: None,
                            tmux_name,
                            runtime: target_runtime,
                            cwd,
                            as_split: true,
                        });
                    } else {
                        let _ = tx_h.send(Action::Toast(format!(
                            "Failed to hand off to {target_runtime}"
                        )));
                    }
                });
            }
            Effect::DeleteSessions { sessions } => {
                let tx_d = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    let mut failed = Vec::new();
                    let mut first_err = String::new();
                    for s in sessions {
                        if let Some(ref tname) = s.hosted_tmux_name {
                            if tname != "__demo_live__" {
                                tmux::kill_session(tname);
                            }
                        }
                        if s.runtime != "shell" {
                            if let Err(e) = corral_core::delete::delete_session_history(
                                &s.runtime, &s.id, &s.path,
                            ) {
                                if first_err.is_empty() {
                                    first_err = format!("{e}");
                                }
                                failed.push(s);
                                continue;
                            }
                        }
                        if !ro {
                            let _ = db.remove_session_from_group(&s.key);
                        }
                    }
                    if !failed.is_empty() {
                        let _ = tx_d.send(Action::DeleteFailed {
                            sessions: failed,
                            error: first_err,
                        });
                    }
                });
            }
            Effect::SyncSplitGroup {
                member_keys,
                project_cwd,
                focus_key,
            } => {
                let tx_l = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if db
                        .sync_split_group(&member_keys, &project_cwd, focus_key.as_deref())
                        .is_some()
                    {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_l.send(Action::LayoutReloaded(ws));
                    }
                });
            }
            Effect::RemoveFromSplitGroup(session_key) => {
                let tx_l = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if db.remove_session_from_group(&session_key).is_some() {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_l.send(Action::LayoutReloaded(ws));
                    }
                });
            }
            Effect::RunFulltextSearch { query } => {
                // Cancel any previous in-flight disk search immediately and debounce rapid typing
                // (120ms) so typing N characters runs 1 fast parallel search instead of N scans.
                ctx.active_search_cancel.store(true, Ordering::Relaxed);
                *ctx.pending_search_query = Some(query);
                *ctx.search_debounce_deadline =
                    Some(tokio::time::Instant::now() + Duration::from_millis(120));
            }
            Effect::LoadMoreFulltextSearch { query, offset } => {
                let titles_map: HashMap<String, String> = app
                    .data
                    .sessions
                    .iter()
                    .map(|(k, s)| (k.clone(), s.title.clone()))
                    .collect();
                let existing_keys: HashSet<String> = app.data.sessions.keys().cloned().collect();
                let tx_s = tx.clone();
                let cancel = ctx.active_search_cancel.clone();
                let runtimes: Vec<_> = app.installed_runtime_ids().map(str::to_string).collect();
                tokio::task::spawn_blocking(move || {
                    let svc = corral_core::search_index::global_search_service();
                    if !svc.is_ready() || cancel.load(Ordering::Relaxed) {
                        let _ = tx_s.send(Action::FulltextResults {
                            query,
                            hits: Vec::new(),
                            extra_sessions: Vec::new(),
                            total_matched: offset,
                            index_progress: None,
                            append: true,
                        });
                        return;
                    }
                    let snap = svc.snapshot();
                    let progress = if snap.entries.len() < snap.catalog.len() {
                        Some((snap.entries.len(), snap.catalog.len()))
                    } else {
                        None
                    };
                    let outcome = snap.search_page(
                        &snap.catalog,
                        &query,
                        Some(&runtimes),
                        offset,
                        50,
                        3,
                        &titles_map,
                    );
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let mut extra_sessions = Vec::new();
                    let mut hits = Vec::with_capacity(outcome.matches.len());
                    for (snap_s, m) in outcome.matches {
                        if !existing_keys.contains(&snap_s.key()) {
                            extra_sessions.push(session_item_from_snapshot(&snap_s));
                        }
                        let snippet = m.lines.first().map(|l| l.text.clone()).unwrap_or_default();
                        let lines = m
                            .lines
                            .into_iter()
                            .map(|l| app::modal::SearchMatchLine {
                                role: l.role,
                                text: l.text,
                                spans: l.spans,
                            })
                            .collect();
                        hits.push(app::modal::SearchHit {
                            key: m.key,
                            score: m.score,
                            title_indices: Vec::new(),
                            snippet,
                            lines,
                            total_hits: m.total_hits,
                        });
                    }
                    let _ = tx_s.send(Action::FulltextResults {
                        query,
                        hits,
                        extra_sessions,
                        total_matched: outcome.total,
                        index_progress: progress,
                        append: true,
                    });
                });
            }
            Effect::RunSidebarCatalogSearch { query } => {
                let tx_c = tx.clone();
                let existing: HashSet<String> = app.data.sessions.keys().cloned().collect();
                let tombs = app.tombstones.clone();
                let installed = app.installed_runtimes.clone();
                tokio::task::spawn_blocking(move || {
                    let svc = corral_core::search_index::global_search_service();
                    if !svc.is_started() {
                        svc.start_background(Arc::new(AtomicBool::new(false)));
                    }
                    if !svc.is_ready() {
                        let deadline = std::time::Instant::now() + Duration::from_millis(220);
                        while !svc.is_ready() && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    }
                    let Some(catalog) = svc.complete_catalog_with_overlay(&[]) else {
                        return;
                    };
                    let terms: Vec<String> = query
                        .split_whitespace()
                        .map(|t| t.to_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                    if terms.is_empty() {
                        return;
                    }
                    let mut extra_sessions = Vec::new();
                    for s in &catalog {
                        let key = s.key();
                        if installed.get(&s.source) != Some(&true)
                            || existing.contains(&key)
                            || tombs.contains(&key)
                        {
                            continue;
                        }
                        let hay = format!(
                            "{} {} {} {} {} {}",
                            s.native_title.as_deref().unwrap_or(""),
                            s.fallback_title,
                            s.cwd,
                            s.source,
                            s.first_user_msg,
                            s.last_user_msg
                        )
                        .to_lowercase();
                        if terms.iter().all(|t| hay.contains(t.as_str())) {
                            extra_sessions.push(session_item_from_snapshot(s));
                            if extra_sessions.len() >= 80 {
                                break;
                            }
                        }
                    }
                    let _ = tx_c.send(Action::SidebarCatalogResults {
                        query,
                        extra_sessions,
                    });
                });
            }
            Effect::RevealPath(path) => {
                tokio::task::spawn_blocking(move || {
                    #[cfg(target_os = "macos")]
                    {
                        let mut cmd = std::process::Command::new("open");
                        if path.is_file() {
                            cmd.arg("-R").arg(&path);
                        } else {
                            cmd.arg(&path);
                        }
                        let _ = cmd.status();
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let target = if path.is_file() {
                            path.parent().unwrap_or(&path)
                        } else {
                            path.as_path()
                        };
                        let _ = tmux::open_path(target);
                    }
                });
            }
            Effect::ResolveAndOpenPanePath {
                tmux_name,
                line_text,
                click_col,
                cwd,
            } => {
                let tx_o = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let Some(token) = app::state::extract_token_at_col(&line_text, click_col)
                    else {
                        return;
                    };
                    let resolved = if let Some(ref tn) = tmux_name {
                        tmux::resolve_pane_path(tn, &token)
                    } else {
                        let base = (!cwd.is_empty()).then(|| std::path::Path::new(&cwd));
                        tmux::resolve_token_against_cwd(&token, base)
                    };
                    if let Some(p) = resolved {
                        if tmux::open_path(&p) {
                            let _ = tx_o.send(Action::Toast(format!("Opened {}", p.display())));
                        }
                    }
                });
            }
            Effect::OpenUrl(url) => {
                tokio::task::spawn_blocking(move || {
                    let _ = tmux::open_path(std::path::Path::new(&url));
                });
            }
            Effect::TogglePinSession(key) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if let Some((pinned, _)) = db.toggle_pin_session(&key) {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_p.send(Action::LayoutReloaded(ws));
                        let _ = tx_p.send(Action::Toast(if pinned {
                            "Pinned".into()
                        } else {
                            "Unpinned".into()
                        }));
                    }
                });
            }
            Effect::TogglePinGroup(group_id) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    if let Some((pinned, _)) = db.toggle_pin_group(&group_id) {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_p.send(Action::LayoutReloaded(ws));
                        let _ = tx_p.send(Action::Toast(if pinned {
                            "Pinned group".into()
                        } else {
                            "Unpinned group".into()
                        }));
                    }
                });
            }
            Effect::SetGroupCollapsed {
                group_id,
                collapsed,
            } => {
                tokio::task::spawn_blocking(move || {
                    let _ = SidebarLayoutDb::default_db().set_group_collapsed(&group_id, collapsed);
                });
            }
            Effect::SetSidebarWidth(w) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_sidebar_width(w);
                });
            }
            Effect::SetSidebarVisible(v) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_sidebar_visible(v);
                });
            }
            Effect::SetSmartListEnabled(enabled) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_smart_list_enabled(enabled);
                });
            }
            Effect::SetUiLang(pref) => {
                tokio::task::spawn_blocking(move || {
                    SidebarLayoutDb::default_db().set_ui_lang(pref);
                });
            }
            Effect::ActivateSmartList => {
                let client = ctx.smartlist_client.clone();
                let tx_s = tx.clone();
                tokio::task::spawn_blocking(move || {
                    const RETRY_DELAYS_SECS: [u64; 3] = [2, 5, 10];
                    for attempt in 0..=RETRY_DELAYS_SECS.len() {
                        match client.activate(tx_s.clone()) {
                            Ok(()) => return,
                            Err(err) => {
                                let _ = tx_s.send(Action::SmartListError(err));
                                if let Some(&delay) = RETRY_DELAYS_SECS.get(attempt) {
                                    std::thread::sleep(std::time::Duration::from_secs(delay));
                                }
                            }
                        }
                    }
                });
            }
            Effect::DeactivateSmartList => {
                let client = ctx.smartlist_client.clone();
                tokio::task::spawn_blocking(move || {
                    client.deactivate();
                });
            }
            Effect::RefreshSmartList { force } => {
                let client = ctx.smartlist_client.clone();
                let tx_s = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    if let Err(err) = client.refresh(tx_s.clone(), force, ro) {
                        let _ = tx_s.send(Action::SmartListError(err));
                    }
                });
            }
            Effect::RemoveQuickStart {
                runtime_id,
                cwd,
                label,
            } => {
                tokio::task::spawn_blocking(move || {
                    let _ = data::update_recent_combo_at(
                        &data::quick_start_path(),
                        &runtime_id,
                        &cwd,
                        &label,
                        true,
                    );
                });
            }
            Effect::ExportJsonl { session, messages } => {
                let tx_e = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let msgs = if messages.is_empty() {
                        data::load_conversation(&session)
                    } else {
                        messages
                    };
                    match data::export_session_jsonl(&session, &msgs) {
                        Ok(p) => {
                            let s = p.display().to_string();
                            proto::copy_to_clipboard(&s);
                            let _ = tx_e.send(Action::Toast(format!("Exported: {s}")));
                        }
                        Err(e) => {
                            let _ = tx_e.send(Action::Toast(format!("Export failed: {e}")));
                        }
                    }
                });
            }
            Effect::CopyClipboard(text) => {
                tokio::task::spawn_blocking(move || {
                    proto::copy_to_clipboard(&text);
                });
            }
            Effect::LoadPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let rows = collect_plugin_rows();
                    let status = format!("{} installed", rows.len());
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::TogglePlugin { name, enabled } => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status =
                        match corral_core::plugins::set_plugin_enabled_in(&root, &name, enabled) {
                            Ok(_) => {
                                if enabled {
                                    format!("Enabled {name}")
                                } else {
                                    format!("Disabled {name}")
                                }
                            }
                            Err(e) => format!("Failed: {e}"),
                        };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::InstallPlugin(spec) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::install_plugin_spec(&spec, &root, None)
                    {
                        Ok((name, _)) => format!("Installed {name}"),
                        Err(e) => format!("Install failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::UpgradePlugin(name) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::upgrade_plugin_in(&root, &name) {
                        Ok((up_name, entry)) => {
                            format!("Upgraded {up_name} (v{})", entry.version)
                        }
                        Err(e) => format!("Upgrade failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::RemovePlugin(name) => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let status = match corral_core::plugins::remove_plugin_in(&root, &name) {
                        Ok(true) => format!("Removed {name}"),
                        Ok(false) => format!("Plugin {name} not found"),
                        Err(e) => format!("Remove failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::DoctorPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let root = corral_core::paths::plugins_dir();
                    let _pre = corral_core::plugins::doctor_plugins_in(&root);
                    #[allow(unused_mut)]
                    let mut fixed = 0usize;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        for entry in &_pre {
                            if entry.entrypoint_exists && !entry.entrypoint_executable {
                                let p = std::path::Path::new(&entry.entrypoint);
                                if std::fs::set_permissions(
                                    p,
                                    std::fs::Permissions::from_mode(0o755),
                                )
                                .is_ok()
                                {
                                    fixed += 1;
                                }
                            }
                        }
                    }
                    let _ = corral_core::plugins::rebuild_plugin_index();
                    let report = corral_core::plugins::doctor_plugins_in(&root);
                    let bad = report.iter().filter(|e| !e.ok).count();
                    let status = if report.is_empty() {
                        "Doctor: no plugins installed".to_string()
                    } else if bad == 0 && fixed > 0 {
                        format!(
                            "Doctor: fixed {fixed} permission(s); all {} plugins OK",
                            report.len()
                        )
                    } else if bad == 0 {
                        format!("Doctor: all {} plugins OK", report.len())
                    } else {
                        format!(
                            "Doctor: fixed {fixed}, {bad}/{} plugin(s) have issues",
                            report.len()
                        )
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::RefreshPlugins => {
                let tx_p = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let status = match corral_core::plugins::rebuild_plugin_index() {
                        Ok(idx) => format!("Refreshed ({} installed)", idx.plugins.len()),
                        Err(e) => format!("Refresh failed: {e}"),
                    };
                    let rows = collect_plugin_rows();
                    let _ = tx_p.send(Action::PluginsLoaded { rows, status });
                });
            }
            Effect::LoadQuotas { refresh } => {
                let tx_q = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let res = infra::quotas::fetch_quotas_snapshot(refresh);
                    let _ = tx_q.send(Action::QuotasLoaded(res));
                });
            }
            Effect::InjectAllPaneThemes {
                is_dark,
                tmux_names,
            } => {
                let (fg, bg) = match ctx.outer_colors.as_ref() {
                    Some(c)
                        if c.mode
                            == if is_dark {
                                ThemeMode::Dark
                            } else {
                                ThemeMode::Light
                            } =>
                    {
                        (
                            c.fg.clone().unwrap_or_else(|| {
                                if is_dark { "#D7DCDB" } else { "#252A2B" }.into()
                            }),
                            c.bg.clone().unwrap_or_else(|| {
                                if is_dark { "#171A1B" } else { "#F7F8F8" }.into()
                            }),
                        )
                    }
                    _ => (
                        if is_dark { "#D7DCDB" } else { "#252A2B" }.to_string(),
                        if is_dark { "#171A1B" } else { "#F7F8F8" }.to_string(),
                    ),
                };
                tokio::task::spawn_blocking(move || {
                    for tn in tmux_names {
                        if tn != "__demo_live__" {
                            tmux::inject_pane_colors(&tn, &fg, &bg);
                        }
                    }
                });
            }
            Effect::RenderChatImage(req) => {
                let tx_img = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let result =
                        ui::pane::chat_image::load_and_render(&req).map(std::sync::Arc::new);
                    let _ = tx_img.send(Action::ChatImageRendered {
                        key: req.key,
                        result,
                    });
                });
            }
            Effect::OpenExternalPath(path) => {
                tokio::task::spawn_blocking(move || {
                    #[cfg(target_os = "macos")]
                    let mut cmd = {
                        let mut c = std::process::Command::new("open");
                        c.arg(&path);
                        c
                    };
                    #[cfg(target_os = "windows")]
                    let mut cmd = {
                        let mut c = std::process::Command::new("cmd");
                        c.args(["/C", "start", ""]).arg(&path);
                        c
                    };
                    #[cfg(all(unix, not(target_os = "macos")))]
                    let mut cmd = {
                        let mut c = std::process::Command::new("xdg-open");
                        c.arg(&path);
                        c
                    };
                    let _ = cmd
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                });
            }
            Effect::SaveScreenshot => {
                let tx_s = tx.clone();
                let (w, h) = crossterm::terminal::size().unwrap_or((120, 36));
                let Ok(mut term) = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h));
                let _ = term.draw(|f| {
                    ui::render(f, app);
                });
                let pal = app.palette;
                let svg = render_buffer_to_svg(term.backend().buffer(), w, h, &pal);
                tokio::task::spawn_blocking(move || {
                    let dir = data::cache_dir().join("screenshots");
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        let _ = tx_s.send(Action::Toast(format!("Screenshot failed: {e}")));
                        return;
                    }
                    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
                    let fname = format!("corral-tui-{ts}.svg");
                    let path = dir.join(&fname);
                    match std::fs::write(&path, svg) {
                        Ok(_) => {
                            let _ = tx_s.send(Action::Toast(format!("Saved {fname}")));
                        }
                        Err(e) => {
                            let _ = tx_s.send(Action::Toast(format!("Screenshot failed: {e}")));
                        }
                    }
                });
            }
            Effect::KillTmuxSession(tname) => {
                tokio::task::spawn_blocking(move || {
                    tmux::kill_session(&tname);
                });
            }
            Effect::ColdScanWorkspace => {
                let tx_c = tx.clone();
                let tombs = app.tombstones.clone();
                let read_only = app.read_only;
                tokio::task::spawn_blocking(move || {
                    let snap = corral_core::scanner::scan_sidebar_snapshot(
                        &corral_core::scanner::ScanConfig::default(),
                    );
                    if !read_only {
                        let snap_path = data::cache_dir().join("sidebar-snapshot.json");
                        let _ = snap.write_atomic(&snap_path);
                    }
                    let ws = data::load_real_workspace(&tombs);
                    if !ws.sessions.is_empty() {
                        let _ = tx_c.send(Action::WorkspaceReloaded(ws));
                    }
                });
            }
            Effect::CheckWorkspaceChanged => {
                let cur_rev = app.data.layout_revision;
                let tx_r = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let db = SidebarLayoutDb::default_db();
                    let rev = db.read_revision();
                    if rev > cur_rev {
                        let mut ws = data::WorkspaceData::default();
                        db.load_into(&mut ws);
                        let _ = tx_r.send(Action::LayoutReloaded(ws));
                    }
                });
                if !app.is_demo {
                    spawn_open_pane_freshness_check(app, tx);
                }
            }
            Effect::CheckConversationFreshness => {
                if !app.is_demo {
                    spawn_open_pane_freshness_check(app, tx);
                }
            }
            Effect::SendChatMessage {
                session,
                tmux_name,
                opt_id,
                text,
                attention_hint,
                width,
                height,
            } => {
                let tx_c = tx.clone();
                let ro = app.read_only;
                tokio::task::spawn_blocking(move || {
                    // Wait for any in-flight asynchronous model switch on this
                    // session to complete before delivering the queued prompt.
                    let session_lock = tmux::per_session_switch_lock(&session.key);
                    let _session_guard = session_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let target_tmux = tmux_name
                        .or_else(|| session.hosted_tmux_name.clone())
                        .or_else(|| find_existing_hosted_tmux(&session.runtime, &session.id));
                    let send_result = if let Some(tname) = target_tmux {
                        let is_working = attention_hint.as_deref() == Some("working")
                            || session.dot == data::AttentionDot::Working;
                        if !is_working {
                            if let Some((flushed_m, flushed_e, flushed_cat)) =
                                tmux::flush_pending_model_switch_for_session(
                                    &session.runtime,
                                    &session.id,
                                    &session.path,
                                    &session.cwd,
                                    &tname,
                                    false,
                                    width,
                                    height,
                                )
                            {
                                tmux::wait_for_pane_visible(&tname, height, Duration::from_secs(6));
                                let _ = tx_c.send(Action::SessionModelLoaded {
                                    started: Instant::now(),
                                    key: session.key.clone(),
                                    model: flushed_m,
                                    effort: flushed_e,
                                    catalog: Some(flushed_cat),
                                });
                            }
                        }
                        tmux::send_chat_message_to_pane(
                            &tname,
                            &session.runtime,
                            &session.id,
                            &text,
                            attention_hint.as_deref(),
                        )
                        .map(|()| tname)
                    } else if corral_core::acp_mux::is_active_acp_key(&session.key) {
                        Err(format!(
                            "{} is currently finishing a turn over ACP in Corral Host — wait for it to finish before sending from TUI",
                            session.runtime
                        ))
                    } else {
                        // Local TUI always hosts unhosted turns in launchd-managed
                        // `tmux -L corral-keepalive` rather than an ephemeral in-process
                        // ACP subprocess, guaranteeing turn survival across TUI restarts,
                        // instant lossless Chat<->Terminal switching, and single-writer safety.
                        tmux::resume_and_send_chat_message(
                            &session.runtime,
                            &session.id,
                            &session.path,
                            &session.cwd,
                            &text,
                            width,
                            height,
                        )
                        .map(|(_k, tname)| tname)
                    };
                    match send_result {
                        Ok(tname) => {
                            if !ro {
                                let now = corral_core::attention::now_unix_f64();
                                let _ = corral_core::attention::mark_turn_submitted(
                                    &corral_core::paths::attention_db_path(),
                                    &session.runtime,
                                    &session.id,
                                    now,
                                );
                                corral_core::attention::notify_daemon_wake();
                            }
                            let _ = tx_c.send(Action::ChatMessageSent {
                                key: session.key,
                                tmux_name: tname,
                                text,
                            });
                        }
                        Err(e) => {
                            let _ = tx_c.send(Action::ChatSendFailed {
                                key: session.key,
                                opt_id,
                                text,
                                error: e,
                            });
                        }
                    }
                });
            }
            Effect::InterruptSession {
                key: _,
                tmux_name,
                runtime,
            } => {
                tokio::task::spawn_blocking(move || {
                    if !tmux_name.is_empty() {
                        let _ = tmux::interrupt_hosted_session(&tmux_name, &runtime);
                    }
                });
            }
            Effect::LoadSessionModel {
                key,
                runtime,
                id,
                path,
                allow_blocking,
            } => {
                let tx_m = tx.clone();
                let started = std::time::Instant::now();
                tokio::task::spawn_blocking(move || {
                    let (model, effort, catalog) =
                        corral_core::model_switch::resolve_session_model_state(
                            &runtime,
                            &id,
                            &path,
                            allow_blocking,
                        );
                    let _ = tx_m.send(Action::SessionModelLoaded {
                        started,
                        key,
                        model,
                        effort,
                        catalog: Some(catalog),
                    });
                });
            }
            Effect::SwitchSessionModel {
                session,
                tmux_name,
                model,
                effort,
                width,
                height,
            } => {
                let tx_m = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let session_lock = tmux::per_session_switch_lock(&session.key);
                    let _session_guard = session_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let sw_sess = corral_core::model_switch::SwitchSession {
                        key: session.key.clone(),
                        runtime: session.runtime.clone(),
                        id: session.id.clone(),
                        path: session.path.clone(),
                        pane: tmux_name,
                        attention: if session.dot == data::AttentionDot::Working {
                            "working".into()
                        } else {
                            "idle".into()
                        },
                    };
                    let restart_fn = |extra_argv: &[String]| -> Result<(), String> {
                        let Some(pane_name) = sw_sess.pane.as_deref() else {
                            return Ok(());
                        };
                        let cwd = if session.cwd.is_empty() {
                            "."
                        } else {
                            session.cwd.as_str()
                        };
                        tmux::restart_hosted_session_with_extra_argv(
                            &sw_sess.runtime,
                            &sw_sess.id,
                            &sw_sess.path,
                            cwd,
                            pane_name,
                            width,
                            height,
                            extra_argv,
                        )
                    };
                    match corral_core::model_switch::set_session_model(
                        &sw_sess,
                        model.as_deref(),
                        effort.as_deref(),
                        &restart_fn,
                    ) {
                        Ok(res) => {
                            let (cur_m, cur_e, cat) =
                                corral_core::model_switch::resolve_session_model_state(
                                    &session.runtime,
                                    &session.id,
                                    &session.path,
                                    false,
                                );
                            let queued_m = res
                                .get("model")
                                .and_then(serde_json::Value::as_str)
                                .map(String::from)
                                .or(model);
                            let queued_e = res
                                .get("reasoning_level")
                                .and_then(serde_json::Value::as_str)
                                .map(String::from)
                                .or(effort);
                            let final_m = queued_m.or(cur_m);
                            let final_e = queued_e.or(cur_e);
                            let _ = tx_m.send(Action::SessionModelSwitched {
                                key: session.key,
                                model: final_m,
                                effort: final_e,
                                catalog: Some(cat),
                                error: None,
                            });
                        }
                        Err((_, err)) => {
                            let (cur_m, cur_e, cat) =
                                corral_core::model_switch::resolve_session_model_state(
                                    &session.runtime,
                                    &session.id,
                                    &session.path,
                                    false,
                                );
                            let _ = tx_m.send(Action::SessionModelSwitched {
                                key: session.key,
                                model: cur_m,
                                effort: cur_e,
                                catalog: Some(cat),
                                error: Some(err),
                            });
                        }
                    }
                });
            }
            Effect::LoadComposerCompletions {
                key,
                kind,
                runtime,
                cwd,
                query,
            } => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let raw = match kind {
                        crate::app::chat_features::CompletionKind::Skill => {
                            corral_core::composer_completions::list_session_skills(
                                &runtime, &cwd, &query, 30,
                            )
                        }
                        crate::app::chat_features::CompletionKind::File => {
                            corral_core::composer_completions::list_workspace_files(
                                &cwd, &query, 30,
                            )
                        }
                    };
                    let items = crate::app::chat_features::completions_from_json(kind, &raw);
                    let _ = tx_c.send(Action::ComposerCompletionsLoaded {
                        key,
                        kind,
                        query,
                        items,
                    });
                });
            }
            Effect::SetDefaultPaneMode(mode) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_default_pane_mode(mode);
                    });
                }
            }
            Effect::SetShowAgentActivity(show) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_show_agent_activity(show);
                    });
                }
            }
            Effect::SetAutoCollapseCompletedTurns(collapse) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        SidebarLayoutDb::default_db().set_auto_collapse_completed_turns(collapse);
                    });
                }
            }
            Effect::SetCocoEnabled(enabled) => {
                if !app.is_demo && !app.read_only {
                    tokio::task::spawn_blocking(move || {
                        let _ = corral_core::coco_frontoffice::set_coco_enabled(enabled);
                    });
                }
            }
            Effect::LoadCocoState => {
                if app.is_demo {
                    continue;
                }
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_enabled = corral_core::coco_frontoffice::coco_enabled();
                    if !coco_enabled {
                        let _ = tx_c.send(Action::CocoSnapshotLoaded {
                            coco_enabled: false,
                            summary: corral_core::coco_frontoffice::CocoSummarySnapshot::default(),
                            messages: Vec::new(),
                            latest_proactive_seq: None,
                            latest_proactive_text: None,
                        });
                        return;
                    }
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                    let is_working = corral_core::coco_frontoffice::CocoTurnRegistry::global()
                        .is_working_in_dir(&coco_dir, tid);
                    let summary =
                        corral_core::coco_frontoffice::coco_summary_snapshot(&coco_dir, is_working);
                    let items = corral_core::coco_frontoffice::project_coco_conversation(
                        &coco_dir, tid, 120,
                    )
                    .map(|(v, _, _)| v)
                    .unwrap_or_default();
                    let messages: Vec<infra::data::ConversationMessage> = items
                        .into_iter()
                        .map(|ev| {
                            infra::data::ConversationMessage::text_only(ev.role, ev.text, None)
                        })
                        .collect();
                    let (latest_proactive_seq, latest_proactive_text) =
                        corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&coco_dir)
                            .ok()
                            .and_then(|tl| tl.latest_proactive_event(tid).ok().flatten())
                            .map(|ev| (Some(ev.seq), Some(ev.text)))
                            .unwrap_or((None, None));
                    let _ = tx_c.send(Action::CocoSnapshotLoaded {
                        coco_enabled: true,
                        summary,
                        messages,
                        latest_proactive_seq,
                        latest_proactive_text,
                    });
                });
            }
            Effect::SendCocoMessage { text } => {
                if app.is_demo {
                    continue;
                }
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::ensure_coco_workspace();
                    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                    let cancel =
                        corral_core::coco_frontoffice::CocoTurnRegistry::global().begin(tid);
                    let res = corral_core::coco_frontoffice::run_frontoffice_turn(
                        &coco_dir,
                        tid,
                        &text,
                        None,
                        None,
                        "tui",
                        std::sync::Arc::clone(&cancel),
                    );
                    corral_core::coco_frontoffice::CocoTurnRegistry::global().finish(tid, &cancel);
                    match res {
                        Ok(_) => {
                            let _ = tx_c.send(Action::CocoTurnFinished {
                                ok: true,
                                error: None,
                            });
                        }
                        Err(e) => {
                            let _ = tx_c.send(Action::CocoTurnFinished {
                                ok: false,
                                error: Some(e.to_string()),
                            });
                        }
                    }
                });
            }
            Effect::CancelCocoTurn => {
                let _ = corral_core::coco_frontoffice::CocoTurnRegistry::global()
                    .cancel(corral_core::coco_timeline::DEFAULT_THREAD_ID);
            }
            Effect::MarkCocoRead => {
                if app.is_demo || app.read_only {
                    continue;
                }
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                    if let Ok(mut tl) =
                        corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&coco_dir)
                    {
                        if let Ok(Some(t)) = tl.get_thread(tid) {
                            let _ = tl.mark_thread_read(tid, t.latest_seq);
                        }
                    }
                });
            }
            Effect::LoadCocoMemory => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    match corral_core::coco_memory::CocoMemoryStore::open_in_dir(&coco_dir)
                        .and_then(|s| {
                            s.list(&corral_core::coco_memory::MemoryListFilter::default())
                        }) {
                        Ok(records) => {
                            let _ = tx_c.send(Action::CocoMemoryLoaded {
                                records,
                                status: String::new(),
                            });
                        }
                        Err(e) => {
                            let _ = tx_c.send(Action::CocoMemoryLoaded {
                                records: Vec::new(),
                                status: e.to_string(),
                            });
                        }
                    }
                });
            }
            Effect::DeleteCocoMemory(id) => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    let status =
                        match corral_core::coco_memory::CocoMemoryStore::open_in_dir(&coco_dir)
                            .and_then(|mut s| s.delete(&id, "tui"))
                        {
                            Ok(true) => format!("Removed {id}"),
                            Ok(false) => format!("Not found: {id}"),
                            Err(e) => e.to_string(),
                        };
                    let records = corral_core::coco_memory::CocoMemoryStore::open_in_dir(&coco_dir)
                        .and_then(|s| {
                            s.list(&corral_core::coco_memory::MemoryListFilter::default())
                        })
                        .unwrap_or_default();
                    let _ = tx_c.send(Action::CocoMemoryLoaded { records, status });
                });
            }
            Effect::LoadCocoJobs => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                    match corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&coco_dir)
                        .and_then(|tl| tl.list_jobs(tid, false, 50))
                    {
                        Ok(jobs) => {
                            let _ = tx_c.send(Action::CocoJobsLoaded {
                                jobs,
                                status: String::new(),
                            });
                        }
                        Err(e) => {
                            let _ = tx_c.send(Action::CocoJobsLoaded {
                                jobs: Vec::new(),
                                status: e.to_string(),
                            });
                        }
                    }
                });
            }
            Effect::CancelCocoJob(job_id) => {
                let tx_c = tx.clone();
                tokio::task::spawn_blocking(move || {
                    let coco_dir = corral_core::paths::coco_workspace_dir();
                    let tid = corral_core::coco_timeline::DEFAULT_THREAD_ID;
                    let status = match corral_core::coco_frontoffice::cancel_coco_job(
                        &coco_dir,
                        &job_id,
                        "Canceled from TUI.",
                        "tui",
                    ) {
                        Ok(Some(_)) => format!("Canceled {job_id}"),
                        Ok(None) => format!("Not found: {job_id}"),
                        Err(e) => e.to_string(),
                    };
                    let jobs =
                        corral_core::coco_timeline::CocoTimelineStore::open_in_dir(&coco_dir)
                            .and_then(|tl| tl.list_jobs(tid, false, 50))
                            .unwrap_or_default();
                    let _ = tx_c.send(Action::CocoJobsLoaded { jobs, status });
                });
            }
        }
    }
    should_quit
}

/// Resumes a historical session into a hosted tmux pane. Serialized with
/// `SendChatMessage`/`SwitchSessionModel` admission via the per-session lock so
/// a busy ACP turn cannot race a tmux handover; busy resumes refuse
/// non-destructively without clearing active/queued work or spawning tmux.
pub(crate) fn tui_resume_session_blocking(
    session: data::SessionItem,
    width: u16,
    height: u16,
    tx_h: UnboundedSender<Action>,
) {
    let session_lock = tmux::per_session_switch_lock(&session.key);
    let _session_guard = session_lock.lock().unwrap_or_else(|e| e.into_inner());
    if corral_core::acp_mux::is_active_acp_key(&session.key) {
        let _ = tx_h.send(Action::Toast(format!(
            "{} is currently finishing a turn over ACP — wait for it to finish or stop it before opening Terminal",
            session.runtime
        )));
        return;
    }
    if let Some(existing_tmux) = find_existing_hosted_tmux(&session.runtime, &session.id) {
        let _ = tx_h.send(Action::HostedCreated {
            key: session.key.clone(),
            pending_key: None,
            tmux_name: existing_tmux,
            runtime: session.runtime.clone(),
            cwd: session.cwd,
            as_split: false,
        });
        return;
    }
    if let Some((key, tmux_name)) = tmux::host_resume_session(
        &session.runtime,
        &session.id,
        &session.path,
        &session.cwd,
        width,
        height,
    ) {
        let _ = tx_h.send(Action::HostedCreated {
            key: key.clone(),
            pending_key: None,
            tmux_name: tmux_name.clone(),
            runtime: session.runtime.clone(),
            cwd: session.cwd,
            as_split: false,
        });
        spawn_early_exit_monitor(tx_h, key, session.runtime, tmux_name);
    } else {
        let _ = tx_h.send(Action::Toast(format!(
            "Failed to resume {}",
            session.runtime
        )));
    }
}

/// Resolves an already-live hosted tmux pane for `(runtime, session_id)` from
/// `corral-keepalive` so local TUI never spawns a duplicate process when a pane
/// was created concurrently (e.g. from Mac/iPhone or another TUI window).
fn find_existing_hosted_tmux(runtime: &str, session_id: &str) -> Option<String> {
    if runtime.is_empty() || session_id.is_empty() {
        return None;
    }
    let hosted = tmux::list_hosted_sessions();
    if let Some(entry) = hosted.get(&format!("{runtime}:{session_id}")) {
        return Some(entry.tmux_name.clone());
    }
    let alnum_sid: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let short_id: String = alnum_sid.chars().take(8).collect();
    if !short_id.is_empty() {
        if let Some(entry) = hosted.get(&format!("{runtime}:{short_id}")) {
            return Some(entry.tmux_name.clone());
        }
        if alnum_sid != short_id {
            if let Some(entry) = hosted.get(&format!("{runtime}:{alnum_sid}")) {
                return Some(entry.tmux_name.clone());
            }
        }
    }
    if alnum_sid.is_empty() {
        return None;
    }
    // Fall back to a host-generated 8+ char ident prefix only when it maps to a
    // single live hosted pane; reject empty or ambiguous matches.
    let mut matches = hosted.values().filter(|entry| {
        if entry.runtime != runtime {
            return false;
        }
        let alnum_ident: String = entry
            .ident
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        !alnum_ident.is_empty() && alnum_ident.len() >= 8 && alnum_sid.starts_with(&alnum_ident)
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.tmux_name.clone())
}
