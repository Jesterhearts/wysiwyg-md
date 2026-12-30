use std::sync::Arc;

use crate::ast::HeadingAttributes;
use crate::ast::HeadingLevel;
use crate::ast::HtmlBlockKind;
use crate::ast::LinkDef;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::LabelKey;
use crate::text::replace_nul;
use crate::text::unescape_and_decode;

/// One line accumulated inside an open paragraph before finalization, retaining
/// its container-relative leading indentation and raw post-container start for
/// CommonMark 4.7 link reference definitions.
#[derive(Clone, Copy)]
pub(crate) struct ParagraphLine {
    pub range: TextRange,
    pub after_container: usize,
    pub virtual_spaces: usize,
    pub full_end: usize,
    pub indent: usize,
    /// Whether this line lazily continued a paragraph without matching all
    /// enclosing container prefixes.
    pub lazy: bool,
}

pub(crate) struct AtxHeading {
    pub level: HeadingLevel,
    pub marker: TextRange,
    pub content: TextRange,
    pub closing_marker: Option<TextRange>,
    pub attributes: Option<HeadingAttributes>,
    pub end: usize,
}

pub(crate) struct FenceOpen {
    pub fence_char: u8,
    pub fence_len: usize,
    pub indent_cols: usize,
    pub info: String,
    pub info_range: Option<TextRange>,
    pub language: Option<String>,
}

/// Parses an ATX heading after optional 0..=3 column indentation has been
/// skipped (`rest` starts at `base`).
pub(crate) fn parse_atx_heading(
    rest: &str,
    base: usize,
    options: Options,
) -> Option<AtxHeading> {
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    if let Some(&after) = bytes.get(hashes)
        && !matches!(after, b' ' | b'\t')
    {
        return None;
    }
    let level = HeadingLevel::from_u8(hashes as u8)?;
    let marker = TextRange::new(base, base + hashes);
    let end = base + rest.len();

    let mut content_start = hashes;
    while content_start < bytes.len() && matches!(bytes[content_start], b' ' | b'\t') {
        content_start += 1;
    }
    let mut content_end = bytes.len();
    while content_end > content_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
        content_end -= 1;
    }

    let mut attributes = None;
    if options.heading_attributes
        && let Some((attr, new_end)) =
            parse_trailing_heading_attrs(rest, base, content_start, content_end)
    {
        attributes = Some(attr);
        content_end = new_end;
        while content_end > content_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
            content_end -= 1;
        }
    }

    let mut closing_marker = None;
    let hash_end = content_end;
    let mut hash_start = hash_end;
    while hash_start > content_start && bytes[hash_start - 1] == b'#' {
        hash_start -= 1;
    }
    if hash_start < hash_end {
        let preceded_by_ws =
            hash_start == content_start || matches!(bytes[hash_start - 1], b' ' | b'\t');
        if preceded_by_ws {
            closing_marker = Some(TextRange::new(base + hash_start, base + hash_end));
            content_end = hash_start;
            while content_end > content_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
                content_end -= 1;
            }
        }
    }

    // Also accept heading attributes placed immediately before closing `#`
    // markers (e.g. `## Title {#id} ##`).
    if options.heading_attributes
        && attributes.is_none()
        && let Some((attr, new_end)) =
            parse_trailing_heading_attrs(rest, base, content_start, content_end)
    {
        attributes = Some(attr);
        content_end = new_end;
        while content_end > content_start && matches!(bytes[content_end - 1], b' ' | b'\t') {
            content_end -= 1;
        }
    }

    let content = if content_start < content_end {
        TextRange::new(base + content_start, base + content_end)
    } else {
        TextRange::empty(base + content_start)
    };

    Some(AtxHeading {
        level,
        marker,
        content,
        closing_marker,
        attributes,
        end,
    })
}

