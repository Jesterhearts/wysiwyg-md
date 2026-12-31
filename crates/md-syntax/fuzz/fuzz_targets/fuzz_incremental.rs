#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use md_syntax::Block;
use md_syntax::BlockKind;
use md_syntax::IncrementalParser;
use md_syntax::ListKind;
use md_syntax::Options;
use md_syntax::SyntaxTree;
use md_syntax::TextEdit;
use md_syntax::TextRange;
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

fuzz_target!(|input: IncrementalInput| {
    let options: Options = input.options.into();
    let mut doc = input.initial;
    let mut parser = IncrementalParser::new(&doc, options);

    let full = parse(&doc, options);
    assert_eq!(parser.tree(&doc), full);
    assert_eq!(parser.block_count(), full.blocks.len());

    for edit in input.edits.into_iter().take(32) {
        let len = doc.len();
        let start = if len == 0 {
            0
        } else {
            char_boundary_floor(&doc, (edit.start as usize) % (len + 1))
        };
        let end = char_boundary_floor(&doc, start.saturating_add(edit.del_len as usize).min(len));
        doc.replace_range(start..end, &edit.insert);

        let _ = parser.apply_edit(TextEdit::new(start..end, edit.insert.len()), &doc);

        let full = parse(&doc, options);
        assert_eq!(parser.tree(&doc), full);
        assert_eq!(parser.block_count(), full.blocks.len());
        for (idx, block) in full.blocks.iter().enumerate() {
            assert_eq!(parser.block_range(idx), Some(block.range));
        }

        let new_len = doc.len();
        let win_start = if new_len == 0 {
            0
        } else {
            (edit.window_start as usize) % (new_len + 1)
        };
        let win_end = win_start
            .saturating_add(edit.window_len as usize)
            .min(new_len);
        let win = TextRange::new(win_start, win_end);
        let want = expected_windowed_blocks(&full, win);
        assert_eq!(parser.blocks_in_range(&doc, win), want);
        let win_tree = parser.tree_in_range(&doc, win);
        assert_eq!(win_tree.blocks, want);
        assert_eq!(win_tree.link_defs, full.link_defs);
        assert_eq!(win_tree.footnote_defs, full.footnote_defs);
    }
});
