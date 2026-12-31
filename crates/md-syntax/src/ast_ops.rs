//! Iterative tree operations (`shift`, `Clone`, `PartialEq`, `Debug`, `Drop`)
//! for `Block`, `ListItem`, and `Inline`.
//!
//! All traversals use explicit work stacks so deeply nested Markdown documents
//! never overflow the call stack, and `Drop` iterates over owned child
//! allocations in place to avoid duplicating wide sibling vectors.

use std::fmt;
use std::slice;
use std::sync::Arc;
use std::vec;

use crate::ast::Alert;
use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::CodeBlockKind;
use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkDef;
use crate::ast::LinkKind;
use crate::ast::ListItem;
use crate::ast::ListKind;
use crate::ast::TableRow;
use crate::ast::TaskMarker;
use crate::span::TextRange;

/// Shifts every byte range inside `root` by `delta`.
pub fn shift_block(
    root: &mut Block,
    delta: isize,
) {
    if delta == 0 {
        return;
    }
    let mut stack = vec![root];
    while let Some(block) = stack.pop() {
        block.range = block.range.shift(delta);
        match &mut block.kind {
            BlockKind::Frontmatter {
                open_fence,
                body,
                close_fence,
                full_range,
                ..
            } => {
                *open_fence = open_fence.shift(delta);
                *body = body.shift(delta);
                *close_fence = close_fence.shift(delta);
                *full_range = full_range.shift(delta);
            }
            BlockKind::Heading {
                marker,
                content,
                lines,
                closing_marker,
                attributes,
                inlines,
                ..
            } => {
                *marker = marker.shift(delta);
                *content = content.shift(delta);
                for line in lines {
                    line.range = line.range.shift(delta);
                }
                if let Some(cm) = closing_marker {
                    *cm = cm.shift(delta);
                }
                if let Some(attr) = attributes {
                    attr.range = attr.range.shift(delta);
                }
                shift_inlines(inlines, delta);
            }
            BlockKind::Paragraph { lines, inlines } => {
                for line in lines {
                    line.range = line.range.shift(delta);
                }
                shift_inlines(inlines, delta);
            }
            BlockKind::BlockQuote {
                marker_ranges,
                alert,
                children,
            } => {
                for m in marker_ranges {
                    *m = m.shift(delta);
                }
                if let Some(a) = alert {
                    a.marker = a.marker.shift(delta);
                }
                stack.extend(children.iter_mut());
            }
            BlockKind::List { items, .. } => {
                for item in items {
                    item.range = item.range.shift(delta);
                    item.marker = item.marker.shift(delta);
                    if let Some(task) = &mut item.task {
                        task.range = task.range.shift(delta);
                    }
                    stack.extend(item.children.iter_mut());
                }
            }
            BlockKind::CodeBlock { kind, lines } => {
                if let CodeBlockKind::Fenced {
                    open_fence,
                    info_range,
                    close_fence,
                    ..
                } = kind
                {
                    *open_fence = open_fence.shift(delta);
                    if let Some(ir) = info_range {
                        *ir = ir.shift(delta);
                    }
                    if let Some(cf) = close_fence {
                        *cf = cf.shift(delta);
                    }
                }
                lines.shift(delta);
            }
            BlockKind::HtmlBlock { lines, .. } => {
                for line in lines {
                    line.range = line.range.shift(delta);
                }
            }
            BlockKind::Table {
                header,
                delimiter_range,
                rows,
                ..
            } => {
                shift_table_row(header, delta);
                *delimiter_range = delimiter_range.shift(delta);
                for row in rows {
                    shift_table_row(row, delta);
                }
            }
            BlockKind::FootnoteDefinition {
                label_range,
                marker_range,
                children,
                ..
            } => {
                *label_range = label_range.shift(delta);
                *marker_range = marker_range.shift(delta);
                stack.extend(children.iter_mut());
            }
            BlockKind::LinkDefinition(def) => {
                shift_link_def(def, delta);
            }
            BlockKind::ThematicBreak { marker } => {
                *marker = marker.shift(delta);
            }
        }
    }
}

/// Shifts every byte range inside `item` by `delta`.
pub(crate) fn shift_list_item(
    item: &mut ListItem,
    delta: isize,
) {
    if delta == 0 {
        return;
    }
    item.range = item.range.shift(delta);
    item.marker = item.marker.shift(delta);
    if let Some(task) = &mut item.task {
        task.range = task.range.shift(delta);
    }
    for child in &mut item.children {
        shift_block(child, delta);
    }
}

/// Shifts every byte range inside `def` by `delta`.
pub fn shift_link_def(
    def: &mut LinkDef,
    delta: isize,
) {
    if delta == 0 {
        return;
    }
    def.range = def.range.shift(delta);
    def.label_range = def.label_range.shift(delta);
    def.destination_range = def.destination_range.shift(delta);
    if let Some(tr) = &mut def.title_range {
        *tr = tr.shift(delta);
    }
}

fn shift_table_row(
    row: &mut TableRow,
    delta: isize,
) {
    row.range = row.range.shift(delta);
    for cell in &mut row.cells {
        cell.range = cell.range.shift(delta);
        cell.content = cell.content.shift(delta);
        shift_inlines(&mut cell.inlines, delta);
    }
}

