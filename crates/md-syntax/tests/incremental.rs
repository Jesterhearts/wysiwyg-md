use std::borrow::Cow;
use std::cell::Cell;

use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::CodeBlockKind;
use md_syntax::IncrementalParser;
use md_syntax::InlineKind;
use md_syntax::ListKind;
use md_syntax::Options;
use md_syntax::SyntaxTree;
use md_syntax::TextEdit;
use md_syntax::TextRange;
use md_syntax::TextSource;
use md_syntax::parse;
use md_syntax::walk_inlines;

/// Non-contiguous rope-like `TextSource` that splits text across small fixed
/// chunks and tracks bytes sliced by callers so tests verify the incremental
/// parser never flattens the whole document.
struct ChunkedTextSource {
    chunks: Vec<String>,
    total_len: usize,
    sliced_bytes: Cell<usize>,
}

impl ChunkedTextSource {
    fn from_str(
        text: &str,
        chunk_target: usize,
    ) -> Self {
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
        Self {
            chunks,
            total_len: text.len(),
            sliced_bytes: Cell::new(0),
        }
    }

    fn reset_counter(&self) {
        self.sliced_bytes.set(0);
    }

    fn sliced(&self) -> usize {
        self.sliced_bytes.get()
    }
}

impl TextSource for ChunkedTextSource {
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
                self.sliced_bytes.set(self.sliced_bytes.get() + 1);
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
        self.sliced_bytes.set(self.sliced_bytes.get() + range.len());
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

fn expected_windowed_blocks(
    full: &SyntaxTree,
    win: TextRange,
) -> Vec<Block> {
    if win.is_empty() {
        return Vec::new();
    }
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
                let mut visible = Vec::new();
                let mut first_idx = None;
                for (idx, item) in items.iter().enumerate() {
                    if item.range.overlaps(win) {
                        first_idx.get_or_insert(idx);
                        visible.push(item.clone());
                    }
                }
                if let Some(first_idx) = first_idx {
                    let shifted_kind = match *kind {
                        ListKind::Bullet { marker } => ListKind::Bullet { marker },
                        ListKind::Ordered { start, delimiter } => ListKind::Ordered {
                            start: start.saturating_add(first_idx as u64),
                            delimiter,
                        },
                    };
                    let range = TextRange::new(
                        visible.first().expect("non-empty").range.start(),
                        visible.last().expect("non-empty").range.end(),
                    );
                    expected.push(Block {
                        range,
                        kind: BlockKind::List {
                            kind: shifted_kind,
                            tight: *tight,
                            auto_numbered: *auto_numbered,
                            items: visible,
                        },
                    });
                }
            }
            _ => expected.push(block.clone()),
        }
    }
    expected
}

fn assert_full_and_windowed_equivalence(
    parser: &IncrementalParser,
    doc: &str,
    options: Options,
    context: &str,
) {
    let source = ChunkedTextSource::from_str(doc, 19);
    let full = parse(doc, options);
    let inc = parser.tree(&source);
    assert_eq!(inc, full, "tree mismatch ({context})");
    assert_eq!(
        parser.block_count(),
        full.blocks.len(),
        "block_count mismatch ({context})"
    );
    for (idx, block) in full.blocks.iter().enumerate() {
        assert_eq!(
            parser.block_range(idx),
            Some(block.range),
            "block_range({idx}) mismatch ({context})"
        );
    }
    assert_eq!(parser.block_range(full.blocks.len()), None);

    if doc.is_empty() {
        assert!(
            parser
                .blocks_in_range(&source, TextRange::new(0, 0))
                .is_empty()
        );
        return;
    }

    let third = doc.len() / 3;
    let two_thirds = (doc.len() * 2) / 3;
    let windows = [
        TextRange::new(0, doc.len()),
        TextRange::new(0, third.max(1)),
        TextRange::new(third, two_thirds.max(third)),
        TextRange::new(two_thirds, doc.len()),
    ];
    for win in windows {
        let got_blocks = parser.blocks_in_range(&source, win);
        let want_blocks = expected_windowed_blocks(&full, win);
        assert_eq!(
            got_blocks, want_blocks,
            "blocks_in_range({win:?}) mismatch ({context})"
        );
        let got_tree = parser.tree_in_range(&source, win);
        assert_eq!(got_tree.blocks, want_blocks);
        assert_eq!(got_tree.link_defs, full.link_defs);
        assert_eq!(got_tree.footnote_defs, full.footnote_defs);
    }
}

