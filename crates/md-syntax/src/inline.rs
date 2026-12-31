//! Phase 2 CommonMark, GFM, and extended inline parser.
//!
//! Converts block text lines (paragraphs, headings, table cells) into inline
//! syntax nodes with exact source byte ranges using an O(N) doubly-linked
//! arena, CommonMark 6.2 delimiter resolution, bracket stack link/image and
//! footnote resolution, and optional post-emphasis GFM extended autolink
//! recognition.

mod arena;
mod autolink;
mod delimiter;
mod link;
mod raw;
mod segment;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use arena::InlineArena;
use arena::NodePayload;
use autolink::has_extended_autolink_trigger;
use delimiter::DelimiterStack;
use delimiter::classify_delimiter_run;
use delimiter::process_emphasis;
use link::BracketOpener;
use link::BracketStack;
use link::LinkContext;
use link::close_bracket;
use link::try_scan_defined_footnote_ref;
use raw::RawCaches;
use raw::scan_angle_autolink;
use raw::scan_code_span;
use raw::scan_entity;
use raw::scan_inline_html;
use raw::scan_math_span;
use segment::SegmentInput;

use crate::ast::LinkDef;
use crate::ast::TextLine;
use crate::doc_tree::green::GreenInlineSpans;
use crate::doc_tree::green::GreenInlines;
use crate::doc_tree::green::InlineNodeKind;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LabelKey;

/// Parses inline elements for a paragraph or heading directly into a flat BFS
/// [`GreenInlines`] arena with optional fallback reference and footnote
/// definitions from an enclosing document.
pub(crate) fn parse_inlines_with_extra_defs(
    source: &str,
    lines: &[TextLine],
    link_defs: &BTreeMap<LabelKey, LinkDef>,
    footnote_defs: &BTreeSet<LabelKey>,
    extra_link_defs: Option<&BTreeMap<LabelKey, LinkDef>>,
    extra_footnote_defs: Option<&BTreeSet<LabelKey>>,
    options: Options,
) -> GreenInlines {
    let input = SegmentInput::from_lines(source, lines);
    let link_ctx = LinkContext {
        link_defs,
        footnote_defs,
        extra_link_defs,
        extra_footnote_defs,
        options,
    };
    parse_segment(&input, Some(lines), link_ctx)
}

/// Parses inline elements for a single GFM table cell directly into a flat BFS
/// [`GreenInlines`] arena, applying GFM Section 4.10 escaped pipe (`\|`)
/// normalization before inline recognition while preserving lossless source
/// spans.
pub(crate) fn parse_table_cell_inlines_with_extra_defs(
    source: &str,
    content: TextRange,
    link_defs: &BTreeMap<LabelKey, LinkDef>,
    footnote_defs: &BTreeSet<LabelKey>,
    extra_link_defs: Option<&BTreeMap<LabelKey, LinkDef>>,
    extra_footnote_defs: Option<&BTreeSet<LabelKey>>,
    options: Options,
) -> GreenInlines {
    let input = SegmentInput::from_table_cell(source, content);
    let link_ctx = LinkContext {
        link_defs,
        footnote_defs,
        extra_link_defs,
        extra_footnote_defs,
        options,
    };
    parse_segment(&input, None, link_ctx)
}

fn parse_segment(
    input: &SegmentInput<'_>,
    lines: Option<&[TextLine]>,
    link_ctx: LinkContext<'_>,
) -> GreenInlines {
    let buf = input.as_str();
    if buf.is_empty() {
        return GreenInlines::empty();
    }

    let options = link_ctx.options;
    let mut arena = InlineArena::new();
    let mut delims = DelimiterStack::new();
    let mut brackets = BracketStack::new();
    let mut caches = RawCaches::new();
    let mut text_pieces = Vec::new();

    let bytes = buf.as_bytes();
    let last_close_bracket = bytes.iter().rposition(|&b| b == b']');
    let mut remaining_closes = bytes.iter().filter(|&&b| b == b']').count();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            b'\n' => {
                pos = handle_newline(&mut arena, input, pos);
            }
            b'\\' => {
                let next_pos = handle_backslash(&mut arena, input, pos);
                discount_closes(bytes, pos, next_pos, &mut remaining_closes);
                pos = next_pos;
            }
            b'`' => {
                let (ticks, matched) = scan_code_span(input, pos, &mut caches);
                if let Some(cs) = matched {
                    let range = input.map_range(pos, cs.end_pos);
                    arena.push_leaf_with_spans(
                        range,
                        pos,
                        cs.end_pos,
                        InlineNodeKind::CodeSpan {
                            ticks: cs.ticks,
                            value: Arc::from(cs.value),
                        },
                        GreenInlineSpans::CodeSpan {
                            content_range: cs.content_range,
                        },
                    );
                    discount_closes(bytes, pos, cs.end_pos, &mut remaining_closes);
                    pos = cs.end_pos;
                } else {
                    let end = pos + ticks;
                    arena.push_text(input.map_range(pos, end), pos, end);
                    pos = end;
                }
            }
            b'$' if options.math => {
                let (run_len, matched) = scan_math_span(input, pos, &mut caches);
                if let Some((kind, end_pos)) = matched {
                    arena.push_leaf(input.map_range(pos, end_pos), pos, end_pos, kind);
                    discount_closes(bytes, pos, end_pos, &mut remaining_closes);
                    pos = end_pos;
                } else {
                    let end = pos + run_len;
                    arena.push_text(input.map_range(pos, end), pos, end);
                    pos = end;
                }
            }
            b'&' => {
                if let Some((decoded, end_pos)) = scan_entity(buf, pos) {
                    arena.push_leaf(
                        input.map_range(pos, end_pos),
                        pos,
                        end_pos,
                        InlineNodeKind::Entity {
                            decoded: Arc::from(decoded),
                        },
                    );
                    pos = end_pos;
                } else {
                    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    pos += 1;
                }
            }
            b'<' => {
                if let Some(autolink) = scan_angle_autolink(input, pos, &mut caches) {
                    let end_pos = autolink.end_pos;
                    arena.push_autolink(
                        input.map_range(pos, end_pos),
                        pos,
                        end_pos,
                        autolink.kind,
                        autolink.spans,
                        autolink.children,
                    );
                    // CommonMark 6.3: angle autolinks are links and prevent
                    // enclosing `[` openers from creating nested links.
                    brackets.deactivate_links();
                    discount_closes(bytes, pos, end_pos, &mut remaining_closes);
                    pos = end_pos;
                } else if let Some(end_pos) = scan_inline_html(buf, pos, &mut caches) {
                    arena.push_leaf(
                        input.map_range(pos, end_pos),
                        pos,
                        end_pos,
                        InlineNodeKind::InlineHtml,
                    );
                    discount_closes(bytes, pos, end_pos, &mut remaining_closes);
                    pos = end_pos;
                } else {
                    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    pos += 1;
                }
            }
            b'[' => {
                if remaining_closes == 0 || last_close_bracket.is_none_or(|last| last <= pos) {
                    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    pos += 1;
                } else if options.footnotes
                    && bytes.get(pos + 1) == Some(&b'^')
                    && let Some((label, end_pos)) =
                        try_scan_defined_footnote_ref(input, pos, false, link_ctx, &mut caches)
                {
                    arena.push_leaf(
                        input.map_range(pos, end_pos),
                        pos,
                        end_pos,
                        InlineNodeKind::FootnoteReference {
                            label: Arc::from(label),
                        },
                    );
                    // Footnote references act as clickable navigation links
                    // and prevent enclosing `[` openers from creating nested
                    // links.
                    brackets.deactivate_links();
                    discount_closes(bytes, pos, end_pos, &mut remaining_closes);
                    pos = end_pos;
                } else {
                    while brackets.len() >= remaining_closes {
                        if let Some(evicted) = brackets.pop_front() {
                            arena.unpin_and_coalesce(evicted.node_idx);
                        }
                    }
                    let node_idx =
                        arena.push_pinned_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    brackets.push(BracketOpener {
                        is_image: false,
                        node_idx,
                        buf_pos: pos,
                        label_buf_start: pos + 1,
                        delim_bottom: delims.tail,
                    });
                    pos += 1;
                }
            }
            b'!' if bytes.get(pos + 1) == Some(&b'[') => {
                if remaining_closes == 0 || last_close_bracket.is_none_or(|last| last <= pos + 1) {
                    arena.push_text(input.map_range(pos, pos + 2), pos, pos + 2);
                    pos += 2;
                } else if options.footnotes
                    && bytes.get(pos + 2) == Some(&b'^')
                    && let Some((label, end_pos)) =
                        try_scan_defined_footnote_ref(input, pos + 1, true, link_ctx, &mut caches)
                {
                    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    arena.push_leaf(
                        input.map_range(pos + 1, end_pos),
                        pos + 1,
                        end_pos,
                        InlineNodeKind::FootnoteReference {
                            label: Arc::from(label),
                        },
                    );
                    brackets.deactivate_links();
                    discount_closes(bytes, pos + 1, end_pos, &mut remaining_closes);
                    pos = end_pos;
                } else {
                    while brackets.len() >= remaining_closes {
                        if let Some(evicted) = brackets.pop_front() {
                            arena.unpin_and_coalesce(evicted.node_idx);
                        }
                    }
                    let node_idx =
                        arena.push_pinned_text(input.map_range(pos, pos + 2), pos, pos + 2);
                    brackets.push(BracketOpener {
                        is_image: true,
                        node_idx,
                        buf_pos: pos,
                        label_buf_start: pos + 2,
                        delim_bottom: delims.tail,
                    });
                    pos += 2;
                }
            }
            b']' => {
                if let Some(next_pos) = close_bracket(
                    &mut arena,
                    &mut delims,
                    &mut brackets,
                    input,
                    pos,
                    link_ctx,
                    &mut caches,
                ) {
                    discount_closes(bytes, pos, next_pos, &mut remaining_closes);
                    pos = next_pos;
                } else {
                    remaining_closes = remaining_closes.saturating_sub(1);
                    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
                    pos += 1;
                }
            }
            b'*' | b'_' | b'~' | b'^' | b'+' | b'=' => {
                let mut end = pos + 1;
                while end < bytes.len() && bytes[end] == b {
                    end += 1;
                }
                if let Some((kind, can_open, can_close)) =
                    classify_delimiter_run(buf, pos, end, options)
                {
                    let node_idx = arena.push_pinned_text(input.map_range(pos, end), pos, end);
                    delims.push(kind, node_idx, end - pos, can_open, can_close);
                } else {
                    arena.push_text(input.map_range(pos, end), pos, end);
                }
                pos = end;
            }
            _ => {
                let start = pos;
                let ch_len = buf[pos..].chars().next().map_or(1, char::len_utf8);
                pos += ch_len;
                while pos < bytes.len() && !is_inline_special(bytes[pos], options) {
                    let step = buf[pos..].chars().next().map_or(1, char::len_utf8);
                    pos += step;
                }
                text_pieces.clear();
                input.split_text_pieces(start, pos, &mut text_pieces);
                for (range, p_start, p_end, kind) in text_pieces.drain(..) {
                    if matches!(kind, InlineNodeKind::Text) {
                        arena.push_text(range, p_start, p_end);
                    } else {
                        arena.push_leaf(range, p_start, p_end, kind);
                    }
                }
            }
        }
    }

    process_emphasis(&mut arena, &mut delims, input, None, options);
    let expand_autolinks = options.autolinks && has_extended_autolink_trigger(buf);
    arena.materialize_green(input.source(), lines, expand_autolinks)
}

