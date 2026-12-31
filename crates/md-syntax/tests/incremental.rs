use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use md_syntax::DocumentTree;
use md_syntax::InlineNodeKind;
use md_syntax::ListKind;
use md_syntax::Options;
use md_syntax::SyntaxKind;
use md_syntax::TextEdit;
use md_syntax::TextRange;
use md_syntax::TextSource;

/// Deterministic xorshift64 PRNG so stress tests are reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(
        &mut self,
        bound: usize,
    ) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn char_boundary_floor(
    s: &str,
    mut idx: usize,
) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Thread-safe chunked `TextSource` for verifying `DocumentTree` edit locality.
struct SyncChunkedSource {
    chunks: Vec<String>,
    total_len: usize,
    sliced_bytes: AtomicUsize,
}

impl SyncChunkedSource {
    fn from_str(
        text: &str,
        chunk_target: usize,
    ) -> Arc<Self> {
        let mut chunks = Vec::new();
        let mut start = 0;
        let step = chunk_target.max(1);
        while start < text.len() {
            let mut end = (start + step).min(text.len());
            while end < text.len() && !text.is_char_boundary(end) {
                end += 1;
            }
            chunks.push(text[start..end].to_string());
            start = end;
        }
        Arc::new(Self {
            chunks,
            total_len: text.len(),
            sliced_bytes: AtomicUsize::new(0),
        })
    }

    fn reset_counter(&self) {
        self.sliced_bytes.store(0, Ordering::Relaxed);
    }

    fn sliced(&self) -> usize {
        self.sliced_bytes.load(Ordering::Relaxed)
    }
}

impl TextSource for SyncChunkedSource {
    fn byte_len(&self) -> usize {
        self.total_len
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        let mut rem = offset;
        for chunk in &self.chunks {
            if rem < chunk.len() {
                self.sliced_bytes.fetch_add(1, Ordering::Relaxed);
                return Some(chunk.as_bytes()[rem]);
            }
            rem -= chunk.len();
        }
        None
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        let start = range.start();
        let end = range.end();
        assert!(end <= self.total_len, "slice out of bounds: {range:?}");
        self.sliced_bytes.fetch_add(range.len(), Ordering::Relaxed);
        if start == end {
            return Cow::Borrowed("");
        }
        let mut out = String::with_capacity(end - start);
        let mut pos = 0usize;
        for chunk in &self.chunks {
            let chunk_end = pos + chunk.len();
            if chunk_end > start && pos < end {
                let lo = start.saturating_sub(pos);
                let hi = (end - pos).min(chunk.len());
                out.push_str(&chunk[lo..hi]);
            }
            pos = chunk_end;
            if pos >= end {
                break;
            }
        }
        Cow::Owned(out)
    }
}

