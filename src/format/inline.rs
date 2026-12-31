//! Inline AST-to-Markdown rendering and link reference collection.
//!
//! Architectural rationale:
//! HTML character references (`InlineNodeKind::Entity`) are intentionally
//! preserved verbatim from source rather than decoded and re-escaped. This
//! keeps formatting focused on Markdown structure while avoiding
//! entity-flanking, boundary-space, and CR/LF re-encoding edge cases.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use md_syntax::AlertKind;
use md_syntax::DocumentTree;
use md_syntax::InlineList;
use md_syntax::InlineNode;
use md_syntax::InlineNodeKind;
use md_syntax::LabelKey;
use md_syntax::LinkDef;
use md_syntax::LinkKind;
use md_syntax::SyntaxKind;
use md_syntax::TextLine;
use md_syntax::TextRange;
use md_syntax::slice_in_lines;
use md_syntax::unescape_table_pipes;

use super::escape::TextPiece;
use super::escape::escape_text_run;
use super::escape::longest_consecutive_char;
use super::escape::serialize_link_destination;
use super::escape::serialize_link_title;
use super::render::InlineContext;
use super::render::Renderer;
use super::text::normalize_newlines;
use super::wrap::InlineBuf;

impl Renderer<'_> {
    pub(super) fn render_inlines(
        &self,
        inlines: &InlineList,
        lines: &[TextLine],
        ctx: InlineContext,
        guard_leading_task_shortcut: bool,
    ) -> InlineBuf {
        self.render_inlines_with_delim(inlines, lines, ctx, guard_leading_task_shortcut, None)
    }

    fn render_inlines_with_delim(
        &self,
        inlines: &InlineList,
        lines: &[TextLine],
        ctx: InlineContext,
        guard_leading_task_shortcut: bool,
        enclosing_ext_delim: Option<char>,
    ) -> InlineBuf {
        let mut buf = InlineBuf::new();

        let mut i = 0usize;
        while let Some(inline) = inlines.get(i) {
            if is_text_run_inline(&inline) {
                let (escaped, next_idx) =
                    self.render_text_run_at(inlines, i, ctx, enclosing_ext_delim);
                i = next_idx;
                if ctx == InlineContext::Paragraph {
                    buf.push_wrappable(&escaped);
                } else {
                    buf.push_atom(&escaped);
                }
                continue;
            }

            let is_first = i == 0;
            i += 1;
            let allow_shortcut =
                !self.next_starts_with_link_tail(inlines, i, ctx, enclosing_ext_delim);
            let guard_task_shortcut = guard_leading_task_shortcut && is_first;
            self.render_single_inline(
                &inline,
                lines,
                ctx,
                allow_shortcut,
                guard_task_shortcut,
                &mut buf,
            );
        }

        buf
    }

    fn render_text_run_at(
        &self,
        inlines: &InlineList,
        start: usize,
        ctx: InlineContext,
        enclosing_ext_delim: Option<char>,
    ) -> (String, usize) {
        let mut i = start;
        let mut pieces = Vec::new();
        while let Some(inline) = inlines.get(i)
            && is_text_run_inline(&inline)
        {
            match inline.kind() {
                InlineNodeKind::Text => {
                    let raw = inline.range().slice(self.source);
                    let text = if ctx == InlineContext::TableCell {
                        unescape_table_pipes(raw).into_owned()
                    } else {
                        raw.to_owned()
                    };
                    pieces.push(TextPiece {
                        text,
                        from_escape: false,
                    });
                }
                InlineNodeKind::Escape { ch } => pieces.push(TextPiece {
                    text: ch.to_string(),
                    from_escape: true,
                }),
                _ => unreachable!(),
            }
            i += 1;
        }
        let next_inline = inlines.get(i);
        let next_is_link = next_inline
            .as_ref()
            .is_some_and(|n| matches!(n.kind(), InlineNodeKind::Link { .. }));
        let followed_by_bracket = next_inline.as_ref().is_some_and(|n| {
            matches!(
                n.kind(),
                InlineNodeKind::Link {
                    kind: LinkKind::Inline
                        | LinkKind::FullReference
                        | LinkKind::CollapsedReference
                        | LinkKind::ShortcutReference,
                    ..
                } | InlineNodeKind::FootnoteReference { .. }
            )
        });
        let prev_ext_delim = if start > 0 {
            inlines
                .get(start - 1)
                .and_then(|prev| ext_delim_of_inline(&prev))
        } else {
            enclosing_ext_delim
        };
        let next_ext_delim = if let Some(next) = next_inline.as_ref() {
            ext_delim_of_inline(next)
        } else {
            enclosing_ext_delim
        };
        let collapse_spaces = ctx != InlineContext::Heading;
        let escaped = escape_text_run(
            &pieces,
            self.used_refs,
            self.tree.footnote_defs(),
            next_is_link,
            followed_by_bracket,
            prev_ext_delim,
            next_ext_delim,
            collapse_spaces,
        );
        (escaped, i)
    }

    /// Returns true if the rendered output starting at `inlines.get(next_idx)`
    /// begins with `[`, `(`, or `:`, which would cause a preceding shortcut
    /// reference link `[foo]` to merge with it or parse as a link definition.
    fn next_starts_with_link_tail(
        &self,
        inlines: &InlineList,
        next_idx: usize,
        ctx: InlineContext,
        enclosing_ext_delim: Option<char>,
    ) -> bool {
        let Some(next) = inlines.get(next_idx) else {
            return false;
        };
        match next.kind() {
            InlineNodeKind::Link {
                kind:
                    LinkKind::Inline
                    | LinkKind::FullReference
                    | LinkKind::CollapsedReference
                    | LinkKind::ShortcutReference,
                ..
            }
            | InlineNodeKind::FootnoteReference { .. } => true,
            InlineNodeKind::Text | InlineNodeKind::Escape { .. } => {
                let (escaped, _) =
                    self.render_text_run_at(inlines, next_idx, ctx, enclosing_ext_delim);
                escaped.starts_with('[') || escaped.starts_with('(') || escaped.starts_with(':')
            }
            _ => false,
        }
    }

    fn render_single_inline(
        &self,
        inline: &InlineNode,
        lines: &[TextLine],
        ctx: InlineContext,
        allow_shortcut: bool,
        guard_task_shortcut: bool,
        buf: &mut InlineBuf,
    ) {
        match inline.kind() {
            InlineNodeKind::Text | InlineNodeKind::Escape { .. } => {
                unreachable!("handled in coalesced text run")
            }
            InlineNodeKind::SoftBreak => {
                // Reflow paragraph soft breaks (including next to images) into
                // wrap points without coalescing adjacent text runs, matching
                // upstream `mdformat` so boundary delimiters (`*`, `_`, `<`)
                // escape identically while avoiding locking an inline image
                // onto its own line after narrow-width wrapping. Authors who
                // want a standalone block image separate it into its own
                // paragraph with a blank line.
                if ctx == InlineContext::Paragraph {
                    buf.push_break();
                } else {
                    buf.push_atom(" ");
                }
            }
            InlineNodeKind::Entity { .. } => {
                // Keep HTML character references verbatim from source.
                let raw = slice_in_lines_for_ctx(self.source, lines, inline.range(), ctx);
                buf.push_atom(&raw);
            }
            InlineNodeKind::HardBreak { .. } => {
                if ctx == InlineContext::Heading {
                    buf.push_atom("<br /> ");
                } else {
                    buf.push_atom("\\\n");
                }
            }
            InlineNodeKind::CodeSpan { value, .. } => {
                buf.push_atom(&render_code_span(value));
            }
            InlineNodeKind::Emphasis { marker } => {
                let delim = (*marker as char).to_string();
                let children = inline.children_list();
                buf.push_atom(&delim);
                let inner = self.render_inlines(&children, lines, ctx, false);
                buf.extend_from(inner);
                buf.push_atom(&delim);
            }
            InlineNodeKind::Strong { marker } => {
                let delim = if *marker == b'_' { "__" } else { "**" };
                let children = inline.children_list();
                buf.push_atom(delim);
                let inner = self.render_inlines(&children, lines, ctx, false);
                buf.extend_from(inner);
                buf.push_atom(delim);
            }
            InlineNodeKind::Strikethrough { .. } => {
                let children = inline.children_list();
                buf.push_atom("~~");
                let inner = self.render_inlines(&children, lines, ctx, false);
                buf.extend_from(inner);
                buf.push_atom("~~");
            }
            InlineNodeKind::Superscript => {
                let children = inline.children_list();
                buf.push_atom("^");
                let inner = self.render_inlines(&children, lines, ctx, false);
                buf.extend_from(inner);
                buf.push_atom("^");
            }
            InlineNodeKind::Subscript => {
                let children = inline.children_list();
                buf.push_atom("~");
                let inner = self.render_inlines(&children, lines, ctx, false);
                buf.extend_from(inner);
                buf.push_atom("~");
            }
            InlineNodeKind::Insert => {
                let children = inline.children_list();
                buf.push_atom("++");
                let inner = self.render_inlines_with_delim(&children, lines, ctx, false, Some('+'));
                buf.extend_from(inner);
                buf.push_atom("++");
            }
            InlineNodeKind::Highlight => {
                let children = inline.children_list();
                buf.push_atom("==");
                let inner = self.render_inlines_with_delim(&children, lines, ctx, false, Some('='));
                buf.extend_from(inner);
                buf.push_atom("==");
            }
            InlineNodeKind::Link {
                kind,
                destination,
                title,
            } => {
                let children = inline.children_list();
                let rendered = self.render_link(LinkRenderInput {
                    full_range: inline.range(),
                    kind: *kind,
                    label_range: inline.link_label_range(),
                    ref_label_range: inline.link_ref_label_range(),
                    destination,
                    title: title.as_deref(),
                    children: &children,
                    lines,
                    ctx,
                    allow_shortcut,
                    guard_task_shortcut,
                });
                buf.extend_from(rendered);
            }
            InlineNodeKind::Image {
                kind,
                destination,
                title,
            } => {
                let children = inline.children_list();
                let rendered = self.render_image(LinkRenderInput {
                    full_range: inline.range(),
                    kind: *kind,
                    label_range: inline.link_label_range(),
                    ref_label_range: inline.link_ref_label_range(),
                    destination,
                    title: title.as_deref(),
                    children: &children,
                    lines,
                    ctx,
                    allow_shortcut,
                    guard_task_shortcut: false,
                });
                buf.extend_from(rendered);
            }
            InlineNodeKind::FootnoteReference { label } => {
                buf.push_atom(&format!("[^{label}]"));
            }
            InlineNodeKind::InlineHtml => {
                let raw = slice_in_lines_for_ctx(self.source, lines, inline.range(), ctx);
                buf.push_verbatim(&normalize_newlines(&raw));
            }
            InlineNodeKind::InlineMath { latex } => {
                let normalized = normalize_newlines(latex);
                buf.push_verbatim(&format!("${normalized}$"));
            }
            InlineNodeKind::DisplayMath { latex } => {
                let normalized = normalize_newlines(latex);
                buf.push_verbatim(&format!("$${normalized}$$"));
            }
        }
    }

    fn render_link(
        &self,
        input: LinkRenderInput<'_>,
    ) -> InlineBuf {
        match input.kind {
            LinkKind::Autolink | LinkKind::EmailAutolink => {
                let inner = input
                    .label_range
                    .map(|r| slice_in_lines_for_ctx(self.source, input.lines, r, input.ctx))
                    .unwrap_or_else(|| input.destination.to_owned());
                let mut out = InlineBuf::new();
                out.push_atom(&format!("<{inner}>"));
                out
            }
            LinkKind::ExtendedAutolink => {
                let mut out = InlineBuf::new();
                out.push_atom(&slice_in_lines_for_ctx(
                    self.source,
                    input.lines,
                    input.full_range,
                    input.ctx,
                ));
                out
            }
            LinkKind::FullReference
            | LinkKind::CollapsedReference
            | LinkKind::ShortcutReference => {
                let label = self
                    .render_inlines(input.children, input.lines, input.ctx, false)
                    .into_unwrappable();
                if let Some(key) = resolve_ref_key(
                    self.source,
                    input.lines,
                    input.kind,
                    input.label_range,
                    input.ref_label_range,
                    input.ctx,
                ) {
                    let ref_repr = key.as_str().to_lowercase();
                    let is_task_char = matches!(ref_repr.as_str(), " " | "x" | "~" | "/" | "-");
                    let is_alert_tag = AlertKind::from_tag(&format!("[{ref_repr}]")).is_some();
                    let mut out = InlineBuf::new();
                    out.push_atom("[");
                    if input.allow_shortcut
                        && !(input.guard_task_shortcut && is_task_char)
                        && !is_alert_tag
                        && label.to_plain_string().to_lowercase() == ref_repr
                    {
                        out.extend_from(label);
                        out.push_atom("]");
                    } else {
                        out.extend_from(label);
                        out.push_atom(&format!("][{ref_repr}]"));
                    }
                    return out;
                }
                format_inline_link_buf(label, input.destination, input.title)
            }
            LinkKind::Inline => {
                let label = self
                    .render_inlines(input.children, input.lines, input.ctx, false)
                    .into_unwrappable();
                format_inline_link_buf(label, input.destination, input.title)
            }
        }
    }

    fn render_image(
        &self,
        input: LinkRenderInput<'_>,
    ) -> InlineBuf {
        let alt = self.render_image_alt(input.children, input.lines, input.ctx);

        if matches!(
            input.kind,
            LinkKind::FullReference | LinkKind::CollapsedReference | LinkKind::ShortcutReference
        ) && let Some(key) = resolve_ref_key(
            self.source,
            input.lines,
            input.kind,
            input.label_range,
            input.ref_label_range,
            input.ctx,
        ) {
            let ref_repr = key.as_str().to_lowercase();
            let mut out = InlineBuf::new();
            out.push_atom("![");
            if input.allow_shortcut && alt.to_plain_string().to_lowercase() == ref_repr {
                out.extend_from(alt);
                out.push_atom("]");
            } else {
                out.extend_from(alt);
                out.push_atom(&format!("][{ref_repr}]"));
            }
            return out;
        }

        let uri = serialize_link_destination(input.destination);
        let mut out = InlineBuf::new();
        out.push_atom("![");
        out.extend_from(alt);
        match input.title.filter(|t| !t.is_empty()) {
            Some(title) => {
                let serialized_title = serialize_link_title(title);
                out.push_atom(&format!("]({uri} {serialized_title})"));
            }
            None => out.push_atom(&format!("]({uri})")),
        }
        out
    }

    fn render_image_alt(
        &self,
        inlines: &InlineList,
        lines: &[TextLine],
        ctx: InlineContext,
    ) -> InlineBuf {
        self.render_image_alt_with_delim(inlines, lines, ctx, None)
    }

    fn render_image_alt_with_delim(
        &self,
        inlines: &InlineList,
        lines: &[TextLine],
        ctx: InlineContext,
        enclosing_ext_delim: Option<char>,
    ) -> InlineBuf {
        let mut out = InlineBuf::new();
        let mut pending: Vec<TextPiece> = Vec::new();
        let mut prev_ext_delim = enclosing_ext_delim;
        self.collect_image_alt(
            inlines,
            lines,
            ctx,
            &mut prev_ext_delim,
            &mut pending,
            &mut out,
        );
        self.flush_image_alt_pieces(
            &mut pending,
            false,
            false,
            &mut prev_ext_delim,
            enclosing_ext_delim,
            ctx,
            &mut out,
        );
        out.into_unwrappable()
    }

    fn collect_image_alt(
        &self,
        inlines: &InlineList,
        lines: &[TextLine],
        ctx: InlineContext,
        prev_ext_delim: &mut Option<char>,
        pending: &mut Vec<TextPiece>,
        out: &mut InlineBuf,
    ) {
        for (idx, inline) in inlines.iter().enumerate() {
            match inline.kind() {
                InlineNodeKind::Text => {
                    let raw = inline.range().slice(self.source);
                    let text = if ctx == InlineContext::TableCell {
                        unescape_table_pipes(raw).into_owned()
                    } else {
                        raw.to_owned()
                    };
                    pending.push(TextPiece {
                        text,
                        from_escape: false,
                    });
                }
                InlineNodeKind::Escape { ch } => pending.push(TextPiece {
                    text: ch.to_string(),
                    from_escape: true,
                }),
                InlineNodeKind::Entity { .. } => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    let raw = slice_in_lines_for_ctx(self.source, lines, inline.range(), ctx);
                    out.push_atom(&raw);
                }
                InlineNodeKind::SoftBreak | InlineNodeKind::HardBreak { .. } => {
                    pending.push(TextPiece {
                        text: " ".to_owned(),
                        from_escape: false,
                    });
                }
                InlineNodeKind::CodeSpan { value, .. } => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_atom(&render_code_span(value));
                }
                InlineNodeKind::Emphasis { .. }
                | InlineNodeKind::Strong { .. }
                | InlineNodeKind::Strikethrough { .. }
                | InlineNodeKind::Image { .. } => {
                    let children = inline.children_list();
                    self.collect_image_alt(&children, lines, ctx, prev_ext_delim, pending, out);
                }
                InlineNodeKind::Superscript => {
                    let children = inline.children_list();
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_atom("^");
                    out.extend_from(self.render_image_alt_with_delim(&children, lines, ctx, None));
                    out.push_atom("^");
                }
                InlineNodeKind::Subscript => {
                    let children = inline.children_list();
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_atom("~");
                    out.extend_from(self.render_image_alt_with_delim(&children, lines, ctx, None));
                    out.push_atom("~");
                }
                InlineNodeKind::Insert => {
                    let children = inline.children_list();
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        Some('+'),
                        ctx,
                        out,
                    );
                    out.push_atom("++");
                    out.extend_from(self.render_image_alt_with_delim(
                        &children,
                        lines,
                        ctx,
                        Some('+'),
                    ));
                    out.push_atom("++");
                    *prev_ext_delim = Some('+');
                }
                InlineNodeKind::Highlight => {
                    let children = inline.children_list();
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        Some('='),
                        ctx,
                        out,
                    );
                    out.push_atom("==");
                    out.extend_from(self.render_image_alt_with_delim(
                        &children,
                        lines,
                        ctx,
                        Some('='),
                    ));
                    out.push_atom("==");
                    *prev_ext_delim = Some('=');
                }
                InlineNodeKind::Link {
                    kind,
                    destination,
                    title,
                } => {
                    let starts_bracket = matches!(
                        kind,
                        LinkKind::Inline
                            | LinkKind::FullReference
                            | LinkKind::CollapsedReference
                            | LinkKind::ShortcutReference
                    );
                    self.flush_image_alt_pieces(
                        pending,
                        true,
                        starts_bracket,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    let allow_shortcut =
                        !self.next_starts_with_link_tail(inlines, idx + 1, ctx, None);
                    let children = inline.children_list();
                    out.extend_from(self.render_link(LinkRenderInput {
                        full_range: inline.range(),
                        kind: *kind,
                        label_range: inline.link_label_range(),
                        ref_label_range: inline.link_ref_label_range(),
                        destination,
                        title: title.as_deref(),
                        children: &children,
                        lines,
                        ctx,
                        allow_shortcut,
                        guard_task_shortcut: false,
                    }));
                }
                InlineNodeKind::FootnoteReference { label } => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        true,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_atom(&format!("[^{label}]"));
                }
                InlineNodeKind::InlineHtml => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    let raw = slice_in_lines_for_ctx(self.source, lines, inline.range(), ctx);
                    out.push_verbatim(&normalize_newlines(&raw));
                }
                InlineNodeKind::InlineMath { latex } => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_verbatim(&format!("${}$", normalize_newlines(latex)));
                }
                InlineNodeKind::DisplayMath { latex } => {
                    self.flush_image_alt_pieces(
                        pending,
                        false,
                        false,
                        prev_ext_delim,
                        None,
                        ctx,
                        out,
                    );
                    out.push_verbatim(&format!("$${}$$", normalize_newlines(latex)));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_image_alt_pieces(
        &self,
        pending: &mut Vec<TextPiece>,
        next_is_link: bool,
        followed_by_bracket: bool,
        prev_ext_delim: &mut Option<char>,
        next_ext_delim: Option<char>,
        ctx: InlineContext,
        out: &mut InlineBuf,
    ) {
        let prev = prev_ext_delim.take();
        if pending.is_empty() {
            return;
        }
        let collapse_spaces = ctx != InlineContext::Heading;
        let escaped = escape_text_run(
            pending,
            self.used_refs,
            self.tree.footnote_defs(),
            next_is_link,
            followed_by_bracket,
            prev,
            next_ext_delim,
            collapse_spaces,
        );
        out.push_atom(&escaped);
        pending.clear();
    }
}