pub(crate) fn parse_trailing_heading_attrs(
    rest: &str,
    base: usize,
    content_start: usize,
    content_end: usize,
) -> Option<(HeadingAttributes, usize)> {
    let bytes = rest.as_bytes();
    if content_end <= content_start
        || bytes[content_end - 1] != b'}'
        || is_escaped(bytes, content_end - 1)
    {
        return None;
    }
    // Single O(N) quote-aware backward scan to locate the matching `{` so
    // malformed headings with many `{` tokens never trigger quadratic
    // rescanning.
    let open_idx = find_heading_attr_open(bytes, content_start, content_end - 1)?;
    if open_idx > content_start && !matches!(bytes[open_idx - 1], b' ' | b'\t') {
        return None;
    }
    let inner = &rest[open_idx + 1..content_end - 1];
    let parsed = parse_attr_body(inner, TextRange::new(base + open_idx, base + content_end))?;
    Some((parsed, open_idx))
}

/// Scans backwards from a closing `}` at `close_idx` to find the single
/// candidate opening `{` outside quoted attribute values (`="..."` / `='...'`).
fn find_heading_attr_open(
    bytes: &[u8],
    content_start: usize,
    close_idx: usize,
) -> Option<usize> {
    let mut i = close_idx;
    while i > content_start {
        i -= 1;
        let b = bytes[i];
        if (b == b'"' || b == b'\'')
            && !is_escaped(bytes, i)
            && matches!(bytes[i + 1], b' ' | b'\t' | b'}')
        {
            let quote = b;
            let mut j = i;
            let mut found_open = false;
            while j > content_start {
                j -= 1;
                if bytes[j] == quote && !is_escaped(bytes, j) {
                    if j > content_start && bytes[j - 1] == b'=' {
                        i = j - 1;
                        found_open = true;
                    }
                    break;
                }
            }
            if !found_open {
                return None;
            }
            continue;
        }
        if b == b'{' && !is_escaped(bytes, i) {
            return Some(i);
        }
        if b == b'}' && !is_escaped(bytes, i) {
            return None;
        }
    }
    None
}

fn parse_attr_body(
    inner: &str,
    range: TextRange,
) -> Option<HeadingAttributes> {
    let mut id = None;
    let mut classes = Vec::new();
    let mut attrs = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut any = false;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        any = true;
        if bytes[i] == b'#' {
            i += 1;
            let start = i;
            while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'{' | b'}') {
                i += 1;
            }
            if i == start {
                return None;
            }
            id = Some(replace_nul(&inner[start..i]));
        } else if bytes[i] == b'.' {
            i += 1;
            let start = i;
            while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'{' | b'}') {
                i += 1;
            }
            if i == start {
                return None;
            }
            classes.push(replace_nul(&inner[start..i]));
        } else {
            let key_start = i;
            while i < bytes.len()
                && !matches!(bytes[i], b' ' | b'\t' | b'=' | b'{' | b'}' | b'"' | b'\'')
            {
                i += 1;
            }
            if i == key_start {
                return None;
            }
            let key = replace_nul(&inner[key_start..i]);
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let quote = bytes[i];
                    i += 1;
                    let mut unescaped = String::new();
                    let mut closed = false;
                    while i < bytes.len() {
                        if bytes[i] == b'\\'
                            && let Some(&next) = bytes.get(i + 1)
                            && (next == quote || next == b'\\')
                        {
                            unescaped.push(next as char);
                            i += 2;
                            continue;
                        }
                        if bytes[i] == quote {
                            i += 1;
                            closed = true;
                            break;
                        }
                        let ch = inner[i..].chars().next()?;
                        unescaped.push(if ch == '\0' { '\u{FFFD}' } else { ch });
                        i += ch.len_utf8();
                    }
                    if !closed {
                        return None;
                    }
                    // Require whitespace or end-of-block after a closing quote.
                    if let Some(&after) = bytes.get(i)
                        && !matches!(after, b' ' | b'\t')
                    {
                        return None;
                    }
                    unescaped
                } else {
                    let val_start = i;
                    while i < bytes.len()
                        && !matches!(bytes[i], b' ' | b'\t' | b'{' | b'}' | b'"' | b'\'')
                    {
                        i += 1;
                    }
                    if i == val_start {
                        return None;
                    }
                    replace_nul(&inner[val_start..i])
                };
                attrs.push((key, Some(val)));
            } else {
                // Reject unquoted `{`, `}`, `"`, or `'` attached to a bare key.
                if let Some(&after) = bytes.get(i)
                    && !matches!(after, b' ' | b'\t')
                {
                    return None;
                }
                attrs.push((key, None));
            }
        }
    }
    if !any {
        return None;
    }
    Some(HeadingAttributes {
        range,
        id,
        classes,
        attrs,
    })
}

