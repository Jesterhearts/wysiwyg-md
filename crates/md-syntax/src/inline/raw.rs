use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::LinkKind;
use crate::doc_tree::green::GreenInlineSpans;
use crate::doc_tree::green::InlineNodeKind;
use crate::inline::segment::SegmentInput;
use crate::options::Options;
use crate::span::TextRange;
use crate::text::decode_entity;
use crate::text::is_unicode_whitespace;
use crate::text::replace_nul;

/// One unescaped `$` run recorded for O(N) math span matching.
#[derive(Clone, Copy)]
struct DollarRun {
    pos: usize,
    can_close_inline: bool,
}

/// Cached search interval for a fixed raw-HTML closing delimiter (`-->`, `?>`,
/// `>`, or `]]>`), safe under out-of-order speculative probes.
#[derive(Clone, Copy)]
enum NeedleCache {
    Empty,
    /// First match at or after `from` is at byte offset `at`.
    Found {
        from: usize,
        at: usize,
    },
    /// No match starts at or after byte offset `from`.
    NoneAfter(usize),
}

/// Lazy O(N) caches for raw inline constructs (code spans, math spans, and
/// multi-character raw HTML constructs) so unmatched openers never degrade to
/// quadratic rescanning.
pub(crate) struct RawCaches {
    backtick_runs: Option<HashMap<usize, (Vec<usize>, usize)>>,
    math_indexed: bool,
    dollar_runs: Vec<DollarRun>,
    inline_math_cursor: usize,
    display_math_runs: Vec<usize>,
    display_math_cursor: usize,
    no_dquote_after: usize,
    no_squote_after: usize,
    no_gt_after: usize,
    next_comment_close: NeedleCache,
    next_pi_close: NeedleCache,
    next_decl_close: NeedleCache,
    next_cdata_close: NeedleCache,
}

impl RawCaches {
    pub(crate) fn new() -> Self {
        Self {
            backtick_runs: None,
            math_indexed: false,
            dollar_runs: Vec::new(),
            inline_math_cursor: 0,
            display_math_runs: Vec::new(),
            display_math_cursor: 0,
            no_dquote_after: usize::MAX,
            no_squote_after: usize::MAX,
            no_gt_after: usize::MAX,
            next_comment_close: NeedleCache::Empty,
            next_pi_close: NeedleCache::Empty,
            next_decl_close: NeedleCache::Empty,
            next_cdata_close: NeedleCache::Empty,
        }
    }

