//! Document and block-level AST-to-Markdown rendering.
//!
//! Architectural rationale:
//! Formatting focuses on Markdown constructs matching `mdformat` /
//! `mdformat-gfm` while preserving `md-edit` extensions. Block-level
//! CommonMark `HtmlBlock`s (such as `<pre>`, `<script>`, `<style>`,
//! `<textarea>`, `<details>`, and HTML comments starting on their own lines)
//! are preserved verbatim, including trailing whitespace in unterminated HTML
//! blocks at EOF. Matching upstream `mdformat`, inline HTML tags embedded
//! inside Markdown paragraphs are not parsed as an HTML5 DOM; those paragraphs
//! are formatted as normal Markdown prose.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use md_syntax::AlertKind;
use md_syntax::CodeBlockKind;
use md_syntax::CodeLines;
use md_syntax::DocumentTree;
use md_syntax::HeadingLevel;
use md_syntax::HtmlBlockKind;
use md_syntax::HtmlLine;
use md_syntax::InlineList;
use md_syntax::InlineNodeKind;
use md_syntax::LabelKey;
use md_syntax::LinkDef;
use md_syntax::LinkKind;
use md_syntax::ListKind;
use md_syntax::SyntaxKind;
use md_syntax::SyntaxNode;
use md_syntax::TaskState;
use md_syntax::TextLine;
use md_syntax::TextRange;
use md_syntax::block::has_trailing_heading_attrs;
use md_syntax::block::is_html_block_terminated;
use md_syntax::code_block_content;
use md_syntax::html_block_content;
use md_syntax::thematic_break_marker;

use super::FormatOptions;
use super::escape::longest_consecutive_char;
use super::escape::postprocess_paragraph;
use super::escape::serialize_fence_info;
use super::escape::serialize_link_destination;
use super::escape::serialize_link_title;
use super::inline::collect_used_refs;
use super::table::render_table;
use super::text::is_ascii_blank;
use super::text::normalize_newlines;

/// Width of an `mdformat` thematic break (`_`).
const THEMATIC_BREAK_WIDTH: usize = 70;

/// Maximum CommonMark link reference label length for numeric zero-padding sort
/// keys (matches `mdformat.renderer.MDRenderer._write_references`).
const REF_SORT_NUMERIC_PAD: usize = 999;

