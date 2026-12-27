#[allow(unused_imports)]
use corral_tui::{app, core, infra, terminal, ui};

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

pub(crate) fn chat_tail_signature(messages: &[data::ConversationMessage]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut h);
    for msg in messages.iter().rev().take(8) {
        msg.role.hash(&mut h);
        msg.text.hash(&mut h);
        msg.ts_epoch.map(f64::to_bits).hash(&mut h);
        msg.tools.hash(&mut h);
    }
    h.finish()
}

pub(crate) fn spawn_open_pane_freshness_check(app: &AppState, tx: &UnboundedSender<Action>) {
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    let targets: Vec<_> = app
        .panes
        .iter()
        .filter_map(|p| {
            let key = &p.session_key;
            if key.starts_with("shell:") || app.pending_convs.contains(key) {
                return None;
            }
            let session = app.data.sessions.get(key)?;
            let is_active_chat = p.is_chat_view()
                && (p.chat_sending
                    || !app.optimistic_msgs_for(key).is_empty()
                    || p.question_panel.is_active()
                    || !p.chat_streaming_text.is_empty()
                    || p.chat_stream_anchor_prompt.is_some()
                    || p.chat_working_status.is_some()
                    || (session.live && session.dot == data::AttentionDot::Working)
                    || app
                        .chat_fast_poll_until
                        .is_some_and(|dl| Instant::now() < dl));
            if session.path.is_empty() && !is_active_chat {
                return None;
            }
            let cached_sig = app
                .conversations
                .get(key)
                .map(|msgs| chat_tail_signature(msgs));
            let cached_prompt_req = p.question_panel.request_id().map(str::to_string);
            let cached_prompt_count = p.question_panel.prompts.len();
            Some((
                session.clone(),
                app.conv_file_fps.get(key).copied(),
                is_active_chat,
                cached_sig,
                cached_prompt_req,
                cached_prompt_count,
            ))
        })
        .collect();
    if targets.is_empty() || IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    let tx_c = tx.clone();
    tokio::task::spawn_blocking(move || {
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                IN_FLIGHT.store(false, Ordering::Release);
            }
        }
        let _guard = ResetGuard;
        for (
            session,
            cached_fp,
            is_active_chat,
            cached_sig,
            cached_prompt_req,
            cached_prompt_count,
        ) in targets
        {
            let cur_fp = data::conversation_session_fingerprint(&session);
            let fp_changed = cur_fp != 0 && cached_fp != Some(cur_fp);
            if fp_changed || (is_active_chat && cur_fp == 0) {
                let stamp = SessionConvStamp::from_session(&session);
                let (messages, prompts) = data::load_conversation_with_prompts(&session);
                let msg_changed = fp_changed || cached_sig != Some(chat_tail_signature(&messages));
                let next_req = prompts.first().map(|p| p.request_id.as_str());
                let prompt_changed = msg_changed
                    || cached_prompt_req.as_deref() != next_req
                    || cached_prompt_count != prompts.len();
                let key = session.key;
                if msg_changed {
                    let _ = tx_c.send(Action::ConversationLoaded {
                        key: key.clone(),
                        messages,
                        stamp,
                        file_fp: cur_fp,
                    });
                }
                if prompt_changed {
                    let _ = tx_c.send(Action::SessionPromptsLoaded { key, prompts });
                }
            }
        }
    });
}

pub(crate) fn parse_path_plugin_name(fname: &str, is_windows: bool) -> Option<String> {
    let lower = fname.to_ascii_lowercase();
    if lower.ends_with(".old")
        || lower.contains(".old.")
        || lower.contains(".new.")
        || lower.contains(".bak.")
        || lower.ends_with(".bak")
        || lower.ends_with(".tmp")
        || lower.contains(".tmp.")
    {
        return None;
    }
    let after_prefix = if is_windows {
        if !lower.starts_with("corral-") {
            return None;
        }
        &fname["corral-".len()..]
    } else {
        fname.strip_prefix("corral-")?
    };
    let stem = if is_windows {
        let ap_lower = after_prefix.to_ascii_lowercase();
        let ext = [".exe", ".cmd", ".bat", ".com"]
            .iter()
            .find(|e| ap_lower.ends_with(*e))?;
        &after_prefix[..after_prefix.len() - ext.len()]
    } else {
        after_prefix
    };
    if stem.is_empty() {
        return None;
    }
    let stem_lower = stem.to_ascii_lowercase();
    if matches!(
        stem_lower.as_str(),
        "rs" | "tui" | "tui-rs" | "daemon" | "remote" | "host"
    ) {
        return None;
    }
    Some(stem.to_string())
}

