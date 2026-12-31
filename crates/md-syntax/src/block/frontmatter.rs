use std::sync::Arc;

use crate::ast::FrontmatterKind;
use crate::ast::FrontmatterSpan;
use crate::doc_tree::green::ContentFlags;
use crate::doc_tree::green::GreenFrontmatter;
use crate::doc_tree::green::GreenKind;
use crate::doc_tree::green::GreenNode;
use crate::doc_tree::green::NodeId;
use crate::doc_tree::green::ParsedSlot;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LineSpan;

/// Parses leading YAML (`---`) or TOML (`+++`) frontmatter directly from
/// `source` without splitting the rest of the document into lines.
///
/// Returns `None` if line 0 is not an enabled frontmatter opener, if line 1 is
/// blank for YAML frontmatter, or if no closing fence appears before end of
/// input.
pub fn leading_frontmatter(
    source: &str,
    options: Options,
) -> Option<FrontmatterSpan> {
    if !options.yaml_frontmatter && !options.toml_frontmatter {
        return None;
    }
    let first = next_line_span(source, 0)?;
    let kind = frontmatter_opener_kind(first.content.slice(source), options)?;
    let second = next_line_span(source, first.full.end())?;
    if kind == FrontmatterKind::Yaml
        && second
            .content
            .slice(source)
            .trim_end_matches([' ', '\t'])
            .is_empty()
    {
        return None;
    }
    let body_start = second.full.start();
    let mut cur = second;
    loop {
        if is_frontmatter_close_line(cur.content.slice(source), kind) {
            return Some(FrontmatterSpan {
                kind,
                range: TextRange::new(0, cur.content.end()),
                full_range: TextRange::new(0, cur.full.end()),
                open_fence: first.content,
                body: TextRange::new(body_start, cur.full.start()),
                close_fence: cur.content,
            });
        }
        cur = next_line_span(source, cur.full.end())?;
    }
}

/// Returns the byte offset where document body content starts after any
/// leading YAML (`---`) or TOML (`+++`) frontmatter, or `0` when none is
/// present.
pub fn frontmatter_end(
    source: &str,
    options: Options,
) -> usize {
    leading_frontmatter(source, options).map_or(0, |fm| fm.full_range.end())
}

fn frontmatter_opener_kind(
    line_content: &str,
    options: Options,
) -> Option<FrontmatterKind> {
    let trimmed = line_content.trim_end_matches([' ', '\t']);
    if options.yaml_frontmatter && trimmed == "---" {
        Some(FrontmatterKind::Yaml)
    } else if options.toml_frontmatter && trimmed == "+++" {
        Some(FrontmatterKind::Toml)
    } else {
        None
    }
}

fn next_line_span(
    source: &str,
    start: usize,
) -> Option<LineSpan> {
    let bytes = source.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    let (content_end, full_end) = match bytes[start..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
    {
        Some(rel) => {
            let pos = start + rel;
            if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                (pos, pos + 2)
            } else {
                (pos, pos + 1)
            }
        }
        None => (bytes.len(), bytes.len()),
    };
    Some(LineSpan {
        full: TextRange::new(start, full_end),
        content: TextRange::new(start, content_end),
    })
}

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

/// Result of inspecting line 0 for leading YAML (`---`) or TOML (`+++`)
/// frontmatter.
pub(crate) enum FrontmatterMatch {
    /// A complete closed frontmatter block covering lines `0..next_line`.
    Closed { slot: ParsedSlot, next_line: usize },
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
    let kind = match frontmatter_opener_kind(first.content.slice(source), options) {
        Some(k) => k,
        None => return FrontmatterMatch::None,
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
            let slot = ParsedSlot {
                start: 0,
                node: Arc::new(GreenNode {
                    id: NodeId::fresh(),
                    byte_len: line.content.end(),
                    flags: ContentFlags::FRONTMATTER,
                    kind: GreenKind::Frontmatter(Box::new(GreenFrontmatter {
                        kind,
                        open_fence: first.content,
                        body: TextRange::new(body_start, line.full.start()),
                        close_fence: line.content,
                        full_range: TextRange::new(0, line.full.end()),
                    })),
                }),
            };
            return FrontmatterMatch::Closed {
                slot,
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