    fn ensure_backtick_index(
        &mut self,
        buf: &str,
    ) -> &mut HashMap<usize, (Vec<usize>, usize)> {
        self.backtick_runs.get_or_insert_with(|| {
            let mut m: HashMap<usize, (Vec<usize>, usize)> = HashMap::new();
            let bytes = buf.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let start = i;
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                    m.entry(i - start).or_default().0.push(start);
                } else {
                    i += 1;
                }
            }
            m
        })
    }

    /// Finds the byte offset of the next backtick run of exact length `ticks`
    /// starting strictly after `after_pos`.
    fn next_backtick_run(
        &mut self,
        buf: &str,
        ticks: usize,
        after_pos: usize,
    ) -> Option<usize> {
        let map = self.ensure_backtick_index(buf);
        let (positions, cursor) = map.get_mut(&ticks)?;
        while *cursor < positions.len() && positions[*cursor] <= after_pos {
            *cursor += 1;
        }
        positions.get(*cursor).copied()
    }

    /// Finds the next backtick run of exact length `ticks` strictly after
    /// `after_pos` without mutating the forward cursor.
    fn peek_backtick_run(
        &mut self,
        buf: &str,
        ticks: usize,
        after_pos: usize,
    ) -> Option<usize> {
        let map = self.ensure_backtick_index(buf);
        let (positions, _) = map.get(&ticks)?;
        let idx = positions.partition_point(|&p| p <= after_pos);
        positions.get(idx).copied()
    }

    fn ensure_math_index(
        &mut self,
        buf: &str,
    ) {
        if self.math_indexed {
            return;
        }
        self.math_indexed = true;
        let bytes = buf.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 < bytes.len() && matches!(bytes[i + 1], b'\\' | b'$') {
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'$' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'$' {
                    i += 1;
                }
                let run_len = i - start;
                // Any unescaped `$` run can close a preceding inline math span
                // with its first `$` as long as it is not preceded by
                // whitespace and the byte immediately after that first `$` is
                // not an ASCII digit (leaving remaining `$` bytes in the run
                // for an adjacent math opener such as `$x$$y$` or `$x$$$y$$`).
                let prev_is_ws = buf[..start]
                    .chars()
                    .next_back()
                    .is_none_or(is_unicode_whitespace);
                let next_is_digit = bytes.get(start + 1).is_some_and(u8::is_ascii_digit);
                let can_close_inline = !prev_is_ws && !next_is_digit;
                self.dollar_runs.push(DollarRun {
                    pos: start,
                    can_close_inline,
                });
                if run_len >= 2 {
                    self.display_math_runs.push(start);
                }
            } else {
                i += 1;
            }
        }
    }

    fn next_display_math_close(
        &mut self,
        buf: &str,
        after_pos: usize,
    ) -> Option<usize> {
        self.ensure_math_index(buf);
        while self.display_math_cursor < self.display_math_runs.len()
            && self.display_math_runs[self.display_math_cursor] <= after_pos
        {
            self.display_math_cursor += 1;
        }
        self.display_math_runs
            .get(self.display_math_cursor)
            .copied()
    }

    /// Returns the closing `$` offset for an inline math opener at `open_pos`
    /// only if the very next unescaped `$` run is a valid single-`$` closer.
    ///
    /// Never skips over intervening unescaped `$` runs so currency expressions
    /// like `$5 to $10. Solve $x$.` leave prices literal and still parse `$x$`.
    fn next_inline_math_close(
        &mut self,
        buf: &str,
        open_pos: usize,
    ) -> Option<usize> {
        self.ensure_math_index(buf);
        while self.inline_math_cursor < self.dollar_runs.len()
            && self.dollar_runs[self.inline_math_cursor].pos <= open_pos
        {
            self.inline_math_cursor += 1;
        }
        let next = self.dollar_runs.get(self.inline_math_cursor)?;
        if next.can_close_inline && next.pos > open_pos + 1 {
            Some(next.pos)
        } else {
            None
        }
    }

    fn peek_display_math_close(
        &mut self,
        buf: &str,
        after_pos: usize,
    ) -> Option<usize> {
        self.ensure_math_index(buf);
        let idx = self.display_math_runs.partition_point(|&p| p <= after_pos);
        self.display_math_runs.get(idx).copied()
    }

    fn peek_inline_math_close(
        &mut self,
        buf: &str,
        open_pos: usize,
    ) -> Option<usize> {
        self.ensure_math_index(buf);
        let idx = self.dollar_runs.partition_point(|r| r.pos <= open_pos);
        let next = self.dollar_runs.get(idx)?;
        if next.can_close_inline && next.pos > open_pos + 1 {
            Some(next.pos)
        } else {
            None
        }
    }
}

