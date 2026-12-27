use super::*;
use crate::app::modal::Modal;
use crate::app::state::TextSelection;
use crate::infra::data::ACTIVE_RUNTIMES;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use terminal::proto::PointerShape;

fn make_demo_app() -> AppState {
    let (ws, convs, ansi) = data::build_demo_workspace();
    let mut installed = HashMap::new();
    for rt in ACTIVE_RUNTIMES {
        installed.insert((*rt).to_string(), true);
    }
    AppState::new(
        ws,
        Palette::dark(),
        convs,
        Some(ansi),
        1.0,
        installed,
        true,
        true,
    )
}

fn key(code: KeyCode, mods: KeyModifiers) -> Action {
    Action::Key(KeyEvent::new(code, mods))
}

fn test_screen_text(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn test_rect_text(buf: &ratatui::buffer::Buffer, rect: ratatui::layout::Rect) -> String {
    let mut out = String::new();
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn test_is_art_braille(sym: &str) -> bool {
    sym.chars()
        .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c) && c != '\u{2800}')
}

fn test_braille_bounds(
    buf: &ratatui::buffer::Buffer,
    rect: ratatui::layout::Rect,
) -> Option<(u16, u16, u16, u16)> {
    let mut bounds: Option<(u16, u16, u16, u16)> = None;
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            if test_is_art_braille(buf[(x, y)].symbol()) {
                bounds = Some(match bounds {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
    }
    bounds
}

fn test_insert_empty_session(app: &mut AppState, runtime: &str, id: &str) -> String {
    let key = format!("{runtime}:{id}");
    app.data.sessions.insert(
        key.clone(),
        data::SessionItem {
            key: key.clone(),
            runtime: runtime.into(),
            id: id.into(),
            path: String::new(),
            cwd: "/tmp/art-project".into(),
            project_label: "art-project".into(),
            title: format!("Empty {runtime}"),
            mtime: 1_800_000_000.0,
            live: false,
            hosted_tmux_name: None,
            loop_count: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            status_tag: String::new(),
            dot: data::AttentionDot::None,
            needs_attention: false,
            completion_id: String::new(),
            terminal_error_retryable: None,
            event_time: None,
            question_token: None,
            delegated_run: None,
        },
    );
    if !app.data.order.contains(&key) {
        app.data.order.push(key.clone());
    }
    app.conversations.remove(&key);
    key
}

fn test_assert_empty_art(
    buf: &ratatui::buffer::Buffer,
    viewport: ratatui::layout::Rect,
    runtime: &str,
) {
    let art = crate::ui::chat_empty_art::select_empty_art(
        runtime,
        viewport.width as usize,
        viewport.height as usize,
    )
    .unwrap_or_else(|| panic!("missing art for {runtime}"));
    let x0 = viewport.x + ((viewport.width as usize - art.width) / 2) as u16;
    let y0 = viewport.y + ((viewport.height as usize - art.height) / 2) as u16;
    for (row, line) in art.lines.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let x = x0 + col as u16;
            let y = y0 + row as u16;
            let sym = buf[(x, y)].symbol();
            assert_eq!(
                sym,
                ch.to_string(),
                "art mismatch for {runtime} at ({x},{y})"
            );
        }
    }
    for y in viewport.y..viewport.y + viewport.height {
        for x in viewport.x..viewport.x + viewport.width {
            let in_block =
                x >= x0 && x < x0 + art.width as u16 && y >= y0 && y < y0 + art.height as u16;
            if !in_block {
                assert!(
                    !test_is_art_braille(buf[(x, y)].symbol()),
                    "unexpected Braille outside {runtime} art at ({x},{y})"
                );
            }
        }
    }
    let (bx0, by0, bx1, by1) = test_braille_bounds(buf, viewport).expect("art bounds");
    assert_eq!((bx0, by0), (x0, y0), "{runtime} art origin");
    assert_eq!(
        (bx1 + 1 - bx0, by1 + 1 - by0),
        (art.width as u16, art.height as u16),
        "{runtime} art size"
    );
    let left = bx0 - viewport.x;
    let right = viewport.x + viewport.width - 1 - bx1;
    assert!(
        left.abs_diff(right) <= 1,
        "{runtime} art not horizontally centered: left={left} right={right} viewport={viewport:?}"
    );
    let top = by0 - viewport.y;
    let bottom = viewport.y + viewport.height - 1 - by1;
    assert!(
        top.abs_diff(bottom) <= 1,
        "{runtime} art not vertically centered: top={top} bottom={bottom} viewport={viewport:?}"
    );
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
mod suite_05;
mod suite_06;
mod suite_07;
mod suite_08;
mod suite_09;

#[allow(unused_imports)]
use suite_06::*;
#[allow(unused_imports)]
use suite_07::*;
