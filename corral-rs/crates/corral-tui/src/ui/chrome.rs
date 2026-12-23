//! Top adaptive runtime bar & Python-compatible global shortcut footer.
//! Rendered directly into Ratatui's cell `Buffer` with zero `Paragraph`/`Graphemes` overhead.

use crate::app::state::{AppState, FooterAction};
use crate::core::theme::runtime_display_name;
use crate::core::REPO_SLUG;
use crate::ui::{draw_str, fill_row, truncate_ellipsis, CellStyle};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

pub fn render_top_bar(frame: &mut Frame, area: Rect, app: &mut AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let pal = app.palette;
    let lang = app.lang;
    let buf = frame.buffer_mut();
    let y = area.y;
    let right_edge = area.x.saturating_add(area.width);

    fill_row(buf, area.x, y, area.width, pal.foreground, pal.footer_bg);

    let actually_shown = app.sidebar_visible && app.hits.sidebar_rect.width > 0;
    let toggle = if actually_shown { " ◀ " } else { " ▶ " };
    let toggle_fg = if actually_shown {
        pal.soft
    } else {
        pal.primary
    };
    app.hits.sidebar_toggle_rect = Rect::new(area.x, y, 3, 1);
    let mut cx = draw_str(
        buf,
        area.x,
        y,
        right_edge,
        toggle,
        CellStyle::plain(toggle_fg, pal.footer_bg),
    );

    // Stack array avoids heap Vec allocation on every frame
    let mut chips: [(&str, &str); 7] = [("", ""); 7];
    let mut chip_count = 0usize;
    chips[chip_count] = ("shell", lang.terminal_label());
    chip_count += 1;
    for rt in app.installed_runtime_ids() {
        chips[chip_count] = (rt, runtime_display_name(rt));
        chip_count += 1;
    }
    let chips_slice = &chips[..chip_count];

    let new_pane_prefix = format!("{} ", lang.new_pane_label());
    let collapsed = format!("{} ▾ ", lang.new_pane_label());
    let collapsed_w = collapsed.width();

    let full_chips_w: usize = new_pane_prefix.width()
        + chips_slice
            .iter()
            .map(|(_, lbl)| lbl.width() + 3)
            .sum::<usize>();
    let toggle_w = 3usize;

    // Always reserve space for at least the collapsed `+ New pane ▾ ` menu so long toasts
    // never push `+ New pane` off the right edge.
    let min_right_reserve = collapsed_w + 1;
    let max_toast_w = (area.width as usize).saturating_sub(toggle_w + min_right_reserve + 2);
    let badge_w = if let Some(ref toast) = app.status_toast {
        if max_toast_w >= 4 {
            let clipped = truncate_ellipsis(toast, max_toast_w);
            let x0 = cx;
            let toast_st = CellStyle::plain(pal.primary, pal.footer_bg);
            cx = draw_str(buf, cx, y, right_edge, " ", toast_st);
            cx = draw_str(
                buf,
                cx,
                y,
                right_edge.saturating_sub(min_right_reserve as u16),
                &clipped,
                toast_st,
            );
            cx = draw_str(
                buf,
                cx,
                y,
                right_edge.saturating_sub(min_right_reserve as u16),
                " ",
                toast_st,
            );
            (cx - x0) as usize
        } else {
            0
        }
    } else {
        0
    };

    let avail_right = (area.width as usize).saturating_sub(toggle_w + badge_w + 1);

    if full_chips_w <= avail_right {
        let gap = (area.width as usize).saturating_sub(toggle_w + badge_w + full_chips_w);
        let mut rx = area.x.saturating_add((toggle_w + badge_w + gap) as u16);
        rx = draw_str(
            buf,
            rx,
            y,
            right_edge,
            &new_pane_prefix,
            CellStyle::plain(pal.dim, pal.footer_bg),
        );
        let chip_st = CellStyle::plain(pal.soft, pal.surface);
        for &(rt_id, lbl) in chips_slice {
            let cw = (lbl.width() + 2) as u16;
            app.hits
                .topbar_runtime_rects
                .push((Rect::new(rx, y, cw, 1), rt_id.to_string()));
            rx = draw_str(buf, rx, y, right_edge, " ", chip_st);
            rx = draw_str(buf, rx, y, right_edge, lbl, chip_st);
            rx = draw_str(buf, rx, y, right_edge, " ", chip_st);
            rx = rx.saturating_add(1);
        }
    } else {
        let rx = right_edge.saturating_sub(collapsed_w as u16);
        app.hits.topbar_runtime_rects.push((
            Rect::new(rx, y, collapsed_w as u16, 1),
            "__menu__".to_string(),
        ));
        draw_str(
            buf,
            rx,
            y,
            right_edge,
            &collapsed,
            CellStyle::bold(pal.soft, pal.surface),
        );
    }
}

