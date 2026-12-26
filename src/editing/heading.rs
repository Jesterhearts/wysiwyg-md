use std::ops::Range;

use super::EditOp;
use super::doc::adjust_offset;
use super::doc::list_marker_width;
use super::doc::task_marker_len;
use crate::markdown;
use crate::markdown::advance_columns;
use crate::markdown::frontmatter_end;
use crate::selection::Selection;

pub fn set_heading(
    source: &str,
    selection: Selection,
    level: usize,
) -> EditOp {
    let level = level.clamp(1, 6);
    let cursor = selection.cursor.min(source.len());
    let line_start = source[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let line = source[line_start..line_end].trim_end_matches('\r');
    let line_text_end = line_start + line.len();
    let body_start = frontmatter_end(source);
    if line_start < body_start {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    if let Some(op) = set_setext_heading(source, selection, level, line_start, line_text_end) {
        return op;
    }
    let Some(h_ctx) = heading_content_origin(source, line_start, line_text_end) else {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    };
    let content_origin = h_ctx.origin;
    let content_line = &source[content_origin..line_text_end];
    let (edit_start, prefix_len, replacement) = match existing_heading_prefix(content_line) {
        Some((indent, old_level, len)) if old_level == level => {
            let prefix_start = content_origin + indent;
            let content_start = prefix_start + len;
            let closing_len = atx_closing_len(&content_line[indent + len..]);
            let content_end = line_text_end - closing_len;
            let content = &source[content_start..content_end];
            let has_following_line = line_end < source.len();
            let nl = if source[line_text_end..].starts_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let sep_line = format!(
                "{nl}{}",
                blank_quote_prefix(&source[line_start..prefix_start])
            );
            let esc_candidate = leading_block_escape_pos(content);
            let before_sum = heading_removal_summary(&source[body_start..]);

            let try_plan = |esc_pos: Option<usize>, add_sep: bool| -> Option<EditOp> {
                if add_sep && !has_following_line {
                    return None;
                }
                let sep = if add_sep { sep_line.as_str() } else { "" };
                let mut replacement = String::with_capacity(
                    content.len() + usize::from(esc_pos.is_some()) + sep.len(),
                );
                if let Some(pos) = esc_pos {
                    replacement.push_str(&content[..pos]);
                    replacement.push('\\');
                    replacement.push_str(&content[pos..]);
                } else {
                    replacement.push_str(content);
                }
                replacement.push_str(sep);
                let edit_range = prefix_start..line_text_end;
                if !heading_removal_valid(
                    source,
                    body_start,
                    &before_sum,
                    &edit_range,
                    &replacement,
                ) {
                    return None;
                }
                let new_anchor = adjust_heading_toggle_off(
                    selection.anchor,
                    prefix_start,
                    content_start,
                    content_end,
                    line_text_end,
                    esc_pos,
                    sep.len(),
                );
                let new_cursor = adjust_heading_toggle_off(
                    selection.cursor,
                    prefix_start,
                    content_start,
                    content_end,
                    line_text_end,
                    esc_pos,
                    sep.len(),
                );
                Some(EditOp {
                    range: edit_range,
                    replacement,
                    selection: Selection {
                        anchor: new_anchor,
                        cursor: new_cursor,
                        drag_reveal: None,
                    },
                    deltas: None,
                })
            };

            if let Some(op) = try_plan(None, false)
                .or_else(|| esc_candidate.and_then(|pos| try_plan(Some(pos), false)))
                .or_else(|| try_plan(None, true))
                .or_else(|| esc_candidate.and_then(|pos| try_plan(Some(pos), true)))
            {
                return op;
            }
            return EditOp {
                range: cursor..cursor,
                replacement: String::new(),
                selection,
                deltas: None,
            };
        }
        Some((indent, _, len)) => (
            content_origin + indent,
            len,
            format!("{} ", "#".repeat(level)),
        ),
        None => {
            let lead_spaces = content_line.bytes().take_while(|&b| b == b' ').count();
            let indent = if lead_spaces <= 3 { lead_spaces } else { 0 };
            let edit_start = content_origin + indent;
            let sep = if indent == 0 && source[line_start..content_origin].ends_with("]:") {
                " "
            } else {
                ""
            };
            let prefix = format!("{sep}{} ", "#".repeat(level));
            let body_end = h_ctx
                .curr_hard_break_bs
                .filter(|&bs| bs >= edit_start)
                .unwrap_or(line_text_end);
            let body = &source[edit_start..body_end];
            let has_trailing_hashes = atx_closing_len(body) > 0;
            let prev_bs = h_ctx.prev_hard_break_bs;
            let has_curr_bs = body_end < line_text_end;
            if has_trailing_hashes || prev_bs.is_some() || has_curr_bs {
                let range_start = prev_bs.unwrap_or(edit_start);
                let between = prev_bs.map_or("", |bs| &source[bs + 1..edit_start]);
                let mut replacement =
                    String::with_capacity(between.len() + prefix.len() + body.len() + 1);
                replacement.push_str(between);
                replacement.push_str(&prefix);
                let content_dst = replacement.len();
                replacement.push_str(body);
                let esc_pos = if has_trailing_hashes {
                    escape_trailing_atx_hashes(&mut replacement, content_dst)
                } else {
                    None
                };
                let repl_len = replacement.len();
                let adjust = |offset: usize| {
                    if offset < range_start {
                        offset
                    } else if prev_bs == Some(offset) {
                        range_start
                    } else if offset < edit_start {
                        offset - usize::from(prev_bs.is_some())
                    } else if offset <= body_end {
                        let mut rel = content_dst + (offset - edit_start);
                        if let Some(esc) = esc_pos
                            && rel > esc
                        {
                            rel += 1;
                        }
                        range_start + rel
                    } else if offset <= line_text_end {
                        range_start + repl_len
                    } else {
                        offset - (line_text_end - range_start) + repl_len
                    }
                };
                return EditOp {
                    range: range_start..line_text_end,
                    replacement,
                    selection: Selection {
                        anchor: adjust(selection.anchor),
                        cursor: adjust(selection.cursor),
                        drag_reveal: None,
                    },
                    deltas: None,
                };
            }
            (edit_start, 0, prefix)
        }
    };
    let edit_range = edit_start..edit_start + prefix_len;
    let new_anchor = adjust_offset(selection.anchor, &edit_range, replacement.len());
    let new_cursor = adjust_offset(selection.cursor, &edit_range, replacement.len());
    EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: new_anchor,
            cursor: new_cursor,
            drag_reveal: None,
        },
        deltas: None,
    }
}

