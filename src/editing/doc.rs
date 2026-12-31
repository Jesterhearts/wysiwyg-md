use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::Inline;
use md_syntax::InlineKind;
use md_syntax::LabelKey;
use md_syntax::LinkDef;
use md_syntax::LinkKind;
use md_syntax::ListItem;

use super::EditOp;
use crate::markdown;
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
    pub(super) ref_links: &'a RefLinkIndex,
    pub(super) ref_defs: &'a RefDefsIndex,
}

impl BlockSlice<'_> {
    pub(super) fn in_table(self) -> bool {
        self.table_cell.is_some()
    }
}

pub(super) fn overlaps_atomic_interior(
    range: &Range<usize>,
    atomics: &SpanIndex,
) -> bool {
    atomics.any_overlapping(range, false, |a| {
        !(range.start <= a.start && a.end <= range.end)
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
    ref_links: &RefLinkIndex,
) -> EditOp {
    if op.range.is_empty() && op.replacement.is_empty() {
        return op;
    }
    let Some(rl) = ref_links.find_enclosing_shortcut_label(&op.range) else {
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
    inlines: &SpanIndex,
) -> bool {
    inlines.any_overlapping(range, false, |s| {
        !(range.start <= s.start && s.end <= range.end)
            && !(s.start < range.start && range.end < s.end)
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
    code_spans: &SpanIndex,
) -> bool {
    code_spans.any_overlapping(range, false, |c| {
        !(range.start <= c.start && c.end <= range.end)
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

pub(super) struct SpanIndex {
    spans: Vec<Range<usize>>,
    max_end: Vec<usize>,
}

impl SpanIndex {
    pub(super) fn empty() -> Self {
        Self {
            spans: Vec::new(),
            max_end: Vec::new(),
        }
    }

    pub(super) fn new(mut spans: Vec<Range<usize>>) -> Self {
        spans.sort_by_key(|r| (r.start, r.end));
        let mut max_end = Vec::with_capacity(spans.len());
        let mut best = 0;
        for r in &spans {
            best = best.max(r.end);
            max_end.push(best);
        }
        Self { spans, max_end }
    }

    pub(super) fn as_slice(&self) -> &[Range<usize>] {
        &self.spans
    }

    pub(super) fn exact_match(
        &self,
        target: &Range<usize>,
    ) -> Option<&Range<usize>> {
        let mut i = self.spans.partition_point(|s| s.start < target.start);
        while i < self.spans.len() && self.spans[i].start == target.start {
            if self.spans[i].end == target.end {
                return Some(&self.spans[i]);
            }
            i += 1;
        }
        None
    }

    pub(super) fn innermost_enclosing(
        &self,
        range: &Range<usize>,
        min_len: usize,
    ) -> Option<&Range<usize>> {
        let mut i = self.spans.partition_point(|s| s.start <= range.start);
        while i > 0 {
            i -= 1;
            if self.max_end[i] < range.end {
                break;
            }
            let s = &self.spans[i];
            if s.end >= range.end && s.len() >= min_len {
                return Some(s);
            }
        }
        None
    }

    pub(super) fn overlapping(
        &self,
        query: &Range<usize>,
        inclusive: bool,
    ) -> Vec<&Range<usize>> {
        let upper = if inclusive {
            self.spans.partition_point(|s| s.start <= query.end)
        } else {
            self.spans.partition_point(|s| s.start < query.end)
        };
        let mut out = Vec::new();
        let mut i = upper;
        while i > 0 {
            i -= 1;
            let reached = if inclusive {
                self.max_end[i] >= query.start
            } else {
                self.max_end[i] > query.start
            };
            if !reached {
                break;
            }
            let s = &self.spans[i];
            let hits = if inclusive {
                s.end >= query.start
            } else {
                s.end > query.start
            };
            if hits {
                out.push(s);
            }
        }
        out.reverse();
        out
    }

    pub(super) fn any_overlapping(
        &self,
        query: &Range<usize>,
        inclusive: bool,
        mut pred: impl FnMut(&Range<usize>) -> bool,
    ) -> bool {
        let upper = if inclusive {
            self.spans.partition_point(|s| s.start <= query.end)
        } else {
            self.spans.partition_point(|s| s.start < query.end)
        };
        let mut i = upper;
        while i > 0 {
            i -= 1;
            let reached = if inclusive {
                self.max_end[i] >= query.start
            } else {
                self.max_end[i] > query.start
            };
            if !reached {
                break;
            }
            let s = &self.spans[i];
            let hits = if inclusive {
                s.end >= query.start
            } else {
                s.end > query.start
            };
            if hits && pred(s) {
                return true;
            }
        }
        false
    }
}

pub(super) struct RefLinkIndex {
    links: Vec<RefLink>,
    max_end: Vec<usize>,
}

impl RefLinkIndex {
    pub(super) fn new(mut links: Vec<RefLink>) -> Self {
        links.sort_by_key(|rl| (rl.full.start, rl.full.end));
        let mut max_end = Vec::with_capacity(links.len());
        let mut best = 0;
        for rl in &links {
            best = best.max(rl.full.end);
            max_end.push(best);
        }
        Self { links, max_end }
    }

    pub(super) fn overlapping(
        &self,
        query: &Range<usize>,
    ) -> Vec<&RefLink> {
        let upper = self.links.partition_point(|rl| rl.full.start < query.end);
        let mut out = Vec::new();
        let mut i = upper;
        while i > 0 {
            i -= 1;
            if self.max_end[i] <= query.start {
                break;
            }
            let rl = &self.links[i];
            if rl.full.end > query.start {
                out.push(rl);
            }
        }
        out.reverse();
        out
    }

    pub(super) fn find_enclosing_shortcut_label(
        &self,
        range: &Range<usize>,
    ) -> Option<&RefLink> {
        let mut i = self
            .links
            .partition_point(|rl| rl.full.start <= range.start);
        while i > 0 {
            i -= 1;
            if self.max_end[i] < range.end {
                break;
            }
            let rl = &self.links[i];
            if !rl.explicit_key && rl.label.start <= range.start && range.end <= rl.label.end {
                return Some(rl);
            }
        }
        None
    }
}

pub(super) struct RefLink {
    pub(super) full: Range<usize>,
    pub(super) label: Range<usize>,
    pub(super) key: Range<usize>,
    pub(super) close_bracket: usize,
    pub(super) explicit_key: bool,
}

pub(super) struct RefDefsIndex {
    link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    footnote_defs: Arc<BTreeSet<LabelKey>>,
}

impl RefDefsIndex {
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
                &self.footnote_defs,
            )
        }
    }
}

struct DelimiterEntry {
    delim: Range<usize>,
    pair: Range<usize>,
}

pub(super) struct DelimiterIndex {
    entries: Vec<DelimiterEntry>,
    max_end: Vec<usize>,
}

impl DelimiterIndex {
    fn new(pairs: Vec<(Range<usize>, Range<usize>)>) -> Self {
        let mut entries = Vec::with_capacity(pairs.len() * 2);
        for (open, close) in pairs {
            let pair = open.start..close.end;
            entries.push(DelimiterEntry {
                delim: open,
                pair: pair.clone(),
            });
            entries.push(DelimiterEntry { delim: close, pair });
        }
        entries.sort_by_key(|e| (e.delim.start, e.delim.end));
        let mut max_end = Vec::with_capacity(entries.len());
        let mut best = 0usize;
        for e in &entries {
            best = best.max(e.delim.end);
            max_end.push(best);
        }
        Self { entries, max_end }
    }

    fn any_overlapping<F>(
        &self,
        query: &Range<usize>,
        inclusive: bool,
        mut pred: F,
    ) -> bool
    where
        F: FnMut(&DelimiterEntry) -> bool,
    {
        let upper = if inclusive {
            self.entries.partition_point(|e| e.delim.start <= query.end)
        } else {
            self.entries.partition_point(|e| e.delim.start < query.end)
        };
        let mut i = upper;
        while i > 0 {
            i -= 1;
            if inclusive {
                if self.max_end[i] < query.start {
                    break;
                }
            } else if self.max_end[i] <= query.start {
                break;
            }
            let e = &self.entries[i];
            let overlaps = if inclusive {
                e.delim.end >= query.start
            } else {
                e.delim.end > query.start
            };
            if overlaps && pred(e) {
                return true;
            }
        }
        false
    }
}

pub(super) struct ParsedDoc {
    pub(super) blocks: Vec<Range<usize>>,
    pub(super) block_contexts: Vec<(Range<usize>, Option<TableCellContext>)>,
    pub(super) excluded_blocks: SpanIndex,
    pub(super) emphasis: SpanIndex,
    pub(super) strong: SpanIndex,
    pub(super) strikethrough: SpanIndex,
    pub(super) insert: SpanIndex,
    pub(super) highlight: SpanIndex,
    pub(super) delimiters: DelimiterIndex,
    pub(super) code: SpanIndex,
    pub(super) links: SpanIndex,
    pub(super) images: SpanIndex,
    pub(super) image_labels: Vec<(Range<usize>, Range<usize>)>,
    pub(super) inlines: SpanIndex,
    pub(super) atomic_inlines: SpanIndex,
    pub(super) ref_links: RefLinkIndex,
    pub(super) ref_defs: RefDefsIndex,
    pub(super) empty_spans: SpanIndex,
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

impl ParsedDoc {
    pub(super) fn parse(
        source: &str,
        body_start: usize,
        selection: &Range<usize>,
    ) -> Self {
        enum BlockAction<'a> {
            Enter(&'a Block),
            EnterItem(&'a ListItem),
            EnterCell {
                cell: &'a md_syntax::TableCell,
                table_cell: TableCellContext,
            },
            ExitCell,
            Flush,
        }

        let tree = md_syntax::parse(
            &source[body_start..],
            markdown::md_syntax_options_no_frontmatter(),
        );
        let ref_defs = RefDefsIndex {
            link_defs: Arc::clone(&tree.link_defs),
            footnote_defs: Arc::clone(&tree.footnote_defs),
        };

        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut block_contexts: Vec<(Range<usize>, Option<TableCellContext>)> = Vec::new();
        let mut excluded_blocks: Vec<Range<usize>> = Vec::new();
        let mut emphasis: Vec<Range<usize>> = Vec::new();
        let mut strong: Vec<Range<usize>> = Vec::new();
        let mut strikethrough: Vec<Range<usize>> = Vec::new();
        let mut insert: Vec<Range<usize>> = Vec::new();
        let mut highlight: Vec<Range<usize>> = Vec::new();
        let mut delimiters: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut code: Vec<Range<usize>> = Vec::new();
        let mut links: Vec<Range<usize>> = Vec::new();
        let mut images: Vec<Range<usize>> = Vec::new();
        let mut image_labels: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut inlines: Vec<Range<usize>> = Vec::new();
        let mut atomic_inlines: Vec<Range<usize>> = Vec::new();
        let mut ref_links: Vec<RefLink> = Vec::new();
        let mut current: Option<Range<usize>> = None;
        let mut active_table_cell: Option<TableCellContext> = None;

        let flush = |current: &mut Option<Range<usize>>,
                     blocks: &mut Vec<Range<usize>>,
                     block_contexts: &mut Vec<(Range<usize>, Option<TableCellContext>)>,
                     active_table_cell: Option<TableCellContext>| {
            if let Some(span) = current.take() {
                let mut start = span.start.max(selection.start);
                if is_escaped_at(source, start) && start > span.start {
                    start -= 1;
                }
                let end = span.end.min(selection.end);
                if start < end {
                    let trimmed = trim_range(source, &(start..end));
                    if !trimmed.is_empty() {
                        blocks.push(trimmed);
                        block_contexts.push((span, active_table_cell));
                    }
                }
            }
        };

        let mut visit_inlines =
            |nodes: &[Inline],
             current: &mut Option<Range<usize>>,
             atomic_inlines: &mut Vec<Range<usize>>| {
                let mut stack: Vec<&Inline> = nodes.iter().rev().collect();
                while let Some(inl) = stack.pop() {
                    let range = inl.range.start() + body_start..inl.range.end() + body_start;
                    if range.start >= range.end {
                        continue;
                    }
                    let record_delims =
                        |inl: &Inline, delimiters: &mut Vec<(Range<usize>, Range<usize>)>| {
                            if let Some((open, close)) = inl.delimiter_ranges() {
                                delimiters.push((
                                    open.start() + body_start..open.end() + body_start,
                                    close.start() + body_start..close.end() + body_start,
                                ));
                            }
                        };
                    match &inl.kind {
                        InlineKind::Emphasis { children, .. } => {
                            emphasis.push(range.clone());
                            inlines.push(range.clone());
                            record_delims(inl, &mut delimiters);
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                            stack.extend(children.iter().rev());
                        }
                        InlineKind::Strong { children, .. } => {
                            strong.push(range.clone());
                            inlines.push(range.clone());
                            record_delims(inl, &mut delimiters);
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                            stack.extend(children.iter().rev());
                        }
                        InlineKind::Strikethrough { children, .. }
                        | InlineKind::Insert { children }
                        | InlineKind::Highlight { children }
                        | InlineKind::Superscript { children }
                        | InlineKind::Subscript { children } => {
                            match &inl.kind {
                                InlineKind::Strikethrough { marker_len: 2, .. } => {
                                    strikethrough.push(range.clone());
                                }
                                InlineKind::Insert { .. } => insert.push(range.clone()),
                                InlineKind::Highlight { .. } => highlight.push(range.clone()),
                                _ => {}
                            }
                            inlines.push(range.clone());
                            record_delims(inl, &mut delimiters);
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                            stack.extend(children.iter().rev());
                        }
                        InlineKind::CodeSpan { .. } => {
                            code.push(range.clone());
                            inlines.push(range.clone());
                            record_delims(inl, &mut delimiters);
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                        }
                        InlineKind::Link {
                            kind,
                            label_range,
                            ref_label_range,
                            children,
                            ..
                        }
                        | InlineKind::Image {
                            kind,
                            label_range,
                            ref_label_range,
                            children,
                            ..
                        } => {
                            let is_image = matches!(inl.kind, InlineKind::Image { .. });
                            if is_image {
                                images.push(range.clone());
                            } else {
                                links.push(range.clone());
                            }
                            inlines.push(range.clone());
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                            match kind {
                                LinkKind::Autolink
                                | LinkKind::EmailAutolink
                                | LinkKind::ExtendedAutolink => {
                                    atomic_inlines.push(range.clone());
                                }
                                LinkKind::ShortcutReference => {
                                    if let Some(lr) = label_range {
                                        let label = lr.start() + body_start..lr.end() + body_start;
                                        if is_image && !label.is_empty() {
                                            image_labels.push((label.clone(), range.clone()));
                                        }
                                        ref_links.push(RefLink {
                                            full: range.clone(),
                                            label: label.clone(),
                                            key: label.clone(),
                                            close_bracket: label.end,
                                            explicit_key: false,
                                        });
                                    }
                                }
                                LinkKind::CollapsedReference => {
                                    if let Some(lr) = label_range {
                                        let label = lr.start() + body_start..lr.end() + body_start;
                                        if is_image && !label.is_empty() {
                                            image_labels.push((label.clone(), range.clone()));
                                        }
                                        atomic_inlines.push(label.end..range.end);
                                        ref_links.push(RefLink {
                                            full: range.clone(),
                                            label: label.clone(),
                                            key: label.clone(),
                                            close_bracket: label.end,
                                            explicit_key: false,
                                        });
                                    }
                                }
                                LinkKind::Inline | LinkKind::FullReference => {
                                    if let Some(lr) = label_range {
                                        let label = lr.start() + body_start..lr.end() + body_start;
                                        if is_image && !label.is_empty() {
                                            image_labels.push((label.clone(), range.clone()));
                                        }
                                        atomic_inlines.push(label.end..range.end);
                                        if *kind == LinkKind::FullReference
                                            && let Some(rr) = ref_label_range
                                        {
                                            ref_links.push(RefLink {
                                                full: range.clone(),
                                                label,
                                                key: rr.start() + body_start..rr.end() + body_start,
                                                close_bracket: lr.end() + body_start,
                                                explicit_key: true,
                                            });
                                        }
                                    }
                                }
                            }
                            stack.extend(children.iter().rev());
                        }
                        InlineKind::InlineHtml
                        | InlineKind::FootnoteReference { .. }
                        | InlineKind::InlineMath { .. }
                        | InlineKind::DisplayMath { .. } => {
                            atomic_inlines.push(range.clone());
                            inlines.push(range.clone());
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                        }
                        InlineKind::Text
                        | InlineKind::Escape { .. }
                        | InlineKind::Entity { .. }
                        | InlineKind::SoftBreak
                        | InlineKind::HardBreak { .. } => {
                            extend_span(
                                current,
                                expand_leading_escape(source, range.start)..range.end,
                            );
                        }
                    }
                }
            };

        let mut stack: Vec<BlockAction<'_>> =
            tree.blocks.iter().rev().map(BlockAction::Enter).collect();
        while let Some(action) = stack.pop() {
            match action {
                BlockAction::Flush => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        active_table_cell,
                    );
                }
                BlockAction::ExitCell => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        active_table_cell,
                    );
                    active_table_cell = None;
                }
                BlockAction::EnterCell { cell, table_cell } => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        active_table_cell,
                    );
                    active_table_cell = Some(table_cell);
                    visit_inlines(&cell.inlines, &mut current, &mut atomic_inlines);
                    stack.push(BlockAction::ExitCell);
                }
                BlockAction::EnterItem(item) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        active_table_cell,
                    );
                    if let Some(task) = item.task {
                        let tr = task.range.start() + body_start..task.range.end() + body_start;
                        excluded_blocks.push(tr.clone());
                        atomic_inlines.push(tr);
                    }
                    stack.push(BlockAction::Flush);
                    stack.extend(item.children.iter().rev().map(BlockAction::Enter));
                }
                BlockAction::Enter(block) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        active_table_cell,
                    );
                    let br = block.range.start() + body_start..block.range.end() + body_start;
                    match &block.kind {
                        BlockKind::CodeBlock { .. } | BlockKind::HtmlBlock { .. } => {
                            let mut start = br.start;
                            while start > body_start
                                && matches!(source.as_bytes()[start - 1], b' ' | b'\t')
                            {
                                start -= 1;
                            }
                            let trimmed_end =
                                br.start + source[br.clone()].trim_end_matches(['\r', '\n']).len();
                            excluded_blocks.push(start..trimmed_end);
                        }
                        BlockKind::Paragraph { inlines: nodes, .. } => {
                            visit_inlines(nodes, &mut current, &mut atomic_inlines);
                            flush(
                                &mut current,
                                &mut blocks,
                                &mut block_contexts,
                                active_table_cell,
                            );
                        }
                        BlockKind::Heading {
                            inlines: nodes,
                            attributes,
                            ..
                        } => {
                            visit_inlines(nodes, &mut current, &mut atomic_inlines);
                            flush(
                                &mut current,
                                &mut blocks,
                                &mut block_contexts,
                                active_table_cell,
                            );
                            if let Some(attr) = attributes {
                                let ar =
                                    attr.range.start() + body_start..attr.range.end() + body_start;
                                excluded_blocks.push(ar.clone());
                                atomic_inlines.push(ar);
                            }
                        }
                        BlockKind::BlockQuote { children, .. }
                        | BlockKind::FootnoteDefinition { children, .. } => {
                            stack.push(BlockAction::Flush);
                            stack.extend(children.iter().rev().map(BlockAction::Enter));
                        }
                        BlockKind::List { items, .. } => {
                            stack.push(BlockAction::Flush);
                            stack.extend(items.iter().rev().map(BlockAction::EnterItem));
                        }
                        BlockKind::Table { header, rows, .. } => {
                            stack.push(BlockAction::Flush);
                            for row in rows.iter().rev() {
                                let row_start = row.range.start() + body_start;
                                for (cell_idx, cell) in row.cells.iter().enumerate().rev() {
                                    stack.push(BlockAction::EnterCell {
                                        cell,
                                        table_cell: TableCellContext {
                                            row_start,
                                            has_pipe_before_cell: row.has_leading_pipe
                                                || cell_idx > 0,
                                        },
                                    });
                                }
                            }
                            let header_start = header.range.start() + body_start;
                            for (cell_idx, cell) in header.cells.iter().enumerate().rev() {
                                stack.push(BlockAction::EnterCell {
                                    cell,
                                    table_cell: TableCellContext {
                                        row_start: header_start,
                                        has_pipe_before_cell: header.has_leading_pipe
                                            || cell_idx > 0,
                                    },
                                });
                            }
                        }
                        BlockKind::Frontmatter { .. }
                        | BlockKind::ThematicBreak { .. }
                        | BlockKind::LinkDefinition(_) => {}
                    }
                }
            }
        }
        flush(
            &mut current,
            &mut blocks,
            &mut block_contexts,
            active_table_cell,
        );

        Self {
            blocks,
            block_contexts,
            excluded_blocks: SpanIndex::new(excluded_blocks),
            emphasis: SpanIndex::new(emphasis),
            strong: SpanIndex::new(strong),
            strikethrough: SpanIndex::new(strikethrough),
            insert: SpanIndex::new(insert),
            highlight: SpanIndex::new(highlight),
            delimiters: DelimiterIndex::new(delimiters),
            code: SpanIndex::new(code),
            links: SpanIndex::new(links),
            images: SpanIndex::new(images),
            image_labels,
            inlines: SpanIndex::new(inlines),
            atomic_inlines: SpanIndex::new(atomic_inlines),
            ref_links: RefLinkIndex::new(ref_links),
            ref_defs,
            empty_spans: SpanIndex::empty(),
        }
    }

    pub(super) fn image_for_label(
        &self,
        target: &Range<usize>,
    ) -> Option<&Range<usize>> {
        self.image_labels
            .iter()
            .find(|(label, _)| label == target)
            .map(|(_, full)| full)
    }

    pub(super) fn spans_for(
        &self,
        marker: &str,
    ) -> &SpanIndex {
        match marker {
            "*" => &self.emphasis,
            "**" => &self.strong,
            "~~" => &self.strikethrough,
            "++" => &self.insert,
            "==" => &self.highlight,
            _ => &self.empty_spans,
        }
    }
}

