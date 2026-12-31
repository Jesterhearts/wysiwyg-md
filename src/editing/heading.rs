use std::ops::Range;

use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::HeadingStyle;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;

use super::EditOp;
use super::doc::adjust_offset;
use super::doc::body_start;
use super::doc::would_create_frontmatter;
use crate::markdown;
use crate::selection::Selection;

pub fn set_heading(
    source: &str,
    tree: &DocumentTree,
    selection: Selection,
    level: usize,
) -> EditOp {
    let level = level.clamp(1, 6);
    let cursor = selection.cursor.min(source.len());
    let bytes = source.as_bytes();
    let line_scan_end =
        if cursor > 0 && bytes[cursor - 1] == b'\r' && bytes.get(cursor) == Some(&b'\n') {
            cursor - 1
        } else {
            cursor
        };
    let line_start = source[..line_scan_end]
        .rfind(['\r', '\n'])
        .map_or(0, |i| i + 1);
    let line_text_end = source[line_start..]
        .find(['\r', '\n'])
        .map_or(source.len(), |i| line_start + i);
    let line_end = if bytes.get(line_text_end) == Some(&b'\r')
        && bytes.get(line_text_end + 1) == Some(&b'\n')
    {
        line_text_end + 2
    } else if line_text_end < source.len() {
        line_text_end + 1
    } else {
        source.len()
    };
    let body_start = body_start(tree);
    if line_start < body_start {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    if let Some(op) = set_setext_heading(
        source,
        tree,
        body_start,
        selection,
        level,
        line_start,
        line_text_end,
    ) {
        return op;
    }
    let Some(h_ctx) = heading_content_origin(source, tree, line_start, line_text_end, line_end)
    else {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    };
    let content_origin = h_ctx.origin;
    let content_line = &source[content_origin..line_text_end];
    let (edit_start, prefix_len, replacement) =
        match existing_heading_prefix(content_line, h_ctx.virtual_spaces) {
            Some((indent, old_level, len)) if old_level == level => {
                let prefix_start = content_origin + indent;
                let content_start = prefix_start + len;
                let mut closing_range = h_ctx
                    .atx_closing
                    .map(|r| {
                        let s = r.start.clamp(content_start, line_text_end);
                        let e = r.end.clamp(s, line_text_end);
                        s..e
                    })
                    .unwrap_or_else(|| {
                        let closing_len = atx_closing_len(&content_line[indent + len..]);
                        (line_text_end - closing_len)..line_text_end
                    });
                if closing_range.start == content_start && closing_range.end < line_text_end {
                    while closing_range.end < line_text_end
                        && matches!(source.as_bytes()[closing_range.end], b' ' | b'\t')
                    {
                        closing_range.end += 1;
                    }
                }
                let content_owned;
                let content: &str = if closing_range.end == line_text_end {
                    &source[content_start..closing_range.start]
                } else {
                    let mut s = String::with_capacity(
                        (line_text_end - content_start).saturating_sub(closing_range.len()),
                    );
                    s.push_str(&source[content_start..closing_range.start]);
                    s.push_str(&source[closing_range.end..line_text_end]);
                    content_owned = s;
                    &content_owned
                };
                let has_following_line = line_text_end < source.len();
                let nl = if line_end > line_text_end {
                    &source[line_text_end..line_end]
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
                        &closing_range,
                        line_text_end,
                        esc_pos,
                        sep.len(),
                    );
                    let new_cursor = adjust_heading_toggle_off(
                        selection.cursor,
                        prefix_start,
                        content_start,
                        &closing_range,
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
                let indent = if h_ctx.virtual_spaces + lead_spaces <= 3 {
                    lead_spaces
                } else {
                    0
                };
                let edit_start = content_origin + indent;
                let sep = if indent == 0
                    && content_origin > line_start
                    && (source[line_start..content_origin].ends_with("]:")
                        || matches!(
                            source.as_bytes()[content_origin - 1],
                            b'-' | b'*' | b'+' | b'.' | b')'
                        )) {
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
                let closing_hash_rel = atx_closing_hash_offset(level, body);
                let prev_bs = h_ctx.prev_hard_break_bs;
                let has_curr_bs = body_end < line_text_end;
                if closing_hash_rel.is_some() || prev_bs.is_some() || has_curr_bs {
                    let range_start = prev_bs.unwrap_or(edit_start);
                    let between = prev_bs.map_or("", |bs| &source[bs + 1..edit_start]);
                    let mut replacement =
                        String::with_capacity(between.len() + prefix.len() + body.len() + 1);
                    replacement.push_str(between);
                    replacement.push_str(&prefix);
                    let content_dst = replacement.len();
                    replacement.push_str(body);
                    let esc_pos = closing_hash_rel.map(|rel| {
                        let pos = content_dst + rel;
                        replacement.insert(pos, '\\');
                        pos
                    });
                    let edit_range = range_start..line_text_end;
                    if would_create_frontmatter(source, body_start, &edit_range, &replacement) {
                        return EditOp {
                            range: cursor..cursor,
                            replacement: String::new(),
                            selection,
                            deltas: None,
                        };
                    }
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
                        range: edit_range,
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
    if would_create_frontmatter(source, body_start, &edit_range, &replacement) {
        return EditOp {
            range: cursor..cursor,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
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

fn heading_removal_summary(markdown_src: &str) -> HeadingRemovalSummary {
    let tree = DocumentTree::from_str(markdown_src, markdown::md_syntax_options_no_frontmatter());
    let mut headings = 0usize;
    let mut non_para_blocks = [0usize; 10];
    let mut visible = String::with_capacity(markdown_src.len());
    let record_inlines = |src: &str,
                          inlines: &InlineList,
                          non_para_blocks: &mut [usize; 10],
                          visible: &mut String| {
        for inl in inlines.walk() {
            match inl.kind() {
                InlineNodeKind::Link { .. } => non_para_blocks[8] += 1,
                InlineNodeKind::Image { .. } => non_para_blocks[9] += 1,
                InlineNodeKind::Text | InlineNodeKind::InlineHtml => {
                    visible.push_str(inl.range().slice(src));
                }
                InlineNodeKind::Escape { ch } => visible.push(*ch),
                InlineNodeKind::Entity { decoded } => visible.push_str(decoded),
                InlineNodeKind::CodeSpan { value, .. } => visible.push_str(value),
                InlineNodeKind::InlineMath { latex } | InlineNodeKind::DisplayMath { latex } => {
                    visible.push_str(latex);
                }
                _ => {}
            }
        }
    };
    for block in tree.root().walk() {
        match block.kind() {
            SyntaxKind::Heading => {
                headings += 1;
                if let Some(inlines) = block.inlines() {
                    record_inlines(markdown_src, &inlines, &mut non_para_blocks, &mut visible);
                }
                if let Some(info) = block.heading_info()
                    && let Some(ref attrs) = info.attributes
                {
                    let closing = info.atx_closing_range();
                    let gap_start = if info.content.is_empty() {
                        attrs.range.start()
                    } else {
                        match closing {
                            Some(c) if c.end() <= attrs.range.start() => c.end(),
                            _ => info.content.end(),
                        }
                    };
                    if attrs.range.start() >= gap_start {
                        // Parse attribute text as inline Markdown (prefixed
                        // with `x` to keep leading spaces and prevent block
                        // triggers) so entities and inline syntax compare
                        // identically with the paragraph produced after heading
                        // removal.
                        let probe = format!("x{}", &markdown_src[gap_start..attrs.range.end()]);
                        let attr_tree = DocumentTree::from_str(
                            &probe,
                            markdown::md_syntax_options_no_frontmatter(),
                        );
                        let before_len = visible.len();
                        for ab in attr_tree.root().walk() {
                            if ab.kind() == SyntaxKind::Paragraph
                                && let Some(ai) = ab.inlines()
                            {
                                record_inlines(&probe, &ai, &mut non_para_blocks, &mut visible);
                            }
                        }
                        if visible.as_bytes().get(before_len) == Some(&b'x') {
                            visible.remove(before_len);
                        }
                    }
                }
            }
            SyntaxKind::Paragraph => {
                if let Some(inlines) = block.inlines() {
                    record_inlines(markdown_src, &inlines, &mut non_para_blocks, &mut visible);
                }
            }
            SyntaxKind::List => {
                non_para_blocks[0] += 1;
                non_para_blocks[1] += block.child_count();
            }
            SyntaxKind::BlockQuote => non_para_blocks[2] += 1,
            SyntaxKind::CodeBlock => {
                non_para_blocks[3] += 1;
                if let Some(lines) = block.code_lines() {
                    for line in &lines {
                        visible.push_str(line.range.slice(markdown_src));
                    }
                }
            }
            SyntaxKind::HtmlBlock => non_para_blocks[4] += 1,
            SyntaxKind::Table => non_para_blocks[5] += 1,
            SyntaxKind::TableRow => {
                let cell_count = block.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = block.table_cell_inlines(col) {
                        record_inlines(markdown_src, &inlines, &mut non_para_blocks, &mut visible);
                    }
                }
            }
            SyntaxKind::FootnoteDefinition => non_para_blocks[6] += 1,
            SyntaxKind::ThematicBreak => non_para_blocks[7] += 1,
            SyntaxKind::Document
            | SyntaxKind::Frontmatter
            | SyntaxKind::LinkDefinition
            | SyntaxKind::ListItem => {}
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
    if would_create_frontmatter(source, body_start, edit_range, replacement) {
        return false;
    }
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
    closing: &Range<usize>,
    line_end: usize,
    escape_rel: Option<usize>,
    trailing_extra: usize,
) -> usize {
    let prefix_len = content_start - prefix_start;
    let extra = usize::from(escape_rel.is_some());
    let removed = prefix_len + closing.len();
    if offset <= prefix_start {
        offset
    } else if offset < content_start {
        prefix_start
    } else if offset <= closing.start {
        let rel = offset - content_start;
        let bump = usize::from(escape_rel.is_some_and(|e| rel > e));
        prefix_start + rel + bump
    } else if offset < closing.end {
        let rel = closing.start - content_start;
        let bump = usize::from(escape_rel.is_some_and(|e| rel > e));
        prefix_start + rel + bump
    } else if offset <= line_end {
        let rel = (offset - content_start) - closing.len();
        let bump = usize::from(escape_rel.is_some_and(|e| rel > e));
        prefix_start + rel + bump
    } else {
        offset - removed + extra + trailing_extra
    }
}

fn walk_nodes_touching_line(
    tree: &DocumentTree,
    line_start: usize,
    line_text_end: usize,
    mut f: impl FnMut(&SyntaxNode) -> bool,
) {
    let doc_len = tree.doc_len();
    let start = line_start.min(doc_len);
    let end = line_text_end.min(doc_len);
    let root = tree.root();
    let initial = if start == end {
        root.children_touching(start)
    } else {
        root.children_overlapping(TextRange::new(start, end))
    };
    let mut stack: Vec<SyntaxNode> = initial.into_iter().rev().collect();
    while let Some(node) = stack.pop() {
        if !f(&node) {
            return;
        }
        let children = if start == end {
            node.children_touching(start)
        } else {
            node.children_overlapping(TextRange::new(start, end))
        };
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

fn set_setext_heading(
    source: &str,
    tree: &DocumentTree,
    body_start: usize,
    selection: Selection,
    level: usize,
    line_start: usize,
    line_text_end: usize,
) -> Option<EditOp> {
    let mut matched: Option<SyntaxNode> = None;
    walk_nodes_touching_line(tree, line_start, line_text_end, |node| {
        if let Some(info) = node.heading_info()
            && info.style == HeadingStyle::Setext
        {
            let range = node.range();
            let trimmed = range.slice(source).trim_end_matches(['\r', '\n']);
            let h_end = range.start() + trimmed.len();
            if line_start <= h_end && line_text_end >= range.start() {
                matched = Some(node.clone());
                return false;
            }
        }
        true
    });
    let node = matched?;
    let info = node.heading_info()?;
    let lines = node.text_lines()?;
    let inlines = node.inlines()?;
    let h_level = info.level;
    let marker = info.marker;
    let node_range = node.range();
    let h_start = lines
        .first()
        .map_or(node_range.start(), |l| l.range.start());
    let h_end = node_range.start()
        + node_range
            .slice(source)
            .trim_end_matches(['\r', '\n'])
            .len();
    let last_content_end = lines.last()?.range.end();
    let bytes = source.as_bytes();
    let mut prev_nl_start = last_content_end;
    while prev_nl_start < marker.start() && matches!(bytes[prev_nl_start], b' ' | b'\t') {
        prev_nl_start += 1;
    }
    let underline_line_start = if prev_nl_start < marker.start()
        && bytes[prev_nl_start] == b'\r'
        && prev_nl_start + 1 < marker.start()
        && bytes[prev_nl_start + 1] == b'\n'
    {
        prev_nl_start + 2
    } else if prev_nl_start < marker.start() && matches!(bytes[prev_nl_start], b'\n' | b'\r') {
        prev_nl_start + 1
    } else {
        return None;
    };
    if prev_nl_start < h_start || underline_line_start > marker.start() {
        return None;
    }
    let old_level = usize::from(h_level.as_u8());

    if old_level == level {
        let remove = prev_nl_start..h_end;
        let before_sum = heading_removal_summary(&source[body_start..]);
        let replacement = if heading_removal_valid(source, body_start, &before_sum, &remove, "") {
            Some(String::new())
        } else {
            let nl = &source[prev_nl_start..underline_line_start];
            let underline_line = &source[underline_line_start..h_end];
            let sep = format!("{nl}{}", blank_quote_prefix(underline_line));
            heading_removal_valid(source, body_start, &before_sum, &remove, &sep).then_some(sep)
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

    let is_multiline = lines.len() > 1;
    // Keep multiline Setext headings in Setext syntax when converting between
    // H1 (`===`) and H2 (`---`) so the full multi-line heading body and line
    // breaks stay intact.
    if is_multiline && level <= 2 {
        let new_ch = if level == 1 { '=' } else { '-' };
        let run_range = marker.start()..marker.end();
        let repl = std::iter::repeat_n(new_ch, run_range.len()).collect::<String>();
        if would_create_frontmatter(source, body_start, &run_range, &repl) {
            let cursor = selection.cursor.min(source.len());
            return Some(EditOp::single(cursor..cursor, String::new(), selection));
        }
        return Some(EditOp {
            range: run_range,
            replacement: repl,
            selection: Selection {
                anchor: selection.anchor,
                cursor: selection.cursor,
                drag_reveal: None,
            },
            deltas: None,
        });
    }

    let prefix = format!("{} ", "#".repeat(level));
    let body = &source[h_start..prev_nl_start];
    let mut replacement = String::with_capacity(prefix.len() + body.len() + 2);
    replacement.push_str(&prefix);
    let mut parts: Vec<(Range<usize>, usize)> = Vec::new();
    if is_multiline {
        let mut code_spans = Vec::new();
        let mut hard_break_bs = Vec::new();
        for inl in inlines.walk() {
            match inl.kind() {
                InlineNodeKind::CodeSpan { .. }
                | InlineNodeKind::InlineMath { .. }
                | InlineNodeKind::DisplayMath { .. } => {
                    let r = inl.range();
                    code_spans.push(r.start()..r.end());
                }
                InlineNodeKind::HardBreak { backslash: true } => {
                    hard_break_bs.push(inl.range().start());
                }
                _ => {}
            }
        }
        let in_code = |offset: usize| {
            code_spans
                .iter()
                .any(|c| c.start < offset && offset < c.end)
        };
        let last_idx = lines.len().saturating_sub(1);
        for (idx, tl) in lines.iter().enumerate() {
            let seg_start = tl.range.start();
            let seg_end = tl.range.end();
            let raw_slice = &source[seg_start..seg_end];
            let start_in_code = idx > 0 && in_code(seg_start);
            let end_in_code = idx < last_idx && in_code(seg_end);
            let (lead_skip, mut content) = if idx == 0 {
                let c = if end_in_code {
                    raw_slice
                } else {
                    // CommonMark 6.7/6.8 strips only trailing ASCII spaces
                    // before a soft or hard break; trailing tabs remain part of
                    // the text content.
                    raw_slice.trim_end_matches(' ')
                };
                (0, c)
            } else {
                let lead_ws = if start_in_code {
                    0
                } else {
                    raw_slice.len() - raw_slice.trim_start_matches([' ', '\t']).len()
                };
                let slice = &raw_slice[lead_ws..];
                let c = if end_in_code {
                    slice
                } else if idx < last_idx {
                    slice.trim_end_matches(' ')
                } else {
                    slice.trim_end_matches([' ', '\t'])
                };
                (lead_ws, c)
            };
            if idx < last_idx
                && !end_in_code
                && content.ends_with('\\')
                && hard_break_bs.contains(&(seg_start + lead_skip + content.len() - 1))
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
        }
    } else {
        let dst_start = replacement.len();
        replacement.push_str(body);
        parts.push((h_start..prev_nl_start, dst_start));
    }
    let escaped_at = atx_closing_hash_offset(level, &replacement[prefix.len()..]).map(|rel| {
        let pos = prefix.len() + rel;
        replacement.insert(pos, '\\');
        pos
    });
    let edit_range = h_start..h_end;
    if would_create_frontmatter(source, body_start, &edit_range, &replacement)
        || (is_multiline
            && !setext_conversion_preserves_content(source, body_start, &edit_range, &replacement))
    {
        let cursor = selection.cursor.min(source.len());
        return Some(EditOp::single(cursor..cursor, String::new(), selection));
    }
    let repl_len = replacement.len();
    let adjust = |offset: usize| {
        if offset < h_start {
            return offset;
        }
        if offset > h_end {
            return offset - (h_end - h_start) + repl_len;
        }
        if offset > prev_nl_start {
            return h_start + repl_len;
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
        h_start + mapped_rel
    };
    Some(EditOp {
        range: edit_range,
        replacement,
        selection: Selection {
            anchor: adjust(selection.anchor),
            cursor: adjust(selection.cursor),
            drag_reveal: None,
        },
        deltas: None,
    })
}

fn setext_inline_signature(markdown_src: &str) -> (usize, [usize; 10], String) {
    let tree = DocumentTree::from_str(markdown_src, markdown::md_syntax_options_no_frontmatter());
    let mut headings = 0usize;
    let mut blocks = [0usize; 10];
    let mut content = String::with_capacity(markdown_src.len());
    let record_inlines = |src: &str,
                          inlines: &InlineList,
                          blocks: &mut [usize; 10],
                          content: &mut String| {
        for inl in inlines.walk() {
            match inl.kind() {
                InlineNodeKind::Link { .. } => blocks[8] += 1,
                InlineNodeKind::Image { .. } => blocks[9] += 1,
                InlineNodeKind::Text => content.push_str(inl.range().slice(src)),
                InlineNodeKind::Escape { ch } => content.push(*ch),
                InlineNodeKind::Entity { decoded } => content.push_str(decoded),
                InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => content.push(' '),
                InlineNodeKind::CodeSpan { value, .. } => {
                    content.push('\0');
                    content.push('C');
                    content.push_str(value);
                    content.push('\0');
                }
                InlineNodeKind::InlineHtml => {
                    content.push('\0');
                    content.push('H');
                    content.push_str(inl.range().slice(src));
                    content.push('\0');
                }
                InlineNodeKind::InlineMath { latex } => {
                    content.push('\0');
                    content.push('M');
                    content.push_str(latex);
                    content.push('\0');
                }
                InlineNodeKind::DisplayMath { latex } => {
                    content.push('\0');
                    content.push('D');
                    content.push_str(latex);
                    content.push('\0');
                }
                _ => {}
            }
        }
    };
    for block in tree.root().walk() {
        match block.kind() {
            SyntaxKind::Heading => {
                headings += 1;
                if let Some(inlines) = block.inlines() {
                    record_inlines(markdown_src, &inlines, &mut blocks, &mut content);
                }
                if let Some(info) = block.heading_info()
                    && let Some(ref attrs) = info.attributes
                {
                    let closing = info.atx_closing_range();
                    let gap_start = if info.content.is_empty() {
                        attrs.range.start()
                    } else {
                        match closing {
                            Some(c) if c.end() <= attrs.range.start() => c.end(),
                            _ => info.content.end(),
                        }
                    };
                    if attrs.range.start() >= gap_start {
                        let probe = format!("x{}", &markdown_src[gap_start..attrs.range.end()]);
                        let attr_tree = DocumentTree::from_str(
                            &probe,
                            markdown::md_syntax_options_no_frontmatter(),
                        );
                        let before_len = content.len();
                        for ab in attr_tree.root().walk() {
                            if ab.kind() == SyntaxKind::Paragraph
                                && let Some(ai) = ab.inlines()
                            {
                                record_inlines(&probe, &ai, &mut blocks, &mut content);
                            }
                        }
                        if content.as_bytes().get(before_len) == Some(&b'x') {
                            content.remove(before_len);
                        }
                    }
                }
            }
            SyntaxKind::Paragraph => {
                if let Some(inlines) = block.inlines() {
                    record_inlines(markdown_src, &inlines, &mut blocks, &mut content);
                }
            }
            SyntaxKind::List => {
                blocks[0] += 1;
                blocks[1] += block.child_count();
            }
            SyntaxKind::BlockQuote => blocks[2] += 1,
            SyntaxKind::CodeBlock => blocks[3] += 1,
            SyntaxKind::HtmlBlock => blocks[4] += 1,
            SyntaxKind::Table => blocks[5] += 1,
            SyntaxKind::TableRow => {
                let cell_count = block.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = block.table_cell_inlines(col) {
                        record_inlines(markdown_src, &inlines, &mut blocks, &mut content);
                    }
                }
            }
            SyntaxKind::FootnoteDefinition => blocks[6] += 1,
            SyntaxKind::ThematicBreak => blocks[7] += 1,
            SyntaxKind::Document
            | SyntaxKind::Frontmatter
            | SyntaxKind::LinkDefinition
            | SyntaxKind::ListItem => {}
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

fn atx_closing_hash_offset(
    level: usize,
    body: &str,
) -> Option<usize> {
    let prefix = format!("{} ", "#".repeat(level));
    let probe = format!("{prefix}{body}");
    let tree = DocumentTree::from_str(&probe, markdown::md_syntax_options_no_frontmatter());
    let first = tree.root().child(0)?;
    let info = first.heading_info()?;
    if info.style != HeadingStyle::Atx {
        return None;
    }
    let closing = info.closing_marker?;
    closing.start().checked_sub(prefix.len())
}

struct HeadingLineContext {
    origin: usize,
    virtual_spaces: usize,
    atx_closing: Option<Range<usize>>,
    prev_hard_break_bs: Option<usize>,
    curr_hard_break_bs: Option<usize>,
}

fn heading_content_origin(
    source: &str,
    tree: &DocumentTree,
    line_start: usize,
    line_text_end: usize,
    line_end: usize,
) -> Option<HeadingLineContext> {
    let mut blocked = false;
    let mut atx_origin: Option<(usize, Option<Range<usize>>)> = None;
    let mut prev_hard_break_bs: Option<usize> = None;
    let mut curr_hard_break_bs: Option<usize> = None;

    let check_inlines = |inlines: &InlineList,
                         blocked: &mut bool,
                         prev_hb: &mut Option<usize>,
                         curr_hb: &mut Option<usize>| {
        for inl in inlines.walk() {
            if *blocked {
                return;
            }
            let r = inl.range();
            match inl.kind() {
                InlineNodeKind::HardBreak { backslash: true } => {
                    if r.end() == line_start {
                        *prev_hb = Some(r.start());
                    } else if r.start() >= line_start
                        && r.start() < line_text_end
                        && r.end() == line_end
                    {
                        *curr_hb = Some(r.start());
                    }
                }
                InlineNodeKind::Emphasis { .. }
                | InlineNodeKind::Strong { .. }
                | InlineNodeKind::Strikethrough { .. }
                | InlineNodeKind::Insert
                | InlineNodeKind::Highlight
                | InlineNodeKind::Superscript
                | InlineNodeKind::Subscript
                | InlineNodeKind::Link { .. }
                | InlineNodeKind::Image { .. }
                | InlineNodeKind::CodeSpan { .. }
                | InlineNodeKind::InlineHtml
                | InlineNodeKind::InlineMath { .. }
                | InlineNodeKind::DisplayMath { .. } => {
                    let crosses_start = r.start() < line_start && r.end() > line_start;
                    let crosses_end = r.start() < line_text_end && r.end() > line_text_end;
                    if crosses_start || crosses_end {
                        *blocked = true;
                    }
                }
                _ => {}
            }
        }
    };

    walk_nodes_touching_line(tree, line_start, line_text_end, |node| {
        if blocked || atx_origin.is_some() {
            return false;
        }
        let range = node.range();
        match node.kind() {
            SyntaxKind::CodeBlock => {
                if matches!(node.code_block_kind(), Some(CodeBlockKind::Fenced { .. })) {
                    let trimmed_end =
                        range.start() + range.slice(source).trim_end_matches(['\r', '\n']).len();
                    if line_start <= trimmed_end && line_text_end >= range.start() {
                        blocked = true;
                        return false;
                    }
                }
            }
            SyntaxKind::Heading
                if range.start() >= line_start && range.start() <= line_text_end =>
            {
                if let Some(info) = node.heading_info()
                    && info.style == HeadingStyle::Atx
                    && existing_heading_prefix(&source[range.start()..line_text_end], 0).is_some()
                {
                    let closing = info.atx_closing_range().map(|r| r.start()..r.end());
                    atx_origin = Some((range.start(), closing));
                    return false;
                }
            }
            SyntaxKind::Paragraph => {
                if range.start() <= line_text_end
                    && range.end() >= line_start
                    && let Some(inlines) = node.inlines()
                {
                    check_inlines(
                        &inlines,
                        &mut blocked,
                        &mut prev_hard_break_bs,
                        &mut curr_hard_break_bs,
                    );
                }
            }
            SyntaxKind::TableRow if range.start() <= line_text_end && range.end() >= line_start => {
                if let Some(info) = node.table_row_info() {
                    for cell_idx in 0..info.cell_count {
                        if let Some(inlines) = node.table_cell_inlines(cell_idx) {
                            check_inlines(
                                &inlines,
                                &mut blocked,
                                &mut prev_hard_break_bs,
                                &mut curr_hard_break_bs,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        true
    });

    if blocked {
        return None;
    }
    if let Some((origin, atx_closing)) = atx_origin {
        return Some(HeadingLineContext {
            origin,
            virtual_spaces: 0,
            atx_closing,
            prev_hard_break_bs: None,
            curr_hard_break_bs: None,
        });
    }

    let prefix = tree.line_continuation_prefix(TextRange::new(line_start, line_text_end));
    Some(HeadingLineContext {
        origin: prefix.content_start.min(line_text_end),
        virtual_spaces: prefix.virtual_spaces,
        atx_closing: None,
        prev_hard_break_bs,
        curr_hard_break_bs,
    })
}

fn existing_heading_prefix(
    line: &str,
    virtual_spaces: usize,
) -> Option<(usize, usize, usize)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if virtual_spaces + indent > 3 {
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

    use md_syntax::InlineNodeKind;
    use md_syntax::SyntaxKind;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn inserting_heading_on_empty_line_advances_caret_past_prefix() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        let tree =
            md_syntax::DocumentTree::from_str(&after_lh, crate::markdown::md_syntax_options());
        let mut saw_heading = false;
        for b in tree.root().walk() {
            if b.heading_info()
                .is_some_and(|h| h.level == md_syntax::HeadingLevel::H1)
            {
                saw_heading = true;
            }
        }
        assert!(saw_heading, "expected H1 heading in {after_lh:?}");
    }

    #[test]
    fn changing_or_toggling_setext_heading_removes_underline() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use md_syntax::HeadingLevel;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut saw_fn = false;
            let mut saw_heading = None;
            for b in tree.root().walk() {
                match b.kind() {
                    SyntaxKind::FootnoteDefinition
                        if b.footnote_def_info()
                            .is_some_and(|f| f.label.as_ref() == "n") =>
                    {
                        saw_fn = true;
                    }
                    SyntaxKind::Heading => {
                        saw_heading = b.heading_info().map(|h| h.level);
                    }
                    _ => {}
                }
            }
            assert!(saw_fn, "footnote definition broke in {src:?}");
            assert_eq!(saw_heading, expect_heading, "heading mismatch in {src:?}");
        }
    }

    #[test]
    fn multiline_setext_headings_preserve_full_body_across_changes() {
        use md_syntax::HeadingLevel;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut found_level = None;
            let mut heading_text = String::new();
            for b in tree.root().walk() {
                if let Some(info) = b.heading_info() {
                    found_level = Some(info.level);
                    if let Some(inlines) = b.inlines() {
                        for inl in inlines.walk() {
                            if matches!(inl.kind(), InlineNodeKind::Text) {
                                heading_text.push_str(inl.range().slice(&src));
                            }
                        }
                    }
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
        use md_syntax::HeadingLevel;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut text = String::new();
            for b in tree.root().walk() {
                if b.heading_info()
                    .is_some_and(|h| h.level == HeadingLevel::H1)
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        if matches!(inl.kind(), InlineNodeKind::Text) {
                            text.push_str(inl.range().slice(&src));
                        }
                    }
                }
            }
            assert_eq!(text, expected_text, "expected H1 in {src:?}");
        }
    }

    #[test]
    fn heading_shortcuts_are_no_ops_on_yaml_frontmatter() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use md_syntax::HeadingLevel;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
            let tree =
                md_syntax::DocumentTree::from_str(&after_add, crate::markdown::md_syntax_options());
            let mut text = String::new();
            for b in tree.root().walk() {
                if b.heading_info()
                    .is_some_and(|h| h.level == HeadingLevel::H2)
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Text => text.push_str(inl.range().slice(&after_add)),
                            InlineNodeKind::Escape { ch } => text.push(*ch),
                            _ => {}
                        }
                    }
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let first_is_para = tree
                .root()
                .child(0)
                .is_some_and(|b| b.kind() == SyntaxKind::Paragraph);
            let mut rendered = String::new();
            for b in tree.root().walk() {
                if b.kind() == SyntaxKind::Paragraph
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Text => rendered.push_str(inl.range().slice(&src)),
                            InlineNodeKind::Escape { ch } => rendered.push(*ch),
                            _ => {}
                        }
                    }
                }
            }
            assert!(first_is_para, "expected paragraph in {src:?}");
            assert_eq!(rendered, expected_text, "text mismatch in {src:?}");
        }
    }

    #[test]
    fn toggling_heading_off_validates_against_surrounding_blocks() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut headings = 0usize;
            let mut rules = 0usize;
            let mut tables = 0usize;
            let mut text = String::new();
            for b in tree.root().walk() {
                match b.kind() {
                    SyntaxKind::Heading => headings += 1,
                    SyntaxKind::Table => tables += 1,
                    SyntaxKind::ThematicBreak => rules += 1,
                    SyntaxKind::Paragraph => {
                        if let Some(inlines) = b.inlines() {
                            for inl in inlines.walk() {
                                match inl.kind() {
                                    InlineNodeKind::Text => text.push_str(inl.range().slice(&src)),
                                    InlineNodeKind::Escape { ch } => text.push(*ch),
                                    _ => {}
                                }
                            }
                        }
                    }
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut headings = 0usize;
            let mut lists = 0usize;
            let mut text = String::new();
            for b in tree.root().walk() {
                match b.kind() {
                    SyntaxKind::Heading => headings += 1,
                    SyntaxKind::List => lists += 1,
                    SyntaxKind::Paragraph => {
                        if let Some(inlines) = b.inlines() {
                            for inl in inlines.walk() {
                                match inl.kind() {
                                    InlineNodeKind::Text => text.push_str(inl.range().slice(&src)),
                                    InlineNodeKind::Escape { ch } => text.push(*ch),
                                    _ => {}
                                }
                            }
                        }
                    }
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        use md_syntax::HeadingLevel;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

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
        let tree = md_syntax::DocumentTree::from_str(&after, crate::markdown::md_syntax_options());
        let mut codes = Vec::new();
        let mut saw_h3 = false;
        for b in tree.root().walk() {
            if b.heading_info()
                .is_some_and(|h| h.level == HeadingLevel::H3)
            {
                saw_h3 = true;
                if let Some(inlines) = b.inlines() {
                    for inl in inlines.walk() {
                        if let InlineNodeKind::CodeSpan { value, .. } = inl.kind() {
                            codes.push(value.to_string());
                        }
                    }
                }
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
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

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
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut text = String::new();
            for b in tree.root().walk() {
                if matches!(b.kind(), SyntaxKind::Paragraph | SyntaxKind::Heading)
                    && let Some(inlines) = b.inlines()
                {
                    for inl in inlines.walk() {
                        match inl.kind() {
                            InlineNodeKind::Text => text.push_str(inl.range().slice(&src)),
                            InlineNodeKind::Escape { ch } => text.push(*ch),
                            _ => {}
                        }
                    }
                }
            }
            assert_eq!(text, expect_text, "rendered text mismatch in {src:?}");
        }
    }

    #[test]
    fn setext_bare_cr_line_endings_and_atx_heading_attributes_toggle_cleanly() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Bare CR line endings and trailing whitespace around Setext
        //    headings do not delete trailing paragraphs, leave orphan
        //    underlines, or panic.
        for (initial, cursor, digit, expected) in [
            (
                "Title\n---\rFollowing text",
                2,
                '3',
                "### Title\rFollowing text",
            ),
            ("p\n\nTitle\r---", 5, '3', "p\n\n### Title"),
            ("p\n\nTitle\r---", 5, '2', "p\n\nTitle"),
            ("Title  \n---", 2, '3', "### Title  "),
            ("Title  \n---", 9, '3', "### Title  "),
            ("Title  \n---", 2, '2', "Title  "),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cr_sx.md".into(), Document::new(initial.into()))],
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

        // 2. Toggling off an ATX heading with `{#id}` attributes (with or
        //    without closing hashes) preserves the attribute text and removes
        //    closing hashes.
        for (initial, expected) in [
            ("# Title {#my-id}", "Title {#my-id}"),
            ("# Title ### {#my-id}", "Title {#my-id}"),
            (
                "# Title {title=\"A &amp; B\"}",
                "Title {title=\"A &amp; B\"}",
            ),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("attr_h.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(4);
            press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // 3. Adding a heading on `Title ### {#id}` escapes the literal hashes
        //    before the attributes so toggling off preserves them.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "attr_hash.md".into(),
                Document::new("Title ### {#id}".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "# Title \\### {#id}");
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "Title \\### {#id}");

        // 4. Adding a heading on an empty list item without trailing space
        //    inserts a separating space so both list and heading stay valid.
        for (initial, cursor, expected) in
            [("-", 1, "- # "), ("1.", 2, "1. # "), ("> -", 3, "> - # ")]
        {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new(
                    "empty_li.md".into(),
                    Document::new(initial.into()),
                )],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }

        // 5. Bare CR line breaks do not let a later line's hard-break backslash
        //    truncate the current line.
        let bare_cr = "    code\rfoo\\\rbar";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cr_hb.md".into(), Document::new(bare_cr.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(0);
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "#     code\rfoo\\\rbar");

        // 6. Heading creation that strips a preceding hard-break backslash does
        //    not accidentally activate TOML frontmatter.
        let toml_hb = "+++\\\nHello\n+++\nBody";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("toml_hb.md".into(), Document::new(toml_hb.into()))],
            false,
        );
        editor.tabs[0].selection = Selection::at(7);
        press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
        assert_eq!(
            crate::markdown::frontmatter_end(editor.tabs[0].document.source()),
            0
        );

        // 7. Converting a multiline Setext heading with trailing `{#id}`
        //    attributes or trailing tabs before soft breaks succeeds.
        let setext_attr = "title\ntwo {#id}\n---";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sx_attr.md".into(),
                Document::new(setext_attr.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "### title two {#id}");

        let setext_tab = "foo\t\nbar\n===";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sx_tab.md".into(),
                Document::new(setext_tab.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(2);
        press(&mut editor, KeyCode::Char('3'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "### foo\t bar");

        // 8. Blank continuation lines inside list items and footnote
        //    definitions preserve their container indentation on Ctrl-1.
        for (initial, cursor, expected) in [
            ("10. One\n    \n11. Two", 12, "10. One\n    # \n11. Two"),
            ("[^1]: One\n    \n", 14, "[^1]: One\n    # \n"),
            (
                "> 10. One\n>     \n> 11. Two",
                16,
                "> 10. One\n>     # \n> 11. Two",
            ),
            ("- \n\n  ", 6, "- \n\n  # "),
            ("- \n\n    ", 8, "- \n\n#     "),
            ("- \n    ", 7, "- \n    # "),
            ("- a\n\t  words", 7, "- a\n\t#   words"),
            ("- a\n\t  ", 7, "- a\n\t#   "),
            ("# ### {#id}", 2, "{#id}"),
            ("# ###    {#id}", 2, "{#id}"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("blk_cnt.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection::at(cursor);
            press(&mut editor, KeyCode::Char('1'), KeyModifiers::CONTROL);
            assert_eq!(editor.tabs[0].document.source(), expected, "{initial:?}");
        }
    }
}
