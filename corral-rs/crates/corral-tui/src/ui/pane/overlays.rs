use super::*;

/// Applies true cell-accurate `(r0, c0)..=(r1, c1)` selection background highlighting
/// to static preview lines (splitting spans at exact display column boundaries).
#[allow(dead_code)]
pub fn apply_cell_selection(
    lines: &mut [Line<'static>],
    (r0, c0, r1, c1): (u16, u16, u16, u16),
    sel_bg: Color,
) {
    for (row_i, line) in lines.iter_mut().enumerate() {
        let r = row_i as u16;
        if r < r0 || r > r1 {
            continue;
        }
        let col_start = if r == r0 { c0 as usize } else { 0 };
        let col_end = if r == r1 { c1 as usize } else { usize::MAX };

        let mut new_spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 2);
        let mut col = 0usize;

        for span in &line.spans {
            let base_style = span.style;
            let sel_style = base_style.bg(sel_bg);
            let mut buf = String::new();
            let mut buf_sel = false;

            for ch in span.content.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                let is_sel = col >= col_start && col <= col_end;
                if !buf.is_empty() && is_sel != buf_sel {
                    new_spans.push(Span::styled(
                        std::mem::take(&mut buf),
                        if buf_sel { sel_style } else { base_style },
                    ));
                }
                buf_sel = is_sel;
                buf.push(ch);
                col += cw;
            }
            if !buf.is_empty() {
                new_spans.push(Span::styled(
                    buf,
                    if buf_sel { sel_style } else { base_style },
                ));
            }
        }
        line.spans = new_spans;
    }
}

pub(super) const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn render_startup_failure_banner(
    buf: &mut ratatui::buffer::Buffer,
    rect: Rect,
    runtime: &str,
    exit_code: Option<i32>,
    output_tail: &[String],
    pal: &Palette,
    lang: UiLang,
) {
    fill_rect(buf, rect, pal.foreground, pal.background);
    let max_x = rect.x.saturating_add(rect.width);
    let max_y = rect.y.saturating_add(rect.height);
    let wrap_w = (rect.width as usize).saturating_sub(4).max(16);
    let mut y = rect.y.saturating_add(1);

    let mut push_line = |y: &mut u16, text: &str, st: CellStyle| {
        for seg in wrap_text(text, wrap_w) {
            if *y >= max_y {
                return;
            }
            draw_str(buf, rect.x.saturating_add(2), *y, max_x, &seg, st);
            *y = y.saturating_add(1);
        }
    };

    let mut headline = format!("⚠ {}", lang.startup_failed_headline(runtime));
    if let Some(code) = exit_code {
        headline.push_str(&format!(" (exit {code})"));
    }
    push_line(
        &mut y,
        &headline,
        CellStyle::bold(pal.error, pal.background),
    );
    y = y.saturating_add(1);

    if y < max_y {
        push_line(
            &mut y,
            lang.startup_last_output(),
            CellStyle::bold(pal.muted, pal.background),
        );
    }
    if output_tail.is_empty() {
        push_line(
            &mut y,
            lang.startup_no_output(),
            CellStyle::plain(pal.muted, pal.background),
        );
    } else {
        for line in output_tail.iter().take(12) {
            push_line(
                &mut y,
                line,
                CellStyle::plain(pal.foreground, pal.background),
            );
        }
    }
    y = y.saturating_add(1);
    if y < max_y {
        push_line(
            &mut y,
            lang.startup_restart_hint(),
            CellStyle::bold(pal.primary, pal.background),
        );
    }
}