fn is_escaped(
    bytes: &[u8],
    pos: usize,
) -> bool {
    let mut bs = 0;
    let mut i = pos;
    while i > 0 && bytes[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs % 2 == 1
}

/// Parses a Setext heading underline (`===` or `---`) after 0..=3 column
/// indent.
pub(crate) fn parse_setext_underline(
    rest: &str,
    base: usize,
) -> Option<(HeadingLevel, TextRange)> {
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if first != b'=' && first != b'-' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == first).count();
    if !bytes[count..].iter().all(|&b| matches!(b, b' ' | b'\t')) {
        return None;
    }
    let level = if first == b'=' {
        HeadingLevel::H1
    } else {
        HeadingLevel::H2
    };
    Some((level, TextRange::new(base, base + count)))
}

/// Parses a thematic break (`---`, `***`, `___`) after 0..=3 column indent.
pub(crate) fn parse_thematic_break(
    rest: &str,
    base: usize,
) -> Option<TextRange> {
    let bytes = rest.as_bytes();
    let marker = *bytes.first()?;
    if !matches!(marker, b'-' | b'*' | b'_') {
        return None;
    }
    let mut count = 0usize;
    let mut last_marker = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == marker {
            count += 1;
            last_marker = idx + 1;
        } else if !matches!(b, b' ' | b'\t') {
            return None;
        }
    }
    if count >= 3 {
        Some(TextRange::new(base, base + last_marker))
    } else {
        None
    }
}