#[test]
fn document_tree_randomized_edits_across_profiles_match_full_parse_and_html() {
    let mut no_frontmatter = Options::extended();
    no_frontmatter.yaml_frontmatter = false;
    no_frontmatter.toml_frontmatter = false;
    let profiles = [
        Options::commonmark(),
        Options::gfm(),
        Options::extended(),
        no_frontmatter,
    ];
    let snippets = [
        "",
        "a",
        "\n",
        "\r\n",
        "\r",
        "\n\n",
        "   ",
        "\t",
        "# Heading {#id}\n",
        "===\n",
        "---\n",
        "+++\n",
        "> quote\n",
        "> [!NOTE]\n> alert\n",
        "- item\n",
        "- [x] task\n",
        "1. one\n",
        "1) two\n",
        "```\ncode\n```\n",
        "~~~\ntilde\n~~~\n",
        "    indented\n",
        "| A | B |\n| - | - |\n| 1 | 2 |\n",
        "[^fn]: footnote\n",
        "[k]: https://example.com \"t\"\n",
        "[k] [^fn] **b** *i* `c` $m$\n",
        "<div>\nhtml\n</div>\n",
        "<details><summary>S</summary>\n\nbody\n\n</details>\n",
        "<!-- comment\n",
        "-->\n",
        "<a href=\"https://a.test\">x</a>\n",
    ];

    for (profile_idx, options) in profiles.into_iter().enumerate() {
        let mut rng = Rng(0xD0C7_CAFE_0001u64 ^ ((profile_idx as u64 + 1) << 32));
        let mut doc = String::from(
            "---\ntitle: demo\n---\n\n# Start\n\n- one\n- two\n- three\n- four\n- five\n\n\
             | H1 | H2 |\n| - | - |\n| r1 | r2 |\n| r3 | r4 |\n| r5 | r6 |\n| r7 | r8 |\n\n\
             [k]: https://example.com\n\nSee [k] and <b>hi</b>.\n",
        );
        let mut tree = DocumentTree::from_str(&doc, options);

        for step in 0..160 {
            let prev_doc = doc.clone();
            let prev_tree = tree.clone();

            let start = char_boundary_floor(&doc, rng.usize(doc.len() + 1));
            let max_del = if doc.len() < 120 || rng.usize(3) == 0 {
                0
            } else {
                32
            };
            let del_len = if max_del == 0 {
                0
            } else {
                rng.usize(max_del + 1)
            };
            let end = char_boundary_floor(&doc, (start + del_len).min(doc.len()));
            let replacement = if doc.len() < 120 {
                snippets[1 + rng.usize(snippets.len() - 1)]
            } else {
                snippets[rng.usize(snippets.len())]
            };

            doc.replace_range(start..end, replacement);
            let src = SyncChunkedSource::from_str(&doc, 19);
            let (next_tree, _) =
                tree.apply_edit_arc(TextEdit::new(start..end, replacement.len()), src);
            tree = next_tree;

            if step % 3 == 0 || step == 159 {
                let expected = DocumentTree::from_str(&doc, options);
                assert!(
                    tree.structural_eq(&expected),
                    "AST mismatch profile={profile_idx} step={step}\ndoc={doc:?}"
                );
                assert_eq!(
                    tree.frontmatter(),
                    expected.frontmatter(),
                    "frontmatter mismatch profile={profile_idx} step={step}"
                );
                let expected_html = expected.html_document();
                assert_eq!(
                    *tree.html_document(),
                    *expected_html,
                    "html_document mismatch profile={profile_idx} step={step}"
                );
                if step % 15 == 0 {
                    assert!(
                        prev_tree.structural_eq(&DocumentTree::from_str(&prev_doc, options)),
                        "previous snapshot corrupted at profile={profile_idx} step={step}"
                    );
                }
            }
        }
    }
}

