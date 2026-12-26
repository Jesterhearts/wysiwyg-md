use std::ops::Range;

use crop::Rope;

fn fold_char(ch: char) -> std::char::ToLowercase {
    // Normalize Greek final sigma (U+03C2) to lowercase sigma (U+03C3) so the
    // query and document fold identically regardless of word position.
    let ch = if ch == '\u{03C2}' { '\u{03C3}' } else { ch };
    ch.to_lowercase()
}

fn fold_string(s: &str) -> String {
    s.chars().flat_map(fold_char).collect()
}

fn kmp_table(needle: &[u8]) -> Vec<usize> {
    let mut lps = vec![0; needle.len()];
    let mut len = 0;
    for i in 1..needle.len() {
        while len > 0 && needle[i] != needle[len] {
            len = lps[len - 1];
        }
        if needle[i] == needle[len] {
            len += 1;
            lps[i] = len;
        }
    }
    lps
}

pub fn search(
    text: &Rope,
    query: &str,
    case_sensitive: bool,
) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let lower_query = (!case_sensitive).then(|| fold_string(query));
    let ascii_lps = lower_query
        .as_deref()
        .filter(|q| q.is_ascii())
        .map(|q| kmp_table(q.as_bytes()));
    let mut matches = Vec::new();
    let mut line_buf = String::new();
    let mut lower_buf = String::new();
    let mut boundaries = Vec::new();
    let mut base = 0;
    for raw in text.raw_lines() {
        let raw_len = raw.byte_len();
        let line: &str = {
            let mut chunks = raw.chunks();
            match (chunks.next(), chunks.next()) {
                (Some(only), None) => only,
                _ => {
                    line_buf.clear();
                    for chunk in raw.chunks() {
                        line_buf.push_str(chunk);
                    }
                    line_buf.as_str()
                }
            }
        };
        let body = line.trim_end_matches(['\r', '\n']);
        if case_sensitive {
            for (offset, matched) in body.match_indices(query) {
                matches.push(base + offset..base + offset + matched.len());
            }
        } else {
            let needle = lower_query.as_deref().expect("case-insensitive needle");
            find_case_insensitive(
                body,
                base,
                needle,
                ascii_lps.as_deref(),
                &mut lower_buf,
                &mut boundaries,
                &mut matches,
            );
        }
        base += raw_len;
    }
    matches
}

fn find_case_insensitive(
    line: &str,
    base: usize,
    lower_query: &str,
    ascii_lps: Option<&[usize]>,
    lower_buf: &mut String,
    boundaries: &mut Vec<Option<usize>>,
    matches: &mut Vec<Range<usize>>,
) {
    if line.is_ascii() {
        let Some(lps) = ascii_lps else {
            return;
        };
        let haystack = line.as_bytes();
        let needle = lower_query.as_bytes();
        let len = needle.len();
        if len > haystack.len() {
            return;
        }
        let mut j = 0;
        for (i, &byte) in haystack.iter().enumerate() {
            let b = byte.to_ascii_lowercase();
            while j > 0 && b != needle[j] {
                j = lps[j - 1];
            }
            if b == needle[j] {
                j += 1;
                if j == len {
                    let start = i + 1 - len;
                    matches.push(base + start..base + i + 1);
                    j = 0;
                }
            }
        }
        return;
    }

    // Unicode case folding can change byte lengths (for example, U+0130 expands
    // to "i\u{307}"). Map each lowered character boundary back to the original
    // line so every returned range is a valid slice of the source text.
    lower_buf.clear();
    boundaries.clear();
    for (orig_start, ch) in line.char_indices() {
        boundaries.resize(lower_buf.len() + 1, None);
        boundaries[lower_buf.len()] = Some(orig_start);
        for lc in fold_char(ch) {
            lower_buf.push(lc);
        }
    }
    boundaries.resize(lower_buf.len() + 1, None);
    boundaries[lower_buf.len()] = Some(line.len());

    let mut search_from = 0;
    while let Some(pos) = lower_buf[search_from..].find(lower_query) {
        let start = search_from + pos;
        let end = start + lower_query.len();
        if let (Some(orig_start), Some(orig_end)) = (boundaries[start], boundaries[end]) {
            matches.push(base + orig_start..base + orig_end);
            search_from = end;
        } else {
            let step = lower_buf[start..].chars().next().map_or(1, char::len_utf8);
            search_from = start + step;
        }
    }
}

