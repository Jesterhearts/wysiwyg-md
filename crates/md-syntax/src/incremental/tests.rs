use std::borrow::Cow;
use std::cell::Cell;
use std::sync::Arc;

use super::BlankKind;
use super::Chunk;
use super::IncrementalParser;
use crate::ast::BlockKind;
use crate::ast::InlineKind;
use crate::options::Options;
use crate::source::TextSource;
use crate::span::TextEdit;
use crate::span::TextRange;
use crate::tree::parse;

/// `TextSource` wrapper that records total bytes accessed so tests can
/// prove incremental edits and windowed queries do not flatten the whole
/// document.
struct CountingSource<'a> {
    text: &'a str,
    sliced_bytes: Cell<usize>,
    min_start: Cell<usize>,
    max_end: Cell<usize>,
}

impl<'a> CountingSource<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            sliced_bytes: Cell::new(0),
            min_start: Cell::new(usize::MAX),
            max_end: Cell::new(0),
        }
    }

    fn reset(&self) {
        self.sliced_bytes.set(0);
        self.min_start.set(usize::MAX);
        self.max_end.set(0);
    }

    fn sliced(&self) -> usize {
        self.sliced_bytes.get()
    }

    fn inspected_span(&self) -> Option<TextRange> {
        let lo = self.min_start.get();
        if lo == usize::MAX {
            None
        } else {
            Some(TextRange::new(lo, self.max_end.get()))
        }
    }
}

impl TextSource for CountingSource<'_> {
    fn byte_len(&self) -> usize {
        self.text.len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        let byte = self.text.as_bytes().get(offset).copied()?;
        self.sliced_bytes.set(self.sliced_bytes.get() + 1);
        self.min_start.set(self.min_start.get().min(offset));
        self.max_end.set(self.max_end.get().max(offset + 1));
        Some(byte)
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        self.sliced_bytes.set(self.sliced_bytes.get() + range.len());
        if !range.is_empty() {
            self.min_start.set(self.min_start.get().min(range.start()));
            self.max_end.set(self.max_end.get().max(range.end()));
        }
        Cow::Borrowed(range.slice(self.text))
    }
}

fn apply_string_edit(
    doc: &mut String,
    parser: &mut IncrementalParser,
    old_range: std::ops::Range<usize>,
    replacement: &str,
) -> super::EditSummary {
    let edit = TextEdit::new(old_range.clone(), replacement.len());
    doc.replace_range(old_range, replacement);
    let summary = parser.apply_edit(edit, doc.as_str());
    parser.chunks.assert_invariants();
    assert_eq!(
        parser.tree(doc.as_str()),
        parse(doc.as_str(), parser.options()),
        "incremental tree diverged from full parse for:\n{doc:?}"
    );
    summary
}

