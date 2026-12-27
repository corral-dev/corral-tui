use super::*;

pub(super) fn format_hhmm(ts_epoch: f64) -> Option<String> {
    if ts_epoch <= 0.0 || !ts_epoch.is_finite() {
        return None;
    }
    let secs = ts_epoch as i64;
    let dt = Local.timestamp_opt(secs, 0).single()?;
    Some(dt.format("%H:%M").to_string())
}

pub(super) fn summarize_tool_group(tools: &[ToolCallItem], lang: UiLang) -> (String, bool) {
    let any_running = tools.iter().any(|t| t.status == "running");
    (lang.chat_tool_steps_label(tools.len()), any_running)
}

fn render_turn_fold_divider(
    label: &str,
    trailing_glyph: &str,
    pad_left: usize,
    col_w: usize,
    is_selected: bool,
    pal: &Palette,
) -> Line<'static> {
    let glyph_w = trailing_glyph.width();
    let max_label_w = col_w.saturating_sub(glyph_w + 3).max(1);
    let clipped = truncate_ellipsis(label, max_label_w);
    let chip_w = clipped.width() + glyph_w + 3;
    let rem = col_w.saturating_sub(chip_w);

    let chip_spans = if is_selected {
        let bg = pal.chat_capsule_active_bg;
        let pad_st = Style::default().fg(pal.primary).bg(bg);
        let lbl_st = Style::default()
            .fg(pal.primary)
            .bg(bg)
            .add_modifier(Modifier::BOLD);
        vec![
            Span::styled(" ".to_string(), pad_st),
            Span::styled(clipped, lbl_st),
            Span::styled(format!(" {trailing_glyph} "), pad_st),
        ]
    } else {
        vec![
            Span::raw(" ".to_string()),
            Span::styled(clipped, Style::default().fg(pal.muted)),
            Span::raw(" ".to_string()),
            Span::styled(trailing_glyph.to_string(), Style::default().fg(pal.dim)),
            Span::raw(" ".to_string()),
        ]
    };

    if rem >= 4 {
        let rule_total = rem - 2;
        let left_rule = rule_total / 2;
        let right_rule = rule_total - left_rule;
        let rule_style = Style::default().fg(pal.rule);
        let mut spans = Vec::with_capacity(chip_spans.len() + 5);
        spans.push(Span::raw(" ".repeat(pad_left)));
        spans.push(Span::styled("─".repeat(left_rule), rule_style));
        spans.push(Span::raw(" ".to_string()));
        spans.extend(chip_spans);
        spans.push(Span::raw(" ".to_string()));
        spans.push(Span::styled("─".repeat(right_rule), rule_style));
        Line::from(spans)
    } else {
        let mut spans = Vec::with_capacity(chip_spans.len() + 1);
        spans.push(Span::raw(" ".repeat(pad_left + rem / 2)));
        spans.extend(chip_spans);
        Line::from(spans)
    }
}

