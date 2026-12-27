use std::sync::Arc;

use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkKind;
use crate::span::TextRange;

/// Arena-stored inline payload before final iterative materialization into
/// `Vec<Inline>`.
pub(crate) enum NodePayload {
    /// Atomic inline node with no children (`Text`, `Escape`, `Entity`,
    /// `SoftBreak`, `HardBreak`, `CodeSpan`, `FootnoteReference`, `InlineHtml`,
    /// `InlineMath`, `DisplayMath`, or self-contained `Autolink`).
    Leaf(InlineKind),
    /// Emphasis container whose children live in `ArenaNode.first_child..`.
    Emphasis { marker: u8 },
    /// Strong emphasis container.
    Strong { marker: u8 },
    /// Strikethrough container.
    Strikethrough { marker_len: usize },
    /// Superscript container.
    Superscript,
    /// Subscript container.
    Subscript,
    /// Inserted text container (`++...++`).
    Insert,
    /// Highlighted text container (`==...==`).
    Highlight,
    /// Link or image container whose label children live in `first_child..`.
    LinkOrImage {
        is_image: bool,
        kind: LinkKind,
        label_range: Option<TextRange>,
        ref_label_range: Option<TextRange>,
        destination: Arc<str>,
        title: Option<Arc<str>>,
    },
    /// Unlinked / removed placeholder.
    Removed,
}

/// One node slot in the doubly-linked inline arena.
pub(crate) struct ArenaNode {
    pub range: TextRange,
    /// Starting byte offset in `SegmentInput` (used for text coalescing and
    /// delimiter range shrinking).
    pub buf_start: usize,
    /// Ending byte offset in `SegmentInput`.
    pub buf_end: usize,
    /// True when this node's index is held by `DelimiterStack` or
    /// `BracketStack` and must not be merged with subsequent text.
    pub pinned: bool,
    pub payload: NodePayload,
    pub prev: Option<usize>,
    pub next: Option<usize>,
    pub first_child: Option<usize>,
}

/// Doubly-linked arena for O(1) delimiter and link wrapping without
/// `Vec::drain` or call-stack recursion.
pub(crate) struct InlineArena {
    pub nodes: Vec<ArenaNode>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    free_slots: Vec<usize>,
}

impl InlineArena {
    pub(crate) fn new() -> Self {
        Self {
            nodes: Vec::new(),
            head: None,
            tail: None,
            free_slots: Vec::new(),
        }
    }

    fn alloc_node(
        &mut self,
        node: ArenaNode,
    ) -> usize {
        if let Some(idx) = self.free_slots.pop() {
            self.nodes[idx] = node;
            idx
        } else {
            let idx = self.nodes.len();
            self.nodes.push(node);
            idx
        }
    }

    /// Appends a new leaf node at the tail of the top-level list and returns
    /// its arena index.
    pub(crate) fn push_leaf(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        kind: InlineKind,
    ) -> usize {
        self.push_leaf_inner(range, buf_start, buf_end, kind, false)
    }

    /// Appends a pinned `InlineKind::Text` node whose index will be held by
    /// `DelimiterStack` or `BracketStack`.
    pub(crate) fn push_pinned_text(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
    ) -> usize {
        self.push_leaf_inner(range, buf_start, buf_end, InlineKind::Text, true)
    }

    /// Appends plain literal `InlineKind::Text`, extending the tail `Text` node
    /// in place when contiguous and unpinned so runs of unmatched punctuation
    /// never allocate one arena node per byte.
    pub(crate) fn push_text(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
    ) {
        if let Some(tail_idx) = self.tail {
            let tail = &mut self.nodes[tail_idx];
            if !tail.pinned
                && matches!(tail.payload, NodePayload::Leaf(InlineKind::Text))
                && tail.buf_end == buf_start
                && tail.range.end() == range.start()
            {
                tail.buf_end = buf_end;
                tail.range = TextRange::new(tail.range.start(), range.end());
                return;
            }
        }
        self.push_leaf_inner(range, buf_start, buf_end, InlineKind::Text, false);
    }

