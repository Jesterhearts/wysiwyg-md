use crate::ast::Block;
use crate::ast::BlockKind;
use crate::ast::FrontmatterKind;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LineSpan;

/// Parses a leading YAML (`---`) or TOML (`+++`) frontmatter block starting at
/// line 0.
///
/// Returns the frontmatter `Block` and the index of the next line after the
/// closing fence when a valid closed frontmatter block is present.
pub(crate) fn parse_leading_frontmatter(
    source: &str,
    lines: &[LineSpan],
    options: Options,
) -> Option<(Block, usize)> {
    let first = lines.first()?;
    if first.full.start() != 0 {
        return None;
    }
    let open_trimmed = first.content.slice(source).trim_end_matches([' ', '\t']);
    let kind = if options.yaml_frontmatter && open_trimmed == "---" {
        FrontmatterKind::Yaml
    } else if options.toml_frontmatter && open_trimmed == "+++" {
        FrontmatterKind::Toml
    } else {
        return None;
    };

    let second = lines.get(1)?;
    // A blank line immediately after `---` means the opening line is a
    // thematic break rather than YAML frontmatter.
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
    for (idx, line) in lines.iter().enumerate().skip(1) {
        let trimmed = line.content.slice(source).trim_end_matches([' ', '\t']);
        let is_close = match kind {
            FrontmatterKind::Yaml => trimmed == "---" || trimmed == "...",
            FrontmatterKind::Toml => trimmed == "+++",
        };
        if is_close {
            let block = Block {
                range: TextRange::new(0, line.content.end()),
                kind: BlockKind::Frontmatter {
                    kind,
                    open_fence: first.content,
                    body: TextRange::new(body_start, line.full.start()),
                    close_fence: line.content,
                },
            };
            return Some((block, idx + 1));
        }
    }
    None
}