/// Computes the insertion slot in `messages` for an unconfirmed optimistic user
/// bubble.
///
/// - Mid-turn steering / queued sends (`sent_while_working`) and pre-baseline
///   sends stay pinned at the trailing end (`messages.len()`) until the runtime
///   actually consumes and persists them, so ongoing output from the active turn
///   never shoves the queued bubble up off-screen or splits the active turn.
/// - Idle sends stay anchored at `after_msg_count` (preserving their position
///   ahead of an early new-turn assistant reply), while still advancing past any
///   late-arriving persisted messages that share `anchor_turn_id`.
pub(super) fn optimistic_render_slot(
    opt: &crate::app::state::OptimisticChatMessage,
    messages: &[ConversationMessage],
) -> usize {
    if opt.sent_while_working || !opt.baseline_known {
        return messages.len();
    }
    let mut slot = opt.after_msg_count.min(messages.len());
    if let Some(anchor_tid) = opt.anchor_turn_id {
        while let Some(m) = messages.get(slot) {
            if m.role != "user" && m.turn_id == Some(anchor_tid) {
                slot += 1;
            } else {
                break;
            }
        }
    }
    slot
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_chat_lines(
    _session: &SessionItem,
    messages: &[ConversationMessage],
    optimistic: &[crate::app::state::OptimisticChatMessage],
    streaming_text: &str,
    width: usize,
    show_agent_activity: bool,
    auto_collapse_completed_turns: bool,
    expanded_turns: &std::collections::HashSet<usize>,
    selected_tool_group: Option<usize>,
    selected_turn_fold: Option<usize>,
    is_working: bool,
    is_tool_working: bool,
    pal: &Palette,
    lang: UiLang,
    mut img_ctx: Option<&mut MarkdownImageCtx<'_>>,
) -> (
    Vec<Line<'static>>,
    Vec<usize>,
    Vec<ChatToolGroup>,
    Vec<ChatTurnFold>,
) {
    let (pad_left, col_w) = if width >= 100 {
        let cw = 92usize;
        ((width - cw) / 2, cw)
    } else {
        let pad = usize::from(width >= 10);
        (pad, width.saturating_sub(pad * 2).max(12))
    };
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut anchors: Vec<usize> = Vec::new();
    let mut tool_groups: Vec<ChatToolGroup> = Vec::new();
    let mut turn_folds: Vec<ChatTurnFold> = Vec::new();

    let fg_style = Style::default().fg(pal.foreground);
    let muted_style = Style::default().fg(pal.muted);

    // Defensive render-time reconciliation & chronological anchoring (matching Apple's
    // `localAfterSeq`), so an already-persisted message can never render beside its
    // optimistic twin and an unconfirmed bubble never drops below a later assistant reply.
    let unconfirmed_opts: Vec<&crate::app::state::OptimisticChatMessage> = if optimistic.is_empty()
    {
        Vec::new()
    } else {
        let persisted_users: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.text.as_str())
            .collect();
        let pairs: Vec<(usize, &str)> = optimistic
            .iter()
            .map(|o| {
                let after = if o.baseline_known {
                    o.after_user_count
                } else {
                    0
                };
                (after, o.message.text.as_str())
            })
            .collect();
        corral_core::chat_projection::unconfirmed_optimistic_indices(&persisted_users, &pairs)
            .into_iter()
            .map(|i| &optimistic[i])
            .collect()
    };

    let total_msgs = messages.len() + unconfirmed_opts.len();
    if total_msgs == 0 && streaming_text.is_empty() {
        // The empty transcript is rendered as runtime Braille art anchored to
        // the actual viewport (never as scrollback lines) in render_single_pane.
        return (out, anchors, tool_groups, turn_folds);
    }

    let opt_slots: Vec<usize> = unconfirmed_opts
        .iter()
        .map(|opt| optimistic_render_slot(opt, messages))
        .collect();
    let mut ordered: Vec<&ConversationMessage> = Vec::with_capacity(total_msgs);
    for (slot, m) in messages.iter().enumerate() {
        for (opt, &target_slot) in unconfirmed_opts.iter().zip(opt_slots.iter()) {
            if target_slot == slot {
                ordered.push(&opt.message);
            }
        }
        ordered.push(m);
    }
    for (opt, &target_slot) in unconfirmed_opts.iter().zip(opt_slots.iter()) {
        if target_slot == messages.len() {
            ordered.push(&opt.message);
        }
    }

    out.push(Line::raw(""));
    let mut last_ts: Option<f64> = None;
    let mut pending_tools: Vec<ToolCallItem> = Vec::new();
    let mut previous_was_user_bubble = false;

    let flush_tools = |pending: &mut Vec<ToolCallItem>,
                       out: &mut Vec<Line<'static>>,
                       groups: &mut Vec<ChatToolGroup>,
                       is_trailing_active: bool| {
        if pending.is_empty() {
            return;
        }
        let tools = std::mem::take(pending);
        if !show_agent_activity {
            return;
        }
        let group_idx = groups.len();
        let line_idx = out.len();
        let (summary, any_run) = summarize_tool_group(&tools, lang);
        let show_spinner = is_tool_working && (any_run || is_trailing_active);
        let is_selected = selected_tool_group == Some(group_idx);
        let bg = if is_selected {
            pal.chat_capsule_active_bg
        } else {
            pal.chat_capsule_bg
        };
        let label_fg = if is_selected { pal.primary } else { pal.muted };
        let label_st = if is_selected {
            Style::default()
                .fg(label_fg)
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(label_fg).bg(bg)
        };
        let chevron_st = Style::default()
            .fg(if is_selected { pal.primary } else { pal.dim })
            .bg(bg);
        let pad_st = Style::default().fg(label_fg).bg(bg);
        let prefix = if show_spinner {
            Some((
                "⠋ ",
                Style::default()
                    .fg(if is_selected {
                        pal.primary
                    } else {
                        pal.success
                    })
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ))
        } else {
            None
        };
        let prefix_w = prefix.map(|(p, _)| p.width()).unwrap_or(0);
        let chevron_str = " ▸";
        let chevron_w = chevron_str.width();
        let max_summary_w = col_w.saturating_sub(2 + prefix_w + chevron_w);
        let mut pill_spans = vec![Span::raw(" ".repeat(pad_left))];
        let mut spinner_col = None;
        if max_summary_w == 0 {
            let fallback = truncate_ellipsis(&format!(" {summary} "), col_w);
            pill_spans.push(Span::styled(fallback, label_st));
        } else {
            let clipped_summary = truncate_ellipsis(&summary, max_summary_w);
            pill_spans.push(Span::styled(" ".to_string(), pad_st));
            if let Some((sym, sym_st)) = prefix {
                spinner_col = Some(pad_left + 1);
                pill_spans.push(Span::styled(sym.to_string(), sym_st));
            }
            pill_spans.push(Span::styled(clipped_summary, label_st));
            pill_spans.push(Span::styled(chevron_str.to_string(), chevron_st));
            pill_spans.push(Span::styled(" ".to_string(), pad_st));
        }
        out.push(Line::from(pill_spans));
        out.push(Line::raw(""));
        groups.push(ChatToolGroup {
            line_start: line_idx,
            line_end: line_idx,
            tools,
            spinner_col,
        });
    };

    let mut render_message = |m: &ConversationMessage,
                              suppress_ts: bool,
                              out: &mut Vec<Line<'static>>,
                              anchors: &mut Vec<usize>,
                              last_ts: &mut Option<f64>,
                              pending_tools: &mut Vec<ToolCallItem>,
                              tool_groups: &mut Vec<ChatToolGroup>,
                              previous_was_user_bubble: &mut bool| {
        // Subtle centered HH:MM divider on first timestamped message or >= 5 min gap
        if !suppress_ts {
            if let Some(ts) = m.ts_epoch.filter(|&v| v > 0.0) {
                let need_ts = match *last_ts {
                    None => true,
                    Some(prev) => (ts - prev).abs() >= 300.0,
                };
                if need_ts {
                    if let Some(hhmm) = format_hhmm(ts) {
                        flush_tools(pending_tools, out, tool_groups, false);
                        let lw = hhmm.width();
                        let left = pad_left + col_w.saturating_sub(lw) / 2;
                        out.push(Line::from(vec![
                            Span::raw(" ".repeat(left)),
                            Span::styled(hhmm, muted_style),
                        ]));
                        out.push(Line::raw(""));
                        *previous_was_user_bubble = false;
                    }
                }
                *last_ts = Some(ts);
            }
        }

        if m.role == "user" {
            let group_count = tool_groups.len();
            flush_tools(pending_tools, out, tool_groups, false);
            *previous_was_user_bubble &= tool_groups.len() == group_count;
            let normalized = corral_core::chat_projection::normalize_chat_line_endings(&m.text);
            let (images, body) =
                corral_core::chat_projection::strip_corral_attachment_paths(normalized.trim_end());
            let compact;
            let raw_text = if images.is_empty() {
                body.as_str()
            } else {
                compact = crate::app::state::image_labels(images.len()) + &body;
                compact.trim_end()
            };
            if raw_text.is_empty() {
                return;
            }
            if *previous_was_user_bubble {
                // The exposed halves of the previous lower cap and this upper cap
                // already produce a whole row of visual separation.
                out.pop();
            }
            if is_human_user_prompt(&m.role, &m.text) {
                anchors.push(out.len());
            }
            // Rounded, right-aligned bubble with half-cell vertical padding.
            let max_bubble_w = if col_w > 56 {
                (col_w * 72 / 100).max(24).min(col_w)
            } else {
                (col_w * 85 / 100).max(12).min(col_w)
            };
            let max_inner_w = max_bubble_w.saturating_sub(4).max(6);
            let mut wrapped_lines: Vec<String> = Vec::new();
            for raw_l in raw_text.lines() {
                if raw_l.is_empty() {
                    wrapped_lines.push(String::new());
                } else {
                    wrapped_lines.extend(wrap_text(raw_l, max_inner_w));
                }
            }
            if wrapped_lines.is_empty() {
                wrapped_lines.push(String::new());
            }
            let content_max_w = wrapped_lines.iter().map(|l| l.width()).max().unwrap_or(0);
            let bubble_w = (content_max_w + 4).min(max_bubble_w).max(6).min(col_w);
            let bubble_left = pad_left + col_w.saturating_sub(bubble_w);
            let lead_spaces = " ".repeat(bubble_left);
            let bubble_style = Style::default().fg(pal.chat_user_fg).bg(pal.chat_user_bg);
            let cap_style = Style::default().fg(pal.chat_user_bg).bg(pal.background);
            let edge_row = |left, fill: &str, right| {
                Line::from(vec![
                    Span::raw(lead_spaces.clone()),
                    Span::styled(left, cap_style),
                    Span::styled(fill.repeat(bubble_w.saturating_sub(2)), cap_style),
                    Span::styled(right, cap_style),
                ])
            };
            out.push(edge_row("▗", "▄", "▖"));
            // Padded message body rows (2-col left/right breathing room)
            for wl in wrapped_lines {
                let lw = wl.width();
                let right_pad = bubble_w.saturating_sub(2 + lw);
                let mut row_spans: Vec<Span<'static>> = vec![
                    Span::raw(lead_spaces.clone()),
                    Span::styled("  ".to_string(), bubble_style),
                ];
                row_spans.push(Span::styled(wl, bubble_style));
                if right_pad > 0 {
                    row_spans.push(Span::styled(" ".repeat(right_pad), bubble_style));
                }
                out.push(Line::from(row_spans));
            }
            out.push(edge_row("▝", "▀", "▘"));
            out.push(Line::raw(""));
            *previous_was_user_bubble = true;
        } else {
            let normalized_asst =
                corral_core::chat_projection::normalize_chat_line_endings(&m.text);
            let body = normalized_asst.trim();
            if !body.is_empty() {
                let group_count = tool_groups.len();
                flush_tools(pending_tools, out, tool_groups, false);
                *previous_was_user_bubble &= tool_groups.len() == group_count;
                let start = out.len();
                render_chat_markdown_into(
                    body,
                    pad_left,
                    col_w,
                    fg_style,
                    muted_style,
                    pal,
                    out,
                    img_ctx.as_deref_mut(),
                );
                if out.len() > start {
                    out.push(Line::raw(""));
                    *previous_was_user_bubble = false;
                }
            }
            // Emit text before this message's own tools (matching Apple's order).
            if !m.tools.is_empty() {
                pending_tools.extend(m.tools.iter().cloned());
            }
        }
    };

    // Partition `ordered` messages into turns (new turn on human `user` or `turn_id` change).
    let mut turn_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_tid: Option<usize> = None;
    for (i, m) in ordered.iter().enumerate() {
        let starts_new = if i == 0 {
            false
        } else if m.role == "user" {
            true
        } else {
            matches!((cur_tid, m.turn_id), (Some(prev), Some(next)) if prev != next)
        };
        if starts_new {
            turn_ranges.push((cur_start, i));
            cur_start = i;
            cur_tid = m.turn_id;
        } else if cur_tid.is_none() {
            cur_tid = m.turn_id;
        }
    }
    if cur_start < ordered.len() {
        turn_ranges.push((cur_start, ordered.len()));
    }

    let last_turn_idx = turn_ranges.len().saturating_sub(1);
    let stream_body = streaming_text.trim();
    let last_persisted_asst = if unconfirmed_opts.is_empty() {
        crate::app::chat_stream::current_reply(messages)
    } else {
        None
    };
    let stream_is_dup = !stream_body.is_empty()
        && last_persisted_asst
            .is_some_and(|la| crate::app::chat_stream::is_already_persisted(stream_body, la));
    let has_trailing_stream = !stream_body.is_empty() && !stream_is_dup;
    for (t_idx, (t_start, t_end)) in turn_ranges.into_iter().enumerate() {
        let slice = &ordered[t_start..t_end];
        let is_trailing_turn = t_idx == last_turn_idx;
        let has_running_tool = slice
            .iter()
            .any(|m| m.tools.iter().any(|t| t.status == "running"));
        let allow_fold = auto_collapse_completed_turns
            && !has_running_tool
            && (!is_trailing_turn || stream_body.is_empty());

        let final_pos = if allow_fold {
            slice.iter().rposition(|m| {
                m.role == "assistant"
                    && match m.phase.as_deref() {
                        Some("final") => true,
                        Some("final_inferred") => !is_working,
                        _ => false,
                    }
            })
        } else {
            None
        };

        if let Some(fpos) = final_pos {
            let leading_users = slice[..fpos]
                .iter()
                .take_while(|m| m.role == "user")
                .count();
            let proc_slice = &slice[leading_users..fpos];
            let msg_count = proc_slice
                .iter()
                .filter(|m| m.role == "assistant" && !m.text.trim().is_empty())
                .count();
            let tool_count = if show_agent_activity {
                proc_slice.iter().map(|m| m.tools.len()).sum()
            } else {
                0
            };

            if msg_count > 0 || tool_count > 0 {
                // Render leading user message(s) normally first.
                for um in &slice[..leading_users] {
                    render_message(
                        um,
                        false,
                        &mut out,
                        &mut anchors,
                        &mut last_ts,
                        &mut pending_tools,
                        &mut tool_groups,
                        &mut previous_was_user_bubble,
                    );
                }
                flush_tools(&mut pending_tools, &mut out, &mut tool_groups, false);

                // Emit time separator before the fold header when needed.
                if let Some(ts) = proc_slice
                    .iter()
                    .find_map(|m| m.ts_epoch.filter(|&v| v > 0.0))
                {
                    let need_ts = match last_ts {
                        None => true,
                        Some(prev) => (ts - prev).abs() >= 300.0,
                    };
                    if need_ts {
                        if let Some(hhmm) = format_hhmm(ts) {
                            let lw = hhmm.width();
                            let left = pad_left + col_w.saturating_sub(lw) / 2;
                            out.push(Line::from(vec![
                                Span::raw(" ".repeat(left)),
                                Span::styled(hhmm, muted_style),
                            ]));
                            out.push(Line::raw(""));
                        }
                    }
                    last_ts = Some(ts);
                }

                let final_msg = slice[fpos];
                let turn_key = final_msg.turn_id.unwrap_or(t_idx + 1);
                let expanded = expanded_turns.contains(&turn_key);
                let fold_idx = turn_folds.len();
                let line_idx = out.len();
                let is_selected = selected_turn_fold == Some(fold_idx);
                let glyph = if expanded { "▾" } else { "▸" };
                let label_text = lang.chat_turn_fold_label(final_msg.turn_duration_s);
                out.push(render_turn_fold_divider(
                    &label_text,
                    glyph,
                    pad_left,
                    col_w,
                    is_selected,
                    pal,
                ));
                out.push(Line::raw(""));
                turn_folds.push(ChatTurnFold {
                    turn_key,
                    line_start: line_idx,
                    expanded,
                    is_bottom: false,
                });
                previous_was_user_bubble = false;

                if expanded {
                    for pm in proc_slice {
                        render_message(
                            pm,
                            true,
                            &mut out,
                            &mut anchors,
                            &mut last_ts,
                            &mut pending_tools,
                            &mut tool_groups,
                            &mut previous_was_user_bubble,
                        );
                    }
                    flush_tools(&mut pending_tools, &mut out, &mut tool_groups, false);
                    let collapse_fold_idx = turn_folds.len();
                    let collapse_line_idx = out.len();
                    let is_collapse_selected = selected_turn_fold == Some(collapse_fold_idx);
                    out.push(render_turn_fold_divider(
                        lang.chat_turn_fold_collapse_label(),
                        "▴",
                        pad_left,
                        col_w,
                        is_collapse_selected,
                        pal,
                    ));
                    out.push(Line::raw(""));
                    turn_folds.push(ChatTurnFold {
                        turn_key,
                        line_start: collapse_line_idx,
                        expanded: true,
                        is_bottom: true,
                    });
                }

                // Render final message (and any post-final items) normally.
                for rm in &slice[fpos..] {
                    render_message(
                        rm,
                        false,
                        &mut out,
                        &mut anchors,
                        &mut last_ts,
                        &mut pending_tools,
                        &mut tool_groups,
                        &mut previous_was_user_bubble,
                    );
                }
                flush_tools(
                    &mut pending_tools,
                    &mut out,
                    &mut tool_groups,
                    is_trailing_turn && !has_trailing_stream,
                );
                continue;
            }
        }

        for m in slice {
            render_message(
                m,
                false,
                &mut out,
                &mut anchors,
                &mut last_ts,
                &mut pending_tools,
                &mut tool_groups,
                &mut previous_was_user_bubble,
            );
        }
        flush_tools(
            &mut pending_tools,
            &mut out,
            &mut tool_groups,
            is_trailing_turn && !has_trailing_stream,
        );
    }

    if has_trailing_stream {
        let stabilized = crate::app::chat_stream::stabilize_streaming_markdown(stream_body);
        let before_len = out.len();
        render_chat_markdown_into(
            &stabilized,
            pad_left,
            col_w,
            fg_style,
            muted_style,
            pal,
            &mut out,
            img_ctx,
        );
        if out.len() > before_len {
            if let Some(last_line) = out.last_mut() {
                last_line
                    .spans
                    .push(Span::styled(" ▍", Style::default().fg(pal.primary)));
            }
            out.push(Line::raw(""));
        }
    }
    (out, anchors, tool_groups, turn_folds)
}

