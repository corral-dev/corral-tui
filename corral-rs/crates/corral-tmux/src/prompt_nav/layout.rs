//! Unified monotonic ordinal layout engine shared by ALL fullscreen navigators
//! (Antigravity, Claude Code, Codex, and Pi).
//!
//! Zero runtime-name branches: callers pass normalized [`VisiblePrompt`] rows and
//! whether row 0 can hold a pinned prompt header.

use std::collections::HashMap;

use super::pane::{compact_no_ws, strip_ellipsis_suffix};

/// One visible user prompt extracted from the current transcript viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisiblePrompt {
    /// First row of the prompt block (top padding row for Pi, prompt row for marker runtimes).
    pub start_row: usize,
    /// First row containing non-empty prompt text.
    pub text_row: usize,
    /// Whitespace-free text (with trailing `…` / `...` stripped).
    pub compact_text: String,
    /// `true` when this row is a synthetic pinned header overlaid at row 0 rather than
    /// an inline transcript row.
    pub is_pinned_header: bool,
}

/// Precomputed compact representation of one session prompt for fast prefix/exact matching.
#[derive(Clone, Debug)]
pub struct PromptSpec {
    pub compact: String,
    pub first_line_compact: String,
}

pub fn build_prompt_specs(prompt_texts: &[String]) -> Vec<PromptSpec> {
    prompt_texts
        .iter()
        .map(|p| {
            let first_line = p
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(p.as_str());
            PromptSpec {
                compact: compact_no_ws(strip_ellipsis_suffix(p.trim_end())),
                first_line_compact: compact_no_ws(strip_ellipsis_suffix(first_line)),
            }
        })
        .collect()
}

pub fn matches_prompt_spec(cell: &str, spec: &PromptSpec) -> bool {
    if cell.is_empty() || spec.compact.is_empty() {
        return false;
    }
    let cell_chars = cell.chars().count();
    let want_chars = spec.compact.chars().count();
    cell == spec.compact
        || cell == spec.first_line_compact
        || (cell_chars >= 4 && spec.compact.starts_with(cell))
        || (want_chars >= 4 && cell.starts_with(&spec.compact))
        || (cell.starts_with('/') && cell.ends_with(&spec.compact))
}

/// Monotonic ordinal search bounds collected from earlier unambiguous screens.
/// Used to narrow identical repeated prompts (e.g. multiple `"继续"`).
#[derive(Clone, Copy, Debug, Default)]
pub struct OrdinalBounds {
    pub min: Option<isize>,
    pub max: Option<isize>,
}

/// Result of aligning visible viewport prompts against the session's ordered prompt list.
#[derive(Clone, Debug)]
pub struct ScreenLayout {
    /// Prompt ordinal owning the top of the viewport (`-1` when above prompt 0).
    pub owner: Option<isize>,
    /// Unambiguous `start_row -> prompt_ordinal` map (empty when multiple interpretations remain).
    pub mapping: HashMap<usize, usize>,
    /// All candidate owner ordinals consistent with the visible prompts after bound narrowing.
    pub options: Vec<isize>,
}

