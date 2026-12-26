use std::ops::Range;

use super::EditOp;
use crate::markdown;
use crate::selection::Selection;

#[derive(Clone, Copy)]
pub(super) struct BlockSlice<'a> {
    pub(super) source: &'a str,
    pub(super) body_start: usize,
    pub(super) span: &'a Range<usize>,
    pub(super) in_table: bool,
    pub(super) ref_links: &'a RefLinkIndex,
    pub(super) all_ref_defs: &'a str,
}

pub(super) fn overlaps_atomic_interior(
    range: &Range<usize>,
    atomics: &SpanIndex,
) -> bool {
    atomics.any_overlapping(range, false, |a| {
        !(range.start <= a.start && a.end <= range.end)
    })
}

pub(super) fn neighbor_style_signature(
    markdown: &str,
    excluded: &Range<usize>,
) -> String {
    use pulldown_cmark::Event;
    use pulldown_cmark::Parser;
    use pulldown_cmark::Tag;
    use pulldown_cmark::TagEnd;

    let opts = markdown::options();
    let mut sig = String::with_capacity(markdown.len());
    let mut em = 0usize;
    let mut strong = 0usize;
    let mut strike = 0usize;
    let mut link = 0usize;
    for (event, r) in Parser::new_ext(markdown, opts).into_offset_iter() {
        match event {
            Event::Start(Tag::Emphasis) => em += 1,
            Event::End(TagEnd::Emphasis) => em = em.saturating_sub(1),
            Event::Start(Tag::Strong) => strong += 1,
            Event::End(TagEnd::Strong) => strong = strong.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => strike += 1,
            Event::End(TagEnd::Strikethrough) => strike = strike.saturating_sub(1),
            Event::Start(Tag::Link { .. }) => link += 1,
            Event::End(TagEnd::Link) => link = link.saturating_sub(1),
            Event::Text(t) => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                if r.end <= excluded.start || r.start >= excluded.end {
                    for ch in t.chars() {
                        sig.push(tag);
                        sig.push(ch);
                    }
                } else if t.len() == r.len() {
                    for (rel, ch) in t.char_indices() {
                        let abs = r.start + rel;
                        if abs < excluded.start || abs >= excluded.end {
                            sig.push(tag);
                            sig.push(ch);
                        }
                    }
                }
            }
            Event::Code(t) if r.end <= excluded.start || r.start >= excluded.end => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                for ch in t.chars() {
                    sig.push(tag);
                    sig.push(ch);
                }
            }
            Event::InlineMath(t) if r.end <= excluded.start || r.start >= excluded.end => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                sig.push('\0');
                sig.push('M');
                sig.push(tag);
                sig.push_str(&t);
                sig.push('\0');
            }
            Event::DisplayMath(t) if r.end <= excluded.start || r.start >= excluded.end => {
                let flags = u8::from(em > 0)
                    | (u8::from(strong > 0) << 1)
                    | (u8::from(strike > 0) << 2)
                    | (u8::from(link > 0) << 3);
                let tag = char::from(b'a' + flags);
                sig.push('\0');
                sig.push('D');
                sig.push(tag);
                sig.push_str(&t);
                sig.push('\0');
            }
            _ => {}
        }
    }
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
    let ref_defs = block.all_ref_defs;
    let mut before = String::with_capacity(prefix.len() + ctx.len() + ref_defs.len());
    before.push_str(prefix);
    before.push_str(&source[ctx.clone()]);
    before.push_str(ref_defs);

    let mut after =
        String::with_capacity(prefix.len() + ctx.len() + replacement.len() + ref_defs.len());
    after.push_str(prefix);
    after.push_str(&source[ctx.start..edit_range.start]);
    after.push_str(replacement);
    after.push_str(&source[edit_range.end..ctx.end]);
    after.push_str(ref_defs);

    let local_before = before_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..before_excl.end.saturating_sub(ctx.start) + prefix.len();
    let local_after = after_excl.start.saturating_sub(ctx.start) + prefix.len()
        ..after_excl.end.saturating_sub(ctx.start) + prefix.len();
    neighbor_style_signature(&before, &local_before)
        == neighbor_style_signature(&after, &local_after)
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
    if ctx.in_table {
        // Table cell text cannot trigger block-level syntax such as headings
        // or lists; prefix with `"x "` so the isolated cell stays inline.
        return (span, "x ");
    }
    let line_start = source[body_start..span.start]
        .rfind('\n')
        .map_or(body_start, |i| body_start + i + 1);
    let line_end = source[span.end..]
        .find('\n')
        .map_or(source.len(), |i| span.end + i);
    // Drop excess 4+ space indentation on line 0 (for example a nested list
    // item or continuation paragraph inside a list) so the isolated block does
    // not turn into an indented code block while still catching real block
    // markers such as `# `, `- `, or `> `.
    let lead_spaces = source[line_start..span.start]
        .bytes()
        .take_while(|&b| b == b' ')
        .count();
    let ctx_start = if lead_spaces >= 4 {
        line_start + lead_spaces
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

pub(super) struct ParsedDoc {
    pub(super) blocks: Vec<Range<usize>>,
    pub(super) block_contexts: Vec<(Range<usize>, bool)>,
    pub(super) excluded_blocks: SpanIndex,
    pub(super) emphasis: SpanIndex,
    pub(super) strong: SpanIndex,
    pub(super) strikethrough: SpanIndex,
    pub(super) code: SpanIndex,
    pub(super) links: SpanIndex,
    pub(super) images: SpanIndex,
    pub(super) image_labels: Vec<(Range<usize>, Range<usize>)>,
    pub(super) inlines: SpanIndex,
    pub(super) atomic_inlines: SpanIndex,
    pub(super) ref_links: RefLinkIndex,
    pub(super) all_ref_defs: String,
    pub(super) empty_spans: SpanIndex,
}

pub(super) fn in_frontmatter(
    source: &str,
    body_start: usize,
    offset: usize,
) -> bool {
    body_start > 0
        && (offset < body_start || (offset == body_start && !source[..body_start].ends_with('\n')))
}

impl ParsedDoc {
    pub(super) fn parse(
        source: &str,
        body_start: usize,
        selection: &Range<usize>,
    ) -> Self {
        use pulldown_cmark::Event;
        use pulldown_cmark::LinkType;
        use pulldown_cmark::Parser;
        use pulldown_cmark::Tag;
        use pulldown_cmark::TagEnd;

        let opts = markdown::options();
        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut block_contexts: Vec<(Range<usize>, bool)> = Vec::new();
        let mut excluded_blocks: Vec<Range<usize>> = Vec::new();
        let mut emphasis: Vec<Range<usize>> = Vec::new();
        let mut strong: Vec<Range<usize>> = Vec::new();
        let mut strikethrough: Vec<Range<usize>> = Vec::new();
        let mut code: Vec<Range<usize>> = Vec::new();
        let mut links: Vec<Range<usize>> = Vec::new();
        let mut images: Vec<Range<usize>> = Vec::new();
        let mut image_labels: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut inlines: Vec<Range<usize>> = Vec::new();
        let mut atomic_inlines: Vec<Range<usize>> = Vec::new();
        let mut ref_links: Vec<RefLink> = Vec::new();
        let mut link_stack: Vec<(Range<usize>, usize, LinkType, usize)> = Vec::new();
        let mut current: Option<Range<usize>> = None;
        let mut in_code_block = false;
        let mut in_table_cell = false;

        let flush = |current: &mut Option<Range<usize>>,
                     blocks: &mut Vec<Range<usize>>,
                     block_contexts: &mut Vec<(Range<usize>, bool)>,
                     in_table_cell: bool| {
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
                        block_contexts.push((span, in_table_cell));
                    }
                }
            }
        };

        let parser = Parser::new_ext(&source[body_start..], opts);
        let mut all_ref_defs = String::new();
        for (label, _) in parser.reference_definitions().iter() {
            all_ref_defs.push_str("\n\n[");
            all_ref_defs.push_str(label.as_ref());
            all_ref_defs.push_str("]: u");
        }
        for (event, raw_range) in parser.into_offset_iter() {
            let range = raw_range.start + body_start..raw_range.end + body_start;
            if let Some(active) = link_stack.last_mut()
                && !matches!(
                    event,
                    Event::Start(Tag::Link { .. } | Tag::Image { .. })
                        | Event::End(TagEnd::Link | TagEnd::Image)
                )
            {
                active.3 = active.3.max(range.end);
            }
            match event {
                Event::Start(Tag::CodeBlock(_)) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    let start =
                        markdown::leading_horizontal_ws_start(source, body_start, range.start);
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    excluded_blocks.push(start..trimmed_end);
                    in_code_block = true;
                }
                Event::End(TagEnd::CodeBlock) => {
                    in_code_block = false;
                }
                _ if in_code_block => {}
                Event::Start(Tag::HtmlBlock) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    let start =
                        markdown::leading_horizontal_ws_start(source, body_start, range.start);
                    let trimmed_end =
                        range.start + source[range.clone()].trim_end_matches(['\r', '\n']).len();
                    excluded_blocks.push(start..trimmed_end);
                }
                Event::Start(Tag::TableCell) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    in_table_cell = true;
                }
                Event::End(TagEnd::TableCell) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    in_table_cell = false;
                }
                Event::Start(
                    Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::Item
                    | Tag::BlockQuote(_)
                    | Tag::List(_)
                    | Tag::Table(_)
                    | Tag::TableHead
                    | Tag::TableRow
                    | Tag::FootnoteDefinition(_),
                )
                | Event::End(
                    TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::BlockQuote(_)
                    | TagEnd::List(_)
                    | TagEnd::Table
                    | TagEnd::TableHead
                    | TagEnd::TableRow
                    | TagEnd::FootnoteDefinition
                    | TagEnd::HtmlBlock,
                )
                | Event::Rule => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                }
                Event::TaskListMarker(_) => {
                    flush(
                        &mut current,
                        &mut blocks,
                        &mut block_contexts,
                        in_table_cell,
                    );
                    if range.start < range.end {
                        excluded_blocks.push(range.clone());
                        atomic_inlines.push(range.clone());
                    }
                }
                Event::Start(Tag::Emphasis) => {
                    if range.start < range.end {
                        emphasis.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(Tag::Strong) => {
                    if range.start < range.end {
                        strong.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Code(_) => {
                    if range.start < range.end {
                        code.push(range.clone());
                        inlines.push(range.clone());
                        let start = expand_leading_escape(source, range.start);
                        extend_span(&mut current, start..range.end);
                    }
                }
                Event::Start(
                    ref tag @ (Tag::Link { link_type, .. } | Tag::Image { link_type, .. }),
                ) if range.start < range.end => {
                    let is_image = matches!(tag, Tag::Image { .. });
                    let end = markdown::collapsed_ref_end(source, range.end, link_type);
                    if is_image {
                        images.push(range.start..end);
                    } else {
                        links.push(range.start..end);
                    }
                    if let Some(parent) = link_stack.last_mut() {
                        parent.3 = parent.3.max(end);
                    }
                    let label_start = range.start + if is_image { 2 } else { 1 };
                    link_stack.push((range.start..end, label_start, link_type, label_start));
                    match link_type {
                        LinkType::Shortcut
                            if end > label_start + 1
                                && source.as_bytes().get(end - 1) == Some(&b']') =>
                        {
                            if is_image {
                                image_labels.push((label_start..end - 1, range.start..end));
                            }
                            ref_links.push(RefLink {
                                full: range.start..end,
                                label: label_start..end - 1,
                                key: label_start..end - 1,
                                close_bracket: end - 1,
                                explicit_key: false,
                            });
                        }
                        LinkType::Collapsed
                            if end > label_start + 3 && source.get(end - 3..end) == Some("][]") =>
                        {
                            if is_image {
                                image_labels.push((label_start..end - 3, range.start..end));
                            }
                            atomic_inlines.push(end - 3..end);
                            ref_links.push(RefLink {
                                full: range.start..end,
                                label: label_start..end - 3,
                                key: label_start..end - 3,
                                close_bracket: end - 3,
                                explicit_key: false,
                            });
                        }
                        LinkType::Autolink | LinkType::Email => {
                            atomic_inlines.push(range.start..end);
                        }
                        _ => {}
                    }
                    inlines.push(range.start..end);
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..end);
                }
                Event::End(end_tag @ (TagEnd::Link | TagEnd::Image)) => {
                    let is_image = matches!(end_tag, TagEnd::Image);
                    if let Some((full, label_start, link_type, child_end)) = link_stack.pop()
                        && matches!(
                            link_type,
                            LinkType::Inline | LinkType::Reference | LinkType::ReferenceUnknown
                        )
                    {
                        let bytes = source.as_bytes();
                        if let Some(close) = markdown::find_bracket_label_close(
                            source,
                            &full,
                            label_start,
                            child_end,
                        ) && close < full.end
                        {
                            if is_image && close > label_start {
                                image_labels.push((label_start..close, full.clone()));
                            }
                            // Protect the link/image destination or reference
                            // key tail (`](url)` / `][id]`) from inline edits.
                            atomic_inlines.push(close..full.end);
                            if link_type == LinkType::Reference
                                && full.end > close + 3
                                && bytes.get(close + 1) == Some(&b'[')
                                && bytes.get(full.end - 1) == Some(&b']')
                            {
                                ref_links.push(RefLink {
                                    full: full.clone(),
                                    label: label_start..close,
                                    key: close + 2..full.end - 1,
                                    close_bracket: close,
                                    explicit_key: true,
                                });
                            }
                        }
                    }
                }
                Event::Start(Tag::Strikethrough) if range.start < range.end => {
                    strikethrough.push(range.clone());
                    inlines.push(range.clone());
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                Event::InlineHtml(_)
                | Event::FootnoteReference(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                    if range.start < range.end =>
                {
                    atomic_inlines.push(range.clone());
                    inlines.push(range.clone());
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                Event::Text(_) | Event::SoftBreak | Event::HardBreak if range.start < range.end => {
                    // Include a leading backslash escape prefix so escaped text
                    // like `\# title` or `\**` stays intact inside the span.
                    let start = expand_leading_escape(source, range.start);
                    extend_span(&mut current, start..range.end);
                }
                _ => {}
            }
        }
        flush(
            &mut current,
            &mut blocks,
            &mut block_contexts,
            in_table_cell,
        );
        Self {
            blocks,
            block_contexts,
            excluded_blocks: SpanIndex::new(excluded_blocks),
            emphasis: SpanIndex::new(emphasis),
            strong: SpanIndex::new(strong),
            strikethrough: SpanIndex::new(strikethrough),
            code: SpanIndex::new(code),
            links: SpanIndex::new(links),
            images: SpanIndex::new(images),
            image_labels,
            inlines: SpanIndex::new(inlines),
            atomic_inlines: SpanIndex::new(atomic_inlines),
            ref_links: RefLinkIndex::new(ref_links),
            all_ref_defs,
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
    source: &str,
    parsed: &ParsedDoc,
) -> bool {
    let probe = cursor..cursor;
    let strictly_inside = |start: usize, end: usize| start < cursor && cursor < end;
    if parsed.strong.any_overlapping(&probe, true, |s| {
        s.len() >= 4 && (strictly_inside(s.start, s.start + 2) || strictly_inside(s.end - 2, s.end))
    }) {
        return true;
    }
    if parsed.strikethrough.any_overlapping(&probe, true, |s| {
        let d = source[s.clone()]
            .bytes()
            .take_while(|&b| b == b'~')
            .count()
            .min(2);
        d >= 2
            && s.len() >= 2 * d
            && (strictly_inside(s.start, s.start + d) || strictly_inside(s.end - d, s.end))
    }) {
        return true;
    }
    parsed.code.any_overlapping(&probe, true, |c| {
        let ticks = source[c.clone()].bytes().take_while(|&b| b == b'`').count();
        ticks >= 2
            && c.len() >= 2 * ticks
            && (strictly_inside(c.start, c.start + ticks) || strictly_inside(c.end - ticks, c.end))
    })
}

pub(super) fn overlaps_inline_delimiter(
    target: &Range<usize>,
    source: &str,
    parsed: &ParsedDoc,
) -> bool {
    let check = |spans: &SpanIndex, delim_len: usize| {
        spans.any_overlapping(target, false, |s| {
            if target.start <= s.start && s.end <= target.end {
                return false;
            }
            s.len() < 2 * delim_len
                || target.start < s.start + delim_len
                || target.end > s.end - delim_len
        })
    };
    if check(&parsed.emphasis, 1) || check(&parsed.strong, 2) {
        return true;
    }
    parsed.strikethrough.any_overlapping(target, false, |s| {
        if target.start <= s.start && s.end <= target.end {
            return false;
        }
        let d = source[s.clone()]
            .bytes()
            .take_while(|&b| b == b'~')
            .count()
            .min(2);
        s.len() < 2 * d || target.start < s.start + d || target.end > s.end - d
    })
}

pub(super) fn range_overlaps_parsed_delimiter(
    outer: &Range<usize>,
    parsed: &ParsedDoc,
) -> bool {
    let overlaps = |a: usize, b: usize| a < outer.end && outer.start < b;
    if parsed.emphasis.any_overlapping(outer, false, |s| {
        s.len() >= 2 && (overlaps(s.start, s.start + 1) || overlaps(s.end - 1, s.end))
    }) {
        return true;
    }
    if parsed.strong.any_overlapping(outer, false, |s| {
        s.len() >= 4 && (overlaps(s.start, s.start + 2) || overlaps(s.end - 2, s.end))
    }) {
        return true;
    }
    parsed.code.any_overlapping(outer, false, |_| true)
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

pub(super) fn list_marker_width(
    marker_start_col: usize,
    marker_len: usize,
    after_marker: &str,
) -> (usize, usize) {
    let ws_bytes = after_marker.len() - after_marker.trim_start_matches([' ', '\t']).len();
    let after_marker_col = marker_start_col + marker_len;
    let content_col = markdown::advance_columns(after_marker_col, &after_marker[..ws_bytes]);
    let pad_cols = content_col - after_marker_col;
    // CommonMark Spec 5.2: an empty item or >= 5 spaces of padding after the
    // marker uses a 1-column content offset after the marker.
    let effective_pad = if after_marker[ws_bytes..].is_empty() || pad_cols >= 5 {
        1
    } else {
        pad_cols.max(1)
    };
    (ws_bytes, marker_len + effective_pad)
}

pub(super) fn task_marker_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
    {
        if bytes.len() == 3 {
            Some(3)
        } else if matches!(bytes[3], b' ' | b'\t') {
            Some(4)
        } else {
            None
        }
    } else {
        None
    }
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
    fn post_edit_selection_snaps_to_grapheme_boundaries_on_unwrap() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        //    emphasis uses indexed span lookups instead of quadratic scans.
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
    }

    #[test]
    fn cursor_only_formatting_and_links_are_no_ops_in_code_blocks() {
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
        use crossterm::event::Event;
        use crossterm::event::KeyEvent;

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
