use std::sync::Arc;

use crate::ast::Inline;
use crate::ast::InlineKind;
use crate::ast::LinkKind;
use crate::span::TextRange;
use crate::text::is_unicode_mark;
use crate::text::is_unicode_whitespace;
use crate::text::replace_nul;

/// O(1) bitset marking byte offsets in a decoded autolink buffer that came
/// from a decoded HTML entity or backslash escape rather than literal `Text`.
/// Allocates nothing when empty.
struct NonLiteralMask {
    words: Vec<u64>,
}

impl NonLiteralMask {
    fn empty() -> Self {
        Self { words: Vec::new() }
    }

    fn set(
        &mut self,
        pos: usize,
    ) {
        let word = pos / 64;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1u64 << (pos % 64);
    }

    fn contains(
        &self,
        pos: usize,
    ) -> bool {
        self.words
            .get(pos / 64)
            .is_some_and(|w| (w & (1u64 << (pos % 64))) != 0)
    }
}

/// Summary of one maximal domain-character run, enabling O(1) validation of
/// any candidate domain start within the run without rescanning.
#[derive(Clone, Copy)]
struct CachedDomainRun {
    run_start: usize,
    run_end: usize,
    trimmed_end: usize,
    eff_end: usize,
    last_dot: Option<usize>,
    prev_dot: Option<usize>,
    /// Index of the second `.` of the last consecutive `..` inside
    /// `run_start..eff_end`.
    last_dot_dot: Option<usize>,
    /// Index of the last `_` inside `run_start..eff_end`.
    last_underscore: Option<usize>,
}

impl CachedDomainRun {
    /// Validates `text[d_start..self.eff_end]` in O(1) per GFM Section 6.9.
    fn validate_at(
        &self,
        bytes: &[u8],
        d_start: usize,
    ) -> Option<usize> {
        if d_start >= self.eff_end || bytes[d_start] == b'.' {
            return None;
        }
        if self.last_dot_dot.is_some_and(|p| d_start <= p) {
            return None;
        }
        let last_dot = self.last_dot?;
        if d_start >= last_dot || last_dot + 1 >= self.eff_end {
            return None;
        }
        if let Some(u) = self.last_underscore {
            let before_start = u < d_start;
            let before_last_two = self.prev_dot.is_some_and(|pd| u < pd);
            if !before_start && !before_last_two {
                return None;
            }
        }
        Some(self.eff_end)
    }
}

/// O(N) caches for GFM Section 6.9 `www.` / `http://` / `https://` URL
/// autolink literal scanning within one contiguous text run.
struct UrlAutolinkCaches {
    cached_word_start: usize,
    cached_word_end: usize,
    cached_word_trim_end: usize,
    entity_cursor: usize,
    cached_domain: Option<CachedDomainRun>,
    pair_balances_ready: bool,
    paren_balance: Vec<isize>,
    bracket_balance: Vec<isize>,
    /// Direct-indexed stop table for `)`: `paren_stops[k]` holds the largest
    /// `end` where a literal `)` stops trimming when `pb[start] ==
    /// paren_stops_base + k`, giving O(1) lookup per candidate URL.
    paren_stops_base: isize,
    paren_stops: Vec<usize>,
    /// Direct-indexed stop table for `]`: `bracket_stops[k]` holds the largest
    /// `end` where a literal `]` stops trimming when `bb[start] ==
    /// bracket_stops_base + k`, giving O(1) lookup per candidate URL.
    bracket_stops_base: isize,
    bracket_stops: Vec<usize>,
}

impl UrlAutolinkCaches {
    fn new() -> Self {
        Self {
            cached_word_start: 0,
            cached_word_end: 0,
            cached_word_trim_end: 0,
            entity_cursor: 0,
            cached_domain: None,
            pair_balances_ready: false,
            paren_balance: Vec::new(),
            bracket_balance: Vec::new(),
            paren_stops_base: 0,
            paren_stops: Vec::new(),
            bracket_stops_base: 0,
            bracket_stops: Vec::new(),
        }
    }

