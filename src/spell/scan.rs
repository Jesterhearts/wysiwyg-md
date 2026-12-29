use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

/// Scans `text` (whose byte offset in the full document is `base`) and returns
/// sorted, non-overlapping document byte ranges for misspelled words.
///
/// Any byte inside `no_spell` (code blocks, inline code, frontmatter, math,
/// HTML tags, link URLs, footnote markers) is skipped.
pub fn scan_window(
    text: &str,
    base: usize,
    no_spell: &[Range<usize>],
    mut check_word: impl FnMut(&str) -> bool,
) -> Vec<Range<usize>> {
    let mut misspellings = Vec::new();
    let bytes = text.as_bytes();
    let len = text.len();
    let mut cursor = 0usize;
    let mut no_spell_idx = no_spell.partition_point(|r| r.end <= base);

    while cursor < len {
        let doc_pos = base + cursor;
        while let Some(r) = no_spell.get(no_spell_idx)
            && r.end <= doc_pos
        {
            no_spell_idx += 1;
        }
        if let Some(r) = no_spell.get(no_spell_idx)
            && r.start <= doc_pos
        {
            cursor = r.end.saturating_sub(base).min(len);
            continue;
        }

        // Skip backslash-escaped ASCII punctuation so escapes do not glue words
        // to syntax markers.
        if bytes[cursor] == b'\\' && cursor + 1 < len && bytes[cursor + 1].is_ascii_punctuation() {
            cursor += 2;
            continue;
        }

        // Skip bare URLs (`https://...`, `http://...`, `mailto:...`, etc.)
        // and bare email addresses (`jdoe.smith@example.com`, `a+b@x.org`).
        if let Some(url_end) = match_bare_url(text, cursor) {
            cursor = url_end;
            continue;
        }
        if let Some(email_end) = match_bare_email(text, cursor) {
            cursor = email_end;
            continue;
        }

        // Handle HTML character references (`&nbsp;`, `&amp;`, `&eacute;`):
        // skip non-word entities, and let word-starting entities begin a token.
        if bytes[cursor] == b'&'
            && let Some((ent_end, decoded)) = match_html_entity(text, cursor)
        {
            if !is_word_grapheme(&decoded) {
                cursor = ent_end;
                continue;
            }
        } else {
            let grapheme = text[cursor..].graphemes(true).next().expect("cursor < len");
            if !is_word_grapheme(grapheme) {
                cursor += grapheme.len();
                continue;
            }
        }

        // Collect a maximal identifier/word/compound token keeping combining
        // marks and word-internal character references attached to the word.
        let token_start = cursor;
        let token_end = scan_token_end(text, token_start);
        cursor = token_end;

        // Skip tokens that overlap any suppressed Markdown region.
        let token_doc_range = base + token_start..base + token_end;
        if overlaps_no_spell(no_spell, no_spell_idx, &token_doc_range) {
            continue;
        }

        let token = &text[token_start..token_end];
        let glued_left = is_glued_left(text, base, no_spell, token_start);
        let glued_right = is_glued_right(text, base, no_spell, token_end);
        check_token(
            token,
            base + token_start,
            glued_left,
            glued_right,
            &mut check_word,
            &mut misspellings,
        );
    }

    misspellings
}

fn overlaps_no_spell(
    no_spell: &[Range<usize>],
    start_idx: usize,
    range: &Range<usize>,
) -> bool {
    for r in &no_spell[start_idx..] {
        if r.start >= range.end {
            break;
        }
        if r.end > range.start {
            return true;
        }
    }
    false
}

fn is_word_grapheme(grapheme: &str) -> bool {
    grapheme
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch.is_ascii_digit())
}

fn is_apostrophe(grapheme: &str) -> bool {
    matches!(grapheme, "'" | "\u{2019}")
}

fn match_html_entity(
    text: &str,
    start: usize,
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'&') {
        return None;
    }
    let max_end = (start + 34).min(bytes.len());
    let mut i = start + 1;
    if i >= max_end {
        return None;
    }
    if bytes[i] == b'#' {
        i += 1;
        if i >= max_end {
            return None;
        }
        if matches!(bytes[i], b'x' | b'X') {
            i += 1;
            let digits_start = i;
            while i < max_end && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i == digits_start || bytes.get(i) != Some(&b';') {
                return None;
            }
        } else {
            let digits_start = i;
            while i < max_end && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == digits_start || bytes.get(i) != Some(&b';') {
                return None;
            }
        }
    } else if bytes[i].is_ascii_alphabetic() {
        i += 1;
        while i < max_end && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        if bytes.get(i) != Some(&b';') {
            return None;
        }
    } else {
        return None;
    }
    let end = i + 1;
    let raw = &text[start..end];
    let decoded = html_escape::decode_html_entities(raw);
    if decoded.as_ref() == raw {
        return None;
    }
    Some((end, decoded.into_owned()))
}

