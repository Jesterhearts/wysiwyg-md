use std::collections::BTreeSet;

use md_syntax::HeadingLevel;
use md_syntax::LabelKey;
use md_syntax::ListKind;
use md_syntax::block::starts_interrupting_html_block;
use md_syntax::parse_list_marker;
use md_syntax::parse_task_marker;
use md_syntax::setext_underline_level;
use md_syntax::starts_atx_heading;
use md_syntax::starts_footnote_def;
use md_syntax::text::decode_entity;
use md_syntax::text::is_unicode_punctuation;
use md_syntax::text::is_unicode_whitespace;
use md_syntax::thematic_break_marker;

/// Returns the length of the longest consecutive run of `needle` in `text`.
pub(super) fn longest_consecutive_char(
    text: &str,
    needle: char,
) -> usize {
    let mut longest = 0usize;
    let mut current = 0usize;
    for ch in text.chars() {
        if ch == needle {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

/// Serializes a decoded link or image destination so CommonMark reparsing
/// yields the exact same destination (matching `mdformat`).
///
/// Wraps in `<...>` when empty or containing spaces, parentheses, or a leading
/// `<`. Re-encodes ASCII control characters as numeric character references
/// (such as `&#10;`, `&#13;`, `&#27;`) so literal control bytes are never
/// emitted, escapes `<` and `>` inside `<...>`, escapes `\` before ASCII
/// punctuation or encoded control characters, and escapes `&` when it begins a
/// valid HTML character reference.
pub(super) fn serialize_link_destination(uri: &str) -> String {
    let bracketed = uri.is_empty()
        || uri.starts_with('<')
        || uri.bytes().any(|b| matches!(b, b' ' | b'(' | b')'));

    let mut out = String::with_capacity(uri.len() + if bracketed { 2 } else { 0 });
    if bracketed {
        out.push('<');
    }

    let mut chars = uri.char_indices().peekable();
    while let Some((byte_idx, ch)) = chars.next() {
        let next = chars.peek().map(|&(_, c)| c);
        if ch.is_ascii_control() {
            push_numeric_entity(&mut out, ch);
            continue;
        }
        match ch {
            '\\' if next.is_none_or(|c| c.is_ascii_punctuation() || c.is_ascii_control()) => {
                out.push_str("\\\\");
            }
            '<' | '>' if bracketed => {
                out.push('\\');
                out.push(ch);
            }
            '&' if decode_entity(&uri[byte_idx..]).is_some() => {
                out.push_str("\\&");
            }
            _ => out.push(ch),
        }
    }

    if bracketed {
        out.push('>');
    }
    out
}

/// Serializes a decoded link or image title inside double quotes (`"..."`) so
/// CommonMark reparsing yields the exact same title (matching `mdformat`).
///
/// ASCII control characters (except horizontal tab) are encoded as numeric
/// character references so multiline titles never split blocks and literal
/// control bytes are never emitted.
pub(super) fn serialize_link_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len() + 2);
    out.push('"');
    let mut chars = title.char_indices().peekable();
    while let Some((byte_idx, ch)) = chars.next() {
        let next = chars.peek().map(|&(_, c)| c);
        if ch.is_ascii_control() && ch != '\t' {
            push_numeric_entity(&mut out, ch);
            continue;
        }
        match ch {
            '\\' if next.is_none_or(|c| {
                c.is_ascii_punctuation() || (c.is_ascii_control() && c != '\t')
            }) =>
            {
                out.push_str("\\\\");
            }
            '"' => out.push_str("\\\""),
            '&' if decode_entity(&title[byte_idx..]).is_some() => {
                out.push_str("\\&");
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Serializes a decoded fenced code block info string so CommonMark reparsing
/// yields the exact same info string (protecting HTML entities, backslash
/// escapes, ASCII control characters, and entity-encoded boundary whitespace).
pub(super) fn serialize_fence_info(info: &str) -> String {
    let mut out = String::with_capacity(info.len());
    let mut chars = info.char_indices().peekable();
    while let Some((byte_idx, ch)) = chars.next() {
        let next_entry = chars.peek().copied();
        let next = next_entry.map(|(_, c)| c);
        let at_boundary = byte_idx == 0 || next_entry.is_none();
        let next_is_last = next_entry
            .is_some_and(|(next_idx, next_ch)| next_idx + next_ch.len_utf8() == info.len());
        let next_encoded_as_entity = next.is_some_and(|c| {
            (c.is_ascii_control() && (c != '\t' || next_is_last)) || (next_is_last && c == ' ')
        });
        if ch.is_ascii_control() && (ch != '\t' || at_boundary) {
            push_numeric_entity(&mut out, ch);
            continue;
        }
        match ch {
            ' ' if at_boundary => out.push_str("&#32;"),
            '\\' if next.is_some_and(|c| c.is_ascii_punctuation()) || next_encoded_as_entity => {
                out.push_str("\\\\");
            }
            '&' if decode_entity(&info[byte_idx..]).is_some() => {
                out.push_str("\\&");
            }
            _ => out.push(ch),
        }
    }
    out
}

fn push_numeric_entity(
    out: &mut String,
    ch: char,
) {
    use std::fmt::Write as _;
    let _ = write!(out, "&#{};", ch as u32);
}

/// One piece inside a coalesced plain-text run (HTML character references are
/// preserved verbatim in `inline.rs` and never pass through `escape_text_run`).
pub(super) struct TextPiece {
    pub text: String,
    /// True when this piece came from an explicit backslash escape (`\x`).
    pub from_escape: bool,
}

/// Escapes a coalesced sequence of `Text`, `Escape`, and `SoftBreak` nodes to
/// match `mdformat` and `mdformat-gfm`, while keeping explicitly escaped
/// `md-edit` extension markers (`^`, `~`, `++`, `==`, `$`) escaped.
#[allow(clippy::too_many_arguments)]
pub(super) fn escape_text_run(
    pieces: &[TextPiece],
    used_refs: &BTreeSet<LabelKey>,
    footnote_defs: &BTreeSet<LabelKey>,
    next_is_link: bool,
    followed_by_bracket: bool,
    prev_ext_delim: Option<char>,
    next_ext_delim: Option<char>,
    collapse_spaces: bool,
) -> String {
    // Combine pieces while remembering which characters came from an explicit
    // backslash escape so we protect literal extension delimiters (`^`, `~`,
    // `$`, `++`, `==`) from turning into markup.
    let mut raw = String::new();
    let mut escaped_flags: Vec<bool> = Vec::new();
    for piece in pieces {
        for ch in piece.text.chars() {
            let normalized = if ch == '\0' { '\u{FFFD}' } else { ch };
            raw.push(normalized);
            escaped_flags.push(piece.from_escape);
        }
    }

    // Step 1: Convert tabs to spaces and collapse runs of 2+ ASCII spaces to
    // one space when allowed (disabled in headings so multi-space heading
    // anchor slugs like `#foo--bar` stay valid).
    let (collapsed, collapsed_escaped) = if collapse_spaces {
        collapse_tabs_and_spaces(&raw, &escaped_flags)
    } else {
        (raw, escaped_flags)
    };

    // Step 2: Escape backslashes, asterisks, underscores, square brackets, `<`,
    // backticks, HTML character references, double newlines, `~~`, and
    // explicitly escaped extension markers.
    let bracket_escapes =
        find_square_bracket_escapes(&collapsed, used_refs, footnote_defs, followed_by_bracket);
    let chars: Vec<char> = collapsed.chars().collect();
    let byte_offsets = char_byte_offsets(&collapsed);
    let len = chars.len();
    let mut out = String::with_capacity(collapsed.len() + 16);
    let mut i = 0usize;
    let mut word_has_autolink_marker = false;
    while i < len {
        let ch = chars[i];
        if is_unicode_whitespace(ch) {
            word_has_autolink_marker = false;
        }
        let prev = i.checked_sub(1).map(|idx| chars[idx]);
        let next = chars.get(i + 1).copied();

        if ch == '\n' {
            out.push_str("&#10;");
            i += 1;
            continue;
        }

        if ch == '\r' {
            out.push_str("&#13;");
            i += 1;
            continue;
        }

        if ch == '~' && next == Some('~') {
            let mut end = i + 2;
            while end < len && chars[end] == '~' {
                end += 1;
            }
            let after = chars.get(end).copied();
            let surrounded_by_ws =
                prev.is_some_and(is_unicode_whitespace) && after.is_some_and(is_unicode_whitespace);
            if surrounded_by_ws {
                // Safe from single-tilde subscript flanking on both sides:
                // match `mdformat-gfm`'s `\~~` form.
                out.push_str("\\~~");
                for _ in (i + 2)..end {
                    out.push('~');
                }
            } else {
                // Adjacent to non-whitespace or boundary: escape every tilde so
                // neither strikethrough (`~~`) nor subscript (`~`) can form.
                for _ in i..end {
                    out.push_str("\\~");
                }
            }
            i = end;
            continue;
        }

        match ch {
            '\\' => out.push_str("\\\\"),
            '*' => {
                if prev.is_some_and(is_unicode_whitespace)
                    && next.is_some_and(is_unicode_whitespace)
                {
                    out.push('*');
                } else {
                    out.push_str("\\*");
                }
            }
            '_' => {
                let both_ws = prev.is_some_and(is_unicode_whitespace)
                    && next.is_some_and(is_unicode_whitespace);
                let both_word = prev.is_some_and(|c| !is_bad_underscore_neighbor(c))
                    && next.is_some_and(|c| !is_bad_underscore_neighbor(c));
                if both_ws || both_word {
                    out.push('_');
                } else {
                    out.push_str("\\_");
                }
            }
            '[' | ']' => {
                if bracket_escapes.contains(&byte_offsets[i]) {
                    out.push('\\');
                }
                out.push(ch);
            }
            '<' => {
                if next == Some(' ') {
                    out.push('<');
                } else {
                    out.push_str("\\<");
                }
            }
            '`' => out.push_str("\\`"),
            '&' => {
                let tail = &collapsed[byte_offsets[i]..];
                if decode_entity(tail).is_some() {
                    out.push_str("\\&");
                } else {
                    out.push('&');
                }
            }
            '^' | '~' if collapsed_escaped[i] => {
                out.push('\\');
                out.push(ch);
            }
            '$' => {
                let mut end = i + 1;
                while end < len && chars[end] == '$' {
                    end += 1;
                }
                let any_protected = collapsed_escaped[i..end].iter().any(|&f| f);
                for _ in i..end {
                    if any_protected {
                        out.push('\\');
                    }
                    out.push('$');
                }
                i = end;
                continue;
            }
            '+' | '='
                if next == Some(ch)
                    && chars.get(i + 2) != Some(&ch)
                    && (collapsed_escaped[i] || collapsed_escaped[i + 1]) =>
            {
                out.push('\\');
                out.push(ch);
                out.push(ch);
                i += 2;
                continue;
            }
            '+' | '='
                if collapsed_escaped[i]
                    && (prev == Some(ch)
                        || next == Some(ch)
                        || (i == 0 && prev_ext_delim == Some(ch))
                        || (i + 1 == len && next_ext_delim == Some(ch))) =>
            {
                out.push('\\');
                out.push(ch);
            }
            ':' => {
                word_has_autolink_marker = true;
                if collapsed_escaped[i] && looks_like_autolink_colon(&chars, i) {
                    out.push_str("\\:");
                } else {
                    out.push(':');
                }
            }
            '.' if collapsed_escaped[i]
                && (word_has_autolink_marker || preceded_by_www(&chars, i)) =>
            {
                out.push_str("\\.");
            }
            '@' => {
                word_has_autolink_marker = true;
                if collapsed_escaped[i] {
                    out.push_str("\\@");
                } else {
                    out.push('@');
                }
            }
            _ => out.push(ch),
        }
        i += 1;
    }

    // If the text ends with '!' and the immediately following sibling is a
    // link, escape '!' so the link is not reparsed as an image.
    if next_is_link && out.ends_with('!') {
        out.pop();
        out.push_str("\\!");
    }

    out
}

fn is_bad_underscore_neighbor(ch: char) -> bool {
    is_unicode_whitespace(ch) || is_unicode_punctuation(ch)
}

fn looks_like_autolink_colon(
    chars: &[char],
    idx: usize,
) -> bool {
    if chars.get(idx + 1) == Some(&'/') && chars.get(idx + 2) == Some(&'/') {
        return true;
    }
    ends_with_ascii_ignore_case(&chars[..idx], "mailto")
        || ends_with_ascii_ignore_case(&chars[..idx], "xmpp")
}

fn preceded_by_www(
    chars: &[char],
    idx: usize,
) -> bool {
    ends_with_ascii_ignore_case(&chars[..idx], "www")
}

fn ends_with_ascii_ignore_case(
    chars: &[char],
    suffix: &str,
) -> bool {
    let suffix_len = suffix.len();
    chars.len() >= suffix_len
        && chars[chars.len() - suffix_len..]
            .iter()
            .zip(suffix.bytes())
            .all(|(&ch, b)| ch.is_ascii() && (ch as u8).eq_ignore_ascii_case(&b))
}

fn collapse_tabs_and_spaces(
    raw: &str,
    escaped_flags: &[bool],
) -> (String, Vec<bool>) {
    let mut out = String::with_capacity(raw.len());
    let mut flags = Vec::with_capacity(escaped_flags.len());
    let mut prev_space = false;
    for (ch, &esc) in raw.chars().zip(escaped_flags.iter()) {
        let mapped = if ch == '\t' { ' ' } else { ch };
        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                flags.push(false);
                prev_space = true;
            }
        } else {
            out.push(mapped);
            flags.push(esc);
            prev_space = false;
        }
    }
    (out, flags)
}

fn char_byte_offsets(text: &str) -> Vec<usize> {
    text.char_indices().map(|(idx, _)| idx).collect()
}

/// Returns the byte offsets of `[` and `]` characters in `text` that must be
/// backslash-escaped, matching `mdformat.renderer._util.escape_square_brackets`
/// plus footnote reference awareness.
fn find_square_bracket_escapes(
    text: &str,
    used_refs: &BTreeSet<LabelKey>,
    footnote_defs: &BTreeSet<LabelKey>,
    followed_by_bracket: bool,
) -> BTreeSet<usize> {
    let mut escapes = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut enclosure_start: Option<usize> = None;

    for (pos, &b) in bytes.iter().enumerate() {
        if b == b'[' {
            if let Some(prev_start) = enclosure_start {
                escapes.insert(prev_start);
            }
            enclosure_start = Some(pos);
        } else if b == b']' {
            match enclosure_start {
                None => {
                    escapes.insert(pos);
                }
                Some(start) => {
                    let enclosed = &text[start + 1..pos];
                    let next_byte = bytes.get(pos + 1).copied();
                    let is_used_ref = used_refs.contains(&LabelKey::new(enclosed));
                    let is_defined_footnote = enclosed
                        .strip_prefix('^')
                        .is_some_and(|label| footnote_defs.contains(&LabelKey::new(label)));
                    let adjacent_to_next_bracket = followed_by_bracket && pos + 1 == bytes.len();
                    if !is_used_ref
                        && !is_defined_footnote
                        && !adjacent_to_next_bracket
                        && !matches!(next_byte, Some(b':' | b'('))
                    {
                        enclosure_start = None;
                    } else {
                        escapes.insert(start);
                        escapes.insert(pos);
                        enclosure_start = None;
                    }
                }
            }
        }
    }

    if let Some(start) = enclosure_start {
        escapes.insert(start);
    }

    escapes
}

/// Applies `mdformat` and `mdformat-gfm` paragraph-level postprocessing:
/// leading/trailing Unicode whitespace decimalification, line trimming, and
/// line-start escaping so wrapped paragraph lines cannot turn into headings,
/// blockquotes, lists, thematic breaks, setext underlines, HTML blocks, table
/// delimiters, or task checkboxes.
///
/// Lines marked `verbatim_lines[i] == true` (lines inside multiline display
/// math or raw inline HTML) are left untouched.
pub(super) fn postprocess_paragraph(
    text: &str,
    verbatim_lines: &[bool],
    used_refs: &BTreeSet<LabelKey>,
    escape_extended_task_first_line: bool,
    first_line_can_start_block: bool,
) -> String {
    let text = if first_line_can_start_block {
        decimalify_leading_ws(text)
    } else {
        text.to_owned()
    };
    let text = decimalify_trailing_ws(&text);

    let raw_lines: Vec<&str> = text.split('\n').collect();
    let last_line_idx = raw_lines.len().saturating_sub(1);
    let mut out_lines = Vec::with_capacity(raw_lines.len());
    for (idx, raw_line) in raw_lines.into_iter().enumerate() {
        if verbatim_lines.get(idx).copied().unwrap_or(false) {
            out_lines.push(raw_line.to_owned());
            continue;
        }
        // Preserve non-ASCII Unicode whitespace (such as NBSP) at wrapped or
        // hard-break line boundaries; decimalify leading/trailing ASCII spaces
        // on interior lines so entity-encoded spaces after hard breaks survive.
        let mut line = if idx > 0 {
            decimalify_leading_ascii_ws(raw_line)
        } else {
            raw_line.to_owned()
        };
        if idx < last_line_idx {
            line = decimalify_trailing_ascii_ws(&line);
        }
        line = line.trim_matches([' ', '\t']).to_owned();

        if idx == 0 && !first_line_can_start_block {
            out_lines.push(line);
            continue;
        }

        // ATX heading prefix: `#{1,6}` followed by space, tab, or EOL.
        if starts_atx_heading(&line) {
            line.insert(0, '\\');
        }

        // Blockquote prefix.
        if line.starts_with('>') {
            line.insert(0, '\\');
        }

        // Unordered list marker: `-`, `*`, or `+` followed by space, tab, or
        // EOL.
        if matches!(
            parse_list_marker(&line, 0, Some(3)),
            Some(m) if matches!(m.kind, ListKind::Bullet { .. })
        ) {
            line.insert(0, '\\');
        }

        // Ordered list marker: digits + `)` or `.` followed by space, tab, or
        // EOL. Kept separate from `md_syntax::parse_list_marker` because
        // `mdformat` escapes any digit count (including 10+ digits), whereas
        // CommonMark caps ordered list markers at 9 digits.
        if let Some(delim_pos) = ordered_list_delim_pos(&line, b')') {
            line.insert(delim_pos, '\\');
        }
        if let Some(delim_pos) = ordered_list_delim_pos(&line, b'.') {
            line.insert(delim_pos, '\\');
        }

        // Thematic break: 3+ of `*`, `-`, or `_` ignoring spaces and tabs.
        if let Some(ch) = thematic_break_marker(&line)
            && let Some(pos) = line.find(ch)
        {
            line.insert(pos, '\\');
        }

        // Setext heading underline: all `-` or all `=` after stripping
        // spaces/tabs.
        if let Some(level) = setext_underline_level(&line) {
            let ch = match level {
                HeadingLevel::H1 => '=',
                _ => '-',
            };
            if let Some(pos) = line.find(ch) {
                line.insert(pos, '\\');
            }
        }

        // Prevent a continuation line from starting an interrupting HTML block.
        if idx > 0 && starts_interrupting_html_block(&line) {
            line.insert_str(0, "    ");
        }

        // Prevent a paragraph line from being parsed as a GFM table delimiter
        // row. Intentionally looser than `md_syntax`'s strict GFM delimiter
        // parser to match `mdformat-gfm`'s table-delimiter regex.
        if !line.is_empty()
            && line.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' '))
            && let Some(pos) = line.find('-')
        {
            line.insert(pos, '\\');
        }

        // Prevent a paragraph line from being parsed as a footnote definition
        // (`[^label]: ...`).
        if starts_footnote_def(&line) {
            line.insert(0, '\\');
        }

        // Prevent a line from starting with a GFM task list checkbox, while
        // leaving rendered shortcut reference links such as `[x]` untouched.
        if parse_task_marker(&line, idx == 0 && escape_extended_task_first_line).is_some()
            && !used_refs.contains(&LabelKey::new(&line[1..2]))
        {
            let marker = line.as_bytes()[1] as char;
            line = format!("\\[{marker}\\]{}", &line[3..]);
        }

        out_lines.push(line);
    }

    out_lines.join("\n")
}

fn decimalify_leading_ascii_ws(text: &str) -> String {
    match text.as_bytes().first().copied() {
        Some(b' ' | b'\t') => format!("&#{};{}", text.as_bytes()[0], &text[1..]),
        _ => text.to_owned(),
    }
}

fn decimalify_trailing_ascii_ws(text: &str) -> String {
    match text.as_bytes().last().copied() {
        Some(b' ' | b'\t') => format!(
            "{}&#{};",
            &text[..text.len() - 1],
            text.as_bytes()[text.len() - 1]
        ),
        _ => text.to_owned(),
    }
}

fn decimalify_leading_ws(text: &str) -> String {
    let Some(first) = text.chars().next() else {
        return String::new();
    };
    if is_unicode_whitespace(first) {
        format!("&#{};{}", u32::from(first), &text[first.len_utf8()..])
    } else {
        text.to_owned()
    }
}

fn decimalify_trailing_ws(text: &str) -> String {
    let Some(last) = text.chars().next_back() else {
        return String::new();
    };
    if is_unicode_whitespace(last) {
        let prefix = &text[..text.len() - last.len_utf8()];
        format!("{prefix}&#{};", u32::from(last))
    } else {
        text.to_owned()
    }
}

fn ordered_list_delim_pos(
    line: &str,
    delim: u8,
) -> Option<usize> {
    let bytes = line.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && bytes.get(digits) == Some(&delim)
        && matches!(bytes.get(digits + 1), None | Some(b' ' | b'\t'))
    {
        Some(digits)
    } else {
        None
    }
}