    /// Returns `(word_end, trimmed_end)` for a URL candidate starting at `pos`,
    /// applying exact GFM Section 6.9 trailing punctuation, quote, named
    /// entity, literal `&entity;`, and unbalanced `)`/`]` trimming in O(1) per
    /// candidate after one O(W) scan per word.
    fn word_trim_end_for(
        &mut self,
        text: &str,
        pos: usize,
        named_entities: &[(usize, usize)],
        non_literal: &NonLiteralMask,
    ) -> (usize, usize) {
        if !(pos >= self.cached_word_start && pos < self.cached_word_end) {
            let word_end = scan_word_end(text, pos);
            while self.entity_cursor < named_entities.len()
                && named_entities[self.entity_cursor].1 <= word_end
            {
                self.entity_cursor += 1;
            }
            self.cached_word_start = pos;
            self.cached_word_end = word_end;
            self.pair_balances_ready = false;
            self.paren_stops.clear();
            self.bracket_stops.clear();
            self.cached_word_trim_end = self.compute_word_trim_suffix(
                text,
                pos,
                word_end,
                named_entities,
                self.entity_cursor,
                non_literal,
            );
        }

        let mut trimmed_end = self.cached_word_trim_end;
        if !self.paren_stops.is_empty() || !self.bracket_stops.is_empty() {
            let rel_start = pos - self.cached_word_start;
            if let Some(stop_end) = lookup_stop(
                &self.paren_stops,
                self.paren_stops_base,
                self.paren_balance[rel_start],
            ) {
                trimmed_end = trimmed_end.max(stop_end);
            }
            if let Some(stop_end) = lookup_stop(
                &self.bracket_stops,
                self.bracket_stops_base,
                self.bracket_balance[rel_start],
            ) {
                trimmed_end = trimmed_end.max(stop_end);
            }
        }
        (self.cached_word_end, trimmed_end.max(pos))
    }

    fn ensure_pair_balances(
        &mut self,
        text: &str,
    ) {
        if self.pair_balances_ready {
            return;
        }
        let bytes = &text.as_bytes()[self.cached_word_start..self.cached_word_end];
        self.paren_balance.clear();
        self.bracket_balance.clear();
        self.paren_balance.reserve(bytes.len() + 1);
        self.bracket_balance.reserve(bytes.len() + 1);
        let mut pb = 0isize;
        let mut bb = 0isize;
        self.paren_balance.push(0);
        self.bracket_balance.push(0);
        for &b in bytes {
            match b {
                b'(' => pb += 1,
                b')' => pb -= 1,
                b'[' => bb += 1,
                b']' => bb -= 1,
                _ => {}
            }
            self.paren_balance.push(pb);
            self.bracket_balance.push(bb);
        }
        self.pair_balances_ready = true;
    }

    /// Walks backward once across the cached word's trailing strippable suffix,
    /// recording monotone `paren_stops` / `bracket_stops` so
    /// `word_trim_end_for` reproduces exact GFM 6.9 balanced-delimiter trimming
    /// for any URL start inside the word.
    fn compute_word_trim_suffix(
        &mut self,
        text: &str,
        word_start: usize,
        word_end: usize,
        named_entities: &[(usize, usize)],
        mut entity_cursor: usize,
        non_literal: &NonLiteralMask,
    ) -> usize {
        let bytes = text.as_bytes();
        let mut end = word_end;

        loop {
            if end <= word_start {
                break;
            }
            if let Some(new_end) =
                strip_trailing_named_entity(word_start, end, named_entities, &mut entity_cursor)
            {
                end = new_end;
                continue;
            }
            let last = bytes[end - 1];
            if matches!(
                last,
                b'?' | b'!' | b'.' | b',' | b':' | b'*' | b'_' | b'~' | b'\'' | b'"'
            ) {
                end -= 1;
                continue;
            }
            if last == b')' {
                self.ensure_pair_balances(text);
                let pb = self.paren_balance[end - word_start];
                record_stop(&mut self.paren_stops, &mut self.paren_stops_base, pb, end);
                end -= 1;
                continue;
            }
            if last == b']' {
                self.ensure_pair_balances(text);
                let bb = self.bracket_balance[end - word_start];
                record_stop(
                    &mut self.bracket_stops,
                    &mut self.bracket_stops_base,
                    bb,
                    end,
                );
                end -= 1;
                continue;
            }
            if last == b';' {
                if !non_literal.contains(end - 1) {
                    let mut j = end - 1;
                    while j > word_start
                        && bytes[j - 1].is_ascii_alphanumeric()
                        && !non_literal.contains(j - 1)
                    {
                        j -= 1;
                    }
                    if j > word_start
                        && j < end - 1
                        && bytes[j - 1] == b'&'
                        && !non_literal.contains(j - 1)
                    {
                        end = j - 1;
                        continue;
                    }
                }
                end -= 1;
                continue;
            }
            break;
        }
        end
    }

