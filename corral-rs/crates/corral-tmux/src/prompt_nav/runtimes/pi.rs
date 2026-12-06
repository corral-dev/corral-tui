//! Pi (`pi-coding-agent`) fullscreen prompt-navigation adapter.
//!
//! - User prompts have no text prefix; instead Pi's `UserMessageComponent` paints every user
//!   message with a full-width column-0 `userMessageBg` SGR background. [`extract_pi_prompt_blocks`]
//!   tracks SGR background state across line boundaries while ignoring indented diff backgrounds
//!   and mid-line `Jump to latest message` badges.
//! - Fast path: drives Pi's native OSC 133;A `scrollToPrompt` shortcuts (`Ctrl+Home`/`Ctrl+End`/
//!   `Ctrl+Up`/`Ctrl+Down`) using the shared [`layout::compute_layout`] engine.
//! - Fallback: delegates directly to [`scroll_engine::navigate_by_scroll`] (zero duplicated scroll
//!   loop) when `Ctrl+Up`/`Ctrl+Down` does not move (older Pi builds or 1-screen sessions).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

fn pi_ord_cache() -> &'static Mutex<HashMap<String, (usize, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (usize, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
use std::thread;
use std::time::{Duration, Instant};

use super::RuntimeNavigator;
use crate::prompt_nav::layout::{
    build_prompt_specs, compute_layout, matches_prompt_spec, OrdinalBounds, PromptSpec,
    VisiblePrompt,
};
use crate::prompt_nav::pane::{
    compact_no_ws, cut_above_bordered_composer, strip_ansi_sequences, strip_ellipsis_suffix,
    CaptureKind, PaneSession, ScreenFrame, SGR_WHEEL_DOWN,
};
use crate::prompt_nav::scroll_engine::{navigate_by_scroll, ScrollAdapter};
use crate::prompt_nav::{PromptJumpRequest, PromptJumpResult};

const PI_CTRL_UP: &str = "\x1b[1;5A";
const PI_CTRL_DOWN: &str = "\x1b[1;5B";
const PI_CTRL_HOME: &str = "\x1b[1;5H";
const PI_CTRL_END: &str = "\x1b[1;5F";

pub struct PiNavigator;

pub static PI: PiNavigator = PiNavigator;

/// One visible shaded user-message block extracted from a styled Pi screen (`capture-pane -p -e`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiPromptBlock {
    /// First row of the shaded block (typically the top padding row).
    pub start_row: usize,
    /// First row containing non-empty prompt text inside the shaded block.
    pub text_row: usize,
    /// Last row of the shaded block (inclusive).
    pub end_row: usize,
    /// Whitespace-free joined text of all text lines in the block.
    pub compact_text: String,
}

fn strip_scrollbar_tail(line: &str) -> &str {
    line.trim_end().trim_end_matches(['│', '┃']).trim_end()
}