fn atx_closing_len(rest: &str) -> usize {
    let without_trail_ws = rest.trim_end_matches([' ', '\t']);
    let hashes = without_trail_ws
        .bytes()
        .rev()
        .take_while(|&b| b == b'#')
        .count();
    if hashes == 0 {
        return 0;
    }
    let before_hashes = &without_trail_ws[..without_trail_ws.len() - hashes];
    if before_hashes.is_empty() {
        return rest.len();
    }
    let ws_before = before_hashes
        .bytes()
        .rev()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws_before == 0 {
        return 0;
    }
    rest.len() - (before_hashes.len() - ws_before)
}

fn leading_block_escape_pos(content: &str) -> Option<usize> {
    if content.trim().is_empty() {
        return None;
    }
    let lead = content.len() - content.trim_start_matches([' ', '\t']).len();
    let trimmed = &content[lead..];
    let first = trimmed.as_bytes().first().copied()?;
    if matches!(
        first,
        b'#' | b'-' | b'+' | b'*' | b'>' | b'`' | b'~' | b'_' | b'<' | b'[' | b'=' | b'|'
    ) {
        return Some(lead);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && trimmed
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
    {
        return Some(lead + digits);
    }
    None
}

fn blank_quote_prefix(prefix: &str) -> String {
    let Some(last_gt) = prefix.rfind('>') else {
        return String::new();
    };
    let mut out = String::with_capacity(last_gt + 1);
    for ch in prefix[..=last_gt].chars() {
        if matches!(ch, '>' | ' ' | '\t') {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

#[derive(PartialEq, Eq)]
struct HeadingRemovalSummary {
    headings: usize,
    non_para_blocks: [usize; 10],
    visible: String,
}

fn heading_removal_summary(markdown: &str) -> HeadingRemovalSummary {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let opts = markdown::options();
    let mut headings = 0usize;
    let mut non_para_blocks = [0usize; 10];
    let mut visible = String::with_capacity(markdown.len());
    for event in Parser::new_ext(markdown, opts) {
        match event {
            Event::Start(Tag::Heading { .. }) => headings += 1,
            Event::Start(Tag::List(_)) => non_para_blocks[0] += 1,
            Event::Start(Tag::Item) => non_para_blocks[1] += 1,
            Event::Start(Tag::BlockQuote(_)) => non_para_blocks[2] += 1,
            Event::Start(Tag::CodeBlock(_)) => non_para_blocks[3] += 1,
            Event::Start(Tag::HtmlBlock) => non_para_blocks[4] += 1,
            Event::Start(Tag::Table(_)) => non_para_blocks[5] += 1,
            Event::Start(Tag::FootnoteDefinition(_)) => non_para_blocks[6] += 1,
            Event::Rule => non_para_blocks[7] += 1,
            Event::Start(Tag::Link { .. }) => non_para_blocks[8] += 1,
            Event::Start(Tag::Image { .. }) => non_para_blocks[9] += 1,
            Event::Text(t) | Event::Code(t) | Event::InlineHtml(t) => visible.push_str(&t),
            _ => {}
        }
    }
    HeadingRemovalSummary {
        headings,
        non_para_blocks,
        visible,
    }
}

fn heading_removal_valid(
    source: &str,
    body_start: usize,
    before_sum: &HeadingRemovalSummary,
    edit_range: &Range<usize>,
    replacement: &str,
) -> bool {
    let mut after = String::with_capacity(source.len() - body_start + replacement.len());
    after.push_str(&source[body_start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..]);

    let after_sum = heading_removal_summary(&after);
    after_sum.headings + 1 == before_sum.headings
        && after_sum.non_para_blocks == before_sum.non_para_blocks
        && after_sum.visible == before_sum.visible
}

fn adjust_heading_toggle_off(
    offset: usize,
    prefix_start: usize,
    content_start: usize,
    content_end: usize,
    line_end: usize,
    escape_rel: Option<usize>,
    trailing_extra: usize,
) -> usize {
    let prefix_len = content_start - prefix_start;
    let extra = usize::from(escape_rel.is_some());
    let removed = prefix_len + (line_end - content_end);
    if offset <= prefix_start {
        offset
    } else if offset < content_start {
        prefix_start
    } else if offset <= content_end {
        let bump = usize::from(escape_rel.is_some_and(|rel| offset > content_start + rel));
        offset - prefix_len + bump
    } else if offset <= line_end {
        prefix_start + (content_end - content_start) + extra
    } else {
        offset - removed + extra + trailing_extra
    }
}

fn set_setext_heading(
    source: &str,
    selection: Selection,
    level: usize,
    line_start: usize,
    line_text_end: usize,
) -> Option<EditOp> {
    use pulldown_cmark::Event;
    use pulldown_cmark::HeadingLevel;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let body_start = frontmatter_end(source);
    if line_start < body_start {
        return None;
    }
    let opts = markdown::options();
    let mut in_code_block = false;
    let mut containers: Vec<ActiveContainer> = Vec::new();
    for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
        let range = raw_range.start + body_start..raw_range.end + body_start;
        if range.start > line_text_end {
            break;
        }
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            _ if in_code_block => {}
            Event::Start(Tag::Item) => {
                containers.push(active_item_container(
                    source,
                    body_start,
                    range.start,
                    &containers,
                ));
            }
            Event::Start(Tag::BlockQuote(_)) => {
                containers.push(active_quote_container(source, body_start, range.start));
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                containers.push(active_footnote_container(source, body_start, range.start));
            }
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::FootnoteDefinition) => {
                containers.pop();
            }
            Event::Start(Tag::Heading { level: h_level, .. }) => {
                let trimmed = source[range.clone()].trim_end_matches(['\r', '\n']);
                let h_end = range.start + trimmed.len();
                if line_start > h_end || line_text_end < range.start {
                    continue;
                }
                let first_nl = source[range.start..h_end]
                    .find('\n')
                    .map_or(h_end, |i| range.start + i);
                let first_line = source[range.start..first_nl].trim_end_matches('\r');
                if existing_heading_prefix(first_line).is_some() {
                    return None;
                }
                // Setext heading: find the underline line (`===` or `---`) and
                // the newline immediately before it.
                let last_nl = source[range.start..h_end].rfind('\n')?;
                let prev_nl_end = range.start + last_nl;
                let prev_nl_start =
                    if prev_nl_end > range.start && source.as_bytes()[prev_nl_end - 1] == b'\r' {
                        prev_nl_end - 1
                    } else {
                        prev_nl_end
                    };
                let old_level = match h_level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                if old_level == level {
                    let remove = prev_nl_start..h_end;
                    let before_sum = heading_removal_summary(&source[body_start..]);
                    let replacement =
                        if heading_removal_valid(source, body_start, &before_sum, &remove, "") {
                            Some(String::new())
                        } else {
                            let nl = &source[prev_nl_start..=prev_nl_end];
                            let underline_line = &source[prev_nl_end + 1..h_end];
                            let sep = format!("{nl}{}", blank_quote_prefix(underline_line));
                            heading_removal_valid(source, body_start, &before_sum, &remove, &sep)
                                .then_some(sep)
                        };
                    let Some(replacement) = replacement else {
                        let cursor = selection.cursor.min(source.len());
                        return Some(EditOp {
                            range: cursor..cursor,
                            replacement: String::new(),
                            selection,
                            deltas: None,
                        });
                    };
                    let sep_len = replacement.len();
                    let remove_len = remove.len();
                    let adjust = |offset: usize| {
                        if offset <= prev_nl_start {
                            offset
                        } else if offset <= h_end {
                            prev_nl_start
                        } else {
                            offset - remove_len + sep_len
                        }
                    };
                    return Some(EditOp {
                        range: remove,
                        replacement,
                        selection: Selection {
                            anchor: adjust(selection.anchor),
                            cursor: adjust(selection.cursor),
                            drag_reveal: None,
                        },
                        deltas: None,
                    });
                }
                let body = &source[range.start..prev_nl_start];
                // Keep multiline Setext headings in Setext syntax when
                // converting between H1 (`===`) and H2 (`---`) so the full
                // multi-line heading body and line breaks stay intact.
                if body.contains('\n') && level <= 2 {
                    let underline_start = prev_nl_end + 1;
                    let underline = &source[underline_start..h_end];
                    let trimmed_ul = underline.trim_end_matches([' ', '\t']);
                    let old_byte = if old_level == 1 { b'=' } else { b'-' };
                    let new_ch = if level == 1 { '=' } else { '-' };
                    let run_len = trimmed_ul
                        .bytes()
                        .rev()
                        .take_while(|&b| b == old_byte)
                        .count();
                    if run_len > 0 {
                        let run_end = underline_start + trimmed_ul.len();
                        let run_start = run_end - run_len;
                        let repl = std::iter::repeat_n(new_ch, run_len).collect::<String>();
                        return Some(EditOp {
                            range: run_start..run_end,
                            replacement: repl,
                            selection: Selection {
                                anchor: selection.anchor,
                                cursor: selection.cursor,
                                drag_reveal: None,
                            },
                            deltas: None,
                        });
                    }
                }
                let prefix = format!("{} ", "#".repeat(level));
                let mut replacement = String::with_capacity(prefix.len() + body.len() + 2);
                replacement.push_str(&prefix);
                let mut parts: Vec<(Range<usize>, usize)> = Vec::new();
                if body.contains('\n') {
                    let (code_spans, hard_break_nls) =
                        setext_heading_inlines(source, body_start, &(range.start..h_end));
                    let in_code = |offset: usize| {
                        code_spans
                            .iter()
                            .any(|c| c.start < offset && offset < c.end)
                    };
                    let lines: Vec<&str> = body.split('\n').collect();
                    let last_idx = lines.len().saturating_sub(1);
                    let mut seg_start = range.start;
                    for (idx, raw_line) in lines.into_iter().enumerate() {
                        let clean = raw_line.trim_end_matches('\r');
                        let nl_pos = seg_start + raw_line.len();
                        let start_in_code = in_code(seg_start);
                        let end_in_code = idx < last_idx && in_code(nl_pos);
                        let (lead_skip, mut content) = if idx == 0 {
                            let c = if end_in_code {
                                clean
                            } else {
                                clean.trim_end_matches([' ', '\t'])
                            };
                            (0, c)
                        } else {
                            let (stripped, _) =
                                apply_active_containers(clean, seg_start, &containers);
                            let after_prefix = &clean[stripped..];
                            let lead_ws = if start_in_code {
                                0
                            } else {
                                after_prefix.len()
                                    - after_prefix.trim_start_matches([' ', '\t']).len()
                            };
                            let slice = &after_prefix[lead_ws..];
                            let c = if end_in_code {
                                slice
                            } else {
                                slice.trim_end_matches([' ', '\t'])
                            };
                            (stripped + lead_ws, c)
                        };
                        if idx < last_idx
                            && !end_in_code
                            && hard_break_nls.contains(&nl_pos)
                            && content.ends_with('\\')
                        {
                            content = &content[..content.len() - 1];
                        }
                        if !content.is_empty() || end_in_code {
                            if !parts.is_empty() {
                                replacement.push(' ');
                            }
                            let dst_start = replacement.len();
                            replacement.push_str(content);
                            let src_start = seg_start + lead_skip;
                            parts.push((src_start..src_start + content.len(), dst_start));
                        }
                        seg_start += raw_line.len() + 1;
                    }
                } else {
                    let dst_start = replacement.len();
                    replacement.push_str(body);
                    parts.push((range.start..prev_nl_start, dst_start));
                }
                let escaped_at = escape_trailing_atx_hashes(&mut replacement, prefix.len());
                if body.contains('\n')
                    && !setext_conversion_preserves_content(
                        source,
                        body_start,
                        &(range.start..h_end),
                        &replacement,
                    )
                {
                    let cursor = selection.cursor.min(source.len());
                    return Some(EditOp::single(cursor..cursor, String::new(), selection));
                }
                let repl_len = replacement.len();
                let adjust = |offset: usize| {
                    if offset < range.start {
                        return offset;
                    }
                    if offset > h_end {
                        return offset - (h_end - range.start) + repl_len;
                    }
                    if offset > prev_nl_start {
                        return range.start + repl_len;
                    }
                    let mut mapped_rel = prefix.len();
                    for (src, dst) in &parts {
                        if offset < src.start {
                            mapped_rel = *dst;
                            break;
                        }
                        if offset <= src.end {
                            mapped_rel = dst + (offset - src.start);
                            break;
                        }
                        mapped_rel = dst + src.len();
                    }
                    if let Some(esc) = escaped_at
                        && mapped_rel > esc
                    {
                        mapped_rel += 1;
                    }
                    range.start + mapped_rel
                };
                return Some(EditOp {
                    range: range.start..h_end,
                    replacement,
                    selection: Selection {
                        anchor: adjust(selection.anchor),
                        cursor: adjust(selection.cursor),
                        drag_reveal: None,
                    },
                    deltas: None,
                });
            }
            _ => {}
        }
    }
    None
}

fn setext_heading_inlines(
    source: &str,
    body_start: usize,
    heading_range: &Range<usize>,
) -> (Vec<Range<usize>>, Vec<usize>) {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;

    let mut code_spans = Vec::new();
    let mut hard_break_nls = Vec::new();
    for (event, raw_range) in
        Parser::new_ext(&source[body_start..], markdown::options()).into_offset_iter()
    {
        let r = raw_range.start + body_start..raw_range.end + body_start;
        if r.start > heading_range.end {
            break;
        }
        if r.end < heading_range.start {
            continue;
        }
        match event {
            Event::Code(_) => code_spans.push(r),
            Event::HardBreak if r.end > 0 && source.as_bytes().get(r.end - 1) == Some(&b'\n') => {
                hard_break_nls.push(r.end - 1);
            }
            _ => {}
        }
    }
    (code_spans, hard_break_nls)
}

fn setext_inline_signature(markdown_src: &str) -> (usize, [usize; 10], String) {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;

    let mut headings = 0usize;
    let mut blocks = [0usize; 10];
    let mut content = String::with_capacity(markdown_src.len());
    for event in Parser::new_ext(markdown_src, markdown::options()) {
        match event {
            Event::Start(Tag::Heading { .. }) => headings += 1,
            Event::Start(Tag::List(_)) => blocks[0] += 1,
            Event::Start(Tag::Item) => blocks[1] += 1,
            Event::Start(Tag::BlockQuote(_)) => blocks[2] += 1,
            Event::Start(Tag::CodeBlock(_)) => blocks[3] += 1,
            Event::Start(Tag::HtmlBlock) => blocks[4] += 1,
            Event::Start(Tag::Table(_)) => blocks[5] += 1,
            Event::Start(Tag::FootnoteDefinition(_)) => blocks[6] += 1,
            Event::Rule => blocks[7] += 1,
            Event::Start(Tag::Link { .. }) => blocks[8] += 1,
            Event::Start(Tag::Image { .. }) => blocks[9] += 1,
            Event::Text(t) => content.push_str(&t),
            Event::SoftBreak | Event::HardBreak => content.push(' '),
            Event::Code(c) => {
                content.push('\0');
                content.push('C');
                content.push_str(&c);
                content.push('\0');
            }
            Event::InlineHtml(h) => {
                content.push('\0');
                content.push('H');
                content.push_str(&h);
                content.push('\0');
            }
            _ => {}
        }
    }
    (headings, blocks, content)
}

fn setext_conversion_preserves_content(
    source: &str,
    body_start: usize,
    edit_range: &Range<usize>,
    replacement: &str,
) -> bool {
    let mut after = String::with_capacity(source.len() - body_start + replacement.len());
    after.push_str(&source[body_start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..]);
    setext_inline_signature(&source[body_start..]) == setext_inline_signature(&after)
}

fn escape_trailing_atx_hashes(
    replacement: &mut String,
    content_start: usize,
) -> Option<usize> {
    let closing = atx_closing_len(&replacement[content_start..]);
    if closing == 0 {
        return None;
    }
    let tail_start = replacement.len() - closing;
    let ws = replacement[tail_start..]
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let hash_pos = tail_start + ws;
    replacement.insert(hash_pos, '\\');
    Some(hash_pos)
}

#[derive(Clone, Copy)]
enum ContainerKind {
    Quote,
    Indent(usize),
}

#[derive(Clone, Copy)]
struct ActiveContainer {
    kind: ContainerKind,
    open_line_start: usize,
    open_end_byte: usize,
    open_end_col: usize,
}

fn active_item_container(
    source: &str,
    body_start: usize,
    range_start: usize,
    containers: &[ActiveContainer],
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let item_line = source[line_start..line_end].trim_end_matches('\r');
    let (_, base_col) = apply_active_containers(item_line, line_start, containers);
    let item_col = advance_columns(0, &source[line_start..range_start]);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let width = list_item_marker_width_at(item_col, rest).unwrap_or(2);
    let marker_bytes = single_list_marker_len(rest);
    let end_byte = range_start + marker_bytes;
    let end_col = advance_columns(0, &source[line_start..end_byte]);
    ActiveContainer {
        kind: ContainerKind::Indent(item_col.saturating_sub(base_col) + width),
        open_line_start: line_start,
        open_end_byte: end_byte,
        open_end_col: end_col,
    }
}

fn active_quote_container(
    source: &str,
    body_start: usize,
    range_start: usize,
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let start_col = advance_columns(0, &source[line_start..range_start]);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let (consumed, end_col) = consume_quote_marker(rest, start_col).unwrap_or((0, start_col));
    ActiveContainer {
        kind: ContainerKind::Quote,
        open_line_start: line_start,
        open_end_byte: range_start + consumed,
        open_end_col: end_col,
    }
}

fn active_footnote_container(
    source: &str,
    body_start: usize,
    range_start: usize,
) -> ActiveContainer {
    let line_start = source[body_start..range_start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[range_start..]
        .find('\n')
        .map_or(source.len(), |i| range_start + i);
    let rest = source[range_start..line_end].trim_end_matches('\r');
    let consumed = single_footnote_prefix_len(rest).unwrap_or(0);
    let end_byte = range_start + consumed;
    let end_col = advance_columns(0, &source[line_start..end_byte]);
    ActiveContainer {
        kind: ContainerKind::Indent(4),
        open_line_start: line_start,
        open_end_byte: end_byte,
        open_end_col: end_col,
    }
}

fn consume_quote_marker(
    rest: &str,
    start_col: usize,
) -> Option<(usize, usize)> {
    markdown::step_quote_marker(rest, 0, start_col, start_col)
        .map(|step| (step.next_byte, step.next_col))
}

fn apply_active_containers(
    line: &str,
    line_start: usize,
    containers: &[ActiveContainer],
) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut col = 0;
    for &container in containers {
        if container.open_line_start == line_start {
            pos = container
                .open_end_byte
                .saturating_sub(line_start)
                .min(line.len());
            col = container.open_end_col;
            continue;
        }
        match container.kind {
            ContainerKind::Quote => {
                let Some((consumed, next_col)) = consume_quote_marker(&line[pos..], col) else {
                    break;
                };
                pos += consumed;
                col = next_col;
            }
            ContainerKind::Indent(required) => {
                let target_col = col + required;
                while pos < bytes.len() && col < target_col {
                    match bytes[pos] {
                        b' ' => {
                            pos += 1;
                            col += 1;
                        }
                        b'\t' => {
                            let next_col = (col / 4 + 1) * 4;
                            if next_col > target_col {
                                break;
                            }
                            pos += 1;
                            col = next_col;
                        }
                        _ => break,
                    }
                }
                if col < target_col {
                    break;
                }
            }
        }
    }
    (pos, col)
}

fn single_list_marker_len(rest: &str) -> usize {
    let lead_spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if lead_spaces > 3 {
        return 0;
    }
    let after_indent = &rest[lead_spaces..];
    if let Some(&first) = after_indent.as_bytes().first()
        && matches!(first, b'-' | b'+' | b'*')
        && after_indent
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        if task_marker_len(&after_indent[2..]).is_some() {
            return 0;
        }
        return lead_spaces + 2;
    }
    let digits = after_indent.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && after_indent
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
        && after_indent
            .as_bytes()
            .get(digits + 1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        if task_marker_len(&after_indent[digits + 2..]).is_some() {
            return 0;
        }
        return lead_spaces + digits + 2;
    }
    0
}