/// Aligns `visible` prompts against `specs` in strict monotonic transcript order.
///
/// - `supports_row0_pinned_header`: when `true`, a prompt at `start_row == 0` is interpreted as
///   the viewport owner `h` (either a pinned header or a top-aligned prompt) and prompts at
///   `start_row > 0` must match `h + 1, h + 2, ...`. When `false` (e.g. Pi), every visible
///   prompt is an inline row matching `v, v + 1, ...`, and `owner` is `v` if the first prompt
///   starts at row `<= 2` else `v - 1`.
pub fn compute_layout(
    visible: &[VisiblePrompt],
    specs: &[PromptSpec],
    near: isize,
    bounds: OrdinalBounds,
    at_top: bool,
    supports_row0_pinned_header: bool,
) -> ScreenLayout {
    if specs.is_empty() {
        return ScreenLayout {
            owner: at_top.then_some(-1),
            mapping: HashMap::new(),
            options: Vec::new(),
        };
    }

    let known: Vec<&VisiblePrompt> = visible
        .iter()
        .filter(|p| {
            specs
                .iter()
                .any(|sp| matches_prompt_spec(&p.compact_text, sp))
        })
        .collect();

    if known.is_empty() {
        return ScreenLayout {
            owner: at_top.then_some(-1),
            mapping: HashMap::new(),
            options: Vec::new(),
        };
    }

    if !supports_row0_pinned_header {
        let mut options: Vec<isize> = Vec::new();
        for v in 0..specs.len() {
            let all_match = known.iter().enumerate().all(|(k, p)| {
                v + k < specs.len() && matches_prompt_spec(&p.compact_text, &specs[v + k])
            });
            if all_match {
                options.push(v as isize);
            }
        }
        if options.is_empty() {
            return ScreenLayout {
                owner: at_top.then_some(-1),
                mapping: HashMap::new(),
                options,
            };
        }
        let effective = narrow_options(&options, bounds);
        let first_ord = nearest(&effective, near);
        let owner_ord = if known[0].start_row <= 2 {
            first_ord
        } else {
            first_ord - 1
        };
        let mut mapping = HashMap::new();
        if effective.len() == 1 {
            for (k, p) in known.iter().enumerate() {
                let ord = first_ord as usize + k;
                if ord < specs.len() {
                    mapping.insert(p.start_row, ord);
                }
            }
        }
        return ScreenLayout {
            owner: Some(owner_ord),
            mapping,
            options: effective,
        };
    }

    // Scroll-profile runtimes where row 0 may hold a pinned prompt header.
    let below: Vec<&VisiblePrompt> = known.iter().copied().filter(|p| p.start_row > 0).collect();
    let follows = |start: usize| -> bool {
        below.iter().enumerate().all(|(k, p)| {
            start + k < specs.len() && matches_prompt_spec(&p.compact_text, &specs[start + k])
        })
    };

    let row0_is_known = known.first().is_some_and(|p| p.start_row == 0);
    let mut options: Vec<isize> = Vec::new();
    if row0_is_known {
        let top_cell = &known[0].compact_text;
        for (h, spec) in specs.iter().enumerate() {
            if matches_prompt_spec(top_cell, spec) && follows(h + 1) {
                options.push(h as isize);
            }
        }
    }
    if options.is_empty() && !below.is_empty() {
        for v in 0..specs.len() {
            if follows(v) {
                options.push(v as isize - 1);
            }
        }
    }
    if options.is_empty() {
        return ScreenLayout {
            owner: at_top.then_some(-1),
            mapping: HashMap::new(),
            options,
        };
    }

    let effective = narrow_options(&options, bounds);
    let own = nearest(&effective, near);
    let mut mapping = HashMap::new();
    if effective.len() == 1 {
        for (k, p) in below.iter().enumerate() {
            let ord = own + 1 + k as isize;
            if ord >= 0 && (ord as usize) < specs.len() {
                mapping.insert(p.start_row, ord as usize);
            }
        }
        if row0_is_known && own >= 0 && (own as usize) < specs.len() {
            mapping.insert(0, own as usize);
        }
    }

    ScreenLayout {
        owner: Some(own),
        mapping,
        options: effective,
    }
}

fn narrow_options(options: &[isize], bounds: OrdinalBounds) -> Vec<isize> {
    let narrowed: Vec<isize> = options
        .iter()
        .copied()
        .filter(|&o| bounds.min.is_none_or(|lo| o >= lo) && bounds.max.is_none_or(|hi| o <= hi))
        .collect();
    if narrowed.is_empty() {
        options.to_vec()
    } else {
        narrowed
    }
}

fn nearest(options: &[isize], near: isize) -> isize {
    options
        .iter()
        .copied()
        .min_by_key(|&o| (o - near).abs())
        .unwrap_or(0)
}
