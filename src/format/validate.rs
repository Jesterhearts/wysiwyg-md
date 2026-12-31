//! Direct structural semantic-equivalence validation for formatted Markdown.
//!
//! Architectural rationale:
//! - Instead of materializing parallel shadow ASTs, we walk `(before_tree,
//!   after_tree)` in lockstep and compare their semantic content directly. A
//!   small `(ptr_a, len_a, ptr_b, len_b)` equality cache avoids re-comparing
//!   shared `Arc<str>` link/image destinations and titles across repeated
//!   references, and sparse table rows are compared without allocating missing
//!   columns.
//! - Matching upstream `mdformat`, formatting is Markdown-scoped rather than an
//!   HTML5 parser: CommonMark `HtmlBlock`s (including trailing whitespace in
//!   unterminated HTML blocks at EOF) are compared verbatim, while inline HTML
//!   tags embedded inside Markdown paragraphs follow standard Markdown inline
//!   whitespace normalization.

use std::collections::HashSet;
use std::sync::Arc;

use md_syntax::CodeBlockKind;
use md_syntax::DocumentTree;
use md_syntax::HeadingAttributes;
use md_syntax::InlineList;
use md_syntax::InlineNode;
use md_syntax::InlineNodeKind;
use md_syntax::ListKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TaskState;
use md_syntax::TextLine;
use md_syntax::block::count_table_row_cells;
use md_syntax::block::is_html_block_terminated;
use md_syntax::code_block_content;
use md_syntax::html_block_content;
use md_syntax::slice_in_lines;
use md_syntax::unescape_table_pipes;

use super::text::normalize_newlines;

/// Returns `true` if `(before_src, before_tree)` and `(after_src, after_tree)`
/// represent the same Markdown document semantically.
pub(super) fn semantically_equivalent(
    before_src: &str,
    before_tree: &DocumentTree,
    after_src: &str,
    after_tree: &DocumentTree,
) -> bool {
    let mut validator = Validator {
        before_src,
        after_src,
        equal_arcs: HashSet::new(),
    };
    let a = before_tree.root().children();
    let b = after_tree.root().children();
    validator.blocks_eq(&a, &b, true)
}

struct Validator<'a> {
    before_src: &'a str,
    after_src: &'a str,
    /// Caches `(before_ptr, before_len, after_ptr, after_len)` pairs that
    /// compared equal so repeated references sharing an `Arc<str>` compare in
    /// O(1) without cloning or rehashing string contents.
    equal_arcs: HashSet<(usize, usize, usize, usize)>,
}