fn next_is_word_item(
    text: &str,
    pos: usize,
) -> bool {
    if pos >= text.len() {
        return false;
    }
    if text.as_bytes()[pos] == b'&'
        && let Some((_, decoded)) = match_html_entity(text, pos)
    {
        return is_word_grapheme(&decoded);
    }
    text[pos..]
        .graphemes(true)
        .next()
        .is_some_and(is_word_grapheme)
}

fn is_combining_entity(decoded: &str) -> bool {
    if decoded.is_empty()
        || decoded
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c.is_ascii())
    {
        return false;
    }
    let mut probe = String::with_capacity(1 + decoded.len());
    probe.push('a');
    probe.push_str(decoded);
    probe.graphemes(true).count() == 1
}

fn scan_token_end(
    text: &str,
    start: usize,
) -> usize {
    let bytes = text.as_bytes();
    let len = text.len();
    let mut pos = start;
    while pos < len {
        if bytes[pos] == b'&'
            && let Some((ent_end, decoded)) = match_html_entity(text, pos)
        {
            if is_word_grapheme(&decoded) || is_combining_entity(&decoded) {
                pos = ent_end;
                continue;
            }
            if (is_apostrophe(&decoded) || decoded == "-") && next_is_word_item(text, ent_end) {
                pos = ent_end;
                continue;
            }
            break;
        }
        // Keep internal apostrophes (`don't`), hyphens (`well-known`),
        // underscores (`snake_case`), and their backslash-escaped Markdown
        // forms (`isn\'t`, `well\-known`, `foo\_bar`) when followed by a word
        // item.
        if bytes[pos] == b'\\'
            && pos + 1 < len
            && matches!(bytes[pos + 1], b'\'' | b'-' | b'_')
            && next_is_word_item(text, pos + 2)
        {
            pos += 2;
            continue;
        }
        let grapheme = text[pos..].graphemes(true).next().expect("pos < len");
        let next_pos = pos + grapheme.len();
        if is_word_grapheme(grapheme) {
            pos = next_pos;
            continue;
        }
        if (is_apostrophe(grapheme) || grapheme == "-" || grapheme == "_")
            && next_is_word_item(text, next_pos)
        {
            pos = next_pos;
            continue;
        }
        break;
    }
    pos
}

fn decode_word_token(token: &str) -> std::borrow::Cow<'_, str> {
    let unescaped: std::borrow::Cow<'_, str> = if token.contains('\\') {
        let mut out = String::with_capacity(token.len());
        let bytes = token.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\'
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'-' | b'_')
            {
                out.push(bytes[i + 1] as char);
                i += 2;
            } else {
                let ch = token[i..].chars().next().expect("i < len");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(token)
    };
    if unescaped.contains('&') && unescaped.contains(';') {
        std::borrow::Cow::Owned(html_escape::decode_html_entities(&unescaped).into_owned())
    } else {
        unescaped
    }
}

fn split_token_on_hyphens(token: &str) -> Vec<(usize, usize)> {
    let bytes = token.as_bytes();
    let len = token.len();
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut pos = 0usize;
    while pos < len {
        if bytes[pos] == b'-' {
            if seg_start < pos {
                parts.push((seg_start, pos));
            }
            pos += 1;
            seg_start = pos;
        } else if bytes[pos] == b'\\' && pos + 1 < len && bytes[pos + 1] == b'-' {
            if seg_start < pos {
                parts.push((seg_start, pos));
            }
            pos += 2;
            seg_start = pos;
        } else if bytes[pos] == b'&'
            && let Some((ent_end, decoded)) = match_html_entity(token, pos)
        {
            if decoded == "-" {
                if seg_start < pos {
                    parts.push((seg_start, pos));
                }
                pos = ent_end;
                seg_start = pos;
            } else {
                pos = ent_end;
            }
        } else {
            let ch = token[pos..].chars().next().expect("pos < len");
            pos += ch.len_utf8();
        }
    }
    if seg_start < len {
        parts.push((seg_start, len));
    }
    parts
}