/// Shifts every byte range inside `inlines` by `delta`.
pub fn shift_inlines(
    inlines: &mut [Inline],
    delta: isize,
) {
    if delta == 0 {
        return;
    }
    let mut stack: Vec<&mut Inline> = inlines.iter_mut().collect();
    while let Some(inline) = stack.pop() {
        inline.range = inline.range.shift(delta);
        match &mut inline.kind {
            InlineKind::Text
            | InlineKind::Escape { .. }
            | InlineKind::Entity { .. }
            | InlineKind::SoftBreak
            | InlineKind::HardBreak { .. }
            | InlineKind::FootnoteReference { .. }
            | InlineKind::InlineHtml
            | InlineKind::InlineMath { .. }
            | InlineKind::DisplayMath { .. } => {}
            InlineKind::CodeSpan { content_range, .. } => {
                *content_range = content_range.shift(delta);
            }
            InlineKind::Emphasis { children, .. }
            | InlineKind::Strong { children, .. }
            | InlineKind::Strikethrough { children, .. }
            | InlineKind::Superscript { children }
            | InlineKind::Subscript { children }
            | InlineKind::Insert { children }
            | InlineKind::Highlight { children } => {
                stack.extend(children.iter_mut());
            }
            InlineKind::Link {
                label_range,
                ref_label_range,
                children,
                ..
            }
            | InlineKind::Image {
                label_range,
                ref_label_range,
                children,
                ..
            } => {
                if let Some(lr) = label_range {
                    *lr = lr.shift(delta);
                }
                if let Some(rr) = ref_label_range {
                    *rr = rr.shift(delta);
                }
                stack.extend(children.iter_mut());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Iterative Drop (zero-copy child storage reuse)
// ---------------------------------------------------------------------------

enum DropBlockFrame {
    Blocks(vec::IntoIter<Block>),
    Items(vec::IntoIter<ListItem>),
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut stack = Vec::new();
        push_block_drop_frame(&mut self.kind, &mut stack);
        while let Some(top) = stack.last_mut() {
            match top {
                DropBlockFrame::Blocks(iter) => {
                    if let Some(mut child) = iter.next() {
                        push_block_drop_frame(&mut child.kind, &mut stack);
                    } else {
                        stack.pop();
                    }
                }
                DropBlockFrame::Items(iter) => {
                    if let Some(mut item) = iter.next() {
                        let children = std::mem::take(&mut item.children);
                        if !children.is_empty() {
                            stack.push(DropBlockFrame::Blocks(children.into_iter()));
                        }
                    } else {
                        stack.pop();
                    }
                }
            }
        }
    }
}

impl Drop for ListItem {
    fn drop(&mut self) {
        let children = std::mem::take(&mut self.children);
        if children.is_empty() {
            return;
        }
        let mut stack = vec![DropBlockFrame::Blocks(children.into_iter())];
        while let Some(top) = stack.last_mut() {
            match top {
                DropBlockFrame::Blocks(iter) => {
                    if let Some(mut child) = iter.next() {
                        push_block_drop_frame(&mut child.kind, &mut stack);
                    } else {
                        stack.pop();
                    }
                }
                DropBlockFrame::Items(iter) => {
                    if let Some(mut item) = iter.next() {
                        let sub = std::mem::take(&mut item.children);
                        if !sub.is_empty() {
                            stack.push(DropBlockFrame::Blocks(sub.into_iter()));
                        }
                    } else {
                        stack.pop();
                    }
                }
            }
        }
    }
}

fn push_block_drop_frame(
    kind: &mut BlockKind,
    stack: &mut Vec<DropBlockFrame>,
) {
    match kind {
        BlockKind::BlockQuote { children, .. } | BlockKind::FootnoteDefinition { children, .. } => {
            let taken = std::mem::take(children);
            if !taken.is_empty() {
                stack.push(DropBlockFrame::Blocks(taken.into_iter()));
            }
        }
        BlockKind::List { items, .. } => {
            let taken = std::mem::take(items);
            if !taken.is_empty() {
                stack.push(DropBlockFrame::Items(taken.into_iter()));
            }
        }
        _ => {}
    }
}

impl Drop for Inline {
    fn drop(&mut self) {
        let mut stack: Vec<vec::IntoIter<Inline>> = Vec::new();
        push_inline_drop_frame(&mut self.kind, &mut stack);
        while let Some(iter) = stack.last_mut() {
            if let Some(mut child) = iter.next() {
                push_inline_drop_frame(&mut child.kind, &mut stack);
            } else {
                stack.pop();
            }
        }
    }
}

fn push_inline_drop_frame(
    kind: &mut InlineKind,
    stack: &mut Vec<vec::IntoIter<Inline>>,
) {
    match kind {
        InlineKind::Emphasis { children, .. }
        | InlineKind::Strong { children, .. }
        | InlineKind::Strikethrough { children, .. }
        | InlineKind::Superscript { children }
        | InlineKind::Subscript { children }
        | InlineKind::Insert { children }
        | InlineKind::Highlight { children }
        | InlineKind::Link { children, .. }
        | InlineKind::Image { children, .. } => {
            let taken = std::mem::take(children);
            if !taken.is_empty() {
                stack.push(taken.into_iter());
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Iterative PartialEq / Eq
// ---------------------------------------------------------------------------

impl PartialEq for InlineKind {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        let mut stack = vec![(self, other)];
        while let Some((a, b)) = stack.pop() {
            let children_pair = match (a, b) {
                (Self::Text, Self::Text)
                | (Self::SoftBreak, Self::SoftBreak)
                | (Self::InlineHtml, Self::InlineHtml) => continue,
                (Self::Escape { ch: c1 }, Self::Escape { ch: c2 }) => {
                    if c1 != c2 {
                        return false;
                    }
                    continue;
                }
                (Self::Entity { decoded: d1 }, Self::Entity { decoded: d2 }) => {
                    if d1 != d2 {
                        return false;
                    }
                    continue;
                }
                (Self::HardBreak { backslash: b1 }, Self::HardBreak { backslash: b2 }) => {
                    if b1 != b2 {
                        return false;
                    }
                    continue;
                }
                (
                    Self::CodeSpan {
                        ticks: t1,
                        content_range: r1,
                        value: v1,
                    },
                    Self::CodeSpan {
                        ticks: t2,
                        content_range: r2,
                        value: v2,
                    },
                ) => {
                    if t1 != t2 || r1 != r2 || v1 != v2 {
                        return false;
                    }
                    continue;
                }
                (Self::FootnoteReference { label: l1 }, Self::FootnoteReference { label: l2 }) => {
                    if l1 != l2 {
                        return false;
                    }
                    continue;
                }
                (Self::InlineMath { latex: l1 }, Self::InlineMath { latex: l2 })
                | (Self::DisplayMath { latex: l1 }, Self::DisplayMath { latex: l2 }) => {
                    if l1 != l2 {
                        return false;
                    }
                    continue;
                }
                (
                    Self::Emphasis {
                        marker: m1,
                        children: c1,
                    },
                    Self::Emphasis {
                        marker: m2,
                        children: c2,
                    },
                )
                | (
                    Self::Strong {
                        marker: m1,
                        children: c1,
                    },
                    Self::Strong {
                        marker: m2,
                        children: c2,
                    },
                ) => {
                    if m1 != m2 {
                        return false;
                    }
                    (c1, c2)
                }
                (
                    Self::Strikethrough {
                        marker_len: m1,
                        children: c1,
                    },
                    Self::Strikethrough {
                        marker_len: m2,
                        children: c2,
                    },
                ) => {
                    if m1 != m2 {
                        return false;
                    }
                    (c1, c2)
                }
                (Self::Superscript { children: c1 }, Self::Superscript { children: c2 })
                | (Self::Subscript { children: c1 }, Self::Subscript { children: c2 })
                | (Self::Insert { children: c1 }, Self::Insert { children: c2 })
                | (Self::Highlight { children: c1 }, Self::Highlight { children: c2 }) => (c1, c2),
                (
                    Self::Link {
                        kind: k1,
                        label_range: l1,
                        ref_label_range: r1,
                        destination: d1,
                        title: t1,
                        children: c1,
                    },
                    Self::Link {
                        kind: k2,
                        label_range: l2,
                        ref_label_range: r2,
                        destination: d2,
                        title: t2,
                        children: c2,
                    },
                )
                | (
                    Self::Image {
                        kind: k1,
                        label_range: l1,
                        ref_label_range: r1,
                        destination: d1,
                        title: t1,
                        children: c1,
                    },
                    Self::Image {
                        kind: k2,
                        label_range: l2,
                        ref_label_range: r2,
                        destination: d2,
                        title: t2,
                        children: c2,
                    },
                ) => {
                    if k1 != k2 || l1 != l2 || r1 != r2 || d1 != d2 || t1 != t2 {
                        return false;
                    }
                    (c1, c2)
                }
                _ => return false,
            };
            if children_pair.0.len() != children_pair.1.len() {
                return false;
            }
            for (x, y) in children_pair.0.iter().zip(children_pair.1.iter()) {
                if x.range != y.range {
                    return false;
                }
                stack.push((&x.kind, &y.kind));
            }
        }
        true
    }
}

impl Eq for InlineKind {}

impl PartialEq for ListItem {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        if self.range != other.range
            || self.marker != other.marker
            || self.content_col != other.content_col
            || self.indent_cols != other.indent_cols
            || self.marker_width != other.marker_width
            || self.has_marker_ws != other.has_marker_ws
            || self.has_same_line_container != other.has_same_line_container
            || self.task != other.task
            || self.children.len() != other.children.len()
        {
            return false;
        }
        let mut stack: Vec<(&Block, &Block)> =
            self.children.iter().zip(other.children.iter()).collect();
        blocks_eq_stack(&mut stack)
    }
}

impl Eq for ListItem {}

impl PartialEq for BlockKind {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        let mut stack = Vec::new();
        if !block_kind_eq_step(self, other, &mut stack) {
            return false;
        }
        blocks_eq_stack(&mut stack)
    }
}

impl Eq for BlockKind {}

fn blocks_eq_stack<'a>(stack: &mut Vec<(&'a Block, &'a Block)>) -> bool {
    while let Some((a, b)) = stack.pop() {
        if a.range != b.range || !block_kind_eq_step(&a.kind, &b.kind, stack) {
            return false;
        }
    }
    true
}

fn block_kind_eq_step<'a>(
    a: &'a BlockKind,
    b: &'a BlockKind,
    stack: &mut Vec<(&'a Block, &'a Block)>,
) -> bool {
    match (a, b) {
        (
            BlockKind::Frontmatter {
                kind: k1,
                open_fence: o1,
                body: b1,
                close_fence: c1,
                full_range: f1,
            },
            BlockKind::Frontmatter {
                kind: k2,
                open_fence: o2,
                body: b2,
                close_fence: c2,
                full_range: f2,
            },
        ) => k1 == k2 && o1 == o2 && b1 == b2 && c1 == c2 && f1 == f2,
        (
            BlockKind::Heading {
                level: l1,
                style: s1,
                marker: m1,
                content: c1,
                lines: ln1,
                closing_marker: cm1,
                attributes: a1,
                inlines: i1,
            },
            BlockKind::Heading {
                level: l2,
                style: s2,
                marker: m2,
                content: c2,
                lines: ln2,
                closing_marker: cm2,
                attributes: a2,
                inlines: i2,
            },
        ) => {
            l1 == l2
                && s1 == s2
                && m1 == m2
                && c1 == c2
                && ln1 == ln2
                && cm1 == cm2
                && a1 == a2
                && i1 == i2
        }
        (
            BlockKind::Paragraph {
                lines: l1,
                inlines: i1,
            },
            BlockKind::Paragraph {
                lines: l2,
                inlines: i2,
            },
        ) => l1 == l2 && i1 == i2,
        (
            BlockKind::BlockQuote {
                marker_ranges: m1,
                alert: a1,
                children: c1,
            },
            BlockKind::BlockQuote {
                marker_ranges: m2,
                alert: a2,
                children: c2,
            },
        ) => {
            if m1 != m2 || a1 != a2 || c1.len() != c2.len() {
                return false;
            }
            stack.extend(c1.iter().zip(c2.iter()));
            true
        }
        (
            BlockKind::List {
                kind: k1,
                tight: t1,
                auto_numbered: a1,
                items: i1,
            },
            BlockKind::List {
                kind: k2,
                tight: t2,
                auto_numbered: a2,
                items: i2,
            },
        ) => {
            if k1 != k2 || t1 != t2 || a1 != a2 || i1.len() != i2.len() {
                return false;
            }
            for (x, y) in i1.iter().zip(i2.iter()) {
                if x.range != y.range
                    || x.marker != y.marker
                    || x.content_col != y.content_col
                    || x.indent_cols != y.indent_cols
                    || x.marker_width != y.marker_width
                    || x.has_marker_ws != y.has_marker_ws
                    || x.has_same_line_container != y.has_same_line_container
                    || x.task != y.task
                    || x.children.len() != y.children.len()
                {
                    return false;
                }
                stack.extend(x.children.iter().zip(y.children.iter()));
            }
            true
        }
        (
            BlockKind::CodeBlock {
                kind: k1,
                lines: l1,
            },
            BlockKind::CodeBlock {
                kind: k2,
                lines: l2,
            },
        ) => k1 == k2 && l1 == l2,
        (
            BlockKind::HtmlBlock {
                kind: k1,
                lines: l1,
            },
            BlockKind::HtmlBlock {
                kind: k2,
                lines: l2,
            },
        ) => k1 == k2 && l1 == l2,
        (
            BlockKind::Table {
                alignments: a1,
                header: h1,
                delimiter_range: d1,
                rows: r1,
            },
            BlockKind::Table {
                alignments: a2,
                header: h2,
                delimiter_range: d2,
                rows: r2,
            },
        ) => a1 == a2 && h1 == h2 && d1 == d2 && r1 == r2,
        (
            BlockKind::FootnoteDefinition {
                label: l1,
                label_range: lr1,
                marker_range: mr1,
                children: c1,
            },
            BlockKind::FootnoteDefinition {
                label: l2,
                label_range: lr2,
                marker_range: mr2,
                children: c2,
            },
        ) => {
            if l1 != l2 || lr1 != lr2 || mr1 != mr2 || c1.len() != c2.len() {
                return false;
            }
            stack.extend(c1.iter().zip(c2.iter()));
            true
        }
        (BlockKind::LinkDefinition(d1), BlockKind::LinkDefinition(d2)) => d1 == d2,
        (BlockKind::ThematicBreak { marker: m1 }, BlockKind::ThematicBreak { marker: m2 }) => {
            m1 == m2
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Iterative Clone
// ---------------------------------------------------------------------------

enum InlineCloneShell {
    Emphasis {
        marker: u8,
    },
    Strong {
        marker: u8,
    },
    Strikethrough {
        marker_len: usize,
    },
    Superscript,
    Subscript,
    Insert,
    Highlight,
    Link {
        kind: LinkKind,
        label_range: Option<TextRange>,
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
    },
    Image {
        kind: LinkKind,
        label_range: Option<TextRange>,
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
    },
}

enum CloneStep<L, F> {
    Leaf(L),
    Frame(F),
}

struct InlineCloneFrame<'a> {
    range: TextRange,
    shell: InlineCloneShell,
    remaining: slice::Iter<'a, Inline>,
    built: Vec<Inline>,
}

impl Clone for Inline {
    fn clone(&self) -> Self {
        let mut frames: Vec<InlineCloneFrame<'_>> = Vec::new();
        let mut current = self;
        loop {
            let mut finished = match clone_inline_leaf_or_frame(current) {
                CloneStep::Leaf(leaf) => leaf,
                CloneStep::Frame(frame) => {
                    frames.push(frame);
                    let next = frames
                        .last_mut()
                        .expect("just pushed")
                        .remaining
                        .next()
                        .expect("non-empty frame");
                    current = next;
                    continue;
                }
            };

            loop {
                let Some(top) = frames.last_mut() else {
                    return finished;
                };
                top.built.push(finished);
                if let Some(next) = top.remaining.next() {
                    current = next;
                    break;
                }
                let done = frames.pop().expect("top exists");
                finished = finish_inline_clone_frame(done);
            }
        }
    }
}

fn clone_inline_leaf_or_frame(inline: &Inline) -> CloneStep<Inline, InlineCloneFrame<'_>> {
    let range = inline.range;
    let (shell, children) = match &inline.kind {
        InlineKind::Text => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::Text,
            });
        }
        InlineKind::Escape { ch } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::Escape { ch: *ch },
            });
        }
        InlineKind::Entity { decoded } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::Entity {
                    decoded: decoded.clone(),
                },
            });
        }
        InlineKind::SoftBreak => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::SoftBreak,
            });
        }
        InlineKind::HardBreak { backslash } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::HardBreak {
                    backslash: *backslash,
                },
            });
        }
        InlineKind::CodeSpan {
            ticks,
            content_range,
            value,
        } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::CodeSpan {
                    ticks: *ticks,
                    content_range: *content_range,
                    value: value.clone(),
                },
            });
        }
        InlineKind::FootnoteReference { label } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::FootnoteReference {
                    label: label.clone(),
                },
            });
        }
        InlineKind::InlineHtml => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::InlineHtml,
            });
        }
        InlineKind::InlineMath { latex } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::InlineMath {
                    latex: latex.clone(),
                },
            });
        }
        InlineKind::DisplayMath { latex } => {
            return CloneStep::Leaf(Inline {
                range,
                kind: InlineKind::DisplayMath {
                    latex: latex.clone(),
                },
            });
        }
        InlineKind::Emphasis { marker, children } => {
            (InlineCloneShell::Emphasis { marker: *marker }, children)
        }
        InlineKind::Strong { marker, children } => {
            (InlineCloneShell::Strong { marker: *marker }, children)
        }
        InlineKind::Strikethrough {
            marker_len,
            children,
        } => (
            InlineCloneShell::Strikethrough {
                marker_len: *marker_len,
            },
            children,
        ),
        InlineKind::Superscript { children } => (InlineCloneShell::Superscript, children),
        InlineKind::Subscript { children } => (InlineCloneShell::Subscript, children),
        InlineKind::Insert { children } => (InlineCloneShell::Insert, children),
        InlineKind::Highlight { children } => (InlineCloneShell::Highlight, children),
        InlineKind::Link {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children,
        } => (
            InlineCloneShell::Link {
                kind: *kind,
                label_range: *label_range,
                ref_label_range: *ref_label_range,
                destination: destination.clone(),
                title: title.clone(),
            },
            children,
        ),
        InlineKind::Image {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children,
        } => (
            InlineCloneShell::Image {
                kind: *kind,
                label_range: *label_range,
                ref_label_range: *ref_label_range,
                destination: destination.clone(),
                title: title.clone(),
            },
            children,
        ),
    };
    if children.is_empty() {
        return CloneStep::Leaf(finish_inline_clone_frame(InlineCloneFrame {
            range,
            shell,
            remaining: [].iter(),
            built: Vec::new(),
        }));
    }
    CloneStep::Frame(InlineCloneFrame {
        range,
        shell,
        remaining: children.iter(),
        built: Vec::with_capacity(children.len()),
    })
}

