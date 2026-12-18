//! Modern tabular Subswap Account Quotas modal rendered directly into Ratatui's `Buffer`.
//!
//! Enforces a single global vertical column grid across every provider, account, sub-pool,
//! metered row, and standby row (`ACCOUNT | WIN | REMAINING | RESETS`) with rounded chrome,
//! half-cell precision thin gauges (`━╸─`), subtle active-row elevation + left accent rail,
//! and zero CJK trailing-cell background artifacts.

use crate::app::state::AppState;
use crate::core::theme::{runtime_color, Palette};
use crate::infra::quotas::{
    provider_display_name, QuotaSeverity, QuotaWindow, SubswapSnapshot, SUBSWAP_INSTALL_CMD,
};
use crate::ui::{draw_str, fill_rect, fill_row, truncate_ellipsis, wrap_text, CellStyle};
use chrono::{DateTime, Utc};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, BorderType, Borders, Clear};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug)]
struct QuotaGrid {
    left_x: u16,
    content_w: u16,
    acct_x: u16,
    acct_w: usize,
    win_x: u16,
    win_w: usize,
    bar_x: u16,
    bar_w: usize,
    pct_x: u16,
    pct_w: usize,
    reset_x: u16,
    reset_w: usize,
    right_edge: u16,
}

impl QuotaGrid {
    fn compute(inner: Rect) -> Self {
        let left_x = inner.x.saturating_add(1);
        let content_w = inner.width.saturating_sub(2);
        let right_edge = left_x.saturating_add(content_w);
        let cw = content_w as usize;

        let reset_w = 10usize;
        let pct_w = 4usize;
        let win_w = 4usize;
        let gap = 2usize;

        let bar_w = if cw >= 82 {
            22
        } else if cw >= 70 {
            16
        } else if cw >= 60 {
            12
        } else {
            8
        };

        // Reserve 1-cell right breathing margin inside tinted active bands
        let text_right = right_edge.saturating_sub(1);
        let reset_x = text_right.saturating_sub(reset_w as u16);
        let pct_x = reset_x.saturating_sub((gap + pct_w) as u16);
        let bar_x = pct_x.saturating_sub((gap + bar_w) as u16);
        let win_x = bar_x.saturating_sub((gap + win_w) as u16);

        // `▎● ` (active) or ` ○ ` (standby) occupies 3 columns at `left_x`
        let acct_x = left_x.saturating_add(3);
        let acct_w = win_x.saturating_sub(acct_x).saturating_sub(gap as u16) as usize;

        Self {
            left_x,
            content_w,
            acct_x,
            acct_w,
            win_x,
            win_w,
            bar_x,
            bar_w,
            pct_x,
            pct_w,
            reset_x,
            reset_w,
            right_edge: text_right,
        }
    }
}

