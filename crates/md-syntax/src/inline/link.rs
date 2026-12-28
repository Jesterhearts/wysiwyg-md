use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::ast::LinkDef;
use crate::ast::LinkKind;
use crate::block::parse_link_destination;
use crate::block::parse_link_title;
use crate::inline::arena::InlineArena;
use crate::inline::arena::NodePayload;
use crate::inline::delimiter::DelimiterStack;
use crate::inline::delimiter::process_emphasis;
use crate::inline::raw::RawCaches;
use crate::inline::raw::can_inline_reach_close_bracket;
use crate::inline::segment::SegmentInput;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::replace_nul;
use crate::text::unescape_and_decode;

/// Immutable lookup context shared across link, image, and footnote scanning.
#[derive(Clone, Copy)]
pub(crate) struct LinkContext<'a> {
    pub link_defs: &'a BTreeMap<LabelKey, LinkDef>,
    pub footnote_defs: &'a BTreeSet<LabelKey>,
    pub extra_link_defs: Option<&'a BTreeMap<LabelKey, LinkDef>>,
    pub extra_footnote_defs: Option<&'a BTreeSet<LabelKey>>,
    pub options: Options,
}

impl<'a> LinkContext<'a> {
    #[inline]
    pub(crate) fn get_link_def(
        &self,
        key: &LabelKey,
    ) -> Option<&'a LinkDef> {
        self.link_defs
            .get(key)
            .or_else(|| self.extra_link_defs.and_then(|extra| extra.get(key)))
    }

    #[inline]
    pub(crate) fn contains_link_def(
        &self,
        key: &LabelKey,
    ) -> bool {
        self.link_defs.contains_key(key)
            || self
                .extra_link_defs
                .is_some_and(|extra| extra.contains_key(key))
    }

    #[inline]
    pub(crate) fn has_footnote_defs(&self) -> bool {
        !self.footnote_defs.is_empty()
            || self
                .extra_footnote_defs
                .is_some_and(|extra| !extra.is_empty())
    }

    #[inline]
    pub(crate) fn contains_footnote_def(
        &self,
        key: &LabelKey,
    ) -> bool {
        self.footnote_defs.contains(key)
            || self
                .extra_footnote_defs
                .is_some_and(|extra| extra.contains(key))
    }
}

/// An open `[` or `![` bracket waiting for a matching `]`.
pub(crate) struct BracketOpener {
    pub is_image: bool,
    pub node_idx: usize,
    pub buf_pos: usize,
    pub label_buf_start: usize,
    pub delim_bottom: Option<usize>,
}

/// Bracket stack with O(1) non-image link invalidation and O(1) eviction of
/// unreachable bottom openers.
///
/// Tracking `inactive_links_below` in logical push-index space avoids
/// rescanning earlier unmatched `[` openers whenever an inner link or angle
/// autolink completes, while `VecDeque` allows discarding bottom openers that
/// cannot possibly match any remaining `]` in the input.
pub(crate) struct BracketStack {
    openers: VecDeque<BracketOpener>,
    evicted_count: usize,
    inactive_links_below: usize,
}