/// Parses a fenced code block opening fence (```` ``` ```` or `~~~`) after
/// 0..=3 column indent.
pub(crate) fn parse_code_fence_open(
    rest: &str,
    base: usize,
    indent_cols: usize,
) -> Option<FenceOpen> {
    let bytes = rest.as_bytes();
    let fence_char = *bytes.first()?;
    if fence_char != b'`' && fence_char != b'~' {
        return None;
    }
    let fence_len = bytes.iter().take_while(|&&b| b == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let after = &rest[fence_len..];
    // Backtick code fences cannot contain backticks in the info string.
    if fence_char == b'`' && after.as_bytes().contains(&b'`') {
        return None;
    }
    let trimmed_start = after.len() - after.trim_start_matches([' ', '\t']).len();
    let trimmed = after[trimmed_start..].trim_end_matches([' ', '\t']);
    let (info, info_range, language) = if trimmed.is_empty() {
        (String::new(), None, None)
    } else {
        let info_start = base + fence_len + trimmed_start;
        let info_end = info_start + trimmed.len();
        let unescaped = unescape_and_decode(trimmed);
        let lang = unescaped.split_whitespace().next().map(str::to_owned);
        (unescaped, Some(TextRange::new(info_start, info_end)), lang)
    };
    Some(FenceOpen {
        fence_char,
        fence_len,
        indent_cols,
        info,
        info_range,
        language,
    })
}

/// Matches a closing code fence for an open fenced code block after 0..=3
/// column indent.
pub(crate) fn parse_code_fence_close(
    rest: &str,
    base: usize,
    fence_char: u8,
    min_len: usize,
) -> Option<TextRange> {
    let bytes = rest.as_bytes();
    let count = bytes.iter().take_while(|&&b| b == fence_char).count();
    if count < min_len {
        return None;
    }
    if !bytes[count..].iter().all(|&b| matches!(b, b' ' | b'\t')) {
        return None;
    }
    Some(TextRange::new(base, base + rest.len()))
}

const TYPE_6_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// Detects whether `rest` (after 0..=3 column indent) starts a CommonMark HTML
/// block (types 1 through 7).
pub(crate) fn detect_html_block_start(
    rest: &str,
    interrupting_paragraph: bool,
) -> Option<HtmlBlockKind> {
    let bytes = rest.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    if bytes.starts_with(b"<!--") {
        return Some(HtmlBlockKind::Comment);
    }
    if bytes.starts_with(b"<?") {
        return Some(HtmlBlockKind::ProcessingInstruction);
    }
    if bytes.starts_with(b"<![CDATA[") {
        return Some(HtmlBlockKind::Cdata);
    }
    if bytes.len() >= 3 && bytes[1] == b'!' && bytes[2].is_ascii_alphabetic() {
        return Some(HtmlBlockKind::Declaration);
    }

    // Type 1: `<pre`, `<script`, `<style`, `<textarea` followed by whitespace,
    // `>`, or end of line.
    if let Some(after_lt) = rest.strip_prefix('<') {
        let name_len = after_lt
            .bytes()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
        let name = &after_lt[..name_len];
        let boundary = after_lt
            .as_bytes()
            .get(name_len)
            .is_none_or(|&b| matches!(b, b' ' | b'\t' | b'>'));
        if boundary
            && (name.eq_ignore_ascii_case("pre")
                || name.eq_ignore_ascii_case("script")
                || name.eq_ignore_ascii_case("style")
                || name.eq_ignore_ascii_case("textarea"))
        {
            return Some(HtmlBlockKind::RawTag);
        }
    }

    // Type 6: `<` or `</` followed by a standard block tag name and a boundary.
    let tag_start = if bytes.get(1) == Some(&b'/') { 2 } else { 1 };
    let after_prefix = &rest[tag_start..];
    let name_len = after_prefix
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if name_len > 0 {
        let lower = after_prefix[..name_len].to_ascii_lowercase();
        let tail = &after_prefix[name_len..];
        let valid_boundary =
            tail.is_empty() || tail.starts_with([' ', '\t', '>']) || tail.starts_with("/>");
        if valid_boundary && TYPE_6_TAGS.binary_search(&lower.as_str()).is_ok() {
            return Some(HtmlBlockKind::BlockTag);
        }
    }

    // Type 7 cannot interrupt a paragraph.
    if !interrupting_paragraph && is_complete_html_tag_line(rest) {
        return Some(HtmlBlockKind::CompleteTag);
    }
    None
}

/// Returns true if `line` terminates an open HTML block of `kind` (types
/// 1..=5).
pub(crate) fn html_block_ends_on_line(
    kind: HtmlBlockKind,
    line: &str,
) -> bool {
    match kind {
        HtmlBlockKind::RawTag => {
            let lower = line.to_ascii_lowercase();
            lower.contains("</pre>")
                || lower.contains("</script>")
                || lower.contains("</style>")
                || lower.contains("</textarea>")
        }
        HtmlBlockKind::Comment => line.contains("-->"),
        HtmlBlockKind::ProcessingInstruction => line.contains("?>"),
        HtmlBlockKind::Declaration => line.contains('>'),
        HtmlBlockKind::Cdata => line.contains("]]>"),
        HtmlBlockKind::BlockTag | HtmlBlockKind::CompleteTag => false,
    }
}

fn is_complete_html_tag_line(rest: &str) -> bool {
    let Some(tag_end) = scan_complete_open_or_close_tag(rest) else {
        return false;
    };
    if !rest[tag_end..].bytes().all(|b| matches!(b, b' ' | b'\t')) {
        return false;
    }
    // CommonMark 4.6 rule 7 excludes open tags for `pre`, `script`, `style`,
    // and `textarea` (including self-closing forms like `<pre/>`).
    if let Some(after_lt) = rest.strip_prefix('<')
        && !after_lt.starts_with('/')
    {
        let name_len = after_lt
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
            .count();
        let name = &after_lt[..name_len];
        if name.eq_ignore_ascii_case("pre")
            || name.eq_ignore_ascii_case("script")
            || name.eq_ignore_ascii_case("style")
            || name.eq_ignore_ascii_case("textarea")
        {
            return false;
        }
    }
    true
}

/// Scans a CommonMark open tag or closing tag at index 0 of `input`, returning
/// the byte index right after `>`.
pub(crate) fn scan_complete_open_or_close_tag(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    if bytes.get(1) == Some(&b'/') {
        let mut i = 2;
        if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'>') {
            return Some(i + 1);
        }
        return None;
    }

    let mut i = 1;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    i += 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    loop {
        let ws_start = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'>') {
            return Some(i + 1);
        }
        if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'>') {
            return Some(i + 2);
        }
        if i == ws_start {
            return None;
        }
        // Attribute name: `[A-Za-z_:][A-Za-z0-9_.:-]*`.
        if !bytes
            .get(i)
            .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b == b':')
        {
            return None;
        }
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.' | b':' | b'-'))
        {
            i += 1;
        }
        let after_name = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            match bytes.get(i).copied() {
                Some(quote @ (b'\'' | b'"')) => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += 1;
                    }
                    if bytes.get(i) != Some(&quote) {
                        return None;
                    }
                    i += 1;
                }
                Some(_) => {
                    let val_start = i;
                    while i < bytes.len()
                        && !matches!(
                            bytes[i],
                            b' ' | b'\t' | b'"' | b'\'' | b'=' | b'<' | b'>' | b'`'
                        )
                    {
                        i += 1;
                    }
                    if i == val_start {
                        return None;
                    }
                }
                None => return None,
            }
        } else {
            i = after_name;
        }
    }
}