pub(super) fn parse_inline_md_spans(
    line: &str,
    base_style: Style,
    pal: &Palette,
) -> Vec<Span<'static>> {
    if line.is_empty() {
        return Vec::new();
    }
    if !line.bytes().any(|b| matches!(b, b'`' | b'*' | b'_')) {
        return vec![Span::styled(line.to_string(), base_style)];
    }
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut buf = String::new();
    while i < n {
        if chars[i] == '`' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '`') {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let code: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                spans.push(Span::styled(
                    code,
                    Style::default().fg(pal.primary).bg(pal.surface),
                ));
                i += end_rel + 2;
                continue;
            }
        }
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end_rel) = chars[i + 2..].windows(2).position(|w| w == ['*', '*']) {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let bold_txt: String = chars[i + 2..i + 2 + end_rel].iter().collect();
                spans.push(Span::styled(
                    bold_txt,
                    base_style.add_modifier(Modifier::BOLD),
                ));
                i += end_rel + 4;
                continue;
            }
        }
        if chars[i] == '*' && (i + 1 < n && chars[i + 1] != ' ') {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '*') {
                if end_rel > 0 && chars[i + end_rel] != ' ' {
                    if !buf.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                    }
                    let italic_txt: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                    spans.push(Span::styled(
                        italic_txt,
                        base_style.add_modifier(Modifier::ITALIC),
                    ));
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        let prev_is_word = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        if chars[i] == '_'
            && !prev_is_word
            && (i + 1 < n && chars[i + 1] != ' ' && chars[i + 1] != '_')
        {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '_') {
                let after = i + 2 + end_rel;
                let next_is_word = after < n && chars[after].is_alphanumeric();
                if end_rel > 0 && !next_is_word && chars[i + end_rel] != ' ' {
                    if !buf.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                    }
                    let italic_txt: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                    spans.push(Span::styled(
                        italic_txt,
                        base_style.add_modifier(Modifier::ITALIC),
                    ));
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, base_style));
    }
    spans
}