#[cfg(test)]
mod tests {
    use crop::Rope;

    use super::search;

    #[test]
    fn search_handles_ascii_crlf_and_non_overlapping_matches() {
        let text = "Alpha alpha\r\naaaa\nALPHA";
        let rope = Rope::from(text);
        assert_eq!(search(&rope, "alpha", false), [0..5, 6..11, 18..23]);
        assert_eq!(search(&rope, "alpha", true), vec![6..11]);
        assert_eq!(search(&rope, "aa", false), [13..15, 15..17]);
        assert!(search(&rope, "", false).is_empty());
        assert!(search(&Rope::from(""), "a", false).is_empty());
    }

    #[test]
    fn search_maps_unicode_case_folding_to_exact_source_offsets() {
        // U+0130 (2 bytes) lowercases to "i\u{307}" (3 bytes), U+212A (3 bytes)
        // lowercases to 'k' (1 byte), and Greek final sigma (U+03C2) folds to
        // lowercase sigma (U+03C3).
        let text = "İstanbul i\nCafé CAFÉ\nKelvin kelvin\nΟΣ ος οσ\n界";
        let rope = Rope::from(text);

        let ist = search(&rope, "İst", false);
        assert_eq!(ist.len(), 1);
        assert_eq!(&text[ist[0].clone()], "İst");

        // Searching "i" must not half-match the expanded U+0130 and must find
        // the standalone 'i' and the 'i' in "elvin".
        let i_matches = search(&rope, "i", false);
        let i_slices: Vec<_> = i_matches.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(i_slices, ["i", "i", "i"]);

        let cafe = search(&rope, "café", false);
        assert_eq!(
            cafe.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
            ["Café", "CAFÉ"]
        );
        assert_eq!(
            search(&rope, "CAFÉ", true)
                .iter()
                .map(|r| &text[r.clone()])
                .collect::<Vec<_>>(),
            ["CAFÉ"]
        );

        let kelvin = search(&rope, "kelvin", false);
        assert_eq!(
            kelvin.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
            ["Kelvin", "kelvin"]
        );

        for query in ["ΟΣ", "ος", "οσ"] {
            let greek = search(&rope, query, false);
            assert_eq!(
                greek.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
                ["ΟΣ", "ος", "οσ"],
                "{query}"
            );
        }

        let cjk = search(&rope, "界", false);
        assert_eq!(cjk.len(), 1);
        assert_eq!(&text[cjk[0].clone()], "界");
    }

    #[test]
    fn search_handles_bare_cr_chunk_boundaries_and_pathological_ascii() {
        // Bare CR inside a line does not break search offsets.
        let bare = "foo\rbar\rfoo";
        assert_eq!(search(&Rope::from(bare), "foo", false), [0..3, 8..11]);
        assert_eq!(search(&Rope::from(bare), "bar", false), vec![4..7]);

        // Place a match directly across a rope chunk boundary.
        let mut rope = Rope::from("x".repeat(5000));
        let split = rope.chunks().next().unwrap().len();
        assert!(split > 3 && split < rope.byte_len() - 3);
        rope.replace(split - 3..split + 3, "NEEDLE");
        assert!(rope.chunks().count() > 1);
        let found = search(&rope, "needle", false);
        assert_eq!(found, vec![split - 3..split + 3]);

        // Linear-time KMP avoids quadratic slowdown on repeated characters.
        let line = format!("{}B", "a".repeat(20_000));
        let query = format!("{}b", "a".repeat(2_000));
        let matches = search(&Rope::from(line.as_str()), &query, false);
        assert_eq!(matches, vec![18_000..20_001]);
    }

    #[test]
    fn search_spans_multi_chunk_rope_lines() {
        let prefix = "x".repeat(4000);
        let text = format!("{prefix}needle{prefix}\r\nsecond NEEDLE");
        let rope = Rope::from(text.as_str());
        assert!(rope.chunks().count() > 1);
        let found = search(&rope, "needle", false);
        assert_eq!(found.len(), 2);
        assert_eq!(&text[found[0].clone()], "needle");
        assert_eq!(&text[found[1].clone()], "NEEDLE");
    }
}
