//! Generic fullscreen scroll-navigation engine (galloping search + top-edge landing).
//!
//! Contains ZERO runtime-name checks: all runtime UI conventions (prompt extraction,
//! pinned-header recognition, top-edge landing predicate, header click column, bottom
//! shortcut, and wheel pacing) are injected via [`ScrollAdapter`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
struct PaneScrollMap {
    prompt_count: usize,
    pane_height: u16,
    /// Learned page position (negative pages from bottom) for each prompt ordinal.
    ord_pages: HashMap<usize, isize>,
}

fn scroll_maps() -> &'static Mutex<HashMap<String, PaneScrollMap>> {
    static MAPS: OnceLock<Mutex<HashMap<String, PaneScrollMap>>> = OnceLock::new();
    MAPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_ord_page(
    tmux_name: &str,
    prompt_count: usize,
    pane_height: u16,
    ord: usize,
    page: isize,
) {
    if let Ok(mut maps) = scroll_maps().lock() {
        let entry = maps.entry(tmux_name.to_string()).or_default();
        if entry.prompt_count != prompt_count || entry.pane_height != pane_height {
            entry.prompt_count = prompt_count;
            entry.pane_height = pane_height;
            entry.ord_pages.clear();
        }
        entry.ord_pages.insert(ord, page);
    }
}

fn estimate_page_for_ord(
    tmux_name: &str,
    prompt_count: usize,
    pane_height: u16,
    target_ord: usize,
) -> Option<isize> {
    let maps = scroll_maps().lock().ok()?;
    let entry = maps.get(tmux_name)?;
    if entry.prompt_count != prompt_count
        || entry.pane_height != pane_height
        || entry.ord_pages.is_empty()
    {
        return None;
    }
    if let Some(&exact) = entry.ord_pages.get(&target_ord) {
        return Some(exact);
    }
    // Linear interpolation between nearest lower & higher known ordinals
    let lower = entry
        .ord_pages
        .iter()
        .filter(|(&o, _)| o < target_ord)
        .max_by_key(|(&o, _)| o);
    let upper = entry
        .ord_pages
        .iter()
        .filter(|(&o, _)| o > target_ord)
        .min_by_key(|(&o, _)| o);
    match (lower, upper) {
        (Some((&lo, &lp)), Some((&uo, &up))) if uo > lo => {
            let num = (target_ord - lo) as isize * (up - lp);
            Some(lp + num / (uo - lo) as isize)
        }
        _ => None,
    }
}

use super::layout::{
    build_prompt_specs, compute_layout, matches_prompt_spec, OrdinalBounds, PromptSpec,
    VisiblePrompt,
};
use super::pane::{CaptureKind, PaneSession, ScreenFrame};
use super::runtimes::RuntimeNavigator;
use super::{PromptJumpRequest, PromptJumpResult};

const PAGE_BURST_MAX: usize = 32;

/// Declarative per-runtime contract consumed by the generic fullscreen scroll engine.
/// Inherits `transcript_view` and `at_conversation_top` from [`RuntimeNavigator`].
pub trait ScrollAdapter: RuntimeNavigator {
    /// Whether this runtime requires styled SGR captures (`CaptureKind::Styled`) or plain captures.
    fn capture_kind(&self) -> CaptureKind {
        CaptureKind::Plain
    }

    /// Extracts visible user prompts from the current frame in top-to-bottom order.
    fn extract_prompts(&self, frame: &ScreenFrame) -> Vec<VisiblePrompt>;

    /// Whether row 0 can hold a synthetic pinned prompt header overlaid above scrolled content.
    fn supports_row0_pinned_header(&self) -> bool {
        true
    }

    /// 1-based SGR column for clicking the row-0 pinned prompt header (`None` if unsupported).
    fn header_click_column(&self) -> Option<u16> {
        None
    }

    /// Maximum row index at which a landed prompt counts as top-aligned after a header click.
    fn max_top_row(&self) -> usize {
        0
    }