impl BracketStack {
    pub(crate) fn new() -> Self {
        Self {
            openers: VecDeque::new(),
            evicted_count: 0,
            inactive_links_below: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.openers.len()
    }

    pub(crate) fn push(
        &mut self,
        opener: BracketOpener,
    ) {
        self.openers.push_back(opener);
    }

    pub(crate) fn pop_front(&mut self) -> Option<BracketOpener> {
        let opener = self.openers.pop_front()?;
        self.evicted_count += 1;
        Some(opener)
    }

    pub(crate) fn pop(&mut self) -> Option<(BracketOpener, bool)> {
        let idx = self.openers.len().checked_sub(1)?;
        let opener = self.openers.pop_back()?;
        let logical_idx = self.evicted_count + idx;
        let is_active = opener.is_image || logical_idx >= self.inactive_links_below;
        self.inactive_links_below = self
            .inactive_links_below
            .min(self.evicted_count + self.openers.len());
        Some((opener, is_active))
    }

    /// Marks every currently open non-image `[` bracket inactive in O(1).
    pub(crate) fn deactivate_links(&mut self) {
        self.inactive_links_below = self.evicted_count + self.openers.len();
    }
}

struct MatchedLink {
    kind: LinkKind,
    ref_label_range: Option<TextRange>,
    destination: Arc<str>,
    title: Option<Arc<str>>,
    end_pos: usize,
}

/// Returns true if `buf[open_bracket..=close_bracket]` is a defined footnote
/// reference (`[^label]`) that is not shadowed by a viable inline or reference
/// link.
///
/// Non-recursive so chains such as `[a][^1][^2]...` always run in O(1) depth.
fn is_defined_footnote_bracket(
    input: &SegmentInput<'_>,
    buf: &str,
    open_bracket: usize,
    close_bracket: usize,
    ctx: LinkContext<'_>,
    caches: &mut RawCaches,
) -> bool {
    if !ctx.has_footnote_defs() {
        return false;
    }
    let bytes = buf.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[')
        || bytes.get(open_bracket + 1) != Some(&b'^')
        || close_bracket <= open_bracket + 2
        || bytes.get(close_bracket) != Some(&b']')
    {
        return false;
    }
    let mut i = open_bracket + 2;
    while i < close_bracket {
        let b = bytes[i];
        if b == b'\\' && i + 1 < close_bracket && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }
        if matches!(b, b' ' | b'\t' | b'[' | b']' | b'\r' | b'\n') {
            return false;
        }
        i += 1;
    }
    let label = replace_nul(&buf[open_bracket + 2..close_bracket]);
    if !ctx.contains_footnote_def(&LabelKey::new(&label)) {
        return false;
    }
    // Check whether a viable inline or reference link shadows this `[^label]`
    // without recursing into further footnote checks.
    !is_shadowed_by_link(input, buf, open_bracket, close_bracket, false, ctx, caches)
}

fn is_shadowed_by_link(
    input: &SegmentInput<'_>,
    buf: &str,
    open_bracket: usize,
    close_pos: usize,
    is_image: bool,
    ctx: LinkContext<'_>,
    caches: &mut RawCaches,
) -> bool {
    let label_slice = &buf[open_bracket + 1..close_pos];
    let bytes = buf.as_bytes();
    let after_close = close_pos + 1;
    let has_link_tail = if bytes.get(after_close) == Some(&b'(')
        && parse_inline_link_tail(input, buf, after_close).is_some()
    {
        true
    } else if bytes.get(after_close) == Some(&b'[')
        && let Some((ref_start, ref_end)) = scan_bracket_label(buf, after_close)
    {
        if ref_start == ref_end {
            is_valid_link_label(label_slice) && ctx.contains_link_def(&LabelKey::new(label_slice))
        } else {
            let ref_slice = &buf[ref_start..ref_end];
            if is_valid_link_label(ref_slice) {
                if ctx.contains_link_def(&LabelKey::new(ref_slice)) {
                    true
                } else {
                    // Match `try_match_link_or_image`: allow shortcut fallback
                    // when the following bracket is a defined footnote. Check
                    // the current label's link definition FIRST so chains of
                    // non-link footnotes (`[^f][^f]...`) return in O(1) without
                    // recursing; when `label_slice` IS in `link_defs` and
                    // `ref_slice` is NOT, the inner probe on `after_close`
                    // cannot enter this branch again (max depth 1).
                    ctx.options.footnotes
                        && is_valid_link_label(label_slice)
                        && ctx.contains_link_def(&LabelKey::new(label_slice))
                        && is_defined_footnote_bracket(
                            input,
                            buf,
                            after_close,
                            ref_end,
                            ctx,
                            caches,
                        )
                }
            } else {
                is_valid_link_label(label_slice)
                    && ctx.contains_link_def(&LabelKey::new(label_slice))
            }
        }
    } else {
        is_valid_link_label(label_slice) && ctx.contains_link_def(&LabelKey::new(label_slice))
    };

    if !has_link_tail {
        return false;
    }
    // Only suppress the atomic footnote when inline scanning of the label can
    // actually reach `close_pos` without a code span, math span, raw HTML
    // construct, or (for non-image links) angle autolink preventing the link
    // from forming.
    can_inline_reach_close_bracket(
        buf,
        open_bracket + 1,
        close_pos,
        is_image,
        caches,
        ctx.options,
    )
}

/// Attempts to scan a defined footnote reference `[^label]` atomically at
/// `open_bracket` (where `buf[open_bracket] == '['`) before inline span
/// scanning can consume its closing `]`.
///
/// Returns `None` when the label is not defined in `footnote_defs` or when the
/// bracket sequence forms a viable inline or reference link/image (which takes
/// precedence per CommonMark/GFM).
pub(crate) fn try_scan_defined_footnote_ref(
    input: &SegmentInput<'_>,
    open_bracket: usize,
    is_image: bool,
    ctx: LinkContext<'_>,
    caches: &mut RawCaches,
) -> Option<(String, usize)> {
    if !ctx.has_footnote_defs() {
        return None;
    }
    let buf = input.as_str();
    let bytes = buf.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') || bytes.get(open_bracket + 1) != Some(&b'^') {
        return None;
    }
    let mut i = open_bracket + 2;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }
        if b == b']' {
            break;
        }
        if matches!(b, b' ' | b'\t' | b'[' | b'\r' | b'\n') {
            return None;
        }
        i += 1;
    }
    if i == open_bracket + 2 || bytes.get(i) != Some(&b']') {
        return None;
    }
    let label = replace_nul(&buf[open_bracket + 2..i]);
    if !ctx.contains_footnote_def(&LabelKey::new(&label)) {
        return None;
    }
    // Viable inline or reference links/images take precedence over footnote
    // refs.
    if is_shadowed_by_link(input, buf, open_bracket, i, is_image, ctx, caches) {
        return None;
    }
    Some((label, i + 1))
}