fn discount_closes(
    bytes: &[u8],
    start: usize,
    end: usize,
    remaining_closes: &mut usize,
) {
    if *remaining_closes == 0 || start >= end {
        return;
    }
    let skipped = bytes[start..end].iter().filter(|&&b| b == b']').count();
    *remaining_closes = remaining_closes.saturating_sub(skipped);
}

fn is_inline_special(
    b: u8,
    options: Options,
) -> bool {
    matches!(
        b,
        b'\n' | b'\\' | b'`' | b'&' | b'<' | b'[' | b']' | b'!' | b'*' | b'_'
    ) || (b == b'$' && options.math)
        || (b == b'~' && (options.strikethrough || options.subscript))
        || (b == b'^' && options.superscript)
        || (b == b'+' && options.insert)
        || (b == b'=' && options.highlight)
}

fn handle_backslash(
    arena: &mut InlineArena,
    input: &SegmentInput<'_>,
    pos: usize,
) -> usize {
    let buf = input.as_str();
    let bytes = buf.as_bytes();
    if let Some(&next) = bytes.get(pos + 1) {
        if next == b'\n' && input.is_line_break(pos + 1) {
            // Backslash hard line break (`\\\n`): skip leading spaces/tabs on
            // the following line per CommonMark 6.7.
            let mut next_pos = pos + 2;
            while next_pos < bytes.len() && matches!(bytes[next_pos], b' ' | b'\t') {
                next_pos += 1;
            }
            let range = input.map_range(pos, pos + 2);
            arena.push_leaf(
                range,
                pos,
                pos + 2,
                InlineNodeKind::HardBreak { backslash: true },
            );
            return next_pos;
        }
        if next.is_ascii_punctuation() {
            let end = pos + 2;
            arena.push_leaf(
                input.map_range(pos, end),
                pos,
                end,
                InlineNodeKind::Escape { ch: next as char },
            );
            return end;
        }
    }
    arena.push_text(input.map_range(pos, pos + 1), pos, pos + 1);
    pos + 1
}