/// Returns true if inline scanning of a candidate footnote label
/// `buf[start..close_pos]` (which contains no unescaped `[`, `]`, whitespace,
/// or newlines) will actually reach `close_pos` without a code span, math
/// span, angle autolink, or raw HTML construct consuming `close_pos` (or, for
/// non-image links, deactivating the enclosing `[` opener).
pub(crate) fn can_inline_reach_close_bracket(
    buf: &str,
    start: usize,
    close_pos: usize,
    is_image: bool,
    caches: &mut RawCaches,
    options: Options,
) -> bool {
    let bytes = buf.as_bytes();
    let mut pos = start;

    while pos < close_pos {
        match bytes[pos] {
            b'\\' => {
                if pos + 1 < close_pos && bytes[pos + 1].is_ascii_punctuation() {
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            b'`' => {
                let mut end = pos;
                while end < bytes.len() && bytes[end] == b'`' {
                    end += 1;
                }
                let ticks = end - pos;
                if let Some(close_start) = caches.peek_backtick_run(buf, ticks, end - 1) {
                    let span_end = close_start + ticks;
                    if span_end > close_pos {
                        return false;
                    }
                    pos = span_end;
                } else {
                    pos = end;
                }
            }
            b'$' if options.math => {
                let mut end = pos;
                while end < bytes.len() && bytes[end] == b'$' {
                    end += 1;
                }
                let run_len = end - pos;
                let matched_end = if run_len == 2 {
                    caches
                        .peek_display_math_close(buf, end)
                        .filter(|&c| c > end)
                        .map(|c| c + 2)
                } else if run_len == 1 {
                    if buf[end..]
                        .chars()
                        .next()
                        .is_some_and(|c| !is_unicode_whitespace(c))
                    {
                        caches
                            .peek_inline_math_close(buf, end - 1)
                            .filter(|&c| c > end)
                            .map(|c| c + 1)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(span_end) = matched_end {
                    if span_end > close_pos {
                        return false;
                    }
                    pos = span_end;
                } else {
                    pos = end;
                }
            }
            b'<' => {
                if let Some(span_end) = peek_angle_autolink_end(buf, pos, caches) {
                    // Angle autolinks deactivate enclosing non-image `[`
                    // openers (CommonMark 6.3), preventing a link from forming.
                    if !is_image || span_end > close_pos {
                        return false;
                    }
                    pos = span_end;
                    continue;
                }
                if let Some(span_end) = scan_inline_html(buf, pos, caches) {
                    if span_end > close_pos {
                        return false;
                    }
                    pos = span_end;
                } else {
                    pos += 1;
                }
            }
            _ => {
                pos += 1;
            }
        }
    }

    true
}

fn peek_angle_autolink_end(
    buf: &str,
    pos: usize,
    caches: &mut RawCaches,
) -> Option<usize> {
    if pos >= caches.no_gt_after {
        return None;
    }
    let bytes = buf.as_bytes();
    if bytes.get(pos) != Some(&b'<') {
        return None;
    }
    let mut i = pos + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'>' {
            break;
        }
        if (b <= 0x20 && b != 0x00) || b == 0x7F || b == b'<' {
            return None;
        }
        i += 1;
    }
    if bytes.get(i) != Some(&b'>') {
        caches.no_gt_after = caches.no_gt_after.min(pos);
        return None;
    }
    let inner = &buf[pos + 1..i];
    if is_valid_uri_autolink(inner) || is_valid_email_autolink(inner) {
        Some(i + 1)
    } else {
        None
    }
}

/// Result of scanning a code span at `pos`.
pub(crate) struct CodeSpanMatch {
    pub ticks: usize,
    pub content_range: TextRange,
    pub value: String,
    pub end_pos: usize,
}

/// Attempts to parse a CommonMark 6.1 code span starting at `pos` (where
/// `buf[pos] == '`'`).
///
/// Returns `(ticks_run_len, Some(match))` on success, or `(ticks_run_len,
/// None)` when no matching closing backtick run exists (the entire run must
/// then be emitted as literal text).
pub(crate) fn scan_code_span(
    input: &SegmentInput<'_>,
    pos: usize,
    caches: &mut RawCaches,
) -> (usize, Option<CodeSpanMatch>) {
    let buf = input.as_str();
    let bytes = buf.as_bytes();
    let mut end = pos;
    while end < bytes.len() && bytes[end] == b'`' {
        end += 1;
    }
    let ticks = end - pos;
    let Some(close_start) = caches.next_backtick_run(buf, ticks, end - 1) else {
        return (ticks, None);
    };

    let raw_inner = &buf[end..close_start];
    let mut value = normalize_code_span_value(raw_inner);
    if value.len() >= 2
        && value.starts_with(' ')
        && value.ends_with(' ')
        && value.bytes().any(|b| b != b' ')
    {
        value.pop();
        value.remove(0);
    }
    let open_end = input.map_offset(pos, false) + ticks;
    let close_start_src = input.map_offset(close_start, false);
    let content_range = TextRange::new(open_end, close_start_src.max(open_end));
    (
        ticks,
        Some(CodeSpanMatch {
            ticks,
            content_range,
            value,
            end_pos: close_start + ticks,
        }),
    )
}

fn normalize_code_span_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                out.push(' ');
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                out.push(' ');
                i += 1;
            }
            0 => {
                out.push('\u{FFFD}');
                i += 1;
            }
            _ => {
                let ch = raw[i..].chars().next().expect("valid utf-8 boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// Attempts to parse an inline (`$...$`) or display (`$$...$$`) LaTeX math span
/// starting at `pos` (where `buf[pos] == '$'`).
///
/// Returns `(run_len, Some((kind, end_pos)))` on match or `(run_len, None)`
/// when the `$` run should be emitted as literal text.
pub(crate) fn scan_math_span(
    input: &SegmentInput<'_>,
    pos: usize,
    caches: &mut RawCaches,
) -> (usize, Option<(InlineNodeKind, usize)>) {
    let buf = input.as_str();
    let bytes = buf.as_bytes();
    let mut end = pos;
    while end < bytes.len() && bytes[end] == b'$' {
        end += 1;
    }
    let run_len = end - pos;

    if run_len == 2 {
        let Some(close_start) = caches.next_display_math_close(buf, end) else {
            return (run_len, None);
        };
        let raw = &buf[end..close_start];
        if raw.is_empty() {
            return (run_len, None);
        }
        let latex = Arc::from(replace_nul(raw));
        return (
            run_len,
            Some((InlineNodeKind::DisplayMath { latex }, close_start + 2)),
        );
    }

    if run_len == 1 {
        // Opening `$` cannot be followed by whitespace or newline (`$ 5`,
        // `$\u{00A0}5`).
        if buf[end..].chars().next().is_none_or(is_unicode_whitespace) {
            return (run_len, None);
        }
        let Some(close_start) = caches.next_inline_math_close(buf, end - 1) else {
            return (run_len, None);
        };
        let raw = &buf[end..close_start];
        if raw.is_empty() {
            return (run_len, None);
        }
        let latex = Arc::from(replace_nul(raw));
        return (
            run_len,
            Some((InlineNodeKind::InlineMath { latex }, close_start + 1)),
        );
    }

    (run_len, None)
}

/// Attempts to parse an HTML named or numeric character reference at `pos`
/// (where `buf[pos] == '&'`).
pub(crate) fn scan_entity(
    buf: &str,
    pos: usize,
) -> Option<(String, usize)> {
    let (decoded, len) = decode_entity(&buf[pos..])?;
    Some((decoded, pos + len))
}

/// Parsed CommonMark 6.5 angle-bracket URI or email autolink.
pub(crate) struct AngleAutolinkMatch {
    pub kind: InlineNodeKind,
    pub spans: GreenInlineSpans,
    pub children: Vec<(TextRange, InlineNodeKind)>,
    pub end_pos: usize,
}

/// Attempts to parse a CommonMark 6.5 angle-bracket URI or email autolink
/// starting at `pos` (where `buf[pos] == '<'`).
pub(crate) fn scan_angle_autolink(
    input: &SegmentInput<'_>,
    pos: usize,
    caches: &mut RawCaches,
) -> Option<AngleAutolinkMatch> {
    if pos >= caches.no_gt_after {
        return None;
    }
    let buf = input.as_str();
    let bytes = buf.as_bytes();
    if bytes.get(pos) != Some(&b'<') {
        return None;
    }

    // Find closing `>` before any disallowed byte (`<= 0x20` except NUL per
    // CommonMark 2.3, `0x7F`, `<`).
    let mut i = pos + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'>' {
            break;
        }
        if (b <= 0x20 && b != 0x00) || b == 0x7F || b == b'<' {
            return None;
        }
        i += 1;
    }
    if bytes.get(i) != Some(&b'>') {
        caches.no_gt_after = caches.no_gt_after.min(pos);
        return None;
    }
    let inner = &buf[pos + 1..i];
    let open_lt = input.map_offset(pos, false);
    let close_gt = input.map_offset(i, false);
    let inner_range = TextRange::new(open_lt + 1, close_gt.max(open_lt + 1));

    if is_valid_uri_autolink(inner) {
        let (destination, children) = decode_uri_autolink(input, pos + 1, i);
        return Some(AngleAutolinkMatch {
            kind: InlineNodeKind::Link {
                kind: LinkKind::Autolink,
                destination: Arc::from(destination),
                title: None,
            },
            spans: GreenInlineSpans::LinkLike {
                label_range: Some(inner_range),
                ref_label_range: None,
            },
            children,
            end_pos: i + 1,
        });
    }

    if is_valid_email_autolink(inner) {
        return Some(AngleAutolinkMatch {
            kind: InlineNodeKind::Link {
                kind: LinkKind::EmailAutolink,
                destination: Arc::from(format!("mailto:{inner}")),
                title: None,
            },
            spans: GreenInlineSpans::LinkLike {
                label_range: Some(inner_range),
                ref_label_range: None,
            },
            children: input.build_autolink_children(pos + 1, i),
            end_pos: i + 1,
        });
    }

    None
}

/// Decodes HTML character references in an angle-bracket URI autolink per
/// CommonMark 2.5 while keeping backslash escapes literal and preserving exact
/// source ranges for both text pieces and decoded entity children.
fn decode_uri_autolink(
    input: &SegmentInput<'_>,
    start: usize,
    end: usize,
) -> (String, Vec<(TextRange, InlineNodeKind)>) {
    let buf = input.as_str();
    let inner = &buf[start..end];
    if !inner.contains('&') {
        return (
            replace_nul(inner),
            input.build_autolink_children(start, end),
        );
    }

    let mut dest = String::with_capacity(inner.len());
    let mut children = Vec::new();
    let mut text_start = start;
    let mut cursor = start;

    while cursor < end {
        let Some(rel_amp) = buf[cursor..end].find('&') else {
            break;
        };
        let amp_pos = cursor + rel_amp;
        if let Some((decoded, entity_end)) = scan_entity(buf, amp_pos)
            && entity_end <= end
        {
            if amp_pos > text_start {
                dest.push_str(&replace_nul(&buf[text_start..amp_pos]));
                children.extend(input.build_autolink_children(text_start, amp_pos));
            }
            dest.push_str(&decoded);
            children.push((
                input.map_range(amp_pos, entity_end),
                InlineNodeKind::Entity {
                    decoded: Arc::from(decoded),
                },
            ));
            text_start = entity_end;
            cursor = entity_end;
        } else {
            cursor = amp_pos + 1;
        }
    }

    if text_start < end {
        dest.push_str(&replace_nul(&buf[text_start..end]));
        children.extend(input.build_autolink_children(text_start, end));
    }
    (dest, children)
}

fn is_valid_uri_autolink(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    let Some(colon) = bytes.iter().position(|&b| b == b':') else {
        return false;
    };
    if !(2..=32).contains(&colon) || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes[1..colon]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn is_valid_email_autolink(inner: &str) -> bool {
    let Some((local, domain)) = inner.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if !local.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'.' | b'!'
                    | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'/'
                    | b'='
                    | b'?'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'{'
                    | b'|'
                    | b'}'
                    | b'~'
                    | b'-'
            )
    }) {
        return false;
    }
    for label in domain.split('.') {
        let lb = label.as_bytes();
        if lb.is_empty() || lb.len() > 63 {
            return false;
        }
        if !lb[0].is_ascii_alphanumeric() || !lb[lb.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !lb.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-') {
            return false;
        }
    }
    true
}

/// Attempts to parse a CommonMark 6.6 raw inline HTML construct (open tag,
/// closing tag, HTML comment, processing instruction, declaration, or CDATA)
/// starting at `pos` (where `buf[pos] == '<'`).
pub(crate) fn scan_inline_html(
    buf: &str,
    pos: usize,
    caches: &mut RawCaches,
) -> Option<usize> {
    if pos >= caches.no_gt_after {
        return None;
    }
    let bytes = buf.as_bytes();
    if bytes.get(pos) != Some(&b'<') {
        return None;
    }
    let rest = &buf[pos..];

    // HTML comment: `<!-->`, `<!--->`, or `<!-- ... -->` per CommonMark 0.31.2.
    if rest.starts_with("<!--") {
        if rest.starts_with("<!-->") {
            return Some(pos + 5);
        }
        if rest.starts_with("<!--->") {
            return Some(pos + 6);
        }
        let search_from = pos + 4;
        let close = find_cached_needle(buf, search_from, "-->", &mut caches.next_comment_close)?;
        return Some(close + 3);
    }

    // Processing instruction: `<? ... ?>`.
    if rest.starts_with("<?") {
        let close = find_cached_needle(buf, pos + 2, "?>", &mut caches.next_pi_close)?;
        return Some(close + 2);
    }

    // CDATA section: `<![CDATA[ ... ]]>`.
    if rest.starts_with("<![CDATA[") {
        let close = find_cached_needle(buf, pos + 9, "]]>", &mut caches.next_cdata_close)?;
        return Some(close + 3);
    }

    // Declaration: `<!` followed by an ASCII letter and up to `>`.
    if rest.starts_with("<!") && bytes.get(pos + 2).is_some_and(u8::is_ascii_alphabetic) {
        let close = find_cached_needle(buf, pos + 3, ">", &mut caches.next_decl_close)?;
        return Some(close + 1);
    }

    // Closing tag: `</tagname [ws]* >`.
    if bytes.get(pos + 1) == Some(&b'/') {
        let mut i = pos + 2;
        if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'>') {
            return Some(i + 1);
        }
        return None;
    }

    // Open tag: `<tagname [ws attr]* [ws]? /? >`.
    scan_inline_open_tag(buf, pos, caches)
}