pub(crate) fn collect_plugin_rows() -> Vec<app::modal::PluginRow> {
    let idx = corral_core::plugins::load_plugin_index();
    let mut rows = Vec::new();
    let mut installed_cmds: HashSet<String> = HashSet::new();
    for (name, entry) in idx.plugins {
        for c in &entry.commands {
            installed_cmds.insert(c.to_ascii_lowercase());
        }
        rows.push(app::modal::PluginRow {
            kind: app::modal::PluginRowKind::Installed,
            name,
            version: entry.version,
            description: entry.description,
            enabled: entry.enabled,
            commands: entry.commands,
            status: "installed".to_string(),
            entrypoint: entry.entrypoint,
        });
    }
    for &cat in corral_core::plugins::OFFICIAL_CATALOG_NAMES {
        if !rows.iter().any(|r| r.name == cat) {
            rows.push(app::modal::PluginRow {
                kind: app::modal::PluginRowKind::Catalog,
                name: cat.to_string(),
                version: String::new(),
                description: format!("Official {cat} plugin"),
                enabled: false,
                commands: vec![cat.to_string()],
                status: "official catalog (press i to install)".to_string(),
                entrypoint: String::new(),
            });
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let mut seen_bin = HashSet::new();
        for dir in std::env::split_paths(&path_var) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for ent in entries.flatten() {
                let fname = ent.file_name().to_string_lossy().into_owned();
                let Some(cmd_suffix) = parse_path_plugin_name(&fname, cfg!(windows)) else {
                    continue;
                };
                let cmd_lower = cmd_suffix.to_ascii_lowercase();
                if installed_cmds.contains(&cmd_lower) || !seen_bin.insert(cmd_lower) {
                    continue;
                }
                let p = ent.path();
                if !p.is_file() {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let exec = std::fs::metadata(&p)
                        .map(|m| m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false);
                    if !exec {
                        continue;
                    }
                }
                rows.push(app::modal::PluginRow {
                    kind: app::modal::PluginRowKind::Path,
                    name: cmd_suffix.clone(),
                    version: String::new(),
                    description: p.display().to_string(),
                    enabled: true,
                    commands: vec![cmd_suffix],
                    status: "PATH binary".to_string(),
                    entrypoint: p.display().to_string(),
                });
            }
        }
    }
    rows
}

pub(crate) fn spawn_early_exit_monitor(
    tx: UnboundedSender<Action>,
    key: String,
    runtime: String,
    tmux_name: String,
) {
    if tmux_name == "__demo_live__" {
        return;
    }
    tokio::task::spawn_blocking(move || {
        for wait_ms in [450u64, 700u64] {
            std::thread::sleep(Duration::from_millis(wait_ms));
            let Ok(out) = tmux::tmux_cmd()
                .args([
                    "list-panes",
                    "-t",
                    &tmux_name,
                    "-F",
                    "#{pane_dead}|#{pane_dead_status}",
                ])
                .output()
            else {
                return;
            };
            if !out.status.success() {
                return;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first_line) = text.lines().next() {
                if let Some((dead, code_s)) = first_line.trim().split_once('|') {
                    if dead == "1" {
                        let code = code_s.trim().parse::<i32>().ok();
                        if code != Some(0) {
                            let cap = tmux::tmux_cmd()
                                .args(["capture-pane", "-p", "-t", &tmux_name, "-S", "-40"])
                                .output()
                                .ok()
                                .filter(|o| o.status.success())
                                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                                .unwrap_or_default();
                            let mut tail: Vec<String> = cap
                                .lines()
                                .map(|l| l.trim_end().to_string())
                                .filter(|l| !l.trim().is_empty())
                                .collect();
                            if tail.len() > 12 {
                                tail = tail.split_off(tail.len() - 12);
                            }
                            let _ = tx.send(Action::StartupProcessExited {
                                key,
                                runtime,
                                exit_code: code,
                                output_tail: tail,
                            });
                        }
                        return;
                    }
                }
            }
        }
    });
}