    /// Returns the cached `CachedDomainRun` covering `domain_start`, computing
    /// it once per maximal Unicode host-character run in O(run_len) time.
    fn domain_run_at(
        &mut self,
        text: &str,
        domain_start: usize,
        trimmed_end: usize,
        word_end: usize,
    ) -> CachedDomainRun {
        if let Some(cached) = self.cached_domain
            && domain_start >= cached.run_start
            && domain_start < cached.run_end
            && cached.run_end <= word_end
            && cached.trimmed_end == trimmed_end
        {
            return cached;
        }

        let bytes = text.as_bytes();
        let mut run_end = domain_start;
        while run_end < word_end {
            let ch = text[run_end..word_end]
                .chars()
                .next()
                .expect("valid utf-8 boundary");
            if is_url_domain_char(ch) {
                run_end += ch.len_utf8();
            } else {
                break;
            }
        }

        // `trimmed_end` is the exact post-trim URL end (accounting for balanced
        // `()` / `[]` including decoded entities like `&lpar;`). When no path
        // or retained suffix follows the domain (`run_end >= trimmed_end`),
        // clamp `eff_end` to `trimmed_end`; when a path or balanced suffix
        // follows (`run_end < trimmed_end`), keep trailing dots in `eff_end` so
        // empty host segments like `https://example.org../file` or
        // `https://a.b..&lpar;)` are rejected.
        let eff_end = if run_end >= trimmed_end {
            trimmed_end.max(domain_start)
        } else {
            run_end
        };

        let mut last_dot = None;
        let mut prev_dot = None;
        let mut last_dot_dot = None;
        let mut last_underscore = None;
        let mut prev_was_dot = false;

        for (idx, &b) in bytes.iter().enumerate().take(eff_end).skip(domain_start) {
            if b == b'.' {
                if prev_was_dot {
                    last_dot_dot = Some(idx);
                }
                prev_dot = last_dot;
                last_dot = Some(idx);
                prev_was_dot = true;
            } else {
                prev_was_dot = false;
                if b == b'_' {
                    last_underscore = Some(idx);
                }
            }
        }

        let run = CachedDomainRun {
            run_start: domain_start,
            run_end,
            trimmed_end,
            eff_end,
            last_dot,
            prev_dot,
            last_dot_dot,
            last_underscore,
        };
        self.cached_domain = Some(run);
        run
    }
}

