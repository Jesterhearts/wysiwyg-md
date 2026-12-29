#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use md_syntax::BlockKind;
use md_syntax::Options;
use md_syntax::heading_anchor;
use md_syntax::parse;
use md_syntax::plain_text;
use md_syntax::walk_blocks;
use md_syntax::walk_inlines;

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
struct ParseInput {
    options: FuzzOptions,
    source: String,
}

fuzz_target!(|input: ParseInput| {
    let options: Options = input.options.into();
    let src = &input.source;
    let tree = parse(src, options);

    walk_blocks(&tree.blocks, |block| {
        assert!(block.range.end() <= src.len());
        assert!(src.is_char_boundary(block.range.start()));
        assert!(src.is_char_boundary(block.range.end()));

        match &block.kind {
            BlockKind::Paragraph { inlines, .. } => {
                let _ = plain_text(src, inlines);
                walk_inlines(inlines, |inl| {
                    assert!(inl.range.end() <= src.len());
                    assert!(src.is_char_boundary(inl.range.start()));
                    assert!(src.is_char_boundary(inl.range.end()));
                });
            }
            BlockKind::Heading { inlines, .. } => {
                let _ = heading_anchor(src, inlines);
                walk_inlines(inlines, |inl| {
                    assert!(inl.range.end() <= src.len());
                    assert!(src.is_char_boundary(inl.range.start()));
                    assert!(src.is_char_boundary(inl.range.end()));
                });
            }
            BlockKind::Table { header, rows, .. } => {
                for row in std::iter::once(header).chain(rows.iter()) {
                    for cell in &row.cells {
                        let _ = plain_text(src, &cell.inlines);
                        walk_inlines(&cell.inlines, |inl| {
                            assert!(inl.range.end() <= src.len());
                            assert!(src.is_char_boundary(inl.range.start()));
                            assert!(src.is_char_boundary(inl.range.end()));
                        });
                    }
                }
            }
            _ => {}
        }
    });
});