fn find_cached_needle(
    buf: &str,
    from: usize,
    needle: &str,
    cache: &mut NeedleCache,
) -> Option<usize> {
    match *cache {
        NeedleCache::Found { from: c_from, at } if from >= c_from && from <= at => {
            return Some(at);
        }
        NeedleCache::NoneAfter(c_from) if from >= c_from => {
            return None;
        }
        NeedleCache::Found { from: c_from, at } if from < c_from => {
            // Only the gap before `c_from` (allowing matches that start before
            // `c_from` and overlap it) can contain an earlier occurrence.
            let end =
                ceil_char_boundary(buf, c_from.saturating_add(needle.len().saturating_sub(1)));
            if let Some(rel) = buf[from..end].find(needle) {
                let found = from + rel;
                *cache = NeedleCache::Found { from, at: found };
                return Some(found);
            }
            *cache = NeedleCache::Found { from, at };
            return Some(at);
        }
        NeedleCache::NoneAfter(c_from) if from < c_from => {
            let end =
                ceil_char_boundary(buf, c_from.saturating_add(needle.len().saturating_sub(1)));
            if let Some(rel) = buf[from..end].find(needle) {
                let found = from + rel;
                *cache = NeedleCache::Found { from, at: found };
                return Some(found);
            }
            *cache = NeedleCache::NoneAfter(from);
            return None;
        }
        _ => {}
    }

    if let Some(rel) = buf[from..].find(needle) {
        let found = from + rel;
        *cache = NeedleCache::Found { from, at: found };
        Some(found)
    } else {
        *cache = NeedleCache::NoneAfter(from);
        None
    }
}