/// Context passed down during AST-to-Markdown rendering.
pub(super) struct Renderer<'a> {
    pub(super) source: &'a str,
    pub(super) tree: &'a DocumentTree,
    pub(super) link_defs: Arc<BTreeMap<LabelKey, LinkDef>>,
    pub(super) wrap_width: usize,
    pub(super) used_refs: &'a BTreeSet<LabelKey>,
    indent_width: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineContext {
    Paragraph,
    Heading,
    TableCell,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListSiblingKind {
    Bullet,
    Ordered,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FirstLinePrefix {
    None,
    /// Task list checkbox (`[x] `, width 4): sits inside the paragraph line,
    /// so line 0 does not need block-start escapes.
    TaskCheckbox(usize),
    /// Footnote definition header (`[^label]: `): opens a block container, so
    /// line 0 wraps narrower by the extra header width and still needs
    /// block-start escapes.
    FootnoteHeader(usize),
}

/// Renders a parsed [`DocumentTree`] into `mdformat`-compatible Markdown.
pub(super) fn render_document(
    source: &str,
    tree: &DocumentTree,
    options: FormatOptions,
) -> String {
    let link_defs = tree.link_defs();
    let used_refs = collect_used_refs(source, tree, &link_defs);
    let mut renderer = Renderer {
        source,
        tree,
        link_defs,
        wrap_width: usize::from(options.width.get()),
        used_refs: &used_refs,
        indent_width: 0,
    };

    let refs = if renderer.used_refs.is_empty() {
        String::new()
    } else {
        renderer.render_references()
    };

    let top_blocks = tree.root().children();

    // If the final top-level non-link-definition block is an unterminated HTML
    // block (types 1..=5 such as `<pre>`, `<script>`, or `<!--`), appending
    // reference definitions after it would cause the HTML block to swallow
    // them, and trimming trailing newlines would discard whitespace inside the
    // open HTML block. Emit any reference definitions immediately before it
    // and preserve the unterminated block verbatim through EOF.
    let trailing_unterminated_html = top_blocks
        .iter()
        .rev()
        .find(|b| b.kind() != SyntaxKind::LinkDefinition)
        .is_some_and(|last| {
            last.html_block_kind()
                .zip(last.html_lines())
                .is_some_and(|(kind, lines)| !is_html_block_terminated(kind, &lines, source))
        });

    let refs_empty = refs.is_empty();
    let mut out = if trailing_unterminated_html {
        let last_idx = top_blocks
            .iter()
            .rposition(|b| b.kind() != SyntaxKind::LinkDefinition)
            .expect("unterminated html block exists");
        let before = renderer.render_blocks(&top_blocks[..last_idx], "\n\n", false);
        let trailing = normalize_newlines(&source[top_blocks[last_idx].range().start()..]);
        let mut parts = Vec::with_capacity(3);
        if !before.is_empty() {
            parts.push(before);
        }
        if !refs.is_empty() {
            parts.push(refs);
        }
        if !trailing.is_empty() {
            parts.push(trailing);
        }
        parts.join("\n\n")
    } else {
        let mut body = renderer.render_blocks(&top_blocks, "\n\n", false);
        if !refs.is_empty() {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&refs);
        }
        body
    };
    let preserve_no_eof_newline = trailing_unterminated_html
        || (refs_empty
            && !source.ends_with(['\n', '\r'])
            && ends_with_nested_unterminated_html_at_eof(source, &top_blocks));
    if !out.is_empty() && !preserve_no_eof_newline {
        out.push('\n');
    }
    out
}

/// Returns true when the final non-link-definition block is a container
/// (`BlockQuote`, `List`, or `FootnoteDefinition`) whose deepest trailing
/// block is an unterminated HTML block reaching EOF.
fn ends_with_nested_unterminated_html_at_eof(
    source: &str,
    blocks: &[SyntaxNode],
) -> bool {
    let mut current = blocks
        .iter()
        .rev()
        .find(|b| b.kind() != SyntaxKind::LinkDefinition)
        .cloned();
    let mut inside_container = false;
    while let Some(block) = current {
        match block.kind() {
            SyntaxKind::HtmlBlock if inside_container => {
                let Some(kind) = block.html_block_kind() else {
                    return false;
                };
                let Some(lines) = block.html_lines() else {
                    return false;
                };
                return block.range().end() == source.len()
                    && !is_html_block_terminated(kind, &lines, source);
            }
            SyntaxKind::BlockQuote | SyntaxKind::FootnoteDefinition => {
                inside_container = true;
                current = block
                    .children()
                    .into_iter()
                    .rev()
                    .find(|b| b.kind() != SyntaxKind::LinkDefinition);
            }
            SyntaxKind::List => {
                inside_container = true;
                current = block.children().into_iter().next_back().and_then(|item| {
                    item.children()
                        .into_iter()
                        .rev()
                        .find(|b| b.kind() != SyntaxKind::LinkDefinition)
                });
            }
            _ => return false,
        }
    }
    false
}

impl Renderer<'_> {
    fn render_blocks(
        &mut self,
        blocks: &[SyntaxNode],
        separator: &str,
        in_list_item_first_para_task_escape: bool,
    ) -> String {
        let mut rendered: Vec<String> = Vec::new();
        let mut prev_list_kind: Option<ListSiblingKind> = None;
        let mut consecutive_same_list = 0usize;
        let mut is_first_emitted_block = true;

        for block in blocks {
            if block.kind() == SyntaxKind::LinkDefinition {
                continue;
            }

            let list_parity =
                next_list_parity(block, &mut prev_list_kind, &mut consecutive_same_list);
            let escape_ext_task = in_list_item_first_para_task_escape && is_first_emitted_block;
            let text = self.render_block(block, list_parity, escape_ext_task);
            if !text.is_empty() {
                rendered.push(text);
                is_first_emitted_block = false;
            }
        }

        rendered.join(separator)
    }

    fn render_block(
        &mut self,
        block: &SyntaxNode,
        list_parity: usize,
        escape_ext_task_first_line: bool,
    ) -> String {
        match block.kind() {
            SyntaxKind::Frontmatter => {
                let fm = block.as_frontmatter().expect("frontmatter node");
                self.render_frontmatter(fm.open_fence, fm.body, fm.close_fence)
            }
            SyntaxKind::Heading => {
                let info = block.heading_info().expect("heading node");
                let lines = block.text_lines().expect("heading lines");
                let inlines = block.inlines().expect("heading inlines");
                self.render_heading(
                    info.level,
                    &lines,
                    info.attributes.as_ref().map(|a| a.range),
                    &inlines,
                )
            }
            SyntaxKind::Paragraph => {
                let lines = block.text_lines().expect("paragraph lines");
                let inlines = block.inlines().expect("paragraph inlines");
                self.render_paragraph(
                    &lines,
                    &inlines,
                    FirstLinePrefix::None,
                    escape_ext_task_first_line,
                )
            }
            SyntaxKind::BlockQuote => {
                let alert = block.blockquote_alert().map(|a| a.kind);
                let children = block.children();
                self.render_blockquote(alert, &children)
            }
            SyntaxKind::List => {
                let info = block.list_info().expect("list node");
                let items = block.children();
                self.render_list(info.kind, info.tight, &items, list_parity)
            }
            SyntaxKind::CodeBlock => {
                let kind = block.code_block_kind().expect("code block kind");
                let lines = block.code_lines().expect("code block lines");
                self.render_code_block(&kind, &lines)
            }
            SyntaxKind::HtmlBlock => {
                let kind = block.html_block_kind().expect("html block kind");
                let lines = block.html_lines().expect("html block lines");
                self.render_html_block(kind, &lines)
            }
            SyntaxKind::Table => {
                let alignments = block.table_alignments().expect("table alignments");
                let delimiter_range = block.table_delimiter_range().expect("table delimiter");
                let rows = block.children();
                let Some((header, body_rows)) = rows.split_first() else {
                    return String::new();
                };
                render_table(
                    self,
                    self.source,
                    &alignments,
                    header,
                    delimiter_range,
                    body_rows,
                )
            }
            SyntaxKind::FootnoteDefinition => {
                let info = block.footnote_def_info().expect("footnote def info");
                let children = block.children();
                self.render_footnote_definition(&info.label, &children)
            }
            SyntaxKind::LinkDefinition
            | SyntaxKind::Document
            | SyntaxKind::ListItem
            | SyntaxKind::TableRow => String::new(),
            SyntaxKind::ThematicBreak => "_".repeat(THEMATIC_BREAK_WIDTH),
        }
    }

    fn render_frontmatter(
        &self,
        open_fence: TextRange,
        body: TextRange,
        close_fence: TextRange,
    ) -> String {
        let open = open_fence
            .slice(self.source)
            .trim_end_matches([' ', '\t', '\r']);
        let close = close_fence
            .slice(self.source)
            .trim_end_matches([' ', '\t', '\r']);
        let body_text = normalize_newlines(body.slice(self.source));
        let mut out = String::with_capacity(open.len() + body_text.len() + close.len() + 2);
        out.push_str(open);
        out.push('\n');
        out.push_str(&body_text);
        if !body_text.is_empty() && !body_text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(close);
        out
    }

    fn render_heading(
        &self,
        level: HeadingLevel,
        lines: &[TextLine],
        attr_range: Option<TextRange>,
        inlines: &InlineList,
    ) -> String {
        let mut text = self
            .render_inlines(inlines, lines, InlineContext::Heading, false)
            .into_plain_string();
        let attr = attr_range
            .map(|range| range.slice(self.source).trim())
            .filter(|a| !a.is_empty());

        // Multiline verbatim content (for example `$a\nb$` or multiline inline
        // HTML inside a Setext heading) cannot be represented on one ATX line
        // without altering its newlines, so retain Setext syntax.
        if text.contains('\n') && matches!(level, HeadingLevel::H1 | HeadingLevel::H2) {
            return format_setext_heading(level, text, attr);
        }

        let ends_with_extended_autolink = inlines.last().is_some_and(|i| {
            matches!(
                i.kind(),
                InlineNodeKind::Link {
                    kind: LinkKind::ExtendedAutolink,
                    ..
                }
            )
        });
        if text.ends_with('#') && !ends_with_extended_autolink {
            text.pop();
            text.push_str("\\#");
        } else if attr_range.is_none() && text.ends_with('}') && has_trailing_heading_attrs(&text) {
            text.pop();
            text.push_str("\\}");
        }

        format_atx_heading(level, text, attr)
    }

    fn render_paragraph(
        &self,
        lines: &[TextLine],
        inlines: &InlineList,
        first_line_prefix: FirstLinePrefix,
        escape_ext_task_first_line: bool,
    ) -> String {
        let rendered = self.render_inlines(
            inlines,
            lines,
            InlineContext::Paragraph,
            escape_ext_task_first_line,
        );
        let effective_width = self.wrap_width.saturating_sub(self.indent_width).max(1);
        let (first_line_width, first_line_can_start_block) = match first_line_prefix {
            FirstLinePrefix::None => (effective_width, true),
            FirstLinePrefix::TaskCheckbox(prefix_len) => {
                (effective_width.saturating_sub(prefix_len).max(1), false)
            }
            FirstLinePrefix::FootnoteHeader(extra_len) => {
                (effective_width.saturating_sub(extra_len).max(1), true)
            }
        };
        let (wrapped, verb) = rendered.wrap_to_width(
            first_line_width,
            effective_width,
            first_line_can_start_block,
        );
        postprocess_paragraph(
            &wrapped,
            &verb,
            self.used_refs,
            escape_ext_task_first_line,
            first_line_can_start_block,
        )
    }

    fn render_blockquote(
        &mut self,
        alert: Option<AlertKind>,
        children: &[SyntaxNode],
    ) -> String {
        let marker = "> ";
        self.indent_width += marker.len();
        let body = self.render_blocks(children, "\n\n", false);
        self.indent_width -= marker.len();

        let mut lines = Vec::new();
        if let Some(kind) = alert {
            lines.push(format!("{marker}{}", alert_canonical_tag(kind)));
        }
        if body.is_empty() {
            if lines.is_empty() {
                return ">".to_owned();
            }
            return lines.join("\n");
        }
        for (idx, line) in body.split('\n').enumerate() {
            if line.is_empty() {
                lines.push(">".to_owned());
            } else if idx == 0
                && alert.is_none()
                && AlertKind::from_tag(line.trim_matches([' ', '\t'])).is_some()
            {
                // Prevent a wrapped ordinary blockquote whose first line became
                // a bare `[!NOTE]` (etc.) from being reparsed as an alert.
                let trimmed = line.trim_matches([' ', '\t']);
                lines.push(format!("{marker}\\{trimmed}"));
            } else {
                lines.push(format!("{marker}{line}"));
            }
        }
        lines.join("\n")
    }

    fn render_list(
        &mut self,
        kind: ListKind,
        tight: bool,
        items: &[SyntaxNode],
        list_parity: usize,
    ) -> String {
        let block_sep = if tight { "\n" } else { "\n\n" };
        match kind {
            ListKind::Bullet { .. } => {
                let preferred = if list_parity % 2 == 1 { "-" } else { "*" };
                let indent_width = preferred.len() + 1;
                let indent = " ".repeat(indent_width);
                self.indent_width += indent_width;
                let rendered_items: Vec<String> = items
                    .iter()
                    .map(|item| self.render_list_item(item, tight))
                    .collect();
                self.indent_width -= indent_width;

                // If prefixing any item with `preferred` would form a
                // CommonMark thematic break (for example `- - -` or `* * *`),
                // switch this list's marker to `+`, which cannot form a
                // thematic break and cannot merge with sibling `-` or `*`
                // lists.
                let would_form_hr = rendered_items.iter().any(|item_text| {
                    let first = item_text.split('\n').next().unwrap_or("");
                    if first.is_empty() {
                        false
                    } else {
                        let combined = format!("{preferred} {first}");
                        thematic_break_marker(&combined).is_some()
                    }
                });
                let marker = if would_form_hr { "+" } else { preferred };

                let mut out = String::new();
                for (idx, item_text) in rendered_items.iter().enumerate() {
                    append_prefixed_item(&mut out, marker, &indent, item_text);
                    if idx + 1 < rendered_items.len() {
                        out.push_str(block_sep);
                    }
                }
                out
            }
            ListKind::Ordered { start, .. } => {
                let delim = if list_parity % 2 == 1 { '.' } else { ')' };
                let start_str = start.to_string();
                let first_marker = format!("{start_str}{delim}");
                let other_marker = format!("{}1{delim}", "0".repeat(start_str.len() - 1));
                let indent_width = first_marker.len() + 1;
                let indent = " ".repeat(indent_width);
                self.indent_width += indent_width;
                let mut out = String::new();
                for (idx, item) in items.iter().enumerate() {
                    let item_text = self.render_list_item(item, tight);
                    let marker = if idx == 0 {
                        first_marker.as_str()
                    } else {
                        other_marker.as_str()
                    };
                    append_prefixed_item(&mut out, marker, &indent, &item_text);
                    if idx + 1 < items.len() {
                        out.push_str(block_sep);
                    }
                }
                self.indent_width -= indent_width;
                out
            }
        }
    }

    fn render_list_item(
        &mut self,
        item: &SyntaxNode,
        tight: bool,
    ) -> String {
        let block_sep = if tight { "\n" } else { "\n\n" };
        let children = item.children();
        let info = item.list_item_info().expect("list item info");
        let Some(task) = info.task else {
            let text = self.render_blocks(&children, block_sep, true);
            return if is_ascii_blank(&text) {
                String::new()
            } else {
                text
            };
        };

        let checkbox = task_checkbox_str(self.source, task.state, task.range);
        let Some(first_idx) = children
            .iter()
            .position(|b| b.kind() != SyntaxKind::LinkDefinition)
        else {
            return checkbox.to_owned();
        };
        let first = &children[first_idx];
        let rest = &children[first_idx + 1..];

        if first.kind() == SyntaxKind::Paragraph {
            let lines = first.text_lines().expect("paragraph lines");
            let inlines = first.inlines().expect("paragraph inlines");
            let separated_by_blank_line = !tight
                && first.range().start() > task.range.end()
                && self.source[task.range.end()..first.range().start()]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count()
                    >= 2;
            let first_text = if separated_by_blank_line {
                self.render_paragraph(&lines, &inlines, FirstLinePrefix::None, false)
            } else {
                self.render_paragraph(&lines, &inlines, FirstLinePrefix::TaskCheckbox(4), false)
            };
            let mut out = if separated_by_blank_line {
                if first_text.is_empty() {
                    checkbox.to_owned()
                } else {
                    format!("{checkbox}\n\n{first_text}")
                }
            } else {
                let first_trimmed = first_text.trim_start_matches([' ', '\t']);
                if first_trimmed.is_empty() {
                    checkbox.to_owned()
                } else {
                    format!("{checkbox} {first_trimmed}")
                }
            };
            let tail = self.render_blocks(rest, block_sep, false);
            if !tail.is_empty() {
                out.push_str(block_sep);
                out.push_str(&tail);
            }
            out
        } else {
            let tail = self.render_blocks(&children, block_sep, false);
            if tail.is_empty() {
                checkbox.to_owned()
            } else {
                format!("{checkbox}{block_sep}{tail}")
            }
        }
    }

    fn render_code_block(
        &self,
        kind: &CodeBlockKind,
        lines: &CodeLines,
    ) -> String {
        let info = match kind {
            CodeBlockKind::Fenced { info, .. } => serialize_fence_info(info),
            CodeBlockKind::Indented => String::new(),
        };
        let fence_char = if info.contains('`') { '~' } else { '`' };
        let code = code_block_content(self.source, kind, lines);

        let fence_len = (longest_consecutive_char(&code, fence_char) + 1).max(3);
        let fence: String = std::iter::repeat_n(fence_char, fence_len).collect();
        let info_sep = if info.starts_with(fence_char) {
            " "
        } else {
            ""
        };
        format!("{fence}{info_sep}{info}\n{code}{fence}")
    }

    fn render_html_block(
        &self,
        _kind: HtmlBlockKind,
        lines: &[HtmlLine],
    ) -> String {
        html_block_content(self.source, lines)
    }

    fn render_footnote_definition(
        &mut self,
        label: &str,
        children: &[SyntaxNode],
    ) -> String {
        let header = format!("[^{label}]:");
        let indent = "    ";
        let Some(first_idx) = children
            .iter()
            .position(|b| b.kind() != SyntaxKind::LinkDefinition)
        else {
            return header;
        };
        let first = &children[first_idx];
        let rest = &children[first_idx + 1..];

        self.indent_width += indent.len();
        let out = if first.kind() == SyntaxKind::Paragraph {
            let lines = first.text_lines().expect("paragraph lines");
            let inlines = first.inlines().expect("paragraph inlines");
            let extra_first_line = (header.chars().count() + 1).saturating_sub(indent.len());
            let first_text = self.render_paragraph(
                &lines,
                &inlines,
                FirstLinePrefix::FootnoteHeader(extra_first_line),
                false,
            );
            let mut result = header;
            let mut line_iter = first_text.split('\n');
            let first_line = line_iter.next().unwrap_or("");
            if !first_line.is_empty() {
                result.push(' ');
                result.push_str(first_line);
            }
            for line in line_iter {
                result.push('\n');
                if !line.is_empty() {
                    result.push_str(indent);
                    result.push_str(line);
                }
            }
            let tail = self.render_blocks(rest, "\n\n", false);
            if !tail.is_empty() {
                result.push_str("\n\n");
                append_indented_block(&mut result, indent, &tail);
            }
            result
        } else {
            let body = self.render_blocks(children, "\n\n", false);
            if body.is_empty() {
                header
            } else {
                let mut result = header;
                result.push('\n');
                append_indented_block(&mut result, indent, &body);
                result
            }
        };
        self.indent_width -= indent.len();
        out
    }

    pub(super) fn render_table_cell(
        &self,
        content: TextRange,
        inlines: &InlineList,
    ) -> String {
        let cell_lines = [TextLine {
            range: content,
            synthesized_spaces: 0,
        }];
        let text = self
            .render_inlines(inlines, &cell_lines, InlineContext::TableCell, false)
            .into_plain_string();
        text.replace('|', "\\|")
    }

    fn render_references(&self) -> String {
        let mut entries: Vec<(&LabelKey, String)> = self
            .used_refs
            .iter()
            .filter_map(|key| {
                self.link_defs.get(key)?;
                let sort_key = reference_sort_key(key.as_str());
                Some((key, sort_key))
            })
            .collect();
        entries.sort_by(|a, b| a.1.cmp(&b.1));

        let mut lines = Vec::with_capacity(entries.len());
        for (key, _) in entries {
            let def = &self.link_defs[key];
            let label = key.as_str().to_lowercase();
            let dest = serialize_link_destination(&def.destination);
            let mut line = format!("[{label}]: {dest}");
            if let Some(title) = def.title.as_deref().filter(|t| !t.is_empty()) {
                let serialized_title = serialize_link_title(title);
                line.push(' ');
                line.push_str(&serialized_title);
            }
            lines.push(line);
        }
        lines.join("\n")
    }
}

