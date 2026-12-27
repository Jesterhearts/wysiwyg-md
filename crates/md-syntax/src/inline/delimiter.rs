use crate::inline::arena::InlineArena;
use crate::inline::arena::NodePayload;
use crate::inline::segment::SegmentInput;
use crate::options::Options;
use crate::text::is_unicode_punctuation;
use crate::text::is_unicode_whitespace;

/// Classification of an emphasis or extension delimiter run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DelimKind {
    Star,
    Underscore,
    /// Single tilde (`~`): `Strikethrough` when `!options.subscript`, or
    /// `Subscript` when `options.subscript`.
    SingleTilde,
    /// Double tilde (`~~`): `Strikethrough`.
    DoubleTilde,
    /// Single caret (`^`): `Superscript`.
    Caret,
    /// Double plus (`++`): `Insert`.
    DoublePlus,
    /// Double equals (`==`): `Highlight`.
    DoubleEquals,
}

impl DelimKind {
    /// Returns a dense bucket index in `0..NUM_OPENER_BUCKETS` for O(N)
    /// `openers_bottom` tracking.
    fn bucket(
        self,
        orig_len: usize,
        can_open: bool,
    ) -> usize {
        match self {
            Self::Star => (orig_len % 3) * 2 + usize::from(can_open),
            Self::Underscore => 6 + (orig_len % 3) * 2 + usize::from(can_open),
            Self::SingleTilde => 12,
            Self::DoubleTilde => 13,
            Self::Caret => 14,
            Self::DoublePlus => 15,
            Self::DoubleEquals => 16,
        }
    }
}

const NUM_OPENER_BUCKETS: usize = 17;

/// One entry in the doubly-linked delimiter stack.
pub(crate) struct Delimiter {
    pub kind: DelimKind,
    pub node_idx: usize,
    pub orig_len: usize,
    pub remaining: usize,
    pub can_open: bool,
    pub can_close: bool,
    pub prev: Option<usize>,
    pub next: Option<usize>,
    pub active: bool,
}

/// Doubly-linked delimiter stack supporting O(1) interior deletion and O(N)
/// `openers_bottom` resolution per CommonMark 6.2.
pub(crate) struct DelimiterStack {
    entries: Vec<Delimiter>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
}

impl DelimiterStack {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            head: None,
            tail: None,
        }
    }

    pub(crate) fn push(
        &mut self,
        kind: DelimKind,
        node_idx: usize,
        len: usize,
        can_open: bool,
        can_close: bool,
    ) -> usize {
        let idx = self.entries.len();
        let prev = self.tail;
        self.entries.push(Delimiter {
            kind,
            node_idx,
            orig_len: len,
            remaining: len,
            can_open,
            can_close,
            prev,
            next: None,
            active: true,
        });
        if let Some(p) = prev {
            self.entries[p].next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        self.tail = Some(idx);
        idx
    }

    pub(crate) fn remove(
        &mut self,
        idx: usize,
    ) {
        if !self.entries[idx].active {
            return;
        }
        self.entries[idx].active = false;
        let prev = self.entries[idx].prev;
        let next = self.entries[idx].next;
        if let Some(p) = prev {
            self.entries[p].next = next;
        } else if self.head == Some(idx) {
            self.head = next;
        }
        if let Some(n) = next {
            self.entries[n].prev = prev;
        } else if self.tail == Some(idx) {
            self.tail = prev;
        }
        self.entries[idx].prev = None;
        self.entries[idx].next = None;
    }

    /// Removes all delimiters strictly after `stack_bottom` (or all delimiters
    /// when `stack_bottom` is `None`).
    pub(crate) fn remove_above(
        &mut self,
        stack_bottom: Option<usize>,
    ) {
        let mut cur = match stack_bottom {
            Some(b) => self.entries[b].next,
            None => self.head,
        };
        while let Some(idx) = cur {
            let next = self.entries[idx].next;
            self.remove(idx);
            cur = next;
        }
    }
}