    /// Returns `true` when `prompt` is already cleanly top-aligned (not merely a pinned header).
    fn is_landed_at_top(&self, frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool;

    /// Optional shortcut key that jumps straight to live bottom while preserving drafts.
    fn bottom_return_key(&self) -> Option<&'static str> {
        None
    }

    /// Screen substrings shown only while scrolled above live bottom (triggers `bottom_return_key`).
    fn scrolled_hints(&self) -> &'static [&'static str] {
        &[]
    }

    /// Optional pacing delay before single-line wheel-down ticks near row 0 (e.g. to prevent
    /// runtime wheel acceleration from skipping past row 0 into a headerless live bottom).
    fn wheel_pace_near_top(&self) -> Option<Duration> {
        None
    }

    /// Restores the pane to live bottom after a failed/aborted scroll search.
    fn restore_bottom(&self, pane: &PaneSession<'_>) {
        if let Some(key) = self.bottom_return_key() {
            pane.send_key(key);
            return;
        }
        let kind = self.capture_kind();
        for _ in 0..20 {
            let before = pane
                .capture_frame(kind)
                .map(|f| self.transcript_view(&f.plain))
                .unwrap_or_default();
            pane.send_key_burst("NPage", PAGE_BURST_MAX);
            thread::sleep(Duration::from_millis(80));
            let after = pane
                .capture_frame(kind)
                .map(|f| self.transcript_view(&f.plain))
                .unwrap_or_default();
            if after == before {
                break;
            }
        }
    }
}