fn next_list_parity(
    block: &SyntaxNode,
    prev_list_kind: &mut Option<ListSiblingKind>,
    consecutive_same_list: &mut usize,
) -> usize {
    let current_list_kind = block.list_info().map(|info| match info.kind {
        ListKind::Bullet { .. } => ListSiblingKind::Bullet,
        ListKind::Ordered { .. } => ListSiblingKind::Ordered,
    });
    let list_parity = match (current_list_kind, *prev_list_kind) {
        (Some(cur), Some(prev)) if cur == prev => {
            *consecutive_same_list += 1;
            *consecutive_same_list
        }
        (Some(_), _) => {
            *consecutive_same_list = 1;
            1
        }
        (None, _) => {
            *consecutive_same_list = 0;
            0
        }
    };
    *prev_list_kind = current_list_kind;
    list_parity
}

fn format_atx_heading(
    level: HeadingLevel,
    text: String,
    attr: Option<&str>,
) -> String {
    let mut out = String::with_capacity(level.as_usize() + 1 + text.len() + 8);
    for _ in 0..level.as_usize() {
        out.push('#');
    }
    out.push(' ');
    out.push_str(&text);
    if let Some(attr) = attr {
        if !text.is_empty() {
            out.push(' ');
        }
        out.push_str(attr);
    }
    out
}