fn finish_inline_clone_frame(frame: InlineCloneFrame<'_>) -> Inline {
    let kind = match frame.shell {
        InlineCloneShell::Emphasis { marker } => InlineKind::Emphasis {
            marker,
            children: frame.built,
        },
        InlineCloneShell::Strong { marker } => InlineKind::Strong {
            marker,
            children: frame.built,
        },
        InlineCloneShell::Strikethrough { marker_len } => InlineKind::Strikethrough {
            marker_len,
            children: frame.built,
        },
        InlineCloneShell::Superscript => InlineKind::Superscript {
            children: frame.built,
        },
        InlineCloneShell::Subscript => InlineKind::Subscript {
            children: frame.built,
        },
        InlineCloneShell::Insert => InlineKind::Insert {
            children: frame.built,
        },
        InlineCloneShell::Highlight => InlineKind::Highlight {
            children: frame.built,
        },
        InlineCloneShell::Link {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
        } => InlineKind::Link {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children: frame.built,
        },
        InlineCloneShell::Image {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
        } => InlineKind::Image {
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
            children: frame.built,
        },
    };
    Inline {
        range: frame.range,
        kind,
    }
}

enum BlockCloneFrame<'a> {
    BlockQuote {
        range: TextRange,
        marker_ranges: Vec<TextRange>,
        alert: Option<Alert>,
        remaining: slice::Iter<'a, Block>,
        built: Vec<Block>,
    },
    Footnote {
        range: TextRange,
        label: String,
        label_range: TextRange,
        marker_range: TextRange,
        remaining: slice::Iter<'a, Block>,
        built: Vec<Block>,
    },
    List {
        range: TextRange,
        kind: ListKind,
        tight: bool,
        auto_numbered: bool,
        remaining_items: slice::Iter<'a, ListItem>,
        built_items: Vec<ListItem>,
        active_item: Option<ListItemCloneState<'a>>,
    },
}