fn assert_chunk_invariants(
    parser: &IncrementalParser,
    doc: &str,
    context: &str,
) {
    parser.chunks.assert_invariants();
    assert_eq!(parser.doc_len(), doc.len(), "{context}");
    assert_eq!(parser.chunks.summary().byte_len, doc.len(), "{context}");
    let mut offset = 0usize;
    for (i, prefix, chunk) in parser.chunks.iter_range(0..parser.chunks.len()) {
        assert_eq!(prefix.byte_len, offset, "{context} chunk {i}");
        let len = chunk.byte_len();
        assert!(len > 0, "{context} chunk {i} zero len");
        let end = offset + len;
        assert!(
            doc.is_char_boundary(offset) && doc.is_char_boundary(end),
            "{context} chunk {i} not on UTF-8 boundary"
        );
        if offset > 0 {
            assert!(
                !(doc.as_bytes()[offset - 1] == b'\r' && doc.as_bytes()[offset] == b'\n'),
                "{context} chunk {i} at {offset} splits CRLF in {doc:?}"
            );
        }
        let text = &doc[offset..end];
        match chunk {
            Chunk::Block(b) => {
                assert!(b.green.source_len <= b.byte_len, "{context} chunk {i}");
                assert_eq!(
                    b.starts_with_lf,
                    text.as_bytes()[0] == b'\n',
                    "{context} chunk {i}"
                );
                assert_eq!(
                    b.ended_with_lf,
                    text.as_bytes()[len - 1] == b'\n',
                    "{context} chunk {i}"
                );
                assert_eq!(
                    b.ended_with_cr,
                    text.as_bytes()[len - 1] == b'\r',
                    "{context} chunk {i}"
                );
            }
            Chunk::ListItem(it) => {
                assert!(it.green.source_len <= it.byte_len, "{context} chunk {i}");
                assert_eq!(
                    it.starts_with_lf,
                    text.as_bytes()[0] == b'\n',
                    "{context} chunk {i}"
                );
                assert_eq!(
                    it.ended_with_lf,
                    text.as_bytes()[len - 1] == b'\n',
                    "{context} chunk {i}"
                );
                assert_eq!(
                    it.ended_with_cr,
                    text.as_bytes()[len - 1] == b'\r',
                    "{context} chunk {i}"
                );
            }
            Chunk::Blank(b) => match b.kind {
                BlankKind::Spaces => {
                    assert!(
                        text.bytes().all(|c| matches!(c, b' ' | b'\t')),
                        "{context} chunk {i} non-space in Spaces: {text:?}"
                    );
                    assert!(
                        !chunk.ended_cleanly_at_root_after(prefix),
                        "{context} chunk {i}"
                    );
                }
                BlankKind::Newlines => {
                    assert!(
                        text.bytes().all(|c| c == b'\n'),
                        "{context} chunk {i} non-lf in Newlines: {text:?}"
                    );
                }
                BlankKind::CarriageReturns => {
                    assert!(
                        text.bytes().all(|c| c == b'\r'),
                        "{context} chunk {i} non-cr in CarriageReturns: {text:?}"
                    );
                }
                BlankKind::Crlf => {
                    assert_eq!(len % 2, 0, "{context} chunk {i}");
                    assert!(
                        text.as_bytes()
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .all(|p| p == b"\r\n"),
                        "{context} chunk {i} non-crlf in Crlf: {text:?}"
                    );
                }
            },
        }
        offset = end;
    }
    assert_eq!(offset, doc.len(), "{context}");
    let mut expected_link_winners: std::collections::BTreeMap<
        crate::text::LabelKey,
        super::DefWinner,
    > = std::collections::BTreeMap::new();
    let mut expected_fn_winners: std::collections::BTreeMap<
        crate::text::LabelKey,
        super::DefWinner,
    > = std::collections::BTreeMap::new();
    let mut expected_fn_set: std::collections::BTreeSet<crate::text::LabelKey> =
        std::collections::BTreeSet::new();
    let mut prev_order_key = 0u128;
    for (_, _, chunk) in parser.chunks.iter_range(0..parser.chunks.len()) {
        if chunk.is_structural() {
            let has_defs = chunk.has_any_defs();
            let order_key = chunk.def_order_key();
            if !has_defs {
                assert_eq!(order_key, 0, "{context} non-def chunk order key");
            } else {
                assert!(
                    order_key > prev_order_key && order_key < u128::MAX,
                    "{context} order key {order_key} not strictly increasing after \
                     {prev_order_key}",
                );
                prev_order_key = order_key;
                for (key, _) in chunk.link_defs() {
                    expected_link_winners
                        .entry(key.clone())
                        .and_modify(|w| w.count += 1)
                        .or_insert(super::DefWinner {
                            order_key,
                            count: 1,
                        });
                }
                for key in chunk.footnote_defs() {
                    if expected_fn_set.insert(key.clone()) {
                        expected_fn_winners.insert(
                            key.clone(),
                            super::DefWinner {
                                order_key,
                                count: 1,
                            },
                        );
                    } else if let Some(w) = expected_fn_winners.get_mut(key) {
                        w.count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(
        parser.resolved_link_def_winners, expected_link_winners,
        "{context} link winner metadata diverged"
    );
    assert_eq!(
        parser.footnote_def_winners, expected_fn_winners,
        "{context} footnote winner metadata diverged"
    );
    assert!(
        super::exact_label_set_equal(&parser.resolved_footnote_defs, &expected_fn_set),
        "{context} resolved_footnote_defs spelling or membership diverged"
    );
}

#[test]
fn local_edit_reuses_prefix_and_suffix_blocks_and_slices_locally() {
    let mut doc = String::new();
    for i in 0..200 {
        doc.push_str(&format!("Paragraph number {i} with **bold** text.\n\n"));
    }
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.block_count(), 200);

    let target = "number 100";
    let pos = doc.find(target).unwrap();
    let edit = TextEdit::new(pos..pos + target.len(), "edited 100".len());
    doc.replace_range(pos..pos + target.len(), "edited 100");

    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(edit, &counting);
    assert_eq!(summary.reused_prefix_blocks, 100);
    assert_eq!(summary.reused_suffix_blocks, 99);
    assert!(!summary.defs_changed);
    assert!(
        counting.sliced() < 100,
        "expected local slice < 100 bytes, sliced {}",
        counting.sliced()
    );

    counting.reset();
    let query = TextRange::new(pos, pos + 15);
    let window1 = parser.tree_in_range(&counting, query);
    assert_eq!(window1.blocks.len(), 1);
    assert!(counting.sliced() < 100);

    counting.reset();
    let window2 = parser.tree_in_range(&counting, query);
    assert_eq!(window1, window2);
    assert_eq!(counting.sliced(), 0);

    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn handles_merges_splits_setext_fences_lists_frontmatter_and_defs() {
    let mut doc = String::from(
        "+++\ntitle = \"demo\"\n+++\n\n# Heading\n\nPara 1 with [ref] and [^1].\n\n- item \
         1\n\nPara 2\n\n[ref]: /first\n\n[^1]: note one\n",
    );
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let p = doc.find(" and [^1]").unwrap();
    let s = apply_string_edit(&mut doc, &mut parser, p..p + 1, "\n\n");
    assert!(!s.defs_changed);

    let p2 = doc.find("Para 2").unwrap() + "Para 2".len();
    apply_string_edit(&mut doc, &mut parser, p2..p2, "\n===");

    let item_end = doc.find("- item 1\n\n").unwrap() + "- item 1\n".len();
    apply_string_edit(&mut doc, &mut parser, item_end..item_end + 1, "");

    let r_pos = doc.find("/first").unwrap();
    let s = apply_string_edit(&mut doc, &mut parser, r_pos..r_pos + 6, "/second");
    assert!(s.defs_changed);

    let h_pos = doc.find("# Heading").unwrap();
    apply_string_edit(&mut doc, &mut parser, h_pos..h_pos, "```rust\n");
    let after_h = doc.find("# Heading").unwrap() + "# Heading".len();
    apply_string_edit(&mut doc, &mut parser, after_h..after_h, "\n```");

    let close_fm = doc.find("\n+++\n").unwrap() + 1;
    apply_string_edit(&mut doc, &mut parser, close_fm..close_fm + 3, "++");
    apply_string_edit(&mut doc, &mut parser, close_fm..close_fm + 2, "+++");

    let len = doc.len();
    apply_string_edit(&mut doc, &mut parser, 0..len, "");
    assert_eq!(parser.block_count(), 0);
    apply_string_edit(&mut doc, &mut parser, 0..0, "Fresh *doc*\n");
}

#[test]
fn unclosed_frontmatter_at_line_zero_closes_on_distant_edit() {
    let mut doc = String::from("---\ntitle: hi\n\nPara 1\n\nPara 2\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let end = doc.len();
    apply_string_edit(&mut doc, &mut parser, end..end, "\n---\n");

    let mut doc2 = String::from("---\n\ntitle: hi\n---\n");
    let mut parser2 = IncrementalParser::new(doc2.as_str(), Options::extended());
    assert_eq!(parser2.tree(&doc2), parse(&doc2, Options::extended()));
    apply_string_edit(&mut doc2, &mut parser2, 4..5, "");
}

#[test]
fn tree_in_range_matches_filtered_full_parse_and_handles_empty_ranges() {
    let doc = "# One\n\nTwo *em*\n\nThree [a]\n\n[a]: /url\n";
    let parser = IncrementalParser::new(doc, Options::extended());
    let full = parse(doc, Options::extended());

    for start in 0..=doc.len() {
        for end in start..=doc.len() {
            let q = TextRange::new(start, end);
            let windowed = parser.tree_in_range(doc, q);
            let expected_blocks: Vec<_> = full
                .blocks
                .iter()
                .filter(|b| b.range.overlaps(q))
                .cloned()
                .collect();
            assert_eq!(windowed.blocks, expected_blocks, "range {start}..{end}");
            assert_eq!(windowed.link_defs, full.link_defs);
            assert_eq!(windowed.footnote_defs, full.footnote_defs);
        }
    }
}

#[test]
fn deleting_tail_leaving_spaces_and_cr_lf_resynchronizes_cleanly() {
    let mut doc = String::from("# H1\r\n\r\n   x");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let x_pos = doc.find('x').unwrap();
    apply_string_edit(&mut doc, &mut parser, x_pos..x_pos + 1, "");

    let end = doc.len();
    apply_string_edit(&mut doc, &mut parser, end..end, "y\r\n");

    let mut doc2 = String::from("a\n\n---\nb: 1\n---\n");
    let mut parser2 = IncrementalParser::new(doc2.as_str(), Options::extended());
    apply_string_edit(&mut doc2, &mut parser2, 0..2, "");
    apply_string_edit(&mut doc2, &mut parser2, 0..1, "");
}

#[test]
fn duplicate_link_def_fallback_updates_inlines_when_first_removed() {
    let mut doc = String::from("[a]\n\n[a]: /first\n\n[a]: /second\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let first_pos = doc.find("[a]: /first").unwrap();
    let s = apply_string_edit(&mut doc, &mut parser, first_pos..first_pos + 11, "");
    assert!(s.defs_changed);

    let end = doc.len();
    apply_string_edit(&mut doc, &mut parser, end..end, "\n[a]: /third\n");
    let third_pos = doc.find("/third").unwrap();
    let s2 = apply_string_edit(&mut doc, &mut parser, third_pos..third_pos + 6, "/fourth");
    assert!(!s2.defs_changed);
}

#[test]
fn checks_old_root_state_before_reusing_suffix_after_link_def() {
    let mut doc = String::from("[a]: /url\n2. two\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
    apply_string_edit(&mut doc, &mut parser, 9..9, "\n");
    assert!(matches!(
        parser.tree(&doc).blocks[1].kind,
        BlockKind::List { .. }
    ));
}

#[test]
fn same_line_sibling_footnotes_query_and_edit_without_duplication() {
    let mut doc = String::from("[^a]: [^b]: two\n\n# Title\n\nPara\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let full = parse(&doc, Options::extended());
    assert_eq!(parser.block_count(), 4);
    for (i, b) in full.blocks.iter().enumerate() {
        assert_eq!(parser.block_range(i), Some(b.range));
    }
    assert_eq!(parser.block_range(4), None);

    for start in 0..=doc.len() {
        for end in start..=doc.len() {
            let q = TextRange::new(start, end);
            let expected: Vec<_> = full
                .blocks
                .iter()
                .filter(|b| b.range.overlaps(q))
                .cloned()
                .collect();
            assert_eq!(
                parser.tree_in_range(&doc, q).blocks,
                expected,
                "range {start}..{end}"
            );
        }
    }

    let pos = doc.find("two").unwrap();
    let summary = apply_string_edit(&mut doc, &mut parser, pos..pos + 3, "three");
    assert_eq!(summary.reused_suffix_blocks, 1);
    assert_eq!(parser.block_count(), 4);
}

#[test]
fn resynchronizes_at_periodic_clean_boundaries_without_scanning_whole_doc() {
    let mut doc = "a\n> quote\n# title\n".repeat(1000);
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.block_count(), 3000);

    let edit = TextEdit::new(0..1, 1);
    doc.replace_range(0..1, "b");
    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(edit, &counting);

    assert_eq!(summary.reused_prefix_blocks, 0);
    assert_eq!(summary.reused_suffix_blocks, 2997);
    assert_eq!(summary.reparsed_range, TextRange::new(0, 18));
    assert_eq!(counting.sliced(), 18);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn preserves_shared_link_arc_across_whitespace_only_definition_edits() {
    let big_url = format!("https://example.org/{}", "x".repeat(4096));
    let mut doc = format!("[a]\n\n[a]\n\n[a]: {big_url}\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    let first_range = parser.block_range(0).unwrap();
    let t0 = parser.tree_in_range(&doc, first_range);
    let BlockKind::Paragraph { inlines, .. } = &t0.blocks[0].kind else {
        panic!("expected paragraph");
    };
    let InlineKind::Link {
        destination: dest0, ..
    } = &inlines[0].kind
    else {
        panic!("expected link");
    };

    let colon_space = doc.find(": https").unwrap() + 1;
    let summary = apply_string_edit(&mut doc, &mut parser, colon_space..colon_space, "   ");
    assert!(!summary.defs_changed);

    let second_range = parser.block_range(1).unwrap();
    let t1 = parser.tree_in_range(&doc, second_range);
    let BlockKind::Paragraph { inlines, .. } = &t1.blocks[0].kind else {
        panic!("expected paragraph");
    };
    let InlineKind::Link {
        destination: dest1, ..
    } = &inlines[0].kind
    else {
        panic!("expected link");
    };
    assert!(Arc::ptr_eq(dest0, dest1));
    assert!(Arc::ptr_eq(
        dest0,
        &t1.link_defs[&crate::LabelKey::new("a")].destination
    ));
}

#[test]
fn byte_bounded_expansion_does_not_slice_large_unchanged_suffix() {
    let large_para = "word ".repeat(60_000);
    let mut doc = format!("# h\n# h2\n# h3\n\n{large_para}\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    assert_eq!(parser.block_count(), 4);

    let edit = TextEdit::new(0..3, 5);
    doc.replace_range(0..3, "<div>");
    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(edit, &counting);

    assert_eq!(summary.replaced_range, TextRange::new(0, 17));
    assert_eq!(summary.reparsed_range, TextRange::new(0, 17));
    assert_eq!(summary.reused_suffix_blocks, 1);
    assert!(
        counting.sliced() < 128,
        "expected byte-bounded slice < 128 bytes, sliced {}",
        counting.sliced()
    );
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn boundary_aligned_edits_preserve_clean_neighboring_chunks_and_cache() {
    let large_para = "word ".repeat(60_000);
    let mut doc = format!("# a\n{large_para}\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let para_range = parser.block_range(1).unwrap();
    let _ = parser.tree_in_range(&doc, para_range);

    let edit = TextEdit::new(0..4, 4);
    doc.replace_range(0..4, "# b\n");
    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(edit, &counting);
    assert_eq!(summary.replaced_range, TextRange::new(0, 4));
    assert_eq!(summary.reused_suffix_blocks, 1);
    assert_eq!(counting.sliced(), 4);

    counting.reset();
    let _ = parser.tree_in_range(&counting, para_range);
    assert_eq!(counting.sliced(), 0);

    let mut doc2 = format!("{large_para}\n\n# a\n");
    let mut parser2 = IncrementalParser::new(doc2.as_str(), Options::extended());
    let h_start = doc2.find("# a").unwrap();
    let edit2 = TextEdit::new(h_start..h_start + 1, 2);
    doc2.replace_range(h_start..h_start + 1, "##");
    let counting2 = CountingSource::new(&doc2);
    let summary2 = parser2.apply_edit(edit2, &counting2);
    assert_eq!(summary2.reused_prefix_blocks, 1);
    assert!(counting2.sliced() < 16);
    assert_eq!(parser2.tree(&doc2), parse(&doc2, Options::extended()));

    let mut doc3 = format!("{large_para}\n\n# mid\n\n{large_para}\n");
    let mut parser3 = IncrementalParser::new(doc3.as_str(), Options::extended());
    let mid_start = doc3.find("# mid\n\n").unwrap();
    let edit3 = TextEdit::new(mid_start..mid_start + 7, 0);
    doc3.replace_range(mid_start..mid_start + 7, "");
    let counting3 = CountingSource::new(&doc3);
    let summary3 = parser3.apply_edit(edit3, &counting3);
    assert_eq!(summary3.reused_prefix_blocks, 1);
    assert_eq!(summary3.reused_suffix_blocks, 1);
    assert_eq!(counting3.sliced(), 0);
    assert_eq!(parser3.tree(&doc3), parse(&doc3, Options::extended()));
}

#[test]
fn releases_stale_inline_caches_immediately_when_definitions_change() {
    let mut doc = format!(
        "[a]\n\n[a]\n\n[a]: https://example.org/{}\n",
        "0".repeat(1024)
    );
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    let r0 = parser.block_range(0).unwrap();
    let weak_old_dest = {
        let t0 = parser.tree_in_range(&doc, r0);
        let BlockKind::Paragraph { inlines, .. } = &t0.blocks[0].kind else {
            panic!("expected paragraph");
        };
        let InlineKind::Link { destination, .. } = &inlines[0].kind else {
            panic!("expected link");
        };
        Arc::downgrade(destination)
    };
    assert!(weak_old_dest.upgrade().is_some());

    let zero_pos = doc.find("0000").unwrap();
    let edit = TextEdit::new(zero_pos..zero_pos + 1, 1);
    doc.replace_range(zero_pos..zero_pos + 1, "1");
    let summary = parser.apply_edit(edit, doc.as_str());
    assert!(summary.defs_changed);
    assert!(weak_old_dest.upgrade().is_none());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn caches_absolute_link_defs_and_compacts_weak_handles_on_shrink() {
    let mut doc = String::new();
    for i in 0..200 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    doc.push_str("Tail paragraph\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    let t1 = parser.tree_in_range(&doc, TextRange::new(0, 1));
    let t2 = parser.tree_in_range(&doc, TextRange::new(0, 1));
    assert!(Arc::ptr_eq(&t1.link_defs, &t2.link_defs));

    let tail = doc.find("Tail").unwrap();
    let edit = TextEdit::new(tail..tail + 4, 5);
    doc.replace_range(tail..tail + 4, "Final");
    let summary = parser.apply_edit(edit, doc.as_str());
    assert!(!summary.defs_changed);
    let t3 = parser.tree_in_range(&doc, TextRange::new(0, 1));
    assert!(Arc::ptr_eq(&t1.link_defs, &t3.link_defs));

    let mut big = String::new();
    for i in 0..500 {
        big.push_str(&format!("# Heading {i}\n\n"));
    }
    let mut big_parser = IncrementalParser::new(big.as_str(), Options::extended());
    let _ = big_parser.tree(&big);
    assert_eq!(big_parser.populated_caches.lock().unwrap().len(), 500);
    let len = big.len();
    big.clear();
    big_parser.apply_edit(TextEdit::new(0..len, 0), big.as_str());
    assert!(big_parser.populated_caches.lock().unwrap().is_empty());
}

#[test]
fn reparsed_range_records_full_inspected_extent_when_overshooting() {
    let mut doc = String::from("# a\n# b\n# c\n\n");
    for i in 0..30 {
        doc.push_str(&format!("# h{i}\n"));
    }
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);
    let edit = TextEdit::new(0..3, 5);
    doc.replace_range(0..3, "<div>");
    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(edit, &counting);
    assert_eq!(summary.replaced_range, TextRange::new(0, 15));
    assert!(summary.reparsed_range.end() > summary.replaced_range.end());
    assert_eq!(
        summary.reparsed_range,
        counting.inspected_span().expect("sliced bytes")
    );
    assert_eq!(summary.reused_suffix_blocks, 30);
    assert!(counting.sliced() >= summary.reparsed_range.len());

    counting.reset();
    let last_range = parser.block_range(parser.block_count() - 1).unwrap();
    let _ = parser.tree_in_range(&counting, last_range);
    assert_eq!(counting.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn block_range_and_post_order_footnote_spelling_match_full_parse() {
    let nested_fn = "[^A]: > [^a]: x\n";
    let parser_fn = IncrementalParser::new(nested_fn, Options::extended());
    let full_fn = parse(nested_fn, Options::extended());
    assert_eq!(
        parser_fn.footnote_defs().iter().next().unwrap().as_str(),
        full_fn.footnote_defs.iter().next().unwrap().as_str()
    );
    assert_eq!(
        parser_fn.footnote_defs().iter().next().unwrap().as_str(),
        "a"
    );

    let mut doc = String::new();
    for i in 0..500 {
        doc.push_str(&format!("# H{i}\n\n"));
    }
    doc.push_str("[^a]: [^b]: mid\n\n");
    for i in 500..1000 {
        doc.push_str(&format!("# H{i}\n\n"));
    }
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let full = parse(&doc, Options::extended());
    assert_eq!(parser.block_count(), full.blocks.len());
    for (i, block) in full.blocks.iter().enumerate() {
        assert_eq!(parser.block_range(i), Some(block.range), "index {i}");
    }

    let edit = TextEdit::new(2..4, 2);
    doc.replace_range(2..4, "X0");
    let summary = parser.apply_edit(edit, doc.as_str());
    assert_eq!(summary.reused_suffix_blocks, full.blocks.len() - 1);
    let full_after = parse(&doc, Options::extended());
    for (i, block) in full_after.blocks.iter().enumerate() {
        assert_eq!(parser.block_range(i), Some(block.range), "after index {i}");
    }
}

#[test]
fn yaml_opener_preserves_blank_second_line_dependency() {
    let mut doc = String::from("# X\n---\n# h\n---\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    apply_string_edit(&mut doc, &mut parser, 8..9, "\n#");
    apply_string_edit(&mut doc, &mut parser, 0..4, "");
    apply_string_edit(&mut doc, &mut parser, 4..5, "");

    let tree = parser.tree(&doc);
    assert_eq!(tree.blocks.len(), 1);
    assert!(matches!(tree.blocks[0].kind, BlockKind::Frontmatter { .. }));
}

#[test]
fn footnote_case_only_edit_refreshes_spelling_without_invalidating_caches() {
    let mut doc = String::from("Body [^a]\n\n[^a]: foo\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let def_label = doc.find("[^a]:").unwrap() + 2;
    let edit = TextEdit::new(def_label..def_label + 1, 1);
    doc.replace_range(def_label..def_label + 1, "A");
    let summary = parser.apply_edit(edit, doc.as_str());
    assert_eq!(summary.reused_prefix_blocks, 1);
    assert!(!summary.defs_changed);
    assert_eq!(parser.footnote_defs().iter().next().unwrap().as_str(), "A");

    let counting = CountingSource::new(&doc);
    let body_range = parser.block_range(0).unwrap();
    let _ = parser.tree_in_range(&counting, body_range);
    assert_eq!(counting.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn deleting_leading_block_reuses_unchanged_suffix_unless_frontmatter_can_open() {
    for options in [Options::commonmark(), Options::extended()] {
        let mut doc = String::from("# t\n");
        doc.push_str(&"a".repeat(400_000));
        doc.push('\n');
        let mut parser = IncrementalParser::new(doc.as_str(), options);
        let _ = parser.tree(&doc);

        doc.drain(..4);
        let counting = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(0..4, 0), &counting);
        assert_eq!(summary.reused_prefix_blocks, 0);
        assert_eq!(summary.reused_suffix_blocks, 1);
        assert_eq!(summary.replaced_range, TextRange::new(0, 0));
        assert_eq!(summary.reparsed_range, TextRange::new(0, 0));
        assert_eq!(counting.sliced(), 0);

        let para_range = parser.block_range(0).unwrap();
        let _ = parser.tree_in_range(&counting, para_range);
        assert_eq!(counting.sliced(), 0);
        assert_eq!(parser.tree(&doc), parse(&doc, options));
    }

    let mut fm_doc = format!("# t\n---\na: 1\n---\n{}\n", "k".repeat(1000));
    let mut fm_parser = IncrementalParser::new(fm_doc.as_str(), Options::extended());
    fm_doc.drain(..4);
    let fm_counting = CountingSource::new(&fm_doc);
    let summary = fm_parser.apply_edit(TextEdit::new(0..4, 0), &fm_counting);
    assert_eq!(summary.reused_suffix_blocks, 1);
    assert!(fm_counting.sliced() < 32);
    let fm_tree = fm_parser.tree(&fm_doc);
    assert_eq!(fm_tree, parse(&fm_doc, Options::extended()));
    assert!(matches!(
        fm_tree.blocks[0].kind,
        BlockKind::Frontmatter { .. }
    ));
}

#[test]
fn inline_source_slice_excludes_trailing_blank_lines() {
    let mut doc = String::from("a");
    doc.push_str(&"\n".repeat(400_001));
    let parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let counting = CountingSource::new(&doc);
    let tree = parser.tree_in_range(&counting, TextRange::new(0, 1));
    assert_eq!(tree.blocks.len(), 1);
    assert_eq!(counting.sliced(), 1);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn unclosed_frontmatter_keeps_unrelated_middle_edits_local_and_closes_on_fence() {
    for (opener, closer, expected_prefix) in [
        ("---\n", "---\n", 25_001usize),
        ("+++\n", "+++\n", 25_000usize),
    ] {
        let mut doc = format!("{opener}{}", "p\n\n".repeat(50_000));
        let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
        let tail_range = TextRange::new(doc.len() - 3, doc.len() - 2);
        let _ = parser.tree_in_range(&doc, tail_range);

        let mid = 4 + 25_000 * 3;
        doc.replace_range(mid..mid + 1, "s");
        let counting = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(mid..mid + 1, 1), &counting);
        assert_eq!(counting.sliced(), 3);
        assert_eq!(summary.reused_prefix_blocks, expected_prefix);
        assert_eq!(summary.reused_suffix_blocks, 24_999);

        counting.reset();
        let _ = parser.tree_in_range(&counting, tail_range);
        assert_eq!(counting.sliced(), 0);

        let close_pos = 4 + 3 * 3;
        doc.insert_str(close_pos, closer);
        let close_summary =
            parser.apply_edit(TextEdit::new(close_pos..close_pos, closer.len()), &doc);
        assert!(close_summary.reused_suffix_blocks > 40_000);
        let first = parser.tree_in_range(&doc, TextRange::new(0, close_pos + closer.len()));
        assert!(matches!(
            first.blocks[0].kind,
            BlockKind::Frontmatter { .. }
        ));
    }
}

#[test]
fn leading_blank_line_edits_and_cold_queries_preserve_block_cache_and_stay_local() {
    let mut blank_prefix_doc = "\n".repeat(400_000);
    blank_prefix_doc.push_str("hello\n");
    let mut blank_parser = IncrementalParser::new(blank_prefix_doc.as_str(), Options::extended());
    let counting = CountingSource::new(&blank_prefix_doc);
    let tree = blank_parser.tree_in_range(&counting, TextRange::new(400_000, 400_005));
    assert_eq!(tree.blocks.len(), 1);
    assert_eq!(counting.sliced(), 5);

    blank_prefix_doc.replace_range(400_000..400_005, "world");
    let counting_edit = CountingSource::new(&blank_prefix_doc);
    let summary = blank_parser.apply_edit(TextEdit::new(400_000..400_005, 5), &counting_edit);
    assert_eq!(counting_edit.sliced(), 6);
    assert_eq!(summary.replaced_range, TextRange::new(400_000, 400_006));
    assert_eq!(
        blank_parser.tree(&blank_prefix_doc),
        parse(&blank_prefix_doc, Options::extended())
    );

    let mut doc = "a".repeat(400_000);
    doc.push('\n');
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    doc.insert(0, '\n');
    let c1 = CountingSource::new(&doc);
    let s1 = parser.apply_edit(TextEdit::new(0..0, 1), &c1);
    assert_eq!(c1.sliced(), 1);
    assert_eq!(s1.reused_suffix_blocks, 1);
    c1.reset();
    let _ = parser.tree_in_range(&c1, parser.block_range(0).unwrap());
    assert_eq!(c1.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    doc.remove(0);
    let c2 = CountingSource::new(&doc);
    let s2 = parser.apply_edit(TextEdit::new(0..1, 0), &c2);
    assert_eq!(c2.sliced(), 0);
    assert_eq!(s2.reused_suffix_blocks, 1);
    let _ = parser.tree_in_range(&c2, parser.block_range(0).unwrap());
    assert_eq!(c2.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut doc3 = format!("# h\n\n{}\n", "a".repeat(400_000));
    let mut parser3 = IncrementalParser::new(doc3.as_str(), Options::extended());
    let _ = parser3.tree(&doc3);
    doc3.drain(..4);
    let c3 = CountingSource::new(&doc3);
    let s3 = parser3.apply_edit(TextEdit::new(0..4, 0), &c3);
    assert!(c3.sliced() <= 1);
    assert_eq!(s3.reused_suffix_blocks, 1);
    c3.reset();
    let _ = parser3.tree_in_range(&c3, parser3.block_range(0).unwrap());
    assert_eq!(c3.sliced(), 0);
    assert_eq!(parser3.tree(&doc3), parse(&doc3, Options::extended()));
}

#[test]
fn prepending_before_first_chunk_reuses_first_block_when_not_frontmatter() {
    for options in [Options::commonmark(), Options::extended()] {
        let mut doc = "a".repeat(400_000);
        doc.push('\n');
        let mut parser = IncrementalParser::new(doc.as_str(), options);
        let _ = parser.tree(&doc);

        doc.insert_str(0, "# t\n");
        let counting = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(0..0, 4), &counting);
        assert_eq!(summary.reused_prefix_blocks, 0);
        assert_eq!(summary.reused_suffix_blocks, 1);
        assert_eq!(summary.replaced_range, TextRange::new(0, 4));
        assert_eq!(summary.reparsed_range, TextRange::new(0, 4));
        assert_eq!(counting.sliced(), 4);

        counting.reset();
        let para_range = parser.block_range(1).unwrap();
        let _ = parser.tree_in_range(&counting, para_range);
        assert_eq!(counting.sliced(), 0);
        assert_eq!(parser.tree(&doc), parse(&doc, options));
    }

    let mut fm_doc = String::from("---\na: 1\n---\n# keep\n");
    let mut fm_parser = IncrementalParser::new(fm_doc.as_str(), Options::extended());
    let _ = fm_parser.tree(&fm_doc);
    let summary = apply_string_edit(&mut fm_doc, &mut fm_parser, 0..0, "# t\n");
    assert_eq!(summary.reused_suffix_blocks, 1);
}

#[test]
fn appending_at_eof_after_clean_final_block_reuses_prefix_and_inline_cache() {
    let mut doc = "a".repeat(300_000);
    doc.push_str("\n\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);
    let para_green = Arc::clone(&parser.chunks.get(0).unwrap().as_block().unwrap().green);

    let eof = doc.len();
    doc.push('x');
    let counting = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(eof..eof, 1), &counting);
    assert_eq!(summary.reused_prefix_blocks, 1);
    assert_eq!(summary.reparsed_range, TextRange::new(eof, eof + 1));
    assert_eq!(counting.sliced(), 1);
    assert!(Arc::ptr_eq(
        &parser.chunks.get(0).unwrap().as_block().unwrap().green,
        &para_green
    ));
    assert!(para_green.inline_cache.lock().unwrap().is_some());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let eof1 = doc.len();
    apply_string_edit(&mut doc, &mut parser, eof1..eof1, "\n\n");
    let eof2 = doc.len();
    doc.push_str("# End\n");
    let counting2 = CountingSource::new(&doc);
    let summary2 = parser.apply_edit(TextEdit::new(eof2..eof2, 6), &counting2);
    assert_eq!(summary2.reused_prefix_blocks, 2);
    assert_eq!(counting2.sliced(), 6);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn crlf_boundary_edit_never_splits_cr_lf_pair() {
    let mut doc = String::from("# a\n# b\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    apply_string_edit(&mut doc, &mut parser, 4..5, "\n#");
    apply_string_edit(&mut doc, &mut parser, 3..4, "\r");
    assert_eq!(doc, "# a\r\n# b\n");
    assert_chunk_invariants(&parser, &doc, "crlf");

    let b_pos = doc.find('b').unwrap();
    let summary = apply_string_edit(&mut doc, &mut parser, b_pos..b_pos + 1, "B");
    assert_eq!(summary.reparsed_range.start(), 5);
}

#[test]
fn prepending_frontmatter_before_existing_opener_closes_on_original_fence() {
    for fence in ["---", "+++"] {
        let old = format!("{fence}\n[a]");
        let prefix = format!("{fence}\n[a]: /url\n\n");
        let mut parser = IncrementalParser::new(old.as_str(), Options::extended());
        let _ = parser.tree(&old);

        let mut doc = old;
        let summary = apply_string_edit(&mut doc, &mut parser, 0..0, &prefix);
        assert!(summary.reused_suffix_blocks <= 1);
        let tree = parser.tree(&doc);
        assert_eq!(tree.blocks.len(), 2);
        assert!(tree.link_defs.is_empty());
        assert!(matches!(tree.blocks[0].kind, BlockKind::Frontmatter { .. }));
    }
}

#[test]
fn typing_after_trailing_indentation_restarts_at_clean_lf_boundary() {
    let mut doc = format!("{}\n\n", "a".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let pos1 = doc.len();
    doc.push(' ');
    let c1 = CountingSource::new(&doc);
    let s1 = parser.apply_edit(TextEdit::new(pos1..pos1, 1), &c1);
    assert_eq!(c1.sliced(), 1);
    assert_eq!(s1.reused_prefix_blocks, 1);

    let pos2 = doc.len();
    doc.push('x');
    let c2 = CountingSource::new(&doc);
    let s2 = parser.apply_edit(TextEdit::new(pos2..pos2, 1), &c2);
    assert_eq!(c2.sliced(), 2);
    assert_eq!(s2.reused_prefix_blocks, 1);
    assert_eq!(s2.replaced_range, TextRange::new(pos1, pos2 + 1));

    c2.reset();
    let para_range = parser.block_range(0).unwrap();
    let _ = parser.tree_in_range(&c2, para_range);
    assert_eq!(c2.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn appending_and_deleting_blank_only_documents_are_linear() {
    let mut doc = String::new();
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let mut total_sliced = 0usize;
    for i in 0..1000 {
        doc.push('\n');
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(i..i, 1), &c);
        total_sliced += c.sliced();
    }
    assert_eq!(total_sliced, 1000);

    let p1 = doc.len();
    doc.push_str("  ");
    let c1 = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(p1..p1, 2), &c1);
    assert_eq!(c1.sliced(), 2);

    let p2 = doc.len();
    doc.push('x');
    let c2 = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(p2..p2, 1), &c2);
    assert_eq!(c2.sliced(), 3);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    // Deleting 1,000 blank lines from back and front reads zero bytes.
    let mut blank = "\n".repeat(1000);
    let mut blank_parser = IncrementalParser::new(blank.as_str(), Options::commonmark());
    let mut total_del_sliced = 0usize;
    while !blank.is_empty() {
        blank.pop();
        let cb = CountingSource::new(&blank);
        let _ = blank_parser.apply_edit(TextEdit::new(blank.len()..blank.len() + 1, 0), &cb);
        total_del_sliced += cb.sliced();
    }
    assert_eq!(total_del_sliced, 0);

    // Standalone CR round trips and CRLF merge.
    let mut cr_doc = String::new();
    let mut cr_parser = IncrementalParser::new(cr_doc.as_str(), Options::extended());
    let mut cr_append_sliced = 0usize;
    for i in 0..1000 {
        cr_doc.push('\r');
        let c = CountingSource::new(&cr_doc);
        let _ = cr_parser.apply_edit(TextEdit::new(i..i, 1), &c);
        cr_append_sliced += c.sliced();
    }
    assert_eq!(cr_append_sliced, 1000);

    let cr_end = cr_doc.len();
    cr_doc.push('\n');
    let c_lf = CountingSource::new(&cr_doc);
    let _ = cr_parser.apply_edit(TextEdit::new(cr_end..cr_end, 1), &c_lf);
    assert_eq!(c_lf.sliced(), 1);
    assert_chunk_invariants(&cr_parser, &cr_doc, "cr+lf");

    cr_doc.pop();
    let c_pop = CountingSource::new(&cr_doc);
    let _ = cr_parser.apply_edit(TextEdit::new(cr_end..cr_end + 1, 0), &c_pop);
    assert_eq!(c_pop.sliced(), 0);
    let mut cr_del_sliced = 0usize;
    while !cr_doc.is_empty() {
        cr_doc.pop();
        let c = CountingSource::new(&cr_doc);
        let _ = cr_parser.apply_edit(TextEdit::new(cr_doc.len()..cr_doc.len() + 1, 0), &c);
        cr_del_sliced += c.sliced();
    }
    assert_eq!(cr_del_sliced, 0);
}

#[test]
fn deleting_only_block_after_lf_and_standalone_cr_preserves_last_boundary() {
    let mut doc = format!("{}\r x", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let x_pos = doc.len() - 1;
    doc.pop();
    let c1 = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(x_pos..x_pos + 1, 0), &c1);
    assert_eq!(c1.sliced(), 1);

    doc.push('x');
    let c2 = CountingSource::new(&doc);
    let s2 = parser.apply_edit(TextEdit::new(x_pos..x_pos, 1), &c2);
    assert_eq!(c2.sliced(), 2);
    assert_eq!(s2.reparsed_range, TextRange::new(400_001, 400_003));
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn footnote_body_edit_skips_rebuilding_unchanged_link_and_footnote_defs() {
    let mut doc = String::new();
    for i in 0..2000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    doc.push_str("[^ft]: foo\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let links_before = parser.link_defs();
    let footnotes_before = parser.footnote_defs_arc();

    let foo_pos = doc.rfind("foo").unwrap();
    doc.replace_range(foo_pos..foo_pos + 3, "bar");
    let summary = parser.apply_edit(TextEdit::new(foo_pos..foo_pos + 3, 3), doc.as_str());
    assert!(!summary.defs_changed);
    assert!(Arc::ptr_eq(&links_before, &parser.link_defs()));
    assert!(Arc::ptr_eq(&footnotes_before, &parser.footnote_defs_arc()));
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn introducing_unclosed_frontmatter_retains_unchanged_suffix_inline_cache() {
    let mut doc = format!("# h\n\n{}\n", "a".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    doc.insert_str(0, "---\n");
    let summary = parser.apply_edit(TextEdit::new(0..0, 4), doc.as_str());
    assert_eq!(summary.replaced_range, TextRange::new(0, 4));
    assert_eq!(summary.reparsed_range, TextRange::new(0, doc.len()));

    let counting = CountingSource::new(&doc);
    let para_range = parser.block_range(2).unwrap();
    let _ = parser.tree_in_range(&counting, para_range);
    assert_eq!(counting.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn editing_block_before_long_blank_tail_stops_at_block_end() {
    let mut doc = format!("# a\n{}", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    doc.replace_range(2..3, "b");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(2..3, 1), &c);
    assert_eq!(c.sliced(), 4);
    assert_eq!(summary.replaced_range, TextRange::new(0, 4));
    assert_eq!(summary.reparsed_range, TextRange::new(0, 4));
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn speculative_boundary_probe_stops_at_byte_budget() {
    let mut doc = String::from("# h\n# b\n\n");
    doc.push_str(&"[a]: a\n".repeat(50_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::commonmark());

    doc.replace_range(0..3, "foo");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..3, 3), &c);
    assert_eq!(summary.replaced_range, TextRange::new(0, 8));
    assert_eq!(summary.reparsed_range, TextRange::new(0, 8));
    assert_eq!(summary.reused_suffix_blocks, 50_000);
    assert!(c.sliced() < 32);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::commonmark()));
}

#[test]
fn editing_paragraph_immediately_after_link_def_preserves_abs_link_def_cache() {
    let mut doc = String::new();
    for i in 0..2000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    doc.push_str("[a]: /url\nBody\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let links_before = parser.link_defs();

    let body_pos = doc.rfind("Body").unwrap();
    doc.replace_range(body_pos + 3..body_pos + 4, "e");
    let summary = parser.apply_edit(TextEdit::new(body_pos + 3..body_pos + 4, 1), doc.as_str());
    assert!(!summary.defs_changed);
    assert!(Arc::ptr_eq(&links_before, &parser.link_defs()));
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn forward_deleting_blank_lines_avoids_scanning_suffix() {
    let mut blank = "\n".repeat(1000);
    let mut blank_parser = IncrementalParser::new(blank.as_str(), Options::extended());
    let mut blank_sliced = 0usize;
    for _ in 0..1000 {
        blank.remove(0);
        let c = CountingSource::new(&blank);
        let _ = blank_parser.apply_edit(TextEdit::new(0..1, 0), &c);
        blank_sliced += c.sliced();
    }
    assert_eq!(blank_sliced, 0);

    let mut doc = format!("# h\n{}", "\n".repeat(1000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);
    let mut heading_sliced = 0usize;
    for _ in 0..1000 {
        doc.remove(4);
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(4..5, 0), &c);
        heading_sliced += c.sliced();
    }
    assert_eq!(heading_sliced, 0);
    let c_query = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_query, parser.block_range(0).unwrap());
    assert_eq!(c_query.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn appending_standalone_cr_after_heading_is_linear() {
    let mut doc = String::from("# h");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let mut total_sliced = 0usize;
    for _ in 0..1000 {
        let pos = doc.len();
        doc.push('\r');
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(pos..pos, 1), &c);
        total_sliced += c.sliced();
    }
    assert!(total_sliced <= 1010, "sliced {total_sliced}");

    let pos = doc.len();
    doc.push('\n');
    let c_lf = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(pos..pos, 1), &c_lf);
    assert_eq!(c_lf.sliced(), 1);

    let pos2 = doc.len();
    doc.push_str("tail");
    let c_tail = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(pos2..pos2, 4), &c_tail);
    assert_eq!(c_tail.sliced(), 4);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn deleting_newline_from_indented_blank_doc_preserves_indented_code_block() {
    let mut doc = String::from("    \n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    apply_string_edit(&mut doc, &mut parser, 4..5, "");
    apply_string_edit(&mut doc, &mut parser, 4..4, "x");
    assert!(matches!(
        parser.tree(&doc).blocks[0].kind,
        BlockKind::CodeBlock { .. }
    ));
}

#[test]
fn changing_raw_link_def_label_whitespace_refreshes_abs_cache_without_invalidating_inlines() {
    let mut doc = String::from("[a b]: /url\n\n[a b]\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let links_before = parser.link_defs();
    let para_range = parser.block_range(1).unwrap();
    let _ = parser.tree_in_range(&doc, para_range);

    doc.replace_range(2..3, "\t");
    let summary = parser.apply_edit(TextEdit::new(2..3, 1), doc.as_str());
    assert!(!summary.defs_changed);

    let links_after = parser.link_defs();
    assert!(!Arc::ptr_eq(&links_before, &links_after));
    assert_eq!(
        links_after
            .values()
            .next()
            .expect("link def")
            .label
            .as_str(),
        "a\tb"
    );

    let c = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c, para_range);
    assert_eq!(c.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn forward_deleting_leading_blank_lines_avoids_scanning_suffix() {
    let mut doc = format!("{}# Header\n", "\n".repeat(1000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let mut total_sliced = 0usize;
    for _ in 0..1000 {
        doc.remove(0);
        let c = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(0..1, 0), &c);
        total_sliced += c.sliced();
        assert_eq!(summary.reused_suffix_blocks, 1);
        assert!(!summary.defs_changed);
    }
    assert_eq!(total_sliced, 0, "sliced {total_sliced}");
    let c_query = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_query, parser.block_range(0).unwrap());
    assert_eq!(c_query.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut fm_doc = String::from("\n\n---\na: 1\n---\n");
    let mut fm_parser = IncrementalParser::new(fm_doc.as_str(), Options::extended());
    apply_string_edit(&mut fm_doc, &mut fm_parser, 0..1, "");
    apply_string_edit(&mut fm_doc, &mut fm_parser, 0..1, "");
    assert!(matches!(
        fm_parser.tree(&fm_doc).blocks[0].kind,
        BlockKind::Frontmatter { .. }
    ));
}

#[test]
fn deleting_leading_block_before_mixed_ending_blank_tail_stays_local() {
    let mut doc = format!("# H\n{}\rword", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());

    doc.replace_range(0..3, "");
    let c_del = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(0..3, 0), &c_del);
    assert!(c_del.sliced() <= 8, "sliced {}", c_del.sliced());

    let word_pos = doc.len() - 4;
    doc.insert(word_pos, 'x');
    let c_ins = CountingSource::new(&doc);
    let _ = parser.apply_edit(TextEdit::new(word_pos..word_pos, 1), &c_ins);
    assert!(c_ins.sliced() <= 16, "sliced {}", c_ins.sliced());
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn deleting_first_blank_line_after_paragraph_resyncs_within_blank_tail() {
    let mut doc = format!("a\n{}", "\n".repeat(1000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let mut total_sliced = 0usize;
    for _ in 0..1000 {
        doc.remove(2);
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(2..3, 0), &c);
        total_sliced += c.sliced();
    }
    assert!(total_sliced < 10_000, "sliced {total_sliced}");
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut cr_doc = format!("a\r{}", "\r".repeat(1000));
    let mut cr_parser = IncrementalParser::new(cr_doc.as_str(), Options::extended());
    let mut cr_sliced = 0usize;
    for _ in 0..1000 {
        cr_doc.remove(2);
        let c = CountingSource::new(&cr_doc);
        let _ = cr_parser.apply_edit(TextEdit::new(2..3, 0), &c);
        cr_sliced += c.sliced();
    }
    assert!(cr_sliced < 10_000, "cr sliced {cr_sliced}");
    assert_eq!(cr_parser.tree(&cr_doc), parse(&cr_doc, Options::extended()));
}

#[test]
fn appending_and_backspacing_spaces_in_blank_doc_and_tail_are_linear() {
    let mut blank = String::new();
    let mut blank_parser = IncrementalParser::new(blank.as_str(), Options::extended());
    let mut append_sliced = 0usize;
    for _ in 0..1000 {
        let pos = blank.len();
        blank.push(' ');
        let c = CountingSource::new(&blank);
        let _ = blank_parser.apply_edit(TextEdit::new(pos..pos, 1), &c);
        append_sliced += c.sliced();
    }
    assert!(append_sliced <= 1040, "sliced {append_sliced}");

    let mut delete_sliced = 0usize;
    for _ in 0..1000 {
        blank.pop();
        let pos = blank.len();
        let c = CountingSource::new(&blank);
        let _ = blank_parser.apply_edit(TextEdit::new(pos..pos + 1, 0), &c);
        delete_sliced += c.sliced();
    }
    assert_eq!(delete_sliced, 0);

    let mut doc = String::from("# h\n");
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let mut tail_append_sliced = 0usize;
    for _ in 0..1000 {
        let pos = doc.len();
        doc.push(' ');
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(pos..pos, 1), &c);
        tail_append_sliced += c.sliced();
    }
    assert!(tail_append_sliced <= 1040, "sliced {tail_append_sliced}");

    let mut tail_delete_sliced = 0usize;
    for _ in 0..1000 {
        doc.pop();
        let pos = doc.len();
        let c = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(pos..pos + 1, 0), &c);
        tail_delete_sliced += c.sliced();
    }
    assert_eq!(tail_delete_sliced, 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
}

#[test]
fn inserting_text_inside_long_blank_tails_and_blank_docs_stays_local() {
    let mut doc = format!("# h\n{}", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    doc.insert(4, 'x');
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(4..4, 1), &c);
    assert!(c.sliced() < 32, "sliced {}", c.sliced());
    assert_eq!(summary.reused_prefix_blocks, 1);
    let c_q = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_q, parser.block_range(0).unwrap());
    assert_eq!(c_q.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut lead = format!("{}# Header\n", "\n".repeat(400_000));
    let mut lead_parser = IncrementalParser::new(lead.as_str(), Options::extended());
    let _ = lead_parser.tree(&lead);
    lead.insert(0, 'x');
    let c_lead = CountingSource::new(&lead);
    let s_lead = lead_parser.apply_edit(TextEdit::new(0..0, 1), &c_lead);
    assert!(c_lead.sliced() < 32, "lead sliced {}", c_lead.sliced());
    assert_eq!(s_lead.reused_suffix_blocks, 1);
    let c_lead_q = CountingSource::new(&lead);
    let _ = lead_parser.tree_in_range(&c_lead_q, lead_parser.block_range(1).unwrap());
    assert_eq!(c_lead_q.sliced(), 0);
    assert_eq!(lead_parser.tree(&lead), parse(&lead, Options::extended()));

    let mut blank = "\n".repeat(400_000);
    let mut blank_parser = IncrementalParser::new(blank.as_str(), Options::extended());
    blank.insert(0, 'x');
    let c_blank = CountingSource::new(&blank);
    let _ = blank_parser.apply_edit(TextEdit::new(0..0, 1), &c_blank);
    assert!(c_blank.sliced() < 32, "blank sliced {}", c_blank.sliced());
    assert_eq!(
        blank_parser.tree(&blank),
        parse(&blank, Options::extended())
    );
}

#[test]
fn deleting_blank_line_crossing_block_end_preserves_remaining_blank_tail() {
    let mut cr_doc = format!("# h\r{}", "\r".repeat(1000));
    let mut cr_parser = IncrementalParser::new(cr_doc.as_str(), Options::extended());
    let mut cr_sliced = 0usize;
    for _ in 0..1000 {
        cr_doc.remove(4);
        let c = CountingSource::new(&cr_doc);
        let _ = cr_parser.apply_edit(TextEdit::new(4..5, 0), &c);
        cr_sliced += c.sliced();
    }
    assert_eq!(cr_sliced, 0);
    assert_eq!(cr_parser.tree(&cr_doc), parse(&cr_doc, Options::extended()));

    let mut fm_doc = format!("---\n# h\n{}", "\n".repeat(1000));
    let mut fm_parser = IncrementalParser::new(fm_doc.as_str(), Options::extended());
    let mut fm_sliced = 0usize;
    for _ in 0..1000 {
        fm_doc.remove(8);
        let c = CountingSource::new(&fm_doc);
        let _ = fm_parser.apply_edit(TextEdit::new(8..9, 0), &c);
        fm_sliced += c.sliced();
    }
    assert_eq!(fm_sliced, 0);
    assert_eq!(fm_parser.tree(&fm_doc), parse(&fm_doc, Options::extended()));
}

#[test]
fn deleting_standalone_cr_blank_lines_preserves_heading_inline_cache() {
    let mut doc = format!("# {}\r{}", "a".repeat(400_000), "\r".repeat(100));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let cr_pos = 2 + 400_000 + 1;
    let mut total_sliced = 0usize;
    for _ in 0..100 {
        doc.remove(cr_pos);
        let c = CountingSource::new(&doc);
        let s = parser.apply_edit(TextEdit::new(cr_pos..cr_pos + 1, 0), &c);
        total_sliced += c.sliced();
        assert_eq!(s.reused_prefix_blocks, 1);
        let c_q = CountingSource::new(&doc);
        let _ = parser.tree_in_range(&c_q, parser.block_range(0).unwrap());
        assert_eq!(c_q.sliced(), 0);
    }
    assert_eq!(total_sliced, 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut crlf_doc = String::from("# a\r\r\n");
    let mut crlf_parser = IncrementalParser::new(crlf_doc.as_str(), Options::extended());
    apply_string_edit(&mut crlf_doc, &mut crlf_parser, 4..5, "");
}

#[test]
fn blank_doc_and_slot_tail_lf_round_trips_and_crlf_replacement_avoid_rescanning() {
    for fill in [' ', '\r'] {
        let mut doc = fill.to_string().repeat(400_000);
        let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
        let end = doc.len();
        let mut total_sliced = 0usize;
        for _ in 0..100 {
            doc.push('\n');
            let c_add = CountingSource::new(&doc);
            let _ = parser.apply_edit(TextEdit::new(end..end, 1), &c_add);
            total_sliced += c_add.sliced();

            doc.pop();
            let c_del = CountingSource::new(&doc);
            let _ = parser.apply_edit(TextEdit::new(end..end + 1, 0), &c_del);
            total_sliced += c_del.sliced();
        }
        assert_eq!(total_sliced, 100, "fill {fill:?} sliced {total_sliced}");
        assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));
    }

    // Replacing the final `\n` with `\r\n` after `# h\n` + 400,000 spaces
    // reads only the 2 replacement bytes instead of rescanning spaces.
    let mut sp_doc = format!("# h\n{}\n", " ".repeat(400_000));
    let mut sp_parser = IncrementalParser::new(sp_doc.as_str(), Options::extended());
    let _ = sp_parser.tree(&sp_doc);
    let lf_pos = sp_doc.len() - 1;
    sp_doc.replace_range(lf_pos..lf_pos + 1, "\r\n");
    let c_repl = CountingSource::new(&sp_doc);
    let _ = sp_parser.apply_edit(TextEdit::new(lf_pos..lf_pos + 1, 2), &c_repl);
    assert_eq!(c_repl.sliced(), 2);
    let c_q = CountingSource::new(&sp_doc);
    let _ = sp_parser.tree_in_range(&c_q, sp_parser.block_range(0).unwrap());
    assert_eq!(c_q.sliced(), 0);
    assert_eq!(sp_parser.tree(&sp_doc), parse(&sp_doc, Options::extended()));
}

#[test]
fn edit_at_line_three_after_unclosed_frontmatter_stays_local() {
    let mut doc = format!("---\n# {}\n# c\n# end\n", "x".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let line3_start = doc.find("# c\n").unwrap();
    doc.insert(line3_start, '#');
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(line3_start..line3_start, 1), &c);
    assert!(c.sliced() < 32, "sliced {}", c.sliced());
    assert_eq!(summary.reused_prefix_blocks, 2);

    let c_q = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_q, parser.block_range(1).unwrap());
    let _ = parser.tree_in_range(&c_q, parser.block_range(3).unwrap());
    assert_eq!(c_q.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let line3_end = doc.find("# end\n").unwrap();
    apply_string_edit(&mut doc, &mut parser, line3_start..line3_end, "---\n");
    assert!(matches!(
        parser.tree(&doc).blocks[0].kind,
        BlockKind::Frontmatter { .. }
    ));
}

#[test]
fn inserting_after_standalone_cr_in_blank_tail_and_leading_blanks_stays_local() {
    let mut doc = format!("# {}\r\r\r\r", "a".repeat(400_000));
    let mut parser = IncrementalParser::new(doc.as_str(), Options::extended());
    let _ = parser.tree(&doc);

    let insert_pos = 2 + 400_000 + 2;
    doc.insert(insert_pos, 'x');
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(insert_pos..insert_pos, 1), &c);
    assert!(c.sliced() < 32, "cr tail insert sliced {}", c.sliced());
    assert_eq!(summary.reused_prefix_blocks, 1);
    let c_q = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_q, parser.block_range(0).unwrap());
    assert_eq!(c_q.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, Options::extended()));

    let mut mixed = format!("{}\n# Header\n", "\r".repeat(400_000));
    let mut mixed_parser = IncrementalParser::new(mixed.as_str(), Options::extended());
    let _ = mixed_parser.tree(&mixed);
    mixed.insert(390_000, 'x');
    let c_mixed = CountingSource::new(&mixed);
    let s_mixed = mixed_parser.apply_edit(TextEdit::new(390_000..390_000, 1), &c_mixed);
    assert!(
        c_mixed.sliced() < 32,
        "mixed leading CR insert sliced {}",
        c_mixed.sliced()
    );
    assert_eq!(s_mixed.reused_suffix_blocks, 1);
    let c_hq = CountingSource::new(&mixed);
    let _ = mixed_parser.tree_in_range(&c_hq, mixed_parser.block_range(1).unwrap());
    assert_eq!(c_hq.sliced(), 0);
    assert_eq!(
        mixed_parser.tree(&mixed),
        parse(&mixed, Options::extended())
    );
}

#[test]
fn lf_completing_blank_tail_cr_preserves_preceding_heading_and_cache() {
    let options = Options::extended();
    let mut doc = format!("# {}\n\rtail\n", "a".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.tree(&doc);

    // Inserting LF right before `tail` completes the blank-tail `\r` into
    // `\r\n` without reading or invalidating the 400KB heading.
    let tail_start = doc.find("tail").unwrap();
    doc.insert(tail_start, '\n');
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(tail_start..tail_start, 1), &c);
    assert!(c.sliced() <= 8, "sliced {}", c.sliced());
    assert_eq!(summary.reused_prefix_blocks, 1);
    assert_eq!(summary.reused_suffix_blocks, 1);

    let c_q = CountingSource::new(&doc);
    let _ = parser.tree_in_range(&c_q, parser.block_range(0).unwrap());
    let _ = parser.tree_in_range(&c_q, parser.block_range(1).unwrap());
    assert_eq!(c_q.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Replacing `t` with `\n` after `\n\r` also keeps the 400KB heading
    // cached and backs up only over the 1-byte `\r` chunk.
    let mut doc2 = format!("# {}\n\rtail\n", "a".repeat(400_000));
    let mut parser2 = IncrementalParser::new(&doc2, options);
    let _ = parser2.tree(&doc2);
    let t_pos = doc2.find("tail").unwrap();
    doc2.replace_range(t_pos..t_pos + 1, "\n");
    let c2 = CountingSource::new(&doc2);
    let s2 = parser2.apply_edit(TextEdit::new(t_pos..t_pos + 1, 1), &c2);
    assert!(c2.sliced() <= 16, "sliced {}", c2.sliced());
    assert_eq!(s2.reused_prefix_blocks, 1);
    let c2_q = CountingSource::new(&doc2);
    let _ = parser2.tree_in_range(&c2_q, parser2.block_range(0).unwrap());
    assert_eq!(c2_q.sliced(), 0);
    assert_eq!(parser2.tree(&doc2), parse(&doc2, options));
}

#[test]
fn expanding_into_slot_with_long_blank_tail_stays_local() {
    let options = Options::extended();
    let mut doc = String::from("# a\n");
    doc.push_str(&"\n".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);

    doc.insert(0, '#');
    let counter = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(TextRange::new(0, 0), 1), &counter);
    assert!(
        counter.sliced() <= 16,
        "expected local edit, read {} bytes",
        counter.sliced()
    );
    assert_eq!(summary.reparsed_range, TextRange::new(0, 5));
    assert_eq!(summary.replaced_range, TextRange::new(0, 5));
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    let mut doc2 = String::from("p1\n# a\n");
    doc2.push_str(&"\n".repeat(400_000));
    let mut parser2 = IncrementalParser::new(&doc2, options);
    doc2.replace_range(0..1, "q");
    let counter2 = CountingSource::new(&doc2);
    let summary2 = parser2.apply_edit(TextEdit::new(TextRange::new(0, 1), 1), &counter2);
    assert!(
        counter2.sliced() <= 16,
        "expected local edit across paragraph+heading, read {} bytes",
        counter2.sliced()
    );
    assert_eq!(summary2.reparsed_range, TextRange::new(0, 7));
    assert_eq!(parser2.tree(&doc2), parse(&doc2, options));
}

#[test]
fn distant_multi_cursor_edits_remain_logarithmic_and_exact() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..20_000 {
        doc.push_str(&format!("# h{i}\n\n"));
    }
    let mut parser = IncrementalParser::new(&doc, options);

    let targets = [1usize, 19_999, 10_000, 5_000, 15_000];
    for round in 0..20 {
        for &idx in &targets {
            let r = parser.block_range(idx).unwrap();
            let pos = r.start() + 2;
            if round % 2 == 0 {
                doc.insert(pos, 'x');
                let c = CountingSource::new(&doc);
                let _ = parser.apply_edit(TextEdit::new(pos..pos, 1), &c);
                assert!(c.sliced() < 32, "sliced {}", c.sliced());
            } else {
                doc.remove(pos);
                let c = CountingSource::new(&doc);
                let _ = parser.apply_edit(TextEdit::new(pos..pos + 1, 0), &c);
                assert!(c.sliced() < 32, "sliced {}", c.sliced());
            }
        }
    }
    parser.chunks.assert_invariants();
    assert_eq!(parser.block_count(), 20_000);
    // Spot-check updated headings via windowed queries.
    for &idx in &targets {
        let r = parser.block_range(idx).unwrap();
        let t = parser.tree_in_range(&doc, r);
        assert_eq!(t.blocks.len(), 1);
        assert_eq!(t.blocks[0].range, r);
    }
}

#[test]
fn non_lf_edit_after_cr_boundary_keeps_previous_block_and_handles_multibyte_utf8() {
    let options = Options::extended();
    let mut doc = String::from("# ");
    doc.push_str(&"a".repeat(400_000));
    doc.push('\r');
    let tail_start = doc.len();
    doc.push_str("tail");

    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.tree_in_range(&doc, TextRange::new(0, 10));

    doc.replace_range(tail_start..tail_start + 1, "T");
    let counter = CountingSource::new(&doc);
    let summary = parser.apply_edit(
        TextEdit::new(TextRange::new(tail_start, tail_start + 1), 1),
        &counter,
    );
    assert!(counter.sliced() <= 8, "sliced {}", counter.sliced());
    assert_eq!(summary.reused_prefix_blocks, 1);

    counter.reset();
    let _ = parser.tree_in_range(&counter, TextRange::new(0, 10));
    assert_eq!(counter.sliced(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    doc.replace_range(tail_start..tail_start + 1, "\n");
    parser.apply_edit(
        TextEdit::new(TextRange::new(tail_start, tail_start + 1), 1),
        &doc,
    );
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    let mut mb_doc = String::from("# A\r");
    let mut mb_parser = IncrementalParser::new(&mb_doc, options);
    mb_doc.push('\u{e9}');
    let mb_summary = mb_parser.apply_edit(TextEdit::new(TextRange::new(4, 4), 2), &mb_doc);
    assert!(mb_doc.is_char_boundary(mb_summary.reparsed_range.start()));
    assert!(mb_doc.is_char_boundary(mb_summary.reparsed_range.end()));
    assert_eq!(mb_parser.tree(&mb_doc), parse(&mb_doc, options));

    let mut del_doc = String::from("# A\r# b\n\u{1f600}\n");
    let mut del_parser = IncrementalParser::new(&del_doc, options);
    del_doc.replace_range(4..8, "");
    let del_summary = del_parser.apply_edit(TextEdit::new(TextRange::new(4, 8), 0), &del_doc);
    assert!(del_doc.is_char_boundary(del_summary.reparsed_range.start()));
    assert!(del_doc.is_char_boundary(del_summary.reparsed_range.end()));
    assert_eq!(del_summary.reused_prefix_blocks, 1);
    assert_eq!(del_summary.reused_suffix_blocks, 1);
    assert_eq!(del_parser.tree(&del_doc), parse(&del_doc, options));
}

#[test]
fn deterministic_random_edits_preserve_invariants_and_match_full_parse() {
    let snippets = [
        "",
        "\n",
        "\r",
        "\r\n",
        "\n\n",
        "    ",
        "---",
        "---\n",
        "...",
        "+++\n",
        "# h\n",
        "> q\n",
        "- a\n",
        "[a b]: /u\n",
        "[a\tb]: /u\n",
        "[^1]: fn\n",
        "[^a]: [^b]: two\n",
        "```\ncode\n```\n",
        "<div>\n",
        "x",
        " ",
        "\u{e9}",
        "\u{20ac}",
        "\u{1f600}",
    ];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for options in [Options::commonmark(), Options::extended()] {
        let mut doc = String::from("---\na: 1\n\n# Title\n\nPara [a] [^1]\n\n[a]: /url\n");
        let mut parser = IncrementalParser::new(doc.as_str(), options);

        for step in 0..400 {
            let boundaries: Vec<usize> = doc
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(doc.len()))
                .collect();
            let a = boundaries[(next_u64() as usize) % boundaries.len()];
            let b = boundaries[(next_u64() as usize) % boundaries.len()];
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
            let repl = snippets[(next_u64() as usize) % snippets.len()];
            doc.replace_range(start..end, repl);
            let edit = TextEdit::new(start..end, repl.len());
            let counting = CountingSource::new(doc.as_str());
            let summary = parser.apply_edit(edit, &counting);

            assert!(
                doc.is_char_boundary(summary.replaced_range.start())
                    && doc.is_char_boundary(summary.replaced_range.end()),
                "step {step} replaced_range {:?} not on UTF-8 boundaries",
                summary.replaced_range
            );
            assert!(
                doc.is_char_boundary(summary.reparsed_range.start())
                    && doc.is_char_boundary(summary.reparsed_range.end()),
                "step {step} reparsed_range {:?} not on UTF-8 boundaries",
                summary.reparsed_range
            );
            assert!(
                summary.reparsed_range.start() <= summary.replaced_range.start()
                    && summary.reparsed_range.end() >= summary.replaced_range.end(),
                "step {step} reparsed_range {:?} does not enclose replaced_range {:?}",
                summary.reparsed_range,
                summary.replaced_range
            );
            if let Some(inspected) = counting.inspected_span() {
                assert!(
                    summary.reparsed_range.start() <= inspected.start()
                        && summary.reparsed_range.end() >= inspected.end(),
                    "step {step} reparsed_range {:?} does not enclose sliced span {:?}",
                    summary.reparsed_range,
                    inspected
                );
            }

            assert_chunk_invariants(&parser, &doc, &format!("step {step}"));
            assert_eq!(
                parser.tree(&doc),
                parse(&doc, options),
                "step {step} mismatch for doc={doc:?}"
            );
        }
    }
}

#[test]
fn heading_turned_into_paragraph_before_long_blank_run_bounds_expansion() {
    let options = Options::extended();
    let mut doc = format!("# a\n{}", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);

    // Replacing `# a` with `b` turns the heading into a paragraph that
    // needs only a couple of blank lines to close, not all 400,000 blank lines.
    doc.replace_range(0..3, "b");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..3, 1), &c);
    assert!(summary.reparsed_range.end() <= 4);
    assert_eq!(summary.replaced_range, TextRange::new(0, 3));
    assert!(c.sliced() <= 8, "sliced {}", c.sliced());
    assert_chunk_invariants(&parser, &doc, "heading-to-para");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn shifting_or_editing_shadowed_duplicate_link_defs_preserves_abs_cache() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..2_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let heading_pos = doc.len();
    doc.push_str("# Heading\n\n[k0]: /shadowed\n");

    let mut parser = IncrementalParser::new(&doc, options);
    let links_before = parser.link_defs();

    // Length-changing edit in `# Heading` shifts only the shadowed
    // duplicate `[k0]: /shadowed`, so the cached map must stay intact.
    doc.insert(heading_pos + 2, 'X');
    let summary = parser.apply_edit(
        TextEdit::new(heading_pos + 2..heading_pos + 2, 1),
        doc.as_str(),
    );
    assert!(!summary.defs_changed);
    assert!(Arc::ptr_eq(&links_before, &parser.link_defs()));

    // Blank-chunk length-changing edit right before the shadowed duplicate
    // must also preserve the cached map.
    let blank_pos = doc.find("\n\n[k0]: /shadowed").unwrap() + 1;
    doc.insert(blank_pos, '\n');
    let summary2 = parser.apply_edit(TextEdit::new(blank_pos..blank_pos, 1), doc.as_str());
    assert!(!summary2.defs_changed);
    assert!(Arc::ptr_eq(&links_before, &parser.link_defs()));

    // Editing inside the shadowed duplicate itself must also preserve the
    // cached map.
    let dup_pos = doc.find("/shadowed").unwrap();
    doc.replace_range(dup_pos..dup_pos + 9, "/still-dup");
    let summary3 = parser.apply_edit(TextEdit::new(dup_pos..dup_pos + 9, 10), doc.as_str());
    assert!(!summary3.defs_changed);
    assert!(Arc::ptr_eq(&links_before, &parser.link_defs()));
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn inserting_and_removing_blocks_inside_blank_run_leaves_zero_fragmented_chunks() {
    let options = Options::extended();
    let mut doc = "\n".repeat(40_000);
    let mut parser = IncrementalParser::new(&doc, options);
    assert_eq!(parser.chunks.len(), 1);

    for i in 0..500 {
        let pos = (i * 73) % doc.len();
        doc.insert_str(pos, "# h\n");
        let c_ins = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(pos..pos, 4), &c_ins);
        assert!(c_ins.sliced() <= 8, "insert sliced {}", c_ins.sliced());

        doc.replace_range(pos..pos + 4, "");
        let c_del = CountingSource::new(&doc);
        let _ = parser.apply_edit(TextEdit::new(pos..pos + 4, 0), &c_del);
        assert_eq!(c_del.sliced(), 0, "delete sliced {}", c_del.sliced());
        assert_eq!(
            parser.chunks.len(),
            1,
            "chunk tree fragmented at step {i}: {} chunks",
            parser.chunks.len()
        );
    }
    assert_chunk_invariants(&parser, &doc, "no-fragmentation");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn inserting_lf_and_text_inside_or_at_end_of_cr_run_backs_up_one_byte() {
    let options = Options::extended();
    let mut doc = "\r".repeat(400_000);
    let mut parser = IncrementalParser::new(&doc, options);

    // Inserting `\nx` inside a standalone-CR run backs up over only the
    // single preceding `\r`.
    doc.insert_str(300_000, "\nx");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(300_000..300_000, 2), &c);
    assert!(c.sliced() < 32, "middle CR+LF+text sliced {}", c.sliced());
    assert_eq!(summary.reparsed_range.start(), 299_999);
    assert_chunk_invariants(&parser, &doc, "middle-cr-lf-x");
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Inserting `\nx` at EOF after a standalone-CR run also backs up over
    // only the single preceding `\r`.
    let mut eof_doc = "\r".repeat(400_000);
    let mut eof_parser = IncrementalParser::new(&eof_doc, options);
    let end = eof_doc.len();
    eof_doc.push_str("\nx");
    let c_eof = CountingSource::new(&eof_doc);
    let s_eof = eof_parser.apply_edit(TextEdit::new(end..end, 2), &c_eof);
    assert!(
        c_eof.sliced() < 16,
        "eof CR+LF+text sliced {}",
        c_eof.sliced()
    );
    assert_eq!(s_eof.reparsed_range, TextRange::new(399_999, 400_002));
    assert_chunk_invariants(&eof_parser, &eof_doc, "eof-cr-lf-x");
    assert_eq!(eof_parser.tree(&eof_doc), parse(&eof_doc, options));
}

#[test]
fn cold_query_on_trailing_newline_of_large_paragraph_skips_inline_parsing() {
    let options = Options::extended();
    let mut doc = "a".repeat(399_999);
    doc.push('\n');
    let parser = IncrementalParser::new(&doc, options);
    let para_range = parser.block_range(0).unwrap();
    assert_eq!(para_range, TextRange::new(0, 399_999));

    // Querying only the trailing newline byte (399_999..400_000) does not
    // overlap the paragraph's range, so it must read zero bytes and skip
    // inline parsing.
    let c = CountingSource::new(&doc);
    let tree = parser.tree_in_range(&c, TextRange::new(399_999, 400_000));
    assert!(tree.blocks.is_empty());
    assert_eq!(c.sliced(), 0);
}

#[test]
fn indented_blank_line_before_long_newline_run_bounds_expansion() {
    let options = Options::extended();
    let mut doc = format!("# h\n {}", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);

    doc.replace_range(0..4, "foo\n");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..4, 4), &c);
    assert!(summary.reparsed_range.end() <= 8);
    assert_eq!(summary.replaced_range, TextRange::new(0, 6));
    assert!(c.sliced() <= 16, "sliced {}", c.sliced());
    assert_chunk_invariants(&parser, &doc, "indented-blank-run");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn appending_blank_lines_after_open_containers_stays_linear() {
    let options = Options::extended();
    for initial in ["- a\n\n", "[^1]: note\n\n", "    code\n\n"] {
        let mut doc = String::from(initial);
        let mut parser = IncrementalParser::new(&doc, options);
        let _ = parser.tree(&doc);
        let mut total_sliced = 0usize;
        for _ in 0..1_000 {
            let end = doc.len();
            doc.push('\n');
            let c = CountingSource::new(&doc);
            let _ = parser.apply_edit(TextEdit::new(end..end, 1), &c);
            total_sliced += c.sliced();
        }
        assert_eq!(
            total_sliced, 1_000,
            "initial {initial:?} sliced {total_sliced}"
        );
        let c_q = CountingSource::new(&doc);
        let _ = parser.tree_in_range(&c_q, parser.block_range(0).unwrap());
        assert_eq!(c_q.sliced(), 0);
        assert_chunk_invariants(&parser, &doc, initial);
        assert_eq!(parser.tree(&doc), parse(&doc, options));
    }
}

#[test]
fn unclosed_fence_before_long_blank_run_grows_geometrically_relative_to_window() {
    let options = Options::extended();
    let mut doc = format!("# {}\n{}", "a".repeat(400_000), "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);

    doc.replace_range(0..2, "```\n");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..2, 4), &c);
    assert_eq!(summary.reparsed_range, TextRange::new(0, doc.len()));
    assert!(
        c.sliced() <= doc.len() * 3,
        "expected <= 3x doc len ({}), sliced {}",
        doc.len() * 3,
        c.sliced()
    );
    assert_chunk_invariants(&parser, &doc, "unclosed-fence-geometric");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn speculative_unclosed_frontmatter_resync_leaves_no_fragmented_blank_chunks() {
    let options = Options::extended();
    let mut doc = format!("# h\n{}# end\n", "\n".repeat(4_000));
    let mut parser = IncrementalParser::new(&doc, options);
    let initial_chunks = parser.chunks.len();
    assert_eq!(initial_chunks, 3);

    for _ in 0..20 {
        doc.insert_str(0, "---\n");
        let _ = parser.apply_edit(TextEdit::new(0..0, 4), doc.as_str());
        doc.drain(..4);
        let _ = parser.apply_edit(TextEdit::new(0..4, 0), doc.as_str());
        assert_eq!(parser.chunks.len(), initial_chunks);
    }
    assert_chunk_invariants(&parser, &doc, "fm-no-frag");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn unclosed_html_and_code_blocks_keep_trailing_empty_lines_in_block_chunk() {
    let options = Options::extended();
    for initial in ["<pre>\n\n", "```\n\n", "> <pre>\n>\n\n"] {
        let mut doc = String::from(initial);
        let mut parser = IncrementalParser::new(&doc, options);
        assert_chunk_invariants(&parser, &doc, initial);
        let end = doc.len();
        apply_string_edit(&mut doc, &mut parser, end..end, "\n");
        assert_chunk_invariants(&parser, &doc, "after-newline");
    }
}

#[test]
fn cr_trailing_on_open_container_merges_with_inserted_lf() {
    let options = Options::extended();
    let mut doc = String::from("- x\r\rnext");
    let mut parser = IncrementalParser::new(&doc, options);
    assert_chunk_invariants(&parser, &doc, "list-cr-cr");
    apply_string_edit(&mut doc, &mut parser, 4..5, "\n");
    assert_chunk_invariants(&parser, &doc, "list-crlf");
}

#[test]
fn initial_reparse_before_long_newline_run_with_leading_space_stays_local() {
    let options = Options::extended();
    let mut doc = format!("# h\n {}", "\n".repeat(400_000));
    let mut parser = IncrementalParser::new(&doc, options);

    doc.insert(5, 'x');
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(5..5, 1), &c);
    assert_eq!(summary.reparsed_range, TextRange::new(4, 8));
    assert!(c.sliced() <= 16, "sliced {}", c.sliced());
    assert_chunk_invariants(&parser, &doc, "initial-space-newlines");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn unclosed_fence_across_many_short_headings_expands_logarithmically_per_step() {
    let options = Options::extended();
    let mut doc = "# h\n".repeat(20_000);
    let mut parser = IncrementalParser::new(&doc, options);

    doc.replace_range(0..4, "```\n");
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..4, 4), &c);
    assert_eq!(summary.reparsed_range, TextRange::new(0, doc.len()));
    assert!(
        c.sliced() <= doc.len() * 3,
        "expected <= 3x doc len ({}), sliced {}",
        doc.len() * 3,
        c.sliced()
    );
    assert_chunk_invariants(&parser, &doc, "many-headings-fence");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn editing_first_blank_line_or_eof_spaces_after_paragraph_preserves_block_and_cache() {
    let options = Options::extended();

    // Deleting the first of 10 blank lines after a 400KB paragraph reads 0
    // bytes and keeps the paragraph's inline cache warm.
    let mut doc = format!("a{}\n{}", "a".repeat(400_000), "\n".repeat(10));
    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.tree(&doc);
    let blank_start = doc.len() - 10;
    doc.remove(blank_start);
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(blank_start..blank_start + 1, 0), &c);
    assert_eq!(c.sliced(), 0);
    assert_eq!(summary.reused_prefix_blocks, 1);
    let c_q = CountingSource::new(&doc);
    let _ = parser.blocks_in_range(&c_q, TextRange::new(0, 1));
    assert_eq!(c_q.sliced(), 0);
    assert_chunk_invariants(&parser, &doc, "para-del-first-blank");
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Appending 1,000 spaces individually to `"a\n"` stays linear instead
    // of rescanning the growing space run.
    let mut sp_doc = String::from("a\n");
    let mut sp_parser = IncrementalParser::new(&sp_doc, options);
    let mut total_sliced = 0usize;
    for _ in 0..1_000 {
        let end = sp_doc.len();
        sp_doc.push(' ');
        let cs = CountingSource::new(&sp_doc);
        let _ = sp_parser.apply_edit(TextEdit::new(end..end, 1), &cs);
        total_sliced += cs.sliced();
    }
    assert!(total_sliced <= 1_010, "sliced {total_sliced}");
    assert_chunk_invariants(&sp_parser, &sp_doc, "para-eof-spaces");
    assert_eq!(sp_parser.tree(&sp_doc), parse(&sp_doc, options));
}

#[test]
fn blocks_in_range_resolves_inlines_without_rebuilding_shifted_link_defs_cache() {
    let options = Options::extended();
    let mut doc = String::from("# [k0]\n\n");
    for i in 0..5_000 {
        doc.push_str(&format!("[k{i}]: /url-{i}\n\n"));
    }
    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.link_defs();

    // Length-changing edit before all 5,000 link definitions marks
    // `cached_abs_link_defs` stale without synchronously dropping it, while
    // `blocks_in_range` resolves `[k0]` from `resolved_link_defs` without
    // rebuilding `cached_abs_link_defs`.
    doc.insert(0, '#');
    let summary = parser.apply_edit(TextEdit::new(0..0, 1), doc.as_str());
    assert!(!summary.defs_changed);
    assert_eq!(summary.reused_suffix_blocks, 5_000);
    assert!(
        parser
            .cached_abs_link_defs
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.stale)
    );

    let blocks = parser.blocks_in_range(&doc, TextRange::new(0, 8));
    assert_eq!(blocks.len(), 1);
    assert!(
        parser
            .cached_abs_link_defs
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.stale)
    );
    let BlockKind::Heading { inlines, .. } = &blocks[0].kind else {
        panic!("expected heading");
    };
    assert!(matches!(
        &inlines[0].kind,
        InlineKind::Link { destination, .. } if destination.as_ref() == "/url-0"
    ));
    assert_eq!(blocks, parse(&doc, options).blocks[..1]);
}

#[test]
fn editing_indented_closing_blank_line_preserves_indentation_and_offsets() {
    let options = Options::extended();

    // Exact repro: inserting `\n` inside the leading spaces of a closing
    // blank line must preserve both the untouched indentation and the
    // following closing newline without underflowing.
    let mut doc = String::from("a\n  \nb");
    let mut parser = IncrementalParser::new(&doc, options);
    apply_string_edit(&mut doc, &mut parser, 3..3, "\n");
    assert_chunk_invariants(&parser, &doc, "indented-closing-insert-lf");
    assert_eq!(parser.block_range(1), Some(TextRange::new(6, 7)));

    // Exhaustive edits across the indentation and closing newline, with and
    // without a trailing block or extra blank lines.
    for base in [
        "a\n  \nb",
        "a\n  \n\nb",
        "a\n  \n",
        "a\n  \r\nb",
        "a\r  \nb",
    ] {
        for start in 2..=base.len() {
            if !base.is_char_boundary(start) {
                continue;
            }
            for end in start..=base.len() {
                if !base.is_char_boundary(end) {
                    continue;
                }
                for repl in ["", " ", "\t", "\n", "\r", "\r\n", " \n "] {
                    let mut d = String::from(base);
                    let mut p = IncrementalParser::new(&d, options);
                    apply_string_edit(&mut d, &mut p, start..end, repl);
                    assert_chunk_invariants(
                        &p,
                        &d,
                        &format!("base={base:?} range={start}..{end} repl={repl:?}"),
                    );
                }
            }
        }
    }
}

#[test]
fn shadowed_duplicate_link_def_edits_skip_rebuild_even_with_cold_abs_cache() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..1_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let mid_dup_pos = doc.len();
    doc.push_str("[k0]: /mid-shadow\n\n");
    for i in 1_000..2_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    doc.push_str("[k0]: /end-shadow\n");

    let mut parser = IncrementalParser::new(&doc, options);
    assert!(parser.cached_abs_link_defs.lock().unwrap().is_none());
    let initial_rebuilds = parser.link_def_rebuilds;

    // Query only via `blocks_in_range` so `cached_abs_link_defs` stays
    // cold.
    let _ = parser.blocks_in_range(&doc, TextRange::new(0, 20));
    assert!(parser.cached_abs_link_defs.lock().unwrap().is_none());

    // Edit the destination of the middle shadowed duplicate (with link defs
    // both before and after it): must not rebuild `resolved_link_defs`.
    let mid_dest = mid_dup_pos + 6;
    doc.replace_range(mid_dest..mid_dest + 11, "/mid-edited");
    let s1 = parser.apply_edit(TextEdit::new(mid_dest..mid_dest + 11, 11), doc.as_str());
    assert!(!s1.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);
    assert!(parser.cached_abs_link_defs.lock().unwrap().is_none());

    // Delete the middle shadowed duplicate: must not rebuild.
    doc.replace_range(mid_dup_pos..mid_dup_pos + 17, "");
    let s2 = parser.apply_edit(
        TextEdit::new(mid_dup_pos..mid_dup_pos + 17, 0),
        doc.as_str(),
    );
    assert!(!s2.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    // Edit and delete the trailing shadowed duplicate, then re-insert one
    // at EOF (no suffix link defs): none should rebuild.
    let end_dest = doc.find("/end-shadow").unwrap();
    doc.replace_range(end_dest..end_dest + 11, "/end-edited");
    let s3 = parser.apply_edit(TextEdit::new(end_dest..end_dest + 11, 11), doc.as_str());
    assert!(!s3.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    let end_def = doc.rfind("[k0]: /end-edited").unwrap();
    doc.replace_range(end_def..end_def + 17, "");
    let s4 = parser.apply_edit(TextEdit::new(end_def..end_def + 17, 0), doc.as_str());
    assert!(!s4.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    let eof = doc.len();
    doc.push_str("\n[k1999]: /eof-dup\n");
    let s5 = parser.apply_edit(TextEdit::new(eof..eof, 19), doc.as_str());
    assert!(!s5.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    // Indenting the winning `[k0]: /u0` preserves its semantic value;
    // a subsequent destination edit updates only `[k0]` in-place without
    // rebuilding the document-wide definition maps.
    doc.insert(0, ' ');
    let s6 = parser.apply_edit(TextEdit::new(0..0, 1), doc.as_str());
    assert!(!s6.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    let win_dest = doc.find("/u0").unwrap();
    doc.replace_range(win_dest..win_dest + 3, "/u0-new");
    let s7 = parser.apply_edit(TextEdit::new(win_dest..win_dest + 3, 7), doc.as_str());
    assert!(s7.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    // Inserting a new `[k1999]: /override` BEFORE the existing `[k1999]`
    // updates `[k1999]` in-place without rebuilding both maps.
    let before_k1999 = 0;
    let ins = "[k1999]: /override\n\n";
    doc.insert_str(before_k1999, ins);
    let s8 = parser.apply_edit(
        TextEdit::new(before_k1999..before_k1999, ins.len()),
        doc.as_str(),
    );
    assert!(s8.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    assert_chunk_invariants(&parser, &doc, "cold-cache-shadowed-defs");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn non_root_blank_indentation_edits_stay_local_and_preserve_container_cache() {
    let options = Options::extended();
    for (prefix, has_inline_cache) in [
        ("- a\n", true),
        ("[^1]: note\n", true),
        ("    code\n", false),
    ] {
        let mut doc = format!("{prefix}  {}", "\n".repeat(400_000));
        let mut parser = IncrementalParser::new(&doc, options);
        let _ = parser.tree(&doc);

        // Deleting one leading space on the first blank line after the
        // open container must not reparse the container or the 400k
        // newlines.
        let space_pos = prefix.len();
        doc.remove(space_pos);
        let c = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(space_pos..space_pos + 1, 0), &c);
        assert_eq!(c.sliced(), 0, "prefix={prefix:?} sliced {}", c.sliced());
        assert_eq!(summary.reused_prefix_blocks, 1);

        if has_inline_cache {
            let c_q = CountingSource::new(&doc);
            let _ = parser.blocks_in_range(&c_q, parser.block_range(0).unwrap());
            assert_eq!(c_q.sliced(), 0, "container inline cache was discarded");
        }

        // Replace the remaining space with `\r` so it merges into CRLF with
        // the following newline run in O(log N) without reading the 400k
        // newlines.
        doc.replace_range(space_pos..space_pos + 1, "\r");
        let c_cr = CountingSource::new(&doc);
        let s_cr = parser.apply_edit(TextEdit::new(space_pos..space_pos + 1, 1), &c_cr);
        assert_eq!(c_cr.sliced(), 1);
        assert_eq!(s_cr.reused_prefix_blocks, 1);

        assert_chunk_invariants(&parser, &doc, prefix);
        assert_eq!(parser.tree(&doc), parse(&doc, options));
    }

    // With a following block, deleting indentation stays local while
    // deleting the line ending falls back to reparsing so indentation can
    // merge into the container.
    for base in ["- a\n  \n# h\n", "    code\n  \n# h\n"] {
        let mut doc = String::from(base);
        let mut parser = IncrementalParser::new(&doc, options);
        let space_pos = doc.find("  \n").unwrap();
        doc.remove(space_pos);
        let c = CountingSource::new(&doc);
        let s = parser.apply_edit(TextEdit::new(space_pos..space_pos + 1, 0), &c);
        assert_eq!(c.sliced(), 0);
        assert_eq!(s.reused_prefix_blocks, 1);
        assert_eq!(s.reused_suffix_blocks, 1);
        assert_chunk_invariants(&parser, &doc, base);
        assert_eq!(parser.tree(&doc), parse(&doc, options));

        // Deleting the newline turns `" # h\n"` into a continuation line.
        let nl_pos = doc.find(" \n").unwrap() + 1;
        apply_string_edit(&mut doc, &mut parser, nl_pos..nl_pos + 1, "");
        assert_chunk_invariants(&parser, &doc, "merged-cont");
    }
}

#[test]
fn incomplete_frontmatter_fence_fragment_does_not_restart_from_zero() {
    let options = Options::extended();
    for (opener, candidate) in [("---\n", "..."), ("---\n", "---"), ("+++\n", "+++")] {
        let prefix = format!("{opener}{}\n\n", "a".repeat(400_000));
        let base = format!("{prefix}hello\n\n# x\n");
        let insert_pos = prefix.len();

        // Inserting a fence token directly before `hello` produces
        // `...hello` / `---hello` / `+++hello`, which is not a closing
        // fence and must stay local without reparsing the 400KB prefix.
        let mut doc = base.clone();
        let mut parser = IncrementalParser::new(&doc, options);
        let _ = parser.blocks_in_range(&doc, TextRange::new(0, 64));

        doc.insert_str(insert_pos, candidate);
        let c = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(insert_pos..insert_pos, candidate.len()), &c);
        assert!(
            summary.reused_prefix_blocks > 0,
            "opener={opener:?} candidate={candidate:?} reparsed prefix"
        );
        assert!(summary.reparsed_range.start() >= insert_pos);
        assert!(c.sliced() < 64, "sliced {}", c.sliced());
        let c_q = CountingSource::new(&doc);
        let _ = parser.blocks_in_range(&c_q, TextRange::new(0, 64));
        assert_eq!(c_q.sliced(), 0, "prefix cache was discarded");
        assert_chunk_invariants(&parser, &doc, candidate);
        assert_eq!(parser.tree(&doc), parse(&doc, options));

        // Inserting a complete closing fence line (`...\n`) DOES restart
        // from byte 0 and closes the frontmatter block.
        let mut close_doc = base;
        let mut close_parser = IncrementalParser::new(&close_doc, options);
        let close_line = format!("{candidate}\n");
        apply_string_edit(
            &mut close_doc,
            &mut close_parser,
            insert_pos..insert_pos,
            &close_line,
        );
        assert!(matches!(
            close_parser.blocks_in_range(&close_doc, TextRange::new(0, 1))[0].kind,
            BlockKind::Frontmatter { .. }
        ));

        // Inserting a closing fence at actual EOF (no trailing newline)
        // also closes the frontmatter block.
        let mut eof_doc = prefix;
        let mut eof_parser = IncrementalParser::new(&eof_doc, options);
        let eof = eof_doc.len();
        apply_string_edit(&mut eof_doc, &mut eof_parser, eof..eof, candidate);
        assert!(matches!(
            eof_parser.blocks_in_range(&eof_doc, TextRange::new(0, 1))[0].kind,
            BlockKind::Frontmatter { .. }
        ));
    }
}

#[test]
fn updating_winning_and_relabeling_shadowed_link_defs_skip_global_rebuilds() {
    let options = Options::extended();
    let mut doc = String::from("[a]: /win-a\n\n[b]: /win-b\n\n");
    let dup_pos = doc.len();
    doc.push_str("[a]: /dup\n\n");
    for i in 0..2_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    doc.push_str("[b]: /fallback-b\n");

    let mut parser = IncrementalParser::new(&doc, options);
    assert!(parser.cached_abs_link_defs.lock().unwrap().is_none());
    let initial_rebuilds = parser.link_def_rebuilds;

    // Relabeling a shadowed duplicate from `[a]` to `[b]` with 2,000
    // following definitions and a cold absolute cache must not rebuild.
    doc.replace_range(dup_pos + 1..dup_pos + 2, "b");
    let s1 = parser.apply_edit(TextEdit::new(dup_pos + 1..dup_pos + 2, 1), doc.as_str());
    assert!(!s1.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);
    assert!(parser.cached_abs_link_defs.lock().unwrap().is_none());

    // Editing one character in winning `[a]: /win-a` must update only `[a]`
    // in-place without rebuilding both definition maps.
    doc.replace_range(10..11, "Z");
    let s2 = parser.apply_edit(TextEdit::new(10..11, 1), doc.as_str());
    assert!(s2.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    // Deleting winning `[b]: /win-b` promotes the duplicate `[b]: /dup`
    // without rebuilding both maps.
    let b_pos = doc.find("[b]: /win-b\n\n").unwrap();
    doc.replace_range(b_pos..b_pos + 13, "");
    let s3 = parser.apply_edit(TextEdit::new(b_pos..b_pos + 13, 0), doc.as_str());
    assert!(s3.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);

    assert_chunk_invariants(&parser, &doc, "incremental-link-def-updates");
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Force order-key relabeling by repeatedly bisecting the exact same
    // interior gap between two link definitions 140 times.
    let mut bisect_doc = String::from("[first]: /1\n\n[last]: /2\n");
    let mut bisect_parser = IncrementalParser::new(&bisect_doc, options);
    let insert_at = "[first]: /1\n\n".len();
    for i in 0..140 {
        let line = format!("[m{i}]: /m{i}\n\n");
        bisect_doc.insert_str(insert_at, &line);
        let _ = bisect_parser.apply_edit(
            TextEdit::new(insert_at..insert_at, line.len()),
            bisect_doc.as_str(),
        );
    }
    assert!(bisect_parser.link_def_rebuilds >= 2);
    assert_chunk_invariants(&bisect_parser, &bisect_doc, "forced-order-relabel");
    assert_eq!(bisect_parser.tree(&bisect_doc), parse(&bisect_doc, options));
}

#[test]
fn sibling_footnote_definitions_preserve_correctness_across_edits() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..50 {
        doc.push_str(&format!("[^f{i}]: note {i}\n\n"));
    }
    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.tree(&doc);

    // Editing a footnote body, breaking an opener with and without a blank
    // line, turning a footnote into an unclosed fence, and indenting a
    // footnote after a list must all match full parsing.
    let mid_pos = doc.find("note 25").unwrap();
    apply_string_edit(&mut doc, &mut parser, mid_pos..mid_pos + 7, "edited 25");
    let colon_pos = doc.find("[^f25]:").unwrap() + 6;
    apply_string_edit(&mut doc, &mut parser, colon_pos..colon_pos + 1, "");
    assert_chunk_invariants(&parser, &doc, "sibling-footnotes");

    let mut lazy_fn = String::from("[^a]: body\n[^b]: next\n");
    let mut lazy_fn_parser = IncrementalParser::new(&lazy_fn, options);
    apply_string_edit(&mut lazy_fn, &mut lazy_fn_parser, 15..16, "");
    assert_eq!(lazy_fn_parser.block_count(), 1);
    assert_chunk_invariants(&lazy_fn_parser, &lazy_fn, "adjacent-footnote-break-lazy");

    let mut fence_doc = String::from("[^a]: body\n\n[^b]: next\n");
    let mut fence_parser = IncrementalParser::new(&fence_doc, options);
    apply_string_edit(&mut fence_doc, &mut fence_parser, 0..10, "```");
    assert_chunk_invariants(&fence_parser, &fence_doc, "footnote-to-unclosed-fence");

    let mut list_doc = String::from("10. item\n\n  [^b]: indented\n");
    let mut list_parser = IncrementalParser::new(&list_doc, options);
    apply_string_edit(&mut list_doc, &mut list_parser, 0..3, "-");
    assert_chunk_invariants(&list_parser, &list_doc, "list-indent-swallows-footnote");
}

#[test]
fn deleting_blocks_with_many_blank_chunks_compacts_stale_cache_handles() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..5_000 {
        doc.push_str(&format!("# h{i}\n"));
    }
    let headings_end = doc.len();
    for _ in 0..5_000 {
        doc.push_str(" \n");
    }
    doc.push_str("# end\n");

    let mut parser = IncrementalParser::new(&doc, options);
    let _ = parser.tree(&doc);
    assert_eq!(parser.populated_caches.lock().unwrap().len(), 5_001);

    // Deleting all 5,000 initial headings leaves 10,000 blank chunks and 1
    // block; stale `Weak<GreenChunk>` handles must compact immediately
    // based on `block_count` rather than waiting on `chunks.len()`.
    doc.drain(..headings_end);
    let _ = parser.apply_edit(TextEdit::new(0..headings_end, 0), doc.as_str());
    assert_eq!(parser.block_count(), 1);
    let tracked = parser.populated_caches.lock().unwrap();
    assert!(
        tracked.len() <= 2,
        "expected compacted cache handles, got len {}",
        tracked.len()
    );
    assert!(
        tracked.capacity() <= 256,
        "expected shrunk cache Vec capacity, got {}",
        tracked.capacity()
    );
    drop(tracked);
    assert_chunk_invariants(&parser, &doc, "blank-dominated-compaction");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn indented_sibling_footnote_does_not_restart_from_root() {
    let options = Options::extended();
    let mut doc = String::from("[^a]: one\n    [^b]: two");
    let mut parser = IncrementalParser::new(&doc, options);
    assert_chunk_invariants(&parser, &doc, "indented-sibling-init");

    // Appending `!` to the indented sibling footnote must keep it parsed as
    // a sibling footnote (via `[^a]` stripping 4 columns), NOT turn it into
    // an indented code block.
    let end = doc.len();
    apply_string_edit(&mut doc, &mut parser, end..end, "!");
    assert_chunk_invariants(&parser, &doc, "indented-sibling-append");
    assert_eq!(parser.block_count(), 2);

    // Also test editing in the middle of a chain of indented siblings.
    let mut chain = String::from("[^a]: one\n    [^b]: two\n    [^c]: three\n");
    let mut chain_parser = IncrementalParser::new(&chain, options);
    let pos = chain.find("two").unwrap();
    apply_string_edit(&mut chain, &mut chain_parser, pos..pos + 3, "TWO");
    assert_chunk_invariants(&chain_parser, &chain, "indented-sibling-chain");
}

#[test]
fn bulk_deleting_winning_link_defs_resolves_in_single_suffix_pass() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..4_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let half = doc.len();
    for i in 4_000..8_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    // Add one fallback for `[k0]` in the suffix so both promotion and
    // deletion are exercised in the same bulk edit.
    doc.push_str("[k0]: /fallback-0\n");

    let mut parser = IncrementalParser::new(&doc, options);
    let initial_rebuilds = parser.link_def_rebuilds;

    doc.drain(..half);
    let summary = parser.apply_edit(TextEdit::new(0..half, 0), doc.as_str());
    assert!(summary.defs_changed);
    assert_eq!(parser.link_def_rebuilds, initial_rebuilds);
    assert_eq!(parser.resolved_link_defs.len(), 4_001);
    assert_eq!(
        parser
            .resolved_link_defs
            .get(&crate::text::LabelKey::new("k0"))
            .unwrap()
            .destination
            .as_ref(),
        "/fallback-0"
    );
    assert_chunk_invariants(&parser, &doc, "bulk-delete-link-defs");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn shadowed_and_local_footnote_label_edits_skip_full_set_rebuilds() {
    let options = Options::extended();
    let mut doc = String::new();
    for i in 0..4_000 {
        doc.push_str(&format!("[^k{i}]: note {i}\n\n"));
    }
    let dup_pos = doc.len();
    doc.push_str("[^k0]: shadowed duplicate\n");

    let mut parser = IncrementalParser::new(&doc, options);
    let initial_fn_rebuilds = parser.footnote_def_rebuilds;
    let retained_tree = parser.tree_in_range(&doc, TextRange::new(0, 16));
    let fn_arc_before = Arc::clone(&retained_tree.footnote_defs);

    // Renaming a shadowed duplicate from `[^k0]` to `[^k1]` after 4,000
    // footnotes must neither rebuild the set nor invalidate the cached
    // snapshot `Arc`.
    doc.replace_range(dup_pos + 3..dup_pos + 4, "1");
    let s1 = parser.apply_edit(TextEdit::new(dup_pos + 3..dup_pos + 4, 1), doc.as_str());
    assert!(!s1.defs_changed);
    assert_eq!(parser.footnote_def_rebuilds, initial_fn_rebuilds);
    let after_dup = parser.tree_in_range(&doc, TextRange::new(0, 16));
    assert!(Arc::ptr_eq(&fn_arc_before, &after_dup.footnote_defs));

    // Adding a new winning footnote and deleting a winning footnote (with
    // fallback for `[^k1]`) also update incrementally without cloning the
    // retained snapshot during `apply_edit`.
    let eof = doc.len();
    doc.push_str("\n[^brand_new]: added\n");
    let s2 = parser.apply_edit(TextEdit::new(eof..eof, 21), doc.as_str());
    assert!(s2.defs_changed);
    assert_eq!(parser.footnote_def_rebuilds, initial_fn_rebuilds);
    assert!(
        parser
            .cached_footnote_defs
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.stale)
    );

    // Delete the first `[^k1]: note 1\n\n` so the trailing `[^k1]` becomes
    // the winner without changing `defs_changed`.
    let k1_pos = doc.find("[^k1]: note 1\n\n").unwrap();
    doc.replace_range(k1_pos..k1_pos + 15, "");
    let s3 = parser.apply_edit(TextEdit::new(k1_pos..k1_pos + 15, 0), doc.as_str());
    assert!(!s3.defs_changed);
    assert_eq!(parser.footnote_def_rebuilds, initial_fn_rebuilds);

    // Case-only edit on a winning footnote marks the released cached
    // snapshot stale without synchronously dropping it during `apply_edit`.
    let weak_fn = {
        let t = parser.tree_in_range(&doc, TextRange::new(0, 16));
        Arc::downgrade(&t.footnote_defs)
    };
    assert_eq!(weak_fn.strong_count(), 1);
    let k0_pos = doc.find("[^k0]:").unwrap();
    doc.replace_range(k0_pos + 2..k0_pos + 3, "K");
    let s4 = parser.apply_edit(TextEdit::new(k0_pos + 2..k0_pos + 3, 1), doc.as_str());
    assert!(!s4.defs_changed);
    assert_eq!(parser.footnote_def_rebuilds, initial_fn_rebuilds);
    assert_eq!(
        weak_fn.strong_count(),
        1,
        "case-only footnote edit dropped released snapshot eagerly"
    );
    assert!(
        parser
            .cached_footnote_defs
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.stale)
    );
    assert_eq!(
        parser
            .footnote_defs()
            .get(&crate::text::LabelKey::new("k0"))
            .unwrap()
            .as_str(),
        "K0"
    );
    // Retained snapshot still sees the old spelling undisturbed.
    assert_eq!(
        retained_tree
            .footnote_defs
            .get(&crate::text::LabelKey::new("k0"))
            .unwrap()
            .as_str(),
        "k0"
    );

    assert_chunk_invariants(&parser, &doc, "incremental-footnote-defs");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn consecutive_duplicate_link_def_edit_preserves_abs_cache_and_unique_removals_skip_suffix_scan() {
    let options = Options::extended();
    let mut doc = String::from("[a]: /first\n[a]: /second\n\n");
    for i in 0..5_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let mut parser = IncrementalParser::new(&doc, options);
    let old_links = parser.link_defs();

    // Editing `/second` -> `/zecond` reparses both `[a]` definitions in one
    // window, yet the winning `[a]: /first` is byte-for-byte unchanged so
    // the cached absolute map must remain shared.
    let s_pos = doc.find("second").unwrap();
    doc.replace_range(s_pos..s_pos + 1, "z");
    let r1 = parser.apply_edit(TextEdit::new(s_pos..s_pos + 1, 1), doc.as_str());
    assert!(!r1.defs_changed);
    assert!(Arc::ptr_eq(&old_links, &parser.link_defs()));
    assert_eq!(parser.suffix_def_scans, 0);

    // Renaming a unique winning link label `[k0]` -> `[z0]` before 4,999
    // following definitions must skip the suffix traversal completely.
    let k0_pos = doc.find("[k0]:").unwrap();
    doc.replace_range(k0_pos + 1..k0_pos + 2, "z");
    let r2 = parser.apply_edit(TextEdit::new(k0_pos + 1..k0_pos + 2, 1), doc.as_str());
    assert!(r2.defs_changed);
    assert_eq!(parser.suffix_def_scans, 0);

    // Renaming a unique winning footnote label before 5,000 following
    // footnotes must also skip the suffix traversal completely.
    let mut fn_doc = String::new();
    for i in 0..5_000 {
        fn_doc.push_str(&format!("[^f{i}]: note {i}\n\n"));
    }
    let mut fn_parser = IncrementalParser::new(&fn_doc, options);
    fn_doc.replace_range(2..3, "z");
    let r3 = fn_parser.apply_edit(TextEdit::new(2..3, 1), fn_doc.as_str());
    assert!(r3.defs_changed);
    assert_eq!(fn_parser.suffix_def_scans, 0);

    assert_chunk_invariants(&parser, &doc, "consecutive-dup-and-unique-link");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
    assert_chunk_invariants(&fn_parser, &fn_doc, "unique-footnote-rename");
    assert_eq!(fn_parser.tree(&fn_doc), parse(&fn_doc, options));
}

#[test]
fn independent_list_blocks_reuse_prefix_suffix_and_caches_across_blank_lines() {
    let options = Options::extended();
    let mut doc = "- a\n\n1. b\n\n".repeat(2_000);
    let mut parser = IncrementalParser::new(&doc, options);
    assert_eq!(parser.block_count(), 4_000);
    let _ = parser.tree(&doc);

    // Editing the final ordered list must reuse all 3,999 preceding list
    // blocks and preserve their inline caches.
    let last_b = doc.rfind('b').unwrap();
    doc.replace_range(last_b..last_b + 1, "B!");
    let c_last = CountingSource::new(&doc);
    let s_last = parser.apply_edit(TextEdit::new(last_b..last_b + 1, 2), &c_last);
    assert_eq!(s_last.reused_prefix_blocks, 3_999);
    assert_eq!(s_last.reused_suffix_blocks, 0);
    assert!(c_last.sliced() < 32, "sliced {}", c_last.sliced());
    let c_q = CountingSource::new(&doc);
    let _ = parser.blocks_in_range(&c_q, parser.block_range(0).unwrap());
    assert_eq!(c_q.sliced(), 0, "first list cache was discarded");

    // Editing a middle list must reuse both prefix and suffix lists.
    let mid_range = parser.block_range(2_000).unwrap();
    let mid_a = mid_range.end() - 1;
    doc.replace_range(mid_a..mid_a + 1, "A!");
    let c_mid = CountingSource::new(&doc);
    let s_mid = parser.apply_edit(TextEdit::new(mid_a..mid_a + 1, 2), &c_mid);
    assert_eq!(s_mid.reused_prefix_blocks, 2_000);
    assert_eq!(s_mid.reused_suffix_blocks, 1_999);
    assert!(c_mid.sliced() < 32, "sliced {}", c_mid.sliced());

    assert_chunk_invariants(&parser, &doc, "independent-lists");
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Guard: changing `- a` to `1. a` before `1. b` merges them into one
    // compatible ordered list rather than falsely resyncing.
    let mut merge_doc = String::from("- a\n\n1. b\n");
    let mut merge_parser = IncrementalParser::new(&merge_doc, options);
    apply_string_edit(&mut merge_doc, &mut merge_parser, 0..1, "1.");
    assert_eq!(merge_parser.block_count(), 1);
    assert_chunk_invariants(&merge_parser, &merge_doc, "compatible-list-merge");

    // Guard: turning `p\n1. b\n` into `p\n1. \n` (empty item after
    // paragraph with no blank line) merges into the paragraph.
    let mut para_list = String::from("p\n1. b\n");
    let mut para_parser = IncrementalParser::new(&para_list, options);
    apply_string_edit(&mut para_list, &mut para_parser, 5..6, "");
    assert_eq!(para_parser.block_count(), 1);
    assert_chunk_invariants(&para_parser, &para_list, "para-empty-list");

    // Guard: a list line that doubles as a GFM table delimiter (`- |` or
    // `- | -`) or follows a definition-only paragraph (`[a]: /u\n- x\n`)
    // preserves exact paragraph-interruption rules.
    for (initial, range, repl) in [
        ("# h\n- |\n", 0..3, "a"),
        ("# h\n- | -\n", 0..3, "x|y"),
        ("# h\n- |\nbody\n", 0..3, "---\nx"),
        ("x\n- a\n", 4..5, "|"),
        ("[a]: /u\n- x\n", 10..11, ""),
    ] {
        let mut d = String::from(initial);
        let mut p = IncrementalParser::new(&d, options);
        apply_string_edit(&mut d, &mut p, range, repl);
        assert_chunk_invariants(&p, &d, initial);
    }

    // Unambiguous paragraph + list pairs (`"text\n- a\n\n".repeat(2_000)`)
    // must reuse prefix and suffix blocks and keep reparsing local.
    let mut pair_doc = "text\n- a\n\n".repeat(2_000);
    let mut pair_parser = IncrementalParser::new(&pair_doc, options);
    assert_eq!(pair_parser.block_count(), 4_000);
    let _ = pair_parser.tree(&pair_doc);

    let mid_text = 10_001; // inside `"text\n"` at pair 1,000
    pair_doc.replace_range(mid_text..mid_text + 1, "X");
    let c_pair = CountingSource::new(&pair_doc);
    let s_pair = pair_parser.apply_edit(TextEdit::new(mid_text..mid_text + 1, 1), &c_pair);
    assert!(
        s_pair.reused_prefix_blocks >= 1_998,
        "reused prefix {}",
        s_pair.reused_prefix_blocks
    );
    assert!(
        s_pair.reused_suffix_blocks >= 1_998,
        "reused suffix {}",
        s_pair.reused_suffix_blocks
    );
    assert!(c_pair.sliced() < 32, "sliced {}", c_pair.sliced());
    assert_chunk_invariants(&pair_parser, &pair_doc, "para-list-pairs");
    assert_eq!(pair_parser.tree(&pair_doc), parse(&pair_doc, options));
}

#[test]
fn deleting_trailing_non_root_blank_line_and_terminating_eof_spaces_stay_local() {
    let options = Options::extended();

    // Deleting the final `" \n"` before `# h\n` when earlier non-root blank
    // lines already separate `- a\n` from `# h\n` must read 0 bytes.
    let mut list_doc = format!("- a\n{}# h\n", " \n".repeat(10_000));
    let mut list_parser = IncrementalParser::new(&list_doc, options);
    let _ = list_parser.tree(&list_doc);
    let del_start = list_doc.len() - 6; // final `" \n"` before `"# h\n"`
    list_doc.replace_range(del_start..del_start + 2, "");
    let c = CountingSource::new(&list_doc);
    let s = list_parser.apply_edit(TextEdit::new(del_start..del_start + 2, 0), &c);
    assert_eq!(c.sliced(), 0, "sliced {}", c.sliced());
    assert_eq!(s.reused_prefix_blocks, 1);
    assert_eq!(s.reused_suffix_blocks, 1);
    assert_chunk_invariants(&list_parser, &list_doc, "delete-final-non-root-blank");
    assert_eq!(list_parser.tree(&list_doc), parse(&list_doc, options));

    // Terminating an indented blank line at EOF after a 400KB paragraph
    // must preserve the paragraph chunk and its inline cache.
    let mut para_doc = format!("{}\n ", "a".repeat(400_000));
    let mut para_parser = IncrementalParser::new(&para_doc, options);
    let _ = para_parser.tree(&para_doc);
    let end = para_doc.len();
    para_doc.push('\n');
    let c_p = CountingSource::new(&para_doc);
    let s_p = para_parser.apply_edit(TextEdit::new(end..end, 1), &c_p);
    assert_eq!(c_p.sliced(), 1, "sliced {}", c_p.sliced());
    assert_eq!(s_p.reused_prefix_blocks, 1);
    let c_q = CountingSource::new(&para_doc);
    let _ = para_parser.blocks_in_range(&c_q, TextRange::new(0, 10));
    assert_eq!(c_q.sliced(), 0, "paragraph inline cache was discarded");
    assert_chunk_invariants(&para_parser, &para_doc, "terminate-eof-spaces-para");
    assert_eq!(para_parser.tree(&para_doc), parse(&para_doc, options));

    // Same for an open list followed by `" "` at EOF when appending `"\n"`.
    let mut open_doc = format!("- {}\n ", "a".repeat(100_000));
    let mut open_parser = IncrementalParser::new(&open_doc, options);
    let _ = open_parser.tree(&open_doc);
    let oend = open_doc.len();
    open_doc.push('\n');
    let c_o = CountingSource::new(&open_doc);
    let s_o = open_parser.apply_edit(TextEdit::new(oend..oend, 1), &c_o);
    assert_eq!(c_o.sliced(), 1, "sliced {}", c_o.sliced());
    assert_eq!(s_o.reused_prefix_blocks, 1);
    let c_oq = CountingSource::new(&open_doc);
    let _ = open_parser.blocks_in_range(&c_oq, TextRange::new(0, 10));
    assert_eq!(c_oq.sliced(), 0, "list inline cache was discarded");
    assert_chunk_invariants(&open_parser, &open_doc, "terminate-eof-spaces-list");
    assert_eq!(open_parser.tree(&open_doc), parse(&open_doc, options));
}

#[test]
fn offset_only_shift_defers_dropping_abs_link_cache_while_semantic_edit_drops_immediately() {
    let options = Options::extended();
    let mut doc = String::from("# Heading\n\n");
    for i in 0..5_000 {
        doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let mut parser = IncrementalParser::new(&doc, options);
    let weak = {
        let map = parser.link_defs();
        Arc::downgrade(&map)
    };
    assert_eq!(weak.strong_count(), 1);

    // Offset-only shift before all 5,000 link definitions marks the cache
    // stale without synchronously dropping the `Arc` during `apply_edit`.
    doc.insert(2, 'X');
    let s1 = parser.apply_edit(TextEdit::new(2..2, 1), doc.as_str());
    assert!(!s1.defs_changed);
    assert_eq!(
        weak.strong_count(),
        1,
        "offset shift dropped cached map eagerly"
    );

    // Next `link_defs()` rebuilds with exact shifted offsets and drops the
    // stale map.
    let refreshed = parser.link_defs();
    assert_eq!(weak.strong_count(), 0);
    assert_eq!(
        refreshed
            .get(&crate::text::LabelKey::new("k0"))
            .unwrap()
            .range
            .start(),
        12
    );

    // Semantic link-definition change invalidates and drops immediately.
    let weak2 = Arc::downgrade(&refreshed);
    drop(refreshed);
    assert_eq!(weak2.strong_count(), 1);
    let u0_pos = doc.find("/u0").unwrap();
    doc.replace_range(u0_pos..u0_pos + 3, "/v0");
    let s2 = parser.apply_edit(TextEdit::new(u0_pos..u0_pos + 3, 3), doc.as_str());
    assert!(s2.defs_changed);
    assert_eq!(weak2.strong_count(), 0);
    assert_eq!(parser.tree(&doc), parse(&doc, options));

    // Offset-only shift of a winning definition inside the reparse window
    // (e.g. inserting into `- a\n\n` right before `[k0]: /u0\n\n`) must
    // also mark the cache stale rather than synchronously dropping it.
    let mut list_doc = String::from("- a\n\n");
    for i in 0..5_000 {
        list_doc.push_str(&format!("[k{i}]: /u{i}\n\n"));
    }
    let mut list_parser = IncrementalParser::new(&list_doc, options);
    let weak_list = {
        let map = list_parser.link_defs();
        Arc::downgrade(&map)
    };
    assert_eq!(weak_list.strong_count(), 1);
    list_doc.insert(3, 'X');
    let sl = list_parser.apply_edit(TextEdit::new(3..3, 1), list_doc.as_str());
    assert!(!sl.defs_changed);
    assert_eq!(
        weak_list.strong_count(),
        1,
        "offset-only in-window shift dropped cached map eagerly"
    );
    let refreshed_list = list_parser.link_defs();
    assert_eq!(weak_list.strong_count(), 0);
    assert_eq!(
        refreshed_list
            .get(&crate::text::LabelKey::new("k0"))
            .unwrap()
            .range
            .start(),
        6
    );
    assert_eq!(list_parser.tree(&list_doc), parse(&list_doc, options));
}

#[test]
fn blockquote_merge_and_indented_code_edits_preserve_correctness() {
    let options = Options::extended();
    let mut doc = "> # title\n    code\n".repeat(50);
    let mut parser = IncrementalParser::new(&doc, options);
    assert_eq!(parser.block_count(), 100);
    let _ = parser.tree(&doc);

    let last_pos = doc.len() - 2;
    apply_string_edit(&mut doc, &mut parser, last_pos..last_pos, "X");
    apply_string_edit(&mut doc, &mut parser, 4..4, "Y");
    assert_chunk_invariants(&parser, &doc, "blockquote-indented-code");

    // Guard: deleting the blank line between `> a\n\n> b\n` merges both
    // blockquotes cleanly.
    let mut bq_doc = String::from("> a\n\n> b\n");
    let mut bq_parser = IncrementalParser::new(&bq_doc, options);
    apply_string_edit(&mut bq_doc, &mut bq_parser, 4..5, "");
    assert_eq!(bq_parser.block_count(), 1);
    assert_chunk_invariants(&bq_parser, &bq_doc, "blockquote-merge");
}

#[test]
fn selective_query_on_same_line_footnote_siblings_skips_non_overlapping_body() {
    let options = Options::extended();

    // Empty first sibling `[^x]: ` followed by a 500KB second sibling:
    // querying only `[^x]:` must read 0 bytes.
    let empty_first = format!("[^x]: [^b]: {}", "a".repeat(500_000));
    let p1 = IncrementalParser::new(&empty_first, options);
    let c1 = CountingSource::new(&empty_first);
    let b1 = p1.blocks_in_range(&c1, TextRange::new(0, 5));
    assert_eq!(b1.len(), 1);
    assert_eq!(c1.sliced(), 0, "sliced {}", c1.sliced());
    assert_eq!(b1, parse(&empty_first, options).blocks[..1]);

    // Multiple empty leading siblings `[^x]: [^y]: [^b]: <500KB>`:
    // querying the first two siblings must still read 0 bytes, while
    // repeated queries for `[^b]` cache the populated sibling so the second
    // query reads 0 bytes.
    let three_siblings = format!("[^x]: [^y]: [^b]: {}", "a".repeat(500_000));
    let p2 = IncrementalParser::new(&three_siblings, options);
    let c2 = CountingSource::new(&three_siblings);
    let b2 = p2.blocks_in_range(&c2, TextRange::new(0, 11));
    assert_eq!(b2.len(), 2);
    assert_eq!(c2.sliced(), 0, "sliced {}", c2.sliced());
    assert_eq!(b2, parse(&three_siblings, options).blocks[..2]);

    let b_range = p2.block_range(2).unwrap();
    let c_first = CountingSource::new(&three_siblings);
    let first_b = p2.blocks_in_range(&c_first, b_range);
    assert_eq!(first_b.len(), 1);
    assert!(c_first.sliced() > 0);

    let c_second = CountingSource::new(&three_siblings);
    let second_b = p2.blocks_in_range(&c_second, b_range);
    assert_eq!(second_b, first_b);
    assert_eq!(c_second.sliced(), 0, "repeated sibling query missed cache");
    assert_eq!(p2.tree(&three_siblings), parse(&three_siblings, options));
}

#[test]
fn per_item_list_leaves_preserve_locality_caches_windowing_and_tightness() {
    let options = Options::extended();

    // Compact `Chunk` size guard (24 bytes max) and direct subtree drop on
    // clearing a large mixed-whitespace document.
    assert!(std::mem::size_of::<Chunk>() <= 24);
    let mut mixed_ws = " \n".repeat(100_000);
    let mut ws_parser = IncrementalParser::new(&mixed_ws, options);
    let old_ws_len = mixed_ws.len();
    mixed_ws.clear();
    let _ = ws_parser.apply_edit(TextEdit::new(0..old_ws_len, 0), mixed_ws.as_str());
    assert_eq!(ws_parser.doc_len(), 0);
    assert_eq!(ws_parser.block_count(), 0);

    // 1. Editing item 50,000 inside a 100,000-item bullet list reparses only
    // that item and preserves inline caches for both earlier and later items.
    let mut big_list = String::new();
    for i in 0..100_000 {
        big_list.push_str(&format!("- item *{i}*\n"));
    }
    let mut parser = IncrementalParser::new(&big_list, options);
    assert_eq!(parser.block_count(), 1);
    let full_list_range = parser.block_range(0).unwrap();
    assert_eq!(full_list_range.start(), 0);

    // Warm inline caches for item 0 and item 99,999 only (viewport queries).
    let item0_range = TextRange::new(0, 12);
    let last_item_start = big_list.rfind("- item").unwrap();
    let item_last_range = TextRange::new(last_item_start, big_list.len() - 1);
    let c_w0 = CountingSource::new(&big_list);
    let b0 = parser.blocks_in_range(&c_w0, item0_range);
    assert_eq!(b0.len(), 1);
    assert!(c_w0.sliced() <= 32, "item0 query sliced {}", c_w0.sliced());
    let c_wlast = CountingSource::new(&big_list);
    let blast = parser.blocks_in_range(&c_wlast, item_last_range);
    assert_eq!(blast.len(), 1);
    assert!(
        c_wlast.sliced() <= 32,
        "last item query sliced {}",
        c_wlast.sliced()
    );

    // Edit item 50,000 in the middle of the 100,000-item list.
    let mid_pos = big_list.find("item *50000*").unwrap();
    big_list.insert(mid_pos + 4, '!');
    let c_mid = CountingSource::new(&big_list);
    let s_mid = parser.apply_edit(TextEdit::new(mid_pos + 4..mid_pos + 4, 1), &c_mid);
    assert_eq!(s_mid.reused_prefix_blocks, 1);
    assert_eq!(s_mid.reused_suffix_blocks, 1);
    assert!(
        c_mid.sliced() <= 48,
        "mid list edit sliced {}",
        c_mid.sliced()
    );

    // Both item 0 and item 99,999 inline caches must still be warm (0 bytes).
    let c_q0 = CountingSource::new(&big_list);
    let _ = parser.blocks_in_range(&c_q0, item0_range);
    assert_eq!(c_q0.sliced(), 0, "item 0 cache was discarded");
    let c_qlast = CountingSource::new(&big_list);
    let _ = parser.blocks_in_range(
        &c_qlast,
        TextRange::new(last_item_start + 1, big_list.len() - 1),
    );
    assert_eq!(c_qlast.sliced(), 0, "item 99999 cache was discarded");

    // 2. Indenting item 50,000 with 2 spaces nests it under item 49,999,
    // backing up by only 1 item instead of all 50,000 earlier items.
    let line50k_start = big_list.find("- item! *50000*").unwrap();
    big_list.insert_str(line50k_start, "  ");
    let c_indent = CountingSource::new(&big_list);
    let s_indent = parser.apply_edit(TextEdit::new(line50k_start..line50k_start, 2), &c_indent);
    assert_eq!(s_indent.reused_prefix_blocks, 1);
    assert_eq!(s_indent.reused_suffix_blocks, 1);
    assert!(
        c_indent.sliced() <= 64,
        "indenting list item sliced {}",
        c_indent.sliced()
    );
    let c_q0_after = CountingSource::new(&big_list);
    let _ = parser.blocks_in_range(&c_q0_after, item0_range);
    assert_eq!(c_q0_after.sliced(), 0, "item 0 cache discarded on indent");

    // 3. Typing in the first paragraph immediately after a 100,000-item list
    // backs up at most 1 item (item 99,999), preserving items 0..99,998.
    let mut list_then_para = format!("{}\nFirst paragraph\n", "- a\n".repeat(100_000));
    let mut ltp_parser = IncrementalParser::new(&list_then_para, options);
    let _ = ltp_parser.blocks_in_range(&list_then_para, TextRange::new(0, 3));
    let para_pos = list_then_para.len() - 1;
    list_then_para.insert(para_pos, '!');
    let c_ltp = CountingSource::new(&list_then_para);
    let s_ltp = ltp_parser.apply_edit(TextEdit::new(para_pos..para_pos, 1), &c_ltp);
    assert_eq!(s_ltp.reused_prefix_blocks, 1);
    assert!(c_ltp.sliced() <= 48, "sliced {}", c_ltp.sliced());
    let c_ltpq = CountingSource::new(&list_then_para);
    let _ = ltp_parser.blocks_in_range(&c_ltpq, TextRange::new(0, 3));
    assert_eq!(c_ltpq.sliced(), 0, "earlier list item cache discarded");
    assert_chunk_invariants(&ltp_parser, &list_then_para, "para-after-100k-list");

    // 4. Windowed viewport queries inside a 50,000-item ordered list return
    // only the overlapping items with exact adjusted `start` and `tight`.
    let mut ord_list = String::new();
    for i in 1..=50_000 {
        ord_list.push_str(&format!("{i}. entry *#{i}*\n"));
    }
    let mut ord_parser = IncrementalParser::new(&ord_list, options);
    let start_25000 = ord_list.find("25000. entry").unwrap();
    let end_25010 = ord_list.find("25010. entry").unwrap();
    let q_win = TextRange::new(start_25000, end_25010);
    let c_win = CountingSource::new(&ord_list);
    let win_blocks = ord_parser.blocks_in_range(&c_win, q_win);
    assert_eq!(win_blocks.len(), 1);
    assert!(c_win.sliced() <= 512, "window sliced {}", c_win.sliced());
    match &win_blocks[0].kind {
        BlockKind::List {
            kind, tight, items, ..
        } => {
            assert_eq!(
                *kind,
                crate::ast::ListKind::Ordered {
                    start: 25_000,
                    delimiter: b'.',
                }
            );
            assert!(*tight);
            assert_eq!(items.len(), 10);
        }
        other => panic!("expected windowed list, got {other:?}"),
    }

    // Inserting a blank line between item 5 and item 6 flips `tight` to false
    // without invalidating item 25,000's cached inlines.
    let pos_6 = ord_list.find("6. entry").unwrap();
    ord_list.insert(pos_6, '\n');
    let _ = ord_parser.apply_edit(TextEdit::new(pos_6..pos_6, 1), ord_list.as_str());
    let c_win2 = CountingSource::new(&ord_list);
    let win_blocks2 =
        ord_parser.blocks_in_range(&c_win2, TextRange::new(start_25000 + 1, end_25010 + 1));
    assert_eq!(c_win2.sliced(), 0, "tightness flip invalidated item cache");
    match &win_blocks2[0].kind {
        BlockKind::List { tight, items, .. } => {
            assert!(!*tight, "list should now be loose");
            assert_eq!(items.len(), 10);
        }
        other => panic!("expected windowed list, got {other:?}"),
    }

    // 5. Deleting item 0 of `1. first\n5. second\n9. third\n` updates the
    // ordered list `start` from 1 to 5 without reparsing items 1 and 2.
    let mut start_doc = String::from("1. first\n5. second\n9. third\n");
    let mut start_parser = IncrementalParser::new(&start_doc, options);
    let _ = start_parser.tree(&start_doc);
    apply_string_edit(&mut start_doc, &mut start_parser, 0..9, "");
    let t_start = start_parser.tree(&start_doc);
    assert_eq!(t_start, parse(&start_doc, options));
    match &t_start.blocks[0].kind {
        BlockKind::List { kind, items, .. } => {
            assert_eq!(
                *kind,
                crate::ast::ListKind::Ordered {
                    start: 5,
                    delimiter: b'.',
                }
            );
            assert_eq!(items.len(), 2);
        }
        other => panic!("expected ordered list starting at 5, got {other:?}"),
    }

    // 6. CommonMark list tightness corner cases: deleting a trailing blank
    // line at EOF before appending a second item must stay tight; CommonMark
    // 317 trailing link defs after blank lines must stay loose.
    let mut eof_tight = String::from("- a\n\n");
    let mut et_parser = IncrementalParser::new(&eof_tight, options);
    apply_string_edit(&mut eof_tight, &mut et_parser, 4..5, "");
    apply_string_edit(&mut eof_tight, &mut et_parser, 4..4, "- b\n");
    assert_chunk_invariants(&et_parser, &eof_tight, "eof-blank-deleted-stays-tight");

    let mut cm317 = String::from("- a\n\n  [b]: /u\n- c\n");
    let mut cm317_parser = IncrementalParser::new(&cm317, options);
    assert_eq!(cm317_parser.tree(&cm317), parse(&cm317, options));
    apply_string_edit(&mut cm317, &mut cm317_parser, 4..5, "");
    assert_chunk_invariants(&cm317_parser, &cm317, "cm317-tight-transition");

    // 7. Empty list item + blank line + indented sibling item (`- \n\n  - s`)
    // must nest when `- ` becomes non-empty (`- x`), and paragraph-interruption
    // guards must prevent non-interrupting items (`2. two`) from resyncing
    // against an open paragraph.
    let mut empty_item = String::from("- \n\n  - sibling\n");
    let mut ei_parser = IncrementalParser::new(&empty_item, options);
    apply_string_edit(&mut empty_item, &mut ei_parser, 2..2, "x");
    assert_chunk_invariants(&ei_parser, &empty_item, "empty-item-nests-indented-sibling");

    let mut para_ord = String::from("hello\n1. one\n2. two\n");
    let mut po_parser = IncrementalParser::new(&para_ord, options);
    apply_string_edit(&mut para_ord, &mut po_parser, 6..13, "");
    assert_chunk_invariants(&po_parser, &para_ord, "deleting-1-merges-2-into-para");

    // 8. Link and footnote definitions declared inside `ListItem` leaves
    // update incrementally and shift absolute offsets accurately.
    let mut list_defs = String::from("- [ref]\n- [ref]: /v1\n- [^fn1]: note\n- [^fn1]\n");
    let mut ld_parser = IncrementalParser::new(&list_defs, options);
    let _ = ld_parser.tree(&list_defs);
    let v1_pos = list_defs.find("/v1").unwrap();
    let s_ld = apply_string_edit(&mut list_defs, &mut ld_parser, v1_pos..v1_pos + 3, "/v2");
    assert!(s_ld.defs_changed);
    assert_chunk_invariants(&ld_parser, &list_defs, "list-item-link-def-update");

    // 9. Guard tests preserved for HTML type 7, setext dashes, table-split
    // paragraphs, and sparse same-line footnote sibling caches.
    for (initial, range, repl) in [
        ("# h\n---\n", 0..3, "para"),
        ("\n<a>", 0..0, "- item"),
        ("\n<a>", 0..0, "> quote"),
        ("\n<a>", 0..0, "> [!NOTE]"),
        ("\n<a>", 0..0, "[^1]: body"),
        ("- a\n\n-x\n", 6..6, " "),
        ("[a]: /url\n2. two | b\n--- | ---\n", 10..10, "\n"),
        ("hello\n2. two | b\n--- | ---\n", 6..6, "\n"),
        ("[a]: /url\n2. two\n===\n", 10..10, "\n"),
        ("a | b\n- | -\nbody", 16..16, " | c"),
    ] {
        let mut d = String::from(initial);
        let mut p = IncrementalParser::new(&d, options);
        apply_string_edit(&mut d, &mut p, range, repl);
        assert_chunk_invariants(&p, &d, initial);
    }

    // Sparse sibling cache + O(log S) lookup on 10,000 same-line footnote
    // siblings: querying only the final sibling caches 1 entry, not 10,000.
    let mut many_fn = "[^a]: ".repeat(10_000);
    many_fn.push('x');
    let many_parser = IncrementalParser::new(&many_fn, options);
    let last_range = many_parser.block_range(9_999).unwrap();
    let c_m1 = CountingSource::new(&many_fn);
    let b_m1 = many_parser.blocks_in_range(&c_m1, last_range);
    assert_eq!(b_m1.len(), 1);
    assert!(c_m1.sliced() <= 16, "sliced {}", c_m1.sliced());
    let c_m2 = CountingSource::new(&many_fn);
    let b_m2 = many_parser.blocks_in_range(&c_m2, last_range);
    assert_eq!(b_m2, b_m1);
    assert_eq!(c_m2.sliced(), 0);
    let chunk0 = many_parser.chunks.get(0).unwrap().as_block().unwrap();
    let guard = chunk0.green.inline_cache.lock().unwrap();
    match guard.as_ref() {
        Some((_, super::chunk::InlineCacheStorage::Sparse(map))) => assert_eq!(map.len(), 1),
        other => panic!(
            "expected sparse cache with 1 entry, got {:?}",
            other.is_some()
        ),
    }
}

#[test]
fn nested_list_trailing_blank_tightness_matches_full_parse() {
    let options = Options::extended();
    for doc in [
        "- - a\n\n    [x]: /b\n- y",
        "- - - a\n\n      [x]: /b\n- y",
        "- - a\n\n  [x]: /b\n- y",
        "-     code\n\n  [x]: /b\n- y",
        "- [^f]: a\n\n  [x]: /b\n- y",
        "- - \n\n  [x]: /b\n- y",
    ] {
        let parser = IncrementalParser::new(doc, options);
        assert_chunk_invariants(&parser, doc, doc);
        let inc = parser.tree(doc);
        let full = parse(doc, options);
        assert_eq!(inc, full, "mismatch for {doc:?}");
        assert!(
            matches!(inc.blocks[0].kind, BlockKind::List { tight: false, .. }),
            "expected outer list to be loose for {doc:?}"
        );
    }

    // Deleting an external blank line after an internal blank + link def must
    // keep the outer list loose because the internal blank remains.
    let mut doc = String::from("- - a\n\n    [x]: /b\n\n- y");
    let mut parser = IncrementalParser::new(&doc, options);
    assert_eq!(parser.tree(&doc), parse(&doc, options));
    let ext_blank = doc.rfind("\n\n").unwrap() + 1;
    apply_string_edit(&mut doc, &mut parser, ext_blank..ext_blank + 1, "");
    assert_chunk_invariants(&parser, &doc, "nested-list-after-ext-blank-del");
    assert!(matches!(
        parser.tree(&doc).blocks[0].kind,
        BlockKind::List { tight: false, .. }
    ));

    // Deleting an EOF blank line after a nested list and then appending a
    // second outer item must produce a tight outer list.
    let mut eof_doc = String::from("- - a\n\n");
    let mut eof_parser = IncrementalParser::new(&eof_doc, options);
    apply_string_edit(&mut eof_doc, &mut eof_parser, 6..7, "");
    apply_string_edit(&mut eof_doc, &mut eof_parser, 6..6, "- y");
    assert_chunk_invariants(&eof_parser, &eof_doc, "nested-eof-blank-deleted-tight");
    assert!(matches!(
        eof_parser.tree(&eof_doc).blocks[0].kind,
        BlockKind::List { tight: true, .. }
    ));
}

#[test]
fn chunk_aligned_edits_bound_following_homogeneous_blank_tail() {
    let options = Options::extended();
    let tail = "\n".repeat(100_000);
    for prefix in ["p\n", "# h\n", "> q\n"] {
        let mut doc = format!("{prefix}{tail}");
        let mut parser = IncrementalParser::new(&doc, options);

        doc.insert(0, 'x');
        let c = CountingSource::new(&doc);
        let summary = parser.apply_edit(TextEdit::new(0..0, 1), &c);
        assert!(
            summary.reparsed_range.len() <= 16,
            "prefix={prefix:?} reparsed {} bytes",
            summary.reparsed_range.len()
        );
        assert!(
            c.sliced() <= 16,
            "prefix={prefix:?} sliced {} bytes",
            c.sliced()
        );
        assert_chunk_invariants(&parser, &doc, prefix);
        assert_eq!(parser.tree(&doc), parse(&doc, options));
    }

    // Inserting a standalone heading + blank line at byte 0 resyncs before the
    // split blank tail and re-coalesces the untouched blank chunks.
    let mut doc = format!("# h\n{tail}");
    let mut parser = IncrementalParser::new(&doc, options);
    let ins = "# x\n\n";
    doc.insert_str(0, ins);
    let c = CountingSource::new(&doc);
    let summary = parser.apply_edit(TextEdit::new(0..0, ins.len()), &c);
    assert!(
        summary.reparsed_range.len() <= 16,
        "reparsed {} bytes",
        summary.reparsed_range.len()
    );
    assert!(c.sliced() <= 16, "sliced {} bytes", c.sliced());
    assert!(
        parser.chunks.len() <= 4,
        "split blank tail was not re-coalesced: {} chunks",
        parser.chunks.len()
    );
    assert_chunk_invariants(&parser, &doc, "aligned-early-resync-coalesce");
    assert_eq!(parser.tree(&doc), parse(&doc, options));
}

#[test]
fn blocks_in_range_windowed_interior_and_boundary_list_runs() {
    let options = Options::extended();
    let mut doc = String::new();
    doc.push_str("10. first\n11. second\n12. third\n");
    for i in 0..200 {
        if i % 3 == 0 {
            doc.push_str(&format!("- a{i}\n\n- b{i}\n"));
        } else if i % 3 == 1 {
            doc.push_str(&format!("* c{i}\n* d{i}\n"));
        } else {
            doc.push_str(&format!("5. e{i}\n6. f{i}\n"));
        }
    }
    doc.push_str("  - tail1\n\n  - tail2\n");

    let parser = IncrementalParser::new(&doc, options);
    let full = parser.tree(&doc);
    assert_eq!(full, parse(&doc, options));

    let test_windows = [
        // Full document
        TextRange::new(0, doc.len()),
        // Starts on trailing newline of `10. first\n` (item 0 non-overlapping)
        TextRange::new(9, 45),
        // Starts inside `11. second` and spans many interior lists
        TextRange::new(12, doc.len() - 12),
        // Ends in leading indentation of `  - tail2\n` (last item
        // non-overlapping)
        TextRange::new(doc.len() - 25, doc.len() - 9),
        // Ends right before `  - tail1\n` leading indentation
        TextRange::new(20, doc.len() - 19),
    ];

    for win in test_windows {
        let got = parser.blocks_in_range(&doc, win);
        let mut expected = Vec::new();
        for block in &full.blocks {
            if !block.range.overlaps(win) {
                continue;
            }
            match &block.kind {
                BlockKind::List {
                    kind,
                    tight,
                    auto_numbered,
                    items,
                } => {
                    let mut vis = Vec::new();
                    let mut first_idx = None;
                    for (idx, item) in items.iter().enumerate() {
                        if item.range.overlaps(win) {
                            first_idx.get_or_insert(idx);
                            vis.push(item.clone());
                        }
                    }
                    if let Some(first_idx) = first_idx {
                        let shifted_kind = match *kind {
                            crate::ast::ListKind::Bullet { marker } => {
                                crate::ast::ListKind::Bullet { marker }
                            }
                            crate::ast::ListKind::Ordered { start, delimiter } => {
                                crate::ast::ListKind::Ordered {
                                    start: start.saturating_add(first_idx as u64),
                                    delimiter,
                                }
                            }
                        };
                        let range = TextRange::new(
                            vis.first().unwrap().range.start(),
                            vis.last().unwrap().range.end(),
                        );
                        expected.push(crate::ast::Block {
                            range,
                            kind: BlockKind::List {
                                kind: shifted_kind,
                                tight: *tight,
                                auto_numbered: *auto_numbered,
                                items: vis,
                            },
                        });
                    }
                }
                _ => expected.push(block.clone()),
            }
        }
        assert_eq!(got, expected, "window mismatch for {win:?}");
    }
}

#[test]
fn frontmatter_and_structure_queries_avoid_inline_parsing_and_match_boundaries() {
    let options = Options::extended();
    let mut doc = String::from(
        "+++\ntitle = \"Demo\"\n+++\n\n# Heading **bold**\n\n1. one\n2. two\n\n[^a]: [^b]: hi\n",
    );
    let mut parser = IncrementalParser::new(&doc, options);

    // `frontmatter()` matches `leading_frontmatter()` in O(log N).
    assert_eq!(
        parser.frontmatter(),
        crate::leading_frontmatter(&doc, options)
    );
    let fm = parser.frontmatter().expect("frontmatter");
    assert_eq!(fm.full_range.slice(&doc), "+++\ntitle = \"Demo\"\n+++\n");

    // `block_structure_in_range` and `block_structure_at` leave inlines empty
    // and never populate inline caches.
    let h_start = doc.find("# Heading").unwrap();
    let h_end = doc.find("\n\n1. one").unwrap();
    let h_blocks = parser.block_structure_in_range(TextRange::new(h_start, h_end));
    assert_eq!(h_blocks.len(), 1);
    let BlockKind::Heading { inlines, .. } = &h_blocks[0].kind else {
        panic!("expected heading");
    };
    assert!(inlines.is_empty());
    assert!(parser.populated_caches.lock().unwrap().is_empty());

    // `block_structure_at` is inclusive on both `start` and `end`, shifts
    // ordered list `start` for interior items, and isolates same-line sibling
    // footnotes.
    assert!(matches!(
        parser.block_structure_at(fm.range.end())[0].kind,
        BlockKind::Frontmatter { .. }
    ));
    assert!(parser.block_structure_at(fm.full_range.end()).is_empty());

    let two_start = doc.find("2. two").unwrap();
    let list_at = parser.block_structure_at(two_start + 6);
    assert_eq!(list_at.len(), 1);
    let BlockKind::List { kind, items, .. } = &list_at[0].kind else {
        panic!("expected list");
    };
    assert_eq!(
        *kind,
        crate::ast::ListKind::Ordered {
            start: 2,
            delimiter: b'.'
        }
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].range.slice(&doc), "2. two");

    let fn_b = doc.find("[^b]:").unwrap();
    let fn_at = parser.block_structure_at(fn_b);
    assert_eq!(fn_at.len(), 1);
    let BlockKind::FootnoteDefinition { label, .. } = &fn_at[0].kind else {
        panic!("expected footnote b");
    };
    assert_eq!(label, "b");

    // Removing the frontmatter closing fence clears `parser.frontmatter()`.
    let close_pos = fm.close_fence.start();
    apply_string_edit(&mut doc, &mut parser, close_pos..close_pos + 3, "xxx");
    assert_eq!(parser.frontmatter(), None);

    // `block_structure_at` preserves the enclosing list at blank lines, CRLF
    // line endings, and leading indentation between items of the same list,
    // while returning empty between incompatible lists or outside list bounds.
    for (src, offset, exp_tight) in [
        ("- a\n\n- b", 4, false),
        ("- a\n - b", 4, true),
        ("- a\r\n- b", 4, true),
    ] {
        let p = IncrementalParser::new(src, options);
        let res = p.block_structure_at(offset);
        assert_eq!(
            res.len(),
            1,
            "expected enclosing list for {src:?} at {offset}"
        );
        assert_eq!(res[0].range, p.block_range(0).unwrap());
        let BlockKind::List { tight, items, .. } = &res[0].kind else {
            panic!("expected list for {src:?}");
        };
        assert_eq!(*tight, exp_tight);
        assert!(items.is_empty());
    }
    for (src, offset) in [
        ("- a\n\n* b", 4),
        (" - a\n", 0),
        ("- a\r\n", 4),
        ("- a\n\npara", 4),
    ] {
        let p = IncrementalParser::new(src, options);
        assert!(
            p.block_structure_at(offset).is_empty(),
            "expected empty for {src:?} at {offset}"
        );
    }
}

#[test]
fn large_code_block_queries_share_code_lines_and_slice_by_range() {
    let options = Options::extended();
    let prefix = "Intro paragraph.\n\n";
    let mut fence = String::from("```rust\n");
    for i in 0..10_000 {
        fence.push_str(&format!("let v{i} = {i};\n"));
    }
    fence.push_str("```\n");
    let mut doc = format!("{prefix}{fence}");
    let mut parser = IncrementalParser::new(&doc, options);

    let extract_lines = |blocks: &[crate::ast::Block]| -> crate::ast::CodeLines {
        blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::CodeBlock { lines, .. } => Some(lines.clone()),
                _ => None,
            })
            .expect("expected code block")
    };

    // Repeated overlapping window and structure queries reuse the same
    // underlying `Arc<[CodeLine]>` without cloning the 10,000-line buffer.
    let q1 = parser.blocks_in_range(&doc, TextRange::new(0, prefix.len() + 64));
    let q2 = parser.blocks_in_range(&doc, TextRange::new(prefix.len() + 32, prefix.len() + 128));
    let qs = parser.block_structure_in_range(TextRange::new(prefix.len(), prefix.len() + 64));
    let l1 = extract_lines(&q1);
    let l2 = extract_lines(&q2);
    let ls = extract_lines(&qs);
    assert!(l1.ptr_eq(&l2));
    assert!(l1.ptr_eq(&ls));
    assert_eq!(l1.len(), 10_000);
    assert_eq!(l1, l2);

    // Editing before the fence shifts its byte offset in O(1) while still
    // sharing the same backing `CodeLine` allocation and matching a fresh
    // parse.
    apply_string_edit(&mut doc, &mut parser, 0..0, "Added heading\n\n");
    let shifted_start = doc.find("```rust").unwrap();
    let q_shifted = parser.blocks_in_range(&doc, TextRange::new(shifted_start, shifted_start + 80));
    let l_shifted = extract_lines(&q_shifted);
    assert!(l1.ptr_eq(&l_shifted));

    let fresh = crate::parse(&doc, options);
    let l_fresh = extract_lines(&fresh.blocks);
    assert_eq!(l_shifted, l_fresh);
    assert_eq!(format!("{l_shifted:?}"), format!("{l_fresh:?}"));
    assert_eq!(l_shifted.first(), l_fresh.first());
    assert_eq!(l_shifted.last(), l_fresh.last());
    assert_eq!(l_shifted.get(5000), l_fresh.get(5000));
    assert_eq!(l_shifted.get(10_000), None);
    assert_eq!(
        l_shifted.get(5000).unwrap().range.slice(&doc),
        "let v5000 = 5000;\n"
    );

    // `lines_in_range` returns the exact overlapping subset via binary search.
    let mid = l_shifted.get(5000).unwrap().range;
    let window = TextRange::new(mid.start() + 3, mid.end() + 25);
    let sliced: Vec<_> = l_shifted.lines_in_range(window).collect();
    let expected: Vec<_> = l_fresh
        .iter()
        .filter(|l| l.range.overlaps(window))
        .collect();
    assert_eq!(sliced, expected);
    assert!(sliced.len() >= 2);
    assert_eq!(
        l_shifted.lines_in_range(window).rev().collect::<Vec<_>>(),
        expected.into_iter().rev().collect::<Vec<_>>()
    );
    assert_eq!(
        l_shifted
            .lines_in_range(TextRange::new(mid.start(), mid.start()))
            .count(),
        0
    );

    // Empty `CodeLine` ranges remain visible in full iteration but are
    // excluded from `lines_in_range` to match `TextRange::overlaps`.
    let with_empty = crate::ast::CodeLines::new(vec![
        crate::ast::CodeLine {
            range: TextRange::new(0, 2),
            synthesized_spaces: 0,
        },
        crate::ast::CodeLine {
            range: TextRange::new(2, 2),
            synthesized_spaces: 0,
        },
        crate::ast::CodeLine {
            range: TextRange::new(2, 5),
            synthesized_spaces: 0,
        },
    ]);
    assert_eq!(with_empty.len(), 3);
    for q in [
        TextRange::new(1, 3),
        TextRange::new(0, 5),
        TextRange::new(2, 2),
    ] {
        let got: Vec<_> = with_empty.lines_in_range(q).collect();
        let exp: Vec<_> = with_empty.iter().filter(|l| l.range.overlaps(q)).collect();
        assert_eq!(got, exp, "overlap mismatch for {q:?}");
    }

    // Cumulative shifts beyond `isize::MAX` remain valid whenever the shifted
    // `usize` endpoints fit in `usize`.
    let mut tree = crate::parse("    x\n", options);
    crate::shift_block(&mut tree.blocks[0], isize::MAX);
    crate::shift_block(&mut tree.blocks[0], 1);
    let expected_start = (isize::MAX as usize) + 1;
    let BlockKind::CodeBlock { lines, .. } = &tree.blocks[0].kind else {
        panic!("expected indented code block");
    };
    let shifted_line = lines.first().expect("code line");
    assert_eq!(shifted_line.range.start(), expected_start + 4);
    assert_eq!(shifted_line.range.end(), expected_start + 6);
}

#[test]
#[should_panic(expected = "non-decreasing source order")]
fn code_lines_new_rejects_unsorted_ranges() {
    let _ = crate::ast::CodeLines::new(vec![
        crate::ast::CodeLine {
            range: TextRange::new(10, 15),
            synthesized_spaces: 0,
        },
        crate::ast::CodeLine {
            range: TextRange::new(5, 8),
            synthesized_spaces: 0,
        },
    ]);
}

#[test]
#[should_panic]
fn code_lines_shift_rejects_underflow_eagerly() {
    let mut lines = crate::ast::CodeLines::new(vec![crate::ast::CodeLine {
        range: TextRange::new(2, 5),
        synthesized_spaces: 0,
    }]);
    lines.shift(-3);
}

#[test]
fn line_containers_resolves_chains_siblings_continuations_and_indent_guides() {
    let options = Options::extended();

    // 1. Loose list empty item resolves previous sibling across blank lines,
    //    and `IncrementalParser::line_containers` matches
    //    `line_container_chain`.
    let loose = "1. first\n\n2. ";
    let parser = IncrementalParser::new(loose, options);
    let full = crate::parse(loose, options);
    let line_start = loose.rfind("2. ").unwrap();
    let line = TextRange::new(line_start, loose.len());
    let inc = parser.line_containers(loose, line);
    let batch = crate::line_container_chain(loose, &full.blocks, line);
    assert_eq!(inc, batch);
    let started = inc.started_list_item().expect("started item");
    assert!(started.has_marker_ws);
    assert_eq!(started.marker_width, 3);
    let prev = inc.previous_sibling.expect("previous sibling");
    assert_eq!(prev.marker_width, 3);
    assert_eq!(inc.previous_sibling_continuation.as_deref(), Some("   "));
    assert_eq!(inc.next_list_item_prefix.as_deref(), Some("3. "));
    assert_eq!(
        inc.indent_guides,
        vec![crate::ListIndentGuide {
            item_indent_cols: 0,
            content_indent_cols: 3,
        }]
    );

    // 2. Empty lines immediately after a newline-terminated list item match
    //    between incremental and full-document resolution.
    for empty_doc in ["- first\n", "- first\n\n- second"] {
        let ep = IncrementalParser::new(empty_doc, options);
        let ef = crate::parse(empty_doc, options);
        let empty_pos = empty_doc.find('\n').unwrap() + 1;
        let empty_range = TextRange::new(empty_pos, empty_pos);
        let e_inc = ep.line_containers(empty_doc, empty_range);
        let e_batch = crate::line_container_chain(empty_doc, &ef.blocks, empty_range);
        assert_eq!(e_inc, e_batch, "empty-line parity for {empty_doc:?}");
        assert!(e_inc.containers.is_empty());
        assert!(!e_inc.owns_leaf_content);
        assert!(!e_inc.is_blank_list_continuation);
        assert_eq!(
            e_inc.indent_guides,
            vec![crate::ListIndentGuide {
                item_indent_cols: 0,
                content_indent_cols: 2,
            }]
        );
    }

    // 3. Compact blockquote (`>- first\n>- `) adds the blockquote's optional
    //    space to `continuation_indent` and drops inactive lazy quotes.
    let compact = ">- first\n>- ";
    let c_parser = IncrementalParser::new(compact, options);
    let c_start = compact.rfind(">- ").unwrap();
    let c_chain = c_parser.line_containers(compact, TextRange::new(c_start, compact.len()));
    assert_eq!(c_chain.leading_quote_end, c_start + 1);
    assert!(c_chain.previous_sibling.is_some());
    assert_eq!(
        c_chain.previous_sibling_continuation.as_deref(),
        Some(">   ")
    );

    let lazy = "> 1. first\nsecond";
    let l_parser = IncrementalParser::new(lazy, options);
    let l_start = lazy.rfind("second").unwrap();
    let l_chain = l_parser.line_containers(lazy, TextRange::new(l_start, lazy.len()));
    assert!(l_chain.containers.is_empty());
    assert!(!l_chain.owns_leaf_content);

    // 3. Adjacent different-family list items expose an indent guide without
    //    claiming to be siblings in the same list.
    let adj = "10. ten\n- child";
    let a_parser = IncrementalParser::new(adj, options);
    let a_full = crate::parse(adj, options);
    let a_start = adj.rfind("- child").unwrap();
    let a_range = TextRange::new(a_start, adj.len());
    let a_inc = a_parser.line_containers(adj, a_range);
    let a_batch = crate::line_container_chain(adj, &a_full.blocks, a_range);
    assert_eq!(a_inc, a_batch);
    assert!(a_inc.previous_sibling.is_none());
    assert_eq!(
        a_inc.indent_guides,
        vec![crate::ListIndentGuide {
            item_indent_cols: 0,
            content_indent_cols: 4,
        }]
    );

    // 4. CommonMark 5.2 empty-item rule prevents continuing an empty item
    //    across a blank line.
    let empty_gap = "- \n\n- ";
    let eg_parser = IncrementalParser::new(empty_gap, options);
    let eg_start = empty_gap.rfind("- ").unwrap();
    let eg_chain = eg_parser.line_containers(empty_gap, TextRange::new(eg_start, empty_gap.len()));
    assert!(eg_chain.previous_sibling.is_none());

    // 5. Multi-line `line_containers` matches full-document
    //    `line_container_chain` on a multi-line quoted list with blank lines,
    //    and nested list quotes do not double-count outer list indentation.
    let batch_doc = "10. parent\n    - > text\n\n> 1. a\n>\n> 2. b\n>    ";
    let b_parser = IncrementalParser::new(batch_doc, options);
    let b_full = crate::parse(batch_doc, options);
    let mut line_ranges = Vec::new();
    let mut offset = 0usize;
    for raw in batch_doc.split('\n') {
        line_ranges.push(TextRange::new(offset, offset + raw.len()));
        offset += raw.len() + 1;
    }
    let per_line: Vec<_> = line_ranges
        .iter()
        .map(|&range| b_parser.line_containers(batch_doc, range))
        .collect();
    for (idx, (&range, chain)) in line_ranges.iter().zip(&per_line).enumerate() {
        assert_eq!(
            *chain,
            crate::line_container_chain(batch_doc, &b_full.blocks, range),
            "incremental vs full parse mismatch at line {idx}"
        );
    }
    assert_eq!(per_line[1].quote_continuation.as_deref(), Some("      > "));

    // 6. Lists starting on the same line as a footnote definition use the
    //    footnote's 4-column continuation indent in `indent_guides` rather than
    //    the literal footnote marker width.
    for fn_doc in [
        "[^abc]: 10. first\n        - child",
        "[^n]: 10. first\n      - child",
        "> [^abc]: 10. first\n>         - child",
        "[^abc]: 10. first\n        ",
    ] {
        let fp = IncrementalParser::new(fn_doc, options);
        let ff = crate::parse(fn_doc, options);
        let line_start = fn_doc.rfind('\n').unwrap() + 1;
        let line_range = TextRange::new(line_start, fn_doc.len());
        let f_inc = fp.line_containers(fn_doc, line_range);
        let f_batch = crate::line_container_chain(fn_doc, &ff.blocks, line_range);
        assert_eq!(f_inc, f_batch, "footnote guide parity for {fn_doc:?}");
        assert_eq!(
            f_inc.indent_guides,
            vec![crate::ListIndentGuide {
                item_indent_cols: 4,
                content_indent_cols: 8,
            }],
            "footnote guide mismatch for {fn_doc:?}"
        );
    }

    // 7. Tab-separated blockquote + same-line nested list aligns
    //    `leading_indent_cols` with parser-derived `indent_guides`, indented
    //    footnotes emit 4-column quote continuations, and later-line
    //    checkbox-only items report `has_content`.
    let tab_nested = ">\t- 10. a\n>\t  - b";
    let tn_parser = IncrementalParser::new(tab_nested, options);
    let tn_start = tab_nested.rfind('\n').unwrap() + 1;
    let tn_chain =
        tn_parser.line_containers(tab_nested, TextRange::new(tn_start, tab_nested.len()));
    assert_eq!(tn_chain.leading_indent_cols, 4);
    assert_eq!(
        tn_chain.indent_guides,
        vec![
            crate::ListIndentGuide {
                item_indent_cols: 2,
                content_indent_cols: 4,
            },
            crate::ListIndentGuide {
                item_indent_cols: 4,
                content_indent_cols: 8,
            },
        ]
    );

    let ind_fn_q = "  [^abc]: > text";
    let ifq_parser = IncrementalParser::new(ind_fn_q, options);
    let ifq_chain = ifq_parser.line_containers(ind_fn_q, TextRange::new(0, ind_fn_q.len()));
    assert_eq!(ifq_chain.quote_continuation.as_deref(), Some("    > "));

    let list_with_fn = "- [^abc]: body";
    let lwf_parser = IncrementalParser::new(list_with_fn, options);
    let lwf_chain = lwf_parser.line_containers(list_with_fn, TextRange::new(0, list_with_fn.len()));
    assert!(lwf_chain.started_list_item().is_some());

    let later_task = "- first\n-\n  [ ]";
    let lt_parser = IncrementalParser::new(later_task, options);
    let lt_chain = lt_parser.line_containers(later_task, TextRange::new(8, 9));
    let lt_item = lt_chain.started_list_item().expect("marker-only item");
    assert!(!lt_item.has_marker_ws);
    assert!(lt_item.has_content);

    // 8. Reconstructed continuation prefixes after a long footnote label (with
    //    or without tabs after a nested blockquote or many spaces after `:`)
    //    stay O(log N + depth) on single-line queries without rescanning the
    //    long opening line or over-allocating capacity.
    let mut long_fn = format!("[^{}]: - first\n", "a".repeat(20_000));
    let mut long_ranges = Vec::new();
    for _ in 0..8 {
        let start = long_fn.len();
        long_fn.push_str("      continued");
        long_ranges.push(TextRange::new(start, long_fn.len()));
        long_fn.push('\n');
    }
    let lf_parser = IncrementalParser::new(&long_fn, options);
    let lf_counter = CountingSource::new(&long_fn);
    let lf_single = lf_parser.line_containers(&lf_counter, long_ranges[7]);
    assert!(
        lf_counter.sliced() < 64,
        "single-line query after long footnote label should not rescan opening line, read {} bytes",
        lf_counter.sliced()
    );
    assert!(lf_single.innermost_list_item().is_some());
    assert_eq!(lf_single.next_list_item_prefix.as_deref(), Some("    - "));
    assert!(
        lf_single
            .next_list_item_prefix
            .as_ref()
            .is_some_and(|p| p.capacity() < 64),
        "prefix capacity should not scale with footnote label length"
    );

    for (long_doc, expected_next) in [
        (
            format!("[^{}]: >\t- first\n    >   continued", "a".repeat(20_000)),
            "    >  - ",
        ),
        (
            format!("[^{}]: >\t- first\n    >   continued", "a".repeat(20_002)),
            "    >    - ",
        ),
        (
            format!("[^{}]: >- first\n    >   continued", "a".repeat(20_000)),
            "    >- ",
        ),
        (
            format!(
                "[^{}]:{} - first\n      continued",
                "a".repeat(20_000),
                " ".repeat(20_000)
            ),
            "    - ",
        ),
    ] {
        let p = IncrementalParser::new(&long_doc, options);
        let f = crate::parse(&long_doc, options);
        let first_line_end = long_doc.find('\n').unwrap();
        let open_counter = CountingSource::new(&long_doc);
        let open_chain = p.line_containers(&open_counter, TextRange::new(0, first_line_end));
        assert!(
            open_counter.sliced() < 64,
            "querying the long footnote opening line itself should not scan label/separator \
             whitespace, read {} bytes",
            open_counter.sliced()
        );
        assert_eq!(
            open_chain,
            crate::line_container_chain(&long_doc, &f.blocks, TextRange::new(0, first_line_end))
        );

        let cont_start = first_line_end + 1;
        let cont_range = TextRange::new(cont_start, long_doc.len());
        let counter = CountingSource::new(&long_doc);
        let inc_c = p.line_containers(&counter, cont_range);
        assert!(
            counter.sliced() < 64,
            "single-line query should stay local on long footnote opening line, read {} bytes",
            counter.sliced()
        );
        assert_eq!(
            inc_c,
            crate::line_container_chain(&long_doc, &f.blocks, cont_range)
        );
        assert!(inc_c.innermost_list_item().is_some());
        assert_eq!(inc_c.next_list_item_prefix.as_deref(), Some(expected_next));
    }

    // Querying a long whitespace-only line scans its leading whitespace in a
    // single pass rather than multiple passes.
    let long_ws = format!("- item\n{}", " ".repeat(1_000));
    let lws_parser = IncrementalParser::new(&long_ws, options);
    let lws_start = long_ws.find('\n').unwrap() + 1;
    let lws_counter = CountingSource::new(&long_ws);
    let lws_chain =
        lws_parser.line_containers(&lws_counter, TextRange::new(lws_start, long_ws.len()));
    assert_eq!(lws_chain.leading_indent_cols, 1_000);
    assert!(
        lws_counter.sliced() <= 1_064,
        "whitespace-only line should be scanned at most once, read {} bytes",
        lws_counter.sliced()
    );

    // 9. Non-continuable empty list items across a blank line (`10.\n\n-
    //    child`) do not emit indent guides, and finalized multi-line constructs
    //    (Setext headings, later-line tables, link-def-prefixed tasks, closed
    //    frontmatter, paragraph-interrupted tables) match full-document AST
    //    resolution exactly.
    let empty_gap_adj = "10.\n\n- child";
    let ega_parser = IncrementalParser::new(empty_gap_adj, options);
    let ega_full = crate::parse(empty_gap_adj, options);
    let ega_start = empty_gap_adj.rfind("- child").unwrap();
    let ega_range = TextRange::new(ega_start, empty_gap_adj.len());
    let ega_inc = ega_parser.line_containers(empty_gap_adj, ega_range);
    let ega_batch = crate::line_container_chain(empty_gap_adj, &ega_full.blocks, ega_range);
    assert_eq!(ega_inc, ega_batch);
    assert!(ega_inc.indent_guides.is_empty());

    let setext_task = "- [x] title\n  more\n  ===";
    let st_parser = IncrementalParser::new(setext_task, options);
    let st_full = crate::parse(setext_task, options);
    let st_range = TextRange::new(0, 11);
    let st_inc = st_parser.line_containers(setext_task, st_range);
    assert_eq!(
        st_inc,
        crate::line_container_chain(setext_task, &st_full.blocks, st_range)
    );
    let st_item = st_inc.started_list_item().expect("setext item");
    assert!(st_item.task.is_none());
    assert_eq!(st_inc.next_list_item_prefix.as_deref(), Some("- "));

    let tbl_task = "-\n  [x] a | b\n  | - | - |";
    let tt_parser = IncrementalParser::new(tbl_task, options);
    let tt_full = crate::parse(tbl_task, options);
    let tt_inc = tt_parser.line_containers(tbl_task, TextRange::new(0, 1));
    assert_eq!(
        tt_inc,
        crate::line_container_chain(tbl_task, &tt_full.blocks, TextRange::new(0, 1))
    );
    assert!(tt_inc.started_list_item().unwrap().task.is_none());

    let linkdef_task = "- [a]: /url\n  \"title\"\n  [x] task";
    let ldt_parser = IncrementalParser::new(linkdef_task, options);
    let ldt_full = crate::parse(linkdef_task, options);
    let ldt_range = TextRange::new(0, 11);
    let ldt_inc = ldt_parser.line_containers(linkdef_task, ldt_range);
    assert_eq!(
        ldt_inc,
        crate::line_container_chain(linkdef_task, &ldt_full.blocks, ldt_range)
    );
    assert!(ldt_inc.started_list_item().unwrap().task.is_some());
    assert_eq!(ldt_inc.next_list_item_prefix.as_deref(), Some("- [ ] "));

    let fm_doc = "---\n- foo\n- bar\n- baz\n---\n- body";
    let fm_parser = IncrementalParser::new(fm_doc, options);
    let fm_full = crate::parse(fm_doc, options);
    let fm_start = fm_doc.find("- foo").unwrap();
    let fm_range = TextRange::new(fm_start, fm_start + "- foo".len());
    let fm_inc = fm_parser.line_containers(fm_doc, fm_range);
    assert_eq!(
        fm_inc,
        crate::line_container_chain(fm_doc, &fm_full.blocks, fm_range)
    );
    assert!(fm_inc.containers.is_empty());

    let para_tbl = "a\n2. a | b\n| - | - |";
    let pt_parser = IncrementalParser::new(para_tbl, options);
    let pt_full = crate::parse(para_tbl, options);
    let pt_start = para_tbl.find("2. a | b").unwrap();
    let pt_range = TextRange::new(pt_start, pt_start + "2. a | b".len());
    let pt_inc = pt_parser.line_containers(para_tbl, pt_range);
    assert_eq!(
        pt_inc,
        crate::line_container_chain(para_tbl, &pt_full.blocks, pt_range)
    );
    assert!(pt_inc.containers.is_empty());

    // 10. Trailing blank lines after indented code, tables, and HTML blocks
    //     continue their enclosing list item, while interior blank lines inside
    //     indented or fenced code blocks do not.
    for doc in [
        "-     code\n  ",
        "> -     code\n>   ",
        "- | a | b |\n  | - | - |\n  ",
        "- <div>x</div>\n  ",
        "10. first\n\t",
    ] {
        let p = IncrementalParser::new(doc, options);
        let f = crate::parse(doc, options);
        let start = doc.rfind('\n').unwrap() + 1;
        let range = TextRange::new(start, doc.len());
        let inc_c = p.line_containers(doc, range);
        assert_eq!(
            inc_c,
            crate::line_container_chain(doc, &f.blocks, range),
            "trailing blank parity for {doc:?}"
        );
        assert!(
            inc_c.is_blank_list_continuation,
            "expected blank continuation match for {doc:?}"
        );
    }

    for interior_doc in ["-     code1\n  \n  \n      code2", "- ~~~\n  \n  ~~~"] {
        let p = IncrementalParser::new(interior_doc, options);
        let f = crate::parse(interior_doc, options);
        let start = interior_doc.find("\n  \n").unwrap() + 1;
        let range = TextRange::new(start, start + 2);
        let inc_c = p.line_containers(interior_doc, range);
        assert_eq!(
            inc_c,
            crate::line_container_chain(interior_doc, &f.blocks, range),
            "interior blank parity for {interior_doc:?}"
        );
        assert!(
            !inc_c.is_blank_list_continuation,
            "interior code blank should not expose list continuations for {interior_doc:?}"
        );
    }

    // 11. Queries remain O(log N) after large lists and across huge blank gaps
    //     without reading unrelated list items or gaps.
    let mut big_list = String::new();
    for i in 1..=200 {
        big_list.push_str(&format!("{i}. item {i}\n"));
    }
    big_list.push('\n');
    let after_para_start = big_list.len();
    big_list.push_str("trailing paragraph");
    let bl_parser = IncrementalParser::new(&big_list, options);
    let bl_counter = CountingSource::new(&big_list);
    let after_chain = bl_parser.line_containers(
        &bl_counter,
        TextRange::new(after_para_start, big_list.len()),
    );
    assert!(after_chain.containers.is_empty());
    assert!(
        bl_counter.sliced() < 64,
        "query after 200-item list should stay local, read {} bytes",
        bl_counter.sliced()
    );

    let last_item_start = big_list.rfind("200. ").unwrap();
    let last_item_end = big_list[last_item_start..].find('\n').unwrap() + last_item_start;
    let item_counter = CountingSource::new(&big_list);
    let last_item_chain = bl_parser.line_containers(
        &item_counter,
        TextRange::new(last_item_start, last_item_end),
    );
    assert!(
        item_counter.sliced() < 64,
        "deep ordered list query should stay local, read {} bytes",
        item_counter.sliced()
    );
    assert_eq!(
        last_item_chain.started_list_item().unwrap().kind,
        crate::ListKind::Ordered {
            start: 1,
            delimiter: b'.',
        }
    );

    let mut gap_item = String::from("1. prev\n");
    gap_item.push_str(&"\n".repeat(5_000));
    gap_item.push_str("2. first\n");
    let cont_start = gap_item.len();
    gap_item.push_str("   continued");
    let gi_parser = IncrementalParser::new(&gap_item, options);
    let gi_counter = CountingSource::new(&gap_item);
    let gi_chain =
        gi_parser.line_containers(&gi_counter, TextRange::new(cont_start, gap_item.len()));
    assert!(gi_counter.sliced() < 64);
    assert!(gi_chain.innermost_list_item().is_some());
    assert_eq!(gi_chain.next_list_item_prefix.as_deref(), Some("3. "));

    // Inline caches stay untouched by `line_containers` and batch queries.
    assert!(parser.populated_caches.lock().unwrap().is_empty());
    assert!(c_parser.populated_caches.lock().unwrap().is_empty());
    assert!(a_parser.populated_caches.lock().unwrap().is_empty());
    assert!(b_parser.populated_caches.lock().unwrap().is_empty());
    assert!(bl_parser.populated_caches.lock().unwrap().is_empty());
}

#[test]
fn line_containers_ordered_auto_number_parity_incremental_updates_and_locality() {
    let options = Options::extended();

    // 1. Incremental and full-document `line_containers` agree on
    //    `next_list_item_prefix` for every line of single-item, auto-numbered,
    //    custom-start, sequential, mixed, loose, nested, quoted, and footnoted
    //    ordered lists.
    for (doc, expected_prefixes) in [
        ("1. a", vec![Some("1. ")]),
        ("1) a", vec![Some("1) ")]),
        ("01. a", vec![Some("01. ")]),
        ("2. a", vec![Some("3. ")]),
        ("0. a", vec![Some("1. ")]),
        ("1. a\n1. b", vec![Some("1. "), Some("1. ")]),
        ("1) a\n1) b", vec![Some("1) "), Some("1) ")]),
        ("1. a\n\n1. b", vec![Some("1. "), None, Some("1. ")]),
        ("5. a\n1. b", vec![Some("1. "), Some("1. ")]),
        ("10. a\n01. b", vec![Some("01. "), Some("01. ")]),
        (
            "0. a\n1. b\n1. c",
            vec![Some("1. "), Some("1. "), Some("1. ")],
        ),
        ("0. a\n1. b", vec![Some("1. "), Some("2. ")]),
        ("1. a\n2. b", vec![Some("2. "), Some("3. ")]),
        (
            "1. a\n1. b\n2. c",
            vec![Some("2. "), Some("2. "), Some("3. ")],
        ),
        (
            "1. a\n2. b\n1. c",
            vec![Some("2. "), Some("3. "), Some("2. ")],
        ),
        (
            "1. a\n2. b\n   1. sub",
            vec![Some("2. "), Some("3. "), Some("   1. ")],
        ),
        ("> 1. a\n> 1. b", vec![Some("> 1. "), Some("> 1. ")]),
        ("> 1. a\n> 2. b", vec![Some("> 2. "), Some("> 3. ")]),
        (
            "[^1]:\n    1. a\n    1. b",
            vec![None, Some("    1. "), Some("    1. ")],
        ),
    ] {
        let p = IncrementalParser::new(doc, options);
        let full = crate::parse(doc, options);
        let mut offset = 0usize;
        for (line_idx, (raw, expected)) in doc.split('\n').zip(expected_prefixes).enumerate() {
            let range = TextRange::new(offset, offset + raw.len());
            let inc = p.line_containers(doc, range);
            let batch = crate::line_container_chain(doc, &full.blocks, range);
            assert_eq!(
                inc, batch,
                "incremental vs full mismatch on {doc:?} line {line_idx}"
            );
            assert_eq!(
                inc.next_list_item_prefix.as_deref(),
                expected,
                "unexpected next_list_item_prefix on {doc:?} line {line_idx}"
            );
            offset += raw.len() + 1;
        }
    }

    // 2. Incremental edits update the `SumTree` auto-number summary cleanly.
    let mut text = String::from("1. a\n1. b\n1. c");
    let mut inc_parser = IncrementalParser::new(&text, options);
    let check_line0 = |p: &IncrementalParser, src: &str, expected: &str| {
        let range = TextRange::new(0, 4);
        let inc = p.line_containers(src, range);
        let full = crate::parse(src, options);
        let batch = crate::line_container_chain(src, &full.blocks, range);
        assert_eq!(inc, batch);
        assert_eq!(inc.next_list_item_prefix.as_deref(), Some(expected));
    };
    check_line0(&inc_parser, &text, "1. ");

    // Change item 2 from `1.` to `2.` -> switches the list to incrementing.
    text.replace_range(5..6, "2");
    inc_parser.apply_edit(TextEdit::new(5..6, 1), &text);
    check_line0(&inc_parser, &text, "2. ");

    // Change item 2 back from `2.` to `1.` -> switches back to auto-numbering.
    text.replace_range(5..6, "1");
    inc_parser.apply_edit(TextEdit::new(5..6, 1), &text);
    check_line0(&inc_parser, &text, "1. ");

    // 3. Querying a large 200-item `1.` auto-numbered list (and custom-start
    //    `10. ... / 01. ...` list) stays O(log N) without scanning sibling
    //    items.
    let mut auto_big = String::new();
    for i in 1..=200 {
        auto_big.push_str(&format!("1. item {i}\n"));
    }
    let ab_parser = IncrementalParser::new(&auto_big, options);
    let last_start = auto_big.rfind("1. item 200").unwrap();
    let last_end = auto_big.len() - 1;
    let ab_counter = CountingSource::new(&auto_big);
    let ab_chain = ab_parser.line_containers(&ab_counter, TextRange::new(last_start, last_end));
    assert_eq!(ab_chain.next_list_item_prefix.as_deref(), Some("1. "));
    assert!(
        ab_counter.sliced() < 64,
        "200-item `1.` list query should stay local, read {} bytes",
        ab_counter.sliced()
    );

    let mut custom_big = String::from("10. item 1\n");
    for i in 2..=200 {
        custom_big.push_str(&format!("01. item {i}\n"));
    }
    let cb_parser = IncrementalParser::new(&custom_big, options);
    let cb_counter = CountingSource::new(&custom_big);
    let cb_chain = cb_parser.line_containers(&cb_counter, TextRange::new(0, 10));
    assert_eq!(cb_chain.next_list_item_prefix.as_deref(), Some("01. "));
    assert!(
        cb_counter.sliced() < 64,
        "200-item custom-start auto-number query should stay local, read {} bytes",
        cb_counter.sliced()
    );

    // 4. Nested and blockquoted 200-item `1.` auto-numbered lists also stay
    //    O(1) in source reads per queried line without rescanning sibling
    //    markers.
    let mut quoted_big = String::new();
    for i in 1..=200 {
        quoted_big.push_str(&format!("> 1. item {i}\n"));
    }
    let qb_parser = IncrementalParser::new(&quoted_big, options);
    let qb_last_start = quoted_big.rfind("> 1. item 200").unwrap();
    let qb_last_end = quoted_big.len() - 1;
    let qb_counter = CountingSource::new(&quoted_big);
    let qb_chain =
        qb_parser.line_containers(&qb_counter, TextRange::new(qb_last_start, qb_last_end));
    assert_eq!(qb_chain.next_list_item_prefix.as_deref(), Some("> 1. "));
    assert!(
        qb_counter.sliced() < 64,
        "200-item blockquoted `1.` list query should not rescan siblings, read {} bytes",
        qb_counter.sliced()
    );

    let mut nested_big = String::from("- root\n");
    for i in 1..=200 {
        nested_big.push_str(&format!("  1. item {i}\n"));
    }
    let nb_parser = IncrementalParser::new(&nested_big, options);
    let nb_last_start = nested_big.rfind("  1. item 200").unwrap();
    let nb_last_end = nested_big.len() - 1;
    let nb_counter = CountingSource::new(&nested_big);
    let nb_chain =
        nb_parser.line_containers(&nb_counter, TextRange::new(nb_last_start, nb_last_end));
    assert_eq!(nb_chain.next_list_item_prefix.as_deref(), Some("  1. "));
    assert!(
        nb_counter.sliced() < 64,
        "200-item nested `1.` list query should not rescan siblings, read {} bytes",
        nb_counter.sliced()
    );
}
