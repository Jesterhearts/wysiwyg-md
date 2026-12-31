#![no_main]

use std::sync::Arc;

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use md_syntax::DocumentTree;
use md_syntax::Options;
use md_syntax::TextEdit;
use md_syntax::TextRange;
use md_syntax::html::analyze_html;
use md_syntax::parse;

/// Bit-packed `Options` flags (2 bytes instead of 15) so short fuzz runs
/// starting from an empty corpus decode valid inputs immediately.
#[derive(Arbitrary, Debug)]
struct FuzzOptions(u16);

impl From<FuzzOptions> for Options {
    fn from(FuzzOptions(bits): FuzzOptions) -> Self {
        Self {
            tables: (bits & (1 << 0)) != 0,
            task_lists: (bits & (1 << 1)) != 0,
            extended_task_lists: (bits & (1 << 14)) != 0,
            strikethrough: (bits & (1 << 2)) != 0,
            autolinks: (bits & (1 << 3)) != 0,
            alerts: (bits & (1 << 4)) != 0,
            footnotes: (bits & (1 << 5)) != 0,
            math: (bits & (1 << 6)) != 0,
            superscript: (bits & (1 << 7)) != 0,
            subscript: (bits & (1 << 8)) != 0,
            insert: (bits & (1 << 9)) != 0,
            highlight: (bits & (1 << 10)) != 0,
            yaml_frontmatter: (bits & (1 << 11)) != 0,
            toml_frontmatter: (bits & (1 << 12)) != 0,
            heading_attributes: (bits & (1 << 13)) != 0,
        }
    }
}

#[derive(Arbitrary, Debug)]
struct FuzzEdit {
    start: u16,
    del_len: u16,
    insert: String,
    window_start: u16,
    window_len: u16,
}

#[derive(Arbitrary, Debug)]
struct IncrementalInput {
    options: FuzzOptions,
    initial: String,
    edits: Vec<FuzzEdit>,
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

fuzz_target!(|input: IncrementalInput| {
    let options: Options = input.options.into();
    let mut doc = input.initial;
    let mut tree = DocumentTree::from_str(&doc, options);

    let full = parse(&doc, options);
    assert_eq!(tree.to_syntax_tree(), full);
    assert_eq!(tree.block_count(), full.blocks.len());

    for edit in input.edits.into_iter().take(32) {
        let len = doc.len();
        let start = if len == 0 {
            0
        } else {
            char_boundary_floor(&doc, (edit.start as usize) % (len + 1))
        };
        let end = char_boundary_floor(&doc, start.saturating_add(edit.del_len as usize).min(len));
        doc.replace_range(start..end, &edit.insert);

        let (next_tree, _) = tree.apply_edit(
            TextEdit::new(start..end, edit.insert.len()),
            Arc::<str>::from(doc.as_str()),
        );
        tree = next_tree;

        let full = parse(&doc, options);
        assert_eq!(tree.to_syntax_tree(), full);
        assert_eq!(tree.block_count(), full.blocks.len());
        for (idx, block) in full.blocks.iter().enumerate() {
            assert_eq!(tree.block_range(idx), Some(block.range));
        }
        assert_eq!(tree.link_defs(), full.link_defs);
        assert_eq!(*tree.footnote_defs(), *full.footnote_defs);

        let new_len = doc.len();
        let win_start = if new_len == 0 {
            0
        } else {
            char_boundary_floor(&doc, (edit.window_start as usize) % (new_len + 1))
        };
        let win_end = char_boundary_floor(
            &doc,
            win_start
                .saturating_add(edit.window_len as usize)
                .min(new_len),
        );
        let win = TextRange::new(win_start, win_end);
        let overlapping: Vec<TextRange> = tree
            .containers_overlapping(win)
            .into_iter()
            .map(|n| n.range())
            .collect();
        let expected_overlapping: Vec<TextRange> = full
            .blocks
            .iter()
            .filter(|b| b.range.overlaps(win))
            .map(|b| b.range)
            .collect();
        assert_eq!(overlapping, expected_overlapping);

        let full_html = analyze_html(&doc, &full.blocks);
        assert_eq!(*tree.html_document(), full_html);
        let win_html = tree.html_in_range(win);
        let expected_win_imgs: Vec<_> = full_html
            .images
            .iter()
            .filter(|img| img.range.overlaps(win))
            .cloned()
            .collect();
        assert_eq!(win_html.images, expected_win_imgs);
    }
});