struct ListItemCloneState<'a> {
    range: TextRange,
    marker: TextRange,
    content_col: usize,
    indent_cols: usize,
    marker_width: usize,
    has_marker_ws: bool,
    has_same_line_container: bool,
    task: Option<TaskMarker>,
    remaining: slice::Iter<'a, Block>,
    built: Vec<Block>,
}

impl Clone for Block {
    fn clone(&self) -> Self {
        let mut frames: Vec<BlockCloneFrame<'_>> = Vec::new();
        let mut current = self;
        loop {
            let mut finished = match clone_block_leaf_or_frame(current) {
                CloneStep::Leaf(leaf) => leaf,
                CloneStep::Frame((frame, next)) => {
                    frames.push(frame);
                    current = next;
                    continue;
                }
            };

            loop {
                let Some(top) = frames.last_mut() else {
                    return finished;
                };
                match top {
                    BlockCloneFrame::BlockQuote {
                        remaining, built, ..
                    }
                    | BlockCloneFrame::Footnote {
                        remaining, built, ..
                    } => {
                        built.push(finished);
                        if let Some(next) = remaining.next() {
                            current = next;
                            break;
                        }
                        finished = finish_block_clone_frame(frames.pop().expect("top exists"));
                    }
                    BlockCloneFrame::List {
                        remaining_items,
                        built_items,
                        active_item,
                        ..
                    } => {
                        let item_state = active_item.as_mut().expect("active list item");
                        item_state.built.push(finished);
                        if let Some(next) = item_state.remaining.next() {
                            current = next;
                            break;
                        }
                        let done_item = active_item.take().expect("active list item");
                        built_items.push(ListItem {
                            range: done_item.range,
                            marker: done_item.marker,
                            content_col: done_item.content_col,
                            indent_cols: done_item.indent_cols,
                            marker_width: done_item.marker_width,
                            has_marker_ws: done_item.has_marker_ws,
                            has_same_line_container: done_item.has_same_line_container,
                            task: done_item.task,
                            children: done_item.built,
                        });
                        if let Some(next) =
                            advance_list_clone_items(remaining_items, built_items, active_item)
                        {
                            current = next;
                            break;
                        }
                        finished = finish_block_clone_frame(frames.pop().expect("top exists"));
                    }
                }
            }
        }
    }
}