/// Bottom bar with clickable global shortcut hints (owner ruling 2026-12-08:
/// every active global shortcut must be visibly listed in the bottom-left footer):
/// `^n New  ^f Search  ^p Pin  ^t Actions  ^s Settings  ^q Quit`
pub fn render_footer(frame: &mut Frame, area: Rect, app: &mut AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let pal = app.palette;
    let buf = frame.buffer_mut();
    let y = area.y;
    let right_edge = area.x.saturating_add(area.width);

    fill_row(buf, area.x, y, area.width, pal.foreground, pal.footer_bg);

    let lang = app.lang;
    let main_items: [(&str, &str, FooterAction); 6] = [
        ("^n", lang.footer_new(), FooterAction::NewSession),
        ("^f", lang.footer_search(), FooterAction::Search),
        ("^p", lang.footer_pin(), FooterAction::Pin),
        ("^t", lang.footer_actions(), FooterAction::Actions),
        ("^s", lang.footer_settings(), FooterAction::Settings),
        ("^q", lang.footer_quit(), FooterAction::Quit),
    ];
    let smart_main_items: [(&str, &str, FooterAction); 5] = [
        ("^n", lang.footer_new(), FooterAction::NewSession),
        ("^f", lang.footer_search(), FooterAction::Search),
        ("^t", lang.footer_actions(), FooterAction::Actions),
        ("^s", lang.footer_settings(), FooterAction::Settings),
        ("^q", lang.footer_quit(), FooterAction::Quit),
    ];
    let modal_key = |code: KeyCode| FooterAction::ModalKey(KeyEvent::new(code, KeyModifiers::NONE));
    let delete_items = [
        ("x", "Confirm delete", modal_key(KeyCode::Char('x'))),
        ("Esc", "Cancel", modal_key(KeyCode::Esc)),
    ];
    let plugins_items = [
        ("Space", "Toggle", modal_key(KeyCode::Char(' '))),
        ("x", "Remove", modal_key(KeyCode::Char('x'))),
        ("d", "Doctor", modal_key(KeyCode::Char('d'))),
        ("r", "Refresh", modal_key(KeyCode::Char('r'))),
        ("Esc", "Close", modal_key(KeyCode::Esc)),
    ];
    let quotas_items = [
        ("↑/↓", "Scroll", modal_key(KeyCode::Down)),
        ("r", "Refresh", modal_key(KeyCode::Char('r'))),
        ("Esc", "Close", modal_key(KeyCode::Esc)),
    ];
    let model_picker_items = [
        ("←/→", "Column", modal_key(KeyCode::Tab)),
        ("↑/↓", "Select", modal_key(KeyCode::Down)),
        ("Enter", "Apply", modal_key(KeyCode::Enter)),
        ("Esc", "Cancel", modal_key(KeyCode::Esc)),
    ];
    let coco_memory_items = [
        ("↑/↓", "Select", modal_key(KeyCode::Down)),
        ("x", "Forget", modal_key(KeyCode::Char('x'))),
        ("Esc", "Close", modal_key(KeyCode::Esc)),
    ];
    let coco_jobs_items = [
        ("↑/↓", "Select", modal_key(KeyCode::Down)),
        ("x", "Cancel", modal_key(KeyCode::Char('x'))),
        ("Esc", "Close", modal_key(KeyCode::Esc)),
    ];
    let default_modal_items = [
        ("↑/↓", "Select", modal_key(KeyCode::Down)),
        ("Enter", "Open", modal_key(KeyCode::Enter)),
        ("Esc", "Close", modal_key(KeyCode::Esc)),
    ];
    let quit_item = [("^q", lang.footer_quit(), FooterAction::Quit)];
    let items: &[(&str, &str, FooterAction)] = if app.update_panel_visible {
        if matches!(&app.update_panel, Some(crate::app::updates::UpdatePanel::Running { gate, .. }) if gate.committing())
        {
            &[]
        } else {
            &quit_item
        }
    } else if let Some(modal) = app.top_modal() {
        match modal.name() {
            "Delete" => &delete_items,
            "Plugins" => &plugins_items,
            "Quotas" => &quotas_items,
            "ModelPicker" => &model_picker_items,
            "CocoMemory" => &coco_memory_items,
            "CocoJobs" => &coco_jobs_items,
            _ => &default_modal_items,
        }
    } else if app.is_smart_mode_active() {
        &smart_main_items
    } else {
        &main_items
    };

    const VERSION_SUFFIX: &str = concat!(" v", env!("CARGO_PKG_VERSION"), " ");
    let right_w = REPO_SLUG.len() + VERSION_SUFFIX.len();
    let show_quotas_btn =
        !app.update_panel_visible && app.top_modal().is_none() && app.quotas_available;
    let quotas_lbl = lang.footer_quotas();
    let quotas_btn_w = if show_quotas_btn {
        2 + quotas_lbl.width() // "◎ " + label
    } else {
        0
    };
    let right_reserve = right_w + 2;

    let mut cx = area.x.saturating_add(1);
    let mut left_w = 1usize;

    for &(k, desc, action) in items {
        let piece_w = k.width() + desc.width() + 3;
        if left_w + piece_w + right_reserve > area.width as usize {
            break;
        }
        let item_x0 = cx;
        let key_st = CellStyle::bold(pal.primary, pal.footer_bg);
        let desc_st = CellStyle::plain(pal.muted, pal.footer_bg);
        cx = draw_str(buf, cx, y, right_edge, k, key_st);
        cx = draw_str(buf, cx, y, right_edge, " ", desc_st);
        cx = draw_str(buf, cx, y, right_edge, desc, desc_st);
        if cx > item_x0 {
            app.hits
                .footer_item_rects
                .push((Rect::new(item_x0, y, cx - item_x0, 1), action));
        }
        cx = cx.saturating_add(2);
        left_w += piece_w;
    }

    let brand_w = (right_w as u16).min(area.width);
    let brand_x = area.x.saturating_add(area.width.saturating_sub(brand_w));
    if show_quotas_btn && left_w + quotas_btn_w + 2 + right_w <= area.width as usize {
        let qx = brand_x.saturating_sub(quotas_btn_w as u16 + 2);
        let q_end = draw_str(
            buf,
            qx,
            y,
            brand_x,
            "◎ ",
            CellStyle::bold(pal.primary, pal.footer_bg),
        );
        let q_end = draw_str(
            buf,
            q_end,
            y,
            brand_x,
            quotas_lbl,
            CellStyle::plain(pal.soft, pal.footer_bg),
        );
        if q_end > qx {
            app.hits
                .footer_item_rects
                .push((Rect::new(qx, y, q_end - qx, 1), FooterAction::Quotas));
        }
    }
    app.hits.footer_brand_rect = Rect::new(brand_x, y, brand_w, 1);
    let brand_style = CellStyle::plain(pal.dim, pal.footer_bg);
    let after_slug = draw_str(buf, brand_x, y, right_edge, REPO_SLUG, brand_style);
    draw_str(buf, after_slug, y, right_edge, VERSION_SUFFIX, brand_style);
}