fn ext_delim_of_inline(inline: &InlineNode) -> Option<char> {
    match inline.kind() {
        InlineNodeKind::Insert => Some('+'),
        InlineNodeKind::Highlight => Some('='),
        _ => None,
    }
}

struct LinkRenderInput<'a> {
    full_range: TextRange,
    kind: LinkKind,
    label_range: Option<TextRange>,
    ref_label_range: Option<TextRange>,
    destination: &'a str,
    title: Option<&'a str>,
    children: &'a InlineList,
    lines: &'a [TextLine],
    ctx: InlineContext,
    allow_shortcut: bool,
    guard_task_shortcut: bool,
}

fn is_text_run_inline(inline: &InlineNode) -> bool {
    matches!(
        inline.kind(),
        InlineNodeKind::Text | InlineNodeKind::Escape { .. }
    )
}

fn render_code_span(code: &str) -> String {
    let all_spaces = code.bytes().all(|b| b == b' ');
    let longest = longest_consecutive_char(code, '`');
    if longest > 0 {
        let fence: String = std::iter::repeat_n('`', longest + 1).collect();
        return format!("{fence} {code} {fence}");
    }
    if code.starts_with(' ') && code.ends_with(' ') && !all_spaces {
        return format!("` {code} `");
    }
    format!("`{code}`")
}