fn scan_word_end(
    text: &str,
    mut end: usize,
) -> usize {
    let bytes = text.as_bytes();
    while end < bytes.len() {
        if bytes[end] == b'<' {
            break;
        }
        let ch = text[end..].chars().next().expect("valid utf-8 boundary");
        if is_unicode_whitespace(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    end
}

fn strip_trailing_named_entity(
    start: usize,
    end: usize,
    named_entities: &[(usize, usize)],
    entity_cursor: &mut usize,
) -> Option<usize> {
    while *entity_cursor > 0 && named_entities[*entity_cursor - 1].1 > end {
        *entity_cursor -= 1;
    }
    if *entity_cursor > 0 {
        let (e_start, e_end) = named_entities[*entity_cursor - 1];
        if e_end == end && e_start >= start {
            *entity_cursor -= 1;
            return Some(e_start);
        }
    }
    None
}

fn record_stop(
    stops: &mut Vec<usize>,
    base: &mut isize,
    bal: isize,
    end: usize,
) {
    if stops.is_empty() {
        *base = bal;
        stops.push(end);
    } else if bal >= *base + stops.len() as isize {
        let target_len = (bal - *base + 1) as usize;
        stops.resize(target_len, end);
    }
}

fn lookup_stop(
    stops: &[usize],
    base: isize,
    target: isize,
) -> Option<usize> {
    if stops.is_empty() {
        return None;
    }
    if target <= base {
        return Some(stops[0]);
    }
    stops.get((target - base) as usize).copied()
}

/// Returns true if `buf` contains any byte pattern that could trigger a GFM
/// Section 6.9 extended autolink (`www.`, `http://`, `https://`, `ftp://`,
/// `mailto:`, `xmpp:`, or bare email `@`), including escaped or entity-encoded
/// forms.
pub(crate) fn has_extended_autolink_trigger(buf: &str) -> bool {
    buf.contains('@')
        || buf.contains("www.")
        || buf.contains("://")
        || buf.contains('&')
        || (buf.contains('\\')
            && (buf.contains("www")
                || contains_ascii_ignore_case(buf, b"http")
                || contains_ascii_ignore_case(buf, b"ftp")))
}

fn contains_ascii_ignore_case(
    haystack: &str,
    needle: &[u8],
) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn starts_with_ascii_ci(
    haystack: &[u8],
    needle: &[u8],
) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn record_non_literal_entity_bytes(
    decoded: &str,
    base_offset: usize,
    out: &mut NonLiteralMask,
) {
    for (rel, b) in decoded.bytes().enumerate() {
        if b == b'&' || b == b';' || b.is_ascii_alphanumeric() {
            out.set(base_offset + rel);
        }
    }
}

/// Expands all GFM Section 6.9 extended autolinks (`http://`, `https://`,
/// `www.`, `mailto:`, `xmpp:`, and bare emails) across `inlines` strictly
/// AFTER CommonMark link, code span, math span, and emphasis/extension
/// delimiter resolution completes.
///
/// Explicit links and images are never descended into, and runtime stays
/// strictly O(N).
pub(crate) fn expand_extended_autolinks(
    source: &str,
    inlines: &mut Vec<Inline>,
) {
    let mut work: Vec<&mut Vec<Inline>> = vec![inlines];
    while let Some(list) = work.pop() {
        rewrite_autolink_list(source, list);
        for item in list.iter_mut().rev() {
            match &mut item.kind {
                InlineKind::Emphasis { children, .. }
                | InlineKind::Strong { children, .. }
                | InlineKind::Strikethrough { children, .. }
                | InlineKind::Superscript { children }
                | InlineKind::Subscript { children }
                | InlineKind::Insert { children }
                | InlineKind::Highlight { children } => {
                    work.push(children);
                }
                InlineKind::Link { .. }
                | InlineKind::Image { .. }
                | InlineKind::Text
                | InlineKind::Escape { .. }
                | InlineKind::Entity { .. }
                | InlineKind::SoftBreak
                | InlineKind::HardBreak { .. }
                | InlineKind::CodeSpan { .. }
                | InlineKind::FootnoteReference { .. }
                | InlineKind::InlineHtml
                | InlineKind::InlineMath { .. }
                | InlineKind::DisplayMath { .. } => {}
            }
        }
    }
}

fn is_joinable_item(item: &Inline) -> bool {
    match &item.kind {
        InlineKind::Text => true,
        InlineKind::Entity { decoded } => !decoded
            .chars()
            .any(|ch| is_unicode_whitespace(ch) || ch == '<'),
        InlineKind::Escape { ch } => *ch != '<',
        _ => false,
    }
}

fn is_named_entity_raw(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'&'
        && bytes[bytes.len() - 1] == b';'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(u8::is_ascii_alphanumeric)
}

fn rewrite_autolink_list(
    source: &str,
    list: &mut Vec<Inline>,
) {
    let has_trigger = list.iter().any(|item| match &item.kind {
        InlineKind::Text => has_extended_autolink_trigger(item.range.slice(source)),
        InlineKind::Escape { .. } | InlineKind::Entity { .. } => true,
        _ => false,
    });
    if !has_trigger {
        return;
    }

    let old = std::mem::take(list);
    let mut out = Vec::with_capacity(old.len());
    let mut run: Vec<Inline> = Vec::new();
    let mut run_start_allows = true;
    let mut prev_allows = true;

    for item in old {
        if is_joinable_item(&item) {
            if run.is_empty() {
                run_start_allows = prev_allows;
            }
            run.push(item);
            continue;
        }

        if !run.is_empty() {
            flush_autolink_run(source, &mut run, run_start_allows, &mut out);
        }

        prev_allows = match &item.kind {
            InlineKind::SoftBreak
            | InlineKind::HardBreak { .. }
            | InlineKind::Emphasis { .. }
            | InlineKind::Strong { .. }
            | InlineKind::Strikethrough { .. }
            | InlineKind::Subscript { .. } => true,
            InlineKind::Entity { decoded } => decoded
                .chars()
                .next_back()
                .is_some_and(is_url_boundary_char),
            InlineKind::Escape { ch } => is_url_boundary_char(*ch),
            _ => false,
        };
        out.push(item);
    }

    if !run.is_empty() {
        flush_autolink_run(source, &mut run, run_start_allows, &mut out);
    }

    *list = out;
}

enum AutolinkMatchKind {
    Url { prepend_http: bool },
    Direct(String),
}

struct AutolinkMatch {
    start: usize,
    end: usize,
    kind: AutolinkMatchKind,
}

fn flush_autolink_run(
    source: &str,
    run: &mut Vec<Inline>,
    start_allows: bool,
    out: &mut Vec<Inline>,
) {
    // Fast path: single plain `Text` node (zero buffer allocation).
    if run.len() == 1 && matches!(run[0].kind, InlineKind::Text) {
        let item = run.pop().expect("run len is 1");
        let text = item.range.slice(source);
        if !has_decoded_autolink_trigger(text) {
            out.push(item);
            return;
        }
        let empty_non_literal = NonLiteralMask::empty();
        let matches = scan_autolinks_in_text(text, start_allows, &[], &empty_non_literal);
        if matches.is_empty() {
            out.push(item);
            return;
        }
        let base = item.range.start();
        let mut emitted = 0usize;
        for m in matches {
            if m.start > emitted {
                out.push(Inline {
                    range: TextRange::new(base + emitted, base + m.start),
                    kind: InlineKind::Text,
                });
            }
            let dest = match m.kind {
                AutolinkMatchKind::Url { prepend_http } => {
                    let normalized = replace_nul(&text[m.start..m.end]);
                    if prepend_http {
                        format!("http://{normalized}")
                    } else {
                        normalized
                    }
                }
                AutolinkMatchKind::Direct(d) => d,
            };
            let link_range = TextRange::new(base + m.start, base + m.end);
            out.push(Inline {
                range: link_range,
                kind: InlineKind::Link {
                    kind: LinkKind::ExtendedAutolink,
                    label_range: Some(link_range),
                    ref_label_range: None,
                    destination: Arc::from(dest),
                    title: None,
                    children: vec![Inline {
                        range: link_range,
                        kind: InlineKind::Text,
                    }],
                },
            });
            emitted = m.end;
        }
        if emitted < text.len() {
            out.push(Inline {
                range: TextRange::new(base + emitted, base + text.len()),
                kind: InlineKind::Text,
            });
        }
        return;
    }

    // Multi-item run (contiguous `Text`, non-breaking `Entity`, and non-`<`
    // `Escape` items). Entities are stored decoded in `buf` so email domain
    // boundaries and continuations see the rendered characters while preserving
    // exact original `Entity` / `Escape` AST nodes and source ranges.
    let mut buf = String::new();
    let mut offsets: Vec<(usize, usize)> = Vec::with_capacity(run.len());
    let mut named_entities: Vec<(usize, usize)> = Vec::new();
    let mut non_literal = NonLiteralMask::empty();
    for item in run.iter() {
        let start = buf.len();
        match &item.kind {
            InlineKind::Text => {
                buf.push_str(item.range.slice(source));
            }
            InlineKind::Entity { decoded } => {
                record_non_literal_entity_bytes(decoded, start, &mut non_literal);
                buf.push_str(decoded);
                if is_named_entity_raw(item.range.slice(source)) {
                    named_entities.push((start, buf.len()));
                }
            }
            InlineKind::Escape { ch } => {
                if *ch == '&' || *ch == ';' {
                    non_literal.set(start);
                }
                buf.push(*ch);
            }
            _ => unreachable!("non-joinable item in autolink run"),
        }
        offsets.push((start, buf.len()));
    }

    if !has_decoded_autolink_trigger(&buf) {
        out.append(run);
        return;
    }

    let matches = scan_autolinks_in_text(&buf, start_allows, &named_entities, &non_literal);
    if matches.is_empty() {
        out.append(run);
        return;
    }

    let mut emitted = 0usize;
    let mut cursor = 0usize;
    for m in matches {
        if splits_atomic_item(run, &offsets, cursor, m.start, m.end) {
            continue;
        }
        if m.start > emitted {
            slice_run_items(run, &offsets, &mut cursor, emitted, m.start, out);
        }
        let mut children = Vec::new();
        slice_run_items(run, &offsets, &mut cursor, m.start, m.end, &mut children);
        let link_range = TextRange::new(
            children
                .first()
                .expect("non-empty link children")
                .range
                .start(),
            children
                .last()
                .expect("non-empty link children")
                .range
                .end(),
        );
        let dest = match m.kind {
            AutolinkMatchKind::Url { prepend_http } => {
                let normalized = replace_nul(&buf[m.start..m.end]);
                if prepend_http {
                    format!("http://{normalized}")
                } else {
                    normalized
                }
            }
            AutolinkMatchKind::Direct(d) => d,
        };
        out.push(Inline {
            range: link_range,
            kind: InlineKind::Link {
                kind: LinkKind::ExtendedAutolink,
                label_range: Some(link_range),
                ref_label_range: None,
                destination: Arc::from(dest),
                title: None,
                children,
            },
        });
        emitted = m.end;
    }
    if emitted < buf.len() {
        slice_run_items(run, &offsets, &mut cursor, emitted, buf.len(), out);
    }
    run.clear();
}

/// Returns true if `start` or `end` falls strictly inside an indivisible
/// multi-byte `Entity` item so we never emit a half-entity child node.
fn splits_atomic_item(
    run: &[Inline],
    offsets: &[(usize, usize)],
    mut cursor: usize,
    start: usize,
    end: usize,
) -> bool {
    advance_cursor(offsets, &mut cursor, start);
    if cursor < run.len() {
        let (s, e) = offsets[cursor];
        if start > s && start < e && !matches!(run[cursor].kind, InlineKind::Text) {
            return true;
        }
    }
    while cursor < offsets.len() && offsets[cursor].1 < end {
        cursor += 1;
    }
    if cursor < run.len() {
        let (s, e) = offsets[cursor];
        if end > s && end < e && !matches!(run[cursor].kind, InlineKind::Text) {
            return true;
        }
    }
    false
}

fn has_decoded_autolink_trigger(buf: &str) -> bool {
    buf.contains('@') || buf.contains("www.") || buf.contains("://")
}

fn advance_cursor(
    offsets: &[(usize, usize)],
    cursor: &mut usize,
    pos: usize,
) {
    while *cursor < offsets.len() && offsets[*cursor].1 <= pos {
        *cursor += 1;
    }
}

/// Appends the slice `[slice_start, slice_end)` of `run` into `out` in O(1)
/// amortized time per item using a monotonic `cursor`, coalescing immediately
/// adjacent `Text` nodes whose source ranges touch.
fn slice_run_items(
    run: &[Inline],
    offsets: &[(usize, usize)],
    cursor: &mut usize,
    slice_start: usize,
    slice_end: usize,
    out: &mut Vec<Inline>,
) {
    advance_cursor(offsets, cursor, slice_start);
    let mut idx = *cursor;
    while idx < run.len() {
        let (item_start, item_end) = offsets[idx];
        if item_start >= slice_end {
            break;
        }
        let lo = slice_start.max(item_start);
        let hi = slice_end.min(item_end);
        if lo < hi {
            let item = &run[idx];
            match &item.kind {
                InlineKind::Text => {
                    let rel_lo = lo - item_start;
                    let rel_hi = hi - item_start;
                    let range =
                        TextRange::new(item.range.start() + rel_lo, item.range.start() + rel_hi);
                    if let Some(last) = out.last_mut()
                        && matches!(last.kind, InlineKind::Text)
                        && last.range.end() == range.start()
                    {
                        last.range = TextRange::new(last.range.start(), range.end());
                    } else {
                        out.push(Inline {
                            range,
                            kind: InlineKind::Text,
                        });
                    }
                }
                InlineKind::Entity { .. } | InlineKind::Escape { .. } => {
                    out.push(item.clone());
                }
                _ => unreachable!("non-joinable item in autolink run"),
            }
        }
        if item_end <= slice_end {
            idx += 1;
            *cursor = idx;
        } else {
            break;
        }
    }
}

fn scan_autolinks_in_text(
    text: &str,
    start_allows: bool,
    named_entities: &[(usize, usize)],
    non_literal: &NonLiteralMask,
) -> Vec<AutolinkMatch> {
    let bytes = text.as_bytes();
    let has_url = text.contains("www.") || text.contains("://");
    let has_at = text.contains('@');
    let mut url_caches = UrlAutolinkCaches::new();
    let mut email_fail_until = 0usize;
    let mut matches = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let prev_allows = if i == 0 {
            start_allows
        } else {
            text[..i]
                .chars()
                .next_back()
                .is_some_and(is_url_boundary_char)
        };

        if prev_allows {
            if has_url
                && starts_with_url_prefix(text, i)
                && let Some((end, prepend_http)) =
                    try_match_www_or_url(text, i, &mut url_caches, named_entities, non_literal)
            {
                matches.push(AutolinkMatch {
                    start: i,
                    end,
                    kind: AutolinkMatchKind::Url { prepend_http },
                });
                i = end;
                continue;
            }
            if has_at {
                let email_match =
                    if text[i..].starts_with("mailto:") || text[i..].starts_with("xmpp:") {
                        match try_match_protocol_autolink(text, i) {
                            Ok(m) => Some(m),
                            Err(fail_to) => {
                                email_fail_until = email_fail_until.max(fail_to);
                                None
                            }
                        }
                    } else if i >= email_fail_until
                        && (i == 0 || !is_email_local_byte(bytes[i - 1]))
                        && is_email_local_byte(bytes[i])
                    {
                        match try_match_bare_email(text, i) {
                            Ok(m) => Some(m),
                            Err(fail_to) => {
                                email_fail_until = email_fail_until.max(fail_to);
                                None
                            }
                        }
                    } else {
                        None
                    };
                if let Some((end, dest)) = email_match {
                    matches.push(AutolinkMatch {
                        start: i,
                        end,
                        kind: AutolinkMatchKind::Direct(dest),
                    });
                    i = end;
                    continue;
                }
            }
        }

        let ch = text[i..].chars().next().expect("valid utf-8 boundary");
        i += ch.len_utf8();
    }

    matches
}

fn starts_with_url_prefix(
    buf: &str,
    pos: usize,
) -> bool {
    let rest = &buf.as_bytes()[pos..];
    match rest.first().copied() {
        Some(b'w') => rest.starts_with(b"www."),
        Some(b'h' | b'H') => {
            starts_with_ascii_ci(rest, b"http://") || starts_with_ascii_ci(rest, b"https://")
        }
        Some(b'f' | b'F') => starts_with_ascii_ci(rest, b"ftp://"),
        _ => false,
    }
}

/// Returns true if `ch` is a valid character immediately preceding a GFM
/// Section 6.9 `www.` / `http://` / `https://` / `mailto:` / `xmpp:` extended
/// autolink. Strictly excludes `<`.
fn is_url_boundary_char(ch: char) -> bool {
    is_unicode_whitespace(ch) || matches!(ch, '(' | '*' | '_' | '~')
}

/// Returns true if `ch` is a valid host name character in GFM extended URL
/// autolinks (Unicode alphanumeric, `-`, `_`, or `.`).
///
/// Using `char::is_alphanumeric` excludes Unicode format characters such as
/// U+200B (zero-width space), control characters, punctuation, whitespace, and
/// symbols while allowing internationalized alphanumeric host labels.
fn is_url_domain_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')
}