/// Returns true if `line` can possibly start a CommonMark link reference
/// definition (at most 3 columns of container-relative indentation followed by
/// `[`).
fn line_starts_with_link_def_candidate(
    source: &str,
    line: ParagraphLine,
) -> bool {
    line.indent <= 3 && line.range.slice(source).as_bytes().first() == Some(&b'[')
}

/// Extracts all leading CommonMark link reference definitions from a
/// paragraph's lines, returning `(definitions, remaining_lines)`.
pub(crate) fn extract_link_reference_definitions<'a>(
    source: &str,
    lines: &'a [ParagraphLine],
) -> (Vec<LinkDef>, &'a [ParagraphLine]) {
    let Some(&first) = lines.first() else {
        return (Vec::new(), lines);
    };
    // Fast-path reject paragraphs that cannot start with `[label]:` without
    // allocating a flattened buffer.
    if !line_starts_with_link_def_candidate(source, first) {
        return (Vec::new(), lines);
    }

    // Build a flattened buffer of paragraph lines (preserving post-container
    // indentation, including virtual spaces from partially consumed tabs)
    // joined by `\n` alongside a compact per-line offset table.
    let total_len: usize = lines
        .iter()
        .map(|l| l.virtual_spaces + l.range.end().saturating_sub(l.after_container))
        .sum::<usize>()
        + lines.len().saturating_sub(1);
    let mut buf = String::with_capacity(total_len);
    let mut line_table: Vec<(usize, ParagraphLine)> = Vec::with_capacity(lines.len());
    for (idx, &line) in lines.iter().enumerate() {
        if idx > 0 {
            buf.push('\n');
        }
        line_table.push((buf.len(), line));
        for _ in 0..line.virtual_spaces {
            buf.push(' ');
        }
        buf.push_str(&source[line.after_container..line.range.end()]);
    }

    let mut defs = Vec::new();
    let mut line_idx = 0usize;
    while line_idx < lines.len() {
        if !line_starts_with_link_def_candidate(source, lines[line_idx]) {
            break;
        }
        let start_pos = line_table[line_idx].0;
        let Some((def, next_pos)) = parse_one_link_def(&buf, start_pos, &line_table, source) else {
            break;
        };
        defs.push(def);
        // Advance `line_idx` to the line starting at or after `next_pos`.
        while line_idx < lines.len() && line_table[line_idx].0 < next_pos {
            line_idx += 1;
        }
    }

    (defs, &lines[line_idx..])
}