fn render_update_panel(frame: &mut Frame, area: Rect, app: &mut AppState) {
    use crate::app::updates::UpdatePanel;
    use crate::infra::interactive_update::UpdatePhase;
    let Some(panel) = &app.update_panel else {
        return;
    };
    let tr = |en: &'static str, zh: &'static str, ja: &'static str| match app.lang {
        UiLang::En => en,
        UiLang::Zh => zh,
        UiLang::Ja => ja,
    };
    if area.width < 20 || area.height < 8 {
        return;
    }
    let (title, detail, primary, secondary, bad) = match panel {
        UpdatePanel::Confirm(offer) => (
            format!(
                "{} v{}",
                tr("Update Corral", "更新 Corral", "Corral を更新"),
                offer.latest
            ),
            tr(
                "Running agent sessions will stay open.",
                "正在运行的助手会话不会关闭。",
                "実行中のエージェントは継続します。",
            )
            .to_owned(),
            Some(tr("Enter Install", "Enter 安装", "Enter インストール")),
            Some(tr("Esc Later", "Esc 稍后", "Esc 後で")),
            false,
        ),
        UpdatePanel::Running {
            offer,
            gate,
            phase,
            started,
        } => {
            let text = if gate.cancelled() {
                tr("Cancelling…", "正在取消…", "キャンセル中…")
            } else {
                match phase {
                    UpdatePhase::Check => tr(
                        "Checking installation…",
                        "正在检查已安装版本…",
                        "インストールを確認中…",
                    ),
                    UpdatePhase::Download => tr(
                        "Downloading update…",
                        "正在下载更新…",
                        "更新をダウンロード中…",
                    ),
                    UpdatePhase::VerifyFiles => tr(
                        "Verifying update files…",
                        "正在校验更新文件…",
                        "更新ファイルを検証中…",
                    ),
                    UpdatePhase::Install => tr(
                        "Installing update…",
                        "正在安装更新…",
                        "更新をインストール中…",
                    ),
                    UpdatePhase::SlowInstall => tr(
                        "Installer is still running…",
                        "安装比平时慢，仍在运行…",
                        "インストールはまだ実行中…",
                    ),
                    UpdatePhase::VerifyInstalled => tr(
                        "Checking installed version…",
                        "正在验证实际安装版本…",
                        "インストール済みバージョンを確認中…",
                    ),
                }
            };
            (
                format!("{text} v{}", offer.latest),
                format!(
                    "{}s · {}",
                    started.elapsed().as_secs(),
                    if gate.committing() {
                        tr(
                            "Keep Corral open until installation finishes.",
                            "安装完成前请不要关闭 Corral。",
                            "完了まで Corral を閉じないでください。",
                        )
                    } else {
                        tr(
                            "No installed files have changed.",
                            "尚未改动已安装文件。",
                            "インストール済みファイルは未変更です。",
                        )
                    }
                ),
                None,
                (!gate.committing() && !gate.cancelled()).then_some(tr(
                    "Esc Cancel",
                    "Esc 取消",
                    "Esc キャンセル",
                )),
                false,
            )
        }
        UpdatePanel::Failed { offer, error } => {
            let lower = error.to_ascii_lowercase();
            let detail = if lower.contains("sha-256") || lower.contains("sha256sums") {
                tr(
                    "Checksum failed. Retry the download.",
                    "文件校验失败，请重试下载。",
                    "チェックサム不一致。再ダウンロードしてください。",
                )
            } else if lower.contains("bundle contains") || lower.contains("missing its tui") {
                tr(
                    "Wrong package version. Nothing installed.",
                    "安装包版本不符，未安装。",
                    "更新パッケージのバージョンが不正です。",
                )
            } else if lower.contains("still at") && offer.channel == "brew" {
                tr(
                    "Version unchanged. Run brew update, then retry.",
                    "版本未变。运行 brew update 后重试。",
                    "バージョンは未変更です。brew update の後に再試行してください。",
                )
            } else if lower.contains("homebrew") {
                tr(
                    "Homebrew failed. Run brew upgrade x0c/tap/corral.",
                    "Homebrew 失败。请运行 brew upgrade x0c/tap/corral。",
                    "Homebrew が失敗しました。brew upgrade x0c/tap/corral を実行してください。",
                )
            } else if lower.contains("download") || lower.contains("timed out") {
                tr(
                    "Download or verification failed. Check your network and retry.",
                    "下载或验证失败，请检查网络后重试。",
                    "通信または検証に失敗しました。通信を確認して再試行してください。",
                )
            } else if lower.contains("another corral") {
                tr(
                    "Another Corral is updating. Wait, then retry.",
                    "另一 Corral 正在更新，请稍后重试。",
                    "別の Corral が更新中です。時間をおいて再試行してください。",
                )
            } else {
                tr(
                    "Installation not verified. See last-update-error.txt.",
                    "未能验证安装。详情见 last-update-error.txt。",
                    "インストールを確認できませんでした。last-update-error.txt を参照してください。",
                )
            };
            (
                format!(
                    "{} v{}",
                    tr("Update failed", "更新未完成", "更新に失敗"),
                    offer.latest
                ),
                detail.to_owned(),
                Some(tr("Enter Retry", "Enter 重试", "Enter 再試行")),
                Some(tr("Esc Close", "Esc 关闭", "Esc 閉じる")),
                true,
            )
        }
        UpdatePanel::Ready(ready) => {
            let drafts = app.has_unsent_update_drafts();
            (
                format!(
                    "{} v{}",
                    tr("Installed", "已安装", "インストール済み"),
                    ready.version
                ),
                if drafts {
                    tr(
                        "Unsent drafts: send or copy them before restarting.",
                        "有未发送草稿，请先发送或复制再重启。",
                        "未送信の下書きを送信またはコピーしてください。",
                    )
                } else {
                    tr(
                        "Restart Corral to use the new build.",
                        "重开 Corral 后使用新版本。",
                        "Corral の再起動で更新が適用されます。",
                    )
                }
                .to_owned(),
                (!drafts).then_some(tr("Enter Restart", "Enter 重开", "Enter 再起動")),
                Some(tr("Esc Later", "Esc 稍后", "Esc 後で")),
                false,
            )
        }
    };
    let w = area.width.saturating_sub(2).min(66);
    let h = 7;
    let x = area.x + area.width.saturating_sub(w + 1);
    let y = area.y + area.height.saturating_sub(h + 1);
    let panel_rect = Rect::new(x, y, w, h);
    app.hits.update_panel_rect = panel_rect;
    let pal = app.palette;
    let buf = frame.buffer_mut();
    for row in y..y + h {
        fill_row(buf, x, row, w, pal.foreground, pal.panel);
    }
    let title_style = CellStyle::bold(if bad { pal.error } else { pal.primary }, pal.panel);
    let right = x + w - 1;
    draw_str(
        buf,
        x + 2,
        y + 1,
        right,
        &truncate_ellipsis(&title, (w - 3) as usize),
        title_style,
    );
    let mut remaining = detail.as_str();
    for row in y + 2..y + 4 {
        if remaining.is_empty() {
            break;
        }
        let mut end = remaining.len();
        let budget = (w - 3) as usize;
        let mut used = 0;
        for (idx, ch) in remaining.char_indices() {
            used += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used > budget {
                end = idx;
                break;
            }
        }
        let line = &remaining[..end];
        draw_str(
            buf,
            x + 2,
            row,
            right,
            line,
            CellStyle::plain(pal.foreground, pal.panel),
        );
        remaining = remaining[end..].trim_start();
    }
    let row = panel_rect.y + panel_rect.height - 2;
    let mut next = x + 2;
    if let Some(label) = primary {
        let width = label.width().min(right.saturating_sub(next) as usize) as u16;
        app.hits.update_panel_primary_rect = Rect::new(next, row, width, 1);
        draw_str(
            buf,
            next,
            row,
            right,
            label,
            CellStyle::bold(pal.primary, pal.panel),
        );
        next = next.saturating_add(width + 2);
    }
    if let Some(label) = secondary {
        if next < right {
            let width = label.width().min(right.saturating_sub(next) as usize) as u16;
            app.hits.update_panel_secondary_rect = Rect::new(next, row, width, 1);
            draw_str(
                buf,
                next,
                row,
                right,
                label,
                CellStyle::plain(pal.foreground, pal.panel),
            );
        }
    }
}