#[derive(Clone, Copy)]
pub(super) struct MarkdownStyles<'a> {
    pub(super) fg: Style,
    pub(super) muted: Style,
    pub(super) pal: &'a Palette,
}

pub(super) struct MarkdownImageCtx<'a> {
    pub session_key: &'a str,
    pub session_cwd: &'a str,
    pub cache: &'a mut chat_image::ChatImageCache,
    pub blocks: &'a mut Vec<ChatImageBlock>,
    pub allow_enqueue: bool,
    pub lang: UiLang,
}

fn emit_markdown_image_ref(
    img_ref: &chat_image::MarkdownImageRef,
    pad_left: usize,
    body_w: usize,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
    img_ctx: &mut Option<&mut MarkdownImageCtx<'_>>,
) {
    let indent = " ".repeat(pad_left);
    let label = img_ref.display_name();
    let emit_placeholder = |out: &mut Vec<Line<'static>>| {
        let txt = truncate_ellipsis(&format!("▪ {label}"), body_w.max(4));
        out.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(txt, muted_style),
        ]));
    };

    if img_ref.is_remote {
        emit_placeholder(out);
        return;
    }
    let Some(ctx) = img_ctx.as_deref_mut() else {
        emit_placeholder(out);
        return;
    };
    if ctx.cache.tier == chat_image::ImageSymbolTier::Off || body_w < chat_image::MIN_IMAGE_COLS {
        emit_placeholder(out);
        return;
    }

    let bg_rgb = chat_image::color_to_rgb(
        pal.background,
        if pal.is_dark {
            [25, 27, 31]
        } else {
            [248, 249, 250]
        },
    );
    let cols = body_w.clamp(chat_image::MIN_IMAGE_COLS, chat_image::MAX_IMAGE_COLS);
    let key = chat_image::ChatImageCacheKey {
        session_key: ctx.session_key.to_string(),
        raw_ref: img_ref.raw_ref.clone(),
        cols,
        max_rows: chat_image::MAX_IMAGE_ROWS,
        tier: ctx.cache.tier,
        bg_rgb,
        truecolor: ctx.cache.truecolor,
    };

    match ctx
        .cache
        .lookup_or_enqueue(key, ctx.session_cwd, ctx.allow_enqueue)
    {
        chat_image::ChatImageLookup::Ready(rendered) => {
            let line_start = out.len();
            for row in &rendered.lines {
                let mut spans = Vec::with_capacity(row.spans.len() + 1);
                if pad_left > 0 {
                    spans.push(Span::raw(indent.clone()));
                }
                spans.extend(row.spans.iter().cloned());
                out.push(Line::from(spans));
            }
            let line_end = out.len().saturating_sub(1);
            let caption_line = out.len();
            let row_w = rendered.cols.max(36).min(body_w);
            let compact = row_w < 46;
            let full_chip = format!(" ⤢ {} ", ctx.lang.chat_image_fullscreen_btn(compact));
            let open_chip = rendered
                .open_path
                .is_some()
                .then(|| format!(" ↗ {} ", ctx.lang.chat_image_open_system_btn(compact)));
            let full_chip_w = full_chip.width();
            let open_chip_w = open_chip.as_ref().map_or(0, |s| s.width());
            let chips_w = full_chip_w
                + if open_chip.is_some() {
                    1 + open_chip_w
                } else {
                    0
                };
            let max_name_w = row_w.saturating_sub(2 + chips_w + 2).max(4);
            let clipped_name = truncate_ellipsis(&label, max_name_w);
            let left_text = format!("▸ {clipped_name}");
            let left_w = left_text.width();
            let gap_w = row_w.saturating_sub(left_w + chips_w).max(2);
            let mut cap_spans = vec![
                Span::raw(indent.clone()),
                Span::styled(left_text, muted_style),
                Span::raw(" ".repeat(gap_w)),
                Span::styled(full_chip, Style::default().fg(pal.soft).bg(pal.surface)),
            ];
            let mut system_open_col_range = None;
            if let Some(chip2) = open_chip {
                cap_spans.push(Span::raw(" "));
                let start_col = pad_left + left_w + gap_w + full_chip_w + 1;
                let end_col = start_col + open_chip_w;
                cap_spans.push(Span::styled(
                    chip2,
                    Style::default().fg(pal.muted).bg(pal.chat_capsule_bg),
                ));
                system_open_col_range = Some((start_col, end_col));
            }
            out.push(Line::from(cap_spans));
            ctx.blocks.push(ChatImageBlock {
                line_start,
                line_end,
                caption_line,
                system_open_col_range,
                target: chat_image::ChatImageViewerTarget {
                    session_key: ctx.session_key.to_string(),
                    session_cwd: ctx.session_cwd.to_string(),
                    raw_ref: img_ref.raw_ref.clone(),
                    display_name: label,
                    open_path: rendered.open_path.clone(),
                },
            });
        }
        chat_image::ChatImageLookup::Pending | chat_image::ChatImageLookup::Failed => {
            emit_placeholder(out);
        }
    }
}