fn single_footnote_prefix_len(rest: &str) -> Option<usize> {
    let lead_spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if lead_spaces > 3 {
        return None;
    }
    let after = &rest[lead_spaces..];
    if !after.starts_with("[^") {
        return None;
    }
    let end = after.find("]:")?;
    let mut len = lead_spaces + end + 2;
    if matches!(rest.as_bytes().get(len), Some(b' ' | b'\t')) {
        len += 1;
    }
    Some(len)
}

struct HeadingLineContext {
    origin: usize,
    prev_hard_break_bs: Option<usize>,
    curr_hard_break_bs: Option<usize>,
}

fn heading_content_origin(
    source: &str,
    line_start: usize,
    line_text_end: usize,
) -> Option<HeadingLineContext> {
    use pulldown_cmark::CodeBlockKind;
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let body_start = frontmatter_end(source);
    let line = &source[line_start..line_text_end];
    if line_start < body_start {
        return None;
    }
    let opts = markdown::options();
    let mut in_code_block = false;
    let mut best_container: Option<usize> = None;
    let mut containers: Vec<ActiveContainer> = Vec::new();
    let mut active_containers: Option<Vec<ActiveContainer>> = None;
    let mut prev_hard_break_bs: Option<usize> = None;
    let mut curr_hard_break_bs: Option<usize> = None;

    for (event, raw_range) in Parser::new_ext(&source[body_start..], opts).into_offset_iter() {
        let range = raw_range.start + body_start..raw_range.end + body_start;
        if range.start > line_text_end {
            break;
        }
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                if matches!(kind, CodeBlockKind::Fenced(_)) {
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    if line_start <= trimmed_end && line_text_end >= range.start {
                        return None;
                    }
                }
                in_code_block = true;
            }
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            _ if in_code_block => {}
            Event::Start(Tag::Heading { .. })
                if range.start >= line_start && range.start <= line_text_end =>
            {
                if existing_heading_prefix(&source[range.start..line_text_end]).is_some() {
                    return Some(HeadingLineContext {
                        origin: range.start,
                        prev_hard_break_bs: None,
                        curr_hard_break_bs: None,
                    });
                }
            }
            Event::HardBreak => {
                let is_bs = source.as_bytes().get(range.start) == Some(&b'\\');
                if is_bs && range.end == line_start {
                    prev_hard_break_bs = Some(range.start);
                } else if is_bs && range.start >= line_start && range.start < line_text_end {
                    curr_hard_break_bs = Some(range.start);
                }
                if range.start >= line_start
                    && range.start <= line_text_end
                    && active_containers.is_none()
                {
                    active_containers = Some(containers.clone());
                }
            }
            Event::Start(Tag::Item) => {
                let container = active_item_container(source, body_start, range.start, &containers);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::Start(Tag::BlockQuote(_)) => {
                let container = active_quote_container(source, body_start, range.start);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                let container = active_footnote_container(source, body_start, range.start);
                if range.start >= line_start && range.start <= line_text_end {
                    let after = container.open_end_byte.min(line_text_end);
                    best_container = Some(best_container.map_or(after, |prev| prev.max(after)));
                }
                containers.push(container);
            }
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::FootnoteDefinition) => {
                if range.end > line_start && active_containers.is_none() {
                    active_containers = Some(containers.clone());
                }
                containers.pop();
            }
            Event::Start(
                Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. },
            )
            | Event::Code(_)
            | Event::InlineHtml(_) => {
                let end = if let Event::Start(
                    Tag::Link { link_type, .. } | Tag::Image { link_type, .. },
                ) = &event
                {
                    markdown::collapsed_ref_end(source, range.end, *link_type)
                } else {
                    range.end
                };
                let crosses_start = range.start < line_start && end > line_start;
                let crosses_end = range.start < line_text_end && end > line_text_end;
                if crosses_start || crosses_end {
                    return None;
                }
                if range.start >= line_start
                    && range.start <= line_text_end
                    && active_containers.is_none()
                {
                    active_containers = Some(containers.clone());
                }
            }
            _ => {
                if range.start >= line_start
                    && range.start <= line_text_end
                    && active_containers.is_none()
                {
                    active_containers = Some(containers.clone());
                }
            }
        }
    }

    let origin = if let Some(after) = best_container {
        after
    } else {
        let active = active_containers.as_deref().unwrap_or(&containers);
        let (consumed, _) = apply_active_containers(line, line_start, active);
        line_start + consumed
    };
    Some(HeadingLineContext {
        origin,
        prev_hard_break_bs,
        curr_hard_break_bs,
    })
}

fn list_item_marker_width_at(
    marker_start_col: usize,
    rest: &str,
) -> Option<usize> {
    let bytes = rest.as_bytes();
    if let Some(&b'-' | &b'*' | &b'+') = bytes.first()
        && bytes.get(1).is_some_and(|&b| b == b' ' || b == b'\t')
    {
        let (_, width) = list_marker_width(marker_start_col, 1, &rest[1..]);
        return Some(width);
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && bytes.get(digits).is_some_and(|&b| b == b'.' || b == b')')
        && bytes
            .get(digits + 1)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        let marker_len = digits + 1;
        let (_, width) = list_marker_width(marker_start_col, marker_len, &rest[marker_len..]);
        return Some(width);
    }
    None
}

fn existing_heading_prefix(line: &str) -> Option<(usize, usize, usize)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if after.is_empty() {
        return Some((indent, hashes, hashes));
    }
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    Some((indent, hashes, hashes + ws))
}