/// Navigates a fullscreen runtime implementing [`ScrollAdapter`] to the requested prompt
/// and lands it cleanly at the top edge (or bottom-clamped at conversation end).
pub fn navigate_by_scroll(
    adapter: &dyn ScrollAdapter,
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let fallback_single: Vec<String>;
    let (prompts, target_ord) = match (req.prompt_texts, req.prompt_ordinal) {
        (Some(list), Some(ord)) => (list, ord),
        _ => {
            fallback_single = vec![query.to_string()];
            (fallback_single.as_slice(), 0)
        }
    };
    if target_ord >= prompts.len() {
        return PromptJumpResult::NotInTerminal;
    }

    let specs = build_prompt_specs(prompts);
    let target_i = target_ord as isize;
    let kind = adapter.capture_kind();
    let Some(initial) = pane.capture_frame(kind) else {
        return PromptJumpResult::Failed("capture_failed".into());
    };
    let initial_view = adapter.transcript_view(&initial.plain);
    if initial_view.trim().is_empty() {
        return PromptJumpResult::Failed("transcript_area_empty".into());
    }

    let mut frame = initial;
    let mut clicks_enabled = adapter.header_click_column().is_some();
    let mut moved_any = false;
    let mut bounds = OrdinalBounds::default();

    let maybe_restore = |moved: bool, cancelled: bool| {
        if moved && !cancelled {
            adapter.restore_bottom(pane);
        }
    };

    // 1. Check current screen first: if target is already visible or pinned at row 0, land it.
    let init_prompts = adapter.extract_prompts(&frame);
    let init_lay = compute_layout(
        &init_prompts,
        &specs,
        (specs.len().saturating_sub(1)) as isize,
        bounds,
        adapter.at_conversation_top(&frame.plain),
        adapter.supports_row0_pinned_header(),
    );
    let init_visible = target_is_visible(
        &init_prompts,
        &init_lay.mapping,
        &specs,
        target_ord,
        req.total,
    );
    if init_visible || init_lay.owner == Some(target_i) {
        let land_ctx = LandCtx {
            adapter,
            pane,
            req,
            specs: &specs,
            target_ord,
            bounds,
            cancel,
        };
        match land_target(&land_ctx, frame, init_lay.owner, &mut clicks_enabled) {
            LandOutcome::Landed => return pane.capture_final(0),
            LandOutcome::Relocated(f) => {
                moved_any = true;
                frame = f;
            }
            LandOutcome::Failed(PromptJumpResult::Failed(r)) if r == "cancelled" => {
                return PromptJumpResult::Failed(r);
            }
            LandOutcome::Failed(_) => {
                frame = pane
                    .capture_frame(kind)
                    .unwrap_or_else(|| ScreenFrame::from_plain(String::new()));
                moved_any = adapter.transcript_view(&frame.plain) != initial_view;
            }
        }
    }

    // 2. If scrolled above target and runtime has a live-bottom shortcut, reset to live bottom.
    if let Some(bottom_key) = adapter.bottom_return_key() {
        let scrolled = adapter
            .scrolled_hints()
            .iter()
            .any(|h| frame.plain.contains(h));
        let cur_prompts = adapter.extract_prompts(&frame);
        let cur_lay = compute_layout(
            &cur_prompts,
            &specs,
            target_i,
            bounds,
            adapter.at_conversation_top(&frame.plain),
            adapter.supports_row0_pinned_header(),
        );
        if scrolled && cur_lay.owner.is_none_or(|o| o < target_i) {
            if cancel.load(Ordering::Relaxed) {
                return PromptJumpResult::Failed("cancelled".into());
            }
            let prev_view = adapter.transcript_view(&frame.plain);
            pane.send_key(bottom_key);
            if let Ok(next) = pane.wait_settled(
                kind,
                Some(&prev_view),
                Duration::from_millis(800),
                Duration::from_millis(8),
                cancel,
                |p| adapter.transcript_view(p),
            ) {
                moved_any = true;
                frame = next;
            }
        }
    }

    // 3. Leave live follow with a smart initial PageUp burst: use learned ScrollMap
    //    if available (1-shot!), otherwise estimate pages from ordinal gap so we
    //    avoid 1 -> 2 -> 4 -> 8 galloping round-trips.
    let initial_delta: isize = if let Some(est_target_page) =
        estimate_page_for_ord(pane.tmux_name, specs.len(), pane.pane_height, target_ord)
    {
        est_target_page.clamp(-24, -1)
    } else {
        let gap = specs.len().saturating_sub(1).saturating_sub(target_ord);
        if gap >= 2 {
            -(gap.min(8) as isize)
        } else {
            -1
        }
    };
    let (next_frame, first_moved) = match page_burst(adapter, pane, initial_delta, frame, cancel) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    if first_moved {
        moved_any = true;
    }
    frame = next_frame;

    let mut position: isize = initial_delta;
    let mut own = compute_layout(
        &adapter.extract_prompts(&frame),
        &specs,
        (specs.len().saturating_sub(1)) as isize,
        bounds,
        adapter.at_conversation_top(&frame.plain),
        adapter.supports_row0_pinned_header(),
    )
    .owner;
    let mut above: Option<isize> = None;
    let mut below: Option<isize> = None;
    let mut oldest: Option<isize> = own.filter(|&o| o >= 0);
    let mut step: isize = 1;
    let deadline = Instant::now() + Duration::from_secs(12);

    for _ in 0..44 {
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        if Instant::now() >= deadline {
            maybe_restore(moved_any, false);
            return PromptJumpResult::Failed("timeout".into());
        }

        let vis = adapter.extract_prompts(&frame);
        let lay = compute_layout(
            &vis,
            &specs,
            own.unwrap_or(target_i),
            bounds,
            adapter.at_conversation_top(&frame.plain),
            adapter.supports_row0_pinned_header(),
        );
        own = lay.owner;
        if let Some(o) = own.filter(|&o| o >= 0) {
            record_ord_page(
                pane.tmux_name,
                specs.len(),
                pane.pane_height,
                o as usize,
                position,
            );
        }
        for &mapped_ord in lay.mapping.values() {
            record_ord_page(
                pane.tmux_name,
                specs.len(),
                pane.pane_height,
                mapped_ord,
                position,
            );
        }
        let visible = target_is_visible(&vis, &lay.mapping, &specs, target_ord, req.total);

        if own == Some(target_i) || visible {
            let land_ctx = LandCtx {
                adapter,
                pane,
                req,
                specs: &specs,
                target_ord,
                bounds,
                cancel,
            };
            match land_target(&land_ctx, frame, own, &mut clicks_enabled) {
                LandOutcome::Landed => return pane.capture_final(0),
                LandOutcome::Relocated(lost) => {
                    frame = lost;
                    position = 0;
                    above = None;
                    below = None;
                    step = 1;
                    own = compute_layout(
                        &adapter.extract_prompts(&frame),
                        &specs,
                        target_i,
                        bounds,
                        adapter.at_conversation_top(&frame.plain),
                        adapter.supports_row0_pinned_header(),
                    )
                    .owner;
                    continue;
                }
                LandOutcome::Failed(res) => {
                    let is_cancel = matches!(&res, PromptJumpResult::Failed(r) if r == "cancelled");
                    maybe_restore(moved_any, is_cancel);
                    return res;
                }
            }
        }

        let delta: isize = match own {
            None => {
                if let Some(b) = below {
                    ((b - position) / 2).min(-1)
                } else {
                    let d = -step;
                    step = (step * 2).min(16);
                    d
                }
            }
            Some(o) if o > target_i => {
                above = Some(position);
                if lay.options.len() == 1 {
                    bounds.max = Some(bounds.max.map_or(o, |prev| prev.min(o)));
                }
                if let Some(b) = below {
                    ((b - position) / 2).min(-1)
                } else {
                    let d = -step;
                    step = (step * 2).min(16);
                    d
                }
            }
            Some(o) => {
                below = Some(position);
                if lay.options.len() == 1 {
                    bounds.min = Some(bounds.min.map_or(o, |prev| prev.max(o)));
                }
                if let Some(a) = above {
                    ((a - position) / 2).max(1)
                } else {
                    let d = step;
                    step = (step * 2).min(16);
                    d
                }
            }
        };

        if let (Some(a), Some(b)) = (above, below) {
            if a - b <= 1 {
                maybe_restore(moved_any, false);
                return PromptJumpResult::Failed("target_unrecognized_in_bracket".into());
            }
        }

        let (next_frame, moved) = match page_burst(adapter, pane, delta, frame, cancel) {
            Ok(pair) => pair,
            Err(e) => return e,
        };
        if moved {
            moved_any = true;
        }
        frame = next_frame;
        position += delta;

        let new_lay = compute_layout(
            &adapter.extract_prompts(&frame),
            &specs,
            own.unwrap_or(target_i),
            bounds,
            adapter.at_conversation_top(&frame.plain),
            adapter.supports_row0_pinned_header(),
        );
        own = new_lay.owner;
        if let Some(o) = own.filter(|&o| o >= 0) {
            oldest = Some(oldest.map_or(o, |prev| prev.min(o)));
        }

        if adapter.at_conversation_top(&frame.plain) || (!moved && delta < 0) {
            if own.is_none_or(|o| o > target_i) {
                maybe_restore(moved_any, false);
                if oldest.is_none_or(|o| o > target_i) {
                    return PromptJumpResult::NotInTerminal;
                }
                return PromptJumpResult::Failed("top_without_target".into());
            }
            position = 0;
            above = None;
            below = Some(0);
            step = 1;
        } else if !moved {
            maybe_restore(moved_any, false);
            return PromptJumpResult::Failed("no_movement".into());
        }
    }

    maybe_restore(moved_any, false);
    PromptJumpResult::Failed("scroll_budget_exhausted".into())
}