impl Validator<'_> {
    fn blocks_eq(
        &mut self,
        a: &[SyntaxNode],
        b: &[SyntaxNode],
        at_top_level: bool,
    ) -> bool {
        let mut ia = a
            .iter()
            .filter(|blk| blk.kind() != SyntaxKind::LinkDefinition)
            .peekable();
        let mut ib = b
            .iter()
            .filter(|blk| blk.kind() != SyntaxKind::LinkDefinition)
            .peekable();
        loop {
            match (ia.next(), ib.next()) {
                (Some(ba), Some(bb)) => {
                    let is_final_top_level =
                        at_top_level && ia.peek().is_none() && ib.peek().is_none();
                    if !self.block_eq(ba, bb, is_final_top_level) {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    }

    fn block_eq(
        &mut self,
        a: &SyntaxNode,
        b: &SyntaxNode,
        is_final_top_level: bool,
    ) -> bool {
        match (a.kind(), b.kind()) {
            (SyntaxKind::Frontmatter, SyntaxKind::Frontmatter) => {
                let Some(fa) = a.as_frontmatter() else {
                    return false;
                };
                let Some(fb) = b.as_frontmatter() else {
                    return false;
                };
                if fa.kind != fb.kind {
                    return false;
                }
                if fa
                    .open_fence
                    .slice(self.before_src)
                    .trim_end_matches([' ', '\t', '\r'])
                    != fb
                        .open_fence
                        .slice(self.after_src)
                        .trim_end_matches([' ', '\t', '\r'])
                {
                    return false;
                }
                if fa
                    .close_fence
                    .slice(self.before_src)
                    .trim_end_matches([' ', '\t', '\r'])
                    != fb
                        .close_fence
                        .slice(self.after_src)
                        .trim_end_matches([' ', '\t', '\r'])
                {
                    return false;
                }
                let mut body_a = normalize_newlines(fa.body.slice(self.before_src));
                if !body_a.is_empty() && !body_a.ends_with('\n') {
                    body_a.push('\n');
                }
                let mut body_b = normalize_newlines(fb.body.slice(self.after_src));
                if !body_b.is_empty() && !body_b.ends_with('\n') {
                    body_b.push('\n');
                }
                body_a == body_b
            }
            (SyntaxKind::Heading, SyntaxKind::Heading) => {
                let (Some(ha), Some(hb)) = (a.heading_info(), b.heading_info()) else {
                    return false;
                };
                let (Some(lines_a), Some(lines_b)) = (a.text_lines(), b.text_lines()) else {
                    return false;
                };
                let (Some(inlines_a), Some(inlines_b)) = (a.inlines(), b.inlines()) else {
                    return false;
                };
                // `markdown::anchor` accepts generated slugs even when an
                // explicit `{#id}` attribute is present, so always validate
                // that the generated heading slug stays unchanged.
                let anchor_eq = a.heading_anchor() == b.heading_anchor();
                ha.level == hb.level
                    && heading_attrs_eq(ha.attributes.as_ref(), hb.attributes.as_ref())
                    && anchor_eq
                    && self.inlines_eq(&lines_a, &inlines_a, &lines_b, &inlines_b, true, false)
            }
            (SyntaxKind::Paragraph, SyntaxKind::Paragraph) => {
                let (Some(lines_a), Some(lines_b)) = (a.text_lines(), b.text_lines()) else {
                    return false;
                };
                let (Some(inlines_a), Some(inlines_b)) = (a.inlines(), b.inlines()) else {
                    return false;
                };
                self.inlines_eq(&lines_a, &inlines_a, &lines_b, &inlines_b, false, false)
            }
            (SyntaxKind::BlockQuote, SyntaxKind::BlockQuote) => {
                let ca = a.children();
                let cb = b.children();
                a.blockquote_alert().map(|x| x.kind) == b.blockquote_alert().map(|x| x.kind)
                    && self.blocks_eq(&ca, &cb, false)
            }
            (SyntaxKind::List, SyntaxKind::List) => {
                let (Some(la), Some(lb)) = (a.list_info(), b.list_info()) else {
                    return false;
                };
                let start_a = match la.kind {
                    ListKind::Bullet { .. } => None,
                    ListKind::Ordered { start, .. } => Some(start),
                };
                let start_b = match lb.kind {
                    ListKind::Bullet { .. } => None,
                    ListKind::Ordered { start, .. } => Some(start),
                };
                if start_a != start_b || la.tight != lb.tight || la.item_count != lb.item_count {
                    return false;
                }
                let ia = a.children();
                let ib = b.children();
                ia.iter()
                    .zip(ib.iter())
                    .all(|(xa, xb)| self.list_item_eq(xa, xb))
            }
            (SyntaxKind::CodeBlock, SyntaxKind::CodeBlock) => {
                let (Some(ka), Some(kb)) = (a.code_block_kind(), b.code_block_kind()) else {
                    return false;
                };
                let (Some(la), Some(lb)) = (a.code_lines(), b.code_lines()) else {
                    return false;
                };
                let info_a = match &ka {
                    CodeBlockKind::Fenced { info, .. } => info.as_str(),
                    CodeBlockKind::Indented => "",
                };
                let info_b = match &kb {
                    CodeBlockKind::Fenced { info, .. } => info.as_str(),
                    CodeBlockKind::Indented => "",
                };
                info_a == info_b
                    && code_block_content(self.before_src, &ka, &la)
                        == code_block_content(self.after_src, &kb, &lb)
            }
            (SyntaxKind::HtmlBlock, SyntaxKind::HtmlBlock) => {
                let (Some(ka), Some(kb)) = (a.html_block_kind(), b.html_block_kind()) else {
                    return false;
                };
                let (Some(la), Some(lb)) = (a.html_lines(), b.html_lines()) else {
                    return false;
                };
                let term_a = is_html_block_terminated(ka, &la, self.before_src);
                let term_b = is_html_block_terminated(kb, &lb, self.after_src);
                if !term_a || !term_b {
                    if term_a != term_b {
                        return false;
                    }
                    if is_final_top_level {
                        let raw_a = normalize_newlines(&self.before_src[a.range().start()..]);
                        let raw_b = normalize_newlines(&self.after_src[b.range().start()..]);
                        return raw_a == raw_b;
                    }
                    let last_a_has_nl = la
                        .last()
                        .is_some_and(|l| l.range.slice(self.before_src).ends_with(['\n', '\r']));
                    let last_b_has_nl = lb
                        .last()
                        .is_some_and(|l| l.range.slice(self.after_src).ends_with(['\n', '\r']));
                    if last_a_has_nl != last_b_has_nl {
                        return false;
                    }
                }
                html_block_content(self.before_src, &la) == html_block_content(self.after_src, &lb)
            }
            (SyntaxKind::Table, SyntaxKind::Table) => {
                let (Some(aa), Some(ab)) = (a.table_alignments(), b.table_alignments()) else {
                    return false;
                };
                let rows_a = a.children();
                let rows_b = b.children();
                if aa.as_ref() != ab.as_ref() || rows_a.len() != rows_b.len() {
                    return false;
                }
                let (Some((ha, ra)), Some((hb, rb))) = (rows_a.split_first(), rows_b.split_first())
                else {
                    return rows_a.is_empty() && rows_b.is_empty();
                };
                let cols = aa.len();
                if !self.table_row_cells_eq(ha, hb, cols) {
                    return false;
                }
                ra.iter().zip(rb.iter()).all(|(row_a, row_b)| {
                    let excess_a = count_table_row_cells(row_a.range().slice(self.before_src))
                        .saturating_sub(cols);
                    let excess_b = count_table_row_cells(row_b.range().slice(self.after_src))
                        .saturating_sub(cols);
                    excess_a == excess_b && self.table_row_cells_eq(row_a, row_b, cols)
                })
            }
            (SyntaxKind::FootnoteDefinition, SyntaxKind::FootnoteDefinition) => {
                let (Some(fa), Some(fb)) = (a.footnote_def_info(), b.footnote_def_info()) else {
                    return false;
                };
                let ca = a.children();
                let cb = b.children();
                fa.label == fb.label && self.blocks_eq(&ca, &cb, false)
            }
            (SyntaxKind::ThematicBreak, SyntaxKind::ThematicBreak) => true,
            _ => false,
        }
    }

    fn list_item_eq(
        &mut self,
        a: &SyntaxNode,
        b: &SyntaxNode,
    ) -> bool {
        let (Some(ia), Some(ib)) = (a.list_item_info(), b.list_item_info()) else {
            return false;
        };
        let task_eq = match (ia.task, ib.task) {
            (None, None) => true,
            (Some(ta), Some(tb)) => match (ta.state, tb.state) {
                (TaskState::Unchecked, TaskState::Unchecked)
                | (TaskState::Checked, TaskState::Checked)
                | (TaskState::Canceled, TaskState::Canceled) => true,
                (TaskState::Partial, TaskState::Partial) => {
                    ta.range.slice(self.before_src) == tb.range.slice(self.after_src)
                }
                _ => false,
            },
            _ => false,
        };
        let ca = a.children();
        let cb = b.children();
        task_eq && self.blocks_eq(&ca, &cb, false)
    }

    /// Compares two table rows up to `cols` without allocating missing cells.
    /// Trailing empty cells are treated as equivalent to absent cells.
    fn table_row_cells_eq(
        &mut self,
        row_a: &SyntaxNode,
        row_b: &SyntaxNode,
        cols: usize,
    ) -> bool {
        let len_a = active_table_cell_len(row_a, cols);
        let len_b = active_table_cell_len(row_b, cols);
        if len_a != len_b {
            return false;
        }
        for i in 0..len_a {
            let (Some(cell_a), Some(cell_b)) = (row_a.table_cell(i), row_b.table_cell(i)) else {
                return false;
            };
            let (Some(inlines_a), Some(inlines_b)) =
                (row_a.table_cell_inlines(i), row_b.table_cell_inlines(i))
            else {
                return false;
            };
            let lines_a = [TextLine {
                range: cell_a.content,
                synthesized_spaces: 0,
            }];
            let lines_b = [TextLine {
                range: cell_b.content,
                synthesized_spaces: 0,
            }];
            if !self.inlines_eq(&lines_a, &inlines_a, &lines_b, &inlines_b, false, true) {
                return false;
            }
        }
        true
    }

    fn inlines_eq(
        &mut self,
        lines_a: &[TextLine],
        inlines_a: &InlineList,
        lines_b: &[TextLine],
        inlines_b: &InlineList,
        in_heading: bool,
        in_table_cell: bool,
    ) -> bool {
        let mut idx_a = 0usize;
        let mut idx_b = 0usize;
        let mut pending_space_a = false;
        let mut pending_space_b = false;

        loop {
            let tok_a = next_inline_token(
                self.before_src,
                lines_a,
                inlines_a,
                &mut idx_a,
                &mut pending_space_a,
                in_heading,
                in_table_cell,
            );
            let tok_b = next_inline_token(
                self.after_src,
                lines_b,
                inlines_b,
                &mut idx_b,
                &mut pending_space_b,
                in_heading,
                in_table_cell,
            );
            match (tok_a, tok_b) {
                (None, None) => return true,
                (Some(InlineToken::Text(ta)), Some(InlineToken::Text(tb))) => {
                    if ta != tb {
                        return false;
                    }
                }
                (Some(InlineToken::InlineHtml(ha)), Some(InlineToken::InlineHtml(hb))) => {
                    if ha != hb {
                        return false;
                    }
                }
                (Some(InlineToken::Node(na)), Some(InlineToken::Node(nb))) => {
                    if !self.inline_node_eq(lines_a, &na, lines_b, &nb, in_heading, in_table_cell) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }

    fn inline_node_eq(
        &mut self,
        lines_a: &[TextLine],
        a: &InlineNode,
        lines_b: &[TextLine],
        b: &InlineNode,
        in_heading: bool,
        in_table_cell: bool,
    ) -> bool {
        match (a.kind(), b.kind()) {
            (InlineNodeKind::HardBreak { .. }, InlineNodeKind::HardBreak { .. }) => true,
            (
                InlineNodeKind::CodeSpan { value: va, .. },
                InlineNodeKind::CodeSpan { value: vb, .. },
            ) => va == vb,
            (InlineNodeKind::Emphasis { .. }, InlineNodeKind::Emphasis { .. })
            | (InlineNodeKind::Strong { .. }, InlineNodeKind::Strong { .. })
            | (InlineNodeKind::Strikethrough { .. }, InlineNodeKind::Strikethrough { .. })
            | (InlineNodeKind::Superscript, InlineNodeKind::Superscript)
            | (InlineNodeKind::Subscript, InlineNodeKind::Subscript)
            | (InlineNodeKind::Insert, InlineNodeKind::Insert)
            | (InlineNodeKind::Highlight, InlineNodeKind::Highlight) => {
                let ca = a.children_list();
                let cb = b.children_list();
                self.inlines_eq(lines_a, &ca, lines_b, &cb, in_heading, in_table_cell)
            }
            (
                InlineNodeKind::Link {
                    destination: da,
                    title: ta,
                    ..
                },
                InlineNodeKind::Link {
                    destination: db,
                    title: tb,
                    ..
                },
            ) => {
                let ca = a.children_list();
                let cb = b.children_list();
                self.arc_str_eq(da, db)
                    && self.opt_title_eq(ta.as_ref(), tb.as_ref())
                    && self.inlines_eq(lines_a, &ca, lines_b, &cb, in_heading, in_table_cell)
            }
            (
                InlineNodeKind::Image {
                    destination: da,
                    title: ta,
                    ..
                },
                InlineNodeKind::Image {
                    destination: db,
                    title: tb,
                    ..
                },
            ) => {
                let ca = a.children_list();
                let cb = b.children_list();
                self.arc_str_eq(da, db)
                    && self.opt_title_eq(ta.as_ref(), tb.as_ref())
                    && collect_image_alt_structure(self.before_src, lines_a, &ca, in_table_cell)
                        == collect_image_alt_structure(self.after_src, lines_b, &cb, in_table_cell)
            }
            (
                InlineNodeKind::FootnoteReference { label: la },
                InlineNodeKind::FootnoteReference { label: lb },
            ) => la == lb,
            (
                InlineNodeKind::InlineMath { latex: la },
                InlineNodeKind::InlineMath { latex: lb },
            )
            | (
                InlineNodeKind::DisplayMath { latex: la },
                InlineNodeKind::DisplayMath { latex: lb },
            ) => normalize_newlines(la) == normalize_newlines(lb),
            _ => false,
        }
    }

    fn arc_str_eq(
        &mut self,
        a: &Arc<str>,
        b: &Arc<str>,
    ) -> bool {
        let key = (
            Arc::as_ptr(a) as *const u8 as usize,
            a.len(),
            Arc::as_ptr(b) as *const u8 as usize,
            b.len(),
        );
        if self.equal_arcs.contains(&key) {
            return true;
        }
        if a.as_ref() == b.as_ref() {
            self.equal_arcs.insert(key);
            true
        } else {
            false
        }
    }

    fn opt_title_eq(
        &mut self,
        a: Option<&Arc<str>>,
        b: Option<&Arc<str>>,
    ) -> bool {
        let a = a.filter(|t| !t.is_empty());
        let b = b.filter(|t| !t.is_empty());
        match (a, b) {
            (None, None) => true,
            (Some(ta), Some(tb)) => {
                let key = (
                    Arc::as_ptr(ta) as *const u8 as usize,
                    ta.len(),
                    Arc::as_ptr(tb) as *const u8 as usize,
                    tb.len(),
                );
                if self.equal_arcs.contains(&key) {
                    return true;
                }
                let eq = if ta.contains('\r') || tb.contains('\r') {
                    normalize_newlines(ta) == normalize_newlines(tb)
                } else {
                    ta.as_ref() == tb.as_ref()
                };
                if eq {
                    self.equal_arcs.insert(key);
                }
                eq
            }
            _ => false,
        }
    }
}

enum InlineToken {
    Text(String),
    InlineHtml(String),
    Node(InlineNode),
}

fn next_inline_token(
    source: &str,
    lines: &[TextLine],
    inlines: &InlineList,
    idx: &mut usize,
    pending_space: &mut bool,
    in_heading: bool,
    in_table_cell: bool,
) -> Option<InlineToken> {
    let mut text = String::new();
    let mut has_text = false;

    if *pending_space {
        *pending_space = false;
        append_normalized_text(&mut text, " ", false);
        has_text = true;
    }

    while let Some(inline) = inlines.get(*idx) {
        match inline.kind() {
            InlineNodeKind::Text => {
                let raw = inline.range().slice(source);
                if in_table_cell {
                    append_normalized_text(&mut text, &unescape_table_pipes(raw), false);
                } else {
                    append_normalized_text(&mut text, raw, false);
                }
                has_text = true;
                *idx += 1;
            }
            InlineNodeKind::Escape { ch } => {
                let mut buf = [0u8; 4];
                append_normalized_text(&mut text, ch.encode_utf8(&mut buf), false);
                has_text = true;
                *idx += 1;
            }
            InlineNodeKind::Entity { decoded } => {
                append_normalized_text(&mut text, decoded, false);
                has_text = true;
                *idx += 1;
            }
            InlineNodeKind::SoftBreak => {
                append_normalized_text(&mut text, " ", false);
                has_text = true;
                *idx += 1;
            }
            _ => break,
        }
    }

    if has_text && !text.is_empty() {
        return Some(InlineToken::Text(text));
    }

    let inline = inlines.get(*idx)?;
    *idx += 1;

    match inline.kind() {
        InlineNodeKind::HardBreak { .. } if in_heading => {
            // `mdformat` converts Setext heading hard breaks into `<br /> ` in
            // ATX headings.
            *pending_space = true;
            Some(InlineToken::InlineHtml("<br />".to_owned()))
        }
        InlineNodeKind::InlineHtml => {
            let raw = slice_in_lines(source, lines, inline.range());
            let normalized = normalize_newlines(&raw);
            let cleaned = if in_table_cell {
                unescape_table_pipes(&normalized).into_owned()
            } else {
                normalized
            };
            Some(InlineToken::InlineHtml(cleaned))
        }
        _ => Some(InlineToken::Node(inline)),
    }
}

fn append_normalized_text(
    out: &mut String,
    raw: &str,
    preserve_ws: bool,
) {
    if preserve_ws {
        for ch in raw.chars() {
            out.push(if ch == '\0' { '\u{FFFD}' } else { ch });
        }
        return;
    }
    let mut prev_space = out.ends_with(' ');
    for ch in raw.chars() {
        let ch = if ch == '\0' { '\u{FFFD}' } else { ch };
        let mapped = if ch == '\t' { ' ' } else { ch };
        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }
}

fn heading_attrs_eq(
    a: Option<&HeadingAttributes>,
    b: Option<&HeadingAttributes>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(xa), Some(xb)) => xa.id == xb.id && xa.classes == xb.classes && xa.attrs == xb.attrs,
        _ => false,
    }
}

fn active_table_cell_len(
    row: &SyntaxNode,
    cols: usize,
) -> usize {
    let mut len = row
        .table_row_info()
        .map_or(0, |info| info.cell_count)
        .min(cols);
    while len > 0
        && row
            .table_cell_inlines(len - 1)
            .is_none_or(|inl| inl.is_empty())
    {
        len -= 1;
    }
    len
}

#[derive(Debug, PartialEq, Eq)]
enum ImageAltNode {
    Text(String),
    Superscript(Vec<ImageAltNode>),
    Subscript(Vec<ImageAltNode>),
    Insert(Vec<ImageAltNode>),
    Highlight(Vec<ImageAltNode>),
}

fn collect_image_alt_structure(
    source: &str,
    lines: &[TextLine],
    inlines: &InlineList,
    in_table_cell: bool,
) -> Vec<ImageAltNode> {
    let mut out = Vec::new();
    collect_alt_nodes(source, lines, inlines, in_table_cell, &mut out);
    out
}

fn push_alt_text(
    out: &mut Vec<ImageAltNode>,
    raw: &str,
    preserve_ws: bool,
) {
    if let Some(ImageAltNode::Text(existing)) = out.last_mut() {
        append_normalized_text(existing, raw, preserve_ws);
        return;
    }
    let mut buf = String::new();
    append_normalized_text(&mut buf, raw, preserve_ws);
    if !buf.is_empty() {
        out.push(ImageAltNode::Text(buf));
    }
}

fn collect_alt_nodes(
    source: &str,
    lines: &[TextLine],
    inlines: &InlineList,
    in_table_cell: bool,
    out: &mut Vec<ImageAltNode>,
) {
    for inline in inlines.iter() {
        match inline.kind() {
            InlineNodeKind::Text => {
                let raw = inline.range().slice(source);
                if in_table_cell {
                    push_alt_text(out, &unescape_table_pipes(raw), false);
                } else {
                    push_alt_text(out, raw, false);
                }
            }
            InlineNodeKind::Escape { ch } => {
                let mut buf = [0u8; 4];
                push_alt_text(out, ch.encode_utf8(&mut buf), false);
            }
            InlineNodeKind::Entity { decoded } => push_alt_text(out, decoded, false),
            InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => {
                push_alt_text(out, " ", false);
            }
            InlineNodeKind::CodeSpan { value, .. } => {
                // Preserve exact whitespace inside image-alt code spans.
                push_alt_text(out, value, true);
            }
            InlineNodeKind::Emphasis { .. }
            | InlineNodeKind::Strong { .. }
            | InlineNodeKind::Strikethrough { .. }
            | InlineNodeKind::Link { .. }
            | InlineNodeKind::Image { .. } => {
                let children = inline.children_list();
                collect_alt_nodes(source, lines, &children, in_table_cell, out);
            }
            InlineNodeKind::Superscript => {
                let children = inline.children_list();
                out.push(ImageAltNode::Superscript(collect_image_alt_structure(
                    source,
                    lines,
                    &children,
                    in_table_cell,
                )));
            }
            InlineNodeKind::Subscript => {
                let children = inline.children_list();
                out.push(ImageAltNode::Subscript(collect_image_alt_structure(
                    source,
                    lines,
                    &children,
                    in_table_cell,
                )));
            }
            InlineNodeKind::Insert => {
                let children = inline.children_list();
                out.push(ImageAltNode::Insert(collect_image_alt_structure(
                    source,
                    lines,
                    &children,
                    in_table_cell,
                )));
            }
            InlineNodeKind::Highlight => {
                let children = inline.children_list();
                out.push(ImageAltNode::Highlight(collect_image_alt_structure(
                    source,
                    lines,
                    &children,
                    in_table_cell,
                )));
            }
            InlineNodeKind::FootnoteReference { label } => {
                push_alt_text(out, &format!("[^{label}]"), false);
            }
            InlineNodeKind::InlineHtml => {
                let raw = slice_in_lines(source, lines, inline.range());
                if in_table_cell {
                    push_alt_text(out, &unescape_table_pipes(&raw), false);
                } else {
                    push_alt_text(out, &raw, false);
                }
            }
            InlineNodeKind::InlineMath { latex } => {
                push_alt_text(out, &format!("${latex}$"), false);
            }
            InlineNodeKind::DisplayMath { latex } => {
                push_alt_text(out, &format!("$${latex}$$"), false);
            }
        }
    }
}