fn check_token(
    token: &str,
    doc_start: usize,
    glued_left: bool,
    glued_right: bool,
    check_word: &mut impl FnMut(&str) -> bool,
    out: &mut Vec<Range<usize>>,
) {
    let decoded_full = decode_word_token(token);
    // Skip snake_case / underscore identifiers and tokens with digits.
    if decoded_full.contains('_') || decoded_full.chars().any(|c| c.is_ascii_digit()) {
        return;
    }

    if decoded_full.contains('-') {
        // Accept valid hyphenated compounds as a whole (for example "e-mail" or
        // "co-op"), otherwise check each hyphen-delimited segment (including
        // entity-encoded or escaped hyphens such as `well&#45;known` or
        // `well\-known`) so only the misspelled segment is underlined.
        if !glued_left
            && !glued_right
            && !should_skip_word(&decoded_full)
            && check_word(&decoded_full)
        {
            return;
        }
        let parts = split_token_on_hyphens(token);
        let last_idx = parts.len().saturating_sub(1);
        for (idx, (seg_start, seg_end)) in parts.into_iter().enumerate() {
            // Skip fragments that attach directly to an inline formatting
            // delimiter (such as `**H**ello-wrold` -> skip `ello`, still check
            // `wrold`).
            if (idx == 0 && glued_left) || (idx == last_idx && glued_right) {
                continue;
            }
            let part = &token[seg_start..seg_end];
            let decoded_part = decode_word_token(part);
            if !should_skip_word(&decoded_part) && !check_word(&decoded_part) {
                out.push(doc_start + seg_start..doc_start + seg_end);
            }
        }
        return;
    }

    if glued_left || glued_right {
        return;
    }

    if !should_skip_word(&decoded_full) && !check_word(&decoded_full) {
        out.push(doc_start..doc_start + token.len());
    }
}

const INLINE_FORMAT_HTML_TAGS: &[&str] = &[
    "b", "i", "em", "strong", "s", "del", "strike", "ins", "u", "span", "mark", "sub", "sup",
    "small", "abbr", "cite", "q", "bdi", "bdo", "font",
];

fn no_spell_ending_at(
    no_spell: &[Range<usize>],
    doc_pos: usize,
) -> Option<&Range<usize>> {
    let idx = no_spell.partition_point(|r| r.end < doc_pos);
    no_spell.get(idx).filter(|r| r.end == doc_pos)
}

fn no_spell_starting_at(
    no_spell: &[Range<usize>],
    doc_pos: usize,
) -> Option<&Range<usize>> {
    let idx = no_spell.partition_point(|r| r.start < doc_pos);
    no_spell.get(idx).filter(|r| r.start == doc_pos)
}

fn is_inline_format_gap(gap: &str) -> bool {
    if gap.is_empty() {
        return false;
    }
    let bytes = gap.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b'*' | b'_' | b'~' | b'^') {
            i += 1;
            continue;
        }
        if matches!(bytes[i], b'+' | b'=') && bytes.get(i + 1) == Some(&bytes[i]) {
            i += 2;
            continue;
        }
        if bytes[i] == b'<'
            && let Some(tag_end) = match_inline_format_html_tag(gap, i)
        {
            i = tag_end;
            continue;
        }
        return false;
    }
    true
}

fn match_inline_format_html_tag(
    text: &str,
    start: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    let mut quote = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if matches!(b, b'"' | b'\'') {
            quote = Some(b);
        } else if b == b'<' {
            return None;
        } else if b == b'>' {
            let tag = &text[start..=i];
            let inner = tag.strip_prefix('<')?.strip_suffix('>')?.trim();
            if inner.ends_with('/') {
                return None;
            }
            let rest = inner.strip_prefix('/').map_or(inner, str::trim_start);
            let name_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
                .count();
            if name_len == 0 {
                return None;
            }
            let name = &rest[..name_len];
            if rest
                .as_bytes()
                .get(name_len)
                .is_some_and(|b| !b.is_ascii_whitespace())
            {
                return None;
            }
            return INLINE_FORMAT_HTML_TAGS
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
                .then_some(i + 1);
        }
        i += 1;
    }
    None
}