pub fn render_update_toast(frame: &mut Frame, area: Rect, app: &mut AppState) {
    app.hits.update_toast_rect = Rect::default();
    app.hits.update_toast_close_rect = Rect::default();
    app.hits.update_panel_rect = Rect::default();
    app.hits.update_panel_primary_rect = Rect::default();
    app.hits.update_panel_secondary_rect = Rect::default();
    if app.update_panel_visible {
        render_update_panel(frame, area, app);
        return;
    }
    if !app.update_toast_visible() || area.width < 32 || area.height < 4 {
        return;
    }
    let label = if let Some(crate::app::updates::UpdatePanel::Ready(ready)) = &app.update_panel {
        match app.lang {
            UiLang::En => format!("Installed v{} · Restart", ready.version),
            UiLang::Zh => format!("已安装 v{} · 重开", ready.version),
            UiLang::Ja => format!("v{} インストール済み · 再起動", ready.version),
        }
    } else if let Some(offer) = &app.update_offer {
        if offer.ready {
            app.lang.update_ready_label(&offer.latest)
        } else {
            app.lang.update_available_label(&offer.latest)
        }
    } else {
        return;
    };
    let close_txt = " × ";
    let toast_w =
        (label.width() + close_txt.width() + 2).min((area.width as usize).saturating_sub(2)) as u16;
    let toast_x = area.x + area.width.saturating_sub(toast_w + 1);
    let toast_y = area.y + area.height.saturating_sub(2);
    let toast_rect = Rect::new(toast_x, toast_y, toast_w, 1);
    let close_x = toast_x + toast_w.saturating_sub(close_txt.width() as u16);
    let close_rect = Rect::new(close_x, toast_y, close_txt.width() as u16, 1);

    app.hits.update_toast_rect = toast_rect;
    app.hits.update_toast_close_rect = close_rect;

    let pal = app.palette;
    let buf = frame.buffer_mut();
    fill_row(buf, toast_x, toast_y, toast_w, pal.foreground, pal.panel);
    let body_budget = close_x.saturating_sub(toast_x + 1) as usize;
    let clipped = truncate_ellipsis(&label, body_budget);
    draw_str(
        buf,
        toast_x + 1,
        toast_y,
        close_x,
        &clipped,
        CellStyle::bold(pal.primary, pal.panel),
    );
    draw_str(
        buf,
        close_x,
        toast_y,
        toast_x + toast_w,
        close_txt,
        CellStyle::plain(pal.muted, pal.panel),
    );
}

