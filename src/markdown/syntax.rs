use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use md_syntax::CodeLines;
use md_syntax::NodeId;
use md_syntax::TextRange;
use md_syntax::TextSource;
use syntect::easy::ScopeRangeIterator;
use syntect::parsing::ParseState;
use syntect::parsing::Scope;
use syntect::parsing::ScopeStack;
use syntect::parsing::SyntaxReference;
use syntect::parsing::SyntaxSet;

use super::Index;
use super::Style;
use crate::theme::SyntaxToken;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Maximum byte size of a code block or frontmatter body eligible for syntect
/// highlighting. Larger blocks render uncolored so opening or scrolling across
/// multi-megabyte fences stays fast and bounded in memory.
pub(super) const MAX_HIGHLIGHT_CODE_BYTES: usize = 256 * 1024;

/// Maximum memory retained across cached syntax-highlight entries.
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of entries retained in [`SyntaxCache`].
const MAX_CACHE_ENTRIES: usize = 4096;

/// Estimated fixed per-entry memory overhead (map slot + heap/Arc headers) for
/// [`SyntaxCache`].
const SYNTAX_ENTRY_OVERHEAD: usize =
    std::mem::size_of::<((&'static str, String), Arc<[TokenRun]>)>() + 64;

/// Maximum memory retained across `NodeId`-keyed source-mapped fence runs.
const MAX_NODE_RUNS_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of `NodeId`-keyed entries retained in [`SyntaxCache`].
const MAX_NODE_RUNS_ENTRIES: usize = 4096;

/// Estimated fixed per-entry memory overhead for `node_runs`.
const NODE_RUNS_OVERHEAD: usize = std::mem::size_of::<(NodeId, Arc<[TokenRun]>)>() + 64;

#[derive(Clone, Copy)]
struct TokenRun {
    start: usize,
    end: usize,
    token: SyntaxToken,
}

#[derive(Default)]
struct SyntaxCacheInner {
    entries: HashMap<(&'static str, String), Arc<[TokenRun]>>,
    bytes: usize,
    /// Source-mapped syntax token runs keyed by immutable green `NodeId` with
    /// offsets relative to the node's start byte. Untouched code fences and
    /// frontmatter blocks keep the same `NodeId` across edits, shifts, undo,
    /// and redo, so scrolling large fences slices directly with zero offset
    /// shifting.
    node_runs: HashMap<NodeId, Arc<[TokenRun]>>,
    node_runs_bytes: usize,
}

/// Shared bounded cache of theme-independent syntax token runs keyed by
/// `(syntax_name, normalized_code)` and immutable green `NodeId`.
#[derive(Clone, Default)]
pub struct SyntaxCache(Arc<Mutex<SyntaxCacheInner>>);

impl SyntaxCache {
    fn get_node_runs(
        &self,
        id: NodeId,
    ) -> Option<Arc<[TokenRun]>> {
        let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.node_runs.get(&id).map(Arc::clone)
    }

    fn insert_node_runs(
        &self,
        id: NodeId,
        rel_runs: Arc<[TokenRun]>,
    ) {
        let entry_bytes = NODE_RUNS_OVERHEAD + std::mem::size_of_val(&*rel_runs);
        if entry_bytes > MAX_NODE_RUNS_BYTES {
            return;
        }
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if guard.node_runs.contains_key(&id) {
            return;
        }
        if guard.node_runs.len() >= MAX_NODE_RUNS_ENTRIES
            || guard.node_runs_bytes.saturating_add(entry_bytes) > MAX_NODE_RUNS_BYTES
        {
            guard.node_runs.clear();
            guard.node_runs_bytes = 0;
        }
        guard.node_runs_bytes = guard.node_runs_bytes.saturating_add(entry_bytes);
        guard.node_runs.insert(id, rel_runs);
    }

    fn get_or_parse(
        &self,
        syntax: &'static SyntaxReference,
        mut code: String,
    ) -> Arc<[TokenRun]> {
        code.shrink_to_fit();
        let key = (syntax.name.as_str(), code);
        {
            let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(runs) = guard.entries.get(&key) {
                return Arc::clone(runs);
            }
        }
        let runs: Arc<[TokenRun]> = parse_runs(syntax, &key.1).into();
        let entry_bytes = SYNTAX_ENTRY_OVERHEAD + key.1.capacity() + std::mem::size_of_val(&*runs);
        if entry_bytes <= MAX_CACHE_BYTES {
            let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if !guard.entries.contains_key(&key) {
                if guard.entries.len() >= MAX_CACHE_ENTRIES
                    || guard.bytes.saturating_add(entry_bytes) > MAX_CACHE_BYTES
                {
                    guard.entries.clear();
                    guard.bytes = 0;
                }
                guard.bytes = guard.bytes.saturating_add(entry_bytes);
                guard.entries.insert(key, Arc::clone(&runs));
            }
        }
        runs
    }
}

static PRIMARY_SCOPES: LazyLock<Vec<(Scope, SyntaxToken)>> = LazyLock::new(|| {
    [
        ("comment", SyntaxToken::Comment),
        ("string", SyntaxToken::String),
        ("constant.character.escape", SyntaxToken::ConstantEscape),
        ("constant.numeric", SyntaxToken::ConstantNumeric),
        ("constant.language.boolean", SyntaxToken::ConstantBoolean),
        ("constant", SyntaxToken::Constant),
        ("keyword.operator", SyntaxToken::KeywordOperator),
        ("keyword.control", SyntaxToken::KeywordControl),
        ("keyword", SyntaxToken::Keyword),
        ("storage.type", SyntaxToken::StorageType),
        ("storage.modifier", SyntaxToken::StorageModifier),
        ("storage", SyntaxToken::Storage),
        ("entity.name.function", SyntaxToken::Function),
        ("support.function", SyntaxToken::Function),
        ("entity.name.type", SyntaxToken::Type),
        ("entity.name.struct", SyntaxToken::Type),
        ("entity.name.enum", SyntaxToken::Type),
        ("entity.name.trait", SyntaxToken::Type),
        ("entity.name.class", SyntaxToken::Type),
        ("entity.name.interface", SyntaxToken::Type),
        ("support.type", SyntaxToken::Type),
        ("support.class", SyntaxToken::Type),
        ("entity.name.tag", SyntaxToken::Tag),
        ("entity.name.namespace", SyntaxToken::Namespace),
        ("entity.name.module", SyntaxToken::Namespace),
        ("entity.name", SyntaxToken::EntityName),
        ("support", SyntaxToken::EntityName),
        ("variable.language", SyntaxToken::VariableBuiltin),
    ]
    .into_iter()
    .map(|(name, token)| (Scope::new(name).expect("valid built-in scope"), token))
    .collect()
});

static SECONDARY_SCOPES: LazyLock<Vec<(Scope, SyntaxToken)>> = LazyLock::new(|| {
    [
        ("entity.other.attribute-name", SyntaxToken::Attribute),
        ("meta.annotation", SyntaxToken::Attribute),
        ("variable.parameter", SyntaxToken::VariableParameter),
        ("variable.other.member", SyntaxToken::VariableMember),
        ("variable.other.property", SyntaxToken::VariableMember),
        ("punctuation.bracket", SyntaxToken::PunctuationBracket),
        ("punctuation.section", SyntaxToken::PunctuationBracket),
        ("punctuation.delimiter", SyntaxToken::PunctuationDelimiter),
    ]
    .into_iter()
    .map(|(name, token)| (Scope::new(name).expect("valid built-in scope"), token))
    .collect()
});

fn classify_stack(stack: &ScopeStack) -> Option<SyntaxToken> {
    for &scope in stack.as_slice().iter().rev() {
        for &(prefix, token) in PRIMARY_SCOPES.iter() {
            if prefix.is_prefix_of(scope) {
                return Some(token);
            }
        }
    }
    for &scope in stack.as_slice().iter().rev() {
        for &(prefix, token) in SECONDARY_SCOPES.iter() {
            if prefix.is_prefix_of(scope) {
                return Some(token);
            }
        }
    }
    None
}

struct LineMap {
    code_start: usize,
    code_len: usize,
    src_start: usize,
}

fn strip_trailing_line_ending(raw: &str) -> (&str, bool) {
    if let Some(s) = raw.strip_suffix("\r\n") {
        (s, true)
    } else if let Some(s) = raw.strip_suffix('\n') {
        (s, true)
    } else if let Some(s) = raw.strip_suffix('\r') {
        (s, true)
    } else {
        (raw, false)
    }
}

fn append_normalized_line(
    code: &mut String,
    body: &str,
) {
    // Replace embedded CR/LF bytes (if any) with spaces so each logical code
    // line stays 1:1 in byte length with its source slice.
    if !body.contains(['\r', '\n']) {
        code.push_str(body);
        return;
    }
    for b in body.bytes() {
        if b == b'\r' || b == b'\n' {
            code.push(' ');
        } else {
            code.push(b as char);
        }
    }
}

fn map_runs_to_relative_source(
    runs: &[TokenRun],
    maps: &[LineMap],
    base: usize,
) -> Vec<TokenRun> {
    let mut mapped: Vec<TokenRun> = Vec::with_capacity(runs.len());
    let mut map_idx = 0usize;
    for run in runs {
        while map_idx < maps.len() && maps[map_idx].code_start + maps[map_idx].code_len <= run.start
        {
            map_idx += 1;
        }
        let mut idx = map_idx;
        while idx < maps.len() && maps[idx].code_start < run.end {
            let m = &maps[idx];
            let seg_start = run.start.max(m.code_start);
            let seg_end = run.end.min(m.code_start + m.code_len);
            if seg_start < seg_end {
                let rel_start = (m.src_start + (seg_start - m.code_start)).saturating_sub(base);
                let rel_end = (m.src_start + (seg_end - m.code_start)).saturating_sub(base);
                if rel_start < rel_end {
                    if let Some(last) = mapped.last_mut()
                        && last.token == run.token
                        && last.end == rel_start
                    {
                        last.end = rel_end;
                    } else {
                        mapped.push(TokenRun {
                            start: rel_start,
                            end: rel_end,
                            token: run.token,
                        });
                    }
                }
            }
            if m.code_start + m.code_len >= run.end {
                break;
            }
            idx += 1;
        }
        map_idx = idx;
    }
    mapped
}

fn emit_relative_runs(
    rel_runs: &[TokenRun],
    base: usize,
    clip: Option<&Range<usize>>,
    formats: &mut Index,
) {
    let first = match clip {
        Some(win) => {
            let rel_start = win.start.saturating_sub(base);
            rel_runs.partition_point(|r| r.end <= rel_start)
        }
        None => 0,
    };
    for run in &rel_runs[first..] {
        let src_start = base + run.start;
        let src_end = base + run.end;
        let range = match clip {
            Some(win) => {
                if src_start >= win.end {
                    break;
                }
                if src_end <= win.start {
                    continue;
                }
                src_start.max(win.start)..src_end.min(win.end)
            }
            None => src_start..src_end,
        };
        if !range.is_empty() {
            if let Some(last) = formats.spans.last_mut()
                && matches!(last.style, Style::Syntax(prev) if prev == run.token)
                && last.range.end == range.start
            {
                last.range.end = range.end;
                last.furthest_end = last.furthest_end.max(last.range.end);
            } else {
                formats.push(range, Style::Syntax(run.token));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn highlight_code_lines(
    node_id: NodeId,
    info: &str,
    source: &dyn TextSource,
    block_range: Range<usize>,
    lines: &CodeLines,
    clip: Option<&Range<usize>>,
    formats: &mut Index,
    cache: &SyntaxCache,
) {
    if lines.is_empty()
        || block_range.len() > MAX_HIGHLIGHT_CODE_BYTES
        || clip.is_some_and(|win| block_range.end <= win.start || block_range.start >= win.end)
    {
        return;
    }
    if let Some(rel_runs) = cache.get_node_runs(node_id) {
        emit_relative_runs(&rel_runs, block_range.start, clip, formats);
        return;
    }
    let Some(language) = info.split_whitespace().next() else {
        return;
    };
    let Some(syntax) = SYNTAXES.find_syntax_by_token(language) else {
        return;
    };

    let mut code = String::new();
    let mut maps = Vec::with_capacity(lines.len());
    for line in lines {
        for _ in 0..line.synthesized_spaces {
            code.push(' ');
        }
        let raw = source.slice_range(line.range);
        let code_start = code.len();
        let (body, has_newline) = strip_trailing_line_ending(&raw);
        append_normalized_line(&mut code, body);
        maps.push(LineMap {
            code_start,
            code_len: body.len(),
            src_start: line.range.start(),
        });
        if has_newline {
            code.push('\n');
        }
    }
    if code.is_empty() {
        return;
    }
    let runs = cache.get_or_parse(syntax, code);
    let rel_runs: Arc<[TokenRun]> =
        map_runs_to_relative_source(&runs, &maps, block_range.start).into();
    emit_relative_runs(&rel_runs, block_range.start, clip, formats);
    cache.insert_node_runs(node_id, rel_runs);
}

pub(super) fn highlight_raw_slice(
    node_id: NodeId,
    language: &str,
    source: &dyn TextSource,
    body: Range<usize>,
    clip: Option<&Range<usize>>,
    formats: &mut Index,
    cache: &SyntaxCache,
) {
    if body.is_empty()
        || body.len() > MAX_HIGHLIGHT_CODE_BYTES
        || clip.is_some_and(|win| body.end <= win.start || body.start >= win.end)
    {
        return;
    }
    if let Some(rel_runs) = cache.get_node_runs(node_id) {
        emit_relative_runs(&rel_runs, body.start, clip, formats);
        return;
    }
    let Some(syntax) = SYNTAXES.find_syntax_by_token(language) else {
        return;
    };
    let raw = source.slice_range(TextRange::new(body.start, body.end));
    let mut code = String::with_capacity(raw.len());
    let mut maps = Vec::new();
    let mut pos = 0usize;
    let bytes = raw.as_bytes();
    while pos < bytes.len() {
        let line_start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
            pos += 1;
        }
        let content_end = pos;
        let has_newline = if pos < bytes.len() {
            if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                pos += 2;
            } else {
                pos += 1;
            }
            true
        } else {
            false
        };
        let code_start = code.len();
        code.push_str(&raw[line_start..content_end]);
        maps.push(LineMap {
            code_start,
            code_len: content_end - line_start,
            src_start: body.start + line_start,
        });
        if has_newline {
            code.push('\n');
        }
    }
    if code.is_empty() {
        return;
    }
    let runs = cache.get_or_parse(syntax, code);
    let rel_runs: Arc<[TokenRun]> = map_runs_to_relative_source(&runs, &maps, body.start).into();
    emit_relative_runs(&rel_runs, body.start, clip, formats);
    cache.insert_node_runs(node_id, rel_runs);
}

fn parse_runs(
    syntax: &SyntaxReference,
    code: &str,
) -> Vec<TokenRun> {
    let mut runs: Vec<TokenRun> = Vec::new();
    let mut parser = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut start = 0usize;
    for line in code.split_inclusive('\n') {
        // After a parse failure the remaining scope state is unreliable.
        let Ok(ops) = parser.parse_line(line, &SYNTAXES) else {
            break;
        };
        for (span, op) in ScopeRangeIterator::new(&ops, line) {
            if stack.apply(op).is_err() {
                return runs;
            }
            if span.is_empty() {
                continue;
            }
            let Some(token) = classify_stack(&stack) else {
                continue;
            };
            let run_start = start + span.start;
            let run_end = start + span.end;
            if let Some(last) = runs.last_mut()
                && last.token == token
                && last.end == run_start
            {
                last.end = run_end;
            } else {
                runs.push(TokenRun {
                    start: run_start,
                    end: run_end,
                    token,
                });
            }
        }
        start += line.len();
    }
    runs
}

#[cfg(test)]
mod tests {
    use crate::layout::test_layout as layout;
    use crate::style::AnsiColor;

    #[test]
    fn syntax_colors_follow_edits_to_prefixes_language_and_code() {
        let mut cache = crate::markdown::SyntaxCache::default();
        for (text, expected) in [
            ("```rs\n// 42\n```", Some(AnsiColor::BrightBlack.into())),
            (
                "- ```rs\r\n\t// 42\r\n  ```",
                Some(AnsiColor::BrightBlack.into()),
            ),
            ("```rs\r\n// 42\r\n```", Some(AnsiColor::BrightBlack.into())),
            (
                "> ```rs\n> // 42\n> ```",
                Some(AnsiColor::BrightBlack.into()),
            ),
            ("```py\n// 42\n```", Some(AnsiColor::Yellow.into())),
            ("```py\n#  42\n```", Some(AnsiColor::BrightBlack.into())),
            ("```xx\n#  42\n```", None),
        ] {
            let markdown =
                crate::markdown::parse(text, &mut cache).formats(text, 0..text.len(), 0, None);
            let start = text.find("42").unwrap();
            assert_eq!(
                markdown.formats[start].foreground.explicit(),
                expected,
                "{text}"
            );
            for (i, _) in text.match_indices('\t') {
                assert_eq!(markdown.formats[i].foreground.explicit(), None);
            }
            for (i, _) in text.match_indices('>') {
                let expected_bar = if i == 0 {
                    None
                } else {
                    Some(AnsiColor::BrightBlack.into())
                };
                assert_eq!(markdown.formats[i].foreground.explicit(), expected_bar);
            }
        }
    }

    #[test]
    fn quoted_code_preserves_source_offsets_and_multiline_state() {
        let text = "> ~~~rs\r\n> /*\r\n> 界 */ let x = 1;\r\n> ~~~";
        let cursor = text.find("let").unwrap();
        let page = layout(text, cursor, 9, 12, false);
        assert_eq!(page.rows[2].glyphs[0].text, "\u{2502}");
        assert_eq!(
            page.rows[2].glyphs[0].foreground.explicit(),
            Some(AnsiColor::BrightBlack.into())
        );
        assert_eq!(
            page.rows[2].glyphs[2].foreground.explicit(),
            Some(AnsiColor::BrightBlack.into())
        );
        let (row, x) = page.caret;
        assert_eq!((row, x), (3, 0));
        assert_eq!(page.rows[row].hit(x), cursor);
        assert_eq!(
            page.rows[row].glyphs[0].foreground.explicit(),
            Some(AnsiColor::Magenta.into())
        );
    }

    #[test]
    fn only_recognized_fences_get_colors_even_while_typing() {
        let text = "```\n42\n```\n```unknown-lang\n42\n```\n\n    42\n\n~~~py\n42";
        let page = layout(text, text.len(), 32, 15, false);
        let code = text.rfind("42").unwrap();
        for glyph in page.rows.iter().flat_map(|row| &row.glyphs) {
            assert_eq!(
                glyph.foreground.explicit(),
                if glyph.offset >= code {
                    Some(AnsiColor::Yellow.into())
                } else {
                    None
                }
            );
        }
    }

    #[test]
    fn oversized_code_blocks_skip_syntax_highlighting() {
        let line = "let x: usize = 42;\n";
        let repeats = (super::MAX_HIGHLIGHT_CODE_BYTES / line.len()) + 10;
        let doc = format!("```rs\n{}```\n", line.repeat(repeats));
        let mut cache = crate::markdown::SyntaxCache::default();
        let index = crate::markdown::parse(&doc, &mut cache);
        let md = index.formats(&doc, 0..128, usize::MAX, None);
        let pos = doc.find("let").unwrap();
        assert_eq!(md.formats[pos].foreground.explicit(), None);
        assert!(md.formats[pos].no_image);
    }

    #[test]
    fn fence_runs_cache_slices_visible_window_and_tracks_edits() {
        let cache = crate::markdown::SyntaxCache::default();
        let fence_line = "let value: usize = 42;\n";
        let body = fence_line.repeat(900); // ~20 KiB: below 256 KiB cap
        let prefix = "intro paragraph\n\n";
        let initial = format!("{prefix}```rs\n{body}```\n");
        let tree =
            md_syntax::DocumentTree::from_str(&initial, crate::markdown::md_syntax_options());
        let fence_id = tree.root().child(1).unwrap().id();

        // First viewport query near the top of the large fence populates the
        // NodeId-keyed run cache and colors only visible tokens.
        let top_start = initial.find("let value").unwrap();
        let top_end = top_start + fence_line.len() * 2;
        let top_md = crate::markdown::viewport_markdown(
            &tree,
            &initial[top_start..top_end],
            top_start..top_end,
            usize::MAX,
            usize::MAX,
            None,
            false,
            Some(&cache),
            &crate::theme::DEFAULT_THEME,
        );
        assert_eq!(
            top_md.formats[top_start].foreground.explicit(),
            Some(AnsiColor::Magenta.into())
        );

        // Scrolling deeper into the same fence slices the cached runs directly.
        let deep_start = top_start + fence_line.len() * 500;
        let deep_end = deep_start + fence_line.len() * 2;
        let deep_md = crate::markdown::viewport_markdown(
            &tree,
            &initial[deep_start..deep_end],
            deep_start..deep_end,
            usize::MAX,
            usize::MAX,
            None,
            false,
            Some(&cache),
            &crate::theme::DEFAULT_THEME,
        );
        assert_eq!(
            deep_md.formats[deep_start].foreground.explicit(),
            Some(AnsiColor::Magenta.into())
        );

        // An edit before the fence preserves its immutable green NodeId and
        // shifts its cached runs automatically with zero manual shifting.
        let inserted = "added header\n\n";
        let shifted = format!("{inserted}{initial}");
        let (shifted_tree, _) = tree.apply_edit(
            md_syntax::TextEdit::new(0..0, inserted.len()),
            shifted.clone(),
        );
        assert_eq!(shifted_tree.root().child(2).unwrap().id(), fence_id);
        let shifted_deep = deep_start + inserted.len();
        let shifted_range = shifted_deep..shifted_deep + fence_line.len();
        let shifted_md = crate::markdown::viewport_markdown(
            &shifted_tree,
            &shifted[shifted_range.clone()],
            shifted_range,
            usize::MAX,
            usize::MAX,
            None,
            false,
            Some(&cache),
            &crate::theme::DEFAULT_THEME,
        );
        assert_eq!(
            shifted_md.formats[shifted_deep].foreground.explicit(),
            Some(AnsiColor::Magenta.into())
        );

        // Editing inside the fence produces a fresh NodeId and recolors.
        let comment_edit = shifted_deep;
        let mut commented = shifted.clone();
        commented.insert_str(comment_edit, "// ");
        let (commented_tree, _) = shifted_tree.apply_edit(
            md_syntax::TextEdit::new(comment_edit..comment_edit, 3),
            commented.clone(),
        );
        assert_ne!(commented_tree.root().child(2).unwrap().id(), fence_id);
        let commented_range = comment_edit..comment_edit + fence_line.len() + 3;
        let commented_md = crate::markdown::viewport_markdown(
            &commented_tree,
            &commented[commented_range.clone()],
            commented_range,
            usize::MAX,
            usize::MAX,
            None,
            false,
            Some(&cache),
            &crate::theme::DEFAULT_THEME,
        );
        assert_eq!(
            commented_md.formats[comment_edit + 3].foreground.explicit(),
            Some(AnsiColor::BrightBlack.into())
        );
    }
}
