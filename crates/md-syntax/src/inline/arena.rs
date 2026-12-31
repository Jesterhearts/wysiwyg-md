use std::collections::VecDeque;
use std::sync::Arc;

use crate::ast::LinkKind;
use crate::ast::TextLine;
use crate::doc_tree::green::GreenInlineEntry;
use crate::doc_tree::green::GreenInlineSpans;
use crate::doc_tree::green::GreenInlines;
use crate::doc_tree::green::InlineFlags;
use crate::doc_tree::green::InlineNodeKind;
use crate::doc_tree::green::NO_INLINE_INDEX;
use crate::doc_tree::green::inline_own_flags;
use crate::inline::autolink::rewrite_autolink_list;
use crate::span::TextRange;

/// Children source for a temporary [`FlatInline`] during BFS materialization.
pub(crate) enum FlatChildren {
    None,
    /// Arena head index of child sibling chain.
    Arena(usize),
    /// Pre-built flat leaf children for angle or extended autolinks.
    Leaves(Vec<(TextRange, InlineNodeKind)>),
}

/// Temporary per-level sibling entry materialized from [`InlineArena`] before
/// optional extended autolink expansion and insertion into [`GreenInlines`].
pub(crate) struct FlatInline {
    pub(crate) range: TextRange,
    pub(crate) kind: InlineNodeKind,
    pub(crate) spans: GreenInlineSpans,
    pub(crate) children: FlatChildren,
}

/// Arena-stored inline payload before final BFS materialization into
/// [`GreenInlines`].
pub(crate) enum NodePayload {
    /// Atomic inline node with no children (`Text`, `Escape`, `Entity`,
    /// `SoftBreak`, `HardBreak`, `CodeSpan`, `FootnoteReference`, `InlineHtml`,
    /// `InlineMath`, or `DisplayMath`).
    Leaf {
        kind: InlineNodeKind,
        spans: GreenInlineSpans,
    },
    /// Self-contained angle-bracket URI or email autolink whose pre-built leaf
    /// children (`Text`, `Escape`, `Entity`) live in `children`.
    Autolink {
        kind: InlineNodeKind,
        spans: GreenInlineSpans,
        children: Vec<(TextRange, InlineNodeKind)>,
    },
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

    /// Appends a new leaf node with no sub-spans at the tail of the top-level
    /// list and returns its arena index.
    pub(crate) fn push_leaf(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        kind: InlineNodeKind,
    ) -> usize {
        self.push_payload(
            range,
            buf_start,
            buf_end,
            NodePayload::Leaf {
                kind,
                spans: GreenInlineSpans::None,
            },
            false,
        )
    }

    /// Appends a new leaf node with extra relative sub-spans (such as
    /// `CodeSpan`) at the tail of the top-level list.
    pub(crate) fn push_leaf_with_spans(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        kind: InlineNodeKind,
        spans: GreenInlineSpans,
    ) -> usize {
        self.push_payload(
            range,
            buf_start,
            buf_end,
            NodePayload::Leaf { kind, spans },
            false,
        )
    }

    /// Appends a self-contained angle-bracket autolink with pre-built leaf
    /// children at the tail of the top-level list.
    pub(crate) fn push_autolink(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        kind: InlineNodeKind,
        spans: GreenInlineSpans,
        children: Vec<(TextRange, InlineNodeKind)>,
    ) -> usize {
        self.push_payload(
            range,
            buf_start,
            buf_end,
            NodePayload::Autolink {
                kind,
                spans,
                children,
            },
            false,
        )
    }

    /// Appends a pinned `InlineNodeKind::Text` node whose index will be held by
    /// `DelimiterStack` or `BracketStack`.
    pub(crate) fn push_pinned_text(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
    ) -> usize {
        self.push_payload(
            range,
            buf_start,
            buf_end,
            NodePayload::Leaf {
                kind: InlineNodeKind::Text,
                spans: GreenInlineSpans::None,
            },
            true,
        )
    }