pub(crate) fn session_item_from_snapshot(
    s: &corral_core::snapshot::SnapshotSession,
) -> data::SessionItem {
    let title = s
        .native_title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| t.to_string())
        .unwrap_or_else(|| s.fallback_title.clone());
    let project_label = s
        .cwd
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|p| !p.is_empty())
        .unwrap_or("project")
        .to_string();
    data::SessionItem {
        key: s.key(),
        runtime: s.source.clone(),
        id: s.id.clone(),
        path: s.path.clone(),
        cwd: s.cwd.clone(),
        project_label,
        title,
        mtime: s.mtime,
        live: s.live || s.keepalive_name.is_some(),
        hosted_tmux_name: s.keepalive_name.clone(),
        loop_count: s.loop_count,
        first_user_msg: s.first_user_msg.clone(),
        last_user_msg: s.last_user_msg.clone(),
        last_agent_msg: s.last_agent_msg.clone(),
        status_tag: s.status_tag.clone(),
        completion_id: s.completion_id.clone(),
        terminal_error_retryable: s.terminal_error_retryable,
        event_time: s.event_time,
        question_token: None,
        dot: data::AttentionDot::None,
        needs_attention: false,
        delegated_run: None,
    }
}

pub(crate) fn color_to_hex(c: ratatui::style::Color, fallback: &str) -> String {
    match c {
        ratatui::style::Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => fallback.to_string(),
    }
}