fn handle_newline(
    arena: &mut InlineArena,
    input: &SegmentInput<'_>,
    pos: usize,
) -> usize {
    let buf = input.as_str();
    let bytes = buf.as_bytes();

    // Count trailing ASCII spaces immediately before `\n` inside the preceding
    // Text node (CommonMark 6.7/6.8: tabs do NOT create a hard break and are
    // not stripped before a soft break).
    let mut trailing_spaces = 0usize;
    let mut break_buf_start = pos;
    if let Some(tail_idx) = arena.tail
        && matches!(
            arena.nodes[tail_idx].payload,
            NodePayload::Leaf {
                kind: InlineNodeKind::Text,
                ..
            }
        )
        && arena.nodes[tail_idx].buf_end == pos
    {
        let node_start = arena.nodes[tail_idx].buf_start;
        let mut s = pos;
        while s > node_start && bytes[s - 1] == b' ' {
            s -= 1;
        }
        trailing_spaces = pos - s;
        if trailing_spaces > 0 {
            break_buf_start = s;
            if s == node_start {
                arena.remove(tail_idx);
            } else {
                arena.nodes[tail_idx].buf_end = s;
                arena.nodes[tail_idx].range = input.map_range(node_start, s);
            }
        }
    }

    // Skip leading spaces and tabs on the following line per CommonMark 6.8.
    let mut next_pos = pos + 1;
    while next_pos < bytes.len() && matches!(bytes[next_pos], b' ' | b'\t') {
        next_pos += 1;
    }

    let kind = if trailing_spaces >= 2 {
        InlineNodeKind::HardBreak { backslash: false }
    } else {
        InlineNodeKind::SoftBreak
    };
    let range = input.map_range(break_buf_start, pos + 1);
    arena.push_leaf(range, break_buf_start, pos + 1, kind);
    next_pos
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::parse_inlines_with_extra_defs;
    use super::parse_table_cell_inlines_with_extra_defs;
    use crate::ast::LinkDef;
    use crate::ast::LinkKind;
    use crate::ast::TextLine;
    use crate::doc_tree::DocumentTree;
    use crate::doc_tree::InlineList;
    use crate::doc_tree::InlineNode;
    use crate::doc_tree::InlineNodeKind;
    use crate::options::Options;
    use crate::span::TextRange;
    use crate::text::LabelKey;

    fn parse_inlines(
        source: &str,
        lines: &[TextLine],
        link_defs: &BTreeMap<LabelKey, LinkDef>,
        footnote_defs: &BTreeSet<LabelKey>,
        options: Options,
    ) -> InlineList {
        let green = parse_inlines_with_extra_defs(
            source,
            lines,
            link_defs,
            footnote_defs,
            None,
            None,
            options,
        );
        InlineList::new_root(Arc::new(green), 0)
    }

    fn parse_table_cell_inlines(
        source: &str,
        content: TextRange,
        link_defs: &BTreeMap<LabelKey, LinkDef>,
        footnote_defs: &BTreeSet<LabelKey>,
        options: Options,
    ) -> InlineList {
        let green = parse_table_cell_inlines_with_extra_defs(
            source,
            content,
            link_defs,
            footnote_defs,
            None,
            None,
            options,
        );
        InlineList::new_root(Arc::new(green), 0)
    }

    fn first_para_inlines(
        src: &str,
        options: Options,
    ) -> InlineList {
        DocumentTree::from_str(src, options)
            .root()
            .child(0)
            .expect("first block")
            .inlines()
            .expect("paragraph inlines")
    }

    fn at(
        list: &InlineList,
        idx: usize,
    ) -> InlineNode {
        list.get(idx).expect("inline in bounds")
    }

    #[test]
    fn parses_emphasis_strong_and_commonmark_flanking_rules() {
        let inlines =
            first_para_inlines("*a* **b** ***c*** foo_bar_baz a*b*c", Options::commonmark());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Emphasis { marker: b'*' }
        ));
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Strong { marker: b'*' }
        ));
        // `***c***` nests Strong inside Emphasis.
        let em = at(&inlines, 4);
        assert!(matches!(
            em.kind(),
            InlineNodeKind::Emphasis { marker: b'*' }
        ));
        assert!(matches!(
            em.child(0).unwrap().kind(),
            InlineNodeKind::Strong { marker: b'*' }
        ));
        // `foo_bar_baz` stays plain text while `a*b*c` has intraword emphasis.
        assert!(matches!(at(&inlines, 5).kind(), InlineNodeKind::Text));
        assert!(matches!(
            at(&inlines, 6).kind(),
            InlineNodeKind::Emphasis { marker: b'*' }
        ));
    }

    #[test]
    fn parses_code_spans_entities_escapes_and_line_breaks() {
        let src = "> `a\n>   b` &amp; \\*x  \n> y\\\n> z\n";
        let tree = DocumentTree::from_str(src, Options::commonmark());
        let inlines = tree
            .root()
            .child(0)
            .unwrap()
            .child(0)
            .unwrap()
            .inlines()
            .unwrap();
        // Code span preserves continuation indentation (`a   b`).
        let n0 = at(&inlines, 0);
        let InlineNodeKind::CodeSpan { ticks, value } = n0.kind() else {
            panic!("expected code span, got {n0:?}");
        };
        assert_eq!(*ticks, 1);
        assert_eq!(value.as_ref(), "a   b");
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "&"
        ));
        assert!(matches!(
            at(&inlines, 4).kind(),
            InlineNodeKind::Escape { ch: '*' }
        ));
        assert!(matches!(
            at(&inlines, 6).kind(),
            InlineNodeKind::HardBreak { backslash: false }
        ));
        assert!(matches!(
            at(&inlines, 8).kind(),
            InlineNodeKind::HardBreak { backslash: true }
        ));
    }

    #[test]
    fn parses_inline_reference_collapsed_shortcut_links_images_and_footnotes() {
        let src = concat!(
            "[a](https://ex.com \"hi\") ",
            "[b][ref] [ref][] [ref] ",
            "![alt](img.png) [^fn1] Wow![^fn1] [^missing] [^a&amp;b]\n\n",
            "[ref]: https://ref.test 'title'\n",
            "[^fn1]: footnote\n",
        );
        let inlines = first_para_inlines(src, Options::extended());
        let mut kinds = Vec::new();
        for node in inlines.iter() {
            match node.kind() {
                InlineNodeKind::Link {
                    kind,
                    destination,
                    title,
                } => kinds.push((
                    *kind,
                    destination.to_string(),
                    title.as_deref().map(str::to_owned),
                )),
                InlineNodeKind::Image {
                    kind, destination, ..
                } => kinds.push((*kind, format!("IMG:{destination}"), None)),
                InlineNodeKind::FootnoteReference { label } => {
                    kinds.push((LinkKind::ShortcutReference, format!("FN:{label}"), None))
                }
                _ => {}
            }
        }
        assert_eq!(
            kinds,
            vec![
                (
                    LinkKind::Inline,
                    "https://ex.com".to_owned(),
                    Some("hi".to_owned())
                ),
                (
                    LinkKind::FullReference,
                    "https://ref.test".to_owned(),
                    Some("title".to_owned())
                ),
                (
                    LinkKind::CollapsedReference,
                    "https://ref.test".to_owned(),
                    Some("title".to_owned())
                ),
                (
                    LinkKind::ShortcutReference,
                    "https://ref.test".to_owned(),
                    Some("title".to_owned())
                ),
                (LinkKind::Inline, "IMG:img.png".to_owned(), None),
                (LinkKind::ShortcutReference, "FN:fn1".to_owned(), None),
                (LinkKind::ShortcutReference, "FN:fn1".to_owned(), None),
            ]
        );
        // Unresolved `[^a&amp;b]` preserves its decoded entity instead of being
        // discarded as a footnote reference.
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "&"
        )));
    }

    #[test]
    fn forbids_links_inside_links_including_angle_autolinks_but_allows_images() {
        let nested_link = "[[inner](a)](b)";
        let inlines = first_para_inlines(nested_link, Options::commonmark());
        assert!(matches!(at(&inlines, 0).kind(), InlineNodeKind::Text));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "a"
        ));

        let nested_autolink = "[<https://example.com>](outer)";
        let inlines = first_para_inlines(nested_autolink, Options::commonmark());
        assert!(matches!(at(&inlines, 0).kind(), InlineNodeKind::Text));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                destination,
                ..
            } if destination.as_ref() == "https://example.com"
        ));
        assert!(matches!(at(&inlines, 2).kind(), InlineNodeKind::Text));

        let img_with_autolink = "![<https://example.com>](img.png)";
        let inlines = first_para_inlines(img_with_autolink, Options::commonmark());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(n0.kind(), InlineNodeKind::Image { .. }));
        assert!(matches!(
            n0.child(0).unwrap().kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                ..
            }
        ));

        let img_in_link = "[![pic](p.png)](https://ex.com)";
        let inlines = first_para_inlines(img_in_link, Options::commonmark());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(
            n0.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://ex.com"
        ));
        assert!(matches!(
            n0.child(0).unwrap().kind(),
            InlineNodeKind::Image { .. }
        ));
    }

    #[test]
    fn parses_gfm_strikethrough_and_extended_sup_sub_ins_mark_and_math() {
        // GFM mode: both `~` and `~~` are strikethrough.
        let gfm = first_para_inlines("~one~ ~~two~~ ~~~three~~~", Options::gfm());
        assert!(matches!(
            at(&gfm, 0).kind(),
            InlineNodeKind::Strikethrough { marker_len: 1 }
        ));
        assert!(matches!(
            at(&gfm, 2).kind(),
            InlineNodeKind::Strikethrough { marker_len: 2 }
        ));
        assert!(matches!(at(&gfm, 3).kind(), InlineNodeKind::Text));

        // Extended mode: `~` is subscript, `~~` is strikethrough, plus `^`,
        // `++`, `==`, `$`, and `$$`.
        let ext = first_para_inlines(
            "H~2~O x^2^ ~~del~~ ++ins++ ==mark== $a+b$ $$c^2$$ Cost $5 to $10. Solve $x$.",
            Options::extended(),
        );
        assert!(
            ext.iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Subscript))
        );
        assert!(
            ext.iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Superscript))
        );
        assert!(
            ext.iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Strikethrough { marker_len: 2 }))
        );
        assert!(
            ext.iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Insert))
        );
        assert!(
            ext.iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Highlight))
        );
        let inline_maths: Vec<String> = ext
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::InlineMath { latex } => Some(latex.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(inline_maths, vec!["a+b", "x"]);
        assert!(ext.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::DisplayMath { latex } if latex.as_ref() == "c^2"
        )));

        // Adjacent math spans can share a `$` run (the closer consumes its
        // delimiter prefix and leaves the remaining `$` bytes for the next
        // opener).
        let adj = "$x$$y$ and $$z$$ plus $$a$$$$b$$ and $p$$$q$$ and $$r$$$s$";
        let adj_inlines = first_para_inlines(adj, Options::extended());
        let math_nodes: Vec<(bool, String)> = adj_inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::InlineMath { latex } => Some((false, latex.to_string())),
                InlineNodeKind::DisplayMath { latex } => Some((true, latex.to_string())),
                _ => None,
            })
            .collect();
        assert_eq!(
            math_nodes,
            vec![
                (false, "x".to_owned()),
                (false, "y".to_owned()),
                (true, "z".to_owned()),
                (true, "a".to_owned()),
                (true, "b".to_owned()),
                (false, "p".to_owned()),
                (true, "q".to_owned()),
                (true, "r".to_owned()),
                (false, "s".to_owned()),
            ]
        );

        // Speculative footnote scanning honors shared `$` closers too.
        let adj_fn = "See [^$id](a)$$y$\n\n[^$id]: def\n";
        let adj_fn_inlines = first_para_inlines(adj_fn, Options::extended());
        assert!(adj_fn_inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "$id"
        )));
    }

    #[test]
    fn parses_angle_autolinks_raw_html_and_gfm_extended_autolinks() {
        let src = concat!(
            "<https://a.test> <u@b.test> <www.example.com> ",
            "<span title=\"]\">hi</span> <!-- comment --> ",
            "Visit www.example.com/a(b). and https://example.com/a_b_c/index ",
            "and <https://example.com/_docs_/index> ",
            "and https://example.com/find?id=1&amp;q=2 ",
            "and https://example.com/find?id=1&copy; ",
            "and https://example.com/search?filter[other]=active ",
            "and https://example.com/search?filter[tag]=active ",
            "and https://b\u{fc}cher.example/path ",
            "and [note https://example.org/path here] ",
            "and *bold*https://example.org ",
            "and www.bad_www.good ",
            "and www.foo.org_ ",
            "and www.@example.com ",
            "and xmpp:user@example.org/chat. ",
            "and Email _alice@example.org for help_. ",
            "and _bob@example.org_ ",
            "or user@sub.org!\n\n",
            "[tag]: /tags\n",
        );
        let inlines = first_para_inlines(src, Options::gfm());
        let mut links: Vec<(LinkKind, String)> = Vec::new();
        let mut stack: Vec<InlineNode> = inlines.iter().rev().collect();
        while let Some(node) = stack.pop() {
            match node.kind() {
                InlineNodeKind::Link {
                    kind, destination, ..
                } => links.push((*kind, destination.to_string())),
                InlineNodeKind::Emphasis { .. } | InlineNodeKind::Strong { .. } => {
                    stack.extend(node.children().rev());
                }
                _ => {}
            }
        }
        assert_eq!(
            links,
            vec![
                (LinkKind::Autolink, "https://a.test".to_owned()),
                (LinkKind::EmailAutolink, "mailto:u@b.test".to_owned()),
                (
                    LinkKind::ExtendedAutolink,
                    "http://www.example.com/a(b)".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.com/a_b_c/index".to_owned()
                ),
                (
                    LinkKind::Autolink,
                    "https://example.com/_docs_/index".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.com/find?id=1&q=2".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.com/find?id=1".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.com/search?filter[other]=active".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.com/search?filter".to_owned()
                ),
                (LinkKind::ShortcutReference, "/tags".to_owned()),
                (
                    LinkKind::ExtendedAutolink,
                    "https://b\u{fc}cher.example/path".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "https://example.org/path".to_owned()
                ),
                (LinkKind::ExtendedAutolink, "https://example.org".to_owned()),
                (LinkKind::ExtendedAutolink, "http://www.good".to_owned()),
                (LinkKind::ExtendedAutolink, "http://www.foo.org".to_owned()),
                (
                    LinkKind::ExtendedAutolink,
                    "mailto:www.@example.com".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "xmpp:user@example.org/chat".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "mailto:alice@example.org".to_owned()
                ),
                (
                    LinkKind::ExtendedAutolink,
                    "mailto:bob@example.org".to_owned()
                ),
                (LinkKind::ExtendedAutolink, "mailto:user@sub.org".to_owned()),
            ]
        );
        assert!(
            inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::InlineHtml))
        );
        assert!(inlines.iter().any(
            |n| matches!(n.kind(), InlineNodeKind::Entity { decoded } if decoded.as_ref() == "\u{00A9}")
        ));

        // Table-cell escaped pipe `\|` inside an extended URL autolink decodes
        // to `|` in the destination while preserving the `Escape` child span.
        let table = "| https://example.com/a\\|b |\n| --- |\n";
        let tree = DocumentTree::from_str(table, Options::gfm());
        let cell_inlines = tree
            .root()
            .child(0)
            .unwrap()
            .table_header()
            .unwrap()
            .table_cell_inlines(0)
            .unwrap();
        let link = at(&cell_inlines, 0);
        assert!(matches!(
            link.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ExtendedAutolink,
                destination,
                ..
            } if destination.as_ref() == "https://example.com/a|b"
        ));
        assert!(
            link.children()
                .any(|c| matches!(c.kind(), InlineNodeKind::Escape { ch: '|' }))
        );
    }

    #[test]
    fn shares_ref_def_storage_normalizes_table_pipes_multiline_titles_and_nul() {
        // Repeated reference links share the underlying `Arc<str>` allocation.
        let shared = "[r] [r]\n\n[r]: https://example.com/very-long \"Shared\"\n";
        let inlines = first_para_inlines(shared, Options::commonmark());
        let n0 = at(&inlines, 0);
        let InlineNodeKind::Link {
            destination: d1,
            title: t1,
            ..
        } = n0.kind()
        else {
            panic!("expected first link");
        };
        let n2 = at(&inlines, 2);
        let InlineNodeKind::Link {
            destination: d2,
            title: t2,
            ..
        } = n2.kind()
        else {
            panic!("expected second link");
        };
        assert!(Arc::ptr_eq(d1, d2));
        assert!(Arc::ptr_eq(t1.as_ref().unwrap(), t2.as_ref().unwrap()));

        // Table cell escaped pipes normalize before inline syntax recognition
        // for references, inline link destinations, angle email autolinks, and
        // plain text.
        let table = concat!(
            "| [go][a\\|b] | [a\\|b][] | [a\\|b] | [x](a\\\\|b) | <a\\|b@example.org> | a\\|b |\n",
            "| --- | --- | --- | --- | --- | --- |\n\n",
            "[a|b]: /pipe\n",
        );
        let tree = DocumentTree::from_str(table, Options::gfm());
        let header = tree.root().child(0).unwrap().table_header().unwrap();
        for ci in 0..3 {
            let cell = header.table_cell_inlines(ci).unwrap();
            assert!(matches!(
                at(&cell, 0).kind(),
                InlineNodeKind::Link { destination, .. } if destination.as_ref() == "/pipe"
            ));
        }
        assert!(matches!(
            at(&header.table_cell_inlines(3).unwrap(), 0).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "a|b"
        ));
        assert!(matches!(
            at(&header.table_cell_inlines(4).unwrap(), 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::EmailAutolink,
                destination,
                ..
            } if destination.as_ref() == "mailto:a|b@example.org"
        ));
        // Plain `a\|b` in table cell keeps lossless `Text` + `Escape('|')` +
        // `Text`.
        let c5 = header.table_cell_inlines(5).unwrap();
        assert_eq!(c5.len(), 3);
        assert_eq!(at(&c5, 0).range().slice(table), "a");
        assert!(matches!(
            at(&c5, 1).kind(),
            InlineNodeKind::Escape { ch: '|' }
        ));
        assert_eq!(at(&c5, 1).range().slice(table), "\\|");
        assert_eq!(at(&c5, 2).range().slice(table), "b");

        // Multiline inline link title strips continuation indentation.
        let inline_title = "[a](/url \"first\n    second\")\n";
        let inlines = first_para_inlines(inline_title, Options::commonmark());
        let n0 = at(&inlines, 0);
        let InlineNodeKind::Link { title, .. } = n0.kind() else {
            panic!("expected link");
        };
        assert_eq!(title.as_deref(), Some("first\nsecond"));

        // U+0000 NUL is replaced with U+FFFD consistently in angle/extended
        // autolinks and delimiter flanking classification.
        let nul_links = "<https://a.test/x\0y> https://b.test/x\0y";
        let inlines = first_para_inlines(nul_links, Options::gfm());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                destination,
                ..
            } if destination.as_ref() == "https://a.test/x\u{FFFD}y"
        ));
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ExtendedAutolink,
                destination,
                ..
            } if destination.as_ref() == "https://b.test/x\u{FFFD}y"
        ));

        let nul_flank = first_para_inlines("foo*\0bar*", Options::commonmark());
        assert_eq!(nul_flank.len(), 1);
        assert!(matches!(at(&nul_flank, 0).kind(), InlineNodeKind::Text));
    }

    #[test]
    fn handles_pathological_table_brackets_malformed_domains_and_deep_nesting_linearly() {
        let table = "| `f\\|oo` | $a\\|b$ |\n| --- | --- |\n";
        let tree = DocumentTree::from_str(table, Options::extended());
        let header = tree.root().child(0).unwrap().table_header().unwrap();
        assert!(matches!(
            at(&header.table_cell_inlines(0).unwrap(), 0).kind(),
            InlineNodeKind::CodeSpan { value, .. } if value.as_ref() == "f|oo"
        ));
        assert!(matches!(
            at(&header.table_cell_inlines(1).unwrap(), 0).kind(),
            InlineNodeKind::InlineMath { latex } if latex.as_ref() == "a|b"
        ));

        // Nested table cell brackets around escaped pipes parse in linear time.
        let nested_table_brackets = format!("{}a\\|b{}", "[".repeat(4000), "]".repeat(4000));
        let cell_inlines = parse_table_cell_inlines(
            &nested_table_brackets,
            TextRange::new(0, nested_table_brackets.len()),
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        assert!(!cell_inlines.is_empty());

        // Repeated malformed `www.._` domains parse in linear time.
        let bad_domains = "www.._".repeat(4000);
        let lines = vec![TextLine {
            range: TextRange::new(0, bad_domains.len()),
            synthesized_spaces: 0,
        }];
        let domain_inlines = parse_inlines(
            &bad_domains,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        assert!(
            !domain_inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        // Deeply nested emphasis parses iteratively without stack overflow.
        let deep = format!("{}x{}", "*".repeat(2000), "*".repeat(2000));
        let lines = vec![TextLine {
            range: TextRange::new(0, deep.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &deep,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::commonmark(),
        );
        assert_eq!(inlines.len(), 1);
    }

    #[test]
    fn preserves_deferred_bracketed_urls_and_handles_adjacent_unmatched_brackets() {
        // Adjacent unmatched brackets around URLs never panic or overlap.
        let adj = "[see https://a.test]x[(https://b.test)]";
        let inlines = first_para_inlines(adj, Options::gfm());
        let mut prev_end = 0usize;
        for node in inlines.iter() {
            assert!(node.range().start() >= prev_end);
            prev_end = node.range().end();
        }
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ExtendedAutolink,
                ..
            }
        )));

        // An unmatched `[` earlier in a paragraph must not split an unmatched
        // bracketed URL query parameter, while a defined reference `[tag]`
        // retains CommonMark link precedence per GFM 6.9.
        let deferred_param = "unfinished [\nhttps://example.com/?filter[other]=open";
        let inlines = first_para_inlines(deferred_param, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["https://example.com/?filter[other]=open"]);

        // Adding a leading unmatched `[ ` never alters nested bracket pairing
        // or causes quadratic rescanning with repeated inline images.
        let without_open = "https://a.b/[]( [a) [b]](u)";
        let with_open = "[ https://a.b/[]( [a) [b]](u)";
        let links_of = |s: &str| -> Vec<String> {
            first_para_inlines(s, Options::gfm())
                .iter()
                .filter_map(|n| match n.kind() {
                    InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(links_of(without_open), links_of(with_open));
        assert_eq!(links_of(with_open), vec!["https://a.b/", "[a"]);

        let repeated_images = format!("[ {}[ok](u)", "https://a.b/![]( [a) ".repeat(2000));
        let rep_inlines = first_para_inlines(&repeated_images, Options::gfm());
        assert!(rep_inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "u"
        )));

        // An unmatched inner bracket inside a valid outer link keeps the outer
        // link intact without turning its inner URL into an autolink.
        let nested_unmatched = "[outer [unmatched] https://example.com](https://other.com)";
        let inlines = first_para_inlines(nested_unmatched, Options::gfm());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(
            n0.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Inline,
                destination,
                ..
            } if destination.as_ref() == "https://other.com"
        ));
        assert!(
            !n0.children()
                .any(|c| matches!(c.kind(), InlineNodeKind::Link { .. }))
        );
    }

    #[test]
    fn enforces_email_boundaries_idn_rejection_atomic_footnotes_trailing_entities_and_xmpp() {
        // Bare email autolinks obey GFM 6.9 start boundaries and never
        // truncate internationalized domains.
        let bad_emails = "Email o'brien@example.org or /john@example.org or a%joe@example.net or \
                          alice@shop.caf\u{e9}.example or alice@ex.caf\u{e9}";
        let inlines = first_para_inlines(bad_emails, Options::gfm());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        // Defined footnote labels containing `$`, backticks, or angle
        // autolinks resolve atomically when a competing link cannot actually
        // reach `]` (or would be deactivated by an inner angle autolink),
        // while viable links/images still take precedence.
        for (src, expected_label) in [
            ("See [^$id] twice [^$id].\n\n[^$id]: text\n", "$id"),
            ("See [^$id](a) and [^$id].\n\n[^$id]: definition\n", "$id"),
            ("See ![^$id](a) and [^$id].\n\n[^$id]: definition\n", "$id"),
            ("See [^`id](a) and [^`id].\n\n[^`id]: definition\n", "`id"),
        ] {
            let inlines = first_para_inlines(src, Options::extended());
            let fn_labels: Vec<String> = inlines
                .iter()
                .filter_map(|n| match n.kind() {
                    InlineNodeKind::FootnoteReference { label } => Some(label.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(fn_labels, vec![expected_label, expected_label], "{src}");
            assert!(
                !inlines.iter().any(|n| matches!(
                    n.kind(),
                    InlineNodeKind::InlineMath { .. } | InlineNodeKind::CodeSpan { .. }
                )),
                "{src}"
            );
        }

        let fn_angle_non_link = "See [^<http://a>](b).\n\n[^<http://a>]: def\n";
        let inlines = first_para_inlines(fn_angle_non_link, Options::extended());
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "<http://a>"
        )));

        let img_with_angle = "See ![^<http://a>](b).\n\n[^<http://a>]: def\n";
        let inlines = first_para_inlines(img_with_angle, Options::extended());
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Image { destination, .. } if destination.as_ref() == "b"
        )));

        let viable_math_link = "See [^$id$](a).\n\n[^$id$]: def\n";
        let inlines = first_para_inlines(viable_math_link, Options::extended());
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "a"
        )));

        let shortcut_before_nonviable_fn = "[ref][^$id](a) and [^$id].\n\n[ref]: /r\n[^$id]: def\n";
        let inlines = first_para_inlines(shortcut_before_nonviable_fn, Options::extended());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ShortcutReference,
                destination,
                ..
            } if destination.as_ref() == "/r"
        ));
        let fn_count = inlines
            .iter()
            .filter(|n| matches!(n.kind(), InlineNodeKind::FootnoteReference { .. }))
            .count();
        assert_eq!(fn_count, 2);

        // When `[ ^a]` is defined as both a link definition and a footnote,
        // shortcut-link precedence still applies when followed by an adjacent
        // defined footnote `[^b]` (matching standalone `[^a]`).
        let shortcut_precedence_before_fn = "[^a][^b]\n\n[ ^a]: /url\n[^a]: note A\n[^b]: note B\n";
        let inlines = first_para_inlines(shortcut_precedence_before_fn, Options::gfm());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ShortcutReference,
                destination,
                ..
            } if destination.as_ref() == "/url"
        ));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "b"
        ));

        // Speculative HTML comment/PI probing on a following footnote
        // (including with multi-byte UTF-8 characters right after the
        // delimiter) does not panic or poison the HTML cache for the preceding
        // shortcut link label.
        for (src, expected_fn) in [
            (
                "[^<!--a-->][^<!--b](x)-->\n\n[ ^<!--a-->]: /a\n[^<!--a-->]: note A\n[^<!--b]: \
                 note B\n",
                "<!--b",
            ),
            (
                "[^<!--a-->][^<!--\u{4e2d}](x)-->\n\n[ ^<!--a-->]: /a\n[^<!--a-->]: note \
                 A\n[^<!--\u{4e2d}]: note B\n",
                "<!--\u{4e2d}",
            ),
            (
                "[^<??>][^<?\u{00e9}](x)?>\n\n[ ^<??>]: /a\n[^<??>]: note A\n[^<?\u{00e9}]: note \
                 B\n",
                "<?\u{00e9}",
            ),
        ] {
            let inlines = first_para_inlines(src, Options::gfm());
            assert!(
                matches!(
                    at(&inlines, 0).kind(),
                    InlineNodeKind::Link {
                        kind: LinkKind::ShortcutReference,
                        destination,
                        ..
                    } if destination.as_ref() == "/a"
                ),
                "{src}"
            );
            assert!(
                matches!(
                    at(&inlines, 1).kind(),
                    InlineNodeKind::FootnoteReference { label } if label.as_ref() == expected_fn
                ),
                "{src}"
            );
        }

        // Also exercise the `NoneAfter` backward-lookup UTF-8 boundary path.
        let none_after_utf8 = "[^<!--a-->][^<!--\u{4e2d}<aa:>](x)\n\n[ ^<!--a-->]: \
                               /a\n[^<!--a-->]: note A\n[^<!--\u{4e2d}<aa:>]: note B\n";
        let inlines = first_para_inlines(none_after_utf8, Options::gfm());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ShortcutReference,
                destination,
                ..
            } if destination.as_ref() == "/a"
        ));

        // Long chains of adjacent defined footnotes stay O(N) with O(1) stack
        // depth (never recursing across adjacent footnotes).
        let mut fn_defs = BTreeSet::new();
        fn_defs.insert(LabelKey::new("f"));
        let fn_chain = "[^f]".repeat(20_000);
        let lines = vec![TextLine {
            range: TextRange::new(0, fn_chain.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &fn_chain,
            &lines,
            &BTreeMap::new(),
            &fn_defs,
            Options::gfm(),
        );
        assert_eq!(inlines.len(), 20_000);
        assert!(inlines.iter().all(
            |n| matches!(n.kind(), InlineNodeKind::FootnoteReference { label } if label.as_ref() == "f")
        ));

        // Trailing entity after `_https://example.org_&nbsp;` does not prevent
        // stripping the closing emphasis delimiter from the domain.
        let entity_url = "_https://example.org_&nbsp;";
        let inlines = first_para_inlines(entity_url, Options::gfm());
        assert_eq!(inlines.len(), 2);
        let em = at(&inlines, 0);
        assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
        assert!(matches!(
            em.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "\u{00A0}"
        ));

        // XMPP resource characters are restricted to ASCII alnum, `@`, and `.`.
        let xmpp = "xmpp:alice@example.org/chat+work";
        let inlines = first_para_inlines(xmpp, Options::gfm());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "xmpp:alice@example.org/chat"
        ));
        assert_eq!(at(&inlines, 1).range().slice(xmpp), "+work");

        // Long runs of unmatched punctuation coalesce in place in the arena.
        let bangs = "!".repeat(100_000);
        let lines = vec![TextLine {
            range: TextRange::new(0, bangs.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &bangs,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        assert_eq!(inlines.len(), 1);
        assert_eq!(at(&inlines, 0).range(), TextRange::new(0, 100_000));
    }

    #[test]
    fn preserves_extension_delimiters_and_wrappers_around_urls() {
        // Active open extension delimiters (`==`, `++`, `^`, `~`) close around
        // bare URLs both with intervening text and when directly adjacent.
        let hl = "==See https://example.org==";
        let inlines = first_para_inlines(hl, Options::extended());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(n0.kind(), InlineNodeKind::Highlight));
        assert_eq!(n0.child_count(), 2);
        assert_eq!(n0.child(0).unwrap().range().slice(hl), "See ");
        assert!(matches!(
            n0.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        let ins = "++See www.example.org++";
        let inlines = first_para_inlines(ins, Options::extended());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(n0.kind(), InlineNodeKind::Insert));
        assert!(matches!(
            n0.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "http://www.example.org"
        ));

        let sup = "x^at https://example.org^";
        let inlines = first_para_inlines(sup, Options::extended());
        assert_eq!(inlines.len(), 2);
        let n1 = at(&inlines, 1);
        assert!(matches!(n1.kind(), InlineNodeKind::Superscript));
        assert!(matches!(
            n1.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        let direct = "==https://example.org==";
        let inlines = first_para_inlines(direct, Options::extended());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(n0.kind(), InlineNodeKind::Highlight));
        assert_eq!(n0.child_count(), 1);
        assert!(matches!(
            n0.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        // Nested formatting wrapped around URLs closes cleanly.
        let nested_ext = "==_https://example.org_==";
        let inlines = first_para_inlines(nested_ext, Options::extended());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(n0.kind(), InlineNodeKind::Highlight));
        let em = n0.child(0).unwrap();
        assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
        assert!(matches!(
            em.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        // Extension wrappers protect URL interiors directly after `==`, `++`,
        // `^`, and `~`, and preserve closers followed by punctuation or text.
        let hl_semi = "==https://example.org==;";
        let inlines = first_para_inlines(hl_semi, Options::extended());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(at(&inlines, 0).kind(), InlineNodeKind::Highlight));
        assert!(matches!(
            at(&inlines, 0).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));
        assert_eq!(at(&inlines, 1).range().slice(hl_semi), ";");

        let ins_semi = "++https://example.org++;";
        let inlines = first_para_inlines(ins_semi, Options::extended());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(at(&inlines, 0).kind(), InlineNodeKind::Insert));
        assert!(matches!(
            at(&inlines, 0).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        let sup_adj = "x^https://a.b^y";
        let inlines = first_para_inlines(sup_adj, Options::extended());
        assert_eq!(inlines.len(), 3);
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Superscript
        ));
        assert!(matches!(
            at(&inlines, 1).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b"
        ));
        assert_eq!(at(&inlines, 2).range().slice(sup_adj), "y");

        let ext_wrapped_url = "==https://example.org/foo_bar== ++https://example.org/foo_bar++ \
             ^https://example.org/foo_bar^ x^at https://a.b^y x~at https://a.b~y";
        let inlines = first_para_inlines(ext_wrapped_url, Options::extended());
        assert!(matches!(at(&inlines, 0).kind(), InlineNodeKind::Highlight));
        assert!(matches!(
            at(&inlines, 0).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.org/foo_bar"
        ));
        assert!(matches!(at(&inlines, 2).kind(), InlineNodeKind::Insert));
        assert!(matches!(
            at(&inlines, 2).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.org/foo_bar"
        ));
        assert!(matches!(
            at(&inlines, 4).kind(),
            InlineNodeKind::Superscript
        ));
        assert!(matches!(
            at(&inlines, 4).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.org/foo_bar"
        ));
        let sup_node = at(&inlines, 6);
        assert!(matches!(sup_node.kind(), InlineNodeKind::Superscript));
        assert_eq!(
            sup_node.child(0).unwrap().range().slice(ext_wrapped_url),
            "at "
        );
        assert!(matches!(
            sup_node.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b"
        ));
        let sub_node = at(&inlines, 8);
        assert!(matches!(sub_node.kind(), InlineNodeKind::Subscript));
        assert_eq!(
            sub_node.child(0).unwrap().range().slice(ext_wrapped_url),
            "at "
        );
        assert!(matches!(
            sub_node.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b"
        ));
        assert_eq!(at(&inlines, 9).range().slice(ext_wrapped_url), "y");

        // Without an active opener (including openers invalidated by an
        // enclosing emphasis span), trailing `==`, `^2`, and mid-URL `==` stay
        // inside the URL post-emphasis.
        let no_open = "See https://example.org== and ==a== https://example.org== and \
                       https://example.org/?i=x^2 and *a==b* https://example.org/?token=eA==";
        let inlines = first_para_inlines(no_open, Options::extended());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://example.org==",
                "https://example.org==",
                "https://example.org/?i=x^2",
                "https://example.org/?token=eA==",
            ]
        );

        let invalidated_mid_url = "*a==b* https://example.org/?key=x==&type=foo_bar&q=1";
        let inlines = first_para_inlines(invalidated_mid_url, Options::extended());
        assert_eq!(inlines.len(), 3);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Emphasis { .. }
        ));
        assert_eq!(
            at(&inlines, 0)
                .child(0)
                .unwrap()
                .range()
                .slice(invalidated_mid_url),
            "a==b"
        );
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.org/?key=x==&type=foo_bar&q=1"
        ));

        // Because extended autolinks run post-emphasis, unmatched extension
        // openers never suppress interior formatting, and nested wrappers
        // around URLs resolve uniformly.
        let unmatched_before_matched = "==https://a.b/**bold**/text ==ok==";
        let inlines = first_para_inlines(unmatched_before_matched, Options::extended());
        assert!(inlines.iter().any(|n| {
            matches!(n.kind(), InlineNodeKind::Strong { .. })
                && n.child(0).unwrap().range().slice(unmatched_before_matched) == "bold"
        }));
        assert!(inlines.iter().any(|n| {
            matches!(n.kind(), InlineNodeKind::Highlight)
                && n.child(0).unwrap().range().slice(unmatched_before_matched) == "ok"
        }));

        let nested_ext_urls = "==https://a.b/ and ++https://c.d/foo_bar/more++==";
        let inlines = first_para_inlines(nested_ext_urls, Options::extended());
        assert_eq!(inlines.len(), 1);
        let hl_node = at(&inlines, 0);
        assert!(matches!(hl_node.kind(), InlineNodeKind::Highlight));
        assert!(matches!(
            hl_node.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b/"
        ));
        let ins_node = hl_node.child(2).unwrap();
        assert!(matches!(ins_node.kind(), InlineNodeKind::Insert));
        assert!(matches!(
            ins_node.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://c.d/foo_bar/more"
        ));

        let multi_url_hl = "==https://a.b/foo_bar/page and https://c.d==";
        let inlines = first_para_inlines(multi_url_hl, Options::extended());
        assert_eq!(inlines.len(), 1);
        let hl_node = at(&inlines, 0);
        assert!(matches!(hl_node.kind(), InlineNodeKind::Highlight));
        assert_eq!(hl_node.child_count(), 3);
        assert!(matches!(
            hl_node.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://a.b/foo_bar/page"
        ));
        assert_eq!(
            hl_node.child(1).unwrap().range().slice(multi_url_hl),
            " and "
        );
        assert!(matches!(
            hl_node.child(2).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://c.d"
        ));
    }

    #[test]
    fn handles_url_trailing_punctuation_entities_brackets_and_mixed_case_schemes() {
        // Mixed trailing punctuation + `)` and trailing entities before domain
        // validation.
        let mixed = "(_https://example.org_!)";
        let inlines = first_para_inlines(mixed, Options::gfm());
        assert_eq!(inlines.len(), 3);
        assert_eq!(at(&inlines, 0).range().slice(mixed), "(");
        let em = at(&inlines, 1);
        assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
        assert!(matches!(
            em.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));
        assert_eq!(at(&inlines, 2).range().slice(mixed), "!)");

        let mixed_entity = "(_https://example.org_&nbsp;!)";
        let inlines = first_para_inlines(mixed_entity, Options::gfm());
        let em = at(&inlines, 1);
        assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
        assert!(matches!(
            em.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));

        // Standalone trailing `;` strips cleanly so surrounding emphasis
        // closes, while decoded `&amp;` followed by text + `;` does not get
        // misidentified as a trailing entity reference.
        let strong_semi = "**See https://example.org**; and **https://example.org**; 2*3=6";
        let inlines = first_para_inlines(strong_semi, Options::gfm());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Strong { .. }
        ));
        assert!(matches!(
            at(&inlines, 0).child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Strong { .. }
        ));
        assert!(matches!(
            at(&inlines, 2).child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        ));
        assert_eq!(at(&inlines, 3).range().slice(strong_semi), "; 2*3=6");

        let encoded_amp_flag = "https://example.com/?a=1&amp;debug;";
        let inlines = first_para_inlines(encoded_amp_flag, Options::gfm());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.com/?a=1&debug"
        ));
        assert_eq!(at(&inlines, 1).range().slice(encoded_amp_flag), ";");

        // Trailing single and double quotes are excluded from bare URL
        // destinations so quoted URLs and quoted emphasis close cleanly.
        let quoted_url = "He said \"Visit https://example.org\".";
        let inlines = first_para_inlines(quoted_url, Options::gfm());
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        )));
        assert_eq!(inlines.last().unwrap().range().slice(quoted_url), "\".");

        let quoted_em_url = "He said \"*Visit https://example.org*\".";
        let inlines = first_para_inlines(quoted_em_url, Options::gfm());
        assert!(inlines.iter().any(|n| {
            matches!(n.kind(), InlineNodeKind::Emphasis { .. })
                && matches!(
                    n.child(1).unwrap().kind(),
                    InlineNodeKind::Link { destination, .. }
                        if destination.as_ref() == "https://example.org"
                )
        }));
        assert_eq!(inlines.last().unwrap().range().slice(quoted_em_url), "\".");

        let single_quoted_url = "See 'Visit https://example.org'.";
        let inlines = first_para_inlines(single_quoted_url, Options::gfm());
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org"
        )));
        assert_eq!(
            inlines.last().unwrap().range().slice(single_quoted_url),
            "'."
        );

        // Stripping a trailing named entity that decodes to `)` updates
        // bracket balance so balanced parentheses stay inside the URL.
        let rpar_url = "(https://a.b/(foo)&rpar;)";
        let inlines = first_para_inlines(rpar_url, Options::gfm());
        assert_eq!(inlines.len(), 4);
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b/(foo)"
        ));
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == ")"
        ));

        // Decoded entity boundaries allow URLs after NBSP and stop URLs before
        // NBSP followed by emphasis.
        let nbsp_before = "&nbsp;https://a.b/a_b/index";
        let inlines = first_para_inlines(nbsp_before, Options::gfm());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "\u{00A0}"
        ));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b/a_b/index"
        ));

        let nbsp_after = "https://a.b&nbsp;**Important**";
        let inlines = first_para_inlines(nbsp_after, Options::gfm());
        assert_eq!(inlines.len(), 3);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://a.b"
        ));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "\u{00A0}"
        ));
        assert!(matches!(
            at(&inlines, 2).kind(),
            InlineNodeKind::Strong { .. }
        ));
        assert_eq!(
            at(&inlines, 2).child(0).unwrap().range().slice(nbsp_after),
            "Important"
        );

        // Escaped punctuation inside bare URLs stays part of the destination
        // while preserving lossless `Escape` child spans.
        let escaped_url = "https://example.org/docs\\_v2/page";
        let inlines = first_para_inlines(escaped_url, Options::gfm());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(
            n0.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ExtendedAutolink,
                destination,
                ..
            } if destination.as_ref() == "https://example.org/docs_v2/page"
        ));
        assert!(
            n0.children()
                .any(|c| matches!(c.kind(), InlineNodeKind::Escape { ch: '_' }))
        );

        // Unmatched trailing `]` is excluded from bare URLs while balanced
        // brackets inside URL query parameters are preserved.
        let bracketed = "See [help at https://example.org] and [https://example.org/q?a[0]]";
        let inlines = first_para_inlines(bracketed, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["https://example.org"]);

        let balanced_trailing_bracket =
            "See [go https://example.org/q?a[0]] and https://example.org/q?a[0]";
        let inlines = first_para_inlines(balanced_trailing_bracket, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec!["https://example.org/q?a[0]", "https://example.org/q?a[0]"]
        );

        // Mixed-case HTTP/HTTPS/FTP extended autolink schemes match
        // case-insensitively while preserving the original destination and
        // source ranges.
        let mixed_case_urls = "HTTPS://example.org/Path and Http://example.org/a and \
             HTTP\\://example.org/b and ftp://files.example.org/a.zip. and \
             FTP\\://files.example.org/b.zip";
        let inlines = first_para_inlines(mixed_case_urls, Options::gfm());
        let urls: Vec<(String, &str)> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link {
                    kind: LinkKind::ExtendedAutolink,
                    destination,
                    ..
                } => Some((destination.to_string(), n.range().slice(mixed_case_urls))),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                (
                    "HTTPS://example.org/Path".to_owned(),
                    "HTTPS://example.org/Path"
                ),
                ("Http://example.org/a".to_owned(), "Http://example.org/a"),
                ("HTTP://example.org/b".to_owned(), "HTTP\\://example.org/b"),
                (
                    "ftp://files.example.org/a.zip".to_owned(),
                    "ftp://files.example.org/a.zip"
                ),
                (
                    "FTP://files.example.org/b.zip".to_owned(),
                    "FTP\\://files.example.org/b.zip"
                ),
            ]
        );

        // Unicode format characters (U+200B) and empty domain segments before
        // URL paths or balanced brackets (including decoded `&lpar;`) are
        // rejected, while valid entity-encoded hosts before balanced `&lpar;)`
        // are accepted.
        let zwsp_url = "https://a.\u{200B} https://example.org../file https://example.org./file \
                        https://a.b..&lpar;) https://a.b..()";
        let inlines = first_para_inlines(zwsp_url, Options::gfm());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        let decoded_bracket_host =
            "https://a.&eacute;&lpar;) https://a.&eacute;() https://a.&eacute;&#40;) https://a.b..) \
             https://a.b/(x)&rpar;)";
        let inlines = first_para_inlines(decoded_bracket_host, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://a.\u{00e9}()",
                "https://a.\u{00e9}()",
                "https://a.\u{00e9}()",
                "https://a.b",
                "https://a.b/(x)",
            ]
        );

        // Escaped or entity-encoded semicolons/characters do not trigger
        // literal `&name;` query parameter removal.
        let non_literal_semis = "https://example.com/?a=1&debug\\; \
                                 https://example.com/?a=1&debug&#59; \
                                 https://example.com/?a=1&debug&semi; \
                                 https://example.com/?a=1&debu&#103;;";
        let inlines = first_para_inlines(non_literal_semis, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/?a=1&debug",
                "https://example.com/?a=1&debug",
                "https://example.com/?a=1&debug",
                "https://example.com/?a=1&debug",
            ]
        );

        // Angle URI autolinks decode HTML character references per CommonMark
        // 2.5 while keeping backslash escapes literal and preserving ranges.
        let angle_entity = "<https://example.org/?a=1&amp;b=\\*>";
        let inlines = first_para_inlines(angle_entity, Options::commonmark());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(
            n0.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                destination,
                ..
            } if destination.as_ref() == "https://example.org/?a=1&b=\\*"
        ));
        assert!(n0.children().any(|c| matches!(
            c.kind(),
            InlineNodeKind::Entity { decoded }
                if decoded.as_ref() == "&" && c.range().slice(angle_entity) == "&amp;"
        )));
    }

    #[test]
    fn preserves_post_emphasis_autolink_link_code_and_email_precedence() {
        // Extended autolinks run strictly post-emphasis: intraword underscores
        // stay literal per CommonMark 6.2, while `<...>` angle autolinks
        // protect emphasis-flanking punctuation inside URLs.
        let leading_under_and_url =
            "_dev@example.org and https://example.org/foo_bar/index and <https://example.org/_docs_/index>";
        let inlines = first_para_inlines(leading_under_and_url, Options::gfm());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "mailto:_dev@example.org"
        ));
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "https://example.org/foo_bar/index"
        )));
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                destination,
                ..
            } if destination.as_ref() == "https://example.org/_docs_/index"
        )));
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Emphasis { .. }))
        );

        let em_url = "*Visit https://example.org/foo_bar*";
        let inlines = first_para_inlines(em_url, Options::gfm());
        assert_eq!(inlines.len(), 1);
        let em = at(&inlines, 0);
        assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
        assert_eq!(em.child(0).unwrap().range().slice(em_url), "Visit ");
        assert!(matches!(
            em.child(1).unwrap().kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.org/foo_bar"
        ));

        let angle_fragments = "<https://a.test/#:~:text=foo> and <https://b.test/#:~:text=bar>";
        let inlines = first_para_inlines(angle_fragments, Options::gfm());
        let angle_urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link {
                    kind: LinkKind::Autolink,
                    destination,
                    ..
                } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            angle_urls,
            vec!["https://a.test/#:~:text=foo", "https://b.test/#:~:text=bar"]
        );

        // Matched code spans and explicit links/images keep CommonMark
        // precedence over extended URL autolinks.
        let code_bracket = "[ https://a.test/` [` https://b.test/";
        let inlines = first_para_inlines(code_bracket, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["https://a.test/", "https://b.test/"]);
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::CodeSpan { value, .. } if value.as_ref() == " ["
        )));

        let exposed_title = "[ https://a.test/[x](url \"a [b\") https://b.test/ [in](u)";
        let inlines = first_para_inlines(exposed_title, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["https://a.test/", "url", "https://b.test/", "u"]);

        for opts in [Options::gfm(), Options::extended()] {
            let link_strong = "[**https://example.org**](dest)";
            let inlines = first_para_inlines(link_strong, opts);
            assert_eq!(inlines.len(), 1);
            let n0 = at(&inlines, 0);
            assert!(matches!(
                n0.kind(),
                InlineNodeKind::Link { destination, .. } if destination.as_ref() == "dest"
            ));
            let strong = n0.child(0).unwrap();
            assert!(matches!(strong.kind(), InlineNodeKind::Strong { .. }));
            assert_eq!(strong.child_count(), 1);
            assert_eq!(
                strong.child(0).unwrap().range().slice(link_strong),
                "https://example.org"
            );

            let img_strong = "![**https://example.org**](img.png)";
            let inlines = first_para_inlines(img_strong, opts);
            let i0 = at(&inlines, 0);
            assert!(matches!(i0.kind(), InlineNodeKind::Image { .. }));
            assert!(matches!(
                i0.child(0).unwrap().kind(),
                InlineNodeKind::Strong { .. }
            ));
        }

        // Resolved footnote references deactivate enclosing link openers and
        // allow preceding shortcut reference links/images to resolve.
        let nested_fn = "[outer [^1]](/other) and [Wow![^1]](/other)\n\n[^1]: note\n";
        let inlines = first_para_inlines(nested_fn, Options::gfm());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );
        let fn_count = inlines
            .iter()
            .filter(|n| matches!(n.kind(), InlineNodeKind::FootnoteReference { .. }))
            .count();
        assert_eq!(fn_count, 2);

        let shortcut_then_fn =
            "[ref][^1] and ![img][^1]\n\n[ref]: /ref\n[img]: /img.png\n[^1]: note\n";
        let inlines = first_para_inlines(shortcut_then_fn, Options::gfm());
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link {
                kind: LinkKind::ShortcutReference,
                destination,
                ..
            } if destination.as_ref() == "/ref"
        ));
        assert!(matches!(
            at(&inlines, 1).kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "1"
        ));
        assert!(matches!(
            at(&inlines, 3).kind(),
            InlineNodeKind::Image {
                kind: LinkKind::ShortcutReference,
                destination,
                ..
            } if destination.as_ref() == "/img.png"
        ));
        assert!(matches!(
            at(&inlines, 4).kind(),
            InlineNodeKind::FootnoteReference { label } if label.as_ref() == "1"
        ));

        // Emphasized and nested-formatted emails resolve cleanly post-emphasis.
        let nested_email = "__++dev@example.org++__";
        let inlines = first_para_inlines(nested_email, Options::extended());
        assert_eq!(inlines.len(), 1);
        let s = at(&inlines, 0);
        assert!(matches!(s.kind(), InlineNodeKind::Strong { .. }));
        let ins = s.child(0).unwrap();
        assert!(matches!(ins.kind(), InlineNodeKind::Insert));
        assert!(matches!(
            ins.child(0).unwrap().kind(),
            InlineNodeKind::Link { destination, .. }
                if destination.as_ref() == "mailto:dev@example.org"
        ));

        for (src, punct) in [
            ("_first_last@example.org_;", ";"),
            ("_first_last@example.org_.", "."),
        ] {
            let inlines = first_para_inlines(src, Options::gfm());
            assert_eq!(inlines.len(), 2);
            let em = at(&inlines, 0);
            assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
            assert!(matches!(
                em.child(0).unwrap().kind(),
                InlineNodeKind::Link { destination, .. }
                    if destination.as_ref() == "mailto:first_last@example.org"
            ));
            assert_eq!(at(&inlines, 1).range().slice(src), punct);
        }
    }

    #[test]
    fn validates_email_entities_combining_marks_double_at_partial_underscores_and_math_ws() {
        // Entity-encoded characters continuing an email domain are checked in
        // their decoded form before accepting or rejecting the match.
        let encoded_tld = "alice@host.co&#109;";
        let inlines = first_para_inlines(encoded_tld, Options::gfm());
        assert_eq!(inlines.len(), 1);
        let n0 = at(&inlines, 0);
        assert!(matches!(
            n0.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "mailto:alice@host.com"
        ));
        assert!(n0.children().any(|c| matches!(
            c.kind(),
            InlineNodeKind::Entity { decoded } if decoded.as_ref() == "m"
        )));

        let encoded_idn = "alice@ex.caf&eacute;.example alice@shop.cafe&#x301;.example \
                           mailto:alice@shop.cafe&#x301;.example alice@shop.cafe\u{301}.example \
                           mailto:alice@shop.cafe\u{301}.example \
                           xmpp:alice@shop.cafe\u{301}.example";
        let inlines = first_para_inlines(encoded_idn, Options::gfm());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        let zwsp_email = "alice@example.org\u{200B}";
        let inlines = first_para_inlines(zwsp_email, Options::gfm());
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "mailto:alice@example.org"
        ));
        assert_eq!(at(&inlines, 1).range().slice(zwsp_email), "\u{200B}");

        // Truncated email candidates followed by a second `@` are rejected for
        // bare emails, `mailto:`, and `xmpp:`.
        let double_at = "alice@example.org@host alice@example.org.@host \
                         mailto:alice@example.org@host xmpp:alice@example.org@host";
        let inlines = first_para_inlines(double_at, Options::gfm());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        // Bare email autolinks do not restart after an intraword underscore
        // when the email's real local-part start failed the boundary check.
        let partial_emails = "alice@example.com,sales_team@example.org o'brien_smith@example.org";
        let inlines = first_para_inlines(partial_emails, Options::gfm());
        let urls: Vec<String> = inlines
            .iter()
            .filter_map(|n| match n.kind() {
                InlineNodeKind::Link { destination, .. } => Some(destination.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["mailto:alice@example.com"]);

        // An email whose local part contains `_www.` (including when starting
        // with a malformed `www.` prefix) is skipped during URL protection so
        // emphasis immediately after the email stays intact.
        for (src, expected_dest) in [
            (
                "dev_www.example@example.org:*now*",
                "mailto:dev_www.example@example.org",
            ),
            (
                "www.bad_www.example@example.org:*now*",
                "mailto:www.bad_www.example@example.org",
            ),
        ] {
            let inlines = first_para_inlines(src, Options::gfm());
            assert_eq!(inlines.len(), 3);
            assert!(matches!(
                at(&inlines, 0).kind(),
                InlineNodeKind::Link { destination, .. } if destination.as_ref() == expected_dest
            ));
            assert_eq!(at(&inlines, 1).range().slice(src), ":");
            let em = at(&inlines, 2);
            assert!(matches!(em.kind(), InlineNodeKind::Emphasis { .. }));
            assert_eq!(em.child(0).unwrap().range().slice(src), "now");
        }

        // Unicode whitespace (such as U+00A0 NBSP) obeys the same inline math
        // delimiter restrictions as ASCII space.
        let nbsp_math = "Price $\u{00A0}5 to US$ and $x\u{00A0}$";
        let inlines = first_para_inlines(nbsp_math, Options::extended());
        assert!(
            !inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::InlineMath { .. }))
        );
    }

    #[test]
    fn scales_linearly_on_repeated_autolinks_alternating_limits_and_unmatched_brackets() {
        // Many entity-rich URLs in a single multi-item run assemble in linear
        // time with decoded destinations.
        let entity_urls = "https://a.test/?a=1&amp;b=2 ".repeat(4000);
        let lines = vec![TextLine {
            range: TextRange::new(0, entity_urls.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &entity_urls,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        let link_count = inlines
            .iter()
            .filter(|n| {
                matches!(
                    n.kind(),
                    InlineNodeKind::Link { destination, .. }
                        if destination.as_ref() == "https://a.test/?a=1&b=2"
                )
            })
            .count();
        assert_eq!(link_count, 4000);

        // Malformed repeated domains followed by a trailing decoded named
        // entity validate in strictly linear time without rescanning.
        let malformed_entity = format!("{}www.foo.&eacute;", "www._".repeat(8000));
        let lines = vec![TextLine {
            range: TextRange::new(0, malformed_entity.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &malformed_entity,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        assert!(inlines.iter().any(|n| matches!(
            n.kind(),
            InlineNodeKind::Link { destination, .. } if destination.as_ref() == "http://www.foo"
        )));

        // Adjacent emails separated by delimiters parse in linear time.
        let adjacent_emails = "a@b.c*".repeat(8000);
        let lines = vec![TextLine {
            range: TextRange::new(0, adjacent_emails.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &adjacent_emails,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        assert!(
            inlines
                .iter()
                .any(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        );

        // Adjacent formatted URLs without whitespace parse in linear time
        // without quadratic bracket recounting.
        let adjacent_hl_urls = "(==https://a.b==)".repeat(8000);
        let lines = vec![TextLine {
            range: TextRange::new(0, adjacent_hl_urls.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &adjacent_hl_urls,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        let hl_count = inlines
            .iter()
            .filter(|n| matches!(n.kind(), InlineNodeKind::Highlight))
            .count();
        assert_eq!(hl_count, 8000);

        // Alternating unbounded and extension-bounded malformed URLs inside a
        // single word preserve cached unbounded word bounds without quadratic
        // rescanning.
        let alternating_limits = "(https://localhost==https://localhost==)".repeat(8000);
        let lines = vec![TextLine {
            range: TextRange::new(0, alternating_limits.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &alternating_limits,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        let hl_count = inlines
            .iter()
            .filter(|n| matches!(n.kind(), InlineNodeKind::Highlight))
            .count();
        assert_eq!(hl_count, 8000);

        // Repeated entity-encoded ampersand URLs with trailing `;` check
        // non-literal ampersands in O(1) without O(N log N) binary searches.
        let amp_debug_urls = "https://a.test/?a=1&amp;debug; ".repeat(8000);
        let lines = vec![TextLine {
            range: TextRange::new(0, amp_debug_urls.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &amp_debug_urls,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        let amp_debug_count = inlines
            .iter()
            .filter(|n| {
                matches!(
                    n.kind(),
                    InlineNodeKind::Link { destination, .. }
                        if destination.as_ref() == "https://a.test/?a=1&debug"
                )
            })
            .count();
        assert_eq!(amp_debug_count, 8000);

        // Repeated bounded entity-rich URLs use O(1) per-delimiter entity
        // cursors without per-URL binary searches.
        let bounded_entity_urls = "(==https://a.b/&amp;z==)".repeat(8000);
        let lines = vec![TextLine {
            range: TextRange::new(0, bounded_entity_urls.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &bounded_entity_urls,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        let bounded_hl_count = inlines
            .iter()
            .filter(|n| matches!(n.kind(), InlineNodeKind::Highlight))
            .count();
        assert_eq!(bounded_hl_count, 8000);

        // Alternating between two nested extension bounds with a long trailing
        // punctuation suffix stays linear via per-slot bound caching.
        let nested_bounds = format!("^{}{}^", "(www.==www.==)".repeat(4000), "!".repeat(48_000));
        let lines = vec![TextLine {
            range: TextRange::new(0, nested_bounds.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &nested_bounds,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        assert_eq!(inlines.len(), 1);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::Superscript
        ));

        // Repeated nested `(www.` candidates followed by `)` resolve trailing
        // paren stops in O(1) per candidate via direct balance indexing.
        let nested_www_parens = format!("{}{}", "(www.".repeat(20_000), ")".repeat(20_000));
        let lines = vec![TextLine {
            range: TextRange::new(0, nested_www_parens.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &nested_www_parens,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::gfm(),
        );
        assert_eq!(inlines.len(), 1);
        assert_eq!(
            at(&inlines, 0).range(),
            TextRange::new(0, nested_www_parens.len())
        );

        // Long runs of unmatched `[`, `![`, `[]`, and `[` after code spans
        // containing `]` evict/unpin openers and coalesce directly in the
        // arena without unbounded allocation.
        for open_brackets in [
            "[".repeat(100_000),
            format!("{}]", "[".repeat(100_000)),
            format!("{}]", "![".repeat(50_000)),
            "[]".repeat(50_000),
        ] {
            let lines = vec![TextLine {
                range: TextRange::new(0, open_brackets.len()),
                synthesized_spaces: 0,
            }];
            let inlines = parse_inlines(
                &open_brackets,
                &lines,
                &BTreeMap::new(),
                &BTreeSet::new(),
                Options::extended(),
            );
            assert_eq!(inlines.len(), 1);
            assert_eq!(
                at(&inlines, 0).range(),
                TextRange::new(0, open_brackets.len())
            );
        }

        let code_closes = format!("`{}`{}]", "]".repeat(100_000), "[".repeat(100_000));
        let lines = vec![TextLine {
            range: TextRange::new(0, code_closes.len()),
            synthesized_spaces: 0,
        }];
        let inlines = parse_inlines(
            &code_closes,
            &lines,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Options::extended(),
        );
        assert_eq!(inlines.len(), 2);
        assert!(matches!(
            at(&inlines, 0).kind(),
            InlineNodeKind::CodeSpan { .. }
        ));
        assert!(matches!(at(&inlines, 1).kind(), InlineNodeKind::Text));
    }

    #[test]
    fn multiline_container_links_and_table_autolinks_preserve_exact_bracket_spans() {
        let quoted = "> [hello\n> ](https://example.com)\n\n> [\n> ](https://empty.test)\n";
        let tree = DocumentTree::from_str(quoted, Options::extended());
        assert_eq!(tree.block_count(), 2);
        for (idx, expected_label) in [(0, "hello\n> "), (1, "\n> ")] {
            let inlines = tree
                .root()
                .child(idx)
                .unwrap()
                .child(0)
                .unwrap()
                .inlines()
                .unwrap();
            let label = at(&inlines, 0).link_label_range().expect("label range");
            assert_eq!(label.slice(quoted), expected_label);
            assert_eq!(quoted.as_bytes()[label.start() - 1], b'[');
            assert_eq!(quoted.as_bytes()[label.end()], b']');
        }

        let full_ref = "> [label\n> ][ref\n> ]\n\n[ref]: https://ref.test\n";
        let tree = DocumentTree::from_str(full_ref, Options::extended());
        let inlines = tree
            .root()
            .child(0)
            .unwrap()
            .child(0)
            .unwrap()
            .inlines()
            .unwrap();
        let link = at(&inlines, 0);
        let label = link.link_label_range().expect("label range");
        let rlabel = link.link_ref_label_range().expect("ref label range");
        assert_eq!(label.slice(full_ref), "label\n> ");
        assert_eq!(rlabel.slice(full_ref), "ref\n> ");
        assert_eq!(full_ref.as_bytes()[rlabel.start() - 1], b'[');
        assert_eq!(full_ref.as_bytes()[rlabel.end()], b']');

        let table = "| <https://a.test/\\|b> |\n| --- |\n";
        let tree = DocumentTree::from_str(table, Options::extended());
        let cell = tree
            .root()
            .child(0)
            .unwrap()
            .table_header()
            .unwrap()
            .table_cell_inlines(0)
            .unwrap();
        let label = at(&cell, 0)
            .link_label_range()
            .expect("autolink label range");
        assert_eq!(label.slice(table), "https://a.test/\\|b");
        assert_eq!(table.as_bytes()[label.start() - 1], b'<');
        assert_eq!(table.as_bytes()[label.end()], b'>');
    }
}
