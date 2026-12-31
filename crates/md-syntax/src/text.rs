use std::borrow::Cow;

use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;
use icu_properties::props::GeneralCategoryGroup;
use unicase::UniCase;

use crate::ast::CodeBlockKind;
use crate::ast::CodeLines;
use crate::ast::HtmlLine;
use crate::ast::TextLine;
use crate::span::TextRange;

/// Byte offsets for a single source line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSpan {
    /// Full line range including trailing `\n`, `\r\n`, or `\r` if present.
    pub full: TextRange,
    /// Line range excluding the trailing line ending.
    pub content: TextRange,
}

/// Splits `source` into line spans preserving exact byte offsets.
///
/// Recognizes `\n`, `\r\n`, and standalone `\r` line endings per CommonMark
/// 2.1.
pub fn split_lines(source: &str) -> Vec<LineSpan> {
    let mut out = Vec::new();
    let bytes = source.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let end_rel = bytes[start..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r');
        let (content_end, full_end) = match end_rel {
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
        out.push(LineSpan {
            full: TextRange::new(start, full_end),
            content: TextRange::new(start, content_end),
        });
        start = full_end;
    }
    out
}

/// Advances a column counter across `text` using CommonMark 4-column tab stops.
///
/// Counts Unicode scalar values rather than UTF-8 bytes per CommonMark 2.1 and
/// 2.2, and resets the column counter to 0 at `\n` or `\r` line endings.
pub fn advance_columns(
    start_col: usize,
    text: &str,
) -> usize {
    let mut col = start_col;
    for ch in text.chars() {
        match ch {
            '\n' | '\r' => col = 0,
            '\t' => col = (col / 4 + 1) * 4,
            _ => col += 1,
        }
    }
    col
}

/// Consumes up to `max_cols` columns of leading spaces and tabs from `line`
/// starting at `start_col`.
///
/// Returns `(bytes_consumed, cols_consumed, partial_tab_spaces)` where
/// `partial_tab_spaces` is the number of remaining virtual spaces when a tab
/// spans past `max_cols`.
pub fn consume_indent(
    line: &str,
    start_col: usize,
    max_cols: usize,
) -> (usize, usize, usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col_mod = start_col % 4;
    let mut consumed = 0;
    while i < bytes.len() && consumed < max_cols {
        match bytes[i] {
            b' ' => {
                i += 1;
                col_mod = (col_mod + 1) & 3;
                consumed += 1;
            }
            b'\t' => {
                let tab_width = 4 - col_mod;
                let remaining_budget = max_cols - consumed;
                if tab_width <= remaining_budget {
                    i += 1;
                    col_mod = 0;
                    consumed += tab_width;
                } else {
                    // Partially consume the tab: advance past the tab byte and
                    // report the remaining spaces that belong to inner content.
                    let remaining = tab_width - remaining_budget;
                    return (i + 1, max_cols, remaining);
                }
            }
            _ => break,
        }
    }
    (i, consumed, 0)
}

/// CommonMark-normalized link reference label key.
///
/// Leading and trailing spaces, tabs, and line endings are stripped and
/// internal runs are collapsed to single ASCII spaces on construction.
/// Equality, ordering, and hashing use full Unicode default case folding.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelKey(UniCase<String>);

impl LabelKey {
    /// Constructs a normalized label key from raw label text.
    pub fn new(raw: &str) -> Self {
        let mut collapsed = String::with_capacity(raw.len());
        let mut in_ws = true;
        for ch in raw.chars() {
            if is_label_whitespace(ch) {
                if !in_ws {
                    collapsed.push(' ');
                    in_ws = true;
                }
            } else {
                in_ws = false;
                collapsed.push(if ch == '\0' { '\u{FFFD}' } else { ch });
            }
        }
        if collapsed.ends_with(' ') {
            collapsed.pop();
        }
        Self(UniCase::unicode(collapsed))
    }

    /// Returns the whitespace-collapsed source text underlying this key.
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }

    /// Returns true if the normalized label contains no characters.
    pub fn is_empty(&self) -> bool {
        self.0.as_ref().is_empty()
    }
}

/// Normalizes a CommonMark link reference label into a case-folded lookup key.
pub fn normalize_label(raw: &str) -> LabelKey {
    LabelKey::new(raw)
}

fn is_label_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

/// Returns true if `ch` is Unicode whitespace as defined by CommonMark 0.31.2
/// (general category `Zs`, or tab, line feed, form feed, carriage return).
pub fn is_unicode_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C')
        || CodePointMapData::<GeneralCategory>::new().get(ch) == GeneralCategory::SpaceSeparator
}

