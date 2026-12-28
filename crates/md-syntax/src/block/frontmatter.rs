use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::FrontmatterKind;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LineSpan;

/// Metadata for an unclosed YAML (`---`) or TOML (`+++`) frontmatter opener at
/// line 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnclosedFrontmatter {
    pub kind: FrontmatterKind,
    /// End byte offset (inclusive of line ending) of line 1 (or line 0 when
    /// the document has only one line).
    pub watch_end: usize,
    /// True iff line 1 exists and ends with `'\n'`, so edits starting at
    /// `watch_end` begin cleanly on line 2 without affecting line 0 or line 1.
    pub watch_end_lf_terminated: bool,
}

impl UnclosedFrontmatter {
    /// Returns true if an edit starting at `offset` may modify line 0, line 1,
    /// or join with a trailing `'\r'` on line 1.
    pub(crate) fn touches_watch_range(
        self,
        offset: usize,
    ) -> bool {
        if self.watch_end_lf_terminated {
            offset < self.watch_end
        } else {
            offset <= self.watch_end
        }
    }
}

/// Result of inspecting line 0 for leading YAML (`---`) or TOML (`+++`)
/// frontmatter.
pub(crate) enum FrontmatterMatch {
    /// A complete closed frontmatter block covering lines `0..next_line`.
    Closed { block: Box<Block>, next_line: usize },
    /// Line 0 is a valid YAML or TOML opening fence (not followed immediately
    /// by a blank line in YAML) with no closing fence before the end of the
    /// inspected slice.
    UnclosedOpener(UnclosedFrontmatter),
    /// Line 0 is `---` with YAML frontmatter enabled, rejected only because
    /// line 1 is blank. The boundary between line 0 and line 1 is not
    /// independent of line 1: deleting or populating line 1 can turn line 0
    /// into a YAML frontmatter opener.
    RejectedByBlankSecondLine,
    /// Line 0 cannot start a frontmatter block.
    None,
}

/// Returns true iff `content` (a line without its line ending) is a valid
/// closing fence for `kind`.
pub(crate) fn is_frontmatter_close_line(
    content: &str,
    kind: FrontmatterKind,
) -> bool {
    let trimmed = content.trim_end_matches([' ', '\t']);
    match kind {
        FrontmatterKind::Yaml => trimmed == "---" || trimmed == "...",
        FrontmatterKind::Toml => trimmed == "+++",
    }
}

/// Parses a leading YAML (`---`) or TOML (`+++`) frontmatter block starting at
/// line 0.
pub(crate) fn parse_leading_frontmatter(
    source: &str,
    lines: &[LineSpan],
    options: Options,
) -> FrontmatterMatch {
    let Some(first) = lines.first() else {
        return FrontmatterMatch::None;
    };
    if first.full.start() != 0 {
        return FrontmatterMatch::None;
    }
    let open_trimmed = first.content.slice(source).trim_end_matches([' ', '\t']);
    let kind = if options.yaml_frontmatter && open_trimmed == "---" {
        FrontmatterKind::Yaml
    } else if options.toml_frontmatter && open_trimmed == "+++" {
        FrontmatterKind::Toml
    } else {
        return FrontmatterMatch::None;
    };

    let Some(second) = lines.get(1) else {
        return FrontmatterMatch::UnclosedOpener(UnclosedFrontmatter {
            kind,
            watch_end: first.full.end(),
            watch_end_lf_terminated: false,
        });
    };
    // A blank line immediately after `---` means the opening line is a
    // thematic break rather than YAML frontmatter.
    if kind == FrontmatterKind::Yaml
        && second
            .content
            .slice(source)
            .trim_end_matches([' ', '\t'])
            .is_empty()
    {
        return FrontmatterMatch::RejectedByBlankSecondLine;
    }

    let body_start = second.full.start();
    for (idx, line) in lines.iter().enumerate().skip(1) {
        if is_frontmatter_close_line(line.content.slice(source), kind) {
            let block = Block {
                range: TextRange::new(0, line.content.end()),
                kind: BlockKind::Frontmatter {
                    kind,
                    open_fence: first.content,
                    body: TextRange::new(body_start, line.full.start()),
                    close_fence: line.content,
                    full_range: TextRange::new(0, line.full.end()),
                },
            };
            return FrontmatterMatch::Closed {
                block: Box::new(block),
                next_line: idx + 1,
            };
        }
    }
    let watch_end_lf_terminated = second.full.end() > second.content.end()
        && source.as_bytes()[second.full.end() - 1] == b'\n';
    FrontmatterMatch::UnclosedOpener(UnclosedFrontmatter {
        kind,
        watch_end: second.full.end(),
        watch_end_lf_terminated,
    })
}