/// Renders top-right borderless elevated notification cards (separated by one untouched,
/// non-hit background row), smooth right-edge slide-in/shrink-out transitions,
/// CJK split-cell cleanup, uniform elevated panel surface, and subtle hover lift.
pub fn render_notification_toasts(frame: &mut Frame, area: Rect, app: &mut AppState) {
    use crate::app::notifications::NotificationKind;
    use crate::ui::CELL_WIDTH_1;

    app.hits.notification_toast_rects.clear();
    app.hits.notification_toast_close_rects.clear();
    if app.notifications.toasts.is_empty() || area.width < 28 || area.height < 6 {
        return;
    }

    let now = std::time::Instant::now();
    let pal = app.palette;
    let lang = app.lang;
    let full_w = 40u16.min(area.width.saturating_sub(4)).max(26);
    let card_h = 3u16;
    let right_edge = area.x.saturating_add(area.width.saturating_sub(2));
    let max_bottom = area.y.saturating_add(area.height.saturating_sub(2));
    let mut cur_y = area.y.saturating_add(2);

    let buf = frame.buffer_mut();
    let ba = buf.area;
    let bw = ba.width as usize;

    let (card_bg, hover_bg, title_fg, body_fg, close_muted_fg) = if pal.is_dark {
        (
            pal.panel,              // #262B33 lifted graphite panel
            Color::Rgb(49, 58, 67), // #313A43 soft hover lift
            pal.foreground,         // #E4E7EB
            pal.soft,               // #B4BCC7
            pal.muted,              // #858D99
        )
    } else {
        (
            pal.surface,               // #EFF2F5 separates from #F8F9FA chat canvas
            Color::Rgb(249, 252, 251), // #F9FCFB soft hover lift
            pal.foreground,
            pal.soft,
            pal.muted,
        )
    };

    for toast in &app.notifications.toasts {
        if cur_y.saturating_add(card_h) > max_bottom {
            break;
        }
        let frac = toast.width_fraction(now);
        if frac <= 0.0 {
            continue;
        }
        let vis_w = ((full_w as f64) * frac).round().clamp(1.0, full_w as f64) as u16;
        let toast_x = right_edge.saturating_sub(vis_w);
        let rect = Rect::new(toast_x, cur_y, vis_w, card_h);

        // Sanitize any split double-width CJK glyphs straddling either vertical edge.
        for row_y in cur_y..cur_y.saturating_add(card_h) {
            if row_y < ba.y || row_y >= ba.y.saturating_add(ba.height) {
                continue;
            }
            let row_base = (row_y - ba.y) as usize * bw;
            if toast_x > ba.x && toast_x < ba.x.saturating_add(ba.width) {
                let x_off = (toast_x - ba.x) as usize;
                if buf.content[row_base + x_off].symbol().is_empty() {
                    let prev = &mut buf.content[row_base + x_off - 1];
                    prev.set_symbol(" ");
                    prev.diff_option = CELL_WIDTH_1;
                }
            }
            let after_x = toast_x.saturating_add(vis_w);
            if after_x >= ba.x && after_x < ba.x.saturating_add(ba.width) {
                let x_off = (after_x - ba.x) as usize;
                if buf.content[row_base + x_off].symbol().is_empty() {
                    let next = &mut buf.content[row_base + x_off];
                    next.set_symbol(" ");
                    next.diff_option = CELL_WIDTH_1;
                }
            }
        }

        let accent = match toast.kind {
            NotificationKind::Completed => pal.success,
            NotificationKind::Waiting => pal.warning,
            NotificationKind::Aborted => pal.error,
        };
        let hovered = toast.is_hovered();
        let bg = if hovered { hover_bg } else { card_bg };
        let rail_sym = if hovered { "▌" } else { "▎" };
        let rail_st = CellStyle::plain(accent, bg);

        fill_rect(buf, rect, title_fg, bg);

        let max_x = toast_x.saturating_add(vis_w);
        for row_y in cur_y..cur_y.saturating_add(card_h) {
            draw_str(buf, toast_x, row_y, max_x, rail_sym, rail_st);
        }

        let mut close_hit: Option<Rect> = None;
        if vis_w >= 10 {
            let inner_x = toast_x.saturating_add(2);
            let inner_max_x = max_x.saturating_sub(1);
            let inner_w = inner_max_x.saturating_sub(inner_x) as usize;
            let kind_lbl = lang.notification_kind_title(toast.kind);

            // Row 0: Bold session title + right-aligned muted × close affordance.
            let close_x = inner_max_x.saturating_sub(1);
            let close_st = CellStyle::plain(close_muted_fg, bg);
            draw_str(buf, close_x, cur_y, inner_max_x, "×", close_st);
            let hit_x = close_x.saturating_sub(1);
            close_hit = Some(Rect::new(
                hit_x,
                cur_y,
                3.min(max_x.saturating_sub(hit_x)),
                1,
            ));

            let title_max_x = close_x.saturating_sub(1);
            let title_w = title_max_x.saturating_sub(inner_x) as usize;
            let title_src = if toast.title.trim().is_empty() {
                kind_lbl
            } else {
                toast.title.as_str()
            };
            let title_txt = truncate_ellipsis(title_src, title_w);
            draw_str(
                buf,
                inner_x,
                cur_y,
                title_max_x,
                &title_txt,
                CellStyle::bold(title_fg, bg),
            );

            // Row 1: Single-line Markdown-stripped body preview.
            let body_src = if toast.body.trim().is_empty() {
                lang.notification_fallback_body(toast.kind)
            } else {
                toast.body.as_str()
            };
            let body_txt = truncate_ellipsis(body_src, inner_w);
            draw_str(
                buf,
                inner_x,
                cur_y + 1,
                inner_max_x,
                &body_txt,
                CellStyle::plain(body_fg, bg),
            );

            // Row 2: Left-aligned compact `status · runtime` cluster. Keep the
            // full status before runtime; omit separator/runtime together when
            // they do not fit so nothing dangles or truncates.
            let foot_y = cur_y + 2;
            let status_lbl = kind_lbl;
            let status_w = status_lbl.width();
            let rt_lbl = runtime_display_name(&toast.runtime);
            let rt_w = rt_lbl.width();
            let sep = " · ";
            let sep_w = sep.width();
            let draw_rt = status_w.saturating_add(sep_w).saturating_add(rt_w) <= inner_w;
            let status_txt = truncate_ellipsis(status_lbl, inner_w);
            let status_end = draw_str(
                buf,
                inner_x,
                foot_y,
                inner_max_x,
                &status_txt,
                CellStyle::plain(accent, bg),
            );
            if draw_rt {
                let sep_end = draw_str(
                    buf,
                    status_end,
                    foot_y,
                    inner_max_x,
                    sep,
                    CellStyle::plain(pal.muted, bg),
                );
                draw_str(
                    buf,
                    sep_end,
                    foot_y,
                    inner_max_x,
                    rt_lbl,
                    CellStyle::plain(pal.muted, bg),
                );
            }
        }

        if !toast.is_collapsing() {
            app.hits.notification_toast_rects.push((rect, toast.id));
            if let Some(cr) = close_hit {
                app.hits.notification_toast_close_rects.push((cr, toast.id));
            }
        }
        // Leave exactly one untouched background row between adjacent cards; the gap is
        // intentionally not drawn and not registered in any hit region.
        cur_y = cur_y.saturating_add(card_h + 1);
    }
}

#[derive(Clone)]
struct HudPromptStatus {
    text: String,
    locating: bool,
}

struct HudPromptRow {
    body: Option<String>,
    first: bool,
    status: Option<HudPromptStatus>,
}

struct HudPromptBlock {
    prompt_idx: usize,
    rows: Vec<HudPromptRow>,
}

struct HudHeader<'a> {
    pal: &'a Palette,
    bg: Color,
    disclosure: &'a str,
    label: &'a str,
    spinner: Option<&'a str>,
    count: usize,
}