fn target_is_visible(
    visible: &[VisiblePrompt],
    mapping: &std::collections::HashMap<usize, usize>,
    specs: &[PromptSpec],
    target_ord: usize,
    total_occ: usize,
) -> bool {
    mapping.values().any(|&o| o == target_ord)
        || (total_occ == 1
            && visible
                .iter()
                .any(|p| matches_prompt_spec(&p.compact_text, &specs[target_ord])))
}

fn page_burst(
    adapter: &dyn ScrollAdapter,
    pane: &PaneSession<'_>,
    delta: isize,
    mut frame: ScreenFrame,
    cancel: &AtomicBool,
) -> Result<(ScreenFrame, bool), PromptJumpResult> {
    let key = if delta < 0 { "PPage" } else { "NPage" };
    let kind = adapter.capture_kind();
    let mut remaining = delta.unsigned_abs();
    let mut moved = false;
    let mut wait = Duration::from_millis(250);

    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(PromptJumpResult::Failed("cancelled".into()));
        }
        let count = remaining.min(PAGE_BURST_MAX);
        let before_view = adapter.transcript_view(&frame.plain);
        let started = Instant::now();
        pane.send_key_burst(key, count);
        let next = pane.wait_settled(
            kind,
            Some(&before_view),
            wait,
            Duration::from_millis(8),
            cancel,
            |p| adapter.transcript_view(p),
        )?;
        let next_view = adapter.transcript_view(&next.plain);
        frame = next;
        if next_view == before_view {
            break;
        }
        moved = true;
        remaining -= count;
        let elapsed = started.elapsed();
        wait = (elapsed * 2).clamp(Duration::from_millis(80), Duration::from_millis(300));
    }
    Ok((frame, moved))
}