fn format_inline_link_buf(
    label: InlineBuf,
    destination: &str,
    title: Option<&str>,
) -> InlineBuf {
    let uri = serialize_link_destination(destination);
    let mut out = InlineBuf::new();
    out.push_atom("[");
    out.extend_from(label);
    match title.filter(|t| !t.is_empty()) {
        Some(title) => {
            let serialized_title = serialize_link_title(title);
            out.push_atom(&format!("]({uri} {serialized_title})"));
        }
        None => out.push_atom(&format!("]({uri})")),
    }
    out
}

fn slice_in_lines_for_ctx(
    source: &str,
    lines: &[TextLine],
    range: TextRange,
    ctx: InlineContext,
) -> String {
    let raw = slice_in_lines(source, lines, range);
    if ctx == InlineContext::TableCell {
        unescape_table_pipes(&raw).into_owned()
    } else {
        raw
    }
}

fn resolve_ref_key(
    source: &str,
    lines: &[TextLine],
    kind: LinkKind,
    label_range: Option<TextRange>,
    ref_label_range: Option<TextRange>,
    ctx: InlineContext,
) -> Option<LabelKey> {
    let range = match kind {
        LinkKind::FullReference => ref_label_range?,
        LinkKind::CollapsedReference | LinkKind::ShortcutReference => label_range?,
        _ => return None,
    };
    let raw = slice_in_lines_for_ctx(source, lines, range, ctx);
    let key = LabelKey::new(&raw);
    (!key.as_str().is_empty()).then_some(key)
}