/// Handles a closing `]` at `close_pos` in `input`.
///
/// Returns `Some(next_buf_pos)` when a link or image was formed (consuming
/// through `next_buf_pos`), or `None` when `]` should be emitted as literal
/// text.
pub(crate) fn close_bracket(
    arena: &mut InlineArena,
    delims: &mut DelimiterStack,
    brackets: &mut BracketStack,
    input: &SegmentInput<'_>,
    close_pos: usize,
    ctx: LinkContext<'_>,
    caches: &mut RawCaches,
) -> Option<usize> {
    let (opener, is_active) = brackets.pop()?;
    if !is_active {
        arena.unpin_and_coalesce(opener.node_idx);
        return None;
    }

    let buf = input.as_str();
    let label_slice = &buf[opener.label_buf_start..close_pos];

    if let Some(matched) = try_match_link_or_image(input, buf, label_slice, close_pos, ctx, caches)
    {
        // Resolve emphasis inside `[...]` before wrapping its children.
        process_emphasis(arena, delims, input, opener.delim_bottom, ctx.options);

        let full_range = input.map_range(opener.buf_pos, matched.end_pos);
        // Map the opening `[` and closing `]` directly so multiline labels
        // inside containers (e.g. `> [hi\n> ](u)`) end at the actual `]` byte.
        let open_bracket_src =
            input.map_offset(opener.buf_pos, false) + usize::from(opener.is_image);
        let close_bracket_src = input.map_offset(close_pos, false);
        let label_range = Some(TextRange::new(
            open_bracket_src + 1,
            close_bracket_src.max(open_bracket_src + 1),
        ));
        arena.wrap_bracket_to_tail(
            opener.node_idx,
            full_range,
            opener.buf_pos,
            matched.end_pos,
            NodePayload::LinkOrImage {
                is_image: opener.is_image,
                kind: matched.kind,
                label_range,
                ref_label_range: matched.ref_label_range,
                destination: matched.destination,
                title: matched.title,
            },
        );

        // CommonMark 6.3: links may not contain other links, at any level of
        // nesting. Images may contain links.
        if !opener.is_image {
            brackets.deactivate_links();
        }
        return Some(matched.end_pos);
    }

    arena.unpin_and_coalesce(opener.node_idx);
    None
}