fn map_buf_offset(
    line_table: &[(usize, ParagraphLine)],
    pos: usize,
    is_end: bool,
    source: &str,
) -> usize {
    if line_table.is_empty() {
        return source.len();
    }
    let idx = line_table
        .partition_point(|&(buf_start, _)| buf_start <= pos)
        .saturating_sub(1);
    let (buf_start, line) = line_table[idx];
    let raw_len = line.range.end().saturating_sub(line.after_container);
    let rel = pos - buf_start;
    if rel < line.virtual_spaces {
        line.after_container
    } else if rel < line.virtual_spaces + raw_len {
        line.after_container + (rel - line.virtual_spaces) + usize::from(is_end)
    } else if is_end {
        // `pos` points at the synthetic `\n` joining `line_table[idx]` and
        // `line_table[idx + 1]`.
        line_table
            .get(idx + 1)
            .map_or(line.range.end(), |&(_, next)| next.after_container)
    } else {
        line.range.end()
    }
}

fn map_buf_range(
    line_table: &[(usize, ParagraphLine)],
    start: usize,
    end: usize,
    source: &str,
) -> TextRange {
    if start >= end {
        let pos = map_buf_offset(line_table, start, false, source);
        return TextRange::empty(pos);
    }
    let src_start = map_buf_offset(line_table, start, false, source);
    let src_end = map_buf_offset(line_table, end - 1, true, source);
    TextRange::new(src_start, src_end.max(src_start))
}

/// Reconstructs the raw label spelling from `source` across `line_table`,
/// preserving continuation indentation (including partial-tab virtual spaces)
/// and original line endings while excluding enclosing container prefixes and
/// normalizing U+0000 to U+FFFD.
fn extract_raw_label(
    line_table: &[(usize, ParagraphLine)],
    label_start: usize,
    label_end: usize,
    source: &str,
) -> String {
    if label_start >= label_end || line_table.is_empty() {
        return String::new();
    }
    let first_idx = line_table
        .partition_point(|&(buf_start, _)| buf_start <= label_start)
        .saturating_sub(1);
    let last_idx = line_table
        .partition_point(|&(buf_start, _)| buf_start < label_end)
        .saturating_sub(1);
    let src_start = map_buf_offset(line_table, label_start, false, source);
    let (last_buf_start, last_line) = line_table[last_idx];
    let last_raw_len = last_line
        .range
        .end()
        .saturating_sub(last_line.after_container);
    let src_end = if (label_end - 1) - last_buf_start >= last_line.virtual_spaces + last_raw_len {
        last_line.full_end
    } else {
        map_buf_offset(line_table, label_end - 1, true, source)
    };
    if first_idx == last_idx {
        return replace_nul(&source[src_start..src_end]);
    }
    let mut raw = String::with_capacity(src_end.saturating_sub(src_start));
    for (idx, &(buf_start, line)) in line_table
        .iter()
        .enumerate()
        .take(last_idx + 1)
        .skip(first_idx)
    {
        if idx > first_idx {
            let v_count = if idx == last_idx {
                (label_end - buf_start).min(line.virtual_spaces)
            } else {
                line.virtual_spaces
            };
            for _ in 0..v_count {
                raw.push(' ');
            }
        }
        let seg_start = if idx == first_idx {
            src_start
        } else {
            line.after_container
        };
        let seg_end = if idx == last_idx {
            src_end
        } else {
            line.full_end
        };
        if seg_start <= seg_end {
            raw.push_str(&source[seg_start..seg_end]);
        }
    }
    replace_nul(&raw)
}