    fn push_leaf_inner(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        kind: InlineKind,
        pinned: bool,
    ) -> usize {
        let prev = self.tail;
        let idx = self.alloc_node(ArenaNode {
            range,
            buf_start,
            buf_end,
            pinned,
            payload: NodePayload::Leaf(kind),
            prev,
            next: None,
            first_child: None,
        });
        if let Some(p) = prev {
            self.nodes[p].next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        self.tail = Some(idx);
        idx
    }

    /// Unlinks `idx` from its sibling chain, marks it removed, and recycles
    /// its slot for future allocations.
    pub(crate) fn remove(
        &mut self,
        idx: usize,
    ) {
        if matches!(self.nodes[idx].payload, NodePayload::Removed) {
            return;
        }
        let prev = self.nodes[idx].prev;
        let next = self.nodes[idx].next;
        if let Some(p) = prev {
            self.nodes[p].next = next;
        } else if self.head == Some(idx) {
            self.head = next;
        }
        if let Some(n) = next {
            self.nodes[n].prev = prev;
        } else if self.tail == Some(idx) {
            self.tail = prev;
        }
        self.nodes[idx].prev = None;
        self.nodes[idx].next = None;
        self.nodes[idx].pinned = false;
        self.nodes[idx].payload = NodePayload::Removed;
        self.free_slots.push(idx);
    }

    /// Unpins a previously pinned `Text` node (such as an evicted bracket
    /// opener that can never match any remaining `]`) and merges it with
    /// immediately adjacent unpinned contiguous `Text` siblings so long runs
    /// of unreachable bracket openers stay bounded in arena memory.
    pub(crate) fn unpin_and_coalesce(
        &mut self,
        idx: usize,
    ) {
        if !self.nodes[idx].pinned {
            return;
        }
        self.nodes[idx].pinned = false;
        if !matches!(self.nodes[idx].payload, NodePayload::Leaf(InlineKind::Text)) {
            return;
        }

        let mut cur = idx;
        if let Some(prev) = self.nodes[cur].prev {
            let can_merge = !self.nodes[prev].pinned
                && matches!(
                    self.nodes[prev].payload,
                    NodePayload::Leaf(InlineKind::Text)
                )
                && self.nodes[prev].buf_end == self.nodes[cur].buf_start
                && self.nodes[prev].range.end() == self.nodes[cur].range.start();
            if can_merge {
                self.nodes[prev].buf_end = self.nodes[cur].buf_end;
                self.nodes[prev].range =
                    TextRange::new(self.nodes[prev].range.start(), self.nodes[cur].range.end());
                self.remove(cur);
                cur = prev;
            }
        }

        if let Some(next) = self.nodes[cur].next {
            let can_merge = !self.nodes[next].pinned
                && matches!(
                    self.nodes[next].payload,
                    NodePayload::Leaf(InlineKind::Text)
                )
                && self.nodes[cur].buf_end == self.nodes[next].buf_start
                && self.nodes[cur].range.end() == self.nodes[next].range.start();
            if can_merge {
                self.nodes[cur].buf_end = self.nodes[next].buf_end;
                self.nodes[cur].range =
                    TextRange::new(self.nodes[cur].range.start(), self.nodes[next].range.end());
                self.remove(next);
            }
        }
    }

    /// Wraps all sibling nodes strictly between `open_idx` and `close_idx`
    /// inside a new container node inserted immediately after `open_idx` (and
    /// immediately before `close_idx`).
    ///
    /// Callers adjust or remove `open_idx` and `close_idx` separately (e.g.
    /// shrinking remaining delimiter runs or removing fully consumed markers).
    pub(crate) fn wrap_between(
        &mut self,
        open_idx: usize,
        close_idx: usize,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        payload: NodePayload,
    ) -> usize {
        let first_inner = self.nodes[open_idx].next;
        let first_child = if first_inner == Some(close_idx) {
            None
        } else {
            let first = first_inner.expect("open_idx must precede close_idx");
            let last = self.nodes[close_idx]
                .prev
                .expect("close_idx must follow open_idx");
            self.nodes[first].prev = None;
            self.nodes[last].next = None;
            Some(first)
        };

        let wrapper_idx = self.alloc_node(ArenaNode {
            range,
            buf_start,
            buf_end,
            pinned: false,
            payload,
            prev: Some(open_idx),
            next: Some(close_idx),
            first_child,
        });
        self.nodes[open_idx].next = Some(wrapper_idx);
        self.nodes[close_idx].prev = Some(wrapper_idx);
        wrapper_idx
    }

    /// Replaces the entire span from `open_idx` through `close_idx` (inclusive,
    /// where `open_idx` is a bracket opener and `close_idx` is the closing
    /// bracket marker) with a new container node whose children are the nodes
    /// strictly between `open_idx` and `close_idx`.
    ///
    /// If `close_idx` is `None`, all nodes strictly after `open_idx` up to
    /// `self.tail` become children of the new container.
    pub(crate) fn wrap_bracket_to_tail(
        &mut self,
        open_idx: usize,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        payload: NodePayload,
    ) -> usize {
        let before_open = self.nodes[open_idx].prev;
        let first_inner = self.nodes[open_idx].next;
        let first_child = if let Some(first) = first_inner {
            let last = self.tail.expect("non-empty tail after open_idx");
            self.nodes[first].prev = None;
            self.nodes[last].next = None;
            Some(first)
        } else {
            None
        };

        self.nodes[open_idx].prev = None;
        self.nodes[open_idx].next = None;
        self.nodes[open_idx].pinned = false;
        self.nodes[open_idx].payload = NodePayload::Removed;
        self.free_slots.push(open_idx);

        let wrapper_idx = self.alloc_node(ArenaNode {
            range,
            buf_start,
            buf_end,
            pinned: false,
            payload,
            prev: before_open,
            next: None,
            first_child,
        });
        if let Some(p) = before_open {
            self.nodes[p].next = Some(wrapper_idx);
        } else {
            self.head = Some(wrapper_idx);
        }
        self.tail = Some(wrapper_idx);
        wrapper_idx
    }

    /// Iteratively materializes the top-level sibling chain into `Vec<Inline>`,
    /// coalescing contiguous `Text` nodes on the same source span.
    pub(crate) fn materialize(mut self) -> Vec<Inline> {
        struct Frame {
            parent_idx: Option<usize>,
            cursor: Option<usize>,
            out: Vec<Inline>,
        }

        let mut stack = vec![Frame {
            parent_idx: None,
            cursor: self.head,
            out: Vec::new(),
        }];

        while let Some(top) = stack.last_mut() {
            let Some(idx) = top.cursor else {
                let finished = stack.pop().expect("non-empty stack");
                let Some(parent_idx) = finished.parent_idx else {
                    return finished.out;
                };
                let parent_node = &mut self.nodes[parent_idx];
                let range = parent_node.range;
                let payload = std::mem::replace(&mut parent_node.payload, NodePayload::Removed);
                let inline = build_container_inline(range, payload, finished.out);
                push_coalesced(&mut stack.last_mut().expect("parent frame").out, inline);
                continue;
            };

            top.cursor = self.nodes[idx].next;
            let range = self.nodes[idx].range;
            let first_child = self.nodes[idx].first_child;
            match &self.nodes[idx].payload {
                NodePayload::Removed => {}
                NodePayload::Leaf(_) => {
                    let NodePayload::Leaf(kind) =
                        std::mem::replace(&mut self.nodes[idx].payload, NodePayload::Removed)
                    else {
                        unreachable!()
                    };
                    push_coalesced(&mut top.out, Inline { range, kind });
                }
                _ => {
                    stack.push(Frame {
                        parent_idx: Some(idx),
                        cursor: first_child,
                        out: Vec::new(),
                    });
                }
            }
        }
        Vec::new()
    }
}

fn build_container_inline(
    range: TextRange,
    payload: NodePayload,
    children: Vec<Inline>,
) -> Inline {
    let kind = match payload {
        NodePayload::Emphasis { marker } => InlineKind::Emphasis { marker, children },
        NodePayload::Strong { marker } => InlineKind::Strong { marker, children },
        NodePayload::Strikethrough { marker_len } => InlineKind::Strikethrough {
            marker_len,
            children,
        },
        NodePayload::Superscript => InlineKind::Superscript { children },
        NodePayload::Subscript => InlineKind::Subscript { children },
        NodePayload::Insert => InlineKind::Insert { children },
        NodePayload::Highlight => InlineKind::Highlight { children },
        NodePayload::LinkOrImage {
            is_image,
            kind,
            label_range,
            ref_label_range,
            destination,
            title,
        } => {
            if is_image {
                InlineKind::Image {
                    kind,
                    label_range,
                    ref_label_range,
                    destination,
                    title,
                    children,
                }
            } else {
                InlineKind::Link {
                    kind,
                    label_range,
                    ref_label_range,
                    destination,
                    title,
                    children,
                }
            }
        }
        NodePayload::Leaf(kind) => kind,
        NodePayload::Removed => unreachable!("removed node cannot be materialized"),
    };
    Inline { range, kind }
}

/// Pushes `inline` onto `out`, merging consecutive `InlineKind::Text` nodes
/// whose source ranges are strictly contiguous (`prev.end() == next.start()`).
fn push_coalesced(
    out: &mut Vec<Inline>,
    inline: Inline,
) {
    if matches!(inline.kind, InlineKind::Text) {
        if inline.range.is_empty() {
            return;
        }
        if let Some(prev) = out.last_mut()
            && matches!(prev.kind, InlineKind::Text)
            && prev.range.end() == inline.range.start()
        {
            prev.range = TextRange::new(prev.range.start(), inline.range.end());
            return;
        }
    }
    out.push(inline);
}