#[test]
fn document_tree_large_lists_tables_blank_gaps_and_snapshots_stay_local() {
    let options = Options::extended();

    // 1. 10,000-item ordered list: editing item 5,002 reuses untouched items
    //    and preserves previous snapshot + cached inlines.
    let mut doc = String::from("---\ntitle: Big\n---\n\n# Top\n\n");
    for i in 1..=10_000 {
        doc.push_str(&format!("{i}. List item *{i}* referencing [site]\n"));
    }
    doc.push_str("\n[site]: https://example.com\n");

    let init_src = SyncChunkedSource::from_str(&doc, 64);
    let tree0 = DocumentTree::from_arc(init_src, options);
    assert_eq!(tree0.block_count(), 4);

    let list0 = tree0.root().child(2).unwrap();
    let id_5000 = list0.child(4999).unwrap().id();
    let id_5004 = list0.child(5003).unwrap().id();
    let _ = list0.child(4999).unwrap().child(0).unwrap().inlines();
    let _ = list0.child(5003).unwrap().child(0).unwrap().inlines();

    let pos_5002 = doc.find("*5002*").unwrap();
    doc.replace_range(pos_5002..pos_5002 + 6, "**FIVE**");
    let edit_src = SyncChunkedSource::from_str(&doc, 64);
    let (tree1, summary1) = tree0.apply_edit_arc(
        TextEdit::new(pos_5002..pos_5002 + 6, 8),
        Arc::clone(&edit_src) as _,
    );
    assert!(!summary1.defs_changed);
    assert!(
        edit_src.sliced() <= 4096,
        "list item edit read {} bytes out of {}",
        edit_src.sliced(),
        doc.len()
    );
    let list1 = tree1.root().child(2).unwrap();
    assert_ne!(list1.id(), list0.id());
    assert_eq!(list1.child(4999).unwrap().id(), id_5000);
    assert_eq!(list1.child(5003).unwrap().id(), id_5004);

    // Untouched items keep warm inline caches (0 reads!).
    edit_src.reset_counter();
    assert!(
        list1
            .child(4999)
            .unwrap()
            .child(0)
            .unwrap()
            .inlines()
            .is_some()
    );
    assert!(
        list1
            .child(5003)
            .unwrap()
            .child(0)
            .unwrap()
            .inlines()
            .is_some()
    );
    assert_eq!(edit_src.sliced(), 0);

    // Splitting the 10,000-item list in the middle reuses both halves.
    let split_pos = doc.find("5002. List item").unwrap();
    doc.insert_str(split_pos, "\n# Split Heading\n\n");
    let split_src = SyncChunkedSource::from_str(&doc, 64);
    let (tree2, _) = tree1.apply_edit_arc(
        TextEdit::new(split_pos..split_pos, 18),
        Arc::clone(&split_src) as _,
    );
    assert!(
        split_src.sliced() <= 4096,
        "list split read {} bytes out of {}",
        split_src.sliced(),
        doc.len()
    );
    assert_eq!(tree2.block_count(), 6);
    let second_list = tree2.root().child(4).unwrap();
    assert_eq!(second_list.kind(), SyntaxKind::List);
    assert_eq!(
        second_list.list_info().unwrap().kind,
        ListKind::Ordered {
            start: 5002,
            delimiter: b'.',
        }
    );
    assert!(tree2.structural_eq(&DocumentTree::from_str(&doc, options)));

    // Tail link-def update invalidates new snapshot's inlines while keeping
    // old snapshot `tree0` resolving the original URL.
    let url_pos = doc.rfind("https://example.com").unwrap();
    doc.replace_range(url_pos..url_pos + 19, "https://rust-lang.org");
    let def_src = SyncChunkedSource::from_str(&doc, 64);
    let (tree3, def_summary) = tree2.apply_edit_arc(
        TextEdit::new(url_pos..url_pos + 19, 21),
        Arc::clone(&def_src) as _,
    );
    assert!(def_summary.defs_changed);
    assert!(
        def_src.sliced() <= 4096,
        "tail link def edit read {} bytes",
        def_src.sliced()
    );
    let old_link = tree0
        .root()
        .child(2)
        .unwrap()
        .child(4999)
        .unwrap()
        .child(0)
        .unwrap()
        .inlines()
        .unwrap()
        .walk()
        .find(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        .unwrap();
    let new_link = tree3
        .root()
        .child(2)
        .unwrap()
        .child(4999)
        .unwrap()
        .child(0)
        .unwrap()
        .inlines()
        .unwrap()
        .walk()
        .find(|n| matches!(n.kind(), InlineNodeKind::Link { .. }))
        .unwrap();
    assert!(matches!(
        old_link.kind(),
        InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://example.com"
    ));
    assert!(matches!(
        new_link.kind(),
        InlineNodeKind::Link { destination, .. } if destination.as_ref() == "https://rust-lang.org"
    ));

    // 2. 5,000-row table: editing row 2,500 splices 1 row in O(log R).
    let mut table_doc = String::from("| C1 | C2 |\n| --- | ---: |\n");
    for i in 0..5_000 {
        table_doc.push_str(&format!("| **a{i}** | b{i} |\n"));
    }
    let t_tree0 = DocumentTree::from_str(&table_doc, options);
    let t0 = t_tree0.root().child(0).unwrap();
    let row_100_id = t0.child(101).unwrap().id();
    let row_4000_id = t0.child(4001).unwrap().id();
    let _ = t0.child(101).unwrap().table_cell_inlines(0);

    let r2500 = table_doc.find("a2500").unwrap();
    table_doc.replace_range(r2500..r2500 + 5, "EDITED");
    let t_src = SyncChunkedSource::from_str(&table_doc, 64);
    let (t_tree1, t_sum) =
        t_tree0.apply_edit_arc(TextEdit::new(r2500..r2500 + 5, 6), Arc::clone(&t_src) as _);
    assert!(!t_sum.defs_changed);
    assert!(
        t_src.sliced() <= 512,
        "table body edit read {} bytes out of {}",
        t_src.sliced(),
        table_doc.len()
    );
    let t1 = t_tree1.root().child(0).unwrap();
    assert_ne!(t1.id(), t0.id());
    assert_eq!(t1.child(101).unwrap().id(), row_100_id);
    assert_eq!(t1.child(4001).unwrap().id(), row_4000_id);
    assert!(t_tree1.structural_eq(&DocumentTree::from_str(&table_doc, options)));

    // Appending at the exact end of a body row (immediately before '\n') and at
    // the exact end of the final body row must both keep row-level reuse.
    let r2500_end = table_doc[r2500..].find('\n').unwrap() + r2500;
    table_doc.insert(r2500_end, 'z');
    let t_src2 = SyncChunkedSource::from_str(&table_doc, 64);
    let (t_tree2, _) = t_tree1.apply_edit_arc(
        TextEdit::new(r2500_end..r2500_end, 1),
        Arc::clone(&t_src2) as _,
    );
    assert!(
        t_src2.sliced() <= 512,
        "table row-end append read {} bytes out of {}",
        t_src2.sliced(),
        table_doc.len()
    );
    let t2 = t_tree2.root().child(0).unwrap();
    assert_eq!(t2.child(101).unwrap().id(), row_100_id);
    assert_eq!(t2.child(4001).unwrap().id(), row_4000_id);
    assert!(t_tree2.structural_eq(&DocumentTree::from_str(&table_doc, options)));

    let last_row_end = table_doc.len() - 1;
    table_doc.insert(last_row_end, '!');
    let t_src3 = SyncChunkedSource::from_str(&table_doc, 64);
    let (t_tree3, _) = t_tree2.apply_edit_arc(
        TextEdit::new(last_row_end..last_row_end, 1),
        Arc::clone(&t_src3) as _,
    );
    assert!(
        t_src3.sliced() <= 512,
        "table final-row-end append read {} bytes out of {}",
        t_src3.sliced(),
        table_doc.len()
    );
    let t3 = t_tree3.root().child(0).unwrap();
    assert_eq!(t3.child(101).unwrap().id(), row_100_id);
    assert_eq!(t3.child(4001).unwrap().id(), row_4000_id);
    assert!(t_tree3.structural_eq(&DocumentTree::from_str(&table_doc, options)));

    // Deleting '\n' before an indented body row inside a table must merge rows
    // cleanly.
    let mut indented_table = String::from("a|b\n-|-\nr0|c0\n  r1|c1\nr2|c2\nr3|c3\nr4|c4\n");
    let it_tree0 = DocumentTree::from_str(&indented_table, options);
    let nl_pos = indented_table.find("\n  r1").unwrap();
    indented_table.remove(nl_pos);
    let (it_tree1, _) =
        it_tree0.apply_edit(TextEdit::new(nl_pos..nl_pos + 1, 0), indented_table.clone());
    assert!(it_tree1.structural_eq(&DocumentTree::from_str(&indented_table, options)));

    // 3. 5,000-line blank gap: editing inside the blank gap reuses both sides.
    let mut gap_doc = format!("# Before\n\n{}# After\n", "\n".repeat(5_000));
    let g_tree0 = DocumentTree::from_str(&gap_doc, options);
    let before_id = g_tree0.root().child(0).unwrap().id();
    let after_id = g_tree0.root().child(1).unwrap().id();
    let mid = 2_500;
    gap_doc.insert_str(mid, "Middle paragraph\n\n");
    let g_src = SyncChunkedSource::from_str(&gap_doc, 64);
    let (g_tree1, _) = g_tree0.apply_edit_arc(TextEdit::new(mid..mid, 18), Arc::clone(&g_src) as _);
    assert!(
        g_src.sliced() <= 4096,
        "blank gap edit read {} bytes",
        g_src.sliced()
    );
    assert_eq!(g_tree1.block_count(), 3);
    assert_eq!(g_tree1.root().child(0).unwrap().id(), before_id);
    assert_eq!(g_tree1.root().child(2).unwrap().id(), after_id);
    assert!(g_tree1.structural_eq(&DocumentTree::from_str(&gap_doc, options)));

    // 4. Targeted regressions for boundary, frontmatter, auto-numbering,
    //    blank-gap, and unified list-resync edge cases. a) Inserting before
    //    YAML/TOML frontmatter must not reuse Frontmatter at a non-zero offset.
    let mut fm_doc = String::from("---\ntitle: demo\n---\n\n# Start\n");
    let fm_tree0 = DocumentTree::from_str(&fm_doc, options);
    assert!(fm_tree0.frontmatter().is_some());
    fm_doc.insert_str(0, "hello\n\n");
    let (fm_tree1, _) = fm_tree0.apply_edit(TextEdit::new(0..0, 7), fm_doc.clone());
    assert!(fm_tree1.frontmatter().is_none());
    assert!(fm_tree1.structural_eq(&DocumentTree::from_str(&fm_doc, options)));

    //    b) Deleting the newline between two list items merges them.
    let mut nl_del = String::from("- a\n- b\n- c\n- d\n");
    let nl_tree0 = DocumentTree::from_str(&nl_del, options);
    nl_del.replace_range(3..4, "");
    let (nl_tree1, _) = nl_tree0.apply_edit(TextEdit::new(3..4, 0), nl_del.clone());
    assert!(nl_tree1.structural_eq(&DocumentTree::from_str(&nl_del, options)));

    //    c) Auto-numbering allows non-1 start when all subsequent items use 1.
    let mut auto_doc = String::from("2. a\n1. b\n1. c\n1. d\n");
    let auto_tree0 = DocumentTree::from_str(&auto_doc, options);
    auto_doc.replace_range(3..4, "z");
    let (auto_tree1, _) = auto_tree0.apply_edit(TextEdit::new(3..4, 1), auto_doc.clone());
    assert!(auto_tree1.structural_eq(&DocumentTree::from_str(&auto_doc, options)));
    assert!(
        auto_tree1
            .root()
            .child(0)
            .unwrap()
            .list_info()
            .unwrap()
            .auto_numbered
    );

    //    d) Short document editing first heading reuses suffix headings.
    let mut short_doc = String::from("# H1\n\n# H2\n\n# H3\n");
    let s_tree0 = DocumentTree::from_str(&short_doc, options);
    let h2_id = s_tree0.root().child(1).unwrap().id();
    let h3_id = s_tree0.root().child(2).unwrap().id();
    let _ = s_tree0.root().child(1).unwrap().inlines();
    short_doc.replace_range(2..4, "One");
    let s_src = SyncChunkedSource::from_str(&short_doc, 64);
    let (s_tree1, s_sum) = s_tree0.apply_edit_arc(TextEdit::new(2..4, 3), Arc::clone(&s_src) as _);
    assert_eq!(s_sum.reused_suffix_blocks, 2);
    assert_ne!(s_tree1.root().id(), s_tree0.root().id());
    assert_eq!(s_tree1.root().child(1).unwrap().id(), h2_id);
    assert_eq!(s_tree1.root().child(2).unwrap().id(), h3_id);
    s_src.reset_counter();
    assert!(s_tree1.root().child(1).unwrap().inlines().is_some());
    assert_eq!(s_src.sliced(), 0);

    //    e) Inserting 50,000 newlines between a heading and a 5-item list,
    //       then editing halfway through that new gap stays local.
    let mut pre_list_gap = String::from("# A\n- a\n- b\n- c\n- d\n- e\n");
    let pl_tree0 = DocumentTree::from_str(&pre_list_gap, options);
    let pl_a_id = pl_tree0.root().child(0).unwrap().id();
    pre_list_gap.insert_str(4, &"\n".repeat(50_000));
    let (pl_tree1, _) = pl_tree0.apply_edit(TextEdit::new(4..4, 50_000), pre_list_gap.clone());
    pre_list_gap.insert(25_000, 'x');
    let pl_src = SyncChunkedSource::from_str(&pre_list_gap, 64);
    let (pl_tree2, pl_sum) =
        pl_tree1.apply_edit_arc(TextEdit::new(25_000..25_000, 1), Arc::clone(&pl_src) as _);
    assert!(
        pl_sum.reparsed_range.len() <= 4096 && pl_src.sliced() <= 4096,
        "edit in blank gap before large list reparsed {} / sliced {} bytes",
        pl_sum.reparsed_range.len(),
        pl_src.sliced()
    );
    assert_eq!(pl_tree2.root().child(0).unwrap().id(), pl_a_id);
    assert!(pl_tree2.structural_eq(&DocumentTree::from_str(&pre_list_gap, options)));

    //    f) Replacing the first list item with a blank line stores the suffix
    //       list's clean gap relative to the preceding heading.
    let mut head_list = String::from("# A\n- a\n- b\n- c\n- d\n- e\n");
    let hl_tree0 = DocumentTree::from_str(&head_list, options);
    head_list.replace_range(4..8, "\n");
    let (hl_tree1, _) = hl_tree0.apply_edit(TextEdit::new(4..8, 1), head_list.clone());
    assert!(hl_tree1.structural_eq(&DocumentTree::from_str(&head_list, options)));
    head_list.insert(3, 'x');
    let (hl_tree2, _) = hl_tree1.apply_edit(TextEdit::new(3..3, 1), head_list.clone());
    assert!(hl_tree2.structural_eq(&DocumentTree::from_str(&head_list, options)));

    //    g) Deleting the first newline of a 50,000-newline blank-only document
    //       and inserting at offset 25,000 both stay local.
    let mut blank_only = "\n".repeat(50_000);
    let bo_tree0 = DocumentTree::from_str(&blank_only, options);
    let del_src = SyncChunkedSource::from_str(&blank_only[1..], 64);
    let (bo_tree1, del_sum) =
        bo_tree0.apply_edit_arc(TextEdit::new(0..1, 0), Arc::clone(&del_src) as _);
    assert!(
        del_sum.reparsed_range.len() <= 4096 && del_src.sliced() <= 4096,
        "deleting byte 0 of blank-only doc reparsed {} / sliced {} bytes",
        del_sum.reparsed_range.len(),
        del_src.sliced()
    );
    blank_only.remove(0);
    blank_only.insert_str(25_000, "hello\n");
    let ins_src = SyncChunkedSource::from_str(&blank_only, 64);
    let (bo_tree2, ins_sum) =
        bo_tree1.apply_edit_arc(TextEdit::new(25_000..25_000, 6), Arc::clone(&ins_src) as _);
    assert!(
        ins_sum.reparsed_range.len() <= 4096 && ins_src.sliced() <= 4096,
        "blank-only doc mid insert reparsed {} / sliced {} bytes",
        ins_sum.reparsed_range.len(),
        ins_src.sliced()
    );
    assert!(bo_tree2.structural_eq(&DocumentTree::from_str(&blank_only, options)));

    //    h) Unified post-list locality: editing a heading separated from a
    //       5,000-item list by a paragraph without a blank line reuses the
    //       list prefix in O(log M), and editing a heading before a 5,000-item
    //       list into a paragraph resyncs inside the list.
    let mut post_list = String::from("# Intro\n\n");
    for i in 1..=5_000 {
        post_list.push_str(&format!("- item {i}\n"));
    }
    post_list.push_str("\nParagraph\n# Tail\n");
    let post_tree0 = DocumentTree::from_str(&post_list, options);
    let tail_pos = post_list.rfind("Tail").unwrap();
    post_list.replace_range(tail_pos..tail_pos + 4, "End");
    let post_src = SyncChunkedSource::from_str(&post_list, 64);
    let (post_tree1, post_sum) = post_tree0.apply_edit_arc(
        TextEdit::new(tail_pos..tail_pos + 4, 3),
        Arc::clone(&post_src) as _,
    );
    assert!(
        post_sum.reparsed_range.len() <= 4096 && post_src.sliced() <= 4096,
        "post-list heading edit reparsed {} / sliced {} bytes",
        post_sum.reparsed_range.len(),
        post_src.sliced()
    );
    assert!(post_tree1.structural_eq(&DocumentTree::from_str(&post_list, options)));

    //    Turning `# Intro` into `Intro` before the 5,000-item list resyncs at
    //    the list rather than reparsing all 5,000 items.
    post_list.replace_range(0..2, "");
    let pre_src = SyncChunkedSource::from_str(&post_list, 64);
    let (post_tree2, pre_sum) =
        post_tree1.apply_edit_arc(TextEdit::new(0..2, 0), Arc::clone(&pre_src) as _);
    assert!(
        pre_sum.reparsed_range.len() <= 4096 && pre_src.sliced() <= 4096,
        "pre-list heading edit reparsed {} / sliced {} bytes",
        pre_sum.reparsed_range.len(),
        pre_src.sliced()
    );
    assert!(post_tree2.structural_eq(&DocumentTree::from_str(&post_list, options)));

    //    i) Non-def edit in a document with 500 link definitions keeps
    //       abs_link_defs lazy while still returning exact shifted spans when
    //       link_defs() is called.
    let mut many_defs = String::from("Intro para\n\n");
    for i in 0..500 {
        many_defs.push_str(&format!("[d{i}]: https://e.test/{i}\n"));
    }
    let md_tree0 = DocumentTree::from_str(&many_defs, options);
    many_defs.replace_range(0..5, "Changed");
    let (md_tree1, md_sum) = md_tree0.apply_edit(TextEdit::new(0..5, 7), many_defs.clone());
    assert!(!md_sum.defs_changed);
    assert_eq!(
        md_tree1.link_defs(),
        DocumentTree::from_str(&many_defs, options).link_defs()
    );

    //    j) Editing earlier items in a list whose reused suffix item contains a
    //       link definition must invalidate cached absolute link_defs spans.
    let mut list_def_doc = String::from("- a\n- b\n- c\n- [z]: url\n");
    let ld_tree0 = DocumentTree::from_str(&list_def_doc, options);
    let _ = ld_tree0.link_defs();
    list_def_doc.insert_str(2, "xy");
    let (ld_tree1, ld_sum) = ld_tree0.apply_edit(TextEdit::new(2..2, 2), list_def_doc.clone());
    assert!(!ld_sum.defs_changed);
    let ld_full = DocumentTree::from_str(&list_def_doc, options);
    assert_eq!(ld_tree1.link_defs(), ld_full.link_defs());
    assert!(ld_tree1.structural_eq(&ld_full));

    //    k) Editing the middle of a single-block list reports both preserved
    //       prefix and suffix list segments in `EditSummary`.
    let mut six_list = String::from("- 1\n- 2\n- 3\n- 4\n- 5\n- 6\n");
    let six_tree0 = DocumentTree::from_str(&six_list, options);
    let item3 = six_list.find("- 3").unwrap() + 2;
    six_list.replace_range(item3..item3 + 1, "three");
    let (six_tree1, six_sum) =
        six_tree0.apply_edit(TextEdit::new(item3..item3 + 1, 5), six_list.clone());
    assert_eq!(six_sum.reused_prefix_blocks, 1);
    assert_eq!(six_sum.reused_suffix_blocks, 1);
    assert!(six_tree1.structural_eq(&DocumentTree::from_str(&six_list, options)));
}