fn clone_block_leaf_or_frame(block: &Block) -> CloneStep<Block, (BlockCloneFrame<'_>, &Block)> {
    let range = block.range;
    match &block.kind {
        BlockKind::Frontmatter {
            kind,
            open_fence,
            body,
            close_fence,
            full_range,
        } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::Frontmatter {
                kind: *kind,
                open_fence: *open_fence,
                body: *body,
                close_fence: *close_fence,
                full_range: *full_range,
            },
        }),
        BlockKind::Heading {
            level,
            style,
            marker,
            content,
            lines,
            closing_marker,
            attributes,
            inlines,
        } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::Heading {
                level: *level,
                style: *style,
                marker: *marker,
                content: *content,
                lines: lines.clone(),
                closing_marker: *closing_marker,
                attributes: attributes.clone(),
                inlines: inlines.clone(),
            },
        }),
        BlockKind::Paragraph { lines, inlines } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::Paragraph {
                lines: lines.clone(),
                inlines: inlines.clone(),
            },
        }),
        BlockKind::CodeBlock { kind, lines } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::CodeBlock {
                kind: kind.clone(),
                lines: lines.clone(),
            },
        }),
        BlockKind::HtmlBlock { kind, lines } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::HtmlBlock {
                kind: *kind,
                lines: lines.clone(),
            },
        }),
        BlockKind::Table {
            alignments,
            header,
            delimiter_range,
            rows,
        } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::Table {
                alignments: alignments.clone(),
                header: header.clone(),
                delimiter_range: *delimiter_range,
                rows: rows.clone(),
            },
        }),
        BlockKind::LinkDefinition(def) => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::LinkDefinition(def.clone()),
        }),
        BlockKind::ThematicBreak { marker } => CloneStep::Leaf(Block {
            range,
            kind: BlockKind::ThematicBreak { marker: *marker },
        }),
        BlockKind::BlockQuote {
            marker_ranges,
            alert,
            children,
        } => {
            let mut remaining = children.iter();
            if let Some(first) = remaining.next() {
                CloneStep::Frame((
                    BlockCloneFrame::BlockQuote {
                        range,
                        marker_ranges: marker_ranges.clone(),
                        alert: *alert,
                        remaining,
                        built: Vec::with_capacity(children.len()),
                    },
                    first,
                ))
            } else {
                CloneStep::Leaf(Block {
                    range,
                    kind: BlockKind::BlockQuote {
                        marker_ranges: marker_ranges.clone(),
                        alert: *alert,
                        children: Vec::new(),
                    },
                })
            }
        }
        BlockKind::FootnoteDefinition {
            label,
            label_range,
            marker_range,
            children,
        } => {
            let mut remaining = children.iter();
            if let Some(first) = remaining.next() {
                CloneStep::Frame((
                    BlockCloneFrame::Footnote {
                        range,
                        label: label.clone(),
                        label_range: *label_range,
                        marker_range: *marker_range,
                        remaining,
                        built: Vec::with_capacity(children.len()),
                    },
                    first,
                ))
            } else {
                CloneStep::Leaf(Block {
                    range,
                    kind: BlockKind::FootnoteDefinition {
                        label: label.clone(),
                        label_range: *label_range,
                        marker_range: *marker_range,
                        children: Vec::new(),
                    },
                })
            }
        }
        BlockKind::List {
            kind,
            tight,
            auto_numbered,
            items,
        } => {
            let mut remaining_items = items.iter();
            let mut built_items = Vec::with_capacity(items.len());
            let mut active_item = None;
            if let Some(first) =
                advance_list_clone_items(&mut remaining_items, &mut built_items, &mut active_item)
            {
                CloneStep::Frame((
                    BlockCloneFrame::List {
                        range,
                        kind: *kind,
                        tight: *tight,
                        auto_numbered: *auto_numbered,
                        remaining_items,
                        built_items,
                        active_item,
                    },
                    first,
                ))
            } else {
                CloneStep::Leaf(Block {
                    range,
                    kind: BlockKind::List {
                        kind: *kind,
                        tight: *tight,
                        auto_numbered: *auto_numbered,
                        items: built_items,
                    },
                })
            }
        }
    }
}