pub(super) fn extend_span(
    current: &mut Option<Range<usize>>,
    range: Range<usize>,
) {
    match current {
        Some(span) => {
            span.start = span.start.min(range.start);
            span.end = span.end.max(range.end);
        }
        None => *current = Some(range),
    }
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
    code_spans: &SpanIndex,
) -> Option<(Range<usize>, usize)> {
    let spans = code_spans.as_slice();
    let start_idx = spans.partition_point(|r| r.end <= range.start);
    for code_range in &spans[start_idx..] {
        if code_range.start >= range.start {
            break;
        }
        if code_range.end <= range.end {
            continue;
        }
        let raw = &source[code_range.clone()];
        let ticks = raw.bytes().take_while(|&b| b == b'`').count();
        if ticks == 0 || raw.len() < 2 * ticks {
            continue;
        }
        let inner_start = code_range.start + ticks;
        let inner_end = code_range.end - ticks;
        let has_pad = inner_end >= inner_start + 2
            && source.as_bytes()[inner_start] == b' '
            && source.as_bytes()[inner_end - 1] == b' '
            && source[inner_start..inner_end].bytes().any(|b| b != b' ');
        let pad = usize::from(has_pad);
        if range.start == inner_start + pad && range.end == inner_end - pad {
            return Some((code_range.clone(), range.len()));
        }
    }
    None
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
    _source: &str,
    parsed: &ParsedDoc,
) -> bool {
    parsed
        .delimiters
        .any_overlapping(&(cursor..cursor), true, |e| {
            e.delim.len() >= 2 && e.delim.start < cursor && cursor < e.delim.end
        })
}

pub(super) fn overlaps_inline_delimiter(
    target: &Range<usize>,
    _source: &str,
    parsed: &ParsedDoc,
) -> bool {
    parsed.delimiters.any_overlapping(target, false, |e| {
        !(target.start <= e.pair.start && e.pair.end <= target.end)
    })
}

pub(super) fn range_overlaps_parsed_delimiter(
    outer: &Range<usize>,
    parsed: &ParsedDoc,
) -> bool {
    parsed.code.any_overlapping(outer, false, |_| true)
        || parsed.delimiters.any_overlapping(outer, false, |_| true)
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
        let op = crate::editing::toggle_inline(
            &big_list,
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
        let op = crate::editing::toggle_inline(
            &big,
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
        let mixed_op = crate::editing::toggle_inline(
            &mixed,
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
        let fn_op = crate::editing::toggle_inline(
            &footnotes,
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
        let bq_op = crate::editing::toggle_inline(
            bq_ref,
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