fn wheel_tick(
    adapter: &dyn ScrollAdapter,
    pane: &PaneSession<'_>,
    button: u8,
    frame: &ScreenFrame,
    cancel: &AtomicBool,
) -> Result<ScreenFrame, PromptJumpResult> {
    wheel_burst(adapter, pane, button, 1, frame, cancel)
}

fn wheel_burst(
    adapter: &dyn ScrollAdapter,
    pane: &PaneSession<'_>,
    button: u8,
    count: usize,
    frame: &ScreenFrame,
    cancel: &AtomicBool,
) -> Result<ScreenFrame, PromptJumpResult> {
    if cancel.load(Ordering::Relaxed) {
        return Err(PromptJumpResult::Failed("cancelled".into()));
    }
    let kind = adapter.capture_kind();
    let one = format!("\x1b[<{button};3;3M");
    let seq = one.repeat(count.max(1));
    pane.send_bytes(&seq);
    let prev_view = adapter.transcript_view(&frame.plain);
    match pane.wait_until(kind, Duration::from_millis(90), cancel, |p| {
        adapter.transcript_view(p) != prev_view
    }) {
        Ok(f) => Ok(f),
        Err(PromptJumpResult::Failed(r)) if r == "cancelled" => Err(PromptJumpResult::Failed(r)),
        Err(_) => Ok(pane.capture_frame(kind).unwrap_or_else(|| frame.clone())),
    }
}

fn click_header(
    adapter: &dyn ScrollAdapter,
    pane: &PaneSession<'_>,
    col: u16,
    frame: &ScreenFrame,
    cancel: &AtomicBool,
) -> Result<ScreenFrame, PromptJumpResult> {
    if cancel.load(Ordering::Relaxed) {
        return Err(PromptJumpResult::Failed("cancelled".into()));
    }
    let kind = adapter.capture_kind();
    pane.send_bytes(&format!("\x1b[<0;{col};1M\x1b[<0;{col};1m"));
    let prev_view = adapter.transcript_view(&frame.plain);
    let mut clicked = pane.wait_settled(
        kind,
        Some(&prev_view),
        Duration::from_millis(180),
        Duration::from_millis(8),
        cancel,
        |p| adapter.transcript_view(p),
    )?;
    if adapter.extract_prompts(&clicked).is_empty() {
        let mid_view = adapter.transcript_view(&clicked.plain);
        clicked = pane.wait_settled(
            kind,
            Some(&mid_view),
            Duration::from_millis(180),
            Duration::from_millis(8),
            cancel,
            |p| adapter.transcript_view(p),
        )?;
    }
    Ok(clicked)
}