fn hud_mix_rgb(a: Color, b: Color, num: u16, den: u16) -> Color {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            let mix = |x: u8, y: u8| -> u8 {
                ((u16::from(x) * (den.saturating_sub(num)) + u16::from(y) * num + den / 2) / den)
                    as u8
            };
            Color::Rgb(mix(ar, br), mix(ag, bg), mix(ab, bb))
        }
        _ => a,
    }
}

fn hud_latest_lift(pal: &Palette, base: Color) -> Color {
    if pal.is_dark {
        hud_mix_rgb(base, pal.foreground, 1, 16)
    } else {
        hud_mix_rgb(base, pal.background, 9, 16)
    }
}

fn hud_hover_lift(pal: &Palette, base: Color) -> Color {
    if pal.is_dark {
        hud_mix_rgb(base, pal.foreground, 3, 16)
    } else {
        hud_mix_rgb(base, Color::Rgb(255, 255, 255), 11, 16)
    }
}

fn hud_header_natural_width(
    disclosure: &str,
    label: &str,
    spinner: Option<&str>,
    count: usize,
) -> usize {
    let mut w = disclosure.width() + 1 + label.width();
    if let Some(sp) = spinner {
        w += 1 + sp.width();
    }
    w + 2 + count.to_string().width()
}

fn hud_ellipsized(text: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if text.ends_with('…') {
        return text.to_string();
    }
    let mut with_ellipsis = text.to_string();
    with_ellipsis.push('…');
    truncate_ellipsis(&with_ellipsis, max_w)
}

fn draw_hud_header(
    buf: &mut ratatui::buffer::Buffer,
    hud_x: u16,
    y: u16,
    hud_w: u16,
    header: HudHeader<'_>,
) {
    let HudHeader {
        pal,
        bg,
        disclosure,
        label,
        spinner,
        count,
    } = header;
    let max_w = hud_w as usize;
    if max_w == 0 {
        return;
    }
    let row_max_x = hud_x.saturating_add(hud_w);
    fill_row(buf, hud_x, y, hud_w, pal.foreground, bg);

    let count_raw = count.to_string();
    let count_draw = if count_raw.width() > max_w {
        truncate_ellipsis(&count_raw, max_w)
    } else {
        count_raw
    };
    let count_w = count_draw.width();
    let count_x = hud_x + (max_w.saturating_sub(count_w)) as u16;
    draw_str(
        buf,
        count_x,
        y,
        row_max_x,
        &count_draw,
        CellStyle::plain(pal.muted, bg),
    );

    let left_avail = max_w.saturating_sub(count_w);
    if left_avail == 0 {
        return;
    }
    let gap = if left_avail >= 4 {
        2
    } else if left_avail >= 2 {
        1
    } else {
        0
    };
    let left_budget = left_avail.saturating_sub(gap);
    let mut x = hud_x;
    let mut remaining = left_budget;

    if remaining > 0 {
        let disc_draw = truncate_ellipsis(disclosure, remaining);
        let disc_w = disc_draw.width();
        draw_str(
            buf,
            x,
            y,
            row_max_x,
            &disc_draw,
            CellStyle::plain(pal.primary, bg),
        );
        x = x.saturating_add(disc_w as u16);
        remaining = remaining.saturating_sub(disc_w);
    }
    if remaining > 0 {
        x = x.saturating_add(1);
        remaining = remaining.saturating_sub(1);
    }
    if remaining > 0 {
        let label_draw = truncate_ellipsis(label, remaining);
        let label_w = label_draw.width();
        draw_str(
            buf,
            x,
            y,
            row_max_x,
            &label_draw,
            CellStyle::plain(pal.foreground, bg),
        );
        x = x.saturating_add(label_w as u16);
        remaining = remaining.saturating_sub(label_w);
    }
    if let Some(sp) = spinner {
        if remaining >= 2 {
            let sp_draw = truncate_ellipsis(sp, remaining - 1);
            draw_str(
                buf,
                x.saturating_add(1),
                y,
                row_max_x,
                &sp_draw,
                CellStyle::plain(pal.primary, bg),
            );
        }
    }
}

fn clip_prompt_block(block: &mut HudPromptBlock, remaining: usize, txt_w: usize) {
    if block.rows.len() <= remaining {
        return;
    }
    if remaining == 0 {
        block.rows.clear();
        return;
    }
    if block.rows.last().is_some_and(|r| r.status.is_some()) {
        let status = block
            .rows
            .pop()
            .expect("status row exists after checking last row");
        block.rows.truncate(remaining.saturating_sub(1));
        if let Some(last) = block.rows.last_mut().and_then(|r| r.body.as_mut()) {
            *last = hud_ellipsized(last, txt_w);
        }
        block.rows.push(status);
    } else {
        block.rows.truncate(remaining);
        if let Some(last) = block.rows.last_mut().and_then(|r| r.body.as_mut()) {
            *last = hud_ellipsized(last, txt_w);
        }
    }
}