/// Returns true if `ch` is a non-ASCII character (alphanumeric or combining
/// mark) that continues an internationalized domain label after an ASCII
/// prefix, so email autolinks do not match a truncated address such as
/// `alice@shop.cafe` from `alice@shop.cafe\u{301}.example`.
fn is_non_ascii_email_domain_continuation(ch: char) -> bool {
    !ch.is_ascii() && (is_url_domain_char(ch) || is_unicode_mark(ch))
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')
}

/// GFM Section 6.9 limits XMPP resource characters to ASCII alphanumeric, `@`,
/// and `.`.
fn is_xmpp_resource_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.')
}

fn try_match_www_or_url(
    text: &str,
    start: usize,
    caches: &mut UrlAutolinkCaches,
    named_entities: &[(usize, usize)],
    non_literal: &NonLiteralMask,
) -> Option<(usize, bool)> {
    let rest = &text.as_bytes()[start..];
    let (domain_start, prepend_http) = if starts_with_ascii_ci(rest, b"http://") {
        (start + 7, false)
    } else if starts_with_ascii_ci(rest, b"https://") {
        (start + 8, false)
    } else if starts_with_ascii_ci(rest, b"ftp://") {
        (start + 6, false)
    } else if rest.starts_with(b"www.") {
        // Include `www.` in the domain segment count per GFM 6.9 so `www.com`
        // has two segments while `www.` alone is rejected.
        (start, true)
    } else {
        return None;
    };

    let (word_end, end) = caches.word_trim_end_for(text, start, named_entities, non_literal);
    let bytes = text.as_bytes();
    let domain_run = caches.domain_run_at(text, domain_start, end, word_end);
    domain_run.validate_at(bytes, domain_start)?;

    Some((end, prepend_http))
}