/// Pre-collects all link reference keys that are actually referenced by a
/// reference link or image in `tree` so `escape_square_brackets` sees forward
/// references on the very first pass.
pub(super) fn collect_used_refs(
    source: &str,
    tree: &DocumentTree,
    link_defs: &BTreeMap<LabelKey, LinkDef>,
) -> BTreeSet<LabelKey> {
    let mut used = BTreeSet::new();
    for block in tree.root().walk() {
        match block.kind() {
            SyntaxKind::Heading | SyntaxKind::Paragraph => {
                if let (Some(lines), Some(inlines)) = (block.text_lines(), block.inlines()) {
                    collect_refs_in_inlines(
                        source,
                        &lines,
                        &inlines,
                        link_defs,
                        InlineContext::Paragraph,
                        &mut used,
                    );
                }
            }
            SyntaxKind::TableRow => {
                let Some(cells) = block.table_cells() else {
                    continue;
                };
                for (col, cell) in cells.iter().enumerate() {
                    let Some(inlines) = block.table_cell_inlines(col) else {
                        continue;
                    };
                    let cell_lines = [TextLine {
                        range: cell.content,
                        synthesized_spaces: 0,
                    }];
                    collect_refs_in_inlines(
                        source,
                        &cell_lines,
                        &inlines,
                        link_defs,
                        InlineContext::TableCell,
                        &mut used,
                    );
                }
            }
            _ => {}
        }
    }
    used
}

fn collect_refs_in_inlines(
    source: &str,
    lines: &[TextLine],
    inlines: &InlineList,
    link_defs: &BTreeMap<LabelKey, LinkDef>,
    ctx: InlineContext,
    used: &mut BTreeSet<LabelKey>,
) {
    for inline in inlines.walk() {
        match inline.kind() {
            InlineNodeKind::Link { kind, .. } | InlineNodeKind::Image { kind, .. } => {
                if let Some(key) = resolve_ref_key(
                    source,
                    lines,
                    *kind,
                    inline.link_label_range(),
                    inline.link_ref_label_range(),
                    ctx,
                ) && link_defs.contains_key(&key)
                {
                    used.insert(key);
                }
            }
            _ => {}
        }
    }
}