pub(crate) fn svg_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_geometric_glyph_svg(
    sym: &str,
    px: f64,
    py: f64,
    cw: f64,
    ch: f64,
    fg: &str,
) -> Option<String> {
    let rect = |x: f64, y: f64, w: f64, h: f64| {
        format!(
            "<rect x=\"{x:.2}\" y=\"{y:.2}\" width=\"{w:.2}\" height=\"{h:.2}\" fill=\"{fg}\" shape-rendering=\"crispEdges\"/>\n"
        )
    };
    let cx = px + cw * 0.5;
    let cy = py + ch * 0.5;
    let left = px;
    let right = px + cw;
    let top = py;
    let bottom = py + ch;
    let thin = 1.2_f64;
    let heavy = 2.4_f64;
    let r = 2.8_f64;
    let path = |d: String| {
        format!("<path d=\"{d}\" fill=\"none\" stroke=\"{fg}\" stroke-width=\"{thin:.1}\"/>\n")
    };

    match sym {
        // Block Elements (edge-to-edge fill matching iTerm2/Ghostty/WezTerm/Kitty synthesis)
        "▏" => Some(rect(px, py, cw * 0.125, ch)),
        "▎" => Some(rect(px, py, cw * 0.25, ch)),
        "▍" => Some(rect(px, py, cw * 0.375, ch)),
        "▌" => Some(rect(px, py, cw * 0.5, ch)),
        "▋" => Some(rect(px, py, cw * 0.625, ch)),
        "▊" => Some(rect(px, py, cw * 0.75, ch)),
        "▉" => Some(rect(px, py, cw * 0.875, ch)),
        "█" => Some(rect(px, py, cw, ch)),
        "▐" => Some(rect(px + cw * 0.5, py, cw * 0.5, ch)),
        "▀" => Some(rect(px, py, cw, ch * 0.5)),
        "▄" => Some(rect(px, py + ch * 0.5, cw, ch * 0.5)),
        "▖" => Some(rect(px, py + ch * 0.5, cw * 0.5, ch * 0.5)),
        "▗" => Some(rect(px + cw * 0.5, py + ch * 0.5, cw * 0.5, ch * 0.5)),
        "▘" => Some(rect(px, py, cw * 0.5, ch * 0.5)),
        "▝" => Some(rect(px + cw * 0.5, py, cw * 0.5, ch * 0.5)),

        // Straight Box Drawing (exact edge-to-edge spans, zero vertical/horizontal gaps)
        "│" => Some(rect(cx - thin * 0.5, py, thin, ch)),
        "┃" => Some(rect(cx - heavy * 0.5, py, heavy, ch)),
        "─" => Some(rect(px, cy - thin * 0.5, cw, thin)),
        "━" => Some(rect(px, cy - heavy * 0.5, cw, heavy)),

        // Corners & Junctions
        "┌" => Some(path(format!(
            "M {cx:.2} {bottom:.2} L {cx:.2} {cy:.2} L {right:.2} {cy:.2}"
        ))),
        "┐" => Some(path(format!(
            "M {left:.2} {cy:.2} L {cx:.2} {cy:.2} L {cx:.2} {bottom:.2}"
        ))),
        "└" => Some(path(format!(
            "M {cx:.2} {top:.2} L {cx:.2} {cy:.2} L {right:.2} {cy:.2}"
        ))),
        "┘" => Some(path(format!(
            "M {left:.2} {cy:.2} L {cx:.2} {cy:.2} L {cx:.2} {top:.2}"
        ))),
        "╭" => Some(path(format!(
            "M {cx:.2} {bottom:.2} L {cx:.2} {:.2} Q {cx:.2} {cy:.2} {:.2} {cy:.2} L {right:.2} {cy:.2}",
            cy + r,
            cx + r
        ))),
        "╮" => Some(path(format!(
            "M {left:.2} {cy:.2} L {:.2} {cy:.2} Q {cx:.2} {cy:.2} {cx:.2} {:.2} L {cx:.2} {bottom:.2}",
            cx - r,
            cy + r
        ))),
        "╰" => Some(path(format!(
            "M {cx:.2} {top:.2} L {cx:.2} {:.2} Q {cx:.2} {cy:.2} {:.2} {cy:.2} L {right:.2} {cy:.2}",
            cy - r,
            cx + r
        ))),
        "╯" => Some(path(format!(
            "M {left:.2} {cy:.2} L {:.2} {cy:.2} Q {cx:.2} {cy:.2} {cx:.2} {:.2} L {cx:.2} {top:.2}",
            cx - r,
            cy - r
        ))),
        "├" => Some(path(format!(
            "M {cx:.2} {top:.2} L {cx:.2} {bottom:.2} M {cx:.2} {cy:.2} L {right:.2} {cy:.2}"
        ))),
        "┤" => Some(path(format!(
            "M {cx:.2} {top:.2} L {cx:.2} {bottom:.2} M {left:.2} {cy:.2} L {cx:.2} {cy:.2}"
        ))),
        "┬" => Some(path(format!(
            "M {left:.2} {cy:.2} L {right:.2} {cy:.2} M {cx:.2} {cy:.2} L {cx:.2} {bottom:.2}"
        ))),
        "┴" => Some(path(format!(
            "M {left:.2} {cy:.2} L {right:.2} {cy:.2} M {cx:.2} {top:.2} L {cx:.2} {cy:.2}"
        ))),
        "┼" => Some(path(format!(
            "M {left:.2} {cy:.2} L {right:.2} {cy:.2} M {cx:.2} {top:.2} L {cx:.2} {bottom:.2}"
        ))),
        _ => None,
    }
}

