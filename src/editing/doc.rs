use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::BlockKind;
use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::Inline;
use md_syntax::InlineKind;
use md_syntax::InlineList;
use md_syntax::InlineNode;
use md_syntax::InlineNodeKind;
use md_syntax::LabelKey;
use md_syntax::LinkDef;
use md_syntax::LinkKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TextRange;
use md_syntax::TextSource;

use super::EditOp;
use crate::markdown;
use crate::markdown::BlockContext;
use crate::selection::Selection;

#[derive(Clone, Copy)]
pub(super) struct TableCellContext {
    pub(super) row_start: usize,
    pub(super) has_pipe_before_cell: bool,
}

#[derive(Clone, Copy)]
pub(super) struct BlockSlice<'a> {
    pub(super) source: &'a str,
    pub(super) body_start: usize,
    pub(super) span: &'a Range<usize>,
    pub(super) table_cell: Option<TableCellContext>,
    pub(super) inlines: &'a InlineList,
    pub(super) ref_defs: &'a RefDefsIndex<'a>,
}

impl BlockSlice<'_> {
    pub(super) fn in_table(self) -> bool {
        self.table_cell.is_some()
    }
}

pub(super) struct EditableBlock {
    pub(super) target: Range<usize>,
    pub(super) full_span: Range<usize>,
    pub(super) inlines: InlineList,
    pub(super) table_cell: Option<TableCellContext>,
}

pub(super) fn overlaps_atomic_interior(
    range: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    any_overlapping_inline(inlines, range, false, |node| {
        let Some(a) = atomic_range_of(node) else {
            return false;
        };
        a.start < range.end
            && a.end > range.start
            && !(range.start <= a.start && a.end <= range.end)
    })
}

fn is_frontmatter_fence_line(
    line: &str,
    marker: &str,
) -> bool {
    line.strip_prefix(marker)
        .is_some_and(|rest| rest.bytes().all(|b| b == b' ' || b == b'\t'))
}

fn skip_line_ending_end(
    bytes: &[u8],
    pos: usize,
) -> usize {
    if bytes.get(pos) == Some(&b'\r') && bytes.get(pos + 1) == Some(&b'\n') {
        pos + 2
    } else if pos < bytes.len() {
        pos + 1
    } else {
        bytes.len()
    }
}

pub(super) fn would_create_frontmatter(
    source: &str,
    body_start: usize,
    edit_range: &Range<usize>,
    replacement: &str,
) -> bool {
    if body_start != 0 {
        return false;
    }
    let bytes = source.as_bytes();
    let starts_with_fence = matches!(bytes.get(..3), Some(b"---" | b"+++"));
    if !starts_with_fence {
        // Line 0 does not currently start with `---` or `+++`; frontmatter can
        // only appear if the edit alters bytes 0..3 into an opening fence.
        if edit_range.start >= 3 {
            return false;
        }
        let byte_at = |i: usize| -> Option<u8> {
            if i < edit_range.start {
                bytes.get(i).copied()
            } else if i < edit_range.start + replacement.len() {
                replacement.as_bytes().get(i - edit_range.start).copied()
            } else {
                bytes.get(i - replacement.len() + edit_range.len()).copied()
            }
        };
        if !matches!(
            (byte_at(0), byte_at(1), byte_at(2)),
            (Some(b'-'), Some(b'-'), Some(b'-')) | (Some(b'+'), Some(b'+'), Some(b'+'))
        ) {
            return false;
        }
    } else {
        // Check line 0 only up to the first non-horizontal-whitespace byte so
        // long non-fence first lines (such as a 100 KB data URI) reject in
        // O(1).
        let is_yaml = bytes[0] == b'-';
        let mut p = 3;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p < bytes.len() && !matches!(bytes[p], b'\r' | b'\n') {
            if edit_range.start > p {
                return false;
            }
        } else {
            let first_line_full_end = skip_line_ending_end(bytes, p);
            if edit_range.start > first_line_full_end {
                if first_line_full_end == bytes.len() {
                    return false;
                }
                let mut q = first_line_full_end;
                while q < bytes.len() && matches!(bytes[q], b' ' | b'\t') {
                    q += 1;
                }
                let second_is_blank = q == bytes.len() || matches!(bytes[q], b'\r' | b'\n');
                if is_yaml && second_is_blank {
                    let second_line_full_end = skip_line_ending_end(bytes, q);
                    if edit_range.start > second_line_full_end {
                        return false;
                    }
                } else {
                    let affected_start = source[..edit_range.start]
                        .rfind(['\r', '\n'])
                        .map_or(0, |i| i + 1);
                    let affected_end = source[edit_range.end..]
                        .find(['\r', '\n'])
                        .map_or(source.len(), |i| edit_range.end + i);
                    let mut edited = String::with_capacity(
                        (affected_end - affected_start) - edit_range.len() + replacement.len(),
                    );
                    edited.push_str(&source[affected_start..edit_range.start]);
                    edited.push_str(replacement);
                    edited.push_str(&source[edit_range.end..affected_end]);
                    let creates_close = edited.split(['\r', '\n']).any(|line| {
                        if is_yaml {
                            is_frontmatter_fence_line(line, "---")
                                || is_frontmatter_fence_line(line, "...")
                        } else {
                            is_frontmatter_fence_line(line, "+++")
                        }
                    });
                    if !creates_close {
                        return false;
                    }
                }
            }
        }
    }
    let mut full = String::with_capacity(source.len() - edit_range.len() + replacement.len());
    full.push_str(&source[..edit_range.start]);
    full.push_str(replacement);
    full.push_str(&source[edit_range.end..]);
    md_syntax::frontmatter_end(&full, markdown::md_syntax_options()) > 0
}