fn format_setext_heading(
    level: HeadingLevel,
    mut text: String,
    attr: Option<&str>,
) -> String {
    let underline = if level == HeadingLevel::H1 {
        "==="
    } else {
        "---"
    };
    if let Some(attr) = attr {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push(' ');
        }
        text.push_str(attr);
    }
    text.push('\n');
    text.push_str(underline);
    text
}

fn task_checkbox_str(
    source: &str,
    state: TaskState,
    range: TextRange,
) -> &str {
    match state {
        TaskState::Unchecked => "[ ]",
        TaskState::Checked => "[x]",
        TaskState::Partial => range.slice(source),
        TaskState::Canceled => "[-]",
    }
}

fn alert_canonical_tag(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::Note => "[!NOTE]",
        AlertKind::Tip => "[!TIP]",
        AlertKind::Important => "[!IMPORTANT]",
        AlertKind::Warning => "[!WARNING]",
        AlertKind::Caution => "[!CAUTION]",
    }
}

fn append_prefixed_item(
    out: &mut String,
    marker: &str,
    indent: &str,
    body: &str,
) {
    if body.is_empty() {
        out.push_str(marker);
        return;
    }
    let mut lines = body.split('\n');
    let first = lines.next().unwrap_or("");
    out.push_str(marker);
    if !first.is_empty() {
        out.push(' ');
        out.push_str(first);
    }
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.push_str(indent);
            out.push_str(line);
        }
    }
}

fn append_indented_block(
    out: &mut String,
    indent: &str,
    body: &str,
) {
    for (idx, line) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if !line.is_empty() {
            out.push_str(indent);
            out.push_str(line);
        }
    }
}

fn reference_sort_key(label: &str) -> String {
    if !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()) {
        let pad = REF_SORT_NUMERIC_PAD.saturating_sub(label.len());
        let mut key = String::with_capacity(pad + label.len());
        for _ in 0..pad {
            key.push('0');
        }
        key.push_str(label);
        key
    } else {
        label.to_uppercase()
    }
}