enum LandOutcome {
    Landed,
    Relocated(ScreenFrame),
    Failed(PromptJumpResult),
}

struct LandCtx<'a> {
    adapter: &'a dyn ScrollAdapter,
    pane: &'a PaneSession<'a>,
    req: &'a PromptJumpRequest<'a>,
    specs: &'a [PromptSpec],
    target_ord: usize,
    bounds: OrdinalBounds,
    cancel: &'a AtomicBool,
}

fn land_target(
    ctx: &LandCtx<'_>,
    mut frame: ScreenFrame,
    mut own: Option<isize>,
    clicks_enabled: &mut bool,
) -> LandOutcome {
    let adapter = ctx.adapter;
    let pane = ctx.pane;
    let req = ctx.req;
    let specs = ctx.specs;
    let target_ord = ctx.target_ord;
    let bounds = ctx.bounds;
    let cancel = ctx.cancel;
    let target_i = target_ord as isize;
    let half = (adapter.transcript_view(&frame.plain).lines().count() / 2).max(1);
    let max_iters = half * 2 + 16;
    let mut last_dir_down = false;

    for _ in 0..max_iters {
        if cancel.load(Ordering::Relaxed) {
            return LandOutcome::Failed(PromptJumpResult::Failed("cancelled".into()));
        }

        let vis = adapter.extract_prompts(&frame);
        let lay = compute_layout(
            &vis,
            specs,
            own.unwrap_or(target_i),
            bounds,
            adapter.at_conversation_top(&frame.plain),
            adapter.supports_row0_pinned_header(),
        );
        own = lay.owner;

        let target_below = lay
            .mapping
            .iter()
            .find_map(|(&r, &ord)| {
                (ord == target_ord && r > 0)
                    .then(|| vis.iter().find(|p| p.start_row == r))
                    .flatten()
            })
            .or_else(|| {
                (req.total == 1)
                    .then(|| {
                        vis.iter().find(|p| {
                            p.start_row > 0
                                && matches_prompt_spec(&p.compact_text, &specs[target_ord])
                        })
                    })
                    .flatten()
            });

        let row0_prompt = vis.first().filter(|p| {
            p.start_row == 0 && matches_prompt_spec(&p.compact_text, &specs[target_ord])
        });

        // 1. Check whether the real target prompt is ALREADY cleanly top-aligned.
        if let Some(p) = target_below {
            if adapter.is_landed_at_top(&frame, p) || (!*clicks_enabled && p.start_row <= 1) {
                return LandOutcome::Landed;
            }
        }
        if let Some(p0) = row0_prompt {
            if (own == Some(target_i) || req.total == 1)
                && (adapter.is_landed_at_top(&frame, p0) || !*clicks_enabled)
            {
                return LandOutcome::Landed;
            }
        }

        // 2. If row 0 holds the clickable pinned header for our target, click it.
        if own == Some(target_i) && row0_prompt.is_some() && *clicks_enabled {
            if let Some(col) = adapter.header_click_column() {
                let clicked = match click_header(adapter, pane, col, &frame, cancel) {
                    Ok(f) => f,
                    Err(e) => return LandOutcome::Failed(e),
                };
                if adapter.transcript_view(&clicked.plain) == adapter.transcript_view(&frame.plain)
                {
                    if row0_prompt.is_some_and(|p| !p.is_pinned_header) {
                        return LandOutcome::Landed;
                    }
                    *clicks_enabled = false;
                    continue;
                }
                let after = adapter.extract_prompts(&clicked);
                let landed = after.first().is_some_and(|p| {
                    p.start_row <= adapter.max_top_row()
                        && !p.is_pinned_header
                        && matches_prompt_spec(&p.compact_text, &specs[target_ord])
                });
                if landed {
                    return LandOutcome::Landed;
                }
                *clicks_enabled = false;
                return LandOutcome::Relocated(clicked);
            }
        }

        // 3. Inside target's turn (below its prompt row): scroll back up to expose the prompt row.
        if own == Some(target_i) {
            last_dir_down = false;
            let before_view = adapter.transcript_view(&frame.plain);
            let next = if !*clicks_enabled {
                match page_burst(adapter, pane, -1, frame, cancel) {
                    Ok((f, moved)) => {
                        if !moved && adapter.transcript_view(&f.plain) == before_view {
                            return LandOutcome::Failed(PromptJumpResult::Failed(
                                "land_pageup_stuck".into(),
                            ));
                        }
                        f
                    }
                    Err(e) => return LandOutcome::Failed(e),
                }
            } else {
                match wheel_tick(adapter, pane, 64, &frame, cancel) {
                    Ok(f) if adapter.transcript_view(&f.plain) != before_view => f,
                    Ok(_) => {
                        return LandOutcome::Failed(PromptJumpResult::Failed(
                            "land_wheel_up_stuck".into(),
                        ));
                    }
                    Err(e) => return LandOutcome::Failed(e),
                }
            };
            frame = next;
            continue;
        }

        // 4. Target prompt row is visible below top: scroll down until top-aligned or bottom-clamped.
        if let Some(p) = target_below {
            let r = p.start_row;
            let before_view = adapter.transcript_view(&frame.plain);
            last_dir_down = true;
            let next = if r > half + 1 {
                match page_burst(adapter, pane, 1, frame, cancel) {
                    Ok((f, _)) => f,
                    Err(e) => return LandOutcome::Failed(e),
                }
            } else {
                if r <= 2 {
                    if let Some(pace) = adapter.wheel_pace_near_top() {
                        thread::sleep(pace);
                    }
                }
                // Batch wheel ticks directly from row offset (typical wheel = 3 lines; keep small cushion)
                let ticks = if adapter.wheel_pace_near_top().is_none() {
                    if r >= 4 {
                        ((r - 1) / 3).clamp(1, 8)
                    } else {
                        1
                    }
                } else if r >= 6 {
                    ((r - 2) / 3).clamp(1, 5)
                } else {
                    1
                };
                match wheel_burst(adapter, pane, 65, ticks, &frame, cancel) {
                    Ok(f) => f,
                    Err(e) => return LandOutcome::Failed(e),
                }
            };
            if adapter.transcript_view(&next.plain) == before_view {
                return LandOutcome::Landed;
            }
            frame = next;
            continue;
        }

        // 5. Target temporarily obscured while landing: nudge by one wheel step if bracketed.
        if let Some(o) = own {
            let (btn, err_name, down) = if o > target_i {
                (64, "land_overshoot_stuck", false)
            } else {
                (65, "land_below_header_stuck", true)
            };
            last_dir_down = down;
            let before_view = adapter.transcript_view(&frame.plain);
            let next = match wheel_tick(adapter, pane, btn, &frame, cancel) {
                Ok(f) => f,
                Err(e) => return LandOutcome::Failed(e),
            };
            if adapter.transcript_view(&next.plain) == before_view {
                return LandOutcome::Failed(PromptJumpResult::Failed(err_name.into()));
            }
            frame = next;
            continue;
        }

        // 6. Overshot downward into headerless live bottom: recover upward.
        if last_dir_down {
            let before_view = adapter.transcript_view(&frame.plain);
            let next = match wheel_tick(adapter, pane, 64, &frame, cancel) {
                Ok(f) => f,
                Err(e) => return LandOutcome::Failed(e),
            };
            if adapter.transcript_view(&next.plain) != before_view {
                frame = next;
                continue;
            }
            if let Ok((paged, true)) = page_burst(adapter, pane, -1, frame, cancel) {
                last_dir_down = false;
                frame = paged;
                continue;
            }
        }
        return LandOutcome::Failed(PromptJumpResult::Failed("land_owner_lost".into()));
    }

    LandOutcome::Failed(PromptJumpResult::Failed("land_budget_exhausted".into()))
}