/// Classifies a delimiter run at `pos..end` in `buf` and computes its
/// CommonMark flanking properties (`can_open`, `can_close`).
pub(crate) fn classify_delimiter_run(
    buf: &str,
    pos: usize,
    end: usize,
    options: Options,
) -> Option<(DelimKind, bool, bool)> {
    let ch = buf.as_bytes()[pos];
    let len = end - pos;

    let kind = match ch {
        b'*' => DelimKind::Star,
        b'_' => DelimKind::Underscore,
        b'~' => match len {
            1 if options.subscript || options.strikethrough => DelimKind::SingleTilde,
            2 if options.strikethrough => DelimKind::DoubleTilde,
            _ => return None,
        },
        b'^' if options.superscript && len == 1 => DelimKind::Caret,
        b'+' if options.insert && len == 2 => DelimKind::DoublePlus,
        b'=' if options.highlight && len == 2 => DelimKind::DoubleEquals,
        _ => return None,
    };

    // Normalize U+0000 to U+FFFD per CommonMark 2.3 before classifying
    // flanking characters (U+FFFD is a Unicode symbol, not a control char).
    let before = match buf[..pos].chars().next_back().unwrap_or(' ') {
        '\0' => '\u{FFFD}',
        c => c,
    };
    let after = match buf[end..].chars().next().unwrap_or(' ') {
        '\0' => '\u{FFFD}',
        c => c,
    };

    let before_is_ws = is_unicode_whitespace(before);
    let after_is_ws = is_unicode_whitespace(after);
    let before_is_punct = is_unicode_punctuation(before);
    let after_is_punct = is_unicode_punctuation(after);

    let left_flanking = !after_is_ws && (!after_is_punct || before_is_ws || before_is_punct);
    let right_flanking = !before_is_ws && (!before_is_punct || after_is_ws || after_is_punct);

    let (can_open, can_close) = match kind {
        DelimKind::Underscore => (
            left_flanking && (!right_flanking || before_is_punct),
            right_flanking && (!left_flanking || after_is_punct),
        ),
        _ => (left_flanking, right_flanking),
    };

    if !can_open && !can_close {
        return None;
    }
    Some((kind, can_open, can_close))
}

/// Resolves all emphasis, strong, strikethrough, superscript, subscript,
/// insert, and highlight delimiter runs strictly above `stack_bottom` per
/// CommonMark 6.2 and clears any remaining unmatched delimiters above
/// `stack_bottom`.
pub(crate) fn process_emphasis(
    arena: &mut InlineArena,
    delims: &mut DelimiterStack,
    input: &SegmentInput<'_>,
    stack_bottom: Option<usize>,
    options: Options,
) {
    let mut openers_bottom: [Option<usize>; NUM_OPENER_BUCKETS] =
        [stack_bottom; NUM_OPENER_BUCKETS];

    let mut closer = match stack_bottom {
        Some(b) => delims.entries[b].next,
        None => delims.head,
    };

    while let Some(c_idx) = closer {
        if !delims.entries[c_idx].can_close {
            closer = delims.entries[c_idx].next;
            continue;
        }
        closer = resolve_single_closer(
            arena,
            delims,
            input,
            stack_bottom,
            c_idx,
            &mut openers_bottom,
            options,
        );
    }

    // Clear all remaining unmatched delimiters above `stack_bottom`.
    delims.remove_above(stack_bottom);
}