enum LeftCell {
    Account(String),
    Pool { branch: &'static str, name: String },
    Continuation { pipe: bool },
}

enum MsgTone {
    Title,
    WarnTitle,
    Command,
    Muted,
    Body,
}

enum LedgerRow {
    Blank,
    ProviderHeader {
        provider: String,
        title: String,
    },
    AccountHeader {
        active: bool,
        label: String,
    },
    MeterRow {
        active: bool,
        left: LeftCell,
        win: String,
        frac: Option<f64>,
        pct_str: String,
        severity: QuotaSeverity,
        unavailable: bool,
        reset: String,
    },
    NoteRow {
        active: bool,
        label: String,
        note: String,
        is_warn: bool,
    },
    SkeletonHeader,
    SkeletonMeter {
        active: bool,
    },
    Message {
        text: String,
        tone: MsgTone,
    },
}

fn border_color(pal: &Palette) -> Color {
    if pal.is_dark {
        Color::Rgb(68, 76, 80)
    } else {
        Color::Rgb(190, 198, 196)
    }
}

fn hairline_color(pal: &Palette) -> Color {
    if pal.is_dark {
        Color::Rgb(56, 63, 66)
    } else {
        Color::Rgb(206, 213, 211)
    }
}

fn track_color(pal: &Palette) -> Color {
    if pal.is_dark {
        Color::Rgb(66, 74, 77)
    } else {
        Color::Rgb(196, 204, 202)
    }
}

fn active_row_bg(pal: &Palette) -> Color {
    if pal.is_dark {
        Color::Rgb(40, 46, 48)
    } else {
        Color::Rgb(228, 234, 232)
    }
}

fn draw_right_aligned(
    buf: &mut Buffer,
    col_x: u16,
    col_w: usize,
    y: u16,
    right_edge: u16,
    text: &str,
    style: CellStyle,
) {
    let clipped = truncate_ellipsis(text, col_w);
    let w = clipped.width();
    let pad = col_w.saturating_sub(w) as u16;
    draw_str(
        buf,
        col_x.saturating_add(pad),
        y,
        right_edge,
        &clipped,
        style,
    );
}

fn draw_thin_gauge(
    buf: &mut Buffer,
    grid: &QuotaGrid,
    y: u16,
    frac: Option<f64>,
    accent: Color,
    track: Color,
    bg: Color,
) {
    let x = grid.bar_x;
    let width = grid.bar_w;
    let right_edge = x.saturating_add(width as u16);
    let Some(f) = frac else {
        let empty = "─".repeat(width);
        draw_str(buf, x, y, right_edge, &empty, CellStyle::plain(track, bg));
        return;
    };
    let clamped = f.clamp(0.0, 1.0);
    let half_steps = width * 2;
    let mut units = (clamped * half_steps as f64).round() as usize;
    if clamped > 0.0 && units == 0 {
        units = 1;
    }
    units = units.min(half_steps);
    let full = units / 2;
    let half = units % 2;
    let rest = width.saturating_sub(full + half);

    let mut cx = x;
    if full > 0 {
        let filled_str = "━".repeat(full);
        cx = draw_str(
            buf,
            cx,
            y,
            right_edge,
            &filled_str,
            CellStyle::plain(accent, bg),
        );
    }
    if half > 0 {
        cx = draw_str(buf, cx, y, right_edge, "╸", CellStyle::plain(accent, bg));
    }
    if rest > 0 {
        let rest_str = "─".repeat(rest);
        draw_str(
            buf,
            cx,
            y,
            right_edge,
            &rest_str,
            CellStyle::plain(track, bg),
        );
    }
}

fn format_updated_label(
    app: &AppState,
    snapshot: &SubswapSnapshot,
    now: DateTime<Utc>,
) -> Option<String> {
    let dt = snapshot.latest_updated_at()?;
    let age = (now - dt).num_seconds().max(0);
    if age < 60 {
        Some(app.lang.quotas_updated_just_now().to_string())
    } else if age < 3_600 {
        Some(app.lang.quotas_updated_minutes_ago((age / 60).max(1)))
    } else {
        Some(app.lang.quotas_updated_hours_ago((age / 3_600).max(1)))
    }
}

// Subswap status v1 omits pool semantics. Only Cursor declares parallel product pools.
fn account_exhausted(provider: &str, windows: &[QuotaWindow], snapshot: &SubswapSnapshot) -> bool {
    let parallel = provider == "cursor"
        && windows
            .iter()
            .any(|q| matches!(q.window.as_str(), "first_party_models" | "credits" | "api"));
    let exhausted = |q: &QuotaWindow| {
        q.limit > 0.0
            && matches!(
                q.severity(snapshot.warn_pct, snapshot.exhausted_pct),
                QuotaSeverity::Exhausted
            )
    };
    let mut gates = windows.iter().filter(|q| q.window != "reset_credits");
    if parallel {
        gates.all(exhausted)
    } else {
        gates.any(exhausted)
    }
}

#[test]
fn subswap_quotas_account_exhaustion_and_meter_colors() {
    let snapshot = crate::infra::quotas::demo_quotas_snapshot();
    let mut windows = snapshot.accounts[3].quotas.clone();
    let blocked = account_exhausted("codex", &windows, &snapshot);
    assert!(blocked);
    let area = Rect::new(0, 0, 96, 1);
    let grid = QuotaGrid::compute(area);
    for pal in [Palette::dark(), Palette::light()] {
        for (unavailable, expected) in [(blocked, pal.muted), (false, pal.warning)] {
            let row = meter_row_from_window(
                false,
                unavailable,
                LeftCell::Continuation { pipe: false },
                &windows[1],
                snapshot.warn_pct,
                snapshot.exhausted_pct,
                Utc::now(),
            );
            let mut buf = Buffer::empty(area);
            draw_ledger_row(&mut buf, 0, area, &grid, &row, &pal, pal.background);
            assert_eq!(buf[(grid.bar_x, 0)].fg, expected);
            assert_eq!(buf[(grid.pct_x + 2, 0)].symbol(), "9");
            assert_eq!(buf[(grid.pct_x + 2, 0)].fg, expected);
            assert_eq!(buf[(grid.pct_x + 3, 0)].fg, expected);
        }
    }
    windows[0].window = "reset_credits".into();
    assert!(!account_exhausted("codex", &windows, &snapshot));
    windows[0].window = "credits".into();
    windows[1].window = "api".into();
    assert!(!account_exhausted("cursor", &windows, &snapshot));
    windows[1].status = "exhausted".into();
    assert!(account_exhausted("cursor", &windows, &snapshot));
    windows[1].status = "unknown".into();
    assert!(!account_exhausted("cursor", &windows, &snapshot));
}

fn meter_row_from_window(
    active: bool,
    unavailable: bool,
    left: LeftCell,
    q: &QuotaWindow,
    warn_pct: f64,
    exhausted_pct: f64,
    now: DateTime<Utc>,
) -> LedgerRow {
    let severity = q.severity(warn_pct, exhausted_pct);
    let frac = q.remaining_fraction();
    let pct_str = if q.window == "reset_credits" {
        format!("{}", q.used.round() as i64)
    } else if let Some(pct) = q.remaining_pct() {
        format!("{pct}%")
    } else {
        "—".to_string()
    };
    let reset = q
        .format_reset_countdown(now)
        .unwrap_or_else(|| "—".to_string());
    LedgerRow::MeterRow {
        active,
        left,
        win: q.short_window_label(),
        frac,
        pct_str,
        unavailable,
        severity,
        reset,
    }
}

fn build_ledger_rows(
    app: &AppState,
    snapshot: &SubswapSnapshot,
    now: DateTime<Utc>,
) -> Vec<LedgerRow> {
    let lang = app.lang;
    let providers = snapshot.visible_providers();
    if providers.is_empty() {
        return vec![
            LedgerRow::Blank,
            LedgerRow::Message {
                text: lang.quotas_empty_title().to_string(),
                tone: MsgTone::Title,
            },
            LedgerRow::Message {
                text: lang.quotas_empty_hint().to_string(),
                tone: MsgTone::Muted,
            },
        ];
    }

    let mut rows = Vec::new();
    for (p_idx, provider) in providers.iter().enumerate() {
        if p_idx > 0 {
            rows.push(LedgerRow::Blank);
        }
        let accounts = snapshot.accounts_for_provider(provider, now);
        let fallback_name = accounts
            .first()
            .map(|a| a.provider_display_name.as_str())
            .unwrap_or("");
        rows.push(LedgerRow::ProviderHeader {
            provider: provider.clone(),
            title: provider_display_name(provider, fallback_name),
        });

        for acct in &accounts {
            let label = acct.label().to_string();
            if acct.is_metered() {
                let base = if acct.manual_only {
                    lang.quotas_metered_manual()
                } else {
                    lang.quotas_metered()
                };
                let note = match acct
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    Some(model) => format!("{base} · {model}"),
                    None => base.to_string(),
                };
                rows.push(LedgerRow::NoteRow {
                    active: acct.active,
                    label,
                    note,
                    is_warn: false,
                });
                continue;
            }
            if acct.is_failed() {
                let note = match acct
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                {
                    Some(err) => format!("{} · {err}", lang.quotas_needs_attention()),
                    None => lang.quotas_needs_attention().to_string(),
                };
                rows.push(LedgerRow::NoteRow {
                    active: acct.active,
                    label,
                    note,
                    is_warn: true,
                });
                continue;
            }
            if acct.quotas.is_empty() {
                rows.push(LedgerRow::NoteRow {
                    active: acct.active,
                    label,
                    note: lang.quotas_no_windows().to_string(),
                    is_warn: false,
                });
                continue;
            }

            let unavailable = account_exhausted(&acct.provider, &acct.quotas, snapshot);
            let mut pool_order: Vec<Option<String>> = Vec::new();
            for q in &acct.quotas {
                let pk = q.pool_key();
                if !pool_order.contains(&pk) {
                    pool_order.push(pk);
                }
            }
            let has_named_pools = pool_order.iter().any(Option::is_some);

            if !has_named_pools {
                for (w_idx, q) in acct.quotas.iter().enumerate() {
                    let left = if w_idx == 0 {
                        LeftCell::Account(label.clone())
                    } else {
                        LeftCell::Continuation { pipe: false }
                    };
                    rows.push(meter_row_from_window(
                        acct.active,
                        unavailable,
                        left,
                        q,
                        snapshot.warn_pct,
                        snapshot.exhausted_pct,
                        now,
                    ));
                }
            } else {
                rows.push(LedgerRow::AccountHeader {
                    active: acct.active,
                    label,
                });
                let total_pools = pool_order.len();
                for (pool_idx, pool_key) in pool_order.iter().enumerate() {
                    let is_last_pool = pool_idx + 1 == total_pools;
                    let branch = if is_last_pool { "└" } else { "├" };
                    let pool_windows: Vec<&QuotaWindow> = acct
                        .quotas
                        .iter()
                        .filter(|q| &q.pool_key() == pool_key)
                        .collect();
                    for (w_idx, q) in pool_windows.iter().enumerate() {
                        let left = if w_idx == 0 {
                            let name = q
                                .pool_display_name()
                                .unwrap_or_else(|| "Default".to_string());
                            LeftCell::Pool { branch, name }
                        } else {
                            LeftCell::Continuation {
                                pipe: !is_last_pool,
                            }
                        };
                        rows.push(meter_row_from_window(
                            acct.active,
                            unavailable,
                            left,
                            q,
                            snapshot.warn_pct,
                            snapshot.exhausted_pct,
                            now,
                        ));
                    }
                }
            }
        }
    }
    rows
}