#[test]
fn randomized_edits_across_profiles_match_full_parse() {
    let seed_doc = "\
---
title: Stress
---

# Title {#top}

Intro with [link][a], *em*, ^sup^, ~sub~, ~~del~~, ++ins++, ==mark==, $x+y$, [^f1].

- item 1
  - nested 1
  - nested 2
- item 2

3. ord a
4. ord b
5. ord c

| col1 | col2 |
| :--- | ---: |
| v1   | v2   |

> [!NOTE]
> alert text

[a]: /alpha \"A\"
[^f1]: footnote one
";

    let snippets = [
        "",
        " ",
        "  ",
        "    ",
        "\n",
        "\n\n",
        "\r\n",
        "\r",
        "- ",
        "* ",
        "1. ",
        "5) ",
        "> ",
        "# ",
        "---",
        "+++",
        "...",
        "```\n",
        "~~~\n",
        "| a | b |\n| - | - |\n",
        "[a]: /beta\n",
        "[b]: /gamma\n",
        "[^f1]: updated\n",
        "[^f2]: second\n",
        "- [x] task\n",
        "hello *world* [a] [^f1]",
        "cafe\u{0301} \u{1F680} \u{4E2D}\u{6587}",
        "<!-- html -->\n",
    ];

    for (profile_idx, options) in [Options::commonmark(), Options::gfm(), Options::extended()]
        .into_iter()
        .enumerate()
    {
        let mut doc = seed_doc.to_string();
        let initial_source = ChunkedTextSource::from_str(&doc, 23);
        let mut parser = IncrementalParser::new(&initial_source, options);
        assert_full_and_windowed_equivalence(&parser, &doc, options, "initial");

        let mut rng = Rng(0x5EED_1234_5678_9ABC ^ ((profile_idx as u64 + 1) * 0x9E37_79B9));
        let mut checked_states = 0usize;
        let mut multi_block_states = 0usize;
        for step in 0..160 {
            let (start, end, replacement): (usize, usize, String) = if parser.block_count() < 5
                && step % 5 == 0
            {
                // If an unclosed fence or series of deletions collapsed the
                // document to just a few top-level blocks, close only an
                // actually open fence and append fresh multi-block
                // structure via an incremental edit so later steps still
                // exercise reuse and windowing across many blocks.
                let mut recovery = String::new();
                if let Some(last) = parse(&doc, options).blocks.last()
                    && let BlockKind::CodeBlock {
                        kind:
                            CodeBlockKind::Fenced {
                                fence_char,
                                fence_len,
                                close_fence: None,
                                ..
                            },
                        ..
                    } = &last.kind
                {
                    recovery.push('\n');
                    for _ in 0..*fence_len {
                        recovery.push(*fence_char as char);
                    }
                }
                recovery.push_str("\n\n# Next\n\n- a\n- b\n\n1. one\n2. two\n\n> quote\n\npara\n");
                (doc.len(), doc.len(), recovery)
            } else {
                let start = char_boundary_floor(&doc, rng.usize(doc.len() + 1));
                let mode = rng.usize(10);
                let max_del = if doc.len() < 160 || mode < 5 {
                    0
                } else if mode < 8 {
                    20
                } else {
                    48
                };
                let del_len = if max_del == 0 {
                    0
                } else {
                    rng.usize(max_del + 1)
                };
                let end = char_boundary_floor(&doc, (start + del_len).min(doc.len()));
                let replacement = if doc.len() < 160 {
                    snippets[1 + rng.usize(snippets.len() - 1)]
                } else {
                    snippets[rng.usize(snippets.len())]
                };
                (start, end, replacement.to_string())
            };

            doc.replace_range(start..end, &replacement);
            let source = ChunkedTextSource::from_str(&doc, 17);
            let _ = parser.apply_edit(TextEdit::new(start..end, replacement.len()), &source);

            if step % 4 == 0 || step == 159 {
                let label = format!("profile={profile_idx} step={step}");
                assert_full_and_windowed_equivalence(&parser, &doc, options, &label);
                checked_states += 1;
                if parser.block_count() >= 5 {
                    multi_block_states += 1;
                }
            }
        }
        assert!(
            multi_block_states * 2 >= checked_states,
            "profile={profile_idx} stayed too small: only {multi_block_states}/{checked_states} \
             checked states had >= 5 blocks"
        );
    }
}