/// Resolves as many matches as possible for closer `c_idx` and returns the
/// next delimiter index to inspect.
fn resolve_single_closer(
    arena: &mut InlineArena,
    delims: &mut DelimiterStack,
    input: &SegmentInput<'_>,
    stack_bottom: Option<usize>,
    c_idx: usize,
    openers_bottom: &mut [Option<usize>; NUM_OPENER_BUCKETS],
    options: Options,
) -> Option<usize> {
    loop {
        let c_kind = delims.entries[c_idx].kind;
        let c_orig = delims.entries[c_idx].orig_len;
        let c_can_open = delims.entries[c_idx].can_open;
        let bucket = c_kind.bucket(c_orig, c_can_open);
        let bottom = openers_bottom[bucket];

        // Walk backward to find the nearest matching opener above `bottom`.
        let mut opener_found = None;
        let mut probe = delims.entries[c_idx].prev;
        while let Some(o_idx) = probe {
            if stack_bottom.is_some_and(|b| o_idx <= b) || bottom.is_some_and(|b| o_idx <= b) {
                break;
            }
            let o = &delims.entries[o_idx];
            if o.can_open && o.kind == c_kind && delimiters_can_match(o, &delims.entries[c_idx]) {
                opener_found = Some(o_idx);
                break;
            }
            probe = o.prev;
        }

        let Some(o_idx) = opener_found else {
            openers_bottom[bucket] = delims.entries[c_idx].prev;
            let next_c = delims.entries[c_idx].next;
            if !c_can_open {
                delims.remove(c_idx);
            }
            return next_c;
        };

        // Determine how many delimiter characters to consume and the resulting
        // AST container kind.
        let (use_delims, payload) = match c_kind {
            DelimKind::Star | DelimKind::Underscore => {
                let marker = if c_kind == DelimKind::Star {
                    b'*'
                } else {
                    b'_'
                };
                if delims.entries[o_idx].remaining >= 2 && delims.entries[c_idx].remaining >= 2 {
                    (2, NodePayload::Strong { marker })
                } else {
                    (1, NodePayload::Emphasis { marker })
                }
            }
            DelimKind::SingleTilde => {
                if options.subscript {
                    (1, NodePayload::Subscript)
                } else {
                    (1, NodePayload::Strikethrough { marker_len: 1 })
                }
            }
            DelimKind::DoubleTilde => (2, NodePayload::Strikethrough { marker_len: 2 }),
            DelimKind::Caret => (1, NodePayload::Superscript),
            DelimKind::DoublePlus => (2, NodePayload::Insert),
            DelimKind::DoubleEquals => (2, NodePayload::Highlight),
        };

        let open_node = delims.entries[o_idx].node_idx;
        let close_node = delims.entries[c_idx].node_idx;

        // Compute exact byte range of the wrapped span: the consumed suffix of
        // the opener through the consumed prefix of the closer.
        let open_buf_end = arena.nodes[open_node].buf_end;
        let close_buf_start = arena.nodes[close_node].buf_start;
        let span_buf_start = open_buf_end - use_delims;
        let span_buf_end = close_buf_start + use_delims;
        let span_range = input.map_range(span_buf_start, span_buf_end);

        // Shrink opener node from the right and closer node from the left.
        delims.entries[o_idx].remaining -= use_delims;
        delims.entries[c_idx].remaining -= use_delims;
        arena.nodes[open_node].buf_end = span_buf_start;
        arena.nodes[open_node].range =
            input.map_range(arena.nodes[open_node].buf_start, span_buf_start);
        arena.nodes[close_node].buf_start = span_buf_end;
        arena.nodes[close_node].range =
            input.map_range(span_buf_end, arena.nodes[close_node].buf_end);

        // Wrap all arena nodes strictly between `open_node` and `close_node`.
        arena.wrap_between(
            open_node,
            close_node,
            span_range,
            span_buf_start,
            span_buf_end,
            payload,
        );

        // Remove any unmatched delimiters strictly between opener and closer.
        let mut between = delims.entries[o_idx].next;
        while let Some(b_idx) = between {
            if b_idx == c_idx {
                break;
            }
            let next_b = delims.entries[b_idx].next;
            delims.remove(b_idx);
            between = next_b;
        }

        // Remove exhausted opener / closer delimiter entries and empty text
        // nodes.
        if delims.entries[o_idx].remaining == 0 {
            arena.remove(open_node);
            delims.remove(o_idx);
        }
        if delims.entries[c_idx].remaining == 0 {
            let next_c = delims.entries[c_idx].next;
            arena.remove(close_node);
            delims.remove(c_idx);
            return next_c;
        }
    }
}

fn delimiters_can_match(
    opener: &Delimiter,
    closer: &Delimiter,
) -> bool {
    match opener.kind {
        DelimKind::Star | DelimKind::Underscore => {
            // CommonMark 6.2 Rule 9 / 10 (modulo-3 rule).
            !((opener.can_close || closer.can_open)
                && (opener.orig_len + closer.orig_len).is_multiple_of(3)
                && (!opener.orig_len.is_multiple_of(3) || !closer.orig_len.is_multiple_of(3)))
        }
        DelimKind::SingleTilde
        | DelimKind::DoubleTilde
        | DelimKind::Caret
        | DelimKind::DoublePlus
        | DelimKind::DoubleEquals => opener.remaining == closer.remaining,
    }
}