fn build_state_rows(
    app: &AppState,
    grid: &QuotaGrid,
    now: DateTime<Utc>,
) -> (Vec<LedgerRow>, bool) {
    let lang = app.lang;
    if let Some(ref snap) = app.quotas_snapshot {
        let has_accounts = !snap.visible_providers().is_empty();
        return (build_ledger_rows(app, snap, now), has_accounts);
    }
    if app.quotas_loading {
        let mut skel = Vec::new();
        for group in 0..3 {
            if group > 0 {
                skel.push(LedgerRow::Blank);
            }
            skel.push(LedgerRow::SkeletonHeader);
            skel.push(LedgerRow::SkeletonMeter { active: true });
            skel.push(LedgerRow::SkeletonMeter { active: false });
        }
        return (skel, true);
    }
    if let Some((ref reason, ref msg)) = app.quotas_error {
        if reason == "subswap_not_installed" || reason == "subswap_unavailable" {
            return (
                vec![
                    LedgerRow::Blank,
                    LedgerRow::Message {
                        text: lang.quotas_not_installed_title().to_string(),
                        tone: MsgTone::Title,
                    },
                    LedgerRow::Blank,
                    LedgerRow::Message {
                        text: SUBSWAP_INSTALL_CMD.to_string(),
                        tone: MsgTone::Command,
                    },
                    LedgerRow::Blank,
                    LedgerRow::Message {
                        text: lang.quotas_not_installed_hint().to_string(),
                        tone: MsgTone::Muted,
                    },
                ],
                false,
            );
        }
        let mut err = vec![
            LedgerRow::Blank,
            LedgerRow::Message {
                text: lang.quotas_error_title().to_string(),
                tone: MsgTone::WarnTitle,
            },
            LedgerRow::Blank,
        ];
        for wrapped in wrap_text(msg, (grid.content_w as usize).saturating_sub(4).max(16)) {
            err.push(LedgerRow::Message {
                text: wrapped,
                tone: MsgTone::Muted,
            });
        }
        err.push(LedgerRow::Blank);
        err.push(LedgerRow::Message {
            text: lang.quotas_retry_hint().to_string(),
            tone: MsgTone::Body,
        });
        return (err, false);
    }
    (
        vec![
            LedgerRow::Blank,
            LedgerRow::Message {
                text: lang.quotas_empty_title().to_string(),
                tone: MsgTone::Title,
            },
            LedgerRow::Message {
                text: lang.quotas_empty_hint().to_string(),
                tone: MsgTone::Muted,
            },
        ],
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_ledger_row(
    buf: &mut Buffer,
    y: u16,
    inner: Rect,
    grid: &QuotaGrid,
    row: &LedgerRow,
    pal: &Palette,
    canvas_bg: Color,
) {
    let active_bg = active_row_bg(pal);
    let hl = hairline_color(pal);
    let trk = track_color(pal);

    fill_row(buf, inner.x, y, inner.width, pal.foreground, canvas_bg);

    match row {
        LedgerRow::Blank => {}
        LedgerRow::ProviderHeader { provider, title } => {
            let p_fg = runtime_color(provider, pal.is_dark);
            let mut cx = grid.left_x;
            cx = draw_str(
                buf,
                cx,
                y,
                grid.right_edge,
                "◆ ",
                CellStyle::plain(p_fg, canvas_bg),
            );
            cx = draw_str(
                buf,
                cx,
                y,
                grid.right_edge,
                title,
                CellStyle::bold(p_fg, canvas_bg),
            );
            cx = draw_str(
                buf,
                cx,
                y,
                grid.right_edge,
                " ",
                CellStyle::plain(hl, canvas_bg),
            );
            let rem = grid.right_edge.saturating_sub(cx) as usize;
            if rem > 0 {
                let rule = "─".repeat(rem);
                draw_str(
                    buf,
                    cx,
                    y,
                    grid.right_edge,
                    &rule,
                    CellStyle::plain(hl, canvas_bg),
                );
            }
        }
        LedgerRow::AccountHeader { active, label } => {
            let bg = if *active { active_bg } else { canvas_bg };
            if *active {
                fill_row(buf, grid.left_x, y, grid.content_w, pal.foreground, bg);
                draw_str(
                    buf,
                    grid.left_x,
                    y,
                    grid.right_edge,
                    "▎",
                    CellStyle::plain(pal.primary, bg),
                );
                draw_str(
                    buf,
                    grid.left_x + 1,
                    y,
                    grid.right_edge,
                    "● ",
                    CellStyle::plain(pal.success, bg),
                );
            } else {
                draw_str(
                    buf,
                    grid.left_x + 1,
                    y,
                    grid.right_edge,
                    "○ ",
                    CellStyle::plain(pal.muted, bg),
                );
            }
            let max_w = grid.right_edge.saturating_sub(grid.acct_x) as usize;
            let clipped = truncate_ellipsis(label, max_w);
            let st = if *active {
                CellStyle::bold(pal.foreground, bg)
            } else {
                CellStyle::plain(pal.foreground, bg)
            };
            draw_str(buf, grid.acct_x, y, grid.right_edge, &clipped, st);
        }
        LedgerRow::MeterRow {
            active,
            left,
            win,
            frac,
            pct_str,
            unavailable,
            severity,
            reset,
        } => {
            let bg = if *active { active_bg } else { canvas_bg };
            if *active {
                fill_row(buf, grid.left_x, y, grid.content_w, pal.foreground, bg);
                draw_str(
                    buf,
                    grid.left_x,
                    y,
                    grid.right_edge,
                    "▎",
                    CellStyle::plain(pal.primary, bg),
                );
            }

            match left {
                LeftCell::Account(name) => {
                    let (dot, dot_fg, name_st) = if *active {
                        ("● ", pal.success, CellStyle::bold(pal.foreground, bg))
                    } else {
                        ("○ ", pal.muted, CellStyle::plain(pal.foreground, bg))
                    };
                    draw_str(
                        buf,
                        grid.left_x + 1,
                        y,
                        grid.right_edge,
                        dot,
                        CellStyle::plain(dot_fg, bg),
                    );
                    let clipped = truncate_ellipsis(name, grid.acct_w);
                    draw_str(buf, grid.acct_x, y, grid.win_x, &clipped, name_st);
                }
                LeftCell::Pool { branch, name } => {
                    let cx = draw_str(
                        buf,
                        grid.acct_x,
                        y,
                        grid.win_x,
                        &format!("{branch} "),
                        CellStyle::plain(pal.muted, bg),
                    );
                    let avail = grid.acct_w.saturating_sub(2);
                    let clipped = truncate_ellipsis(name, avail);
                    draw_str(
                        buf,
                        cx,
                        y,
                        grid.win_x,
                        &clipped,
                        CellStyle::plain(pal.foreground, bg),
                    );
                }
                LeftCell::Continuation { pipe } => {
                    if *pipe {
                        draw_str(
                            buf,
                            grid.acct_x,
                            y,
                            grid.win_x,
                            "│",
                            CellStyle::plain(pal.muted, bg),
                        );
                    }
                }
            }

            // WIN (right-aligned)
            draw_right_aligned(
                buf,
                grid.win_x,
                grid.win_w,
                y,
                grid.bar_x,
                win,
                CellStyle::plain(pal.muted, bg),
            );

            // REMAINING thin half-cell gauge
            let accent = match severity {
                _ if *unavailable => pal.muted,
                QuotaSeverity::Ok => pal.success,
                QuotaSeverity::Warn => pal.warning,
                QuotaSeverity::Exhausted => pal.error,
                QuotaSeverity::Unknown => pal.muted,
            };
            draw_thin_gauge(buf, grid, y, *frac, accent, trk, bg);

            // PCT (right-aligned, bold on warn/exhausted)
            let pct_st = match severity {
                QuotaSeverity::Warn | QuotaSeverity::Exhausted => CellStyle::bold(accent, bg),
                _ => CellStyle::plain(accent, bg),
            };
            draw_right_aligned(
                buf,
                grid.pct_x,
                grid.pct_w,
                y,
                grid.reset_x,
                pct_str,
                pct_st,
            );

            // RESETS (right-aligned)
            draw_right_aligned(
                buf,
                grid.reset_x,
                grid.reset_w,
                y,
                grid.right_edge,
                reset,
                CellStyle::plain(pal.muted, bg),
            );
        }
        LedgerRow::NoteRow {
            active,
            label,
            note,
            is_warn,
        } => {
            let bg = if *active { active_bg } else { canvas_bg };
            if *active {
                fill_row(buf, grid.left_x, y, grid.content_w, pal.foreground, bg);
                draw_str(
                    buf,
                    grid.left_x,
                    y,
                    grid.right_edge,
                    "▎",
                    CellStyle::plain(pal.primary, bg),
                );
                draw_str(
                    buf,
                    grid.left_x + 1,
                    y,
                    grid.right_edge,
                    "● ",
                    CellStyle::plain(pal.success, bg),
                );
            } else {
                draw_str(
                    buf,
                    grid.left_x + 1,
                    y,
                    grid.right_edge,
                    "○ ",
                    CellStyle::plain(pal.muted, bg),
                );
            }
            let lbl_st = if *active {
                CellStyle::bold(pal.foreground, bg)
            } else if *is_warn {
                CellStyle::plain(pal.muted, bg)
            } else {
                CellStyle::plain(pal.foreground, bg)
            };
            let clipped_lbl = truncate_ellipsis(label, grid.acct_w);
            draw_str(buf, grid.acct_x, y, grid.win_x, &clipped_lbl, lbl_st);

            draw_right_aligned(
                buf,
                grid.win_x,
                grid.win_w,
                y,
                grid.bar_x,
                "—",
                CellStyle::plain(pal.muted, bg),
            );

            let note_avail = grid.right_edge.saturating_sub(grid.bar_x) as usize;
            let clipped_note = truncate_ellipsis(note, note_avail);
            let note_fg = if *is_warn { pal.warning } else { pal.muted };
            draw_str(
                buf,
                grid.bar_x,
                y,
                grid.right_edge,
                &clipped_note,
                CellStyle::plain(note_fg, bg),
            );
        }
        LedgerRow::SkeletonHeader => {
            let bar = "─".repeat(grid.content_w.saturating_sub(14) as usize);
            let cx = draw_str(
                buf,
                grid.left_x,
                y,
                grid.right_edge,
                "◆ ────────── ",
                CellStyle::plain(trk, canvas_bg),
            );
            draw_str(
                buf,
                cx,
                y,
                grid.right_edge,
                &bar,
                CellStyle::plain(hl, canvas_bg),
            );
        }
        LedgerRow::SkeletonMeter { active } => {
            let bg = if *active { active_bg } else { canvas_bg };
            if *active {
                fill_row(buf, grid.left_x, y, grid.content_w, pal.foreground, bg);
                draw_str(
                    buf,
                    grid.left_x,
                    y,
                    grid.right_edge,
                    "▎",
                    CellStyle::plain(trk, bg),
                );
            }
            draw_str(
                buf,
                grid.acct_x,
                y,
                grid.win_x,
                "────────────────",
                CellStyle::plain(trk, bg),
            );
            draw_thin_gauge(buf, grid, y, None, trk, trk, bg);
            draw_right_aligned(
                buf,
                grid.pct_x,
                grid.pct_w,
                y,
                grid.reset_x,
                "--%",
                CellStyle::plain(trk, bg),
            );
        }
        LedgerRow::Message { text, tone } => {
            let st = match tone {
                MsgTone::Title => CellStyle::bold(pal.foreground, canvas_bg),
                MsgTone::WarnTitle => CellStyle::bold(pal.warning, canvas_bg),
                MsgTone::Command => CellStyle::bold(pal.primary, canvas_bg),
                MsgTone::Muted => CellStyle::plain(pal.muted, canvas_bg),
                MsgTone::Body => CellStyle::plain(pal.foreground, canvas_bg),
            };
            let max_w = grid.content_w.saturating_sub(2) as usize;
            let clipped = truncate_ellipsis(text, max_w);
            draw_str(
                buf,
                grid.left_x.saturating_add(1),
                y,
                grid.right_edge,
                &clipped,
                st,
            );
        }
    }
}

pub fn render_quotas_modal(frame: &mut Frame, area: Rect, app: &mut AppState, scroll: usize) {
    let pal = app.palette;
    let lang = app.lang;
    let canvas_bg = pal.surface;
    let chrome_bg = pal.panel;
    let hl = hairline_color(&pal);

    let w = (area.width * 82 / 100)
        .clamp(66, 98)
        .min(area.width.saturating_sub(2));
    let h = (area.height * 78 / 100)
        .clamp(14, 32)
        .min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    app.hits.modal_rect = rect;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color(&pal)).bg(canvas_bg))
        .style(Style::default().bg(canvas_bg));
    let inner = block.inner(rect);
    if inner.width < 24 || inner.height < 6 {
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        return;
    }

    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);

    let grid = QuotaGrid::compute(inner);
    let now = Utc::now();
    let (body_rows, show_col_header) = build_state_rows(app, &grid, now);

    // Pre-fill entire interior with canvas_bg so CJK trailing cells never leak Reset bg
    let buf = frame.buffer_mut();
    fill_rect(buf, inner, pal.foreground, canvas_bg);

    // 1. Top title bar (row 0, chrome_bg)
    let y_title = inner.y;
    fill_row(
        buf,
        inner.x,
        y_title,
        inner.width,
        pal.foreground,
        chrome_bg,
    );
    let mut tx = grid.left_x;
    tx = draw_str(
        buf,
        tx,
        y_title,
        grid.right_edge,
        "◎ ",
        CellStyle::bold(pal.primary, chrome_bg),
    );
    let title_str = lang.quotas_title();
    let title_end = draw_str(
        buf,
        tx,
        y_title,
        grid.right_edge,
        title_str,
        CellStyle::bold(pal.foreground, chrome_bg),
    );

    if let Some(ref snap) = app.quotas_snapshot {
        let mut parts: Vec<String> = Vec::new();
        if snap.auto_swap.enabled {
            let pct = (snap.auto_swap.threshold * 100.0).round().clamp(0.0, 100.0) as u8;
            parts.push(lang.quotas_auto_swap(pct));
        }
        if let Some(upd) = format_updated_label(app, snap, now) {
            parts.push(upd);
        }
        if !parts.is_empty() {
            let meta = parts.join(" · ");
            let avail_meta = grid.right_edge.saturating_sub(title_end.saturating_add(2)) as usize;
            let clipped_meta = truncate_ellipsis(&meta, avail_meta);
            let mx = grid.right_edge.saturating_sub(clipped_meta.width() as u16);
            draw_str(
                buf,
                mx,
                y_title,
                grid.right_edge,
                &clipped_meta,
                CellStyle::plain(pal.muted, chrome_bg),
            );
        }
    }

    // 2. Sticky column header + thin rule (rows 1..=2 when table data/skeleton is shown)
    let body_top_y = if show_col_header && inner.height >= 8 {
        let y_hdr = inner.y + 1;
        let y_rule = inner.y + 2;
        let hdr_st = CellStyle::plain(pal.muted, canvas_bg);
        draw_str(
            buf,
            grid.acct_x,
            y_hdr,
            grid.win_x,
            lang.quotas_col_account(),
            hdr_st,
        );
        draw_right_aligned(
            buf,
            grid.win_x,
            grid.win_w,
            y_hdr,
            grid.bar_x,
            lang.quotas_col_window(),
            hdr_st,
        );
        draw_str(
            buf,
            grid.bar_x,
            y_hdr,
            grid.reset_x,
            lang.quotas_col_remaining(),
            hdr_st,
        );
        draw_right_aligned(
            buf,
            grid.reset_x,
            grid.reset_w,
            y_hdr,
            grid.right_edge,
            lang.quotas_col_resets(),
            hdr_st,
        );
        let rule = "─".repeat(grid.content_w as usize);
        draw_str(
            buf,
            grid.left_x,
            y_rule,
            grid.right_edge,
            &rule,
            CellStyle::plain(hl, canvas_bg),
        );
        inner.y + 3
    } else {
        inner.y + 1
    };

    // 3. Scrollable body viewport
    let y_footer = inner.y + inner.height - 1;
    let body_h = y_footer.saturating_sub(body_top_y) as usize;
    let max_scroll = body_rows.len().saturating_sub(body_h);
    app.quotas_max_scroll = max_scroll;
    let clamped_scroll = scroll.min(max_scroll);

    for (i, row) in body_rows
        .iter()
        .skip(clamped_scroll)
        .take(body_h)
        .enumerate()
    {
        let y = body_top_y + i as u16;
        draw_ledger_row(buf, y, inner, &grid, row, &pal, canvas_bg);
    }

    // 4. Bottom keycap bar (last row, chrome_bg)
    fill_row(
        buf,
        inner.x,
        y_footer,
        inner.width,
        pal.foreground,
        chrome_bg,
    );
    let scroll_ind = if body_rows.len() > body_h && body_h > 0 {
        let end_row = (clamped_scroll + body_h).min(body_rows.len());
        format!("{}-{}/{}", clamped_scroll + 1, end_row, body_rows.len())
    } else {
        String::new()
    };
    let ind_w = scroll_ind.width();
    let hints_limit =
        grid.right_edge
            .saturating_sub(if ind_w > 0 { (ind_w + 2) as u16 } else { 0 });

    let key_st = CellStyle::bold(pal.primary, chrome_bg);
    let lbl_st = CellStyle::plain(pal.muted, chrome_bg);
    let mut fx = grid.left_x;
    for (idx, (k, desc)) in [
        ("↑/↓", lang.quotas_key_scroll()),
        ("r", lang.quotas_key_refresh()),
        ("Esc", lang.quotas_key_close()),
    ]
    .iter()
    .enumerate()
    {
        if idx > 0 {
            fx = draw_str(buf, fx, y_footer, hints_limit, "   ", lbl_st);
        }
        fx = draw_str(buf, fx, y_footer, hints_limit, k, key_st);
        fx = draw_str(buf, fx, y_footer, hints_limit, " ", lbl_st);
        fx = draw_str(buf, fx, y_footer, hints_limit, desc, lbl_st);
    }

    if !scroll_ind.is_empty() {
        let ix = grid.right_edge.saturating_sub(ind_w as u16);
        draw_str(
            buf,
            ix,
            y_footer,
            grid.right_edge,
            &scroll_ind,
            CellStyle::plain(pal.muted, chrome_bg),
        );
    }
}