// Blank Markdown formatting at visual block boundaries must not stack with the
// chat separator; internal paragraph gaps and painted code rows are preserved.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_chat_markdown_into(
    text: &str,
    pad_left: usize,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
    img_ctx: Option<&mut MarkdownImageCtx<'_>>,
) {
    let start = out.len();
    render_markdown_into(
        text,
        pad_left,
        body_w,
        MarkdownStyles {
            fg: fg_style,
            muted: muted_style,
            pal,
        },
        out,
        img_ctx,
    );
    let unpainted = |line: &Line<'_>| {
        line.style.bg.is_none()
            && line
                .spans
                .iter()
                .all(|span| span.style.bg.is_none() && span.content.trim().is_empty())
    };
    while out.len() > start && out.last().is_some_and(unpainted) {
        out.pop();
    }
    let leading = out[start..]
        .iter()
        .take_while(|line| unpainted(line))
        .count();
    out.drain(start..start + leading);
}

pub(super) fn render_markdown_into(
    text: &str,
    pad_left: usize,
    body_w: usize,
    styles: MarkdownStyles<'_>,
    out: &mut Vec<Line<'static>>,
    mut img_ctx: Option<&mut MarkdownImageCtx<'_>>,
) {
    let MarkdownStyles {
        fg: fg_style,
        muted: muted_style,
        pal,
    } = styles;
    let mut images_emitted = 0usize;
    let mut in_code_fence = false;
    let code_bar_style = Style::default().fg(pal.line).bg(pal.chat_code_bg);
    let code_style = Style::default().fg(pal.foreground).bg(pal.chat_code_bg);
    let code_hdr_style = Style::default().fg(pal.muted).bg(pal.chat_code_bg);
    let rule_style = Style::default().fg(pal.rule);
    let quote_rail_style = Style::default().fg(pal.line);
    let indent = " ".repeat(pad_left);

    let raw_lines: Vec<&str> = text.lines().collect();
    let mut line_idx = 0usize;
    while line_idx < raw_lines.len() {
        let raw_line = raw_lines[line_idx];
        line_idx += 1;
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_fence {
                in_code_fence = true;
                let lang = rest.trim();
                if !lang.is_empty() {
                    let hdr = format!(" {} ", truncate_ellipsis(lang, body_w.saturating_sub(3)));
                    let fill = body_w.saturating_sub(1 + hdr.width());
                    out.push(Line::from(vec![
                        Span::raw(indent.clone()),
                        Span::styled("│", code_bar_style),
                        Span::styled(format!("{hdr}{}", " ".repeat(fill)), code_hdr_style),
                    ]));
                }
            } else {
                in_code_fence = false;
            }
            continue;
        }
        if in_code_fence {
            let inner_w = body_w.saturating_sub(3).max(12);
            for wrapped in wrap_text(raw_line, inner_w) {
                let lw = wrapped.width();
                let fill = body_w.saturating_sub(2 + lw);
                out.push(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("│", code_bar_style),
                    Span::styled(format!(" {wrapped}{}", " ".repeat(fill)), code_style),
                ]));
            }
            continue;
        }
        // GFM Markdown table block: header row + `| --- |` delimiter row + body rows
        if line_idx < raw_lines.len() {
            if let Some(aligns) = parse_md_table_delimiter(raw_lines[line_idx]) {
                if let Some(header_cells) = parse_md_table_row(raw_line) {
                    if !header_cells.is_empty() && !aligns.is_empty() {
                        line_idx += 1; // consume delimiter row
                        let mut body_rows: Vec<Vec<String>> = Vec::new();
                        while line_idx < raw_lines.len() {
                            let candidate = raw_lines[line_idx];
                            let ct = candidate.trim();
                            if ct.is_empty()
                                || ct.starts_with("```")
                                || ct.starts_with('#')
                                || ct == "---"
                                || ct == "***"
                                || ct == "___"
                                || !ct.contains('|')
                            {
                                break;
                            }
                            if let Some(row_cells) = parse_md_table_row(candidate) {
                                body_rows.push(row_cells);
                                line_idx += 1;
                            } else {
                                break;
                            }
                        }
                        render_md_table_into(
                            &header_cells,
                            &aligns,
                            &body_rows,
                            &indent,
                            body_w,
                            fg_style,
                            muted_style,
                            pal,
                            out,
                        );
                        continue;
                    }
                }
            }
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push(Line::from(vec![
                Span::raw(indent.clone()),
                Span::styled("─".repeat(body_w.min(48)), rule_style),
            ]));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            let h_style = Style::default()
                .fg(pal.primary)
                .add_modifier(Modifier::BOLD);
            for wrapped_spans in
                wrap_styled_spans(parse_inline_md_spans(rest, h_style, pal), body_w)
            {
                let mut spans = vec![Span::raw(indent.clone())];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let q_style = muted_style.add_modifier(Modifier::ITALIC);
            for wrapped_spans in wrap_styled_spans(
                parse_inline_md_spans(rest, q_style, pal),
                body_w.saturating_sub(2).max(12),
            ) {
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled("│ ".to_string(), quote_rail_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some((num_prefix, rest)) = split_ordered_list_item(trimmed) {
            let lead = format!("{num_prefix}. ");
            let cont = " ".repeat(lead.width());
            let item_w = body_w.saturating_sub(lead.width()).max(12);
            for (li, wrapped_spans) in
                wrap_styled_spans(parse_inline_md_spans(rest, fg_style, pal), item_w)
                    .into_iter()
                    .enumerate()
            {
                let prefix = if li == 0 {
                    lead.as_str()
                } else {
                    cont.as_str()
                };
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled(prefix.to_string(), muted_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            for (li, wrapped_spans) in wrap_styled_spans(
                parse_inline_md_spans(rest, fg_style, pal),
                body_w.saturating_sub(2).max(12),
            )
            .into_iter()
            .enumerate()
            {
                let prefix = if li == 0 { "• " } else { "  " };
                let mut spans = vec![
                    Span::raw(indent.clone()),
                    Span::styled(prefix.to_string(), muted_style),
                ];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if raw_line.contains("![") {
            let segs = chat_image::parse_markdown_image_segments(raw_line);
            let has_image = segs
                .iter()
                .any(|s| matches!(s, chat_image::LineSegment::Image(_)));
            if has_image {
                let mut prose = String::new();
                let mut imgs = Vec::new();
                for seg in segs {
                    match seg {
                        chat_image::LineSegment::Text(t) => prose.push_str(&t),
                        chat_image::LineSegment::Image(ir) => {
                            if images_emitted < chat_image::MAX_IMAGES_PER_MESSAGE {
                                images_emitted += 1;
                                imgs.push(ir);
                            }
                        }
                    }
                }
                let prose_trim = prose.trim();
                if !prose_trim.is_empty() {
                    for wrapped_spans in
                        wrap_styled_spans(parse_inline_md_spans(prose_trim, fg_style, pal), body_w)
                    {
                        let mut spans = vec![Span::raw(indent.clone())];
                        spans.extend(wrapped_spans);
                        out.push(Line::from(spans));
                    }
                }
                for ir in &imgs {
                    emit_markdown_image_ref(
                        ir,
                        pad_left,
                        body_w,
                        muted_style,
                        pal,
                        out,
                        &mut img_ctx,
                    );
                }
                continue;
            }
        }
        for br_seg in split_html_br_segments(raw_line) {
            if br_seg.is_empty() {
                out.push(Line::raw(""));
                continue;
            }
            for wrapped_spans in
                wrap_styled_spans(parse_inline_md_spans(&br_seg, fg_style, pal), body_w)
            {
                let mut spans = vec![Span::raw(indent.clone())];
                spans.extend(wrapped_spans);
                out.push(Line::from(spans));
            }
        }
    }
}

/// Splits a Markdown line or table cell on inline HTML `<br>`, `<br/>`, `<br />`
/// tags (case-insensitive) while preserving inline `` `...` `` code spans and
/// backslash-escaped `\<br>`.
pub(super) fn split_html_br_segments(input: &str) -> Vec<String> {
    if !input.contains('<') {
        return vec![input.to_string()];
    }
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut segments: Vec<String> = Vec::new();
    let mut cur = String::with_capacity(n);
    let mut i = 0usize;
    let mut saw_br = false;

    while i < n {
        // Backslash escape of `<` (e.g. `\<br>`): drop backslash and keep `<` literal.
        if bytes[i] == b'\\' && i + 1 < n && bytes[i + 1] == b'<' {
            cur.push('<');
            i += 2;
            continue;
        }
        // Inline code span: copy verbatim until matching backtick run.
        if bytes[i] == b'`' {
            let mut run_end = i;
            while run_end < n && bytes[run_end] == b'`' {
                run_end += 1;
            }
            let tick_count = run_end - i;
            let mut j = run_end;
            let mut close_end = None;
            while j < n {
                if bytes[j] == b'`' {
                    let mut end = j;
                    while end < n && bytes[end] == b'`' {
                        end += 1;
                    }
                    if end - j == tick_count {
                        close_end = Some(end);
                        break;
                    }
                    j = end;
                } else {
                    j += 1;
                }
            }
            let stop = close_end.unwrap_or(run_end);
            cur.push_str(&input[i..stop]);
            i = stop;
            continue;
        }
        // Match `<br>`, `<br/>`, `<br />` (case-insensitive).
        if bytes[i] == b'<' && i + 3 < n {
            let b = bytes[i + 1];
            let r = bytes[i + 2];
            if (b == b'b' || b == b'B') && (r == b'r' || r == b'R') {
                let mut j = i + 3;
                while j < n && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if j < n && bytes[j] == b'/' {
                    j += 1;
                    while j < n && (bytes[j] == b' ' || bytes[j] == b'\t') {
                        j += 1;
                    }
                }
                if j < n && bytes[j] == b'>' {
                    while cur.ends_with(' ') || cur.ends_with('\t') {
                        cur.pop();
                    }
                    segments.push(std::mem::take(&mut cur));
                    saw_br = true;
                    i = j + 1;
                    while i < n && (bytes[i] == b' ' || bytes[i] == b'\t') {
                        i += 1;
                    }
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
    }

    if !saw_br {
        return vec![input.to_string()];
    }
    segments.push(cur);
    segments
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MdTableAlign {
    Left,
    Center,
    Right,
}

pub(super) fn parse_md_table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = if inner.ends_with('|') && !inner.ends_with(r"\|") {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    if cells.len() < 2 && !trimmed.starts_with('|') {
        return None;
    }
    Some(cells)
}

pub(super) fn parse_md_table_delimiter(line: &str) -> Option<Vec<MdTableAlign>> {
    let cells = parse_md_table_row(line)?;
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let t = cell.trim();
        if t.is_empty() || !t.contains('-') {
            return None;
        }
        if !t.chars().all(|c| c == '-' || c == ':' || c == ' ') {
            return None;
        }
        let left = t.starts_with(':');
        let right = t.ends_with(':');
        let align = match (left, right) {
            (true, true) => MdTableAlign::Center,
            (false, true) => MdTableAlign::Right,
            _ => MdTableAlign::Left,
        };
        aligns.push(align);
    }
    Some(aligns)
}

pub(super) fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

pub(super) fn pad_aligned_spans(
    mut spans: Vec<Span<'static>>,
    col_w: usize,
    align: MdTableAlign,
    pad_style: Style,
) -> Vec<Span<'static>> {
    let w = spans_display_width(&spans);
    let slack = col_w.saturating_sub(w);
    if slack == 0 {
        return spans;
    }
    match align {
        MdTableAlign::Left => {
            spans.push(Span::styled(" ".repeat(slack), pad_style));
            spans
        }
        MdTableAlign::Right => {
            let mut out = Vec::with_capacity(spans.len() + 1);
            out.push(Span::styled(" ".repeat(slack), pad_style));
            out.extend(spans);
            out
        }
        MdTableAlign::Center => {
            let left = slack / 2;
            let right = slack - left;
            let mut out = Vec::with_capacity(spans.len() + 2);
            if left > 0 {
                out.push(Span::styled(" ".repeat(left), pad_style));
            }
            out.extend(spans);
            if right > 0 {
                out.push(Span::styled(" ".repeat(right), pad_style));
            }
            out
        }
    }
}

pub(super) fn table_cell(row: &[String], c: usize) -> &str {
    row.get(c).map(String::as_str).unwrap_or("")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_md_table_into(
    header: &[String],
    aligns: &[MdTableAlign],
    rows: &[Vec<String>],
    indent: &str,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let ncols = header.len().max(aligns.len());
    if ncols == 0 {
        return;
    }
    let header_style = fg_style.add_modifier(Modifier::BOLD);
    let col_align = |c: usize| aligns.get(c).copied().unwrap_or(MdTableAlign::Left);

    // Measure rendered inline-Markdown display widths (splitting `<br>` into lines
    // and excluding raw `**`/` markers).
    let mut natural_w = vec![3usize; ncols];
    for (c, nw) in natural_w.iter_mut().enumerate() {
        for seg in split_html_br_segments(table_cell(header, c)) {
            let hw = spans_display_width(&parse_inline_md_spans(&seg, header_style, pal));
            *nw = (*nw).max(hw);
        }
        for row in rows {
            for seg in split_html_br_segments(table_cell(row, c)) {
                let cw = spans_display_width(&parse_inline_md_spans(&seg, fg_style, pal));
                *nw = (*nw).max(cw);
            }
        }
    }

    // Box geometry: `╭─…─┬─…─╮` uses 3 * ncols + 1 border/padding columns.
    let overhead = 3 * ncols + 1;
    let min_col_w: Vec<usize> = natural_w
        .iter()
        .map(|&nw| nw.clamp(10, 14).min(nw.max(3)))
        .collect();
    let min_total_w = overhead + min_col_w.iter().sum::<usize>();

    // Automatic narrow-screen / wide-table fallback: structured vertical key-value list
    if ncols > 6 || min_total_w > body_w || body_w < 24 {
        render_md_table_as_list(
            header,
            rows,
            ncols,
            indent,
            body_w,
            fg_style,
            muted_style,
            pal,
            out,
        );
        return;
    }

    let avail = body_w.saturating_sub(overhead);
    let natural_sum: usize = natural_w.iter().sum();
    let col_widths: Vec<usize> = if natural_sum <= avail {
        natural_w.clone()
    } else {
        let mut widths = min_col_w.clone();
        let mut rem = avail.saturating_sub(widths.iter().sum::<usize>());
        let excess: Vec<usize> = (0..ncols)
            .map(|c| natural_w[c].saturating_sub(widths[c]))
            .collect();
        let excess_sum: usize = excess.iter().sum();
        if rem > 0 && excess_sum > 0 {
            for c in 0..ncols {
                let share = (rem * excess[c] / excess_sum).min(excess[c]);
                widths[c] += share;
            }
            let used: usize = widths.iter().sum();
            rem = avail.saturating_sub(used);
            // Distribute rounding remainder to columns still narrower than natural width
            let mut progress = true;
            while rem > 0 && progress {
                progress = false;
                for c in 0..ncols {
                    if rem == 0 {
                        break;
                    }
                    if widths[c] < natural_w[c] {
                        widths[c] += 1;
                        rem -= 1;
                        progress = true;
                    }
                }
            }
        }
        widths
    };

    let border_style = Style::default().fg(pal.rule);
    let border_line = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::new();
        s.push_str(left);
        for (c, &w) in col_widths.iter().enumerate() {
            if c > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        Line::from(vec![
            Span::raw(indent.to_string()),
            Span::styled(s, border_style),
        ])
    };

    let render_row_cells = |row: &[String], base_style: Style| -> Vec<Vec<Vec<Span<'static>>>> {
        (0..ncols)
            .map(|c| {
                let mut cell_lines: Vec<Vec<Span<'static>>> = Vec::new();
                for seg in split_html_br_segments(table_cell(row, c)) {
                    if seg.is_empty() {
                        cell_lines.push(Vec::new());
                    } else {
                        let spans = parse_inline_md_spans(&seg, base_style, pal);
                        cell_lines.extend(wrap_styled_spans(spans, col_widths[c]));
                    }
                }
                if cell_lines.is_empty() {
                    cell_lines.push(Vec::new());
                }
                cell_lines
            })
            .collect()
    };

    let emit_wrapped_row = |wrapped_cols: &[Vec<Vec<Span<'static>>>],
                            base_style: Style,
                            out: &mut Vec<Line<'static>>| {
        let row_h = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for line_i in 0..row_h {
            let mut line_spans: Vec<Span<'static>> = vec![
                Span::raw(indent.to_string()),
                Span::styled("│", border_style),
            ];
            for (c, col_lines) in wrapped_cols.iter().enumerate() {
                let cell_line = col_lines.get(line_i).cloned().unwrap_or_default();
                let padded = pad_aligned_spans(cell_line, col_widths[c], col_align(c), base_style);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.extend(padded);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.push(Span::styled("│", border_style));
            }
            out.push(Line::from(line_spans));
        }
    };

    // Pre-wrap body rows so we know if any row wraps to multiple lines
    let wrapped_header = render_row_cells(header, header_style);
    let wrapped_body: Vec<Vec<Vec<Vec<Span<'static>>>>> = rows
        .iter()
        .map(|row| render_row_cells(row, fg_style))
        .collect();
    let any_multiline = wrapped_body
        .iter()
        .any(|r| r.iter().any(|col| col.len() > 1));

    out.push(border_line("╭", "┬", "╮"));
    emit_wrapped_row(&wrapped_header, header_style, out);
    if !wrapped_body.is_empty() {
        out.push(border_line("├", "┼", "┤"));
        for (ri, wrapped_row) in wrapped_body.iter().enumerate() {
            if ri > 0 && any_multiline {
                out.push(border_line("├", "┼", "┤"));
            }
            emit_wrapped_row(wrapped_row, fg_style, out);
        }
    }
    out.push(border_line("╰", "┴", "╯"));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_md_table_as_list(
    header: &[String],
    rows: &[Vec<String>],
    ncols: usize,
    indent: &str,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let title_style = fg_style.add_modifier(Modifier::BOLD);
    let bullet_style = Style::default()
        .fg(pal.primary)
        .add_modifier(Modifier::BOLD);
    let key_style = muted_style.add_modifier(Modifier::BOLD);

    if rows.is_empty() {
        // Header-only fallback
        let joined = header.join(" · ");
        for wl in wrap_styled_spans(parse_inline_md_spans(&joined, title_style, pal), body_w) {
            let mut spans = vec![Span::raw(indent.to_string())];
            spans.extend(wl);
            out.push(Line::from(spans));
        }
        return;
    }

    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(Line::from(vec![
                Span::raw(indent.to_string()),
                Span::styled("─".repeat(body_w.min(36)), Style::default().fg(pal.rule)),
            ]));
        }
        let first_val = table_cell(row, 0).trim();
        let start_col = if !first_val.is_empty() {
            let title_w = body_w.saturating_sub(2).max(8);
            let mut first_line = true;
            for seg in split_html_br_segments(first_val) {
                for wl in wrap_styled_spans(parse_inline_md_spans(&seg, title_style, pal), title_w)
                {
                    let mut spans = vec![
                        Span::raw(indent.to_string()),
                        if first_line {
                            first_line = false;
                            Span::styled("▸ ", bullet_style)
                        } else {
                            Span::raw("  ")
                        },
                    ];
                    spans.extend(wl);
                    out.push(Line::from(spans));
                }
            }
            1
        } else {
            0
        };

        for c in start_col..ncols {
            let val = table_cell(row, c).trim();
            if val.is_empty() {
                continue;
            }
            let key = table_cell(header, c).trim();
            let kv_w = body_w.saturating_sub(2).max(8);
            for (si, seg) in split_html_br_segments(val).into_iter().enumerate() {
                let mut kv_spans: Vec<Span<'static>> = Vec::new();
                if si == 0 && !key.is_empty() {
                    kv_spans.push(Span::styled(format!("{key}: "), key_style));
                }
                kv_spans.extend(parse_inline_md_spans(&seg, fg_style, pal));
                for wl in wrap_styled_spans(kv_spans, kv_w) {
                    let mut spans = vec![Span::raw(indent.to_string()), Span::raw("  ")];
                    spans.extend(wl);
                    out.push(Line::from(spans));
                }
            }
        }
    }
}

/// Wrap already-styled inline Markdown spans to `max_width` display columns while preserving
/// each span's style across line breaks (so multi-line `code`, **bold**, and *italic* never
/// lose styling or leak raw delimiters on narrow panes).
pub(super) fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    max_width: usize,
) -> Vec<Vec<Span<'static>>> {
    let limit = max_width.max(1);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut cur_line: Vec<Span<'static>> = Vec::new();
    let mut cur_w: usize = 0;

    let push_seg = |line: &mut Vec<Span<'static>>, text: String, style: Style| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = line.last_mut() {
            if last.style == style {
                last.content.to_mut().push_str(&text);
                return;
            }
        }
        line.push(Span::styled(text, style));
    };

    for span in spans {
        let style = span.style;
        let text = span.content.as_ref();
        if text.is_empty() {
            continue;
        }
        // Tokenize into alternating whitespace runs and word/CJK chunks for clean wrapping.
        let mut chars = text.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() {
                let mut ws = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        ws.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let ww = ws.width();
                if cur_w == 0 {
                    // Drop leading whitespace after an automatic wrap, except preserve single
                    // spaces only if the whole input started with indentation on line 0.
                    if lines.is_empty() && cur_line.is_empty() {
                        push_seg(&mut cur_line, ws, style);
                        cur_w += ww;
                    }
                } else if cur_w + ww <= limit {
                    push_seg(&mut cur_line, ws, style);
                    cur_w += ww;
                } else {
                    lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0;
                }
            } else {
                // Collect a non-whitespace token; split CJK/wide chars individually so they wrap cleanly.
                let cw_first = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
                let mut tok = String::new();
                if cw_first > 1 {
                    tok.push(ch);
                    chars.next();
                } else {
                    while let Some(&c) = chars.peek() {
                        if c.is_whitespace()
                            || unicode_width::UnicodeWidthChar::width(c).unwrap_or(1) > 1
                        {
                            break;
                        }
                        tok.push(c);
                        chars.next();
                    }
                }
                let tw = tok.width();
                if cur_w > 0 && cur_w + tw > limit {
                    lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0;
                }
                if tw <= limit {
                    push_seg(&mut cur_line, tok, style);
                    cur_w += tw;
                } else {
                    // Token wider than a full line: break by character width.
                    let mut chunk = String::new();
                    let mut chunk_w = 0usize;
                    for c in tok.chars() {
                        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
                        if cur_w + chunk_w + cw > limit && (cur_w > 0 || chunk_w > 0) {
                            push_seg(&mut cur_line, std::mem::take(&mut chunk), style);
                            lines.push(std::mem::take(&mut cur_line));
                            cur_w = 0;
                            chunk_w = 0;
                        }
                        chunk.push(c);
                        chunk_w += cw;
                    }
                    if !chunk.is_empty() {
                        push_seg(&mut cur_line, chunk, style);
                        cur_w += chunk_w;
                    }
                }
            }
        }
    }

    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }
    lines
}

pub(super) fn split_ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let dot_pos = trimmed.find(". ")?;
    if dot_pos == 0 || dot_pos > 4 {
        return None;
    }
    let num = &trimmed[..dot_pos];
    if num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, &trimmed[dot_pos + 2..]))
    } else {
        None
    }
}