fn try_match_link_or_image(
    input: &SegmentInput<'_>,
    buf: &str,
    label_slice: &str,
    close_pos: usize,
    ctx: LinkContext<'_>,
    caches: &mut RawCaches,
) -> Option<MatchedLink> {
    let bytes = buf.as_bytes();
    let after_close = close_pos + 1;

    // 1. Inline link: `[text](destination "title")`.
    if bytes.get(after_close) == Some(&b'(')
        && let Some((destination, title, end_pos)) = parse_inline_link_tail(input, buf, after_close)
    {
        return Some(MatchedLink {
            kind: LinkKind::Inline,
            ref_label_range: None,
            destination,
            title,
            end_pos,
        });
    }

    // 2. Full reference (`[text][ref]`) or collapsed reference (`[label][]`).
    if bytes.get(after_close) == Some(&b'[')
        && let Some((ref_start, ref_end)) = scan_bracket_label(buf, after_close)
    {
        let after_ref = ref_end + 1;
        if ref_start == ref_end {
            // Collapsed reference `[label][]`. CommonMark 6.4: never falls
            // back to shortcut if `label` is undefined.
            if !is_valid_link_label(label_slice) {
                return None;
            }
            let def = ctx.get_link_def(&LabelKey::new(label_slice))?;
            return Some(MatchedLink {
                kind: LinkKind::CollapsedReference,
                ref_label_range: None,
                destination: Arc::clone(&def.destination),
                title: def.title.as_ref().map(Arc::clone),
                end_pos: after_ref,
            });
        }
        let ref_slice = &buf[ref_start..ref_end];
        if is_valid_link_label(ref_slice) {
            if let Some(def) = ctx.get_link_def(&LabelKey::new(ref_slice)) {
                let ref_open_src = input.map_offset(after_close, false);
                let ref_close_src = input.map_offset(ref_end, false);
                return Some(MatchedLink {
                    kind: LinkKind::FullReference,
                    ref_label_range: Some(TextRange::new(
                        ref_open_src + 1,
                        ref_close_src.max(ref_open_src + 1),
                    )),
                    destination: Arc::clone(&def.destination),
                    title: def.title.as_ref().map(Arc::clone),
                    end_pos: after_ref,
                });
            }
            // CommonMark 6.4: when `[ref]` is a valid link label, never fall
            // back to shortcut if undefined -- unless `[ref]` is a defined
            // footnote reference (`[^1]`), which allows `[ref][^1]` and
            // `![img][^1]` to resolve as a shortcut followed by the footnote.
            let is_defined_footnote = ctx.options.footnotes
                && is_defined_footnote_bracket(input, buf, after_close, ref_end, ctx, caches);
            if !is_defined_footnote {
                return None;
            }
        }
    }

    // 3. Shortcut reference (`[label]`).
    if !is_valid_link_label(label_slice) {
        return None;
    }
    let def = ctx.get_link_def(&LabelKey::new(label_slice))?;
    Some(MatchedLink {
        kind: LinkKind::ShortcutReference,
        ref_label_range: None,
        destination: Arc::clone(&def.destination),
        title: def.title.as_ref().map(Arc::clone),
        end_pos: after_close,
    })
}

fn parse_inline_link_tail(
    input: &SegmentInput<'_>,
    buf: &str,
    open_paren: usize,
) -> Option<(Arc<str>, Option<Arc<str>>, usize)> {
    let bytes = buf.as_bytes();
    let mut i = open_paren + 1;
    i = skip_link_ws(bytes, i);
    if bytes.get(i) == Some(&b')') {
        return Some((Arc::from(""), None, i + 1));
    }

    let (dest_raw, _, _, after_dest) = parse_link_destination(buf, i)?;
    let destination: Arc<str> = Arc::from(unescape_and_decode(dest_raw));
    let ws_end = skip_link_ws(bytes, after_dest);
    if bytes.get(ws_end) == Some(&b')') {
        return Some((destination, None, ws_end + 1));
    }
    if ws_end == after_dest {
        return None;
    }

    let (_, title_start, title_end, after_title) = parse_link_title(buf, ws_end)?;
    let end_ws = skip_link_ws(bytes, after_title);
    if bytes.get(end_ws) != Some(&b')') {
        return None;
    }
    let title: Arc<str> = Arc::from(input.decode_multiline_title(title_start + 1, title_end - 1));
    Some((destination, Some(title), end_ws + 1))
}

fn skip_link_ws(
    bytes: &[u8],
    mut i: usize,
) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
        i += 1;
    }
    i
}

/// Scans `[...]` starting at `open_bracket`, enforcing CommonMark's 999-char
/// link label limit and rejecting unescaped `[`.
///
/// Returns `Some((inner_start, inner_end))` where `buf[inner_end] == ']'`.
fn scan_bracket_label(
    buf: &str,
    open_bracket: usize,
) -> Option<(usize, usize)> {
    let bytes = buf.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }
    let mut i = open_bracket + 1;
    let mut chars = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            chars += 2;
            if chars > 999 {
                return None;
            }
            i += 2;
            continue;
        }
        if b == b'[' {
            return None;
        }
        if b == b']' {
            return Some((open_bracket + 1, i));
        }
        let ch = buf[i..].chars().next()?;
        chars += 1;
        if chars > 999 {
            return None;
        }
        i += ch.len_utf8();
    }
    None
}

/// Returns true when `s` is a valid CommonMark 4.7 link label (1..=999 chars,
/// at least one non-whitespace character, and no unescaped `[` or `]`).
fn is_valid_link_label(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut chars = 0usize;
    let mut has_non_ws = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            has_non_ws = true;
            chars += 2;
            if chars > 999 {
                return false;
            }
            i += 2;
            continue;
        }
        if matches!(b, b'[' | b']') {
            return false;
        }
        let Some(ch) = s[i..].chars().next() else {
            return false;
        };
        if !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            has_non_ws = true;
        }
        chars += 1;
        if chars > 999 {
            return false;
        }
        i += ch.len_utf8();
    }
    has_non_ws
}