fn sanitize_hud_edges(buf: &mut ratatui::buffer::Buffer, hud_x: u16, hud_w: u16, y0: u16, y1: u16) {
    use crate::ui::CELL_WIDTH_1;
    let ba = buf.area;
    let bw = ba.width as usize;
    if bw == 0 || hud_w == 0 {
        return;
    }
    let after_x = hud_x.saturating_add(hud_w);
    for row_y in y0..y1 {
        if row_y < ba.y || row_y >= ba.y.saturating_add(ba.height) {
            continue;
        }
        let row_base = (row_y - ba.y) as usize * bw;
        if hud_x > ba.x && hud_x < ba.x.saturating_add(ba.width) {
            let x_off = (hud_x - ba.x) as usize;
            if buf.content[row_base + x_off].symbol().is_empty() {
                let prev = &mut buf.content[row_base + x_off - 1];
                prev.set_symbol(" ");
                prev.diff_option = CELL_WIDTH_1;
            }
        }
        if after_x >= ba.x && after_x < ba.x.saturating_add(ba.width) {
            let x_off = (after_x - ba.x) as usize;
            if buf.content[row_base + x_off].symbol().is_empty() {
                let next = &mut buf.content[row_base + x_off];
                next.set_symbol(" ");
                next.diff_option = CELL_WIDTH_1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_hud(
    frame: &mut Frame,
    pane_rect: Rect,
    msgs: &[ConversationMessage],
    prompt_indices: &[usize],
    hud_expanded: bool,
    is_chat: bool,
    reserve_right: u16,
    hud_scroll: usize,
    hud_locating: Option<(usize, std::time::Instant)>,
    hud_locate_error: Option<&(usize, String, std::time::Instant)>,
    is_active: bool,
    pal: &Palette,
    lang: UiLang,
    hits: &mut HitRegions,
    pane_idx: usize,
    hovered_cell: Option<(u16, u16)>,
) {
    let p_count = prompt_indices.len();
    if p_count == 0 || pane_rect.width == 0 || pane_rect.height == 0 {
        return;
    }
    let pane_w = pane_rect.width as usize;
    let reserve = (reserve_right as usize).min(pane_rect.width.saturating_sub(1) as usize);
    let avail_w = pane_w.saturating_sub(reserve);
    if avail_w < 20 {
        return;
    }
    let hud_right = pane_rect.x + pane_rect.width.saturating_sub(reserve as u16);
    let bg = if is_active {
        pal.hud_active_bg
    } else {
        pal.hud_bg
    };
    let hud_y = pane_rect.y;
    let spinner = hud_locating.map(|(_, started)| {
        let idx = (started.elapsed().as_millis() / 80) as usize % SPINNER_FRAMES.len();
        SPINNER_FRAMES[idx]
    });

    if !hud_expanded {
        let disclosure = "▸";
        let label = lang.prompts_label();
        let header_natural = hud_header_natural_width(disclosure, label, spinner, p_count);

        if is_chat || pane_w < 68 {
            // Compact single-row pill, flush right, so it never buries the session title
            // or conversation body. The count is right-aligned and muted.
            let max_w = header_natural.min(avail_w.saturating_sub(4)).max(1);
            let hud_w = max_w as u16;
            let hud_x = hud_right.saturating_sub(hud_w);
            let hud_rect = Rect::new(hud_x, hud_y, hud_w, 1);
            let buf = frame.buffer_mut();
            sanitize_hud_edges(buf, hud_x, hud_w, hud_y, hud_y + 1);
            draw_hud_header(
                buf,
                hud_x,
                hud_y,
                hud_w,
                HudHeader {
                    pal,
                    bg,
                    disclosure,
                    label,
                    spinner,
                    count: p_count,
                },
            );
            hits.hud_rects.push((hud_rect, pane_idx));
            return;
        }

        // Wide TUI (non-Chat): collapsed summary keeps the First / Latest endpoints.
        let first_lbl = lang.first_label();
        let latest_lbl = lang.latest_label();
        let lbl_w = first_lbl.width().max(latest_lbl.width()) + 1;
        let first_txt = msgs[prompt_indices[0]].text.lines().next().unwrap_or("");
        let latest_txt = msgs[*prompt_indices.last().unwrap()]
            .text
            .lines()
            .next()
            .unwrap_or("");
        let natural_w = header_natural
            .max(lbl_w + first_txt.width() + 1)
            .max(lbl_w + latest_txt.width() + 1);
        let max_w = natural_w
            .min(46)
            .min(avail_w / 2)
            .max(header_natural.min(avail_w.saturating_sub(2)))
            .max(1);
        let hud_w = max_w as u16;
        let hud_x = hud_right.saturating_sub(hud_w);
        let max_h = (pane_rect.height as usize).saturating_sub(1).max(1);
        let show_first = p_count > 1 && max_h >= 3;
        let show_latest = max_h >= 2;
        let hud_h = (1 + usize::from(show_first) + usize::from(show_latest)) as u16;
        let latest_bg = hud_latest_lift(pal, bg);
        let val_w = max_w.saturating_sub(lbl_w);
        let buf = frame.buffer_mut();
        sanitize_hud_edges(buf, hud_x, hud_w, hud_y, hud_y + hud_h);
        draw_hud_header(
            buf,
            hud_x,
            hud_y,
            hud_w,
            HudHeader {
                pal,
                bg,
                disclosure,
                label,
                spinner,
                count: p_count,
            },
        );
        let mut row_y = hud_y + 1;
        if show_first {
            fill_row(buf, hud_x, row_y, hud_w, pal.foreground, bg);
            let prefix = fit_cell(&format!(" {first_lbl}"), lbl_w);
            draw_str(
                buf,
                hud_x,
                row_y,
                hud_x + hud_w,
                &prefix,
                CellStyle::plain(pal.muted, bg),
            );
            let clipped = truncate_ellipsis(first_txt, val_w);
            let val = fit_cell(&clipped, val_w);
            draw_str(
                buf,
                hud_x + lbl_w as u16,
                row_y,
                hud_x + hud_w,
                &val,
                CellStyle::plain(pal.foreground, bg),
            );
            row_y = row_y.saturating_add(1);
        }
        if show_latest {
            fill_row(buf, hud_x, row_y, hud_w, pal.foreground, latest_bg);
            let prefix = fit_cell(&format!(" {latest_lbl}"), lbl_w);
            draw_str(
                buf,
                hud_x,
                row_y,
                hud_x + hud_w,
                &prefix,
                CellStyle::plain(pal.muted, latest_bg),
            );
            let clipped = truncate_ellipsis(latest_txt, val_w);
            let val = fit_cell(&clipped, val_w);
            draw_str(
                buf,
                hud_x + lbl_w as u16,
                row_y,
                hud_x + hud_w,
                &val,
                CellStyle::plain(pal.foreground, latest_bg),
            );
        }
        hits.hud_rects
            .push((Rect::new(hud_x, hud_y, hud_w, hud_h), pane_idx));
        return;
    }

    // Expanded list HUD: header + visible wrapped prompt rows + single-row footer.
    let max_w = 52usize.min(avail_w.saturating_sub(2));
    if max_w < 18 {
        return;
    }
    let max_h = (pane_rect.height as usize).saturating_sub(1);
    if max_h < 2 {
        return;
    }
    let hud_w = max_w as u16;
    let hud_x = hud_right.saturating_sub(hud_w);
    let base_bg = bg;
    let latest_bg = hud_latest_lift(pal, base_bg);
    let hover_bg = hud_hover_lift(pal, base_bg);

    let any_ts = prompt_indices.iter().any(|&mi| {
        msgs[mi]
            .timestamp
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    });
    let txt_w = if any_ts {
        max_w.saturating_sub(7)
    } else {
        max_w.saturating_sub(2)
    };
    let wrap_w = txt_w.saturating_sub(1).max(8);

    let build_block = |p_idx: usize| -> HudPromptBlock {
        let p = &msgs[prompt_indices[p_idx]];
        let flat_txt: String = p.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut wrapped_rows = wrap_text(&flat_txt, wrap_w);
        if wrapped_rows.is_empty() {
            wrapped_rows.push(String::new());
        }
        if wrapped_rows.len() > 4 {
            wrapped_rows.truncate(4);
            if let Some(last) = wrapped_rows.last_mut() {
                *last = truncate_ellipsis(last, wrap_w);
            }
        }
        let mut rows: Vec<HudPromptRow> = Vec::with_capacity(wrapped_rows.len() + 1);
        for (wi, seg) in wrapped_rows.into_iter().enumerate() {
            rows.push(HudPromptRow {
                body: Some(seg),
                first: wi == 0,
                status: None,
            });
        }
        let inline_locating = hud_locating
            .filter(|(li, _)| *li == p_idx)
            .map(|(_, started)| {
                let s_idx = (started.elapsed().as_millis() / 80) as usize % SPINNER_FRAMES.len();
                format!("{} {}", SPINNER_FRAMES[s_idx], lang.locating_prompt())
            });
        let inline_error = hud_locate_error
            .filter(|(ei, _, _)| *ei == p_idx)
            .map(|(_, reason, _)| format!("✕ {reason}"));
        if let Some(status_txt) = inline_locating {
            rows.push(HudPromptRow {
                body: None,
                first: false,
                status: Some(HudPromptStatus {
                    text: status_txt,
                    locating: true,
                }),
            });
        } else if let Some(err_txt) = inline_error {
            rows.push(HudPromptRow {
                body: None,
                first: false,
                status: Some(HudPromptStatus {
                    text: err_txt,
                    locating: false,
                }),
            });
        }
        HudPromptBlock {
            prompt_idx: p_idx,
            rows,
        }
    };

    let body_budget = max_h.saturating_sub(2).min(10);
    // The bottom-anchored window starts at the oldest prompt whose suffix still fits
    // the body budget. Scrolling up moves the top anchor one prompt older per step,
    // and the visible window is always filled forward from that anchor.
    let mut bottom_start = p_count;
    if body_budget > 0 {
        let mut suffix_used = 0usize;
        for p_idx in (0..p_count).rev() {
            let block_rows = build_block(p_idx).rows.len();
            let remaining = body_budget.saturating_sub(suffix_used);
            if block_rows > remaining {
                if suffix_used == 0 {
                    bottom_start = p_idx;
                }
                break;
            }
            suffix_used += block_rows;
            bottom_start = p_idx;
        }
    }
    let max_scroll = if body_budget > 0 { bottom_start } else { 0 };
    let scroll = hud_scroll.min(max_scroll);
    let start = bottom_start.saturating_sub(scroll);
    let mut selected: Vec<HudPromptBlock> = Vec::new();
    let mut used = 0usize;
    if body_budget > 0 {
        for p_idx in start..p_count {
            if used >= body_budget {
                break;
            }
            let mut block = build_block(p_idx);
            let remaining = body_budget - used;
            if block.rows.len() <= remaining {
                used += block.rows.len();
                selected.push(block);
            } else if selected.is_empty() {
                clip_prompt_block(&mut block, remaining, txt_w);
                used += block.rows.len();
                if !block.rows.is_empty() {
                    selected.push(block);
                }
                break;
            } else {
                break;
            }
        }
    }

    let header_y = hud_y;
    let body_y = hud_y.saturating_add(1);
    let footer_y = body_y.saturating_add(used as u16);
    let hud_h = 1u16.saturating_add(used as u16).saturating_add(1);
    let hud_rect = Rect::new(hud_x, hud_y, hud_w, hud_h);

    let mut blocks_with_rects: Vec<(HudPromptBlock, Rect)> = Vec::with_capacity(selected.len());
    let mut block_y = body_y;
    for block in selected {
        let h = block.rows.len() as u16;
        let rect = Rect::new(hud_x, block_y, hud_w, h);
        if h > 0 {
            blocks_with_rects.push((block, rect));
            block_y = block_y.saturating_add(h);
        }
    }
    let hovered_prompt = hovered_cell.and_then(|(hx, hy)| {
        blocks_with_rects
            .iter()
            .find(|(_, rect)| {
                hx >= rect.x
                    && hx < rect.x.saturating_add(rect.width)
                    && hy >= rect.y
                    && hy < rect.y.saturating_add(rect.height)
            })
            .map(|(block, _)| block.prompt_idx)
    });

    let back_raw = lang.back_to_latest();
    let hint_raw = lang.hud_collapse_hint();
    let inner_w = max_w.saturating_sub(2);
    let (back_txt, hint_txt) = if inner_w == 0 {
        (String::new(), String::new())
    } else if back_raw.width() + 2 + hint_raw.width() <= inner_w {
        (back_raw.to_string(), hint_raw.to_string())
    } else if back_raw.width() + 2 <= inner_w {
        let budget = inner_w - back_raw.width() - 2;
        (
            back_raw.to_string(),
            if budget >= 1 {
                truncate_ellipsis(hint_raw, budget)
            } else {
                String::new()
            },
        )
    } else if back_raw.width() < inner_w {
        let budget = inner_w - back_raw.width() - 1;
        (
            back_raw.to_string(),
            if budget >= 1 {
                truncate_ellipsis(hint_raw, budget)
            } else {
                String::new()
            },
        )
    } else {
        (truncate_ellipsis(back_raw, inner_w), String::new())
    };

    let buf = frame.buffer_mut();
    sanitize_hud_edges(buf, hud_x, hud_w, hud_y, hud_y + hud_h);
    draw_hud_header(
        buf,
        hud_x,
        header_y,
        hud_w,
        HudHeader {
            pal,
            bg: base_bg,
            disclosure: "▾",
            label: lang.your_prompts_label(),
            spinner: None,
            count: p_count,
        },
    );

    for (block, rect) in &blocks_with_rects {
        hits.hud_prompt_rects
            .push((*rect, pane_idx, block.prompt_idx));
        let is_latest = block.prompt_idx + 1 == p_count;
        let is_hovered = hovered_prompt == Some(block.prompt_idx);
        let row_bg = if is_hovered {
            hover_bg
        } else if is_latest {
            latest_bg
        } else {
            base_bg
        };
        for (row_i, row) in block.rows.iter().enumerate() {
            let row_y = rect.y.saturating_add(row_i as u16);
            fill_row(buf, hud_x, row_y, hud_w, pal.foreground, row_bg);
            if is_latest {
                draw_str(
                    buf,
                    hud_x,
                    row_y,
                    hud_x.saturating_add(1),
                    "▎",
                    CellStyle::plain(pal.primary, row_bg),
                );
            }
            if let Some(ref seg) = row.body {
                if any_ts {
                    if row.first {
                        let ts = msgs[prompt_indices[block.prompt_idx]]
                            .timestamp
                            .as_deref()
                            .unwrap_or("");
                        let ts_txt = fit_cell(ts, 5);
                        draw_str(
                            buf,
                            hud_x.saturating_add(1),
                            row_y,
                            hud_x.saturating_add(7),
                            &ts_txt,
                            CellStyle::plain(pal.muted, row_bg),
                        );
                    }
                    let body_txt = fit_cell(seg, txt_w);
                    draw_str(
                        buf,
                        hud_x.saturating_add(7),
                        row_y,
                        hud_x.saturating_add(hud_w),
                        &body_txt,
                        CellStyle::plain(pal.foreground, row_bg),
                    );
                } else {
                    let body_txt = fit_cell(seg, txt_w);
                    draw_str(
                        buf,
                        hud_x.saturating_add(2),
                        row_y,
                        hud_x.saturating_add(hud_w),
                        &body_txt,
                        CellStyle::plain(pal.foreground, row_bg),
                    );
                }
            } else if let Some(ref status) = row.status {
                let body_x = if any_ts {
                    hud_x.saturating_add(7)
                } else {
                    hud_x.saturating_add(2)
                };
                let status_txt = fit_cell(&truncate_ellipsis(&status.text, txt_w), txt_w);
                let status_st = if status.locating {
                    CellStyle::bold(pal.primary, row_bg)
                } else {
                    CellStyle::bold(pal.warning, row_bg)
                };
                draw_str(
                    buf,
                    body_x,
                    row_y,
                    hud_x.saturating_add(hud_w),
                    &status_txt,
                    status_st,
                );
            }
        }
    }

    fill_row(buf, hud_x, footer_y, hud_w, pal.foreground, base_bg);
    let inner_x = hud_x.saturating_add(1);
    let inner_max_x = hud_x.saturating_add(hud_w).saturating_sub(1);
    let back_w = back_txt.width();
    let hint_w = hint_txt.width();
    if back_w > 0 {
        draw_str(
            buf,
            inner_x,
            footer_y,
            inner_max_x,
            &back_txt,
            CellStyle::bold(pal.primary, base_bg),
        );
        let hit_w = (1 + back_w).min(hud_w as usize) as u16;
        hits.hud_latest_rects
            .push((Rect::new(hud_x, footer_y, hit_w, 1), pane_idx));
    }
    if hint_w > 0 {
        let hint_x = inner_max_x.saturating_sub(hint_w as u16);
        draw_str(
            buf,
            hint_x,
            footer_y,
            inner_max_x,
            &hint_txt,
            CellStyle::plain(pal.muted, base_bg),
        );
    }

    hits.hud_rects.push((hud_rect, pane_idx));
    hits.hud_scroll_limits.push((pane_idx, max_scroll));
}
