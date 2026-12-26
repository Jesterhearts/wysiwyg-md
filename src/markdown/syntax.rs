use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::Event;
use ratatui::style::Color;
use syntect::easy::ScopeRangeIterator;
use syntect::parsing::ParseState;
use syntect::parsing::Scope;
use syntect::parsing::ScopeStack;
use syntect::parsing::SyntaxReference;
use syntect::parsing::SyntaxSet;

use super::Index;
use super::Style;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);

// Only keep blocks from the last layout. Source offsets can change even
// when the syntax and code are unchanged, so cache colors in code order.
#[derive(Default)]
pub struct SyntaxCache(HashMap<(&'static str, String), Vec<Color>>);

static COLORS: LazyLock<Vec<(Scope, Color)>> = LazyLock::new(|| {
    [
        ("comment", Color::DarkGray),
        ("string", Color::Green),
        ("constant", Color::Yellow),
        ("keyword", Color::Magenta),
        ("storage", Color::Magenta),
        ("entity.name", Color::Cyan),
        ("support", Color::Cyan),
        ("variable.language", Color::Red),
    ]
    .into_iter()
    .map(|(name, color)| (Scope::new(name).expect("valid built-in scope"), color))
    .collect()
});

fn foreground(stack: &ScopeStack) -> Color {
    for &scope in stack.as_slice().iter().rev() {
        for &(prefix, color) in COLORS.iter() {
            if prefix.is_prefix_of(scope) {
                return color;
            }
        }
    }
    Color::Reset
}

pub(super) fn highlight<'a>(
    info: &str,
    body: impl Iterator<Item = (Event<'a>, Range<usize>)>,
    formats: &mut Index,
    previous: &mut SyntaxCache,
    current: &mut SyntaxCache,
) {
    let Some(language) = info.split_whitespace().next() else {
        return;
    };
    let Some(syntax) = SYNTAXES.find_syntax_by_token(language) else {
        return;
    };

    // Markdown can split a line across events and omit quote prefixes or
    // carriage returns. Map each code byte back to its original source byte.
    let mut code = String::new();
    let mut offsets = Vec::new();
    for (event, mut range) in body {
        if let Event::Text(text) = event {
            code.push_str(&text);
            // Spaces synthesized from a partially consumed tab have no offset.
            offsets.extend(text.bytes().map(|_| range.next()));
        }
    }

    let colors = current
        .0
        .entry((&syntax.name, code))
        .or_insert_with_key(|key| {
            previous
                .0
                .remove(key)
                .unwrap_or_else(|| parse(syntax, &key.1))
        });
    for (offset, &color) in offsets.into_iter().zip(colors.iter()) {
        if let Some(offset) = offset
            && color != Color::Reset
        {
            if let Some(last) = formats.spans.last_mut()
                && matches!(last.style, Style::Color(previous) if previous == color)
                && last.range.end == offset
            {
                last.range.end += 1;
                last.furthest_end = last.furthest_end.max(last.range.end);
            } else {
                formats.push(offset..offset + 1, Style::Color(color));
            }
        }
    }
}

fn parse(
    syntax: &SyntaxReference,
    code: &str,
) -> Vec<Color> {
    let mut colors = vec![Color::Reset; code.len()];
    let mut parser = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut start = 0;
    for line in code.split_inclusive('\n') {
        // After a parse failure the remaining scope state is unreliable.
        let Ok(ops) = parser.parse_line(line, &SYNTAXES) else {
            break;
        };
        for (span, op) in ScopeRangeIterator::new(&ops, line) {
            if stack.apply(op).is_err() {
                return colors;
            }
            if span.is_empty() {
                continue;
            }
            colors[start + span.start..start + span.end].fill(foreground(&stack));
        }
        start += line.len();
    }
    colors
}

#[cfg(test)]
mod tests {
    use crate::layout::test_layout as layout;

    #[test]
    fn syntax_colors_follow_edits_to_prefixes_language_and_code() {
        use ratatui::style::Color;

        let mut cache = crate::markdown::SyntaxCache::default();
        for (text, expected) in [
            ("```rs\n// 42\n```", Color::DarkGray),
            ("- ```rs\r\n\t// 42\r\n  ```", Color::DarkGray),
            ("```rs\r\n// 42\r\n```", Color::DarkGray),
            ("> ```rs\n> // 42\n> ```", Color::DarkGray),
            ("```py\n// 42\n```", Color::Yellow),
            ("```py\n#  42\n```", Color::DarkGray),
            ("```xx\n#  42\n```", Color::Reset),
        ] {
            let markdown =
                crate::markdown::parse(text, &mut cache).formats(text, 0..text.len(), 0, None);
            let start = text.find("42").unwrap();
            assert_eq!(markdown.formats[start].foreground, expected, "{text}");
            for (i, _) in text.match_indices('\t') {
                assert_eq!(markdown.formats[i].foreground, Color::Reset);
            }
            for (i, _) in text.match_indices('>') {
                let expected_bar = if i == 0 {
                    Color::Reset
                } else {
                    Color::DarkGray
                };
                assert_eq!(markdown.formats[i].foreground, expected_bar);
            }
        }
    }

    #[test]
    fn quoted_code_preserves_source_offsets_and_multiline_state() {
        use ratatui::style::Color;

        let text = "> ~~~rs\r\n> /*\r\n> 界 */ let x = 1;\r\n> ~~~";
        let cursor = text.find("let").unwrap();
        let page = layout(text, cursor, 9, 12, false);
        assert_eq!(page.rows[2].glyphs[0].text, "\u{2502}");
        assert_eq!(page.rows[2].glyphs[0].foreground, Color::DarkGray);
        assert_eq!(page.rows[2].glyphs[2].foreground, Color::DarkGray);
        let (row, x) = page.caret;
        assert_eq!((row, x), (3, 0));
        assert_eq!(page.rows[row].hit(x), cursor);
        assert_eq!(page.rows[row].glyphs[0].foreground, Color::Magenta);
    }

    #[test]
    fn only_recognized_fences_get_colors_even_while_typing() {
        use ratatui::style::Color;

        let text = "```\n42\n```\n```unknown-lang\n42\n```\n\n    42\n\n~~~py\n42";
        let page = layout(text, text.len(), 32, 15, false);
        let code = text.rfind("42").unwrap();
        for glyph in page.rows.iter().flat_map(|row| &row.glyphs) {
            assert_eq!(
                glyph.foreground,
                if glyph.offset >= code {
                    Color::Yellow
                } else {
                    Color::Reset
                }
            );
        }
    }
}