pub(crate) fn render_buffer_to_svg(
    buf: &ratatui::buffer::Buffer,
    w: u16,
    h: u16,
    pal: &Palette,
) -> String {
    let cw = 8.4_f64;
    let ch = 18.0_f64;
    let pad = 12.0_f64;
    let svg_w = pad * 2.0 + (w as f64) * cw;
    let svg_h = pad * 2.0 + (h as f64) * ch;
    let bg_default = color_to_hex(pal.background, "#171a1b");
    let fg_default = color_to_hex(pal.foreground, "#d7dcdb");
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{svg_w:.1}\" height=\"{svg_h:.1}\" viewBox=\"0 0 {svg_w:.1} {svg_h:.1}\">\n\
         <rect width=\"100%\" height=\"100%\" rx=\"8\" fill=\"{bg_default}\"/>\n\
         <g font-family=\"SFMono-Regular,Menlo,Monaco,Consolas,monospace\" font-size=\"13\">\n"
    );
    for y in 0..h {
        let py = pad + (y as f64) * ch;
        let mut x = 0u16;
        while x < w {
            let cell = &buf[(x, y)];
            let sym = cell.symbol();
            let cell_w = unicode_width::UnicodeWidthStr::width(sym).clamp(1, 2) as u16;
            let draw_w = cell_w.min(w - x);
            let cbg = color_to_hex(cell.bg, &bg_default);
            if cbg != bg_default {
                let px = pad + (x as f64) * cw;
                let rw = (draw_w as f64) * cw;
                out.push_str(&format!(
                    "<rect x=\"{px:.1}\" y=\"{py:.1}\" width=\"{rw:.1}\" height=\"{ch:.1}\" fill=\"{cbg}\" shape-rendering=\"crispEdges\"/>\n"
                ));
            }
            if !sym.trim().is_empty() {
                let px = pad + (x as f64) * cw;
                let cfg = color_to_hex(cell.fg, &fg_default);
                if let Some(geom) = render_geometric_glyph_svg(sym, px, py, cw, ch, &cfg) {
                    out.push_str(&geom);
                } else {
                    let ty = py + 13.5;
                    let bold = if cell.modifier.contains(ratatui::style::Modifier::BOLD) {
                        " font-weight=\"bold\""
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        "<text x=\"{px:.1}\" y=\"{ty:.1}\" fill=\"{cfg}\"{bold}>{}</text>\n",
                        svg_escape(sym)
                    ));
                }
            }
            x += draw_w;
        }
    }
    out.push_str("</g>\n</svg>\n");
    out
}

pub(crate) fn resolve_pointer_shape(app: &AppState, x: u16, y: u16) -> PointerShape {
    // When a modal is open, block all underlying background hit regions (cards, resizer,
    // topbar, pane close buttons) and only expose modal controls + modal footer shortcuts.
    if !app.modals.is_empty() {
        let over_modal_clickable = app
            .hits
            .footer_item_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
            || (matches!(app.modals.last(), Some(app::modal::Modal::NewSession(_)))
                && (app
                    .hits
                    .ns_dir_tree_rects
                    .iter()
                    .any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_qs_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || hit(app.hits.ns_open_folder_rect, x, y)
                    || hit(app.hits.ns_add_runtime_rect, x, y)
                    || hit(app.hits.ns_cr_back_rect, x, y)
                    || app.hits.ns_cr_base_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || hit(app.hits.ns_cr_save_rect, x, y)
                    || app.hits.ns_cr_delete_rects.iter().any(|&r| hit(r, x, y))
                    || app
                        .hits
                        .model_picker_model_rects
                        .iter()
                        .any(|(r, _)| hit(*r, x, y))
                    || app
                        .hits
                        .model_effort_rects
                        .iter()
                        .any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_proj_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_rt_edit_rects.iter().any(|(r, _)| hit(*r, x, y))
                    || app.hits.ns_rt_rects.iter().any(|(r, _)| hit(*r, x, y))))
            || (matches!(
                app.modals.last(),
                Some(app::modal::Modal::ModelPicker { .. })
            ) && (app
                .hits
                .model_picker_model_rects
                .iter()
                .any(|(r, _)| hit(*r, x, y))
                || app
                    .hits
                    .model_effort_rects
                    .iter()
                    .any(|(r, _)| hit(*r, x, y))))
            || hit(app.hits.image_viewer_close_rect, x, y)
            || hit(app.hits.image_viewer_open_rect, x, y)
            || app.hits.modal_item_rects.iter().any(|(r, _)| hit(*r, x, y));

        return if over_modal_clickable {
            PointerShape::Pointer
        } else {
            PointerShape::Default
        };
    }
    if app.dragging_chat_scrollbar.is_some() {
        return PointerShape::Pointer;
    }

    if app.dragging_resizer || hit(app.hits.resizer_rect, x, y) {
        return PointerShape::EwResize;
    }

    if app.update_panel_visible {
        let clickable = hit(app.hits.update_panel_primary_rect, x, y)
            || hit(app.hits.update_panel_secondary_rect, x, y);
        return if clickable {
            PointerShape::Pointer
        } else {
            PointerShape::Default
        };
    }
    let update_toast_visible = app.update_toast_visible();
    let over_filter_clear = !app.filter_query.is_empty()
        && hit(app.hits.filter_input_rect, x, y)
        && app.hits.filter_input_rect.width >= 3
        && x >= app.hits.filter_input_rect.x + app.hits.filter_input_rect.width - 3;

    let over_clickable = (update_toast_visible
        && (hit(app.hits.update_toast_close_rect, x, y) || hit(app.hits.update_toast_rect, x, y)))
        || app
            .hits
            .notification_toast_close_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .notification_toast_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || hit(app.hits.new_session_rect, x, y)
        || over_filter_clear
        || (!app.runtime_filters.is_empty() && hit(app.hits.agent_clear_rect, x, y))
        || hit(app.hits.agent_chip_rect, x, y)
        || (!app.project_filters.is_empty() && hit(app.hits.project_clear_rect, x, y))
        || hit(app.hits.project_chip_rect, x, y)
        || hit(app.hits.focus_chip_rect, x, y)
        || hit(app.hits.sidebar_toggle_rect, x, y)
        || hit(app.hits.footer_brand_rect, x, y)
        || app
            .hits
            .footer_item_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .topbar_runtime_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app.hits.pane_close_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app.hits.pane_model_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_question_header_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_question_step_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app
            .hits
            .chat_question_option_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app
            .hits
            .chat_question_custom_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_question_submit_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_image_open_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app.hits.chat_image_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .preview_resume_rects
            .iter()
            .any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .hud_prompt_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app.hits.hud_latest_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app.hits.hud_rects.iter().any(|(r, _)| hit(*r, x, y))
        || app
            .hits
            .chat_scrollbar_hits
            .iter()
            .any(|h| hit(h.hot_lane, x, y))
        || app
            .hits
            .sticky_anchor_rects
            .iter()
            .any(|(r, _, _)| hit(*r, x, y))
        || app.hits.list_row_rects.iter().any(|(r, idx)| {
            hit(*r, x, y) && app.rows.get(*idx).is_some_and(|row| row.is_selectable())
        });

    if over_clickable {
        PointerShape::Pointer
    } else {
        PointerShape::Default
    }
}