fn update_sgr_bg(sgr_body: &str, active_bg: &mut Option<String>) {
    if sgr_body.is_empty() {
        *active_bg = None;
        return;
    }
    let mut parts = sgr_body.split(';').peekable();
    while let Some(tok) = parts.next() {
        let p: u32 = if tok.is_empty() {
            0
        } else {
            tok.parse().unwrap_or(u32::MAX)
        };
        match p {
            0 | 49 => *active_bg = None,
            40..=47 | 100..=107 => *active_bg = Some(p.to_string()),
            38 => {
                if let Some(&mode) = parts.peek() {
                    if mode == "5" {
                        let _ = parts.next();
                        let _ = parts.next();
                    } else if mode == "2" {
                        let _ = parts.next();
                        let _ = parts.next();
                        let _ = parts.next();
                        let _ = parts.next();
                    }
                }
            }
            48 => {
                if let Some(&mode) = parts.peek() {
                    if mode == "5" {
                        let _ = parts.next();
                        if let Some(n) = parts.next() {
                            *active_bg = Some(format!("5;{n}"));
                        }
                    } else if mode == "2" {
                        let _ = parts.next();
                        let r = parts.next().unwrap_or("0");
                        let g = parts.next().unwrap_or("0");
                        let b = parts.next().unwrap_or("0");
                        *active_bg = Some(format!("2;{r};{g};{b}"));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Extracts visible user-prompt blocks from a styled Pi screen (`capture-pane -p -e`).
pub fn extract_pi_prompt_blocks(styled_screen: &str) -> Vec<PiPromptBlock> {
    let styled_lines: Vec<&str> = styled_screen.lines().collect();
    let plain_owned: Vec<String> = styled_lines
        .iter()
        .map(|l| strip_ansi_sequences(l))
        .collect();
    let plain_refs: Vec<&str> = plain_owned.iter().map(String::as_str).collect();
    let cut = cut_above_bordered_composer(&plain_refs, false).unwrap_or(styled_lines.len());

    let mut active_bg: Option<String> = None;
    let mut row_bgs: Vec<(usize, Option<String>, String)> = Vec::with_capacity(cut);

    for (row, &styled_line) in styled_lines[..cut].iter().enumerate() {
        let bytes = styled_line.as_bytes();
        let mut i = 0usize;
        let mut col0_bg: Option<Option<String>> = None;

        while i < bytes.len() {
            if bytes[i] == 0x1b {
                if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    let start = i + 2;
                    let mut j = start;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'm' {
                        update_sgr_bg(&styled_line[start..j], &mut active_bg);
                    }
                    i = (j + 1).min(bytes.len());
                    continue;
                } else if i + 1 < bytes.len()
                    && matches!(bytes[i + 1], b']' | b'P' | b'X' | b'^' | b'_')
                {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                } else {
                    i += 2.min(bytes.len() - i);
                    continue;
                }
            }
            if col0_bg.is_none() {
                col0_bg = Some(active_bg.clone());
            }
            if let Some(ch) = styled_line[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let effective_bg = col0_bg.unwrap_or_else(|| active_bg.clone());
        let cleaned = strip_scrollbar_tail(&plain_owned[row]).to_string();
        row_bgs.push((row, effective_bg, cleaned));
    }

    let mut blocks = Vec::new();
    let mut idx = 0usize;
    while idx < row_bgs.len() {
        let Some(ref bg) = row_bgs[idx].1 else {
            idx += 1;
            continue;
        };
        let start_row = row_bgs[idx].0;
        let bg_key = bg.clone();
        let mut end_row = start_row;
        let mut first_text_row: Option<usize> = None;
        let mut text_parts: Vec<String> = Vec::new();

        while idx < row_bgs.len() && row_bgs[idx].1.as_deref() == Some(bg_key.as_str()) {
            let (r, _, ref cleaned) = row_bgs[idx];
            end_row = r;
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() && !trimmed.contains("Jump to latest message") {
                if first_text_row.is_none() {
                    first_text_row = Some(r);
                }
                text_parts.push(trimmed.to_string());
            }
            idx += 1;
        }

        if let Some(t_row) = first_text_row {
            let joined = text_parts.join(" ");
            let compact = compact_no_ws(strip_ellipsis_suffix(&joined));
            if !compact.is_empty() {
                blocks.push(PiPromptBlock {
                    start_row,
                    text_row: t_row,
                    end_row,
                    compact_text: compact,
                });
            }
        }
    }
    blocks
}

fn blocks_to_visible(frame: &ScreenFrame) -> Vec<VisiblePrompt> {
    let styled = frame.styled.as_deref().unwrap_or(&frame.plain);
    extract_pi_prompt_blocks(styled)
        .into_iter()
        .map(|b| VisiblePrompt {
            start_row: b.start_row,
            text_row: b.text_row,
            compact_text: b.compact_text,
            is_pinned_header: false,
        })
        .collect()
}

fn land_visible_block(
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    specs: &[PromptSpec],
    target_ord: usize,
    mut frame: ScreenFrame,
    bounds: OrdinalBounds,
    cancel: &AtomicBool,
) -> Result<PromptJumpResult, ScreenFrame> {
    let half = (PI.transcript_view(&frame.plain).lines().count() / 2).max(1);
    for _ in 0..(half * 2 + 12) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(PromptJumpResult::Failed("cancelled".into()));
        }
        let vis = blocks_to_visible(&frame);
        let lay = compute_layout(&vis, specs, target_ord as isize, bounds, false, false);
        let target_blk = lay
            .mapping
            .iter()
            .find_map(|(&start_row, &ord)| {
                (ord == target_ord)
                    .then(|| vis.iter().find(|p| p.start_row == start_row))
                    .flatten()
            })
            .or_else(|| {
                (req.total == 1)
                    .then(|| {
                        vis.iter()
                            .find(|p| matches_prompt_spec(&p.compact_text, &specs[target_ord]))
                    })
                    .flatten()
            });

        let Some(blk) = target_blk else {
            return Err(frame);
        };
        if blk.start_row <= 1 {
            return Ok(pane.capture_final(0));
        }

        let before_view = PI.transcript_view(&frame.plain);
        if blk.start_row > half + 1 {
            pane.send_key("NPage");
        } else {
            pane.send_bytes(SGR_WHEEL_DOWN);
        }
        let Ok(next) = pane.wait_settled(
            CaptureKind::Styled,
            Some(&before_view),
            Duration::from_millis(320),
            Duration::from_millis(12),
            cancel,
            |p| PI.transcript_view(p),
        ) else {
            return Ok(PromptJumpResult::Failed("cancelled".into()));
        };
        let moved = PI.transcript_view(&next.plain) != before_view;
        frame = next;
        if !moved {
            return Ok(pane.capture_final(0));
        }
    }
    Err(frame)
}

fn navigate_native_osc133(
    pane: &PaneSession<'_>,
    req: &PromptJumpRequest<'_>,
    query: &str,
    cancel: &AtomicBool,
) -> PromptJumpResult {
    let (Some(prompts), Some(target_ord)) = (req.prompt_texts, req.prompt_ordinal) else {
        return navigate_by_scroll(&PI, pane, req, query, cancel);
    };
    if target_ord >= prompts.len() {
        return PromptJumpResult::NotInTerminal;
    }

    let Some(mut frame) = pane.capture_frame(CaptureKind::Styled) else {
        return PromptJumpResult::Failed("capture_failed".into());
    };

    let specs = build_prompt_specs(prompts);
    let total_prompts = specs.len();

    // 1. Check if target prompt is already visibly proven on screen right now.
    let init_vis = blocks_to_visible(&frame);
    let init_lay = compute_layout(
        &init_vis,
        &specs,
        target_ord as isize,
        OrdinalBounds::default(),
        false,
        false,
    );
    if let Some(top) = init_vis.first().filter(|p| p.start_row <= 1) {
        let exact_mapped = init_lay.mapping.get(&top.start_row) == Some(&target_ord);
        let cached_match = pi_ord_cache()
            .lock()
            .ok()
            .and_then(|c| c.get(pane.tmux_name).cloned())
            .is_some_and(|(o, txt)| o == target_ord && txt == top.compact_text);
        let unique_match =
            req.total == 1 && matches_prompt_spec(&top.compact_text, &specs[target_ord]);
        if exact_mapped || cached_match || unique_match {
            return pane.capture_final(0);
        }
    }

    let deadline = Instant::now() + Duration::from_secs(9);
    let mut moved_any = false;
    let initial_view = PI.transcript_view(&frame.plain);

    // 2. Single-burst direct jump: if current top prompt ordinal is known, step
    //    directly by delta; otherwise combine `Ctrl+Home + N*Ctrl+Down` or
    //    `Ctrl+End + M*Ctrl+Up` in ONE write so Pi renders a single frame.
    let from_top = target_ord * 2 <= total_prompts;
    let mut cur_known_ord: Option<usize>;
    let mut bounds = OrdinalBounds::default();

    let init_top_ord = init_vis.first().filter(|p| p.start_row <= 1).and_then(|p| {
        init_lay.mapping.get(&p.start_row).copied().or_else(|| {
            pi_ord_cache()
                .lock()
                .ok()?
                .get(pane.tmux_name)
                .and_then(|(ord, txt)| {
                    (*txt == p.compact_text && *ord < total_prompts).then_some(*ord)
                })
        })
    });

    let prev_view = PI.transcript_view(&frame.plain);
    let mut burst_seq = String::new();
    let expected_ord_after_burst: Option<usize>;
    // Pi's Ctrl+Down/Ctrl+Up visits both user prompts and assistant turns (2 stops per turn).
    if let Some(cur_o) = init_top_ord {
        let rel_steps = cur_o.abs_diff(target_ord) * 2;
        let top_steps = 1 + target_ord * 2;
        let bot_steps = 1 + total_prompts.saturating_sub(target_ord) * 2;
        if rel_steps <= top_steps && rel_steps <= bot_steps {
            let step = if target_ord > cur_o {
                PI_CTRL_DOWN
            } else {
                PI_CTRL_UP
            };
            for _ in 0..rel_steps {
                burst_seq.push_str(step);
            }
            expected_ord_after_burst = Some(target_ord);
        } else if from_top {
            burst_seq.push_str(PI_CTRL_HOME);
            for _ in 0..(target_ord * 2) {
                burst_seq.push_str(PI_CTRL_DOWN);
            }
            expected_ord_after_burst = Some(target_ord);
        } else {
            burst_seq.push_str(PI_CTRL_END);
            for _ in 0..(total_prompts.saturating_sub(target_ord) * 2) {
                burst_seq.push_str(PI_CTRL_UP);
            }
            expected_ord_after_burst = Some(target_ord);
        }
    } else if from_top {
        burst_seq.push_str(PI_CTRL_HOME);
        for _ in 0..(target_ord * 2) {
            burst_seq.push_str(PI_CTRL_DOWN);
        }
        expected_ord_after_burst = Some(target_ord);
    } else {
        if frame.plain.contains("Jump to latest message")
            || init_lay.owner.is_some_and(|o| o < target_ord as isize)
        {
            burst_seq.push_str(PI_CTRL_END);
        }
        for _ in 0..(total_prompts.saturating_sub(target_ord) * 2) {
            burst_seq.push_str(PI_CTRL_UP);
        }
        expected_ord_after_burst = Some(target_ord);
    }

    if !burst_seq.is_empty() {
        pane.send_bytes(&burst_seq);
        // Fast path: return the instant the view changes AND target prompt is at row <= 1 (0ms quiet wait).
        let target_spec = &specs[target_ord];
        let mut arrived: Option<ScreenFrame> = None;
        let wait_deadline = Instant::now() + Duration::from_millis(450);
        let mut first_change: Option<Instant> = None;
        let mut last_view = prev_view.clone();
        while Instant::now() < wait_deadline {
            if cancel.load(Ordering::Relaxed) {
                return PromptJumpResult::Failed("cancelled".into());
            }
            if let Some(cur) = pane.capture_frame(CaptureKind::Styled) {
                let cur_view = PI.transcript_view(&cur.plain);
                if cur_view != prev_view {
                    let vis = blocks_to_visible(&cur);
                    if let Some(top) = vis.first().filter(|p| p.start_row <= 1) {
                        if expected_ord_after_burst == Some(target_ord)
                            && matches_prompt_spec(&top.compact_text, target_spec)
                        {
                            if let Ok(mut cache) = pi_ord_cache().lock() {
                                cache.insert(
                                    pane.tmux_name.to_string(),
                                    (target_ord, top.compact_text.clone()),
                                );
                            }
                            return pane.capture_final(0);
                        }
                    }
                    if cur_view != last_view {
                        last_view = cur_view;
                        first_change = Some(Instant::now());
                        arrived = Some(cur);
                    } else if first_change.is_some_and(|t| t.elapsed() >= Duration::from_millis(10))
                    {
                        arrived = Some(cur);
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        if let Some(next) = arrived {
            if PI.transcript_view(&next.plain) != initial_view {
                moved_any = true;
            }
            frame = next;
        }
    }

    // Verify landing immediately; if single-burst landed on target_ord, return right away!
    let post_vis = blocks_to_visible(&frame);
    let post_lay = compute_layout(
        &post_vis,
        &specs,
        expected_ord_after_burst.unwrap_or(target_ord) as isize,
        bounds,
        false,
        false,
    );
    if let Some(top) = post_vis.first().filter(|p| p.start_row <= 1) {
        let exact_mapped = post_lay.mapping.get(&top.start_row) == Some(&target_ord);
        let expected_match = expected_ord_after_burst == Some(target_ord)
            && matches_prompt_spec(&top.compact_text, &specs[target_ord]);
        let unique_match =
            req.total == 1 && matches_prompt_spec(&top.compact_text, &specs[target_ord]);
        if exact_mapped || expected_match || unique_match {
            if let Ok(mut cache) = pi_ord_cache().lock() {
                cache.insert(
                    pane.tmux_name.to_string(),
                    (target_ord, top.compact_text.clone()),
                );
            }
            return pane.capture_final(0);
        }
        cur_known_ord = post_lay.mapping.get(&top.start_row).copied();
    } else {
        cur_known_ord = None;
    }

    // 3. Step through Pi's native OSC 133;A boundaries (`Ctrl+Down` / `Ctrl+Up`).
    let mut dir: isize = if from_top { 1 } else { -1 };
    let mut stuck = 0usize;
    let mut prev_top_sig: Option<(usize, String)> = None;
    let mut ctrl_prompt_worked = false;

    for _ in 0..96 {
        if cancel.load(Ordering::Relaxed) {
            return PromptJumpResult::Failed("cancelled".into());
        }
        if Instant::now() >= deadline {
            if moved_any {
                pane.send_bytes(PI_CTRL_END);
            }
            return PromptJumpResult::Failed("timeout".into());
        }

        let vis = blocks_to_visible(&frame);
        let near = cur_known_ord
            .map(|o| o as isize)
            .unwrap_or(target_ord as isize);
        let lay = compute_layout(&vis, &specs, near, bounds, false, false);

        if let Some(top) = vis.first().filter(|p| p.start_row <= 1) {
            if let Some(&mapped_ord) = lay.mapping.get(&top.start_row) {
                cur_known_ord = Some(mapped_ord);
                if dir > 0 {
                    bounds.min = Some(mapped_ord as isize);
                } else {
                    bounds.max = Some(mapped_ord as isize);
                }
            } else {
                let sig = (top.start_row, top.compact_text.clone());
                if prev_top_sig.as_ref() != Some(&sig) {
                    if let Some(prev_o) = cur_known_ord {
                        let candidate = if dir > 0 {
                            (prev_o + 1).min(total_prompts.saturating_sub(1))
                        } else {
                            prev_o.saturating_sub(1)
                        };
                        if matches_prompt_spec(&top.compact_text, &specs[candidate]) {
                            cur_known_ord = Some(candidate);
                        }
                    }
                }
            }
            prev_top_sig = Some((top.start_row, top.compact_text.clone()));
        } else {
            prev_top_sig = None;
        }

        if let Some(top) = vis.first().filter(|p| p.start_row <= 1) {
            let exact_mapped = lay.mapping.get(&top.start_row) == Some(&target_ord);
            let tracked_match = cur_known_ord == Some(target_ord)
                && matches_prompt_spec(&top.compact_text, &specs[target_ord]);
            let unique_match =
                req.total == 1 && matches_prompt_spec(&top.compact_text, &specs[target_ord]);
            if exact_mapped || tracked_match || unique_match {
                if let Ok(mut cache) = pi_ord_cache().lock() {
                    cache.insert(
                        pane.tmux_name.to_string(),
                        (target_ord, top.compact_text.clone()),
                    );
                }
                return pane.capture_final(0);
            }
        }

        if lay.mapping.values().any(|&ord| ord == target_ord)
            || (req.total == 1
                && vis
                    .iter()
                    .any(|p| matches_prompt_spec(&p.compact_text, &specs[target_ord])))
        {
            match land_visible_block(pane, req, &specs, target_ord, frame, bounds, cancel) {
                Ok(res) => return res,
                Err(f) => {
                    frame = f;
                    continue;
                }
            }
        }

        let mut burst = 1usize;
        if let Some(o) = cur_known_ord {
            if o < target_ord {
                dir = 1;
                let dist = target_ord - o;
                if req.total == 1 && dist >= 3 {
                    burst = (dist - 1).min(8);
                }
            } else if o > target_ord {
                dir = -1;
                let dist = o - target_ord;
                if req.total == 1 && dist >= 3 {
                    burst = (dist - 1).min(8);
                }
            } else {
                dir = -1;
            }
        } else if let Some(own) = lay.owner {
            dir = if own < target_ord as isize { 1 } else { -1 };
        }

        let seq = if dir > 0 { PI_CTRL_DOWN } else { PI_CTRL_UP };
        let before_view = PI.transcript_view(&frame.plain);
        pane.send_bytes_burst(seq, burst);
        let wait = if burst > 1 {
            Duration::from_millis(550)
        } else {
            Duration::from_millis(280)
        };
        let Ok(next) = pane.wait_settled(
            CaptureKind::Styled,
            Some(&before_view),
            wait,
            Duration::from_millis(12),
            cancel,
            |p| PI.transcript_view(p),
        ) else {
            return PromptJumpResult::Failed("cancelled".into());
        };
        let moved = PI.transcript_view(&next.plain) != before_view;
        frame = next;

        if moved {
            moved_any = true;
            ctrl_prompt_worked = true;
            stuck = 0;
        } else {
            stuck += 1;
            if !ctrl_prompt_worked {
                return navigate_by_scroll(&PI, pane, req, query, cancel);
            }
            if stuck >= 2 {
                let cur_vis = blocks_to_visible(&frame);
                if dir < 0 {
                    if cur_vis
                        .iter()
                        .any(|p| matches_prompt_spec(&p.compact_text, &specs[target_ord]))
                        && (req.total == 1 || cur_known_ord == Some(target_ord))
                    {
                        return pane.capture_final(0);
                    }
                    if moved_any {
                        pane.send_bytes(PI_CTRL_END);
                    }
                    return PromptJumpResult::NotInTerminal;
                }
                let cur_lay =
                    compute_layout(&cur_vis, &specs, target_ord as isize, bounds, false, false);
                if cur_lay.mapping.values().any(|&ord| ord == target_ord)
                    || (req.total == 1
                        && cur_vis
                            .iter()
                            .any(|p| matches_prompt_spec(&p.compact_text, &specs[target_ord])))
                {
                    return pane.capture_final(0);
                }
                if cur_known_ord.is_none_or(|o| o > target_ord) {
                    dir = -1;
                    stuck = 0;
                    continue;
                }
                if moved_any {
                    pane.send_bytes(PI_CTRL_END);
                }
                return PromptJumpResult::NotInTerminal;
            }
        }
    }

    if moved_any {
        pane.send_bytes(PI_CTRL_END);
    }
    PromptJumpResult::NotInTerminal
}

impl ScrollAdapter for PiNavigator {
    fn capture_kind(&self) -> CaptureKind {
        CaptureKind::Styled
    }

    fn extract_prompts(&self, frame: &ScreenFrame) -> Vec<VisiblePrompt> {
        blocks_to_visible(frame)
    }

    fn supports_row0_pinned_header(&self) -> bool {
        false
    }

    fn is_landed_at_top(&self, _frame: &ScreenFrame, prompt: &VisiblePrompt) -> bool {
        prompt.start_row <= 1
    }

    fn restore_bottom(&self, pane: &PaneSession<'_>) {
        pane.send_bytes(PI_CTRL_END);
    }
}

impl RuntimeNavigator for PiNavigator {
    fn transcript_view(&self, plain_screen: &str) -> String {
        let lines: Vec<&str> = plain_screen.lines().collect();
        match cut_above_bordered_composer(&lines, false) {
            Some(idx) => lines[..idx].join("\n"),
            None => plain_screen.to_string(),
        }
    }

    fn at_conversation_top(&self, plain_screen: &str) -> bool {
        self.transcript_view(plain_screen).lines().take(6).any(|l| {
            let t = l.trim_start();
            t.starts_with("pi v") || t.contains("pi-coding-agent")
        })
    }

    fn extract_prompt_rows(&self, _plain_screen: &str) -> Vec<(usize, String)> {
        Vec::new()
    }

    fn jump(
        &self,
        pane: &PaneSession<'_>,
        req: &PromptJumpRequest<'_>,
        query: &str,
        cancel: &AtomicBool,
    ) -> PromptJumpResult {
        navigate_native_osc133(pane, req, query, cancel)
    }

    fn return_to_latest(&self, pane: &PaneSession<'_>, _cancel: &AtomicBool) {
        pane.send_bytes(PI_CTRL_END);
        thread::sleep(Duration::from_millis(80));
    }
}