#[test]
fn large_rope_document_edits_and_viewport_queries_stay_local() {
    let options = Options::extended();
    let mut doc = String::new();
    doc.push_str("---\ntitle: Big Doc\n---\n\n");
    doc.push_str("# Overview {#overview}\n\n");
    for i in 1..=10_000 {
        doc.push_str(&format!("{i}. List item *{i}* referencing [site]\n"));
    }
    doc.push_str("\n[site]: https://example.com\n");

    let init_source = ChunkedTextSource::from_str(&doc, 64);
    let mut parser = IncrementalParser::new(&init_source, options);
    assert_eq!(parser.block_count(), 4);

    // Query a 15-item viewport in the middle of the 10,000-item ordered list.
    let start_5000 = doc.find("5000. List item").unwrap();
    let end_5015 = doc.find("5015. List item").unwrap();
    let win = TextRange::new(start_5000, end_5015);
    let view_source = ChunkedTextSource::from_str(&doc, 64);
    let blocks = parser.blocks_in_range(&view_source, win);
    assert_eq!(blocks.len(), 1);
    assert!(
        view_source.sliced() <= 1024,
        "viewport query sliced {} bytes",
        view_source.sliced()
    );
    match &blocks[0].kind {
        BlockKind::List {
            kind, tight, items, ..
        } => {
            assert_eq!(
                *kind,
                ListKind::Ordered {
                    start: 5_000,
                    delimiter: b'.',
                }
            );
            assert!(*tight);
            assert_eq!(items.len(), 15);
        }
        other => panic!("expected windowed ordered list, got {other:?}"),
    }

    // Re-querying the same viewport hits per-item inline caches with 0 reads.
    view_source.reset_counter();
    let cached_blocks = parser.blocks_in_range(&view_source, win);
    assert_eq!(cached_blocks, blocks);
    assert_eq!(view_source.sliced(), 0);

    // Edit item 5,002's inline markup (`*5002*` -> `**FIVE**`): only a tiny
    // local slice should be read, and the viewport immediately reflects the new
    // `Strong` AST node while reusing cached untouched sibling items.
    let pos_5002 = doc.find("*5002*").unwrap();
    doc.replace_range(pos_5002..pos_5002 + 6, "**FIVE**");
    let edit_source = ChunkedTextSource::from_str(&doc, 64);
    let summary = parser.apply_edit(TextEdit::new(pos_5002..pos_5002 + 6, 8), &edit_source);
    assert!(!summary.defs_changed);
    assert!(
        edit_source.sliced() <= 256,
        "local list item edit sliced {} bytes",
        edit_source.sliced()
    );
    assert!(summary.reparsed_range.len() <= 256);

    let win_after_edit = TextRange::new(start_5000, end_5015 + 2);
    edit_source.reset_counter();
    let edited_blocks = parser.blocks_in_range(&edit_source, win_after_edit);
    assert!(
        edit_source.sliced() <= 128,
        "re-querying viewport after 1-item edit sliced {} bytes",
        edit_source.sliced()
    );
    assert_eq!(
        edited_blocks,
        expected_windowed_blocks(&parse(&doc, options), win_after_edit)
    );
    let mut saw_strong = false;
    if let BlockKind::List { items, .. } = &edited_blocks[0].kind
        && let BlockKind::Paragraph { inlines, .. } = &items[2].children[0].kind
    {
        walk_inlines(inlines, |inl| {
            if matches!(inl.kind, InlineKind::Strong { .. }) {
                saw_strong = true;
            }
        });
    }
    assert!(saw_strong, "edited item should now contain Strong");

    // Updating the `[site]` destination invalidates cached inlines so the
    // viewport reflects the new URL.
    let url_pos = doc.rfind("https://example.com").unwrap();
    doc.replace_range(url_pos..url_pos + 19, "https://rust-lang.org");
    let def_source = ChunkedTextSource::from_str(&doc, 64);
    let def_summary = parser.apply_edit(TextEdit::new(url_pos..url_pos + 19, 21), &def_source);
    assert!(def_summary.defs_changed);
    assert!(
        def_source.sliced() <= 256,
        "tail link def edit sliced {} bytes",
        def_source.sliced()
    );

    let updated = parser.blocks_in_range(&def_source, win_after_edit);
    assert_eq!(
        updated,
        expected_windowed_blocks(&parse(&doc, options), win_after_edit)
    );
}