/// Decodes a link reference title from `buf[title_start..title_end]`, stripping
/// paragraph continuation indentation on lines after the first per CommonMark
/// 4.7/4.8 while leaving `title_range` mapped to the original source bytes.
fn decode_link_def_title(
    buf: &str,
    line_table: &[(usize, ParagraphLine)],
    title_start: usize,
    title_end: usize,
) -> String {
    if title_start >= title_end || line_table.is_empty() {
        return String::new();
    }
    let first_idx = line_table
        .partition_point(|&(buf_start, _)| buf_start <= title_start)
        .saturating_sub(1);
    let last_idx = line_table
        .partition_point(|&(buf_start, _)| buf_start < title_end)
        .saturating_sub(1);
    if first_idx == last_idx {
        return unescape_and_decode(&buf[title_start..title_end]);
    }
    let mut stripped = String::with_capacity(title_end - title_start);
    for (idx, &(buf_start, line)) in line_table
        .iter()
        .enumerate()
        .take(last_idx + 1)
        .skip(first_idx)
    {
        if idx > first_idx {
            stripped.push('\n');
        }
        let raw_len = line.range.end().saturating_sub(line.after_container);
        let line_end = buf_start + line.virtual_spaces + raw_len;
        let seg_start = if idx == first_idx {
            title_start
        } else {
            let leading = line.range.start().saturating_sub(line.after_container);
            (buf_start + line.virtual_spaces + leading).min(line_end)
        };
        let seg_end = line_end.min(title_end);
        if seg_start < seg_end {
            stripped.push_str(&buf[seg_start..seg_end]);
        }
        if idx == last_idx && title_end > line_end {
            stripped.push('\n');
        }
    }
    unescape_and_decode(&stripped)
}

fn parse_one_link_def(
    buf: &str,
    start: usize,
    line_table: &[(usize, ParagraphLine)],
    source: &str,
) -> Option<(LinkDef, usize)> {
    let bytes = buf.as_bytes();
    let mut i = start;
    // Leading indentation (verified <= 3 columns by
    // `line_starts_with_link_def_candidate`).
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let def_start = i;
    i += 1;
    let label_start = i;
    let mut chars = 0usize;
    let mut has_non_ws = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            has_non_ws = true;
            chars += 2;
            i += 2;
            if chars > 999 {
                return None;
            }
            continue;
        }
        if b == b'[' {
            return None;
        }
        if b == b']' {
            break;
        }
        let ch = buf[i..].chars().next()?;
        if !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            has_non_ws = true;
        }
        chars += 1;
        if chars > 999 {
            return None;
        }
        i += ch.len_utf8();
    }
    if !has_non_ws || bytes.get(i) != Some(&b']') || bytes.get(i + 1) != Some(&b':') {
        return None;
    }
    let label_end = i;
    let raw_label = &buf[label_start..label_end];
    let normalized_label = LabelKey::new(raw_label);
    if normalized_label.is_empty() {
        return None;
    }
    i += 2; // skip `]:`

    // Optional whitespace including at most one line ending.
    i = skip_spaces_and_one_newline(bytes, i)?;

    // Destination: `<...>` or bare destination with balanced parens.
    let (dest_raw, dest_buf_start, dest_buf_end, after_dest) = parse_link_destination(buf, i)?;
    let destination: Arc<str> = Arc::from(unescape_and_decode(dest_raw));

    // Remember end-of-line position right after destination in case an optional
    // title on the next line is malformed.
    let eol_after_dest = check_trailing_spaces_to_eol(bytes, after_dest);

    // Try optional title if separated by whitespace (or newline).
    let (ws_end, crossed_nl) = skip_ws_counting_newlines(bytes, after_dest);
    if ws_end > after_dest
        && crossed_nl <= 1
        && ws_end < bytes.len()
        && let Some((_, title_start, title_end, after_title)) = parse_link_title(buf, ws_end)
        && let Some((eol_end, next_line_pos)) = check_trailing_spaces_to_eol(bytes, after_title)
    {
        let range = map_buf_range(line_table, def_start, eol_end, source);
        let label_range = map_buf_range(line_table, label_start, label_end, source);
        let destination_range = map_buf_range(line_table, dest_buf_start, dest_buf_end, source);
        let title_range = Some(map_buf_range(line_table, title_start, title_end, source));
        let label = extract_raw_label(line_table, label_start, label_end, source);
        let title = Arc::from(decode_link_def_title(
            buf,
            line_table,
            title_start + 1,
            title_end - 1,
        ));
        return Some((
            LinkDef {
                range,
                label,
                normalized_label,
                label_range,
                destination,
                destination_range,
                title: Some(title),
                title_range,
            },
            next_line_pos,
        ));
    }

    // No valid title: destination must end the line.
    let (eol_end, next_line_pos) = eol_after_dest?;
    let range = map_buf_range(line_table, def_start, eol_end, source);
    let label_range = map_buf_range(line_table, label_start, label_end, source);
    let destination_range = map_buf_range(line_table, dest_buf_start, dest_buf_end, source);
    let label = extract_raw_label(line_table, label_start, label_end, source);
    Some((
        LinkDef {
            range,
            label,
            normalized_label,
            label_range,
            destination,
            destination_range,
            title: None,
            title_range: None,
        },
        next_line_pos,
    ))
}