pub(crate) fn update_pointer_shape(app: &AppState, x: u16, y: u16, tracker: &mut PointerTracker) {
    tracker.set(resolve_pointer_shape(app, x, y));
}

#[cfg(test)]
mod tests {
    use super::parse_path_plugin_name;

    #[test]
    fn parse_path_plugin_name_filters_core_and_backup_binaries() {
        // Windows rules
        assert_eq!(parse_path_plugin_name("corral-tui-rs.exe", true), None);
        assert_eq!(
            parse_path_plugin_name("corral-tui-rs.exe.old.7492.1796698740808", true),
            None
        );
        assert_eq!(parse_path_plugin_name("corral-rs.exe", true), None);
        assert_eq!(parse_path_plugin_name("corral-host.exe", true), None);
        assert_eq!(parse_path_plugin_name("corral-daemon.exe", true), None);
        assert_eq!(parse_path_plugin_name("corral-remote.exe", true), None);
        assert_eq!(parse_path_plugin_name("corral-foo.dll", true), None);
        assert_eq!(parse_path_plugin_name("corral-foo", true), None);
        assert_eq!(
            parse_path_plugin_name("corral-foo.exe", true),
            Some("foo".into())
        );
        assert_eq!(
            parse_path_plugin_name("Corral-Bar.CMD", true),
            Some("Bar".into())
        );
        assert_eq!(parse_path_plugin_name("corral-foo.exe.new.123", true), None);

        // Unix rules
        assert_eq!(parse_path_plugin_name("corral-tui-rs", false), None);
        assert_eq!(parse_path_plugin_name("corral-rs", false), None);
        assert_eq!(parse_path_plugin_name("corral-host", false), None);
        assert_eq!(parse_path_plugin_name("corral-foo.old", false), None);
        assert_eq!(
            parse_path_plugin_name("corral-foo", false),
            Some("foo".into())
        );
    }
}