/// Matches a GFM Section 6.9 `mailto:` or `xmpp:` protocol autolink (including
/// optional `/resource` on `xmpp:` per GFM examples 633-635).
fn try_match_protocol_autolink(
    text: &str,
    start: usize,
) -> Result<(usize, String), usize> {
    let rest = &text[start..];
    let (email_start, is_xmpp) = if rest.starts_with("mailto:") {
        (start + 7, false)
    } else if rest.starts_with("xmpp:") {
        (start + 5, true)
    } else {
        return Err(0);
    };

    let bytes = text.as_bytes();
    let mut i = email_start;
    while i < bytes.len() && is_email_local_byte(bytes[i]) {
        i += 1;
    }
    if i == email_start || bytes.get(i) != Some(&b'@') {
        return Err(0);
    }
    let domain_start = i + 1;
    let mut j = domain_start;
    while j < bytes.len() && is_email_domain_byte(bytes[j]) {
        j += 1;
    }

    if is_xmpp && bytes.get(j) == Some(&b'/') {
        if !is_valid_email_domain(&text[domain_start..j]) {
            return Err(domain_start);
        }
        let mut r = j + 1;
        while r < bytes.len() && is_xmpp_resource_byte(bytes[r]) {
            r += 1;
        }
        while r > j + 1 && bytes[r - 1] == b'.' {
            r -= 1;
        }
        let end = if r > j + 1 { r } else { j };
        return Ok((end, text[start..end].to_owned()));
    }

    // Reject truncated matches before a second `@` (e.g.
    // `mailto:alice@example.org@host`) per `cmark-gfm`
    // `extensions/autolink.c`.
    if bytes.get(j) == Some(&b'@') {
        return Err(domain_start);
    }

    // Do not accept a truncated ASCII prefix when a non-ASCII host character
    // or combining mark continues the email domain (e.g.
    // `alice@shop.caf\u{e9}.example` or `alice@shop.cafe\u{301}.example`).
    if text[j..]
        .chars()
        .next()
        .is_some_and(is_non_ascii_email_domain_continuation)
    {
        return Err(domain_start);
    }

    while j > domain_start && bytes[j - 1] == b'.' {
        j -= 1;
    }
    if !is_valid_email_domain(&text[domain_start..j]) {
        return Err(domain_start);
    }
    Ok((j, text[start..j].to_owned()))
}

