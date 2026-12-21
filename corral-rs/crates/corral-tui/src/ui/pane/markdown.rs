use super::*;

pub(super) fn format_hhmm(ts_epoch: f64) -> Option<String> {
    if ts_epoch <= 0.0 || !ts_epoch.is_finite() {
        return None;
    }
    let secs = ts_epoch as i64;
    let dt = Local.timestamp_opt(secs, 0).single()?;
    Some(dt.format("%H:%M").to_string())
}

pub(super) fn summarize_tool_group(tools: &[ToolCallItem], lang: UiLang) -> (String, bool, bool) {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut any_error = false;
    let mut any_running = false;
    for t in tools {
        if t.status == "error" || t.status == "failed" {
            any_error = true;
        }
        if t.status == "running" {
            any_running = true;
        }
        if let Some((_, c)) = counts.iter_mut().find(|(n, _)| *n == t.name.as_str()) {
            *c += 1;
        } else {
            counts.push((t.name.as_str(), 1));
        }
    }
    let breakdown = counts
        .into_iter()
        .take(4)
        .map(|(n, c)| {
            if c > 1 {
                format!("{n} {c}")
            } else {
                n.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let steps_lbl = lang.chat_tool_steps_label(tools.len());
    let summary = if breakdown.is_empty() {
        steps_lbl
    } else {
        format!("{steps_lbl} · {breakdown}")
    };
    (summary, any_error, any_running)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_chat_lines(
    _session: &SessionItem,
    messages: &[ConversationMessage],
    optimistic: &[ConversationMessage],
    streaming_text: &str,
    width: usize,
    show_agent_activity: bool,
    selected_tool_group: Option<usize>,
    pal: &Palette,
    lang: UiLang,
) -> (Vec<Line<'static>>, Vec<usize>, Vec<ChatToolGroup>) {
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

    let fg_style = Style::default().fg(pal.foreground);
    let muted_style = Style::default().fg(pal.muted);

    let total_msgs = messages.len() + optimistic.len();
    if total_msgs == 0 && streaming_text.is_empty() {
        // The empty transcript is rendered as runtime Braille art anchored to
        // the actual viewport (never as scrollback lines) in render_single_pane.
        return (out, anchors, tool_groups);
    }

    out.push(Line::raw(""));
    let mut last_ts: Option<f64> = None;
    let mut pending_tools: Vec<ToolCallItem> = Vec::new();
    let mut previous_was_user_bubble = false;

    let flush_tools = |pending: &mut Vec<ToolCallItem>,
                       out: &mut Vec<Line<'static>>,
                       groups: &mut Vec<ChatToolGroup>| {
        if pending.is_empty() {
            return;
        }
        let tools = std::mem::take(pending);
        if !show_agent_activity {
            return;
        }
        let group_idx = groups.len();
        let line_idx = out.len();
        let (summary, any_err, any_run) = summarize_tool_group(&tools, lang);
        let is_selected = selected_tool_group == Some(group_idx);
        let icon = if any_err {
            "▸ ⚠ "
        } else if any_run {
            "⠋ "
        } else {
            "▸ "
        };
        let label = format!(" {icon}{summary} ");
        let clipped = truncate_ellipsis(&label, col_w);
        let bg = if is_selected {
            pal.chat_capsule_active_bg
        } else {
            pal.chat_capsule_bg
        };
        let fg = if any_err {
            pal.error
        } else if is_selected {
            pal.primary
        } else {
            pal.muted
        };
        let st = if is_selected {
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(fg).bg(bg)
        };
        out.push(Line::from(vec![
            Span::raw(" ".repeat(pad_left)),
            Span::styled(clipped, st),
        ]));
        out.push(Line::raw(""));
        groups.push(ChatToolGroup {
            line_start: line_idx,
            line_end: line_idx,
            tools,
        });
    };

    for m in messages.iter().chain(optimistic.iter()) {
        // Subtle centered HH:MM divider on first timestamped message or >= 5 min gap
        if let Some(ts) = m.ts_epoch.filter(|&v| v > 0.0) {
            let need_ts = match last_ts {
                None => true,
                Some(prev) => (ts - prev).abs() >= 300.0,
            };
            if need_ts {
                if let Some(hhmm) = format_hhmm(ts) {
                    flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
                    let lw = hhmm.width();
                    let left = pad_left + col_w.saturating_sub(lw) / 2;
                    out.push(Line::from(vec![
                        Span::raw(" ".repeat(left)),
                        Span::styled(hhmm, muted_style),
                    ]));
                    out.push(Line::raw(""));
                    previous_was_user_bubble = false;
                }
            }
            last_ts = Some(ts);
        }

        if m.role == "user" {
            let group_count = tool_groups.len();
            flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
            previous_was_user_bubble &= tool_groups.len() == group_count;
            let (images, body) = crate::app::state::split_pasted_images(m.text.trim_end());
            let compact;
            let raw_text = if images.is_empty() {
                body
            } else {
                compact = crate::app::state::image_labels(images.len()) + body;
                compact.trim_end()
            };
            if raw_text.is_empty() {
                continue;
            }
            if previous_was_user_bubble {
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
            previous_was_user_bubble = true;
        } else {
            if !m.tools.is_empty() {
                pending_tools.extend(m.tools.iter().cloned());
            }
            let body = m.text.trim();
            if !body.is_empty() {
                let group_count = tool_groups.len();
                flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
                previous_was_user_bubble &= tool_groups.len() == group_count;
                let start = out.len();
                render_chat_markdown_into(
                    body,
                    pad_left,
                    col_w,
                    fg_style,
                    muted_style,
                    pal,
                    &mut out,
                );
                if out.len() > start {
                    out.push(Line::raw(""));
                    previous_was_user_bubble = false;
                }
            }
        }
    }

    flush_tools(&mut pending_tools, &mut out, &mut tool_groups);
    let stream_body = streaming_text.trim();
    let last_persisted_asst = if optimistic.is_empty() {
        crate::app::chat_stream::current_reply(messages)
    } else {
        None
    };
    let stream_is_dup = !stream_body.is_empty()
        && last_persisted_asst
            .is_some_and(|la| crate::app::chat_stream::is_already_persisted(stream_body, la));
    if !stream_body.is_empty() && !stream_is_dup {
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
    (out, anchors, tool_groups)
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

// Blank Markdown formatting at visual block boundaries must not stack with the
// chat separator; internal paragraph gaps and painted code rows are preserved.
pub(super) fn render_chat_markdown_into(
    text: &str,
    pad_left: usize,
    body_w: usize,
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let start = out.len();
    render_markdown_into(text, pad_left, body_w, fg_style, muted_style, pal, out);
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
    fg_style: Style,
    muted_style: Style,
    pal: &Palette,
    out: &mut Vec<Line<'static>>,
) {
    let mut in_code_fence = false;
    let code_bar_style = Style::default().fg(pal.primary).bg(pal.chat_code_bg);
    let code_style = Style::default().fg(pal.foreground).bg(pal.chat_code_bg);
    let code_hdr_style = Style::default().fg(pal.muted).bg(pal.chat_code_bg);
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
                        Span::styled("▎", code_bar_style),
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
                    Span::styled("▎", code_bar_style),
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
                Span::styled("─".repeat(body_w.min(48)), muted_style),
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
                    Span::styled("│ ".to_string(), muted_style),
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
        for wrapped_spans in
            wrap_styled_spans(parse_inline_md_spans(raw_line, fg_style, pal), body_w)
        {
            let mut spans = vec![Span::raw(indent.clone())];
            spans.extend(wrapped_spans);
            out.push(Line::from(spans));
        }
    }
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

    // Measure rendered inline-Markdown display widths (excluding raw `**`/` markers).
    let mut natural_w = vec![3usize; ncols];
    for (c, nw) in natural_w.iter_mut().enumerate() {
        let hw = spans_display_width(&parse_inline_md_spans(
            table_cell(header, c),
            header_style,
            pal,
        ));
        *nw = (*nw).max(hw);
        for row in rows {
            let cw = spans_display_width(&parse_inline_md_spans(table_cell(row, c), fg_style, pal));
            *nw = (*nw).max(cw);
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
            Span::styled(s, muted_style),
        ])
    };

    let render_row_cells = |row: &[String], base_style: Style| -> Vec<Vec<Vec<Span<'static>>>> {
        (0..ncols)
            .map(|c| {
                let spans = parse_inline_md_spans(table_cell(row, c), base_style, pal);
                wrap_styled_spans(spans, col_widths[c])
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
                Span::styled("│", muted_style),
            ];
            for (c, col_lines) in wrapped_cols.iter().enumerate() {
                let cell_line = col_lines.get(line_i).cloned().unwrap_or_default();
                let padded = pad_aligned_spans(cell_line, col_widths[c], col_align(c), base_style);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.extend(padded);
                line_spans.push(Span::styled(" ", base_style));
                line_spans.push(Span::styled("│", muted_style));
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
                Span::styled("─".repeat(body_w.min(36)), muted_style),
            ]));
        }
        let first_val = table_cell(row, 0).trim();
        let start_col = if !first_val.is_empty() {
            let title_w = body_w.saturating_sub(2).max(8);
            for (li, wl) in
                wrap_styled_spans(parse_inline_md_spans(first_val, title_style, pal), title_w)
                    .into_iter()
                    .enumerate()
            {
                let mut spans = vec![
                    Span::raw(indent.to_string()),
                    if li == 0 {
                        Span::styled("▸ ", bullet_style)
                    } else {
                        Span::raw("  ")
                    },
                ];
                spans.extend(wl);
                out.push(Line::from(spans));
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
            let mut kv_spans: Vec<Span<'static>> = Vec::new();
            if !key.is_empty() {
                kv_spans.push(Span::styled(format!("{key}: "), key_style));
            }
            kv_spans.extend(parse_inline_md_spans(val, fg_style, pal));
            let kv_w = body_w.saturating_sub(2).max(8);
            for wl in wrap_styled_spans(kv_spans, kv_w) {
                let mut spans = vec![Span::raw(indent.to_string()), Span::raw("  ")];
                spans.extend(wl);
                out.push(Line::from(spans));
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