fn skip_spaces_and_one_newline(
    bytes: &[u8],
    mut i: usize,
) -> Option<usize> {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'\n') {
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    (i < bytes.len() && bytes[i] != b'\n').then_some(i)
}

fn skip_ws_counting_newlines(
    bytes: &[u8],
    mut i: usize,
) -> (usize, usize) {
    let mut newlines = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' => i += 1,
            b'\n' => {
                newlines += 1;
                i += 1;
            }
            _ => break,
        }
    }
    (i, newlines)
}

fn check_trailing_spaces_to_eol(
    bytes: &[u8],
    mut i: usize,
) -> Option<(usize, usize)> {
    let content_end = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i == bytes.len() {
        Some((content_end, i))
    } else if bytes[i] == b'\n' {
        Some((content_end, i + 1))
    } else {
        None
    }
}

/// Parses a CommonMark link destination (`<...>` or bare) starting at `start`.
///
/// Returns `(inner_dest_slice, raw_start, raw_end, next_byte)`.
pub(crate) fn parse_link_destination(
    input: &str,
    start: usize,
) -> Option<(&str, usize, usize, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) == Some(&b'<') {
        let mut i = start + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
                b'<' | b'\n' | b'\r' => return None,
                b'>' => {
                    return Some((&input[start + 1..i], start, i + 1, i + 1));
                }
                _ => i += 1,
            }
        }
        return None;
    }

    let mut i = start;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Per CommonMark 2.3, NUL (0x00) is interpreted as U+FFFD rather than
        // an ASCII control character.
        if (b <= 0x20 && b != 0x00) || b == 0x7F {
            break;
        }
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }
        if b == b'(' {
            paren_depth += 1;
            if paren_depth > 32 {
                return None;
            }
            i += 1;
            continue;
        }
        if b == b')' {
            if paren_depth == 0 {
                break;
            }
            paren_depth -= 1;
            i += 1;
            continue;
        }
        i += 1;
    }
    if i == start || paren_depth != 0 {
        return None;
    }
    Some((&input[start..i], start, i, i))
}

/// Parses a CommonMark link title (`"..."`, `'...'`, or `(...)`) starting at
/// `start`.
///
/// Returns `(inner_title_slice, raw_start, raw_end, next_byte)`.
pub(crate) fn parse_link_title(
    input: &str,
    start: usize,
) -> Option<(&str, usize, usize, usize)> {
    let bytes = input.as_bytes();
    let open = *bytes.get(start)?;
    let close = match open {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }
        if b == close {
            return Some((&input[start + 1..i], start, i + 1, i + 1));
        }
        if open == b'(' && b == b'(' {
            return None;
        }
        // Blank line inside a title is invalid.
        if b == b'\n' && bytes.get(i + 1) == Some(&b'\n') {
            return None;
        }
        i += 1;
    }
    None
}