fn ceil_char_boundary(
    s: &str,
    index: usize,
) -> usize {
    let mut end = index.min(s.len());
    while end < s.len() && !s.is_char_boundary(end) {
        end += 1;
    }
    end
}

fn scan_inline_open_tag(
    buf: &str,
    pos: usize,
    caches: &mut RawCaches,
) -> Option<usize> {
    let bytes = buf.as_bytes();
    let mut i = pos + 1;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    i += 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }

    loop {
        let ws_start = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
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
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
                i += 1;
            }
            match bytes.get(i).copied() {
                Some(b'"') => {
                    let q_start = i + 1;
                    if q_start >= caches.no_dquote_after {
                        return None;
                    }
                    let Some(rel) = buf[q_start..].find('"') else {
                        caches.no_dquote_after = caches.no_dquote_after.min(q_start);
                        return None;
                    };
                    i = q_start + rel + 1;
                }
                Some(b'\'') => {
                    let q_start = i + 1;
                    if q_start >= caches.no_squote_after {
                        return None;
                    }
                    let Some(rel) = buf[q_start..].find('\'') else {
                        caches.no_squote_after = caches.no_squote_after.min(q_start);
                        return None;
                    };
                    i = q_start + rel + 1;
                }
                Some(_) => {
                    let val_start = i;
                    while i < bytes.len()
                        && !matches!(
                            bytes[i],
                            b' ' | b'\t' | b'\n' | b'"' | b'\'' | b'=' | b'<' | b'>' | b'`'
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