fn match_leading_apostrophe(
    text: &str,
    pos: usize,
) -> Option<usize> {
    let rest = text.get(pos..)?;
    if let Some(after) = rest.strip_prefix('\'') {
        return Some(text.len() - after.len());
    }
    if let Some(after) = rest.strip_prefix('\u{2019}') {
        return Some(text.len() - after.len());
    }
    if let Some(after) = rest.strip_prefix("\\'") {
        return Some(text.len() - after.len());
    }
    if rest.starts_with('&')
        && let Some((ent_end, decoded)) = match_html_entity(text, pos)
        && is_apostrophe(&decoded)
    {
        return Some(ent_end);
    }
    None
}

fn match_trailing_html_entity(
    text: &str,
    end: usize,
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    if end == 0 || bytes.get(end - 1) != Some(&b';') {
        return None;
    }
    // Search raw bytes because subtracting 34 may land inside a multibyte
    // UTF-8 sequence; finding ASCII `b'&'` guarantees a valid char boundary.
    let min_start = end.saturating_sub(34);
    let amp_rel = bytes[min_start..end].iter().rposition(|&b| b == b'&')?;
    let ent_start = min_start + amp_rel;
    let (ent_end, decoded) = match_html_entity(text, ent_start)?;
    (ent_end == end).then_some((ent_start, decoded))
}

fn match_trailing_apostrophe(
    text: &str,
    end: usize,
) -> Option<usize> {
    let prefix = text.get(..end)?;
    if let Some(before) = prefix.strip_suffix("\\'") {
        return Some(before.len());
    }
    if let Some(before) = prefix.strip_suffix('\'') {
        return Some(before.len());
    }
    if let Some(before) = prefix.strip_suffix('\u{2019}') {
        return Some(before.len());
    }
    if prefix.ends_with(';')
        && let Some((ent_start, decoded)) = match_trailing_html_entity(text, end)
        && is_apostrophe(&decoded)
    {
        return Some(ent_start);
    }
    None
}

fn ends_with_word_item(
    text: &str,
    mut end: usize,
) -> bool {
    while end > 0 {
        if let Some((ent_start, decoded)) = match_trailing_html_entity(text, end) {
            if is_word_grapheme(&decoded) {
                return true;
            }
            if is_combining_entity(&decoded) {
                end = ent_start;
                continue;
            }
            return false;
        }
        return text[..end]
            .graphemes(true)
            .next_back()
            .is_some_and(is_word_grapheme);
    }
    false
}

