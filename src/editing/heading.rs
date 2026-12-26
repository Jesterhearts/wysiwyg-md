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
            Event::Text(t)
            | Event::Code(t)
            | Event::InlineHtml(t)
            | Event::InlineMath(t)
            | Event::DisplayMath(t) => visible.push_str(&t),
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
            Event::Code(_) | Event::InlineMath(_) | Event::DisplayMath(_) => code_spans.push(r),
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
            Event::InlineMath(m) => {
                content.push('\0');
                content.push('M');
                content.push_str(&m);
                content.push('\0');
            }
            Event::DisplayMath(m) => {
                content.push('\0');
                content.push('D');
                content.push_str(&m);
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
            | Event::InlineHtml(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_) => {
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;

    #[test]
    fn inserting_heading_on_empty_line_advances_caret_past_prefix() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Inserting a heading at an empty line advances the caret past the
        //    prefix.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("h.md".into(), Document::new(String::new()))],
            false,
        );
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('H'), KeyModifiers::NONE);
        assert_eq!(editor.tabs[0].document.source(), "## H");
    }

    #[test]
    fn indented_headings_change_level_cleanly() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Indented headings (up to 3 spaces) change level cleanly without
        //    duplicating '#'.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ih.md".into(), Document::new("  # Title".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(5);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "  ## Title");
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "  Title");
    }

    #[test]
    fn toggling_atx_heading_off_removes_valid_closing_hashes_only() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Toggling an ATX heading off removes valid closing hashes while
        //    preserving literal `#` characters that are not closing delimiters.
        for (initial, cursor, expected, expected_cursor) in [
            ("## Title ##", 5, "Title", 2),
            ("## Title ##  ", 11, "Title", 5),
            ("## ###", 4, "", 0),
            ("## C#", 5, "C#", 2),
            ("## Title \\#", 11, "Title \\#", 8),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("atx.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
            assert_eq!(
                editor.tabs[0].selection,
                Selection::at(expected_cursor),
                "{initial:?}"
            );
        }
    }

    #[test]
    fn empty_atx_headings_without_trailing_space_toggle_off() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Empty ATX headings without trailing whitespace toggle off cleanly
        //    while `##text` is still treated as ordinary text.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("eh.md".into(), Document::new("##".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("eh2.md".into(), Document::new("##".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "### ");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("eh3.md".into(), Document::new("##text".into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(0);
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "## ##text");
    }

    #[test]
    fn container_prefixes_preserved_when_toggling_headings() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Container prefixes (blockquotes and list items) are preserved when
        //    changing or toggling heading levels.
        for (initial, cursor, digit, expected) in [
            ("> ## Title", 6, '3', "> ### Title"),
            ("> ## Title ##", 6, '2', "> Title"),
            ("> > ## Title", 8, '3', "> > ### Title"),
            ("> Title", 4, '2', "> ## Title"),
            ("- ## Title", 6, '3', "- ### Title"),
            ("- ## Title", 6, '2', "- Title"),
            ("1. ## Title", 7, '3', "1. ### Title"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ch.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected,
                "{initial:?} Ctrl-{digit}"
            );
        }
    }

    #[test]
    fn nested_list_headings_indented_four_plus_spaces_preserve_container() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Nested list headings indented by 4+ spaces preserve container
        //    prefixes.
        for (initial, cursor, digit, expected) in [
            (
                "10. Parent\n    - ## Child",
                22,
                '3',
                "10. Parent\n    - ### Child",
            ),
            (
                "10. Parent\n    - ## Child",
                22,
                '2',
                "10. Parent\n    - Child",
            ),
            (
                "10. Parent\n    - Child",
                19,
                '2',
                "10. Parent\n    - ## Child",
            ),
            (
                "10. Parent\n    - > ## Deep",
                24,
                '3',
                "10. Parent\n    - > ### Deep",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("nlh.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected,
                "{initial:?} Ctrl-{digit}"
            );
        }
    }

    #[test]
    fn adding_heading_on_four_space_indented_paragraph_continuation() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Adding a heading on a 4-space indented paragraph continuation line
        //    creates a real ATX heading instead of leaving it as paragraph
        //    text.
        let lazy = "paragraph\n    line";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("lh.md".into(), Document::new(lazy.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(lazy.len());
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        let after_lh = editor.tabs[0].document.source().to_owned();
        let mut saw_heading = false;
        for ev in pulldown_cmark::Parser::new(&after_lh) {
            if matches!(
                ev,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading {
                    level: pulldown_cmark::HeadingLevel::H1,
                    ..
                })
            ) {
                saw_heading = true;
            }
        }
        assert!(saw_heading, "expected H1 heading in {after_lh:?}");
    }

    #[test]
    fn changing_or_toggling_setext_heading_removes_underline() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Changing or toggling a setext heading removes its underline
        //    cleanly.
        for (initial, cursor, digit, expected) in [
            ("Title\n-----", 2, '1', "# Title"),
            ("Title\n-----", 2, '2', "Title"),
            ("Title\n=====", 2, '2', "## Title"),
            ("Title\n=====", 2, '1', "Title"),
            ("Title\n-----\nnext", 2, '1', "# Title\nnext"),
            ("> Title\n> -----", 4, '1', "> # Title"),
            ("> Title\n> -----", 4, '2', "> Title"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("sx.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected,
                "{initial:?} Ctrl-{digit}"
            );
        }
    }

    #[test]
    fn footnote_prefixes_and_continuations_preserved_on_headings() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::HeadingLevel;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 1. Footnote definition prefixes and 4-space continuations are
        //    preserved when adding, changing, or toggling headings.
        for (initial, cursor, digit, expected, expect_heading) in [
            (
                "[^n]: Note",
                8,
                '2',
                "[^n]: ## Note",
                Some(HeadingLevel::H2),
            ),
            ("[^n]:Note", 7, '2', "[^n]: ## Note", Some(HeadingLevel::H2)),
            (
                "[^n]: ## Note",
                10,
                '3',
                "[^n]: ### Note",
                Some(HeadingLevel::H3),
            ),
            ("[^n]: ## Note", 10, '2', "[^n]: Note", None),
            (
                "[^n]: First\n\n    Second",
                20,
                '2',
                "[^n]: First\n\n    ## Second",
                Some(HeadingLevel::H2),
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("fn_h.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
            let mut saw_fn = false;
            let mut saw_heading = None;
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::FootnoteDefinition(name)) if &*name == "n" => saw_fn = true,
                    MdEvent::Start(Tag::Heading { level, .. }) => saw_heading = Some(level),
                    _ => {}
                }
            }
            assert!(saw_fn, "footnote definition broke in {src:?}");
            assert_eq!(saw_heading, expect_heading, "heading mismatch in {src:?}");
        }
    }

    #[test]
    fn multiline_setext_headings_preserve_full_body_across_changes() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::HeadingLevel;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 2. Multiline Setext headings preserve their full body across level
        //    changes (keeping Setext syntax for H1/H2 and joining into
        //    single-line ATX for H3-H6).
        for (initial, cursor, digit, expected, expect_level, expect_text) in [
            (
                "Long heading\ncontinued here\n---",
                5,
                '1',
                "Long heading\ncontinued here\n===",
                Some(HeadingLevel::H1),
                "Long headingcontinued here",
            ),
            (
                "Long heading\ncontinued here\n===",
                5,
                '2',
                "Long heading\ncontinued here\n---",
                Some(HeadingLevel::H2),
                "Long headingcontinued here",
            ),
            (
                "Long heading\ncontinued here\n---",
                15,
                '3',
                "### Long heading continued here",
                Some(HeadingLevel::H3),
                "Long heading continued here",
            ),
            (
                "> Long heading\n> continued here\n> ---",
                4,
                '1',
                "> Long heading\n> continued here\n> ===",
                Some(HeadingLevel::H1),
                "Long headingcontinued here",
            ),
            (
                "> Long heading\n> continued here\n> ---",
                18,
                '3',
                "> ### Long heading continued here",
                Some(HeadingLevel::H3),
                "Long heading continued here",
            ),
            (
                "10. parent\n    > Long heading\n    > continued here\n    > ---",
                38,
                '3',
                "10. parent\n    > ### Long heading continued here",
                Some(HeadingLevel::H3),
                "Long heading continued here",
            ),
            (
                "Long heading\ncontinued here\n---",
                5,
                '2',
                "Long heading\ncontinued here",
                None,
                "",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("msx.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
            let mut in_heading = false;
            let mut found_level = None;
            let mut heading_text = String::new();
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::Heading { level, .. }) => {
                        in_heading = true;
                        found_level = Some(level);
                    }
                    MdEvent::End(pulldown_cmark::TagEnd::Heading(_)) => in_heading = false,
                    MdEvent::Text(t) if in_heading => heading_text.push_str(&t),
                    _ => {}
                }
            }
            assert_eq!(found_level, expect_level, "level mismatch in {src:?}");
            if expect_level.is_some() {
                assert_eq!(heading_text, expect_text, "body mismatch in {src:?}");
            }
        }
    }

    #[test]
    fn adding_heading_strips_only_parser_confirmed_container_prefixes() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::HeadingLevel;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 4. Adding a heading strips only parser-confirmed container prefixes,
        //    so non-list `2. text` after a paragraph becomes a real ATX
        //    heading.
        for (initial, cursor, expected, expected_text) in [
            ("paragraph\n2. text", 14, "paragraph\n# 2. text", "2. text"),
            ("> para\n> 2. text", 14, "> para\n> # 2. text", "2. text"),
            (
                "10. Parent\n    > para\n    > 2. text",
                32,
                "10. Parent\n    > para\n    > # 2. text",
                "2. text",
            ),
            (
                "- - item\n    continuation",
                20,
                "- - item\n    # continuation",
                "continuation",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("up.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?}");
            let mut in_h1 = false;
            let mut text = String::new();
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::Heading {
                        level: HeadingLevel::H1,
                        ..
                    }) => in_h1 = true,
                    MdEvent::End(pulldown_cmark::TagEnd::Heading(_)) => in_h1 = false,
                    MdEvent::Text(t) if in_h1 => text.push_str(&t),
                    _ => {}
                }
            }
            assert_eq!(text, expected_text, "expected H1 in {src:?}");
        }
    }

    #[test]
    fn heading_shortcuts_are_no_ops_on_yaml_frontmatter() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Heading shortcuts are no-ops on YAML frontmatter lines, including
        //    both opening and closing fences, while working on body lines after
        //    frontmatter.
        let fm = "---\ntitle: Hello\n---\n\nBody";
        for cursor in [0, 8, 17, 20] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("fmh.md".into(), Document::new(fm.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), fm, "cursor={cursor}");
        }
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fmh_body.md".into(), Document::new(fm.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(fm.len());
        press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "---\ntitle: Hello\n---\n\n## Body"
        );

        // Heading shortcuts are also no-ops inside fenced code blocks.
        let fenced = "```rust\nlet value = 1;\n```";
        for cursor in [0, 15, fenced.len()] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("fh.md".into(), Document::new(fenced.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), fenced, "cursor={cursor}");
        }
    }

    #[test]
    fn trailing_literal_hashes_escaped_when_adding_headings() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::HeadingLevel;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;
        use pulldown_cmark::TagEnd;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        for (
            initial,
            cursor,
            expected_heading,
            expected_text,
            expected_after_toggle,
            expected_cursor,
        ) in [
            ("Issue #", 7, "## Issue \\#", "Issue #", "Issue \\#", 11),
            ("Issue #", 6, "## Issue \\#", "Issue #", "Issue \\#", 9),
            (
                "Issue ##  ",
                10,
                "## Issue \\##  ",
                "Issue ##",
                "Issue \\##  ",
                14,
            ),
            ("#######", 7, "## \\#######", "#######", "\\#######", 11),
            (
                "> Issue #",
                9,
                "> ## Issue \\#",
                "Issue #",
                "> Issue \\#",
                13,
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("th.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            let after_add = editor.tabs[0].document.source().to_owned();
            assert_eq!(after_add, expected_heading, "{initial:?} cursor={cursor}");
            assert_eq!(
                editor.tabs[0].selection,
                Selection::at(expected_cursor),
                "{initial:?} cursor={cursor}"
            );
            let mut in_h2 = false;
            let mut text = String::new();
            for ev in Parser::new(&after_add) {
                match ev {
                    MdEvent::Start(Tag::Heading {
                        level: HeadingLevel::H2,
                        ..
                    }) => in_h2 = true,
                    MdEvent::End(TagEnd::Heading(_)) => in_h2 = false,
                    MdEvent::Text(t) if in_h2 => text.push_str(&t),
                    _ => {}
                }
            }
            assert_eq!(
                text, expected_text,
                "rendered heading text in {after_add:?}"
            );

            // Toggling off preserves the literal trailing hashes instead of
            // deleting them, and toggling back on does not double-escape.
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected_after_toggle,
                "toggle off {initial:?}"
            );
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                expected_heading,
                "re-toggle {initial:?}"
            );
        }
    }

    #[test]
    fn toggling_atx_heading_off_escapes_exposed_block_markers() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 2. Toggling an ATX heading off escapes newly exposed block markers so
        //    the line becomes plain paragraph text with the same visible
        //    content, while keeping inline emphasis intact.
        for (initial, digit, expected_src, expected_text) in [
            ("# # Title", '1', "\\# Title", "# Title"),
            ("# # Title ##", '1', "\\# Title", "# Title"),
            ("## - item", '2', "\\- item", "- item"),
            ("## 1. item", '2', "1\\. item", "1. item"),
            ("## > quote", '2', "\\> quote", "> quote"),
            ("## ---", '2', "\\---", "---"),
            ("## ___", '2', "\\___", "___"),
            ("## ```rust", '2', "\\```rust", "```rust"),
            (
                "## [id]: https://example.com",
                '2',
                "\\[id]: https://example.com",
                "[id]: https://example.com",
            ),
            ("## *italic*", '2', "*italic*", "italic"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("ht.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(initial.len());
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected_src, "{initial:?} Ctrl-{digit}");
            let mut first_block = None;
            let mut rendered = String::new();
            for ev in Parser::new_ext(&src, opts) {
                if first_block.is_none()
                    && let MdEvent::Start(tag) = &ev
                {
                    first_block = Some(matches!(tag, Tag::Paragraph));
                }
                if let MdEvent::Text(t) = ev {
                    rendered.push_str(&t);
                }
            }
            assert_eq!(first_block, Some(true), "expected paragraph in {src:?}");
            assert_eq!(rendered, expected_text, "text mismatch in {src:?}");
        }
    }

    #[test]
    fn toggling_heading_off_validates_against_surrounding_blocks() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 1. Toggling a heading off validates against surrounding blocks so
        //    `paragraph\n## ===` does not become a Setext H1 and `##
        //    Title\n---` or `Title\n===\n---` preserves the following
        //    rule/paragraph cleanly.
        for (initial, cursor, digit, expected, expect_rules, expect_text) in [
            (
                "paragraph\n## ===",
                15,
                '2',
                "paragraph\n\\===",
                0,
                "paragraph===",
            ),
            (
                "paragraph\n## -",
                13,
                '2',
                "paragraph\n\\-",
                0,
                "paragraph-",
            ),
            ("## Title\n---", 5, '2', "Title\n\n---", 1, "Title"),
            ("## Title\n===", 5, '2', "Title\n\n===", 0, "Title==="),
            ("> ## Title\n> ---", 6, '2', "> Title\n>\n> ---", 1, "Title"),
            ("Title\n===\n---", 2, '1', "Title\n\n---", 1, "Title"),
            (
                "a | b\n## --- | ---",
                12,
                '2',
                "a | b\n\\--- | ---",
                0,
                "a | b--- | ---",
            ),
            (
                "## a | b\n--- | ---",
                4,
                '2',
                "a | b\n\n--- | ---",
                0,
                "a | b--- | ---",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("shr.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?} Ctrl-{digit}");
            let mut headings = 0usize;
            let mut rules = 0usize;
            let mut tables = 0usize;
            let mut text = String::new();
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::Heading { .. }) => headings += 1,
                    MdEvent::Start(Tag::Table(_)) => tables += 1,
                    MdEvent::Rule => rules += 1,
                    MdEvent::Text(t) => text.push_str(&t),
                    _ => {}
                }
            }
            assert_eq!(headings, 0, "heading still present in {src:?}");
            assert_eq!(tables, 0, "unexpected table in {src:?}");
            assert_eq!(rules, expect_rules, "rule count mismatch in {src:?}");
            assert_eq!(text, expect_text, "rendered text mismatch in {src:?}");
        }
    }

    #[test]
    fn heading_removal_inside_loose_lists_and_footnotes_preserves_structure() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 1. Heading removal inside loose lists and footnotes preserves the
        //    enclosing container context and escapes exposed block markers.
        for (initial, cursor, digit, expected, expect_lists, expect_text) in [
            (
                "10. Parent\n\n    ## - item",
                22,
                '2',
                "10. Parent\n\n    \\- item",
                1,
                "Parent- item",
            ),
            (
                "[^n]: First\n\n    ## - item",
                23,
                '2',
                "[^n]: First\n\n    \\- item",
                0,
                "First- item",
            ),
            (
                "[docs]\n\n## [docs]: https://example.com",
                18,
                '2',
                "[docs]\n\n\\[docs]: https://example.com",
                0,
                "[docs][docs]: https://example.com",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("llh.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char(digit), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?}");
            let mut headings = 0usize;
            let mut lists = 0usize;
            let mut text = String::new();
            for ev in Parser::new_ext(&src, opts) {
                match ev {
                    MdEvent::Start(Tag::Heading { .. }) => headings += 1,
                    MdEvent::Start(Tag::List(_)) => lists += 1,
                    MdEvent::Text(t) => text.push_str(&t),
                    _ => {}
                }
            }
            assert_eq!(headings, 0, "heading remained in {src:?}");
            assert_eq!(lists, expect_lists, "list count mismatch in {src:?}");
            assert_eq!(text, expect_text, "text mismatch in {src:?}");
        }
    }

    #[test]
    fn adding_heading_does_not_split_multiline_links_emphasis_or_code() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Adding a heading does not split multiline links, emphasis, or code
        //    spans across a new block boundary.
        for (initial, cursor) in [
            ("hello [link\nlabel](url)", 12),
            ("hello [link\nlabel](url)", 2),
            ("hello **bold\nmore**", 14),
            ("hello **bold\nmore**", 2),
            ("hello `code\nspan`", 13),
            ("hello `code\nspan`", 2),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("mlh.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('2'), KeyModifiers::CONTROL);
            assert_eq!(
                editor.tabs[0].document.source(),
                initial,
                "{initial:?} cursor={cursor}"
            );
        }
    }

    #[test]
    fn converting_setext_heading_preserves_code_backslash_and_collapses_hard_break() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::HeadingLevel;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Converting a multiline Setext heading containing a backslash
        //    before a newline inside a code span preserves the literal
        //    backslash, while still collapsing real hard breaks outside code
        //    spans.
        let code_setext = "`a\\\nb`\n===\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("scb.md".into(), Document::new(code_setext.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
        let after = editor.tabs[0].document.source().to_owned();
        assert_eq!(after, "### `a\\ b`\n");
        let mut codes = Vec::new();
        let mut saw_h3 = false;
        for ev in Parser::new(&after) {
            match ev {
                MdEvent::Start(Tag::Heading {
                    level: HeadingLevel::H3,
                    ..
                }) => saw_h3 = true,
                MdEvent::Code(c) => codes.push(c.into_string()),
                _ => {}
            }
        }
        assert!(saw_h3);
        assert_eq!(codes, vec!["a\\ b"]);

        let hb_setext = "Long\\\ncontinued\n===\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("shb.md".into(), Document::new(hb_setext.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "### Long continued\n");
    }

    #[test]
    fn adding_heading_strips_orphaned_hard_break_backslash() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;
        use pulldown_cmark::Event as MdEvent;
        use pulldown_cmark::Options;
        use pulldown_cmark::Parser;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };
        let opts = Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_GFM;

        // 2. Adding a heading on either line of a backslash hard-break
        //    paragraph strips the orphaned hard-break backslash instead of
        //    turning it into a literal backslash, while preserving escaped
        //    double backslashes.
        for (initial, cursor, expected, expect_text) in [
            ("first\\\nsecond", 2, "# first\nsecond", "firstsecond"),
            ("first\\\nsecond", 9, "first\n# second", "firstsecond"),
            (
                "first\\\nsecond\\\nthird",
                10,
                "first\n# second\nthird",
                "firstsecondthird",
            ),
            (
                "> first\\\n> second",
                12,
                "> first\n> # second",
                "firstsecond",
            ),
            (
                "first\\\\\nsecond",
                10,
                "first\\\\\n# second",
                "first\\second",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("hb.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected, "{initial:?} cursor={cursor}");
            let mut text = String::new();
            for ev in Parser::new_ext(&src, opts) {
                if let MdEvent::Text(t) = ev {
                    text.push_str(&t);
                }
            }
            assert_eq!(text, expect_text, "rendered text mismatch in {src:?}");
        }
    }
}