pub(super) fn neighbor_style_signature(
    markdown: &str,
    tree: &md_syntax::SyntaxTree,
    excluded: &Range<usize>,
) -> String {
    enum Action<'a> {
        Enter(&'a Inline),
        Exit(u8),
    }

    let mut sig = String::with_capacity(markdown.len());
    let mut counts = [0usize; 8]; // em, strong, strike, link, insert, highlight, sup, sub

    let push_tag = |sig: &mut String, c: &[usize; 8]| {
        let lo = u8::from(c[0] > 0)
            | (u8::from(c[1] > 0) << 1)
            | (u8::from(c[2] > 0) << 2)
            | (u8::from(c[3] > 0) << 3);
        let hi = u8::from(c[4] > 0)
            | (u8::from(c[5] > 0) << 1)
            | (u8::from(c[6] > 0) << 2)
            | (u8::from(c[7] > 0) << 3);
        sig.push(char::from(b'a' + lo));
        sig.push(char::from(b'A' + hi));
    };

    let mut visit = |inlines: &[Inline]| {
        let mut stack: Vec<Action<'_>> = inlines.iter().rev().map(Action::Enter).collect();
        while let Some(action) = stack.pop() {
            match action {
                Action::Exit(slot) => {
                    counts[slot as usize] = counts[slot as usize].saturating_sub(1)
                }
                Action::Enter(inl) => {
                    let r = inl.range.start()..inl.range.end();
                    match &inl.kind {
                        InlineKind::Emphasis { children, .. } => {
                            counts[0] += 1;
                            stack.push(Action::Exit(0));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Strong { children, .. } => {
                            counts[1] += 1;
                            stack.push(Action::Exit(1));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Strikethrough { children, .. } => {
                            counts[2] += 1;
                            stack.push(Action::Exit(2));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Link {
                            kind,
                            destination,
                            children,
                            ..
                        } => {
                            if matches!(
                                kind,
                                LinkKind::Autolink
                                    | LinkKind::EmailAutolink
                                    | LinkKind::ExtendedAutolink
                            ) && (r.start < excluded.start || r.end > excluded.end)
                            {
                                sig.push('\0');
                                sig.push('L');
                                sig.push_str(destination);
                                sig.push('\0');
                            }
                            counts[3] += 1;
                            stack.push(Action::Exit(3));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Insert { children } => {
                            counts[4] += 1;
                            stack.push(Action::Exit(4));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Highlight { children } => {
                            counts[5] += 1;
                            stack.push(Action::Exit(5));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Superscript { children } => {
                            counts[6] += 1;
                            stack.push(Action::Exit(6));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Subscript { children } => {
                            counts[7] += 1;
                            stack.push(Action::Exit(7));
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Image { children, .. } => {
                            stack.extend(children.iter().rev().map(Action::Enter));
                        }
                        InlineKind::Text => {
                            let t = &markdown[r.clone()];
                            if r.end <= excluded.start || r.start >= excluded.end {
                                for ch in t.chars() {
                                    push_tag(&mut sig, &counts);
                                    sig.push(ch);
                                }
                            } else {
                                for (rel, ch) in t.char_indices() {
                                    let abs = r.start + rel;
                                    if abs < excluded.start || abs >= excluded.end {
                                        push_tag(&mut sig, &counts);
                                        sig.push(ch);
                                    }
                                }
                            }
                        }
                        InlineKind::Escape { ch }
                            if r.end <= excluded.start || r.start >= excluded.end =>
                        {
                            push_tag(&mut sig, &counts);
                            sig.push(*ch);
                        }
                        InlineKind::Entity { decoded }
                            if r.end <= excluded.start || r.start >= excluded.end =>
                        {
                            for ch in decoded.chars() {
                                push_tag(&mut sig, &counts);
                                sig.push(ch);
                            }
                        }
                        InlineKind::CodeSpan { value, .. }
                            if r.end <= excluded.start || r.start >= excluded.end =>
                        {
                            for ch in value.chars() {
                                push_tag(&mut sig, &counts);
                                sig.push(ch);
                            }
                        }
                        InlineKind::InlineMath { latex }
                            if r.end <= excluded.start || r.start >= excluded.end =>
                        {
                            sig.push('\0');
                            sig.push('M');
                            push_tag(&mut sig, &counts);
                            sig.push_str(latex);
                            sig.push('\0');
                        }
                        InlineKind::DisplayMath { latex }
                            if r.end <= excluded.start || r.start >= excluded.end =>
                        {
                            sig.push('\0');
                            sig.push('D');
                            push_tag(&mut sig, &counts);
                            sig.push_str(latex);
                            sig.push('\0');
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    md_syntax::walk_blocks(&tree.blocks, |block| match &block.kind {
        BlockKind::Paragraph { inlines, .. } | BlockKind::Heading { inlines, .. } => {
            visit(inlines);
        }
        BlockKind::Table { header, rows, .. } => {
            for row in std::iter::once(header).chain(rows.iter()) {
                for cell in &row.cells {
                    visit(&cell.inlines);
                }
            }
        }
        _ => {}
    });
    sig
}

pub(super) fn neighbor_styles_preserved(
    block: BlockSlice<'_>,
    before_excl: &Range<usize>,
    edit_range: &Range<usize>,
    replacement: &str,
    after_excl: &Range<usize>,
) -> bool {
    let source = block.source;
    let (ctx, prefix) = local_block_context(block, edit_range);
    let mut before = String::with_capacity(prefix.len() + ctx.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);

    let mut after = String::with_capacity(prefix.len() + ctx.len() + replacement.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);

    let before_tree = block.ref_defs.parse(&before);
    let after_tree = block.ref_defs.parse(&after);

    let local_before = before_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..before_excl.end.saturating_sub(ctx.start) + prefix.len();
    let local_after = after_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..after_excl.end.saturating_sub(ctx.start) + prefix.len();
    neighbor_style_signature(&before, &before_tree, &local_before)
        == neighbor_style_signature(&after, &after_tree, &local_after)
}

pub(super) fn enclosing_open_bracket(
    ctx: BlockSlice<'_>,
    pos: usize,
) -> Option<usize> {
    let start = ctx.span.start.min(pos);
    let slice = &ctx.source[start..pos];
    let mut depth = 0usize;
    for (rel, ch) in slice.char_indices().rev() {
        let abs = start + rel;
        if ch == ']' && !is_escaped_at(ctx.source, abs) {
            depth += 1;
        } else if ch == '[' && !is_escaped_at(ctx.source, abs) {
            if depth == 0 {
                return Some(abs);
            }
            depth -= 1;
        }
    }
    None
}

pub(super) fn preserve_ref_link(
    source: &str,
    op: EditOp,
    inlines: Option<&InlineList>,
) -> EditOp {
    if op.range.is_empty() && op.replacement.is_empty() {
        return op;
    }
    let Some(inlines) = inlines else {
        return op;
    };
    let Some(rl) = find_enclosing_shortcut_label(inlines, &op.range) else {
        return op;
    };
    let key = &source[rl.key.clone()];
    let tail = &source[op.range.end..rl.close_bracket];
    let replacement = format!("{}{tail}][{key}]", op.replacement);
    EditOp {
        range: op.range.start..rl.full.end,
        replacement,
        selection: op.selection,
        deltas: None,
    }
}

pub(super) fn crosses_inline_span(
    range: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    any_overlapping_inline(inlines, range, false, |node| {
        if !is_inline_span_node(node.kind()) {
            return false;
        }
        let s = node.range();
        !(range.start <= s.start() && s.end() <= range.end)
            && !(s.start() < range.start && range.end < s.end())
    })
}

pub(super) fn noop_edit(range: &Range<usize>) -> EditOp {
    EditOp {
        range: range.start..range.start,
        replacement: String::new(),
        selection: Selection {
            anchor: range.start,
            cursor: range.end,
            drag_reveal: None,
        },
        deltas: None,
    }
}

pub(super) fn overlaps_code_interior(
    range: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    any_overlapping_inline(inlines, range, false, |node| {
        if !matches!(node.kind(), InlineNodeKind::CodeSpan { .. }) {
            return false;
        }
        let c = node.range();
        !(range.start <= c.start() && c.end() <= range.end)
    })
}

pub(super) fn local_block_context(
    ctx: BlockSlice<'_>,
    edit_range: &Range<usize>,
) -> (Range<usize>, &'static str) {
    let source = ctx.source;
    let body_start = ctx.body_start;
    let span = ctx.span.start.min(edit_range.start)..ctx.span.end.max(edit_range.end);
    if ctx.in_table() {
        // Table cell text cannot trigger block-level syntax such as headings
        // or lists; prefix with `"x "` so the isolated cell stays inline.
        return (span, "x ");
    }
    let line_start = source[body_start..span.start]
        .rfind(['\r', '\n'])
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[span.end..]
        .find(['\r', '\n'])
        .map_or(source.len(), |i| span.end + i);
    // Drop excess 4+ column indentation (spaces and tabs) on line 0 (for
    // example a nested list item or continuation paragraph inside a list) so
    // the isolated block does not turn into an indented code block while still
    // catching real block markers such as `# `, `- `, or `> `.
    let mut lead_bytes = 0usize;
    let mut lead_cols = 0usize;
    for &b in &source.as_bytes()[line_start..edit_range.start] {
        match b {
            b' ' => {
                lead_bytes += 1;
                lead_cols += 1;
            }
            b'\t' => {
                lead_bytes += 1;
                lead_cols += 4 - (lead_cols % 4);
            }
            _ => break,
        }
    }
    let ctx_start = if lead_cols >= 4 {
        line_start + lead_bytes
    } else {
        line_start
    };
    (ctx_start..line_end, "")
}

pub(super) fn needs_leading_backslash_escape(
    source: &str,
    offset: usize,
) -> bool {
    if offset == 0 || is_escaped_at(source, offset) {
        return false;
    }
    let bs = source[..offset]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    bs % 2 == 1
}

pub(super) struct RefLink {
    pub(super) full: Range<usize>,
    pub(super) label: Range<usize>,
    pub(super) key: Range<usize>,
    pub(super) close_bracket: usize,
    pub(super) explicit_key: bool,
}

pub(super) struct RefDefsIndex<'a> {
    link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    footnote_defs: &'a BTreeSet<LabelKey>,
}

impl<'a> RefDefsIndex<'a> {
    pub(super) fn from_tree(tree: &'a DocumentTree) -> Self {
        Self {
            link_defs: tree.link_defs(),
            footnote_defs: tree.footnote_defs(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.link_defs.is_empty() && self.footnote_defs.is_empty()
    }

    /// Parses a local snippet while resolving reference links and footnotes
    /// against the enclosing document's definitions without cloning them.
    pub(super) fn parse(
        &self,
        markdown: &str,
    ) -> md_syntax::SyntaxTree {
        if self.is_empty() {
            md_syntax::parse(markdown, markdown::md_syntax_options_no_frontmatter())
        } else {
            md_syntax::parse_with_defs(
                markdown,
                markdown::md_syntax_options_no_frontmatter(),
                &self.link_defs,
                self.footnote_defs,
            )
        }
    }
}

pub(super) fn body_start(tree: &DocumentTree) -> usize {
    tree.frontmatter().map_or(0, |fm| fm.full_range.end())
}

pub(super) fn in_frontmatter(
    source: &str,
    body_start: usize,
    offset: usize,
) -> bool {
    body_start > 0
        && (offset < body_start
            || (offset == body_start && !source[..body_start].ends_with(['\n', '\r'])))
}

pub(super) fn is_inline_span_node(kind: &InlineNodeKind) -> bool {
    matches!(
        kind,
        InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::CodeSpan { .. }
            | InlineNodeKind::Link { .. }
            | InlineNodeKind::Image { .. }
            | InlineNodeKind::InlineHtml
            | InlineNodeKind::FootnoteReference { .. }
            | InlineNodeKind::InlineMath { .. }
            | InlineNodeKind::DisplayMath { .. }
    )
}

pub(super) fn is_delimiter_node(kind: &InlineNodeKind) -> bool {
    matches!(
        kind,
        InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Insert
            | InlineNodeKind::Highlight
            | InlineNodeKind::Superscript
            | InlineNodeKind::Subscript
            | InlineNodeKind::CodeSpan { .. }
    )
}

pub(super) fn inline_matches_marker(
    kind: &InlineNodeKind,
    marker: &str,
) -> bool {
    matches!(
        (kind, marker),
        (InlineNodeKind::Emphasis { .. }, "*")
            | (InlineNodeKind::Strong { .. }, "**")
            | (InlineNodeKind::Strikethrough { marker_len: 2 }, "~~")
            | (InlineNodeKind::Insert, "++")
            | (InlineNodeKind::Highlight, "==")
    )
}

pub(super) fn atomic_range_of(node: &InlineNode) -> Option<Range<usize>> {
    let r = node.range();
    let range = r.start()..r.end();
    match node.kind() {
        InlineNodeKind::InlineHtml
        | InlineNodeKind::FootnoteReference { .. }
        | InlineNodeKind::InlineMath { .. }
        | InlineNodeKind::DisplayMath { .. } => Some(range),
        InlineNodeKind::Link { kind, .. } | InlineNodeKind::Image { kind, .. } => match kind {
            LinkKind::Autolink | LinkKind::EmailAutolink | LinkKind::ExtendedAutolink => {
                Some(range)
            }
            LinkKind::CollapsedReference | LinkKind::Inline | LinkKind::FullReference => {
                node.link_label_range().map(|lr| lr.end()..range.end)
            }
            LinkKind::ShortcutReference => None,
        },
        _ => None,
    }
}

pub(super) fn ref_link_of(node: &InlineNode) -> Option<RefLink> {
    let (InlineNodeKind::Link { kind, .. } | InlineNodeKind::Image { kind, .. }) = node.kind()
    else {
        return None;
    };
    let full = node.range().start()..node.range().end();
    let lr = node.link_label_range()?;
    let label = lr.start()..lr.end();
    match kind {
        LinkKind::ShortcutReference | LinkKind::CollapsedReference => Some(RefLink {
            full,
            label: label.clone(),
            key: label,
            close_bracket: lr.end(),
            explicit_key: false,
        }),
        LinkKind::FullReference => {
            let rr = node.link_ref_label_range()?;
            Some(RefLink {
                full,
                label,
                key: rr.start()..rr.end(),
                close_bracket: lr.end(),
                explicit_key: true,
            })
        }
        LinkKind::Inline
        | LinkKind::Autolink
        | LinkKind::EmailAutolink
        | LinkKind::ExtendedAutolink => None,
    }
}

fn ranges_overlap(
    a: TextRange,
    query: &Range<usize>,
    inclusive: bool,
) -> bool {
    if inclusive {
        a.start() <= query.end && a.end() >= query.start
    } else {
        a.start() < query.end && a.end() > query.start
    }
}

/// Visits every [`InlineNode`] in `inlines` overlapping `query` in pre-order
/// using binary search on top-level siblings (`O(log M + overlapping)`).
pub(super) fn walk_overlapping_inlines(
    inlines: &InlineList,
    query: &Range<usize>,
    inclusive: bool,
    mut f: impl FnMut(&InlineNode) -> ControlFlow<()>,
) {
    let len = inlines.len();
    if len == 0 {
        return;
    }
    let mut lo = 0usize;
    let mut hi = len;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end = inlines.get(mid).expect("in bounds").range().end();
        let before = if inclusive {
            end < query.start
        } else {
            end <= query.start
        };
        if before {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut stack: Vec<InlineNode> = Vec::new();
    for i in lo..len {
        let node = inlines.get(i).expect("in bounds");
        let r = node.range();
        let past = if inclusive {
            r.start() > query.end
        } else {
            r.start() >= query.end
        };
        if past {
            break;
        }
        if r.start() >= r.end() || !ranges_overlap(r, query, inclusive) {
            continue;
        }
        stack.push(node);
        while let Some(curr) = stack.pop() {
            if f(&curr).is_break() {
                return;
            }
            let child_count = curr.child_count();
            for c_idx in (0..child_count).rev() {
                let child = curr.child(c_idx).expect("child in bounds");
                let cr = child.range();
                if cr.start() < cr.end() && ranges_overlap(cr, query, inclusive) {
                    stack.push(child);
                }
            }
        }
    }
}

pub(super) fn any_overlapping_inline(
    inlines: &InlineList,
    query: &Range<usize>,
    inclusive: bool,
    mut pred: impl FnMut(&InlineNode) -> bool,
) -> bool {
    let mut found = false;
    walk_overlapping_inlines(inlines, query, inclusive, |node| {
        if pred(node) {
            found = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    found
}

pub(super) fn exact_inline_match(
    inlines: &InlineList,
    target: &Range<usize>,
    mut pred: impl FnMut(&InlineNode) -> bool,
) -> Option<InlineNode> {
    let cover = inlines.covering_inline(TextRange::new(target.start, target.end))?;
    cover.ancestors().find(|node| {
        let r = node.range();
        r.start() == target.start && r.end() == target.end && pred(node)
    })
}

pub(super) fn innermost_enclosing_inline(
    inlines: &InlineList,
    range: &Range<usize>,
    min_len: usize,
    mut pred: impl FnMut(&InlineNode) -> bool,
) -> Option<InlineNode> {
    let cover = inlines.covering_inline(TextRange::new(range.start, range.end))?;
    cover.ancestors().find(|node| {
        let r = node.range();
        r.start() <= range.start && r.end() >= range.end && r.len() >= min_len && pred(node)
    })
}

pub(super) fn find_enclosing_shortcut_label(
    inlines: &InlineList,
    range: &Range<usize>,
) -> Option<RefLink> {
    let cover = inlines.covering_inline(TextRange::new(range.start, range.end))?;
    for node in cover.ancestors() {
        if let Some(rl) = ref_link_of(&node)
            && !rl.explicit_key
            && rl.label.start <= range.start
            && range.end <= rl.label.end
        {
            return Some(rl);
        }
    }
    None
}

pub(super) fn overlapping_ref_links(
    inlines: &InlineList,
    query: &Range<usize>,
) -> Vec<RefLink> {
    let mut out = Vec::new();
    walk_overlapping_inlines(inlines, query, false, |node| {
        if let Some(rl) = ref_link_of(node) {
            out.push(rl);
        }
        ControlFlow::Continue(())
    });
    out
}

pub(super) fn image_for_label(
    inlines: &InlineList,
    target: &Range<usize>,
) -> Option<Range<usize>> {
    let cover = inlines.covering_inline(TextRange::new(target.start, target.end))?;
    for node in cover.ancestors() {
        if matches!(node.kind(), InlineNodeKind::Image { .. })
            && let Some(lr) = node.link_label_range()
            && !lr.is_empty()
            && lr.start() == target.start
            && lr.end() == target.end
        {
            let r = node.range();
            return Some(r.start()..r.end());
        }
    }
    None
}

pub(super) fn overlapping_images(
    inlines: &InlineList,
    query: &Range<usize>,
) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    walk_overlapping_inlines(inlines, query, false, |node| {
        if matches!(node.kind(), InlineNodeKind::Image { .. }) {
            let r = node.range();
            out.push(r.start()..r.end());
        }
        ControlFlow::Continue(())
    });
    out
}

pub(super) fn overlapping_code_spans(
    inlines: &InlineList,
    query: &Range<usize>,
    inclusive: bool,
) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    walk_overlapping_inlines(inlines, query, inclusive, |node| {
        if matches!(node.kind(), InlineNodeKind::CodeSpan { .. }) {
            let r = node.range();
            out.push(r.start()..r.end());
        }
        ControlFlow::Continue(())
    });
    out
}

pub(super) fn overlapping_marker_spans(
    inlines: &InlineList,
    query: &Range<usize>,
    marker: &str,
    inclusive: bool,
) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    walk_overlapping_inlines(inlines, query, inclusive, |node| {
        if inline_matches_marker(node.kind(), marker) {
            let r = node.range();
            out.push(r.start()..r.end());
        }
        ControlFlow::Continue(())
    });
    out
}

fn leaf_inline_span(
    source: &str,
    inlines: &InlineList,
) -> Option<Range<usize>> {
    let len = inlines.len();
    let mut first_start = None;
    for i in 0..len {
        let r = inlines.get(i).expect("in bounds").range();
        if r.start() < r.end() {
            first_start = Some(expand_leading_escape(source, r.start()));
            break;
        }
    }
    let start = first_start?;
    let mut last_end = start;
    for i in (0..len).rev() {
        let r = inlines.get(i).expect("in bounds").range();
        if r.start() < r.end() {
            last_end = r.end();
            break;
        }
    }
    (start < last_end).then_some(start..last_end)
}

fn push_editable_leaf(
    source: &str,
    selection: &Range<usize>,
    inlines: InlineList,
    table_cell: Option<TableCellContext>,
    out: &mut Vec<EditableBlock>,
) {
    let Some(full_span) = leaf_inline_span(source, &inlines) else {
        return;
    };
    let mut start = full_span.start.max(selection.start);
    if is_escaped_at(source, start) && start > full_span.start {
        start -= 1;
    }
    let end = full_span.end.min(selection.end);
    if start < end {
        let trimmed = trim_range(source, &(start..end));
        if !trimmed.is_empty() {
            out.push(EditableBlock {
                target: trimmed,
                full_span,
                inlines,
                table_cell,
            });
        }
    }
}

/// Collects only the editable inline leaf blocks (`Paragraph`, `Heading`, and
/// `TableRow` cells) overlapping `selection` directly from `tree` in
/// `O(log N + selected_blocks)`.
pub(super) fn collect_editable_blocks(
    tree: &DocumentTree,
    source: &str,
    selection: &Range<usize>,
) -> Vec<EditableBlock> {
    if selection.is_empty() {
        return Vec::new();
    }
    let query = TextRange::new(
        selection.start.min(tree.doc_len()),
        selection.end.min(tree.doc_len()),
    );
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack: Vec<SyntaxNode> = tree
        .containers_overlapping(query)
        .into_iter()
        .rev()
        .collect();
    while let Some(node) = stack.pop() {
        match node.kind() {
            SyntaxKind::BlockQuote
            | SyntaxKind::List
            | SyntaxKind::ListItem
            | SyntaxKind::FootnoteDefinition
            | SyntaxKind::Table => {
                for child in node.children_overlapping(query).into_iter().rev() {
                    stack.push(child);
                }
            }
            SyntaxKind::Paragraph | SyntaxKind::Heading => {
                if let Some(inlines) = node.inlines() {
                    push_editable_leaf(source, selection, inlines, None, &mut out);
                }
            }
            SyntaxKind::TableRow => {
                let row_start = node.range().start();
                let has_leading_pipe = node.table_row_info().is_some_and(|i| i.has_leading_pipe);
                if let Some(cells) = node.table_cells() {
                    for (cell_idx, cell) in cells.iter().enumerate() {
                        if cell.range.start() < selection.end
                            && cell.range.end() > selection.start
                            && let Some(inlines) = node.table_cell_inlines(cell_idx)
                        {
                            push_editable_leaf(
                                source,
                                selection,
                                inlines,
                                Some(TableCellContext {
                                    row_start,
                                    has_pipe_before_cell: has_leading_pipe || cell_idx > 0,
                                }),
                                &mut out,
                            );
                        }
                    }
                }
            }
            SyntaxKind::Document
            | SyntaxKind::Frontmatter
            | SyntaxKind::CodeBlock
            | SyntaxKind::HtmlBlock
            | SyntaxKind::LinkDefinition
            | SyntaxKind::ThematicBreak => {}
        }
    }
    out
}

/// Returns true when `cursor` lies inside a non-editable region (`CodeBlock`,
/// `HtmlBlock`, task checkbox, or heading attribute block).
pub(super) fn is_excluded_at_cursor(
    tree: &DocumentTree,
    source: &str,
    body_start: usize,
    cursor: usize,
) -> bool {
    let check_node = |node: &SyntaxNode| -> bool {
        for anc in node.ancestors() {
            match anc.kind() {
                SyntaxKind::CodeBlock | SyntaxKind::HtmlBlock => {
                    let r = anc.range();
                    let mut start = r.start();
                    while start > body_start && matches!(source.as_bytes()[start - 1], b' ' | b'\t')
                    {
                        start -= 1;
                    }
                    let end = r.start()
                        + source[r.start()..r.end()]
                            .trim_end_matches(['\r', '\n'])
                            .len();
                    if start <= cursor && cursor <= end {
                        return true;
                    }
                }
                SyntaxKind::ListItem => {
                    if let Some(info) = anc.list_item_info()
                        && let Some(task) = info.task
                        && task.range.start() <= cursor
                        && cursor <= task.range.end()
                    {
                        return true;
                    }
                }
                SyntaxKind::Heading => {
                    if let Some(info) = anc.heading_info()
                        && let Some(attr) = info.attributes
                        && attr.range.start() <= cursor
                        && cursor <= attr.range.end()
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    };

    let clamped = cursor.min(tree.doc_len());
    if check_node(&tree.node_at_offset(clamped)) {
        return true;
    }
    // Leading horizontal whitespace immediately before an indented/fenced code
    // block or HTML block is excluded too; probe the first non-whitespace byte
    // on the same line.
    let bytes = source.as_bytes();
    let mut probe = clamped;
    while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
        probe += 1;
    }
    probe > clamped && probe <= tree.doc_len() && check_node(&tree.node_at_offset(probe))
}

/// Returns the cached [`InlineList`] of the leaf block or table cell touching
/// `cursor`, if any.
pub(super) fn cursor_leaf_inlines(
    tree: &DocumentTree,
    cursor: usize,
) -> Option<InlineList> {
    let clamped = cursor.min(tree.doc_len());
    let node = tree.node_at_offset(clamped);
    match node.kind() {
        SyntaxKind::Paragraph | SyntaxKind::Heading => node.inlines(),
        SyntaxKind::TableRow => {
            let cells = node.table_cells()?;
            let idx = cells
                .iter()
                .position(|c| c.range.start() <= clamped && clamped <= c.range.end())?;
            node.table_cell_inlines(idx)
        }
        _ => None,
    }
}

/// Resolves the [`BlockContext`] at `offset` directly from `tree` in
/// `O(log N * depth)` without consulting `Preview` or cloning AST subtrees.
pub(crate) fn block_context_at(
    tree: &DocumentTree,
    offset: usize,
) -> BlockContext {
    let len = tree.doc_len();
    if offset > len {
        return BlockContext::Normal;
    }
    let source = tree.source().as_ref();

    let mut multiline_para: Option<SyntaxNode> = None;
    let inspect_node = |node: &SyntaxNode,
                        multiline_para: &mut Option<SyntaxNode>|
     -> BlockContext {
        for anc in node.ancestors() {
            match anc.kind() {
                SyntaxKind::Frontmatter => {
                    if offset <= anc.range().end() {
                        return BlockContext::Suppressed;
                    }
                }
                SyntaxKind::CodeBlock => {
                    let r = anc.range();
                    let mut start = r.start();
                    while start > 0 && matches!(source.byte_at(start - 1), Some(b' ' | b'\t')) {
                        start -= 1;
                    }
                    let end = strip_trailing_line_end_src(source, r.start(), r.end());
                    if offset < start || offset > end {
                        continue;
                    }
                    if let Some(kind) = anc.code_block_kind() {
                        return match kind {
                            CodeBlockKind::Fenced { open_fence, .. } => {
                                let after_open = line_full_end_after_src(source, open_fence.end());
                                let body_start = (after_open > open_fence.end()
                                    && after_open <= end)
                                    .then_some(after_open);
                                if body_start.is_some_and(|bs| offset >= bs) {
                                    BlockContext::Suppressed
                                } else {
                                    BlockContext::FencedCodeOpening
                                }
                            }
                            CodeBlockKind::Indented => BlockContext::Suppressed,
                        };
                    }
                }
                SyntaxKind::HtmlBlock => {
                    let r = anc.range();
                    let mut start = r.start();
                    while start > 0 && matches!(source.byte_at(start - 1), Some(b' ' | b'\t')) {
                        start -= 1;
                    }
                    let end = strip_trailing_line_end_src(source, r.start(), r.end());
                    if offset >= start && offset <= end {
                        return BlockContext::Suppressed;
                    }
                }
                SyntaxKind::ThematicBreak => {
                    let r = anc.range();
                    let end = strip_trailing_line_end_src(source, r.start(), r.end());
                    if offset >= r.start() && offset <= end {
                        return BlockContext::Suppressed;
                    }
                }
                SyntaxKind::Paragraph | SyntaxKind::Heading => {
                    let r = anc.range();
                    if multiline_para.is_none()
                        && anc.text_lines().is_some_and(|lines| lines.len() > 1)
                        && offset >= r.start()
                        && offset <= line_content_end_after_src(source, r.end())
                    {
                        *multiline_para = Some(anc);
                    }
                }
                _ => {}
            }
        }
        BlockContext::Normal
    };

    let primary = tree.node_at_offset(offset);
    let ctx = inspect_node(&primary, &mut multiline_para);
    if ctx != BlockContext::Normal {
        return ctx;
    }

    // Leading spaces before a code block or HTML block on the same line.
    let mut right_probe = offset;
    while right_probe < len && matches!(source.byte_at(right_probe), Some(b' ' | b'\t')) {
        right_probe += 1;
    }
    if right_probe > offset && right_probe <= len {
        let ctx = inspect_node(&tree.node_at_offset(right_probe), &mut multiline_para);
        if ctx != BlockContext::Normal {
            return ctx;
        }
    }

    // Trailing horizontal whitespace at the end of a line can sit beyond a
    // paragraph's parsed range while still belonging to a multiline inline
    // code or math span's closing line.
    if multiline_para.is_none() {
        let mut left_probe = offset;
        while left_probe > 0 && matches!(source.byte_at(left_probe - 1), Some(b' ' | b'\t')) {
            left_probe -= 1;
        }
        if left_probe < offset {
            let _ = inspect_node(&tree.node_at_offset(left_probe), &mut multiline_para);
        }
    }

    if let Some(para) = multiline_para
        && let Some(inlines) = para.inlines()
    {
        let offset_line_start = line_start_src(source, offset);
        for inl in inlines.walk() {
            let delim_width = match inl.kind() {
                InlineNodeKind::CodeSpan { ticks, .. } => *ticks,
                InlineNodeKind::InlineMath { latex } if !latex.trim().is_empty() => 1,
                InlineNodeKind::DisplayMath { latex } if !latex.trim().is_empty() => 2,
                _ => continue,
            };
            let r = inl.range();
            if delim_width == 0 || r.len() <= 2 * delim_width {
                continue;
            }
            let start = r.start() + delim_width;
            if offset < start || r.end() < offset_line_start {
                continue;
            }
            if source.slice_range(r).contains(['\n', '\r'])
                && offset <= line_content_end_after_src(source, r.end())
            {
                return BlockContext::Suppressed;
            }
        }
    }

    BlockContext::Normal
}

fn strip_trailing_line_end_src(
    source: &dyn TextSource,
    start: usize,
    end: usize,
) -> usize {
    let mut e = end.min(source.byte_len());
    while e > start && matches!(source.byte_at(e - 1), Some(b'\r' | b'\n')) {
        e -= 1;
    }
    e
}

fn line_full_end_after_src(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let len = source.byte_len();
    let mut i = offset.min(len);
    while i < len {
        match source.byte_at(i) {
            Some(b'\r') => {
                return if source.byte_at(i + 1) == Some(b'\n') {
                    i + 2
                } else {
                    i + 1
                };
            }
            Some(b'\n') => return i + 1,
            _ => i += 1,
        }
    }
    len
}

fn line_start_src(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let mut i = offset.min(source.byte_len());
    while i > 0 {
        i -= 1;
        if matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
            return i + 1;
        }
    }
    0
}

fn line_content_end_after_src(
    source: &dyn TextSource,
    offset: usize,
) -> usize {
    let len = source.byte_len();
    let mut i = offset.min(len);
    while i < len && !matches!(source.byte_at(i), Some(b'\n' | b'\r')) {
        i += 1;
    }
    i
}

pub(super) fn trim_range(
    source: &str,
    range: &Range<usize>,
) -> Range<usize> {
    let slice = &source[range.clone()];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed = slice[lead..].trim_end();
    range.start + lead..range.start + lead + trimmed.len()
}

pub(super) fn surrounding_code_span(
    source: &str,
    range: &Range<usize>,
    inlines: &InlineList,
) -> Option<(Range<usize>, usize)> {
    let node = innermost_enclosing_inline(inlines, range, 2, |n| {
        matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
    })?;
    let r = node.range();
    let code_range = r.start()..r.end();
    if code_range.start >= range.start || code_range.end <= range.end {
        return None;
    }
    let raw = &source[code_range.clone()];
    let ticks = raw.bytes().take_while(|&b| b == b'`').count();
    if ticks == 0 || raw.len() < 2 * ticks {
        return None;
    }
    let inner_start = code_range.start + ticks;
    let inner_end = code_range.end - ticks;
    let has_pad = inner_end >= inner_start + 2
        && source.as_bytes()[inner_start] == b' '
        && source.as_bytes()[inner_end - 1] == b' '
        && source[inner_start..inner_end].bytes().any(|b| b != b' ');
    let pad = usize::from(has_pad);
    if range.start == inner_start + pad && range.end == inner_end - pad {
        Some((code_range, range.len()))
    } else {
        None
    }
}

pub(super) fn is_escaped_at(
    source: &str,
    offset: usize,
) -> bool {
    let bytes = source.as_bytes();
    if offset == 0 || offset >= bytes.len() || !bytes[offset].is_ascii_punctuation() {
        return false;
    }
    let backslashes = bytes[..offset]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1
}

pub(super) fn expand_leading_escape(
    source: &str,
    start: usize,
) -> usize {
    if is_escaped_at(source, start) {
        start - 1
    } else {
        start
    }
}

pub(super) fn cursor_in_parsed_delimiter(
    cursor: usize,
    inlines: &InlineList,
) -> bool {
    let Some(node) = inlines.inline_at_offset(cursor) else {
        return false;
    };
    node.ancestors().any(|n| {
        if !is_delimiter_node(n.kind()) {
            return false;
        }
        let Some((open, close)) = n.delimiter_ranges() else {
            return false;
        };
        (open.len() >= 2 && open.start() < cursor && cursor < open.end())
            || (close.len() >= 2 && close.start() < cursor && cursor < close.end())
    })
}

pub(super) fn cursor_in_atomic_inline(
    cursor: usize,
    inlines: &InlineList,
) -> bool {
    let Some(node) = inlines.inline_at_offset(cursor) else {
        return false;
    };
    node.ancestors()
        .any(|n| atomic_range_of(&n).is_some_and(|a| a.start < cursor && cursor < a.end))
}

pub(super) fn cursor_in_code_span(
    cursor: usize,
    inlines: &InlineList,
) -> bool {
    let Some(node) = inlines.inline_at_offset(cursor) else {
        return false;
    };
    node.ancestors().any(|n| {
        matches!(n.kind(), InlineNodeKind::CodeSpan { .. })
            && n.range().start() < cursor
            && cursor < n.range().end()
    })
}

pub(super) fn cursor_in_link_or_image(
    cursor: usize,
    inlines: &InlineList,
) -> bool {
    let Some(node) = inlines.inline_at_offset(cursor) else {
        return false;
    };
    node.ancestors().any(|n| {
        matches!(
            n.kind(),
            InlineNodeKind::Link { .. } | InlineNodeKind::Image { .. }
        ) && n.range().start() < cursor
            && cursor < n.range().end()
    })
}

pub(super) fn overlaps_inline_delimiter(
    target: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    any_overlapping_inline(inlines, target, false, |node| {
        if !is_delimiter_node(node.kind()) {
            return false;
        }
        let Some((open, close)) = node.delimiter_ranges() else {
            return false;
        };
        let pair_start = open.start();
        let pair_end = close.end();
        if target.start <= pair_start && pair_end <= target.end {
            return false;
        }
        (open.start() < target.end && target.start < open.end())
            || (close.start() < target.end && target.start < close.end())
    })
}

pub(super) fn range_overlaps_parsed_delimiter(
    outer: &Range<usize>,
    inlines: &InlineList,
) -> bool {
    any_overlapping_inline(inlines, outer, false, |node| {
        if matches!(node.kind(), InlineNodeKind::CodeSpan { .. }) {
            return true;
        }
        if !is_delimiter_node(node.kind()) {
            return false;
        }
        let Some((open, close)) = node.delimiter_ranges() else {
            return false;
        };
        (open.start() < outer.end && outer.start < open.end())
            || (close.start() < outer.end && outer.start < close.end())
    })
}

pub(super) fn adjust_offset(
    offset: usize,
    edit: &Range<usize>,
    inserted: usize,
) -> usize {
    if offset < edit.start {
        offset
    } else if offset >= edit.end {
        offset - edit.len() + inserted
    } else {
        edit.start + inserted
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn post_edit_selection_snaps_to_grapheme_boundaries_on_unwrap() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 6. Post-edit selection snaps to grapheme boundaries when unwrapping
        //    joins a combining mark.
        let comb = "**a**\u{0301}";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("comb.md".into(), Document::new(comb.into()))],
            false,
        );
        editor.tabs[0].selection = Selection {
            anchor: 2,
            cursor: 3,
            drag_reveal: None,
        };
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "a\u{0301}");
        assert_eq!(editor.tabs[0].selection.range(), 0..3);
        press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].selection.range(), 0..3);
    }

    #[test]
    fn ctrl_a_formatting_on_fenced_code_only_doc_leaves_fences_intact() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 1. Ctrl-A + Ctrl-B / Ctrl-E on a fenced-code-only document leaves
        //    fences untouched.
        let fenced = "```rust\nlet x = 1;\n```";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("f.md".into(), Document::new(fenced.into()))],
            false,
        );
        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fenced);
        press(&mut editor, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), fenced);
    }

    #[test]
    fn formatting_800_item_list_scales_linearly() {
        // 4. Formatting an 800-item list scales linearly without reparsing the
        //    full list for each item.
        let mut big_list = String::new();
        for i in 0..800 {
            big_list.push_str(&format!("- item {i}\n"));
        }
        let tree =
            md_syntax::DocumentTree::from_str(&big_list, crate::markdown::md_syntax_options());
        let op = crate::editing::toggle_inline(
            &big_list,
            &tree,
            Selection {
                anchor: 0,
                cursor: big_list.len(),
                drag_reveal: None,
            },
            "**",
        );
        assert!(op.replacement.starts_with("**item 0**"));
        assert!(op.replacement.ends_with("**item 799**"));
    }

    #[test]
    fn multiblock_formatting_over_thousands_of_items_scales_linearly() {
        // 3. Multi-block formatting over thousands of items containing existing
        //    emphasis, mixed markers, and hundreds of footnote definitions uses
        //    indexed delimiter lookups and scoped definition stubs instead of
        //    quadratic scans.
        let big = "- **already bold** then plain\n".repeat(4000);
        let big_tree =
            md_syntax::DocumentTree::from_str(&big, crate::markdown::md_syntax_options());
        let op = crate::editing::toggle_inline(
            &big,
            &big_tree,
            Selection {
                anchor: 0,
                cursor: big.len(),
                drag_reveal: None,
            },
            "**",
        );
        assert!(op.replacement.starts_with("**already bold then plain**"));
        assert!(op.replacement.ends_with("**already bold then plain**"));

        let mixed = "- normal *word* then plain\n".repeat(4000);
        let mixed_tree =
            md_syntax::DocumentTree::from_str(&mixed, crate::markdown::md_syntax_options());
        let mixed_op = crate::editing::toggle_inline(
            &mixed,
            &mixed_tree,
            Selection {
                anchor: 0,
                cursor: mixed.len(),
                drag_reveal: None,
            },
            "**",
        );
        assert!(
            mixed_op
                .replacement
                .starts_with("**normal *word* then plain**")
        );
        assert!(
            mixed_op
                .replacement
                .ends_with("**normal *word* then plain**")
        );

        let mut footnotes = String::new();
        for i in 1..=400 {
            footnotes.push_str(&format!("[^{i}]: note {i}\n"));
        }
        let fn_tree =
            md_syntax::DocumentTree::from_str(&footnotes, crate::markdown::md_syntax_options());
        let fn_op = crate::editing::toggle_inline(
            &footnotes,
            &fn_tree,
            Selection {
                anchor: 0,
                cursor: footnotes.len(),
                drag_reveal: None,
            },
            "**",
        );
        assert!(fn_op.replacement.starts_with("**note 1**"));
        assert!(fn_op.replacement.ends_with("**note 400**"));

        // Multiline blockquoted bracket labels preserve literal brackets when
        // unwrapping emphasis instead of accidentally resolving a reference
        // link across `> ` continuation markers.
        let bq_ref = "> [**foo**\n> bar]\n\n[foo bar]: https://example.com\n";
        let foo_start = bq_ref.find("foo").unwrap();
        let bq_tree =
            md_syntax::DocumentTree::from_str(bq_ref, crate::markdown::md_syntax_options());
        let bq_op = crate::editing::toggle_inline(
            bq_ref,
            &bq_tree,
            Selection {
                anchor: foo_start,
                cursor: foo_start + 3,
                drag_reveal: None,
            },
            "**",
        );
        let mut after_bq = bq_ref.to_owned();
        after_bq.replace_range(bq_op.range, &bq_op.replacement);
        assert_eq!(
            after_bq,
            "> \\[foo\n> bar]\n\n[foo bar]: https://example.com\n"
        );
    }

    #[test]
    fn cursor_only_formatting_and_links_are_no_ops_in_code_blocks() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 2. Cursor-only inline formatting and link insertion are no-ops inside
        //    fenced code blocks, indented code blocks, HTML blocks, and task
        //    checkboxes.
        for (initial, cursor) in [
            ("```rust\nlet value = 1;\n```", 15),
            ("```rust\nlet value = 1;\n```", 0),
            ("    let value = 1;", 10),
            ("<div>\nhello\n</div>", 8),
            ("- [ ] task", 3),
        ] {
            for key in ['b', 'i', 'e', 'k'] {
                let mut editor = crate::editor::Editor::new(
                    vec![Tab::new("cb.md".into(), Document::new(initial.into()))],
                    false,
                );
                editor.tabs[0].selection = Selection::at(cursor);
                press(&mut editor, KeyCode::Char(key), KeyModifiers::CONTROL);
                assert_eq!(
                    editor.tabs[0].document.source(),
                    initial,
                    "{initial:?} at {cursor} Ctrl-{key}"
                );
            }
        }

        // Formatting right after a task checkbox (`- [ ] |task`) still works.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                "t_ok.md".into(),
                Document::new("- [ ] task".into()),
            )],
            false,
        );
        editor.tabs[0].selection = Selection::at(6);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "- [ ] ****task");
    }

    #[test]
    fn multiblock_formatting_across_expanded_details_preserves_open_state() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 4. Multi-block formatting (Ctrl-B / Ctrl-E) across an expanded
        //    `<details>` block preserves its expansion state across apply,
        //    undo, and redo.
        let doc =
            "before\n\n<details>\n<summary>Info</summary>\n\nhidden body\n</details>\n\nafter\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("mb_det.md".into(), Document::new(doc.into()))],
            false,
        );
        let open_pos = doc.find("<details>").unwrap();
        editor.tabs[0].details_open.insert(open_pos, true);

        press(&mut editor, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].details_open.get(&(open_pos + 4)),
            Some(&true),
            "details should stay expanded after multi-block Ctrl-B"
        );

        press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), doc);
        assert_eq!(
            editor.tabs[0].details_open.get(&open_pos),
            Some(&true),
            "details should stay expanded after undo"
        );

        press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(
            editor.tabs[0].details_open.get(&(open_pos + 4)),
            Some(&true),
            "details should stay expanded after redo"
        );
    }
}