/// Returns true if `ch` is Unicode punctuation as defined by CommonMark 0.31.2
/// (ASCII punctuation, or Unicode general category `P` or `S`).
pub fn is_unicode_punctuation(ch: char) -> bool {
    if ch.is_ascii_punctuation() {
        return true;
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(ch);
    GeneralCategoryGroup::Punctuation.contains(category)
        || GeneralCategoryGroup::Symbol.contains(category)
}

/// Returns true if `ch` is a Unicode combining mark (general category `Mn`,
/// `Mc`, or `Me`).
pub fn is_unicode_mark(ch: char) -> bool {
    !ch.is_ascii()
        && GeneralCategoryGroup::Mark.contains(CodePointMapData::<GeneralCategory>::new().get(ch))
}

/// Parses a CommonMark HTML character reference at the start of `input`.
///
/// Returns `(decoded_string, consumed_bytes)` when `input` starts with a valid
/// semicolon-terminated numeric (`&#123;`, `&#x1f;`) or HTML5 named (`&amp;`)
/// reference.
pub fn decode_entity(input: &str) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'&') {
        return None;
    }
    // Longest HTML5 entity name is 31 chars
    // (`&CounterClockwiseContourIntegral;`).
    let semi = bytes[1..bytes.len().min(34)]
        .iter()
        .position(|&b| b == b';')?
        + 1;
    let body = &input[1..semi];
    if let Some(num) = body.strip_prefix('#') {
        let code_point = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            if num.is_empty() || num.len() > 7 || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            num.parse::<u32>().ok()?
        };
        let ch = if code_point == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(code_point).unwrap_or('\u{FFFD}')
        };
        return Some((ch.to_string(), semi + 1));
    }
    decode_named_entity(input)
}

/// Parses a semicolon-terminated HTML5 named character reference (`&amp;`) at
/// the start of `input`, rejecting invalid names even if they begin with a
/// legacy semicolon-less entity prefix.
pub(crate) fn decode_named_entity(input: &str) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'&') {
        return None;
    }
    // Longest HTML5 entity name is 31 chars
    // (`&CounterClockwiseContourIntegral;`).
    let semi = bytes[1..bytes.len().min(34)]
        .iter()
        .position(|&b| b == b';')?
        + 1;
    let body = &input[1..semi];
    if body.len() < 2
        || !body.as_bytes()[0].is_ascii_alphabetic()
        || !body.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let raw = &input[..=semi];
    let decoded = html_escape::decode_html_entities(raw);
    if decoded.as_ref() == raw {
        return None;
    }
    Some((decoded.into_owned(), semi + 1))
}

/// Unescapes backslash-escaped ASCII punctuation and decodes HTML character
/// references in `input`.
///
/// Used for fenced code info strings, link destinations, and link titles.
pub fn unescape_and_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(&next) = bytes.get(i + 1)
            && next.is_ascii_punctuation()
        {
            out.push(next as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'&'
            && let Some((decoded, len)) = decode_entity(&input[i..])
        {
            out.push_str(&decoded);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(if ch == '\0' { '\u{FFFD}' } else { ch });
        i += ch.len_utf8();
    }
    out
}

/// Replaces U+0000 NUL characters with U+FFFD per CommonMark 2.3.
pub fn replace_nul(input: &str) -> String {
    if input.as_bytes().contains(&0) {
        input.replace('\0', "\u{FFFD}")
    } else {
        input.to_owned()
    }
}

/// Removes GFM Section 4.10 table-cell pipe escapes (`\|` -> `|`).
pub fn unescape_table_pipes(raw: &str) -> Cow<'_, str> {
    if !raw.contains("\\|") {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'|') {
            out.push_str(&raw[seg_start..i]);
            seg_start = i + 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    out.push_str(&raw[seg_start..]);
    Cow::Owned(out)
}

/// Computes a GitHub-style heading anchor slug from plain heading text.
pub fn heading_anchor_from_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|&c| c.is_alphanumeric() || is_unicode_mark(c) || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Extracts `range` intersected with container-stripped `lines`, joining
/// overlapping lines with `\n` and re-inserting `synthesized_spaces` from
/// partially consumed tabs so enclosing blockquote/list prefixes are never
/// included in multiline inline slices.
pub fn slice_in_lines(
    source: &str,
    lines: &[TextLine],
    range: TextRange,
) -> String {
    let mut out = String::new();
    let mut first = true;
    let start_idx = lines.partition_point(|line| line.range.end() < range.start());
    for line in &lines[start_idx..] {
        if line.range.start() > range.end() {
            break;
        }
        let start = line.range.start().max(range.start());
        let end = line.range.end().min(range.end());
        if !first {
            out.push('\n');
            if start == line.range.start() {
                for _ in 0..line.synthesized_spaces {
                    out.push(' ');
                }
            }
        }
        first = false;
        out.push_str(&source[start..end]);
    }
    if first {
        range.slice(source).to_owned()
    } else {
        out
    }
}

/// Extracts normalized LF code-block content from `lines`, preserving
/// `synthesized_spaces` from partially consumed tabs and trimming trailing
/// blank lines on indented code blocks per CommonMark ASCII whitespace rules.
pub fn code_block_content(
    source: &str,
    kind: &CodeBlockKind,
    lines: &CodeLines,
) -> String {
    let mut content = String::new();
    for line in lines {
        for _ in 0..line.synthesized_spaces {
            content.push(' ');
        }
        let stripped = strip_single_newline(line.range.slice(source));
        content.push_str(stripped);
        content.push('\n');
    }
    if matches!(kind, CodeBlockKind::Indented) {
        while content.ends_with("\n\n") {
            content.pop();
        }
        if content
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            content.clear();
        }
    }
    content
}