fn advance_list_clone_items<'a>(
    remaining_items: &mut slice::Iter<'a, ListItem>,
    built_items: &mut Vec<ListItem>,
    active_item: &mut Option<ListItemCloneState<'a>>,
) -> Option<&'a Block> {
    for item in remaining_items.by_ref() {
        let mut remaining = item.children.iter();
        if let Some(first) = remaining.next() {
            *active_item = Some(ListItemCloneState {
                range: item.range,
                marker: item.marker,
                content_col: item.content_col,
                indent_cols: item.indent_cols,
                marker_width: item.marker_width,
                has_marker_ws: item.has_marker_ws,
                has_same_line_container: item.has_same_line_container,
                task: item.task,
                remaining,
                built: Vec::with_capacity(item.children.len()),
            });
            return Some(first);
        }
        built_items.push(ListItem {
            range: item.range,
            marker: item.marker,
            content_col: item.content_col,
            indent_cols: item.indent_cols,
            marker_width: item.marker_width,
            has_marker_ws: item.has_marker_ws,
            has_same_line_container: item.has_same_line_container,
            task: item.task,
            children: Vec::new(),
        });
    }
    None
}

fn finish_block_clone_frame(frame: BlockCloneFrame<'_>) -> Block {
    match frame {
        BlockCloneFrame::BlockQuote {
            range,
            marker_ranges,
            alert,
            built,
            ..
        } => Block {
            range,
            kind: BlockKind::BlockQuote {
                marker_ranges,
                alert,
                children: built,
            },
        },
        BlockCloneFrame::Footnote {
            range,
            label,
            label_range,
            marker_range,
            built,
            ..
        } => Block {
            range,
            kind: BlockKind::FootnoteDefinition {
                label,
                label_range,
                marker_range,
                children: built,
            },
        },
        BlockCloneFrame::List {
            range,
            kind,
            tight,
            auto_numbered,
            built_items,
            ..
        } => Block {
            range,
            kind: BlockKind::List {
                kind,
                tight,
                auto_numbered,
                items: built_items,
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Iterative Debug
// ---------------------------------------------------------------------------

enum InlineDebugStep<'a> {
    Inline(&'a Inline),
    InlineKind(&'a InlineKind),
    Children {
        iter: slice::Iter<'a, Inline>,
        first: bool,
    },
    Text(&'static str),
}

impl fmt::Debug for Inline {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        fmt_inline_steps(vec![InlineDebugStep::Inline(self)], f)
    }
}

impl fmt::Debug for InlineKind {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        fmt_inline_steps(vec![InlineDebugStep::InlineKind(self)], f)
    }
}

fn fmt_inline_steps(
    mut stack: Vec<InlineDebugStep<'_>>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    while let Some(step) = stack.pop() {
        match step {
            InlineDebugStep::Text(s) => f.write_str(s)?,
            InlineDebugStep::Inline(inline) => {
                write!(f, "Inline {{ range: {:?}, kind: ", inline.range)?;
                stack.push(InlineDebugStep::Text(" }"));
                stack.push(InlineDebugStep::InlineKind(&inline.kind));
            }
            InlineDebugStep::Children { mut iter, first } => {
                if let Some(child) = iter.next() {
                    if !first {
                        f.write_str(", ")?;
                    }
                    stack.push(InlineDebugStep::Children { iter, first: false });
                    stack.push(InlineDebugStep::Inline(child));
                } else {
                    f.write_str("]")?;
                }
            }
            InlineDebugStep::InlineKind(kind) => match kind {
                InlineKind::Text => f.write_str("Text")?,
                InlineKind::Escape { ch } => write!(f, "Escape {{ ch: {ch:?} }}")?,
                InlineKind::Entity { decoded } => write!(f, "Entity {{ decoded: {decoded:?} }}")?,
                InlineKind::SoftBreak => f.write_str("SoftBreak")?,
                InlineKind::HardBreak { backslash } => {
                    write!(f, "HardBreak {{ backslash: {backslash:?} }}")?;
                }
                InlineKind::CodeSpan {
                    ticks,
                    content_range,
                    value,
                } => write!(
                    f,
                    "CodeSpan {{ ticks: {ticks:?}, content_range: {content_range:?}, value: \
                     {value:?} }}"
                )?,
                InlineKind::FootnoteReference { label } => {
                    write!(f, "FootnoteReference {{ label: {label:?} }}")?;
                }
                InlineKind::InlineHtml => f.write_str("InlineHtml")?,
                InlineKind::InlineMath { latex } => {
                    write!(f, "InlineMath {{ latex: {latex:?} }}")?;
                }
                InlineKind::DisplayMath { latex } => {
                    write!(f, "DisplayMath {{ latex: {latex:?} }}")?;
                }
                InlineKind::Emphasis { marker, children } => {
                    write!(f, "Emphasis {{ marker: {marker:?}, children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Strong { marker, children } => {
                    write!(f, "Strong {{ marker: {marker:?}, children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Strikethrough {
                    marker_len,
                    children,
                } => {
                    write!(
                        f,
                        "Strikethrough {{ marker_len: {marker_len:?}, children: ["
                    )?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Superscript { children } => {
                    f.write_str("Superscript { children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Subscript { children } => {
                    f.write_str("Subscript { children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Insert { children } => {
                    f.write_str("Insert { children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Highlight { children } => {
                    f.write_str("Highlight { children: [")?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Link {
                    kind,
                    label_range,
                    ref_label_range,
                    destination,
                    title,
                    children,
                } => {
                    write!(
                        f,
                        "Link {{ kind: {kind:?}, label_range: {label_range:?}, ref_label_range: \
                         {ref_label_range:?}, destination: {destination:?}, title: {title:?}, \
                         children: ["
                    )?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
                InlineKind::Image {
                    kind,
                    label_range,
                    ref_label_range,
                    destination,
                    title,
                    children,
                } => {
                    write!(
                        f,
                        "Image {{ kind: {kind:?}, label_range: {label_range:?}, ref_label_range: \
                         {ref_label_range:?}, destination: {destination:?}, title: {title:?}, \
                         children: ["
                    )?;
                    stack.push(InlineDebugStep::Text(" }"));
                    stack.push(InlineDebugStep::Children {
                        iter: children.iter(),
                        first: true,
                    });
                }
            },
        }
    }
    Ok(())
}

enum BlockDebugStep<'a> {
    Block(&'a Block),
    BlockKind(&'a BlockKind),
    Blocks {
        iter: slice::Iter<'a, Block>,
        first: bool,
    },
    Items {
        iter: slice::Iter<'a, ListItem>,
        first: bool,
    },
    ListItem(&'a ListItem),
    Text(&'static str),
}

impl fmt::Debug for ListItem {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        fmt_block_steps(vec![BlockDebugStep::ListItem(self)], f)
    }
}

impl fmt::Debug for Block {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        fmt_block_steps(vec![BlockDebugStep::Block(self)], f)
    }
}

impl fmt::Debug for BlockKind {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        fmt_block_steps(vec![BlockDebugStep::BlockKind(self)], f)
    }
}

fn fmt_block_steps(
    mut stack: Vec<BlockDebugStep<'_>>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    while let Some(step) = stack.pop() {
        match step {
            BlockDebugStep::Text(s) => f.write_str(s)?,
            BlockDebugStep::Block(block) => {
                write!(f, "Block {{ range: {:?}, kind: ", block.range)?;
                stack.push(BlockDebugStep::Text(" }"));
                stack.push(BlockDebugStep::BlockKind(&block.kind));
            }
            BlockDebugStep::ListItem(item) => {
                write!(
                    f,
                    "ListItem {{ range: {:?}, marker: {:?}, content_col: {:?}, indent_cols: {:?}, \
                     marker_width: {:?}, has_marker_ws: {:?}, has_same_line_container: {:?}, \
                     task: {:?}, children: [",
                    item.range,
                    item.marker,
                    item.content_col,
                    item.indent_cols,
                    item.marker_width,
                    item.has_marker_ws,
                    item.has_same_line_container,
                    item.task
                )?;
                stack.push(BlockDebugStep::Text(" }"));
                stack.push(BlockDebugStep::Blocks {
                    iter: item.children.iter(),
                    first: true,
                });
            }
            BlockDebugStep::Blocks { mut iter, first } => {
                if let Some(child) = iter.next() {
                    if !first {
                        f.write_str(", ")?;
                    }
                    stack.push(BlockDebugStep::Blocks { iter, first: false });
                    stack.push(BlockDebugStep::Block(child));
                } else {
                    f.write_str("]")?;
                }
            }
            BlockDebugStep::Items { mut iter, first } => {
                if let Some(item) = iter.next() {
                    if !first {
                        f.write_str(", ")?;
                    }
                    stack.push(BlockDebugStep::Items { iter, first: false });
                    stack.push(BlockDebugStep::ListItem(item));
                } else {
                    f.write_str("]")?;
                }
            }
            BlockDebugStep::BlockKind(kind) => match kind {
                BlockKind::Frontmatter {
                    kind,
                    open_fence,
                    body,
                    close_fence,
                    full_range,
                } => write!(
                    f,
                    "Frontmatter {{ kind: {kind:?}, open_fence: {open_fence:?}, body: {body:?}, \
                     close_fence: {close_fence:?}, full_range: {full_range:?} }}"
                )?,
                BlockKind::Heading {
                    level,
                    style,
                    marker,
                    content,
                    lines,
                    closing_marker,
                    attributes,
                    inlines,
                } => write!(
                    f,
                    "Heading {{ level: {level:?}, style: {style:?}, marker: {marker:?}, content: \
                     {content:?}, lines: {lines:?}, closing_marker: {closing_marker:?}, \
                     attributes: {attributes:?}, inlines: {inlines:?} }}"
                )?,
                BlockKind::Paragraph { lines, inlines } => {
                    write!(f, "Paragraph {{ lines: {lines:?}, inlines: {inlines:?} }}")?;
                }
                BlockKind::CodeBlock { kind, lines } => {
                    write!(f, "CodeBlock {{ kind: {kind:?}, lines: {lines:?} }}")?;
                }
                BlockKind::HtmlBlock { kind, lines } => {
                    write!(f, "HtmlBlock {{ kind: {kind:?}, lines: {lines:?} }}")?;
                }
                BlockKind::Table {
                    alignments,
                    header,
                    delimiter_range,
                    rows,
                } => write!(
                    f,
                    "Table {{ alignments: {alignments:?}, header: {header:?}, delimiter_range: \
                     {delimiter_range:?}, rows: {rows:?} }}"
                )?,
                BlockKind::LinkDefinition(def) => write!(f, "LinkDefinition({def:?})")?,
                BlockKind::ThematicBreak { marker } => {
                    write!(f, "ThematicBreak {{ marker: {marker:?} }}")?;
                }
                BlockKind::BlockQuote {
                    marker_ranges,
                    alert,
                    children,
                } => {
                    write!(
                        f,
                        "BlockQuote {{ marker_ranges: {marker_ranges:?}, alert: {alert:?}, \
                         children: ["
                    )?;
                    stack.push(BlockDebugStep::Text(" }"));
                    stack.push(BlockDebugStep::Blocks {
                        iter: children.iter(),
                        first: true,
                    });
                }
                BlockKind::List {
                    kind,
                    tight,
                    auto_numbered,
                    items,
                } => {
                    write!(
                        f,
                        "List {{ kind: {kind:?}, tight: {tight:?}, auto_numbered: \
                         {auto_numbered:?}, items: ["
                    )?;
                    stack.push(BlockDebugStep::Text(" }"));
                    stack.push(BlockDebugStep::Items {
                        iter: items.iter(),
                        first: true,
                    });
                }
                BlockKind::FootnoteDefinition {
                    label,
                    label_range,
                    marker_range,
                    children,
                } => {
                    write!(
                        f,
                        "FootnoteDefinition {{ label: {label:?}, label_range: {label_range:?}, \
                         marker_range: {marker_range:?}, children: ["
                    )?;
                    stack.push(BlockDebugStep::Text(" }"));
                    stack.push(BlockDebugStep::Blocks {
                        iter: children.iter(),
                        first: true,
                    });
                }
            },
        }
    }
    Ok(())
}