    /// Appends plain literal `InlineNodeKind::Text`, extending the tail `Text`
    /// node in place when contiguous and unpinned so runs of unmatched
    /// punctuation never allocate one arena node per byte.
    pub(crate) fn push_text(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
    ) {
        if let Some(tail_idx) = self.tail {
            let tail = &mut self.nodes[tail_idx];
            if !tail.pinned
                && matches!(
                    tail.payload,
                    NodePayload::Leaf {
                        kind: InlineNodeKind::Text,
                        ..
                    }
                )
                && tail.buf_end == buf_start
                && tail.range.end() == range.start()
            {
                tail.buf_end = buf_end;
                tail.range = TextRange::new(tail.range.start(), range.end());
                return;
            }
        }
        self.push_payload(
            range,
            buf_start,
            buf_end,
            NodePayload::Leaf {
                kind: InlineNodeKind::Text,
                spans: GreenInlineSpans::None,
            },
            false,
        );
    }

    fn push_payload(
        &mut self,
        range: TextRange,
        buf_start: usize,
        buf_end: usize,
        payload: NodePayload,
        pinned: bool,
    ) -> usize {
        let prev = self.tail;
        let idx = self.alloc_node(ArenaNode {
            range,
            buf_start,
            buf_end,
            pinned,
            payload,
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
        if !matches!(
            self.nodes[idx].payload,
            NodePayload::Leaf {
                kind: InlineNodeKind::Text,
                ..
            }
        ) {
            return;
        }

        let mut cur = idx;
        if let Some(prev) = self.nodes[cur].prev {
            let can_merge = !self.nodes[prev].pinned
                && matches!(
                    self.nodes[prev].payload,
                    NodePayload::Leaf {
                        kind: InlineNodeKind::Text,
                        ..
                    }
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
                    NodePayload::Leaf {
                        kind: InlineNodeKind::Text,
                        ..
                    }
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

    /// Replaces the entire span from `open_idx` through `self.tail` with a new
    /// container node whose children are the nodes strictly after `open_idx`.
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

    /// Materializes this arena directly into a flat BFS [`GreenInlines`] arena
    /// iteratively without recursion, coalescing contiguous `Text` siblings and
    /// optionally running post-emphasis GFM Section 6.9 extended autolink
    /// expansion per non-link sibling list.
    pub(crate) fn materialize_green(
        mut self,
        source: &str,
        lines: Option<&[TextLine]>,
        expand_autolinks: bool,
    ) -> GreenInlines {
        let mut root_siblings = self.collect_siblings(self.head);
        if expand_autolinks {
            rewrite_autolink_list(source, &mut root_siblings);
        }

        let mut entries: Vec<GreenInlineEntry> = Vec::with_capacity(root_siblings.len());
        let mut queue: VecDeque<(usize, FlatChildren, bool)> = VecDeque::new();
        let mut has_image_or_math = false;

        for item in root_siblings {
            let idx = entries.len();
            let flags = inline_own_flags(&item.kind, item.range, lines);
            if flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                has_image_or_math = true;
            }
            let allow_child_autolinks = expand_autolinks
                && !matches!(
                    item.kind,
                    InlineNodeKind::Link { .. } | InlineNodeKind::Image { .. }
                );
            entries.push(GreenInlineEntry {
                range: item.range,
                kind: item.kind,
                spans: item.spans,
                parent: NO_INLINE_INDEX,
                children_start: 0,
                children_len: 0,
                flags,
            });
            if !matches!(item.children, FlatChildren::None) {
                queue.push_back((idx, item.children, allow_child_autolinks));
            }
        }
        let root_count = u32::try_from(entries.len()).expect("inline arena exceeds u32 capacity");

        while let Some((parent_idx, child_src, allow_autolinks)) = queue.pop_front() {
            match child_src {
                FlatChildren::None => {}
                FlatChildren::Leaves(leaves) => {
                    if leaves.is_empty() {
                        continue;
                    }
                    let start =
                        u32::try_from(entries.len()).expect("inline arena exceeds u32 capacity");
                    let len =
                        u32::try_from(leaves.len()).expect("inline arena exceeds u32 capacity");
                    entries[parent_idx].children_start = start;
                    entries[parent_idx].children_len = len;
                    for (range, kind) in leaves {
                        let flags = inline_own_flags(&kind, range, lines);
                        if flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                            has_image_or_math = true;
                        }
                        entries.push(GreenInlineEntry {
                            range,
                            kind,
                            spans: GreenInlineSpans::None,
                            parent: parent_idx as u32,
                            children_start: 0,
                            children_len: 0,
                            flags,
                        });
                    }
                }
                FlatChildren::Arena(first_child) => {
                    let mut siblings = self.collect_siblings(Some(first_child));
                    if allow_autolinks {
                        rewrite_autolink_list(source, &mut siblings);
                    }
                    if siblings.is_empty() {
                        continue;
                    }
                    let start =
                        u32::try_from(entries.len()).expect("inline arena exceeds u32 capacity");
                    let len =
                        u32::try_from(siblings.len()).expect("inline arena exceeds u32 capacity");
                    entries[parent_idx].children_start = start;
                    entries[parent_idx].children_len = len;
                    for item in siblings {
                        let child_idx = entries.len();
                        let flags = inline_own_flags(&item.kind, item.range, lines);
                        if flags.contains(InlineFlags::HAS_IMAGE_OR_MATH) {
                            has_image_or_math = true;
                        }
                        let allow_grandchild_autolinks = allow_autolinks
                            && !matches!(
                                item.kind,
                                InlineNodeKind::Link { .. } | InlineNodeKind::Image { .. }
                            );
                        entries.push(GreenInlineEntry {
                            range: item.range,
                            kind: item.kind,
                            spans: item.spans,
                            parent: parent_idx as u32,
                            children_start: 0,
                            children_len: 0,
                            flags,
                        });
                        if !matches!(item.children, FlatChildren::None) {
                            queue.push_back((child_idx, item.children, allow_grandchild_autolinks));
                        }
                    }
                }
            }
        }

        GreenInlines::finalize(entries, root_count, has_image_or_math)
    }

    fn collect_siblings(
        &mut self,
        first: Option<usize>,
    ) -> Vec<FlatInline> {
        let mut out = Vec::new();
        let mut cursor = first;
        while let Some(idx) = cursor {
            cursor = self.nodes[idx].next;
            let range = self.nodes[idx].range;
            let first_child = self.nodes[idx].first_child;
            let payload = std::mem::replace(&mut self.nodes[idx].payload, NodePayload::Removed);
            let item = match payload {
                NodePayload::Removed => continue,
                NodePayload::Leaf { kind, spans } => FlatInline {
                    range,
                    kind,
                    spans,
                    children: FlatChildren::None,
                },
                NodePayload::Autolink {
                    kind,
                    spans,
                    children,
                } => FlatInline {
                    range,
                    kind,
                    spans,
                    children: if children.is_empty() {
                        FlatChildren::None
                    } else {
                        FlatChildren::Leaves(children)
                    },
                },
                NodePayload::Emphasis { marker } => FlatInline {
                    range,
                    kind: InlineNodeKind::Emphasis { marker },
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Strong { marker } => FlatInline {
                    range,
                    kind: InlineNodeKind::Strong { marker },
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Strikethrough { marker_len } => FlatInline {
                    range,
                    kind: InlineNodeKind::Strikethrough { marker_len },
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Superscript => FlatInline {
                    range,
                    kind: InlineNodeKind::Superscript,
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Subscript => FlatInline {
                    range,
                    kind: InlineNodeKind::Subscript,
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Insert => FlatInline {
                    range,
                    kind: InlineNodeKind::Insert,
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::Highlight => FlatInline {
                    range,
                    kind: InlineNodeKind::Highlight,
                    spans: GreenInlineSpans::None,
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
                NodePayload::LinkOrImage {
                    is_image,
                    kind,
                    label_range,
                    ref_label_range,
                    destination,
                    title,
                } => FlatInline {
                    range,
                    kind: if is_image {
                        InlineNodeKind::Image {
                            kind,
                            destination,
                            title,
                        }
                    } else {
                        InlineNodeKind::Link {
                            kind,
                            destination,
                            title,
                        }
                    },
                    spans: GreenInlineSpans::LinkLike {
                        label_range,
                        ref_label_range,
                    },
                    children: first_child.map_or(FlatChildren::None, FlatChildren::Arena),
                },
            };
            push_coalesced(&mut out, item);
        }
        out
    }
}

/// Pushes `item` onto `out`, merging consecutive `InlineNodeKind::Text` nodes
/// whose source ranges are strictly contiguous (`prev.end() == next.start()`).
fn push_coalesced(
    out: &mut Vec<FlatInline>,
    item: FlatInline,
) {
    if matches!(item.kind, InlineNodeKind::Text) {
        if item.range.is_empty() {
            return;
        }
        if let Some(prev) = out.last_mut()
            && matches!(prev.kind, InlineNodeKind::Text)
            && prev.range.end() == item.range.start()
        {
            prev.range = TextRange::new(prev.range.start(), item.range.end());
            return;
        }
    }
    out.push(item);
}