fn try_match_bare_email(
    text: &str,
    start: usize,
) -> Result<(usize, String), usize> {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() && is_email_local_byte(bytes[i]) {
        i += 1;
    }
    if i == start {
        return Err(0);
    }
    if bytes.get(i) != Some(&b'@') {
        return Err(i);
    }
    let domain_start = i + 1;
    let mut j = domain_start;
    while j < bytes.len() && is_email_domain_byte(bytes[j]) {
        j += 1;
    }
    // Reject truncated matches before a second `@` (e.g.
    // `alice@example.org@host`) per `cmark-gfm` `extensions/autolink.c`.
    if bytes.get(j) == Some(&b'@') {
        return Err(domain_start);
    }
    // Reject truncated ASCII prefixes when a non-ASCII host character or
    // combining mark continues the domain (e.g.
    // `alice@shop.caf\u{e9}.example`, `alice@shop.cafe\u{301}.example`, or
    // `alice@ex.caf\u{e9}`).
    if text[j..]
        .chars()
        .next()
        .is_some_and(is_non_ascii_email_domain_continuation)
    {
        return Err(domain_start);
    }
    while j > domain_start && bytes[j - 1] == b'.' {
        j -= 1;
    }
    if !is_valid_email_domain(&text[domain_start..j]) {
        return Err(domain_start);
    }
    let email = &text[start..j];
    Ok((j, format!("mailto:{email}")))
}

fn is_valid_email_domain(domain: &str) -> bool {
    let bytes = domain.as_bytes();
    if bytes.is_empty() || matches!(bytes[bytes.len() - 1], b'-' | b'_') {
        return false;
    }
    domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.split('.').any(str::is_empty)
}