/// Returns `true` when `token_start` immediately follows an inline formatting
/// delimiter (such as `**` or `</b>`) that splits a single rendered word
/// (for example `**H**ello`, `un*believ*able`, `<b>H</b>ello`, or
/// `**they**'re`).
fn is_glued_left(
    text: &str,
    base: usize,
    no_spell: &[Range<usize>],
    token_start: usize,
) -> bool {
    if let Some(gap) = no_spell_ending_at(no_spell, base + token_start)
        && gap.start >= base
    {
        let gap_start = gap.start - base;
        if is_inline_format_gap(&text[gap_start..token_start])
            && (ends_with_word_item(text, gap_start)
                || match_trailing_apostrophe(text, gap_start)
                    .is_some_and(|before| ends_with_word_item(text, before)))
        {
            return true;
        }
    }
    if let Some(apos_start) = match_trailing_apostrophe(text, token_start)
        && let Some(gap) = no_spell_ending_at(no_spell, base + apos_start)
        && gap.start >= base
    {
        let gap_start = gap.start - base;
        if is_inline_format_gap(&text[gap_start..apos_start])
            && ends_with_word_item(text, gap_start)
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `token_end` is immediately followed by an inline
/// formatting delimiter that continues the same rendered word.
fn is_glued_right(
    text: &str,
    base: usize,
    no_spell: &[Range<usize>],
    token_end: usize,
) -> bool {
    let window_end = base + text.len();
    if let Some(gap) = no_spell_starting_at(no_spell, base + token_end)
        && gap.end <= window_end
    {
        let gap_end = gap.end - base;
        if is_inline_format_gap(&text[token_end..gap_end])
            && (next_is_word_item(text, gap_end)
                || match_leading_apostrophe(text, gap_end)
                    .is_some_and(|after| next_is_word_item(text, after)))
        {
            return true;
        }
    }
    if let Some(after_apos) = match_leading_apostrophe(text, token_end)
        && let Some(gap) = no_spell_starting_at(no_spell, base + after_apos)
        && gap.end <= window_end
    {
        let gap_end = gap.end - base;
        if is_inline_format_gap(&text[after_apos..gap_end]) && next_is_word_item(text, gap_end) {
            return true;
        }
    }
    false
}

fn should_skip_word(word: &str) -> bool {
    let grapheme_count = word.graphemes(true).count();
    // Skip single-letter tokens (common in technical prose, lists, and
    // shortcuts).
    if grapheme_count <= 1 {
        return true;
    }
    // Skip ALL-CAPS acronyms (e.g. HTML, YAML, WYSIWYG, TUI) in cased
    // scripts without skipping uncased scripts such as Hebrew or Arabic.
    let has_alpha = word.chars().any(char::is_alphabetic);
    if !has_alpha {
        return true;
    }
    let has_upper = word.chars().any(char::is_uppercase);
    let all_upper = has_upper && word.chars().all(|c| !c.is_lowercase());
    if all_upper {
        return true;
    }
    // Skip camelCase / PascalCase / mixed-case technical names (e.g. macOS,
    // ImageStore, GitHub, LaTeX): any uppercase letter after the first grapheme
    // when lowercase letters are also present.
    let mut graphemes = word.graphemes(true);
    let _first = graphemes.next();
    graphemes.any(|g| g.chars().any(char::is_uppercase))
}

fn match_bare_url(
    text: &str,
    start: usize,
) -> Option<usize> {
    let rest = &text[start..];
    let matched_scheme = ["https://", "http://", "ftp://", "file://", "mailto:"]
        .iter()
        .any(|scheme| {
            rest.len() >= scheme.len()
                && rest.is_char_boundary(scheme.len())
                && rest[..scheme.len()].eq_ignore_ascii_case(scheme)
        });
    if !matched_scheme {
        return None;
    }
    let mut end = start;
    for (rel, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | ')' | ']') {
            break;
        }
        end = start + rel + ch.len_utf8();
    }
    Some(end)
}

fn match_bare_email(
    text: &str,
    start: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if start >= len || !bytes[start].is_ascii_alphanumeric() {
        return None;
    }
    // Scan local part: ASCII alphanumerics plus `.`, `_`, `%`, `+`, `-`,
    // rejecting leading/trailing dots and consecutive `..`.
    let mut i = start;
    let mut prev_dot = false;
    while i < len {
        let b = bytes[i];
        if b == b'@' {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'%' | b'+' | b'-') {
            prev_dot = false;
            i += 1;
        } else if b == b'.' && !prev_dot {
            prev_dot = true;
            i += 1;
        } else {
            return None;
        }
    }
    if i == start || prev_dot || i >= len || bytes[i] != b'@' {
        return None;
    }
    let domain_start = i + 1;
    let mut j = domain_start;
    let mut label_start = domain_start;
    let mut label_count = 0usize;
    let mut last_label_start = domain_start;
    let mut last_label_end = domain_start;
    while j < len {
        let b = bytes[j];
        if b.is_ascii_alphanumeric() || b == b'-' {
            j += 1;
        } else if b == b'.' {
            if !is_valid_domain_label(&bytes[label_start..j]) {
                break;
            }
            label_count += 1;
            last_label_start = label_start;
            last_label_end = j;
            j += 1;
            label_start = j;
        } else {
            break;
        }
    }
    let domain_end = if is_valid_domain_label(&bytes[label_start..j]) {
        label_count += 1;
        last_label_start = label_start;
        last_label_end = j;
        j
    } else if label_count >= 2 && label_start > domain_start {
        // Trailing sentence period such as `bob@example.com.`.
        label_start - 1
    } else {
        return None;
    };
    if label_count < 2 {
        return None;
    }
    let tld = &bytes[last_label_start..last_label_end];
    if tld.len() < 2 || !tld.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    Some(domain_end)
}

fn is_valid_domain_label(label: &[u8]) -> bool {
    !label.is_empty()
        && label[0].is_ascii_alphanumeric()
        && label[label.len() - 1].is_ascii_alphanumeric()
        && label
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::scan_window;

    fn collect(
        text: &str,
        base: usize,
        no_spell: &[Range<usize>],
        valid: &[&str],
    ) -> Vec<(Range<usize>, String)> {
        scan_window(text, base, no_spell, |word| {
            valid.iter().any(|w| w.eq_ignore_ascii_case(word))
        })
        .into_iter()
        .map(|r| (r.clone(), text[r.start - base..r.end - base].to_string()))
        .collect()
    }

    #[test]
    fn scans_prose_contractions_hyphens_and_skips_technical_tokens() {
        let text = "Helo world! Don't use camelCase, HTML, v2, snake_case, or well-knwon e-mail.";
        let valid = ["world", "don't", "use", "or", "well", "e-mail"];
        let hits = collect(text, 10, &[], &valid);
        assert_eq!(
            hits,
            vec![(10..14, "Helo".into()), (73..78, "knwon".into()),]
        );
    }

    #[test]
    fn skips_urls_emails_entities_and_no_spell_ranges() {
        let text = "Visit https://exmple.com or mail bob@exmple.org, jdoe.smith@example.com, \
                    jdoe+work@sub.example.org. &nbsp; code wrd.\n[Note]: This is wrd prose.\nOk.";
        let code_start = text.find("code").unwrap();
        let no_spell = code_start..code_start + 4;
        let valid = ["visit", "or", "mail", "note", "this", "is", "prose", "ok"];
        let hits = collect(text, 0, std::slice::from_ref(&no_spell), &valid);
        let first_wrd = text.find("wrd").unwrap();
        let second_wrd = text.rfind("wrd").unwrap();
        assert_eq!(
            hits,
            vec![
                (first_wrd..first_wrd + 3, "wrd".into()),
                (second_wrd..second_wrd + 3, "wrd".into()),
            ]
        );
    }

    #[test]
    fn keeps_combining_marks_inside_word_token_ranges() {
        let text = "cafe\u{0301} and re\u{0301}sume\u{0301}x";
        let hits = collect(text, 0, &[], &["cafe\u{0301}", "and"]);
        let bad_start = text.find("re\u{0301}").unwrap();
        assert_eq!(
            hits,
            vec![(bad_start..text.len(), "re\u{0301}sume\u{0301}x".into())]
        );
    }

    #[test]
    fn checks_uncased_scripts_like_hebrew_and_arabic() {
        let text = "\u{05e9}\u{05dc}\u{05d5}\u{05dd} \u{0645}\u{0631}\u{062d}\u{0628}\u{0627} HTML";
        let hits = collect(text, 0, &[], &["\u{05e9}\u{05dc}\u{05d5}\u{05dd}"]);
        let arabic = "\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}";
        let arabic_start = text.find(arabic).unwrap();
        assert_eq!(
            hits,
            vec![(arabic_start..arabic_start + arabic.len(), arabic.into())]
        );
    }

    #[test]
    fn keeps_character_references_and_escaped_punctuation_inside_words() {
        let text = "isn&apos;t isn\\'t well\\-known foo\\_bar clich&eacute; &eacute;cole \
                    foo&nbsp;bar cafe&#x301; well&#45;known well&#45;knwon clich&eacute;x";
        let valid = [
            "isn't",
            "clich\u{00e9}",
            "\u{00e9}cole",
            "foo",
            "bar",
            "cafe\u{0301}",
            "well",
            "known",
        ];
        let hits = collect(text, 0, &[], &valid);
        let knwon_start = text.find("knwon").unwrap();
        let bad_start = text.find("clich&eacute;x").unwrap();
        assert_eq!(
            hits,
            vec![
                (knwon_start..knwon_start + 5, "knwon".into()),
                (bad_start..text.len(), "clich&eacute;x".into()),
            ]
        );
    }

    #[test]
    fn skips_word_fragments_split_by_inline_formatting_but_checks_whole_formatted_words() {
        let text = "**H**ello un*believ*able **helo** **H**ello-wrold";
        let no_spell = vec![
            0..2,   // **
            3..5,   // **
            12..13, // *
            19..20, // *
            25..27, // **
            31..33, // **
            34..36, // **
            37..39, // **
        ];
        let hits = collect(text, 0, &no_spell, &["hello", "world"]);
        let helo = text.find("helo").unwrap();
        let wrold = text.find("wrold").unwrap();
        assert_eq!(
            hits,
            vec![
                (helo..helo + 4, "helo".into()),
                (wrold..wrold + 5, "wrold".into()),
            ]
        );

        // Multibyte UTF-8 text > 34 bytes before `;` and inline formatting must
        // never panic when searching backwards for an HTML entity.
        let unicode = format!("{};**helo**", "\u{00e9}".repeat(20));
        let star1 = unicode.find("**").unwrap();
        let star2 = unicode.rfind("**").unwrap();
        let uni_hits = collect(
            &unicode,
            0,
            &[star1..star1 + 2, star2..star2 + 2],
            &["\u{00e9}".repeat(20).as_str()],
        );
        assert_eq!(uni_hits, vec![(star1 + 2..star2, "helo".into())]);
    }
}