/// Extracts normalized LF HTML-block content from `lines`, preserving leading
/// indentation, `synthesized_spaces`, and any trailing blank lines inside the
/// HTML block.
pub fn html_block_content(
    source: &str,
    lines: &[HtmlLine],
) -> String {
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            content.push('\n');
        }
        for _ in 0..line.synthesized_spaces {
            content.push(' ');
        }
        content.push_str(strip_single_newline(line.range.slice(source)));
    }
    if content.contains('\r') {
        content.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        content
    }
}

fn strip_single_newline(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .or_else(|| raw.strip_suffix('\r'))
        .unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::advance_columns;
    use super::consume_indent;
    use super::decode_entity;
    use super::is_unicode_punctuation;
    use super::is_unicode_whitespace;
    use super::normalize_label;
    use super::split_lines;
    use super::unescape_and_decode;
    use super::unescape_table_pipes;
    use crate::span::TextRange;

    #[test]
    fn splits_lf_crlf_cr_and_final_line_without_newline() {
        let lines = split_lines("a\rb\r\nc\nd");
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].full, TextRange::new(0, 2));
        assert_eq!(lines[0].content, TextRange::new(0, 1));
        assert_eq!(lines[1].full, TextRange::new(2, 5));
        assert_eq!(lines[1].content, TextRange::new(2, 3));
        assert_eq!(lines[2].full, TextRange::new(5, 7));
        assert_eq!(lines[2].content, TextRange::new(5, 6));
        assert_eq!(lines[3].full, TextRange::new(7, 8));
        assert_eq!(lines[3].content, TextRange::new(7, 8));
    }

    #[test]
    fn indent_and_tab_stops_match_commonmark() {
        assert_eq!(advance_columns(0, "\t"), 4);
        assert_eq!(advance_columns(1, "\t"), 4);
        assert_eq!(advance_columns(3, "\t"), 4);
        assert_eq!(advance_columns(4, "\t"), 8);
        assert_eq!(advance_columns(0, "\u{00E9}\u{00E9}\t"), 4);
        assert_eq!(advance_columns(0, "abc\n\t"), 4);
        assert_eq!(advance_columns(0, "abc\r\n\t"), 4);
        assert_eq!(advance_columns(2, "ab\rc\t"), 4);

        // Consuming 2 columns from a tab at col 0 leaves 2 virtual spaces.
        assert_eq!(consume_indent("\tfoo", 0, 2), (1, 2, 2));
        assert_eq!(consume_indent("  \tfoo", 0, 4), (3, 4, 0));
        assert_eq!(consume_indent("  a", 1, usize::MAX), (2, 2, 0));
    }

    #[test]
    fn normalizes_labels_with_whitespace_and_case_folding() {
        assert_eq!(
            normalize_label("  Foo\n\t\r Bar  "),
            normalize_label("foo bar")
        );
        assert_eq!(normalize_label("Ma\u{00DF}"), normalize_label("MASS"));
        assert_eq!(normalize_label("\u{16EA0}"), normalize_label("\u{16EBB}"));
        assert_ne!(normalize_label("\u{0131}"), normalize_label("i"));
        assert_ne!(normalize_label("a\x0Cb"), normalize_label("a b"));
    }

    #[test]
    fn decodes_valid_entities_and_rejects_invalid_ones() {
        assert_eq!(decode_entity("&amp;rest"), Some(("&".into(), 5)));
        assert_eq!(decode_entity("&#65;"), Some(("A".into(), 5)));
        assert_eq!(decode_entity("&#x1F600;"), Some(("\u{1F600}".into(), 9)));
        assert_eq!(decode_entity("&#0;"), Some(("\u{FFFD}".into(), 4)));
        assert_eq!(decode_entity("&#xD800;"), Some(("\u{FFFD}".into(), 8)));
        assert_eq!(decode_entity("&notanentity;"), None);
        assert_eq!(decode_entity("&amp"), None);
        assert_eq!(decode_entity("&#12345678;"), None);
        assert_eq!(decode_entity("&#x1234567;"), None);
    }

    #[test]
    fn unescape_and_decode_handles_escapes_and_entities() {
        assert_eq!(
            unescape_and_decode(r"foo\*bar &copy; \a"),
            "foo*bar \u{00A9} \\a"
        );
        assert_eq!(unescape_table_pipes(r"a\|b\\|c\*d"), r"a|b\|c\*d");
        assert!(matches!(unescape_table_pipes("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn unicode_whitespace_and_punctuation_classes() {
        assert!(is_unicode_whitespace(' '));
        assert!(is_unicode_whitespace('\x0C'));
        assert!(is_unicode_whitespace('\u{00A0}'));
        assert!(!is_unicode_whitespace('a'));

        assert!(is_unicode_punctuation('!'));
        assert!(is_unicode_punctuation('\u{2014}'));
        assert!(is_unicode_punctuation('$'));
        assert!(is_unicode_punctuation('\u{1F923}'));
        assert!(!is_unicode_punctuation('a'));
    }
}
