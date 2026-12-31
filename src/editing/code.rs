use std::ops::Range;

use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNode;
use md_syntax::InlineNodeKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;

use super::EditDelta;
use super::EditOp;
use super::doc::BlockSlice;
use super::doc::EditableBlock;
use super::doc::RefDefsIndex;
use super::doc::TableCellContext;
use super::doc::body_start;
use super::doc::collect_editable_blocks;
use super::doc::crosses_inline_span;
use super::doc::enclosing_open_bracket;
use super::doc::exact_inline_match;
use super::doc::find_enclosing_shortcut_label;
use super::doc::innermost_enclosing_inline;
use super::doc::is_escaped_at;
use super::doc::local_block_context;
use super::doc::needs_leading_backslash_escape;
use super::doc::neighbor_style_signature;
use super::doc::noop_edit;
use super::doc::overlapping_code_spans;
use super::doc::overlaps_atomic_interior;
use super::doc::overlaps_inline_delimiter;
use super::doc::preserve_ref_link;
use super::doc::surrounding_code_span;
use super::doc::trim_range;
use super::doc::would_create_frontmatter;
use super::inline::toggle_inline;
use crate::selection::Selection;

pub fn toggle_code(
    source: &str,
    tree: &DocumentTree,
    selection: Selection,
) -> EditOp {
    let range = selection.range();
    let body_start = body_start(tree);
    if range.is_empty() {
        return toggle_inline(source, tree, selection, "`");
    }
    if range.end <= body_start {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let clipped = range.start.max(body_start)..range.end;
    let trimmed = trim_range(source, &clipped);
    if trimmed.is_empty() {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }

    // Format each inline block separately when selection spans multiple
    // paragraphs, list items, or footnote definitions.
    let blocks = collect_editable_blocks(tree, source, &clipped);
    if blocks.is_empty() {
        return EditOp {
            range: range.start..range.start,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let ref_defs = RefDefsIndex::from_tree(tree);
    if blocks.len() >= 2 {
        return toggle_code_blocks(source, body_start, selection, &blocks, &ref_defs);
    }
    let block = &blocks[0];
    let ctx = BlockSlice {
        source,
        body_start,
        span: &block.full_span,
        table_cell: block.table_cell,
        inlines: &block.inlines,
        ref_defs: &ref_defs,
    };
    if block.target != trimmed {
        if is_escaped_at(source, trimmed.start)
            && block.target.start + 1 == trimmed.start
            && block.target.end == trimmed.end
        {
            return toggle_code_single(ctx, &block.target, &trimmed);
        }
        return toggle_code_single(ctx, &block.target, &block.target);
    }
    toggle_code_single(ctx, &clipped, &trimmed)
}

fn toggle_code_single(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
) -> EditOp {
    let op = toggle_code_single_inner(ctx, range, trimmed);
    preserve_ref_link(ctx.source, op, Some(ctx.inlines))
}

fn is_parsed_code_span(
    range: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    exact_inline_match(inlines, range, |n| {
        matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
    })
    .is_some()
}

fn toggle_code_single_inner(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    trimmed: &Range<usize>,
) -> EditOp {
    let source = ctx.source;
    let selected = &source[range.clone()];

    // Unwrap only if the selection is an actual parsed code span in `source`,
    // not literal backticks inside a larger multi-backtick code span.
    if is_parsed_code_span(range, ctx.inlines)
        && let Some(unwrapped) = unwrap_code_span(selected)
    {
        return unwrap_code_span_in_context(ctx, range, range, unwrapped);
    }

    // Unwrap if a single parsed code span in `source` encloses this selection.
    if let Some((outer, _)) = surrounding_code_span(source, range, ctx.inlines) {
        return unwrap_code_span_in_context(ctx, range, &outer, selected);
    }

    let inner = &source[trimmed.clone()];
    if is_parsed_code_span(trimmed, ctx.inlines)
        && let Some(unwrapped) = unwrap_code_span(inner)
    {
        return unwrap_code_span_in_context(ctx, range, trimmed, unwrapped);
    }
    if let Some((outer, _)) = surrounding_code_span(source, trimmed, ctx.inlines) {
        return unwrap_code_span_in_context(ctx, range, &outer, inner);
    }

    if let Some(op) = split_or_merge_code_span(ctx, range, trimmed) {
        return op;
    }
    if overlaps_atomic_interior(trimmed, ctx.inlines)
        || overlaps_atomic_interior(range, ctx.inlines)
        || overlaps_inline_delimiter(trimmed, ctx.inlines)
        || overlaps_inline_delimiter(range, ctx.inlines)
        || crosses_inline_span(trimmed, ctx.inlines)
    {
        return noop_edit(range);
    }

    let edit_target = if is_escaped_at(source, trimmed.start)
        && range.start + 1 == trimmed.start
        && range.end == trimmed.end
    {
        range
    } else {
        trimmed
    };
    let wrap_inner = &source[trimmed.clone()];
    let Some((replacement, prefix_len, pad)) = wrap_code_in_context(ctx, edit_target, wrap_inner)
    else {
        return noop_edit(range);
    };
    EditOp::single(
        edit_target.clone(),
        replacement,
        Selection {
            anchor: edit_target.start + prefix_len + pad,
            cursor: edit_target.start + prefix_len + pad + wrap_inner.len(),
            drag_reveal: None,
        },
    )
}

/// Returns `(ctx_range, prefix, suffix)` for validating an edit inside a GFM
/// table cell. Rows without a leading `|` before cell 0 use a pipe-less
/// two-column synthetic table so block markers exposed at cell 0 (such as `- `
/// or `# `) still interrupt the row just as in the real document.
fn table_probe_framing(
    block: BlockSlice<'_>,
    table_cell: TableCellContext,
    edit_range: &Range<usize>,
) -> (Range<usize>, &'static str, &'static str) {
    let source = block.source;
    let span = block.span.start.min(edit_range.start)..block.span.end.max(edit_range.end);
    let touching_pipe = source.as_bytes().get(span.end) == Some(&b'|');
    if table_cell.has_pipe_before_cell {
        let suffix = if touching_pipe { "|\n" } else { " |\n" };
        (span, "| a |\n| - |\n| ", suffix)
    } else {
        let row_start = table_cell.row_start.min(span.start);
        let before_cell = &source[row_start..span.start];
        let ctx_start = if !before_cell.is_empty()
            && before_cell.len() <= 3
            && before_cell.bytes().all(|b| b == b' ')
        {
            row_start
        } else {
            span.start
        };
        let suffix = if touching_pipe { "|b\n" } else { " |b\n" };
        (ctx_start..span.end, "a|b\n-|-\n", suffix)
    }
}

fn unwrap_candidates(
    raw: &str,
    block: BlockSlice<'_>,
    table_bs_before_pipe: bool,
    allow_raw: bool,
) -> Vec<String> {
    let in_table = block.in_table();
    let escape_source: std::borrow::Cow<'_, str> = if in_table && raw.contains("\\|") {
        std::borrow::Cow::Owned(raw.replace("\\|", "|"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let esc_min = escape_markdown_literal(&escape_source, in_table, false);
    let esc_all = escape_markdown_literal(&escape_source, in_table, true);
    let mut out = Vec::with_capacity(6);
    if allow_raw {
        out.push(raw.to_owned());
        if table_bs_before_pipe && let Some(head) = raw.strip_suffix('\\') {
            out.push(format!("{head}&#92;"));
        }
    }
    out.push(esc_min);
    if table_bs_before_pipe && let Some(head) = escape_source.strip_suffix('\\') {
        out.push(format!(
            "{}&#92;",
            escape_markdown_literal(head, in_table, false)
        ));
    }
    out.push(esc_all);
    if table_bs_before_pipe && let Some(head) = escape_source.strip_suffix('\\') {
        out.push(format!(
            "{}&#92;",
            escape_markdown_literal(head, in_table, true)
        ));
    }
    out
}

fn code_wrap_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    code_range: &Range<usize>,
) -> bool {
    let source = block.source;
    if would_create_frontmatter(source, block.body_start, edit_range, replacement) {
        return false;
    }
    let (ctx, prefix, suffix) = if let Some(table_cell) = block.table_cell {
        table_probe_framing(block, table_cell, edit_range)
    } else {
        let (r, p) = local_block_context(block, edit_range);
        (r, p, "")
    };
    let mut before = String::with_capacity(prefix.len() + ctx.len() + suffix.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(suffix);

    let enclosing_rl = find_enclosing_shortcut_label(block.inlines, edit_range);
    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + suffix.len() + 16);
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    if let Some(rl) = enclosing_rl {
        after.push_str(&source[edit_range.end..rl.close_bracket]);
        after.push_str("][");
        after.push_str(&source[rl.key.clone()]);
        after.push(']');
        after.push_str(&source[rl.full.end..ctx.end]);
    } else {
        after.push_str(&source[edit_range.end..ctx.end]);
    }
    after.push_str(suffix);

    let local_code =
        code_range.start - ctx.start + prefix.len()..code_range.end - ctx.start + prefix.len();
    let after_tree = block.ref_defs.parse(&after);
    let mut saw_code = false;
    let mut saw_code_block = false;
    let mut scan_inlines = |inlines: &InlineList| {
        for inl in inlines.walk() {
            if matches!(inl.kind(), InlineNodeKind::CodeSpan { .. })
                && (inl.range().start()..inl.range().end()) == local_code
            {
                saw_code = true;
            }
        }
    };
    for b in after_tree.root().walk() {
        match b.kind() {
            SyntaxKind::CodeBlock => saw_code_block = true,
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = b.inlines() {
                    scan_inlines(&inlines);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = b.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = b.table_cell_inlines(col) {
                        scan_inlines(&inlines);
                    }
                }
            }
            _ => {}
        }
    }
    if saw_code_block || !saw_code {
        return false;
    }
    let before_tree = block.ref_defs.parse(&before);
    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let lead_bs = usize::from(
        replacement.starts_with('\\') && needs_leading_backslash_escape(source, edit_range.start),
    );
    let local_after_edit = local_edit_start + lead_bs..local_edit_start + replacement.len();
    neighbor_style_signature(&before, &before_tree, &local_before_edit)
        == neighbor_style_signature(&after, &after_tree, &local_after_edit)
}

fn wrap_code_in_context(
    ctx: BlockSlice<'_>,
    range: &Range<usize>,
    inner: &str,
) -> Option<(String, usize, usize)> {
    let lead_bs = usize::from(needs_leading_backslash_escape(ctx.source, range.start));
    let (wrapped, fence_len, pad) = wrap_code_span(inner);
    let replacement = if lead_bs > 0 {
        format!("\\{wrapped}")
    } else {
        wrapped
    };
    let code_range = range.start + lead_bs..range.start + replacement.len();
    if code_wrap_valid_in_context(ctx, range, &replacement, &code_range) {
        Some((replacement, lead_bs + fence_len, pad))
    } else {
        None
    }
}

fn code_span_literal_text(
    raw: &str,
    in_table: bool,
) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && in_table && chars.peek() == Some(&'|') {
            chars.next();
            out.push('|');
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn looks_like_html_entity(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('&') else {
        return false;
    };
    let Some(semi) = rest.bytes().take(33).position(|b| b == b';') else {
        return false;
    };
    let body = &rest[..semi];
    if let Some(num) = body.strip_prefix('#') {
        if let Some(hex) = num.strip_prefix(['x', 'X']) {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
        }
    } else {
        body.len() >= 2
            && body.as_bytes()[0].is_ascii_alphabetic()
            && body.bytes().all(|b| b.is_ascii_alphanumeric())
    }
}

fn escape_markdown_literal(
    raw: &str,
    in_table: bool,
    escape_all_punct: bool,
) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    if escape_all_punct {
        for ch in raw.chars() {
            if ch.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(ch);
        }
        return out;
    }

    let bytes = raw.as_bytes();
    let mut at_line_start = true;
    let mut order_delim_at: Option<usize> = None;
    for (i, ch) in raw.char_indices() {
        if ch == '\n' || ch == '\r' {
            out.push(ch);
            at_line_start = true;
            order_delim_at = None;
            continue;
        }
        if at_line_start && matches!(ch, ' ' | '\t') {
            out.push(ch);
            continue;
        }
        if at_line_start {
            at_line_start = false;
            let rest = &raw[i..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if (1..=9).contains(&digits)
                && rest
                    .as_bytes()
                    .get(digits)
                    .is_some_and(|&b| b == b'.' || b == b')')
            {
                order_delim_at = Some(i + digits);
            }
            if matches!(ch, '#' | '-' | '+' | '=' | '>') {
                out.push('\\');
                out.push(ch);
                continue;
            }
        }
        if order_delim_at == Some(i) {
            order_delim_at = None;
            out.push('\\');
            out.push(ch);
            continue;
        }
        let needs_escape = match ch {
            '\\' | '*' | '_' | '~' | '`' | '[' | ']' | '<' => true,
            '&' => looks_like_html_entity(&raw[i..]),
            '!' => bytes.get(i + 1) == Some(&b'['),
            '|' => in_table,
            '#' => {
                let tail = &raw[i..];
                let line_tail = tail.split(['\r', '\n']).next().unwrap_or(tail);
                line_tail
                    .trim_end_matches([' ', '\t'])
                    .bytes()
                    .all(|b| b == b'#')
            }
            _ => false,
        };
        if needs_escape {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn block_skeleton(tree: &DocumentTree) -> Vec<u8> {
    enum Step {
        Block(SyntaxNode),
        Item(SyntaxNode),
        Inlines(InlineList),
        Inline(InlineNode),
        Tag(u8),
    }

    let mut out = Vec::new();
    let mut stack: Vec<Step> = tree
        .root()
        .children()
        .into_iter()
        .rev()
        .map(Step::Block)
        .collect();
    while let Some(step) = stack.pop() {
        match step {
            Step::Tag(code) => out.push(code),
            Step::Item(item) => {
                out.push(28);
                stack.push(Step::Tag(29));
                stack.extend(item.children().into_iter().rev().map(Step::Block));
                if item
                    .list_item_info()
                    .is_some_and(|info| info.task.is_some())
                {
                    stack.push(Step::Tag(41));
                }
            }
            Step::Inlines(inlines) => {
                stack.extend(inlines.iter().rev().map(Step::Inline));
            }
            Step::Inline(inl) => match inl.kind() {
                InlineNodeKind::Link {
                    kind: md_syntax::LinkKind::ExtendedAutolink,
                    ..
                } => {
                    stack.extend(inl.children().rev().map(Step::Inline));
                }
                InlineNodeKind::Link { .. } => {
                    out.push(42);
                    stack.push(Step::Tag(43));
                    stack.extend(inl.children().rev().map(Step::Inline));
                }
                InlineNodeKind::Image { .. } => {
                    out.push(44);
                    stack.push(Step::Tag(45));
                    stack.extend(inl.children().rev().map(Step::Inline));
                }
                InlineNodeKind::Emphasis { .. }
                | InlineNodeKind::Strong { .. }
                | InlineNodeKind::Strikethrough { .. }
                | InlineNodeKind::Insert
                | InlineNodeKind::Highlight
                | InlineNodeKind::Superscript
                | InlineNodeKind::Subscript => {
                    stack.extend(inl.children().rev().map(Step::Inline));
                }
                _ => {}
            },
            Step::Block(block) => match block.kind() {
                SyntaxKind::Paragraph => {
                    out.push(1);
                    stack.push(Step::Tag(2));
                    if let Some(inlines) = block.inlines() {
                        stack.push(Step::Inlines(inlines));
                    }
                }
                SyntaxKind::Heading => {
                    let level = block.heading_info().map_or(1, |h| h.level.as_u8());
                    out.push(10 + level);
                    stack.push(Step::Tag(19));
                    if let Some(inlines) = block.inlines() {
                        stack.push(Step::Inlines(inlines));
                    }
                }
                SyntaxKind::BlockQuote => {
                    out.push(20);
                    stack.push(Step::Tag(21));
                    stack.extend(block.children().into_iter().rev().map(Step::Block));
                }
                SyntaxKind::CodeBlock => {
                    out.push(22);
                    out.push(23);
                }
                SyntaxKind::HtmlBlock => {
                    out.push(24);
                    out.push(25);
                }
                SyntaxKind::List => {
                    out.push(26);
                    stack.push(Step::Tag(27));
                    stack.extend(block.children().into_iter().rev().map(Step::Item));
                }
                SyntaxKind::FootnoteDefinition => {
                    out.push(30);
                    stack.push(Step::Tag(31));
                    stack.extend(block.children().into_iter().rev().map(Step::Block));
                }
                SyntaxKind::Table => {
                    out.push(32);
                    stack.push(Step::Tag(33));
                    let rows = block.children();
                    if let Some((header, body_rows)) = rows.split_first() {
                        for row in body_rows.iter().rev() {
                            stack.push(Step::Tag(37));
                            let cell_count = row.table_row_info().map_or(0, |info| info.cell_count);
                            for col in (0..cell_count).rev() {
                                stack.push(Step::Tag(39));
                                if let Some(inlines) = row.table_cell_inlines(col) {
                                    stack.push(Step::Inlines(inlines));
                                }
                                stack.push(Step::Tag(38));
                            }
                            stack.push(Step::Tag(36));
                        }
                        stack.push(Step::Tag(35));
                        let cell_count = header.table_row_info().map_or(0, |info| info.cell_count);
                        for col in (0..cell_count).rev() {
                            stack.push(Step::Tag(39));
                            if let Some(inlines) = header.table_cell_inlines(col) {
                                stack.push(Step::Inlines(inlines));
                            }
                            stack.push(Step::Tag(38));
                        }
                        stack.push(Step::Tag(34));
                    }
                }
                SyntaxKind::ThematicBreak => out.push(40),
                SyntaxKind::LinkDefinition => out.push(46),
                SyntaxKind::Frontmatter => out.push(47),
                SyntaxKind::Document | SyntaxKind::ListItem | SyntaxKind::TableRow => {}
            },
        }
    }
    out
}

fn has_unescaped_pipe(s: &str) -> bool {
    for (i, ch) in s.char_indices() {
        if ch == '|' && !is_escaped_at(s, i) {
            return true;
        }
    }
    false
}

fn code_unwrap_valid_in_context(
    block: BlockSlice<'_>,
    edit_range: &Range<usize>,
    replacement: &str,
    mid_rel: &Range<usize>,
    expected_literal: &str,
) -> bool {
    if block.in_table()
        && (has_unescaped_pipe(&replacement[mid_rel.clone()])
            || (replacement.ends_with('\\')
                && block.source.as_bytes().get(edit_range.end) == Some(&b'|')))
    {
        return false;
    }

    let source = block.source;
    if would_create_frontmatter(source, block.body_start, edit_range, replacement) {
        return false;
    }
    let (ctx, prefix, suffix) = if let Some(table_cell) = block.table_cell {
        table_probe_framing(block, table_cell, edit_range)
    } else {
        let (r, p) = local_block_context(block, edit_range);
        (r, p, "")
    };
    let mut before = String::with_capacity(prefix.len() + ctx.len() + suffix.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(suffix);

    let enclosing_rl = find_enclosing_shortcut_label(block.inlines, edit_range);
    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + suffix.len() + 16);
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    if let Some(rl) = enclosing_rl {
        after.push_str(&source[edit_range.end..rl.close_bracket]);
        after.push_str("][");
        after.push_str(&source[rl.key.clone()]);
        after.push(']');
        after.push_str(&source[rl.full.end..ctx.end]);
    } else {
        after.push_str(&source[edit_range.end..ctx.end]);
    }
    after.push_str(suffix);

    let before_tree = block.ref_defs.parse(&before);
    let after_tree = block.ref_defs.parse(&after);
    if block_skeleton(&before_tree) != block_skeleton(&after_tree) {
        return false;
    }

    let local_edit_start = edit_range.start - ctx.start + prefix.len();
    let local_before_edit = local_edit_start..edit_range.end - ctx.start + prefix.len();
    let local_after_edit = local_edit_start..local_edit_start + replacement.len();
    let local_check = local_edit_start + mid_rel.start..local_edit_start + mid_rel.end;

    let mut rendered = String::with_capacity(expected_literal.len());
    let mut invalid = false;

    let check_inlines = |inlines: &InlineList, invalid: &mut bool, rendered: &mut String| {
        for inl in inlines.walk() {
            if *invalid {
                return;
            }
            let r = inl.range().start()..inl.range().end();
            let overlaps = r.start < local_check.end && r.end > local_check.start;
            if !overlaps {
                continue;
            }
            let strictly_encloses = r.start < local_check.start && r.end > local_check.end;
            match inl.kind() {
                InlineNodeKind::Emphasis { .. }
                | InlineNodeKind::Strong { .. }
                | InlineNodeKind::Strikethrough { .. }
                | InlineNodeKind::Insert
                | InlineNodeKind::Highlight
                | InlineNodeKind::Superscript
                | InlineNodeKind::Subscript
                | InlineNodeKind::Link { .. }
                | InlineNodeKind::Image { .. } => {
                    if !strictly_encloses {
                        *invalid = true;
                    }
                }
                InlineNodeKind::CodeSpan { .. }
                | InlineNodeKind::InlineHtml
                | InlineNodeKind::FootnoteReference { .. }
                | InlineNodeKind::InlineMath { .. }
                | InlineNodeKind::DisplayMath { .. }
                | InlineNodeKind::HardBreak { .. } => *invalid = true,
                InlineNodeKind::Text => {
                    let s = local_check.start.max(r.start);
                    let e = local_check.end.min(r.end);
                    rendered.push_str(&after[s..e]);
                }
                InlineNodeKind::Escape { ch } => {
                    if r.start >= local_check.start && r.end <= local_check.end {
                        rendered.push(*ch);
                    } else {
                        *invalid = true;
                    }
                }
                InlineNodeKind::Entity { decoded } => {
                    if r.start >= local_check.start && r.end <= local_check.end {
                        rendered.push_str(decoded);
                    } else {
                        *invalid = true;
                    }
                }
                InlineNodeKind::SoftBreak
                    if r.start >= local_check.start && r.end <= local_check.end =>
                {
                    rendered.push(' ');
                }
                InlineNodeKind::SoftBreak => {}
            }
        }
    };

    for b in after_tree.root().walk() {
        if invalid {
            break;
        }
        match b.kind() {
            SyntaxKind::HtmlBlock
                if b.range().start() < local_check.end && b.range().end() > local_check.start =>
            {
                invalid = true;
            }
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = b.inlines() {
                    check_inlines(&inlines, &mut invalid, &mut rendered);
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = b.table_row_info().map_or(0, |info| info.cell_count);
                for col in 0..cell_count {
                    if let Some(inlines) = b.table_cell_inlines(col) {
                        check_inlines(&inlines, &mut invalid, &mut rendered);
                    }
                }
            }
            _ => {}
        }
    }

    if invalid || rendered != expected_literal {
        return false;
    }
    neighbor_style_signature(&before, &before_tree, &local_before_edit)
        == neighbor_style_signature(&after, &after_tree, &local_after_edit)
}

fn unwrap_code_span_in_context(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    outer: &Range<usize>,
    raw: &str,
) -> EditOp {
    let in_table = ctx.in_table();
    let expected = code_span_literal_text(raw, in_table);
    let escape_source: std::borrow::Cow<'_, str> = if in_table && raw.contains("\\|") {
        std::borrow::Cow::Owned(raw.replace("\\|", "|"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let may_resolve_ref = raw.contains('[') && raw.contains(']') && ctx.source.contains("]:");
    let table_bs_before_pipe =
        in_table && raw.ends_with('\\') && ctx.source.as_bytes().get(outer.end) == Some(&b'|');
    let candidates = unwrap_candidates(raw, ctx, table_bs_before_pipe, !may_resolve_ref);
    for candidate in candidates {
        let rel = 0..candidate.len();
        if code_unwrap_valid_in_context(ctx, outer, &candidate, &rel, &expected) {
            return EditOp {
                range: outer.clone(),
                replacement: candidate.clone(),
                selection: Selection {
                    anchor: outer.start,
                    cursor: outer.start + candidate.len(),
                    drag_reveal: None,
                },
                deltas: None,
            };
        }
    }
    // Removing inline code inside literal brackets (such as `[`foo`]` when
    // `[foo]: target.md` exists) can turn literal text into a reference link.
    // Retry escaping the enclosing `[` so literal brackets stay intact.
    if !ctx.ref_defs.is_empty()
        && let Some(open) = enclosing_open_bracket(ctx, outer.start)
    {
        let edit_range = open..outer.end;
        let prefix_inner = &ctx.source[open + 1..outer.start];
        let retry = [
            raw.to_owned(),
            escape_markdown_literal(&escape_source, in_table, false),
            escape_markdown_literal(&escape_source, in_table, true),
        ];
        for cand in retry {
            let replacement = format!("\\[{prefix_inner}{cand}");
            let mid_start = 2 + prefix_inner.len();
            let mid_rel = mid_start..mid_start + cand.len();
            if code_unwrap_valid_in_context(ctx, &edit_range, &replacement, &mid_rel, &expected) {
                return EditOp {
                    range: edit_range,
                    replacement,
                    selection: Selection {
                        anchor: open + mid_rel.start,
                        cursor: open + mid_rel.end,
                        drag_reveal: None,
                    },
                    deltas: None,
                };
            }
        }
    }
    noop_edit(orig_range)
}

fn split_or_merge_code_span(
    ctx: BlockSlice<'_>,
    orig_range: &Range<usize>,
    trimmed: &Range<usize>,
) -> Option<EditOp> {
    let source = ctx.source;
    // Check if `trimmed` is inside a single existing code span.
    if let Some(code_node) = innermost_enclosing_inline(ctx.inlines, trimmed, 2, |n| {
        matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
    }) {
        let code_range = code_node.range().start()..code_node.range().end();
        let raw = &source[code_range.clone()];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        if ticks == 0 || raw.len() < 2 * ticks {
            return Some(noop_edit(orig_range));
        }
        let inner_start = code_range.start + ticks;
        let inner_end = code_range.end - ticks;
        let has_pad = inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        let content_start = inner_start + pad;
        let content_end = inner_end - pad;
        let sel_start = trimmed.start.max(content_start);
        let sel_end = trimmed.end.min(content_end);
        if sel_start >= sel_end {
            return Some(noop_edit(orig_range));
        }
        if sel_start == content_start && sel_end == content_end {
            let content = &source[content_start..content_end];
            return Some(unwrap_code_span_in_context(
                ctx,
                orig_range,
                &code_range,
                content,
            ));
        }
        let left_raw = &source[content_start..sel_start];
        let mid = &source[sel_start..sel_end];
        let right_raw = &source[sel_end..content_end];
        let left_core = left_raw.trim_end();
        let left_ws = &left_raw[left_core.len()..];
        let right_core = right_raw.trim_start();
        let right_ws = &right_raw[..right_raw.len() - right_core.len()];
        let mut prefix_part = String::new();
        if !left_core.is_empty() {
            let (w, _, _) = wrap_code_span(left_core);
            prefix_part.push_str(&w);
        }
        prefix_part.push_str(left_ws);
        let mut suffix_part = String::new();
        suffix_part.push_str(right_ws);
        if !right_core.is_empty() {
            let (w, _, _) = wrap_code_span(right_core);
            suffix_part.push_str(&w);
        }
        let expected = code_span_literal_text(mid, ctx.in_table());
        let may_resolve_ref = mid.contains('[') && mid.contains(']') && source.contains("]:");
        let table_bs_before_pipe = suffix_part.is_empty()
            && ctx.in_table()
            && mid.ends_with('\\')
            && source.as_bytes().get(code_range.end) == Some(&b'|');
        let candidates = unwrap_candidates(mid, ctx, table_bs_before_pipe, !may_resolve_ref);
        for mid_cand in &candidates {
            let mut out =
                String::with_capacity(prefix_part.len() + mid_cand.len() + suffix_part.len());
            out.push_str(&prefix_part);
            let mid_rel_start = out.len();
            out.push_str(mid_cand);
            let mid_rel_end = out.len();
            out.push_str(&suffix_part);
            if code_unwrap_valid_in_context(
                ctx,
                &code_range,
                &out,
                &(mid_rel_start..mid_rel_end),
                &expected,
            ) {
                let mid_start = code_range.start + mid_rel_start;
                return Some(EditOp {
                    range: code_range,
                    replacement: out,
                    selection: Selection {
                        anchor: mid_start,
                        cursor: mid_start + mid_cand.len(),
                        drag_reveal: None,
                    },
                    deltas: None,
                });
            }
        }
        return Some(noop_edit(orig_range));
    }

    // Check if `trimmed` touches or partially straddles existing code spans at
    // its endpoints. Leave code spans strictly contained inside `trimmed`
    // alone so wrapping `"code with `ticks` inside"` keeps the inner backticks.
    let overlapping: Vec<Range<usize>> = overlapping_code_spans(ctx.inlines, trimmed, true)
        .into_iter()
        .filter(|c| {
            (c.start < trimmed.start && c.end >= trimmed.start)
                || (c.start <= trimmed.end && c.end > trimmed.end)
        })
        .collect();
    if overlapping.is_empty() {
        return None;
    }
    let union_start = trimmed.start.min(overlapping[0].start);
    let union_end = trimmed.end.max(overlapping[overlapping.len() - 1].end);
    let union = union_start..union_end;
    if overlaps_atomic_interior(&union, ctx.inlines)
        || overlaps_inline_delimiter(&union, ctx.inlines)
        || crosses_inline_span(&union, ctx.inlines)
    {
        return Some(noop_edit(orig_range));
    }
    let mut merged = String::with_capacity(union_end - union_start);
    let mut pos = union_start;
    let mut sel_start = None;
    let mut sel_end = None;
    for c in &overlapping {
        if c.start > pos {
            if sel_start.is_none() && pos <= trimmed.start && trimmed.start < c.start {
                sel_start = Some(merged.len() + (trimmed.start - pos));
            }
            if sel_end.is_none() && pos <= trimmed.end && trimmed.end < c.start {
                sel_end = Some(merged.len() + (trimmed.end - pos));
            }
            merged.push_str(&source[pos..c.start]);
        }
        let raw = &source[c.start..c.end];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        let inner_start = c.start + ticks;
        let inner_end = c.end.saturating_sub(ticks);
        let has_pad = ticks > 0
            && inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        let (content_start, content_end) = if ticks > 0 && inner_start + pad <= inner_end - pad {
            (inner_start + pad, inner_end - pad)
        } else {
            (c.start, c.end)
        };
        let unwrapped = &source[content_start..content_end];
        if sel_start.is_none() && trimmed.start <= c.end {
            let clamped = trimmed.start.clamp(content_start, content_end);
            sel_start = Some(merged.len() + (clamped - content_start));
        }
        if sel_end.is_none() && trimmed.end <= c.end {
            let clamped = trimmed.end.clamp(content_start, content_end);
            sel_end = Some(merged.len() + (clamped - content_start));
        }
        merged.push_str(unwrapped);
        pos = c.end;
    }
    if pos < union_end {
        if sel_start.is_none() && pos <= trimmed.start && trimmed.start <= union_end {
            sel_start = Some(merged.len() + (trimmed.start - pos));
        }
        if sel_end.is_none() && pos <= trimmed.end && trimmed.end <= union_end {
            sel_end = Some(merged.len() + (trimmed.end - pos));
        }
        merged.push_str(&source[pos..union_end]);
    }
    let Some((replacement, prefix_len, pad)) = wrap_code_in_context(ctx, &union, &merged) else {
        return Some(noop_edit(orig_range));
    };
    let mapped_start = sel_start.unwrap_or(0);
    let mapped_end = sel_end.unwrap_or(merged.len()).max(mapped_start);
    Some(EditOp {
        range: union,
        replacement,
        selection: Selection {
            anchor: union_start + prefix_len + pad + mapped_start,
            cursor: union_start + prefix_len + pad + mapped_end,
            drag_reveal: None,
        },
        deltas: None,
    })
}

fn wrap_code_span(text: &str) -> (String, usize, usize) {
    let fence_len = max_backtick_run(text) + 1;
    let fence = "`".repeat(fence_len);
    let needs_pad = text.starts_with('`')
        || text.ends_with('`')
        || (text.starts_with(' ') && text.ends_with(' ') && text.bytes().any(|b| b != b' '));
    let pad = usize::from(needs_pad);
    let wrapped = if needs_pad {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    };
    (wrapped, fence_len, pad)
}

fn toggle_code_blocks(
    source: &str,
    body_start: usize,
    selection: Selection,
    blocks: &[EditableBlock],
    ref_defs: &RefDefsIndex,
) -> EditOp {
    let all_code = blocks.iter().all(|block| {
        let b = &block.target;
        is_parsed_code_span(b, &block.inlines)
            || surrounding_code_span(source, b, &block.inlines).is_some()
            || innermost_enclosing_inline(&block.inlines, b, 2, |n| {
                matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
            })
            .is_some()
    });

    let mut edits: Vec<(Range<usize>, String)> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let b = &block.target;
        let ctx = BlockSlice {
            source,
            body_start,
            span: &block.full_span,
            table_cell: block.table_cell,
            inlines: &block.inlines,
            ref_defs,
        };
        if all_code {
            let op = toggle_code_single(ctx, b, b);
            edits.push((op.range, op.replacement));
        } else if is_parsed_code_span(b, &block.inlines)
            || innermost_enclosing_inline(&block.inlines, b, 2, |n| {
                matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
            })
            .is_some()
        {
            // Already formatted inside an existing code span.
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if let Some(op) = split_or_merge_code_span(ctx, b, b) {
            let op = preserve_ref_link(source, op, Some(&block.inlines));
            edits.push((op.range, op.replacement));
        } else if overlaps_atomic_interior(b, &block.inlines)
            || overlaps_inline_delimiter(b, &block.inlines)
            || crosses_inline_span(b, &block.inlines)
        {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        } else if let Some((wrapped, _, _)) = wrap_code_in_context(ctx, b, &source[b.clone()]) {
            let op = preserve_ref_link(
                source,
                EditOp {
                    range: b.clone(),
                    replacement: wrapped,
                    selection: Selection::at(b.start),
                    deltas: None,
                },
                Some(&block.inlines),
            );
            edits.push((op.range, op.replacement));
        } else {
            edits.push((b.clone(), source[b.clone()].to_owned()));
        }
    }

    let first_block = &blocks.first().expect("non-empty blocks").target;
    let last_block = &blocks.last().expect("non-empty blocks").target;
    let span_start = edits
        .iter()
        .map(|(r, _)| r.start)
        .min()
        .unwrap_or(first_block.start)
        .min(first_block.start);
    let span_end = edits
        .iter()
        .map(|(r, _)| r.end)
        .max()
        .unwrap_or(last_block.end)
        .max(last_block.end);
    let span = span_start..span_end;
    let mut out = String::with_capacity(span.len() + blocks.len() * 4);
    let mut deltas = Vec::with_capacity(edits.len());
    let mut cursor = span.start;
    for (r, repl) in edits {
        if r.start < cursor {
            continue;
        }
        out.push_str(&source[cursor..r.start]);
        out.push_str(&repl);
        if repl != source[r.clone()] {
            deltas.push(EditDelta {
                start: r.start,
                removed_len: r.len(),
                inserted_len: repl.len(),
            });
        }
        cursor = r.end;
    }
    out.push_str(&source[cursor..span.end]);
    if would_create_frontmatter(source, body_start, &span, &out) {
        let r = selection.range();
        return EditOp {
            range: r.start..r.start,
            replacement: String::new(),
            selection,
            deltas: None,
        };
    }
    let next_end = span.start + out.len();
    EditOp {
        range: span.clone(),
        replacement: out,
        selection: Selection {
            anchor: span.start,
            cursor: next_end,
            drag_reveal: None,
        },
        deltas: Some(deltas),
    }
}

fn max_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn contains_exact_backtick_run(
    text: &str,
    target: usize,
) -> bool {
    let mut current = 0;
    for b in text.bytes() {
        if b == b'`' {
            current += 1;
        } else {
            if current == target {
                return true;
            }
            current = 0;
        }
    }
    current == target
}

fn unwrap_code_span(selected: &str) -> Option<&str> {
    let left = selected.bytes().take_while(|&b| b == b'`').count();
    let right = selected.bytes().rev().take_while(|&b| b == b'`').count();
    if left == 0 || left != right || selected.len() < 2 * left {
        return None;
    }
    if left == selected.len() {
        return (left == 2).then_some("");
    }
    let inner = &selected[left..selected.len() - right];
    if contains_exact_backtick_run(inner, left) {
        return None;
    }
    if inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && inner.bytes().any(|b| b != b' ')
    {
        Some(&inner[1..inner.len() - 1])
    } else {
        Some(inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use md_syntax::InlineNodeKind;
    use md_syntax::SyntaxKind;

    use crate::document::Document;
    use crate::markdown::Target;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn ctrl_e_chooses_longer_backtick_delimiter_for_embedded_backticks() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 5. Ctrl-E chooses a longer backtick delimiter when selection contains
        //    backticks.
        let raw = "code with `ticks` inside";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("ticks.md".into(), Document::new(raw.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: raw.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "``code with `ticks` inside``"
        );
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "code with \\`ticks\\` inside"
        );
    }

    #[test]
    fn ctrl_e_on_separator_between_code_spans_does_not_fuse_them() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Ctrl-E on separator between two separate code spans does not fuse
        //    them.
        let sep_code = "`one` and `two`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("sc.md".into(), Document::new(sep_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 5,
            cursor: 10,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`one` `and` `two`");
    }

    #[test]
    fn ctrl_e_across_paragraphs_formats_each_paragraph_separately() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 3. Ctrl-E across paragraphs formats each paragraph as its own code
        //    span and unwraps back.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "pc.md".into(),
                Document::new("first\n\nsecond".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`first`\n\n`second`");
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "first\n\nsecond");
    }

    #[test]
    fn multiblock_ctrl_e_preserves_existing_code_span_boundaries() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Multi-block Ctrl-E preserves existing code-span boundaries.
        let multi_code = "`hello world`\n\nsecond";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mc.md".into(), Document::new(multi_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: multi_code.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello world`\n\n`second`"
        );

        let straddle_code = "`hello` world\n\nsecond";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sc.md".into(),
                Document::new(straddle_code.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: straddle_code.len(),
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello world`\n\n`second`"
        );

        let both_code = "`hello world`\n\n`foo bar`";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("bc.md".into(), Document::new(both_code.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 7,
            cursor: 19,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].document.source(),
            "`hello` world\n\nfoo `bar`"
        );
    }

    #[test]
    fn literal_backticks_inside_multi_backtick_code_span_not_unwrapped() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Literal backticks inside a multi-backtick code span are not
        //    unwrapped as a separate code span.
        let nested = "``a `hi` b``";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("nc.md".into(), Document::new(nested.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 4,
            cursor: 8,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let after_code = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_code, "`a` \\`hi\\` `b`");
        let tree =
            md_syntax::DocumentTree::from_str(&after_code, crate::markdown::md_syntax_options());
        let mut visible = String::new();
        let mut codes = Vec::new();
        for b in tree.root().walk() {
            if b.kind() == SyntaxKind::Paragraph
                && let Some(inlines) = b.inlines()
            {
                for inl in inlines.walk() {
                    match inl.kind() {
                        InlineNodeKind::CodeSpan { value, .. } => {
                            visible.push_str(value);
                            codes.push(value.to_string());
                        }
                        InlineNodeKind::Text => visible.push_str(inl.range().slice(&after_code)),
                        InlineNodeKind::Escape { ch } => visible.push(*ch),
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(visible, "a `hi` b");
        assert_eq!(codes, vec!["a", "b"]);
    }

    #[test]
    fn ctrl_e_does_not_break_inline_link_boundaries_on_partial_selection() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Ctrl-E does not break inline link boundaries on partial
        //    selections.
        let link = "[docs](url)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("cl.md".into(), Document::new(link.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), link);
    }

    #[test]
    fn merging_existing_code_span_does_not_cross_into_adjacent_link() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Merging an existing code span does not cross into an adjacent
        //    link.
        let code_link = "`abc` [docs](target.md)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("clm.md".into(), Document::new(code_link.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 9,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), code_link);

        // Multi-block selection ending inside a link after an existing code
        // span keeps the link intact while formatting the first block.
        let multi_cl = "first\n\n`abc` [docs](target.md)";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mcl.md".into(), Document::new(multi_cl.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 16,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let src = editor.tabs[0].document.source().to_owned();
        assert_eq!(src, "`first`\n\n`abc` [docs](target.md)");
        let md = crate::markdown::parse(&src, &mut Default::default()).formats(
            &src,
            0..src.len(),
            0,
            None,
        );
        assert_eq!(md.links.len(), 1);
        assert_eq!(md.links[0].target, Target::Url("target.md".into()));
    }

    #[test]
    fn multiline_inline_code_wrapping_guards_triple_backtick_fence() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Multi-line inline code wrapping that would form a triple-backtick
        //    fenced code block leaves the paragraph unchanged instead of
        //    swallowing following content.
        let fence_risk = "first\nsecond with ``ticks``\n\nafter";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("fr.md".into(), Document::new(fence_risk.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 27,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fence_risk);
    }

    #[test]
    fn merging_leading_plain_prefix_with_bold_or_code_span() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Merging a leading plain-text prefix with an existing bold or code
        //    span keeps the full merged text selected and toggles cleanly back
        //    off.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "mp1.md".into(),
                Document::new("hello **world**".into()),
            )],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "**hello world**");
        assert_eq!(editor.tabs[0].selection.range(), 2..13);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "hello world");

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "mp2.md".into(),
                Document::new("hello `world`".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 0,
            cursor: 10,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "`hello world`");
        assert_eq!(editor.tabs[0].selection.range(), 1..10);
    }

    #[test]
    fn removing_inline_code_escapes_syntax_triggering_content() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Removing inline code escapes syntax-triggering content so the
        //    visible literal text and block structure stay intact, while
        //    keeping ordinary plain text clean.
        for (initial, start, end, expected_src, expected_text) in [
            ("`a &amp; b`", 0, 11, "a \\&amp; b", "a &amp; b"),
            ("`a &amp; b`", 1, 10, "a \\&amp; b", "a &amp; b"),
            ("`*bold*`", 0, 8, "\\*bold\\*", "*bold*"),
            ("`[docs](url)`", 0, 13, "\\[docs\\](url)", "[docs](url)"),
            ("`# title`", 0, 9, "\\# title", "# title"),
            ("`- item`", 0, 8, "\\- item", "- item"),
            ("`1. item`", 0, 9, "1\\. item", "1. item"),
            ("`---`", 0, 5, "\\---", "---"),
            ("`<b>hi</b>`", 0, 11, "\\<b>hi\\</b>", "<b>hi</b>"),
            ("`hello`", 0, 7, "hello", "hello"),
            ("`foo_bar`", 0, 9, "foo_bar", "foo_bar"),
        ] {
            let mut editor = crate::editor::Editor::new(
                vec![Tab::new("cu.md".into(), Document::new(initial.into()))],
                false,
            );
            editor.tabs[0].selection = Selection {
                anchor: start,
                cursor: end,
                drag_reveal: None,
            };
            press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
            let src = editor.tabs[0].document.source().to_owned();
            assert_eq!(src, expected_src, "{initial:?}");
            let tree =
                md_syntax::DocumentTree::from_str(&src, crate::markdown::md_syntax_options());
            let mut rendered = String::new();
            let mut saw_non_para = false;
            for b in tree.root().walk() {
                match b.kind() {
                    SyntaxKind::Document => {}
                    SyntaxKind::Paragraph => {
                        if let Some(inlines) = b.inlines() {
                            for inl in inlines.walk() {
                                match inl.kind() {
                                    InlineNodeKind::Text => {
                                        rendered.push_str(inl.range().slice(&src))
                                    }
                                    InlineNodeKind::Escape { ch } => rendered.push(*ch),
                                    _ => saw_non_para = true,
                                }
                            }
                        }
                    }
                    _ => saw_non_para = true,
                }
            }
            assert!(!saw_non_para, "unexpected syntax in {src:?}");
            assert_eq!(rendered, expected_text, "literal mismatch in {src:?}");
        }

        // Splitting a code span around an HTML entity also preserves literal
        // text.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "cs.md".into(),
                Document::new("`a &amp; c`".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 3,
            cursor: 8,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let split_src = editor.tabs[0].document.source().to_owned();
        assert_eq!(split_src, "`a` \\&amp; `c`");
    }

    #[test]
    fn ctrl_e_table_pipes_and_pipeless_row_structure() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // Escaped table pipes alongside emphasis unwrap cleanly without
        // double-escaping the pipe backslash.
        let pipe_em = "| A | B |\n| - | - |\n| a\\|*b* | x |\n";
        let pe_start = pipe_em.find("a\\|*b*").unwrap();
        let pe_end = pe_start + "a\\|*b*".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("pe_tbl.md".into(), Document::new(pipe_em.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: pe_start,
            cursor: pe_end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(editor.tabs[0].document.source().contains("`a\\|*b*`"));
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let after_pe = editor.tabs[0].document.source().to_owned();
        assert!(
            !after_pe.contains('`'),
            "code span did not unwrap: {after_pe:?}"
        );
        let pe_tree =
            md_syntax::DocumentTree::from_str(&after_pe, crate::markdown::md_syntax_options());
        let mut cell_text = None;
        for b in pe_tree.root().walk() {
            if b.kind() == SyntaxKind::Table
                && let Some(row) = b.child(1)
                && let Some(inlines) = row.table_cell_inlines(0)
            {
                cell_text = Some(inlines.plain_text(&after_pe));
            }
        }
        assert_eq!(cell_text.as_deref(), Some("a|*b*"));

        // Splitting an existing code span around an escaped table pipe with
        // emphasis preserves the literal text and table structure.
        let split_pipe = "| A | B |\n| - | - |\n| `foo a\\|*b* end` | x |\n";
        let sp_start = split_pipe.find("a\\|*b*").unwrap();
        let sp_end = sp_start + "a\\|*b*".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "sp_tbl.md".into(),
                Document::new(split_pipe.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: sp_start,
            cursor: sp_end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let after_sp = editor.tabs[0].document.source().to_owned();
        assert_eq!(
            after_sp,
            "| A | B |\n| - | - |\n| `foo` a\\|\\*b\\* `end` | x |\n"
        );

        // Pipe-less table row cell 0 starting with `- item` inside inline code
        // escapes `-` on unwrap so the row does not turn into a list item.
        let pipeless_tbl = "x|y\n-|-\n`- item`|ok";
        let cell_start = pipeless_tbl.find("- item").unwrap();
        let cell_end = cell_start + "- item".len();
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "ptbl.md".into(),
                Document::new(pipeless_tbl.into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: cell_start,
            cursor: cell_end,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let after_ptbl = editor.tabs[0].document.source().to_owned();
        assert_eq!(after_ptbl, "x|y\n-|-\n\\- item|ok");
        let ptbl_tree =
            md_syntax::DocumentTree::from_str(&after_ptbl, crate::markdown::md_syntax_options());
        assert_eq!(ptbl_tree.block_count(), 1);
        let first = ptbl_tree.root().child(0).unwrap();
        assert_eq!(
            first.kind(),
            SyntaxKind::Table,
            "expected table to remain intact"
        );
        assert_eq!(first.child_count(), 2);
        assert_eq!(
            first.child(1).unwrap().table_row_info().unwrap().cell_count,
            2
        );
    }
}
