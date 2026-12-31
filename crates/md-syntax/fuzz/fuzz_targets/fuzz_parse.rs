#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use md_syntax::DocumentTree;
use md_syntax::Options;
use md_syntax::SyntaxKind;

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
    let tree = DocumentTree::from_str(src, options);

    for node in tree.root().walk() {
        let range = node.range();
        assert!(range.end() <= src.len());
        assert!(src.is_char_boundary(range.start()));
        assert!(src.is_char_boundary(range.end()));

        match node.kind() {
            SyntaxKind::Paragraph => {
                let _ = node.plain_text();
                if let Some(inlines) = node.inlines() {
                    for inl in inlines.walk() {
                        let r = inl.range();
                        assert!(r.end() <= src.len());
                        assert!(src.is_char_boundary(r.start()));
                        assert!(src.is_char_boundary(r.end()));
                    }
                }
            }
            SyntaxKind::Heading => {
                let _ = node.heading_anchor();
                if let Some(inlines) = node.inlines() {
                    for inl in inlines.walk() {
                        let r = inl.range();
                        assert!(r.end() <= src.len());
                        assert!(src.is_char_boundary(r.start()));
                        assert!(src.is_char_boundary(r.end()));
                    }
                }
            }
            SyntaxKind::TableRow => {
                let cell_count = node.table_row_info().map_or(0, |i| i.cell_count);
                for ci in 0..cell_count {
                    if let Some(inlines) = node.table_cell_inlines(ci) {
                        let _ = inlines.plain_text(src);
                        for inl in inlines.walk() {
                            let r = inl.range();
                            assert!(r.end() <= src.len());
                            assert!(src.is_char_boundary(r.start()));
                            assert!(src.is_char_boundary(r.end()));
                        }
                    }
                }
            }
            _ => {}
        }
    }
});
