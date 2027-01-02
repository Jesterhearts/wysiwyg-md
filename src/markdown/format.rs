use std::ops::Range;

use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::GraphemeIncomplete;
use unicode_segmentation::UnicodeSegmentation;

use super::DecodedEntity;
use super::Format;
use super::FormatText;
use super::Formats;
use super::HiddenLine;
use super::HiddenLineKind;
use super::Index;
use super::Link;
use super::LinkSyntax;
use super::Markdown;
use super::Style;
use super::Task;
use super::TaskState;
use super::Visibility;
use super::merge_ranges;
use super::selection::HiddenSyntaxSpan;
use crate::style::Color;
use crate::style::Effects;
use crate::theme::DEFAULT_THEME;
use crate::theme::Theme;
use crate::theme::ThemeColor;
use crate::theme::ThemeStyle;
use crate::theme::UNDERLINE_EFFECTS;
use crate::theme::has_underline_effect;

impl Index {
    #[cfg(test)]
    pub fn formats(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
    ) -> Markdown {
        self.formats_with_text_sizing(text, window, cursor, active_match, false)
    }

    #[cfg(test)]
    pub fn formats_with_text_sizing(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
    ) -> Markdown {
        self.formats_for_selection(text, window, cursor, cursor, active_match, text_sizing)
    }

    pub fn formats_for_selection(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        selection_anchor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
    ) -> Markdown {
        self.formats_for_selection_with_theme(
            text,
            window,
            cursor,
            selection_anchor,
            active_match,
            text_sizing,
            &DEFAULT_THEME,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn formats_for_selection_with_theme(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        selection_anchor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
        theme: &Theme,
    ) -> Markdown {
        let base = window.start;
        let mut result = vec![Format::default(); window.len() + 1];
        let mut revealed = 0;
        let mut links = Vec::new();
        let mut tasks = Vec::new();
        let mut images = Vec::new();
        let mut hidden_lines = Vec::new();
        let mut leading_reveal_content_start = None;
        let mut entity_starts = Vec::new();
        let mut foregrounds = Vec::new();
        let mut cached_line_end = 0usize;
        let mut cached_trimmed_line_end = 0usize;
        let reveal_ctx = RevealContext {
            cursor,
            selection_anchor,
            active_match,
            text_sizing,
        };
        let local_cursor = cursor.checked_sub(base).unwrap_or(usize::MAX);
        let first = self.spans.partition_point(|s| s.furthest_end <= base);
        let local = |i: usize| i.clamp(base, window.end) - base;
        let local_active = active_match
            .filter(|m| m.start < window.end && m.end > base)
            .map(|m| local(m.start)..local(m.end));
        for span in self.spans[first..]
            .iter()
            .take_while(|s| s.range.start < window.end)
        {
            let range = &span.range;
            if range.end <= base {
                continue;
            }
            match span.style {
                Style::Link(i) => {
                    let link = &self.links[i];
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= Effects::UNDERLINE;
                        if theme.markdown.link != ThemeColor::Inherit {
                            format.foreground = theme.markdown.link;
                        }
                    }
                    let link_revealed = match &link.syntax {
                        LinkSyntax::Inline { .. } => match self.delimiter_visibility(
                            span,
                            text,
                            base,
                            &window,
                            &reveal_ctx,
                            &mut revealed,
                        ) {
                            DelimiterVisibility::Hidden { open, close, .. } => {
                                hide_delimiter_pair(&mut result, base, window.end, open, close);
                                false
                            }
                            DelimiterVisibility::Revealed | DelimiterVisibility::None => true,
                        },
                        LinkSyntax::Segmented { outer, open, close } => is_syntax_revealed(
                            outer,
                            &(outer.start..outer.start.saturating_add(*open)),
                            &(outer.end.saturating_sub(*close)..outer.end),
                            &reveal_ctx,
                        ),
                        LinkSyntax::Plain { outer } => {
                            strictly_inside(outer, cursor)
                                || strictly_inside(outer, selection_anchor)
                        }
                    };
                    links.push(Link {
                        range: link.range.clone(),
                        target: link.target.clone(),
                        revealed: link_revealed,
                        span_len: link.span_len,
                    });
                }
                Style::LinkSyntax { .. } => {
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
                Style::Image(i) => {
                    images.push(self.images[i].clone());
                }
                Style::Math { display } => {
                    let width = if display { 2 } else { 1 };
                    if range.len() <= 2 * width {
                        continue;
                    }
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.foreground = theme.markdown.math_text;
                    }
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
                Style::Task(state) => {
                    if range.start >= base && range.end <= window.end && !range.is_empty() {
                        tasks.push(task_item(
                            range,
                            base,
                            state,
                            cursor,
                            active_match,
                            theme,
                            &mut result,
                        ));
                    }
                }
                Style::Bullet(depth) => {
                    if range.start >= base && range.end <= window.end {
                        bullet_item(
                            range,
                            base,
                            depth,
                            cursor,
                            active_match,
                            theme.markdown.bullet,
                            &mut result,
                        );
                    }
                }
                Style::QuoteBar(callout) => {
                    if range.start >= base && range.end <= window.end {
                        let is_revealed = (range.start..=range.end).contains(&cursor)
                            || active_match.is_some_and(|m| overlaps(m, range.clone()));
                        if !is_revealed {
                            let local_bar = range.start - base;
                            let color = callout
                                .map_or(theme.markdown.quote_bar, |c| c.color(&theme.semantic));
                            result[local_bar].text = FormatText::Static("\u{2502}");
                            result[local_bar].foreground = color;
                        }
                    }
                }
                Style::AlertTag(callout) => {
                    let color = callout.color(&theme.semantic);
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= Effects::BOLD;
                        format.foreground = color;
                    }
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
                Style::Rule => {
                    if range.start >= base {
                        horizontal_rule(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            cursor,
                            active_match,
                            theme.markdown.rule,
                            &mut result,
                        );
                    }
                }
                Style::Heading { level, .. } => {
                    if range.start >= base {
                        style_heading(
                            text,
                            base,
                            range.start..range.end.min(window.end),
                            level,
                            theme.markdown.heading_color(level),
                            &mut result,
                        );
                        if let DelimiterVisibility::Hidden { open, close, .. } = self
                            .delimiter_visibility(
                                span,
                                text,
                                base,
                                &window,
                                &reveal_ctx,
                                &mut revealed,
                            )
                        {
                            hide_delimiter_pair(&mut result, base, window.end, open, close);
                        }
                    }
                }
                Style::SetextHeading {
                    level,
                    content_start,
                    content_end,
                    underline_start,
                    underline_full_end,
                } => {
                    setext_heading(
                        base..window.end,
                        range,
                        level,
                        content_start..content_end,
                        underline_start..underline_full_end,
                        cursor,
                        active_match,
                        theme.markdown.heading_color(level),
                        &mut result,
                        &mut hidden_lines,
                    );
                }
                Style::Number(number) => {
                    if range.start >= base && range.end <= window.end {
                        number_item(
                            &mut result,
                            &text[range.start - base..range.end - base],
                            range.start - base,
                            number,
                            local_cursor,
                            local_active.as_ref(),
                            theme.markdown.number,
                        );
                    }
                }
                Style::Escape => {
                    if range.start >= base
                        && range.end <= window.end
                        && range.len() >= 2
                        && range.start >= revealed
                        && !(range.start < cursor && cursor < range.end)
                        && !(range.start < selection_anchor && selection_anchor < range.end)
                        && !active_match.is_some_and(|m| overlaps(m, range.start..range.end - 1))
                        && let Ok(prefix_len) = u8::try_from(range.len() - 1)
                    {
                        hide(
                            &mut result,
                            local(range.start)..local(range.end - 1),
                            Visibility::HiddenOpening,
                        );
                        result[local(range.end - 1)].text = FormatText::Escaped { prefix_len };
                    }
                }
                Style::HardBreak | Style::StandaloneBreak { .. } => {
                    if let DelimiterVisibility::Hidden { open, .. } = self.delimiter_visibility(
                        span,
                        text,
                        base,
                        &window,
                        &reveal_ctx,
                        &mut revealed,
                    ) {
                        hide(
                            &mut result,
                            local(open.start)..local(open.end),
                            Visibility::HiddenHardBreak,
                        );
                    }
                }
                Style::Entity(decoded) => {
                    if range.start >= base
                        && range.end <= window.end
                        && range.len() >= 2
                        && range.start >= revealed
                        && !(range.start < cursor && cursor < range.end)
                        && !(range.start < selection_anchor && selection_anchor < range.end)
                        && !active_match.is_some_and(|m| overlaps(m, range.clone()))
                        && let Ok(source_len) = u8::try_from(range.len())
                    {
                        let local_start = range.start - base;
                        let local_end = range.end - base;
                        result[local_start].text = FormatText::Entity(DecodedEntity {
                            text: decoded,
                            source_len,
                        });
                        entity_starts.push(local_start);
                        hide(
                            &mut result,
                            local_start + 1..local_end,
                            Visibility::HiddenClosing,
                        );
                    }
                }
                Style::Syntax(token) => {
                    apply_theme_style(
                        &mut result[local(range.start)..local(range.end)],
                        theme.syntax.style(token),
                    );
                }
                Style::InlineCode { open, close } => {
                    if (open == 0 && close == 0) || range.len() <= open + close {
                        continue;
                    }
                    apply_theme_style(
                        &mut result[local(range.start)..local(range.end)],
                        theme.markdown.inline_code,
                    );
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
                Style::InlineCodeRun => {
                    apply_theme_style(
                        &mut result[local(range.start)..local(range.end)],
                        theme.markdown.inline_code,
                    );
                }
                Style::Script {
                    open, close, kind, ..
                } => {
                    // Plain terminals cannot raise or lower text with OSC 66,
                    // so keep script delimiters visible unless text sizing is
                    // active.
                    if !text_sizing {
                        continue;
                    }
                    let inner_start = range.start + open;
                    let inner_end = range.end - close;
                    if let Some(script) = kind {
                        for format in &mut result[local(inner_start)..local(inner_end)] {
                            format.script = Some(script);
                        }
                    }
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
                Style::ScriptRun(kind) => {
                    if text_sizing {
                        for format in &mut result[local(range.start)..local(range.end)] {
                            format.script = Some(kind);
                        }
                    }
                }
                Style::Effect(effects) => {
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.modifiers |= effects;
                    }
                }
                Style::Foreground(rgb) => {
                    foregrounds.push((local(range.start)..local(range.end), rgb));
                }
                Style::Align(align) => {
                    for format in &mut result[local(range.start)..local(range.end)] {
                        format.align = Some(align);
                    }
                }
                Style::ContainerLines {
                    open,
                    inner_end,
                    close,
                    leading_reveal,
                } => {
                    if container_lines_hidden(
                        range,
                        open,
                        inner_end,
                        close,
                        leading_reveal,
                        &reveal_ctx,
                    ) {
                        match open {
                            super::ContainerTagHide::StandaloneLine {
                                start,
                                content_end,
                                full_end,
                            } => {
                                if start >= base && start < window.end {
                                    let end = full_end.min(window.end);
                                    if start < end {
                                        hidden_lines.push(HiddenLine {
                                            range: start..end,
                                            kind: HiddenLineKind::HtmlContainer {
                                                content_end: content_end.min(end),
                                            },
                                        });
                                    }
                                }
                            }
                            super::ContainerTagHide::InlineTag { start, end } => {
                                if start < window.end && end > base {
                                    hide(
                                        &mut result,
                                        local(start)..local(end),
                                        Visibility::HiddenOpening,
                                    );
                                }
                            }
                        }
                        match close {
                            super::ContainerTagHide::StandaloneLine {
                                start,
                                content_end,
                                full_end,
                            } => {
                                if start >= base && start < window.end {
                                    let end = full_end.min(window.end);
                                    if start < end {
                                        hidden_lines.push(HiddenLine {
                                            range: start..end,
                                            kind: HiddenLineKind::HtmlContainer {
                                                content_end: content_end.min(end),
                                            },
                                        });
                                    }
                                }
                            }
                            super::ContainerTagHide::InlineTag { start, end } => {
                                if start < window.end && end > base {
                                    hide(
                                        &mut result,
                                        local(start)..local(end),
                                        Visibility::HiddenClosing,
                                    );
                                }
                            }
                        }
                    } else if let Some((content_start, first_line_end)) = leading_reveal
                        && let super::ContainerTagHide::StandaloneLine { full_end, .. } = open
                        && (full_end..=first_line_end).contains(&cursor)
                    {
                        leading_reveal_content_start = Some(content_start);
                    }
                }
                Style::InlineBreak => {
                    if range.start >= base
                        && range.end <= window.end
                        && range.start >= revealed
                        && !active_match.is_some_and(|m| overlaps(m, range.clone()))
                    {
                        if range.end > cached_line_end {
                            let (raw_end, trimmed_end) = line_ends_after(text, base, range.end);
                            cached_line_end = raw_end;
                            cached_trimmed_line_end = trimmed_end;
                        }
                        let trimmed_end = cached_trimmed_line_end;
                        let bytes = text.as_bytes();
                        let trailing_before_hidden_closing = range.end < trimmed_end
                            && (range.end..trimmed_end).all(|pos| {
                                result[pos - base].visibility == Visibility::HiddenClosing
                                    || matches!(bytes[pos - base], b' ' | b'\t' | b'\x0C')
                            });
                        if trailing_before_hidden_closing {
                            if !(range.start..=range.end).contains(&cursor)
                                && !(range.start..=range.end).contains(&selection_anchor)
                            {
                                hide(
                                    &mut result,
                                    local(range.start)..local(range.end),
                                    Visibility::HiddenHardBreak,
                                );
                            }
                        } else if !strictly_inside(range, cursor)
                            && !strictly_inside(range, selection_anchor)
                            && let Ok(source_len) = u16::try_from(range.len())
                        {
                            let local_start = range.start - base;
                            let local_end = range.end - base;
                            result[local_start].text = FormatText::LineBreak(source_len);
                            if local_start + 1 < local_end {
                                hide(
                                    &mut result,
                                    local_start + 1..local_end,
                                    Visibility::HiddenClosing,
                                );
                            }
                        }
                    }
                }
                Style::TableBreak => {
                    if range.start >= base
                        && range.end <= window.end
                        && range.start >= revealed
                        && !strictly_inside(range, cursor)
                        && !strictly_inside(range, selection_anchor)
                        && !active_match.is_some_and(|m| overlaps(m, range.clone()))
                        && let Ok(source_len) = u16::try_from(range.len())
                    {
                        let local_start = range.start - base;
                        let local_end = range.end - base;
                        result[local_start].text = FormatText::LineBreak(source_len);
                        if local_start + 1 < local_end {
                            hide(
                                &mut result,
                                local_start + 1..local_end,
                                Visibility::HiddenClosing,
                            );
                        }
                    }
                }
                Style::Inline {
                    open,
                    close,
                    effects,
                } => {
                    if (open == 0 && close == 0) || range.len() <= open + close {
                        continue;
                    }
                    if effects != Effects::new() {
                        for format in &mut result[local(range.start)..local(range.end)] {
                            format.modifiers |= effects;
                        }
                    }
                    // Reveal the whole nested expression, including both pairs
                    // in _**x**_.
                    if let DelimiterVisibility::Hidden { open, close, .. } = self
                        .delimiter_visibility(span, text, base, &window, &reveal_ctx, &mut revealed)
                    {
                        hide_delimiter_pair(&mut result, base, window.end, open, close);
                    }
                }
            }
        }
        // Apply explicit HTML foreground colors after theme styles (such as
        // links, headings, and inline code) so adjacent merged color runs and
        // colored containers never lose their explicit color to a theme.
        for (fg_range, rgb) in foregrounds {
            let color = ThemeColor::Color(Color::Rgb(rgb));
            for format in &mut result[fg_range] {
                format.foreground = color;
            }
        }
        if !entity_starts.is_empty() {
            revert_merging_entities(text, &mut result, &entity_starts);
        }
        sort_hidden_lines(&mut hidden_lines);
        let first_no_img = self.no_images.partition_point(|r| r.end <= base);
        for range in self.no_images[first_no_img..]
            .iter()
            .take_while(|r| r.start < window.end)
        {
            for format in &mut result[local(range.start)..local(range.end)] {
                format.no_image = true;
            }
        }
        let first = self.tables.partition_point(|r| r.start < base);
        let tables = self.tables[first..]
            .iter()
            .take_while(|r| r.start < window.end)
            .cloned()
            .collect();
        let first_code = self.code_blocks.partition_point(|r| r.end < base);
        let code_blocks = self.code_blocks[first_code..]
            .iter()
            .take_while(|r| r.start <= window.end)
            .cloned()
            .collect();
        let details = self
            .details
            .iter()
            .filter(|d| d.range.end > base && d.range.start < window.end)
            .cloned()
            .collect();
        let first_no_spell = self.no_spell.partition_point(|r| r.end <= base);
        let no_spell = self.no_spell[first_no_spell..]
            .iter()
            .take_while(|r| r.start < window.end)
            .cloned()
            .collect();
        Markdown {
            formats: Formats {
                start: base,
                bytes: result,
            },
            links,
            tasks,
            images,
            tables,
            code_blocks,
            details,
            hidden_lines,
            leading_reveal_content_start,
            no_spell,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect_hidden_spans(
        &self,
        text: &str,
        window: Range<usize>,
        cursor: usize,
        selection_anchor: usize,
        active_match: Option<&Range<usize>>,
        text_sizing: bool,
        out: &mut Vec<HiddenSyntaxSpan>,
    ) {
        if window.is_empty() {
            return;
        }
        let ctx = RevealContext {
            cursor,
            selection_anchor,
            active_match,
            text_sizing,
        };
        let mut revealed = 0;
        let mut closing_ranges: Vec<Range<usize>> = Vec::new();
        let mut inline_breaks: Vec<Range<usize>> = Vec::new();
        let first = self
            .spans
            .partition_point(|s| s.furthest_end <= window.start);
        for span in self.spans[first..]
            .iter()
            .take_while(|s| s.range.start < window.end)
        {
            if span.range.end <= window.start {
                continue;
            }
            if matches!(span.style, Style::InlineBreak) {
                let range = &span.range;
                if range.start >= window.start
                    && range.end <= window.end
                    && range.start >= revealed
                    && !(range.start..=range.end).contains(&ctx.cursor)
                    && !(range.start..=range.end).contains(&ctx.selection_anchor)
                    && !ctx.active_match.is_some_and(|m| overlaps(m, range.clone()))
                {
                    inline_breaks.push(range.clone());
                }
                continue;
            }
            if let DelimiterVisibility::Hidden {
                open,
                close,
                hard_break,
            } = self.delimiter_visibility(span, text, 0, &window, &ctx, &mut revealed)
            {
                let inner = if hard_break {
                    span.range.start..span.range.start
                } else {
                    open.end..close.start
                };
                if span.range.start <= inner.start
                    && inner.start <= inner.end
                    && inner.end <= span.range.end
                    && (span.range.start < inner.start || inner.end < span.range.end)
                {
                    if !hard_break && inner.end < span.range.end {
                        closing_ranges.push(inner.end..span.range.end);
                    }
                    out.push(HiddenSyntaxSpan {
                        outer: span.range.clone(),
                        inner,
                    });
                }
            }
        }
        if !inline_breaks.is_empty() && !closing_ranges.is_empty() {
            merge_ranges(&mut closing_ranges);
            let mut cached_line_end = 0usize;
            let mut cached_trimmed_line_end = 0usize;
            for br in inline_breaks {
                if br.end > cached_line_end {
                    let (raw_end, trimmed_end) = line_ends_after(text, 0, br.end);
                    cached_line_end = raw_end;
                    cached_trimmed_line_end = trimmed_end;
                }
                if br.end < cached_trimmed_line_end
                    && closing_or_hws_covers(
                        text.as_bytes(),
                        0,
                        &closing_ranges,
                        br.end,
                        cached_trimmed_line_end,
                    )
                {
                    out.push(HiddenSyntaxSpan {
                        outer: br.clone(),
                        inner: br.start..br.start,
                    });
                }
            }
        }
    }

    fn delimiter_visibility(
        &self,
        span: &super::Span,
        text: &str,
        base: usize,
        window: &Range<usize>,
        ctx: &RevealContext<'_>,
        revealed: &mut usize,
    ) -> DelimiterVisibility {
        let range = &span.range;
        match span.style {
            Style::Link(i) => match &self.links[i].syntax {
                LinkSyntax::Inline { label } => {
                    let open = range.start..label.start;
                    let close = label.end..range.end;
                    if is_syntax_revealed(range, &open, &close, ctx) {
                        DelimiterVisibility::Revealed
                    } else {
                        DelimiterVisibility::Hidden {
                            open,
                            close,
                            hard_break: false,
                        }
                    }
                }
                LinkSyntax::Segmented { .. } | LinkSyntax::Plain { .. } => {
                    DelimiterVisibility::None
                }
            },
            Style::LinkSyntax { open, close } => {
                if range.len() <= open + close {
                    return DelimiterVisibility::None;
                }
                let open_range = range.start..range.start + open;
                let close_range = range.end - close..range.end;
                if is_syntax_revealed(range, &open_range, &close_range, ctx) {
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: open_range,
                        close: close_range,
                        hard_break: false,
                    }
                }
            }
            Style::Math { display } => {
                let width = if display { 2 } else { 1 };
                if range.len() <= 2 * width {
                    return DelimiterVisibility::None;
                }
                let (reveal_start, reveal_end) = if display {
                    math_line_bounds(text, base, range)
                } else {
                    (range.start, range.end)
                };
                if range.start < *revealed
                    || (reveal_start..=reveal_end).contains(&ctx.cursor)
                    || strictly_inside(range, ctx.selection_anchor)
                    || ctx.active_match.is_some_and(|m| overlaps(m, range.clone()))
                {
                    *revealed = (*revealed).max(range.end);
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: range.start..range.start + width,
                        close: range.end - width..range.end,
                        hard_break: false,
                    }
                }
            }
            Style::AlertTag(_) => {
                if range.len() < 3 {
                    return DelimiterVisibility::None;
                }
                if (range.start..=range.end).contains(&ctx.cursor)
                    || strictly_inside(range, ctx.selection_anchor)
                    || ctx.active_match.is_some_and(|m| overlaps(m, range.clone()))
                {
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: range.start..range.start + 2,
                        close: range.end - 1..range.end,
                        hard_break: false,
                    }
                }
            }
            Style::Heading {
                open_end, close, ..
            } => {
                if range.start < window.start {
                    return DelimiterVisibility::None;
                }
                let clipped_end = range.end.min(window.end);
                let clipped_open_end = open_end.min(window.end);
                let first = line_start_before(text, base, range.start);
                let syntax_matched = ctx.active_match.is_some_and(|m| {
                    overlaps(m, range.start..clipped_open_end)
                        || close.is_some_and(|(cs, ce)| overlaps(m, cs..ce))
                });
                if (first..=clipped_end).contains(&ctx.cursor)
                    || strictly_inside(range, ctx.selection_anchor)
                    || syntax_matched
                {
                    DelimiterVisibility::Revealed
                } else {
                    let close_range = close.map_or(range.end..range.end, |(cs, ce)| {
                        let start = cs.clamp(open_end, range.end);
                        let end = ce.clamp(start, range.end);
                        start..end
                    });
                    DelimiterVisibility::Hidden {
                        open: range.start..open_end.min(range.end),
                        close: close_range,
                        hard_break: false,
                    }
                }
            }
            Style::HardBreak => {
                if range.start < window.start || range.end > window.end {
                    return DelimiterVisibility::None;
                }
                if range.start < *revealed
                    || (range.start..=range.end).contains(&ctx.cursor)
                    || (range.start..=range.end).contains(&ctx.selection_anchor)
                    || ctx.active_match.is_some_and(|m| overlaps(m, range.clone()))
                {
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: range.clone(),
                        close: range.end..range.end,
                        hard_break: true,
                    }
                }
            }
            Style::StandaloneBreak {
                reveal_start,
                reveal_end,
            } => {
                if range.start < window.start || range.end > window.end {
                    return DelimiterVisibility::None;
                }
                if range.start < *revealed
                    || (reveal_start..=reveal_end).contains(&ctx.cursor)
                    || (reveal_start..=reveal_end).contains(&ctx.selection_anchor)
                    || ctx.active_match.is_some_and(|m| overlaps(m, range.clone()))
                {
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: range.clone(),
                        close: range.end..range.end,
                        hard_break: true,
                    }
                }
            }
            Style::InlineCode { open, close } | Style::Inline { open, close, .. } => {
                if (open == 0 && close == 0) || range.len() <= open + close {
                    return DelimiterVisibility::None;
                }
                let open_range = range.start..range.start + open;
                let close_range = range.end - close..range.end;
                if range.start < *revealed
                    || is_syntax_revealed(range, &open_range, &close_range, ctx)
                {
                    *revealed = (*revealed).max(range.end);
                    DelimiterVisibility::Revealed
                } else {
                    DelimiterVisibility::Hidden {
                        open: open_range,
                        close: close_range,
                        hard_break: false,
                    }
                }
            }
            Style::Script {
                open,
                close,
                hide_delimiters,
                ..
            } => {
                if !ctx.text_sizing || range.len() < open + close {
                    return DelimiterVisibility::None;
                }
                let open_range = range.start..range.start + open;
                let close_range = range.end - close..range.end;
                if range.start < *revealed
                    || is_syntax_revealed(range, &open_range, &close_range, ctx)
                {
                    *revealed = (*revealed).max(range.end);
                    DelimiterVisibility::Revealed
                } else if hide_delimiters {
                    DelimiterVisibility::Hidden {
                        open: open_range,
                        close: close_range,
                        hard_break: false,
                    }
                } else {
                    DelimiterVisibility::None
                }
            }
            Style::ContainerLines {
                open,
                inner_end,
                close,
                leading_reveal,
            } => {
                let inner_start = open.hide_range().end;
                if container_lines_hidden(range, open, inner_end, close, leading_reveal, ctx)
                    && inner_start <= inner_end
                {
                    DelimiterVisibility::Hidden {
                        open: range.start..inner_start,
                        close: inner_end..range.end,
                        hard_break: false,
                    }
                } else {
                    DelimiterVisibility::None
                }
            }
            _ => DelimiterVisibility::None,
        }
    }
}

struct RevealContext<'a> {
    cursor: usize,
    selection_anchor: usize,
    active_match: Option<&'a Range<usize>>,
    text_sizing: bool,
}

enum DelimiterVisibility {
    None,
    Revealed,
    Hidden {
        open: Range<usize>,
        close: Range<usize>,
        hard_break: bool,
    },
}

/// Returns true when both opening and closing tags of a `Style::ContainerLines`
/// span stay hidden as a matched pair.
///
/// Moving the cursor onto either tag, onto the first visible source line when
/// the container starts at byte 0, matching either tag in find, or making a
/// non-empty selection that partially crosses either tag without covering the
/// whole container reveals both tags together so neither tag is ever hidden
/// while its partner is visible. Full-container selections keep both tags
/// hidden so cutting removes the matched pair cleanly.
///
/// Design rationale: row-0 reveal for leading HTML containers intentionally
/// uses the first visible physical source line (`leading_reveal`) rather than
/// soft-wrapped visual row 0. Keeping delimiter visibility a pure function of
/// source offsets matches headings, Setext headings, `<br>`, and inline styles,
/// preserves one-way `md-syntax -> markdown -> layout -> editor` data flow
/// without two-pass viewport formatting, avoids per-frame source scans by
/// caching the first-line bounds in `md-syntax`, and keeps closing tags
/// revealed when scrolled far below row 0. `Page::follow` separately restricts
/// pulling row 0 into view to visual row 0 so wrapped continuation rows never
/// yank the viewport upward.
fn container_lines_hidden(
    range: &Range<usize>,
    open: super::ContainerTagHide,
    inner_end: usize,
    close: super::ContainerTagHide,
    leading_reveal: Option<(usize, usize)>,
    ctx: &RevealContext<'_>,
) -> bool {
    let open_match = open.match_range();
    let close_match = close.match_range();
    if ctx
        .active_match
        .is_some_and(|m| overlaps(m, open_match) || overlaps(m, close_match))
    {
        return false;
    }
    let sel_start = ctx.cursor.min(ctx.selection_anchor);
    let sel_end = ctx.cursor.max(ctx.selection_anchor);
    if sel_start < sel_end {
        if sel_start <= range.start && range.end <= sel_end {
            return true;
        }
        let open_hide = open.hide_range();
        let close_hide = close.hide_range();
        let sel_touches_open = sel_start < open_hide.end && range.start < sel_end;
        let sel_touches_close = sel_start < close_hide.end && inner_end < sel_end;
        if sel_touches_open || sel_touches_close {
            return false;
        }
    }
    let open_reveal = open.reveal_range();
    let close_reveal = close.reveal_range();
    let mut open_revealed =
        open_reveal.contains(&ctx.cursor) || open_reveal.contains(&ctx.selection_anchor);
    if !open_revealed && let Some((content_start, first_line_end)) = leading_reveal {
        let leading_range = (*open_reveal.start()).min(content_start)..=first_line_end;
        if leading_range.contains(&ctx.cursor) || leading_range.contains(&ctx.selection_anchor) {
            open_revealed = true;
        }
    }
    !open_revealed
        && !close_reveal.contains(&ctx.cursor)
        && !close_reveal.contains(&ctx.selection_anchor)
}

/// Sorts hidden lines in document order while keeping consecutive hidden lines
/// separate (so nested or adjacent standalone HTML container tags remain
/// individual vertical cursor stops) and dropping any overlapping duplicate.
fn sort_hidden_lines(hidden_lines: &mut Vec<HiddenLine>) {
    if hidden_lines.len() <= 1 {
        return;
    }
    hidden_lines.sort_unstable_by_key(|h| (h.range.start, h.range.end));
    let mut write = 0usize;
    for read in 1..hidden_lines.len() {
        if hidden_lines[read].range.start >= hidden_lines[write].range.end {
            write += 1;
            hidden_lines[write] = hidden_lines[read].clone();
        }
    }
    hidden_lines.truncate(write + 1);
}

fn strictly_inside(
    range: &Range<usize>,
    offset: usize,
) -> bool {
    range.start < offset && offset < range.end
}

fn line_start_before(
    text: &str,
    base: usize,
    offset: usize,
) -> usize {
    let local = offset.saturating_sub(base).min(text.len());
    base + text[..local].rfind('\n').map_or(0, |i| i + 1)
}

/// Returns `(raw_line_end, trimmed_line_end)` for the physical line containing
/// `offset`, where `trimmed_line_end` strips trailing horizontal ASCII
/// whitespace (` `, `\t`, `\x0C`) before the line ending.
fn line_ends_after(
    text: &str,
    base: usize,
    offset: usize,
) -> (usize, usize) {
    let bytes = text.as_bytes();
    let local = offset.saturating_sub(base).min(bytes.len());
    let rel = bytes[local..]
        .iter()
        .position(|&b| matches!(b, b'\n' | b'\r'))
        .unwrap_or(bytes.len() - local);
    let raw_local = local + rel;
    let mut trimmed_local = raw_local;
    while trimmed_local > local && matches!(bytes[trimmed_local - 1], b' ' | b'\t' | b'\x0C') {
        trimmed_local -= 1;
    }
    (base + raw_local, base + trimmed_local)
}

fn closing_or_hws_covers(
    bytes: &[u8],
    base: usize,
    closing_ranges: &[Range<usize>],
    start: usize,
    end: usize,
) -> bool {
    if start >= end {
        return false;
    }
    let mut idx = closing_ranges.partition_point(|r| r.end <= start);
    let mut pos = start;
    let mut saw_closing = false;
    while pos < end {
        if let Some(r) = closing_ranges.get(idx)
            && r.start <= pos
            && pos < r.end
        {
            saw_closing = true;
            pos = r.end.min(end);
            idx += 1;
            continue;
        }
        if matches!(bytes[pos - base], b' ' | b'\t' | b'\x0C') {
            pos += 1;
            continue;
        }
        return false;
    }
    saw_closing
}

fn overlaps(
    a: &Range<usize>,
    b: Range<usize>,
) -> bool {
    a.start < b.end && b.start < a.end
}

fn math_line_bounds(
    text: &str,
    base: usize,
    range: &Range<usize>,
) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut start = range.start;
    if start >= base && start <= base + bytes.len() {
        let mut local = start - base;
        while local > 0 && matches!(bytes[local - 1], b' ' | b'\t') {
            local -= 1;
        }
        start = base + local;
    }
    let mut end = range.end;
    if end >= base && end <= base + bytes.len() {
        let mut local = end - base;
        while local < bytes.len() && matches!(bytes[local], b' ' | b'\t') {
            local += 1;
        }
        end = base + local;
    }
    (start, end)
}

fn number_item(
    formats: &mut [Format],
    digits: &str,
    start: usize,
    number: u64,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    color: ThemeColor,
) {
    let end = start + digits.len();
    if digits.is_empty() {
        return;
    }
    if color != ThemeColor::Inherit {
        for format in &mut formats[start..end] {
            format.foreground = color;
        }
    }
    // Keep the original digits editable, even when the preview is shorter.
    if (start..=end).contains(&cursor)
        || active_match.is_some_and(|m| m.start < end && start < m.end)
    {
        return;
    }
    // Preserve individual click targets when the source is already correct.
    if digits == number.to_string() {
        return;
    }
    formats[start].text = FormatText::ListNumber(number);
    hide(formats, start + 1..end, Visibility::HiddenClosing);
}

fn task_glyph_and_color(
    state: TaskState,
    theme: &Theme,
) -> (&'static str, ThemeColor) {
    match state {
        TaskState::Unchecked => ("\u{2610}", theme.markdown.task_unchecked),
        TaskState::Checked => ("\u{2611}", theme.markdown.task_checked),
        TaskState::Partial => ("\u{25E9}", theme.semantic.warning),
        TaskState::Canceled => ("\u{2612}", theme.semantic.error),
    }
}

fn task_item(
    range: &Range<usize>,
    base: usize,
    state: TaskState,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    theme: &Theme,
    formats: &mut [Format],
) -> Task {
    let start = range.start - base;
    let end = range.end - base;
    let is_revealed = (range.start + 1..range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, range.clone()));
    let (glyph, color) = task_glyph_and_color(state, theme);
    if color != ThemeColor::Inherit {
        for format in &mut formats[start..end] {
            format.foreground = color;
        }
    }
    if !is_revealed {
        formats[start].text = FormatText::Static(glyph);
        hide(formats, start + 1..end, Visibility::HiddenClosing);
    }
    Task {
        range: range.clone(),
        state,
        revealed: is_revealed,
    }
}

fn bullet_item(
    range: &Range<usize>,
    base: usize,
    depth: u8,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    color: ThemeColor,
    formats: &mut [Format],
) {
    if range.is_empty() {
        return;
    }
    let start = range.start - base;
    let end = range.end - base;
    if color != ThemeColor::Inherit {
        for format in &mut formats[start..end] {
            format.foreground = color;
        }
    }
    if (range.start..=range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, range.clone()))
    {
        return;
    }
    formats[start].text = FormatText::Static(match depth {
        0 => "\u{2022}",
        1 => "\u{25E6}",
        _ => "\u{25AA}",
    });
}

fn apply_theme_style(
    formats: &mut [Format],
    style: ThemeStyle,
) {
    let replaces_underline = has_underline_effect(style.effects);
    for format in formats {
        if replaces_underline {
            format.modifiers = format.modifiers.remove(UNDERLINE_EFFECTS);
        }
        format.modifiers |= style.effects;
        if style.fg != ThemeColor::Inherit {
            format.foreground = style.fg;
        }
        if style.bg != ThemeColor::Inherit {
            format.background = style.bg;
        }
        if style.underline_color != ThemeColor::Inherit {
            format.underline_color = style.underline_color;
        }
    }
}

fn horizontal_rule(
    text: &str,
    base: usize,
    range: Range<usize>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    color: ThemeColor,
    formats: &mut [Format],
) {
    if range.is_empty() {
        return;
    }
    let local_start = range.start - base;
    let local_end = range.end - base;
    let full_line_start = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    if (base + full_line_start..=range.end).contains(&cursor)
        || active_match.is_some_and(|m| overlaps(m, base + full_line_start..range.end))
    {
        return;
    }
    formats[local_start].text = FormatText::Rule;
    formats[local_start].foreground = color;
    if local_start + 1 < local_end {
        hide(
            formats,
            local_start + 1..local_end,
            Visibility::HiddenClosing,
        );
    }
}

fn is_syntax_revealed(
    outer: &Range<usize>,
    open: &Range<usize>,
    close: &Range<usize>,
    ctx: &RevealContext<'_>,
) -> bool {
    strictly_inside(outer, ctx.cursor)
        || strictly_inside(outer, ctx.selection_anchor)
        || ctx
            .active_match
            .is_some_and(|m| overlaps(m, open.clone()) || overlaps(m, close.clone()))
}

fn hide_delimiter_pair(
    formats: &mut [Format],
    base: usize,
    window_end: usize,
    open: Range<usize>,
    close: Range<usize>,
) {
    let local = |i: usize| i.clamp(base, window_end) - base;
    hide(
        formats,
        local(open.start)..local(open.end),
        Visibility::HiddenOpening,
    );
    hide(
        formats,
        local(close.start)..local(close.end),
        Visibility::HiddenClosing,
    );
}

fn hide(
    formats: &mut [Format],
    range: Range<usize>,
    visibility: Visibility,
) {
    for format in &mut formats[range] {
        format.visibility = visibility;
    }
}

/// Reverts any decoded entity that would merge into one grapheme cluster with
/// its actual rendered neighbor on screen (after all hidden Markdown syntax has
/// been resolved), such as `&#x1F1FA;&#x1F1F8;`, `[&#x1F1FA;](url)&#x1F1F8;`,
/// or `[&#x1F44D;](url)\u{1F3FD}`.
fn revert_merging_entities(
    text: &str,
    formats: &mut [Format],
    entity_starts: &[usize],
) {
    let bytes = text.as_bytes();
    let limit = bytes.len().min(formats.len().saturating_sub(1));
    for &local_start in entity_starts {
        let FormatText::Entity(entity) = formats[local_start].text else {
            continue;
        };
        let local_end = local_start + usize::from(entity.source_len);
        if local_end > limit {
            continue;
        }
        let ent_str = entity.text.as_str();
        let mut merges = false;

        // Check the immediately preceding visible glyph on this line.
        let mut k = local_start;
        while k > 0 {
            if matches!(bytes[k - 1], b'\n' | b'\r') {
                break;
            }
            if !formats[k - 1].is_hidden() {
                let prev = k - 1;
                merges = match formats[prev].text {
                    FormatText::Entity(prev_ent) => !two_graphemes(prev_ent.text.as_str(), ent_str),
                    FormatText::Static(s) => !two_graphemes(s, ent_str),
                    FormatText::ListNumber(_) | FormatText::Rule | FormatText::LineBreak(_) => {
                        false
                    }
                    FormatText::Source | FormatText::Escaped { .. } => {
                        let end = prev + 1;
                        if text.is_char_boundary(end) {
                            !two_graphemes(last_grapheme_before(text, end), ent_str)
                        } else {
                            false
                        }
                    }
                };
                break;
            }
            k -= 1;
        }

        // Check the immediately following non-entity visible glyph on this line
        // (adjacent decoded entities are handled by the later entity's left
        // check so the first stays decoded and the second stays literal, unless
        // a Unicode Prepend character would still merge with the reverted `&`).
        if !merges {
            let mut n = local_end;
            while n < limit {
                if matches!(bytes[n], b'\n' | b'\r') {
                    break;
                }
                if !formats[n].is_hidden() {
                    merges = match formats[n].text {
                        FormatText::Entity(_) => !two_graphemes(ent_str, "&"),
                        FormatText::ListNumber(_) | FormatText::Rule | FormatText::LineBreak(_) => {
                            false
                        }
                        FormatText::Static(s) => !two_graphemes(ent_str, s),
                        FormatText::Source | FormatText::Escaped { .. } => {
                            if text.is_char_boundary(n) {
                                let next_g = text[n..].graphemes(true).next().unwrap_or("");
                                !two_graphemes(ent_str, next_g)
                            } else {
                                false
                            }
                        }
                    };
                    break;
                }
                n += 1;
            }
        }

        if merges {
            formats[local_start].text = FormatText::Source;
            for format in &mut formats[local_start + 1..local_end] {
                format.visibility = Visibility::Visible;
            }
        }
    }
}

fn last_grapheme_before(
    text: &str,
    end: usize,
) -> &str {
    if end == 0 {
        return "";
    }
    const CHUNK: usize = 64;
    let mut chunk_end = end;
    let mut chunk_start = chunk_end.saturating_sub(CHUNK);
    while chunk_start > 0 && !text.is_char_boundary(chunk_start) {
        chunk_start -= 1;
    }
    let mut cursor = GraphemeCursor::new(end, text.len(), true);
    loop {
        match cursor.prev_boundary(&text[chunk_start..chunk_end], chunk_start) {
            Ok(Some(start)) => return &text[start..end],
            Ok(None) => return &text[..end],
            Err(GraphemeIncomplete::PreContext(needed)) => {
                if needed == 0 {
                    return &text[..end];
                }
                let mut prev_start = needed.saturating_sub(CHUNK);
                while prev_start > 0 && !text.is_char_boundary(prev_start) {
                    prev_start -= 1;
                }
                cursor.provide_context(&text[prev_start..needed], prev_start);
            }
            Err(GraphemeIncomplete::PrevChunk) => {
                if chunk_start == 0 {
                    return &text[..end];
                }
                chunk_end = chunk_start;
                chunk_start = chunk_end.saturating_sub(CHUNK);
                while chunk_start > 0 && !text.is_char_boundary(chunk_start) {
                    chunk_start -= 1;
                }
            }
            Err(_) => return "",
        }
    }
}

fn two_graphemes(
    left: &str,
    right: &str,
) -> bool {
    if left.is_empty() || right.is_empty() || (left.is_ascii() && right.is_ascii()) {
        return true;
    }
    let mut combined = String::with_capacity(left.len() + right.len());
    combined.push_str(left);
    combined.push_str(right);
    let mut cursor = GraphemeCursor::new(left.len(), combined.len(), true);
    matches!(cursor.is_boundary(&combined, 0), Ok(true))
}

fn style_heading(
    text: &str,
    base: usize,
    range: Range<usize>,
    level: usize,
    color: ThemeColor,
    formats: &mut [Format],
) {
    let local_start = range.start - base;
    let local_end = range.end - base;
    let first = text[..local_start].rfind('\n').map_or(0, |i| i + 1);
    for format in &mut formats[first..=local_end] {
        format.heading = Some(level);
        format.modifiers |= Effects::BOLD;
    }
    if color != ThemeColor::Inherit {
        for format in &mut formats[local_start..=local_end] {
            format.foreground = color;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn setext_heading(
    window: Range<usize>,
    range: &Range<usize>,
    level: usize,
    content: Range<usize>,
    underline: Range<usize>,
    cursor: usize,
    active_match: Option<&Range<usize>>,
    color: ThemeColor,
    formats: &mut [Format],
    hidden_lines: &mut Vec<HiddenLine>,
) {
    if content.end >= window.start && range.start <= window.end {
        let local_start = range.start.clamp(window.start, window.end) - window.start;
        let local_end = content.end.clamp(window.start, window.end) - window.start;
        for format in &mut formats[local_start..=local_end] {
            format.heading = Some(level);
            format.modifiers |= Effects::BOLD;
        }
    }
    if color != ThemeColor::Inherit && content.end >= window.start && content.start <= window.end {
        let local_start = content.start.clamp(window.start, window.end) - window.start;
        let local_end = content.end.clamp(window.start, window.end) - window.start;
        for format in &mut formats[local_start..=local_end] {
            format.foreground = color;
        }
    }
    let cursor_inside = (range.start..=range.end).contains(&cursor);
    let underline_matched = active_match.is_some_and(|m| overlaps(m, underline.clone()));
    if !cursor_inside
        && !underline_matched
        && underline.start >= window.start
        && underline.start < window.end
    {
        let end = underline.end.min(window.end);
        if underline.start < end {
            hidden_lines.push(HiddenLine {
                range: underline.start..end,
                kind: HiddenLineKind::SetextUnderline,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crate::document::Document;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::layout::test_layout as layout;
    use crate::layout::test_preview as preview;
    use crate::markdown::Target;
    use crate::render::scaled;
    use crate::selection::Selection;
    use crate::style::AnsiColor;
    use crate::style::Effects;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn links_use_markdown_ranges_and_visible_cells() {
        let text = "a [**go**][ref] `[x](bad)`\n\n[ref]: next.md\n\n<https://example.org>";
        let page = layout(text, text.len(), 12, 10, false);
        assert_eq!(
            page.link(3, page.hit(3, 0, 0, 10).unwrap()),
            Some(&Target::Url("next.md".into()))
        );
        assert_eq!(page.link(11, page.hit(11, 0, 0, 10).unwrap()), None);
        for (index, row) in page.rows.iter().enumerate() {
            for glyph in &row.glyphs {
                let target = page.link(glyph.x, (index, glyph.offset));
                let expected = match glyph.offset {
                    2..=14 => Some(Target::Url("next.md".into())),
                    i if i >= text.find('<').unwrap() => {
                        Some(Target::Url("https://example.org".into()))
                    }
                    _ => None,
                };
                assert_eq!(target, expected.as_ref());
                assert_eq!(
                    glyph.modifiers.contains(Effects::UNDERLINE),
                    expected.is_some()
                );
            }
        }
    }

    #[test]
    fn extra_heading_whitespace_and_inline_markers() {
        assert_eq!(preview("#  Title\n##\tTitle\n", 18), "Title\nTitle\n");
        let source = "~~old~~ `code`";
        assert_eq!(preview(source, 0), "old code");
        assert_eq!(preview(source, 3), "~~old~~ code");
        assert_eq!(preview(source, 10), "old `code`");
    }

    #[test]
    fn editing_a_heading_updates_source_and_scale() {
        let mut document = Document::new(String::new());
        let mut cursor = 0;
        for (key, expected, scale) in [
            (KeyCode::Char('#'), "#", 1),
            (KeyCode::Char(' '), "# ", 3),
            (KeyCode::Char('a'), "# a", 3),
            (KeyCode::Char('\u{301}'), "# a\u{301}", 3),
            (KeyCode::Backspace, "# ", 3),
            (KeyCode::Char('x'), "# x", 3),
            (KeyCode::Left, "# x", 3),
            (KeyCode::Backspace, "#x", 1),
            (KeyCode::Char('#'), "##x", 1),
            (KeyCode::Char(' '), "## x", 2),
            (KeyCode::Delete, "## ", 2),
        ] {
            let page = layout(document.source(), cursor, 80, 24, true);
            cursor = match key_action(
                key,
                &page,
                || document.source(),
                Selection::at(cursor),
                "\n",
                KeyModifiers::NONE,
            ) {
                Action::Ignore => panic!("unexpected ignored key"),
                Action::Move(i) => i,
                Action::Replace(range, value) => {
                    document.replace(Selection::at(cursor), range, &value, None)
                }
            };
            assert_eq!(document.text, expected);
            assert_eq!(
                layout(document.source(), cursor, 80, 24, true).rows[0].scale,
                scale
            );
        }
    }

    #[test]
    fn ordered_lists_count_siblings_and_leave_code_alone() {
        let text = "1. one\n1. **two**\n\n   3) child\n   1) child\n   - bullet\n1. three";
        assert_eq!(
            preview(text, 0),
            "1. one\n2. two\n\n   3) child\n   4) child\n   \u{2022} bullet\n3. three"
        );
        let text = "1. one\n1. two\n\n```\n1. a\n1. b\n```\n\n8. new\n1. next";
        assert_eq!(
            preview(text, 0),
            "1. one\n2. two\n\n```\n1. a\n1. b\n```\n\n8. new\n9. next"
        );
    }

    #[test]
    fn ordered_lists_preserve_indentation_and_quote_prefixes() {
        assert_eq!(preview("  1. a\n  1. b", 0), "  1. a\n  2. b");
        assert_eq!(preview("> 1. a\n> 1. b", 0), "> 1. a\n\u{2502} 2. b");
    }

    #[test]
    fn correct_list_numbers_keep_individual_click_targets() {
        let page = layout("10. a\n11. b", 0, 80, 24, false);
        assert_eq!(page.rows[1].hit(0), 6);
        assert_eq!(page.rows[1].hit(1), 7);
    }

    #[test]
    fn list_preview_maps_changed_widths_to_source() {
        let text = "9. a\n1. b\n123. c";
        assert_eq!(preview(text, 8), "9. a\n10. b\n11. c");
        let page = layout(text, 8, 80, 24, false);
        assert_eq!(page.caret, (1, 4));
        assert_eq!(page.rows[1].hit(1), 5);
        assert_eq!(page.rows[1].hit(2), 6);
        assert_eq!(page.rows[2].hit(2), 13);
        assert_eq!(preview(text, 11), "9. a\n10. b\n123. c");
        assert_eq!(preview(text, 13), "9. a\n10. b\n123. c");
        assert_eq!(layout(text, 13, 80, 24, false).caret, (2, 3));
    }

    #[test]
    fn nested_delimiters_reveal_as_one_expression() {
        let text = "_**both**_ *one* **two**";
        let page = layout(text, 0, 80, 24, true);
        let glyphs = &page.rows[0].glyphs;
        assert_eq!(glyphs[0].modifiers, Effects::ITALIC | Effects::BOLD);
        assert_eq!(glyphs[5].modifiers, Effects::ITALIC);
        assert_eq!(glyphs[9].modifiers, Effects::BOLD);
        assert_eq!(preview(text, 0), "both one two");
        for i in 1..10 {
            assert_eq!(preview(text, i), "_**both**_ one two");
            let revealed = layout(text, i, 80, 24, true);
            let glyphs = &revealed.rows[0].glyphs;
            assert_eq!(glyphs[0].modifiers, Effects::ITALIC);
            assert_eq!(glyphs[9].modifiers, Effects::ITALIC);
            for g in &glyphs[1..9] {
                assert_eq!(g.modifiers, Effects::ITALIC | Effects::BOLD);
            }
        }
        assert_eq!(preview(text, 10), "both one two");
        assert_eq!(preview(text, 12), "both *one* two");
    }

    #[test]
    fn inline_styles_stay_styled_including_delimiters_while_editing() {
        // Inline code, bold, italic, strikethrough, and double-backtick code
        // all keep their style on both delimiters and content while the cursor
        // is inside.
        for (source, expected) in [
            ("`some code`", Effects::INVERT),
            ("``a ` b``", Effects::INVERT),
            ("**bold**", Effects::BOLD),
            ("*italic*", Effects::ITALIC),
            ("~~strike~~", Effects::STRIKETHROUGH),
        ] {
            for cursor in 1..source.len() {
                let page = layout(source, cursor, 80, 24, false);
                assert_eq!(preview(source, cursor), source);
                assert!(
                    page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                    "expected {expected:?} across {source:?} at cursor {cursor}"
                );
            }
        }

        // Live editing inside `some code` keeps INVERT styling on the text
        // and both backticks until a surrounding backtick is removed, and
        // restores it once surrounded again.
        let mut doc = Document::new("`some code`".into());
        let mut cursor = doc.source().find("code").unwrap();
        let check_all_modifiers = |source: &str, cursor: usize, expected: Effects| {
            let page = layout(source, cursor, 80, 24, false);
            assert!(
                page.rows[0].glyphs.iter().all(|g| g.modifiers == expected),
                "expected {expected:?} for {source:?} at cursor {cursor}"
            );
        };
        check_all_modifiers(doc.source(), cursor, Effects::INVERT);
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "my ", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor, Effects::INVERT);

        // Delete the closing backtick: styling disappears.
        let end = doc.source().len();
        cursor = doc.replace(Selection::at(end), end - 1..end, "", None);
        assert_eq!(doc.source(), "`some my code");
        check_all_modifiers(doc.source(), cursor, Effects::new());

        // Restore the closing backtick and move back inside: styling returns,
        // including both backticks.
        cursor = doc.replace(Selection::at(cursor), cursor..cursor, "`", None);
        assert_eq!(doc.source(), "`some my code`");
        check_all_modifiers(doc.source(), cursor - 1, Effects::INVERT);

        // Delete the opening backtick: styling disappears.
        cursor = doc.replace(Selection::at(1), 0..1, "", None);
        assert_eq!(doc.source(), "some my code`");
        check_all_modifiers(doc.source(), cursor, Effects::new());

        // Nested bold + inline code keeps BOLD on outer markers and
        // BOLD|INVERT on the inner backticks and code while editing inside.
        let nested = "**`code`**";
        let page = layout(nested, 4, 80, 24, false);
        assert_eq!(preview(nested, 4), nested);
        for (idx, g) in page.rows[0].glyphs.iter().enumerate() {
            let expected = if (2..8).contains(&idx) {
                Effects::BOLD | Effects::INVERT
            } else {
                Effects::BOLD
            };
            assert_eq!(g.modifiers, expected, "glyph {idx} ({:?})", g.text);
        }

        // Inline code inside a table cell and inside a scaled heading keeps its
        // style including surrounding backticks while revealed.
        let table = "| a |\n| - |\n| `xy` |";
        let table_cursor = table.find("xy").unwrap();
        let table_page = layout(table, table_cursor, 40, 10, false);
        let code_glyphs: Vec<_> = table_page.rows[2]
            .glyphs
            .iter()
            .filter(|g| matches!(g.text.as_str(), "`" | "x" | "y"))
            .collect();
        assert_eq!(code_glyphs.len(), 4);
        assert!(
            code_glyphs
                .iter()
                .all(|g| g.modifiers.contains(Effects::INVERT))
        );

        let heading = "# `xy`";
        let heading_page = layout(heading, 3, 40, 10, true);
        assert_eq!(preview(heading, 3), "# `xy`");
        for (idx, g) in heading_page.rows[0].glyphs.iter().enumerate() {
            let expected = if idx >= 2 {
                Effects::BOLD | Effects::INVERT
            } else {
                Effects::BOLD
            };
            assert_eq!(g.modifiers, expected, "heading glyph {idx} ({:?})", g.text);
        }
        let mut osc = Vec::new();
        scaled(&mut osc, &heading_page.rows[0], 0).unwrap();
        let osc = String::from_utf8(osc).unwrap();
        assert!(osc.contains("\x1b[7m"));
    }

    #[test]
    fn heading_changes_on_space_and_stays_large_while_editing() {
        for (text, scale) in [
            ("#", 1),
            ("# ", 3),
            ("# a", 3),
            ("## a", 2),
            ("###### a", 2),
            ("####### a", 1),
            ("#a", 1),
        ] {
            for i in 0..=text.len() {
                let page = layout(text, i, 80, 24, true);
                assert_eq!(page.rows[0].scale, scale, "{text:?}");
                assert_eq!(page.caret, (0, i as u16 * scale));
                assert_eq!(preview(text, i), text);
            }
        }
        assert_eq!(preview("# *title* ##\nnext", 13), "title\nnext");
        assert_eq!(preview("```\n# **no**\n```", 0), "```\n# **no**\n```");
    }

    #[test]
    fn task_lists_render_checkboxes_and_toggle_on_click_and_space() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = "- [ ] Todo\n- [x] Done\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tasks.md".into(), Document::new(text.into()))],
            false,
        );
        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let rendered_line = |editor: &mut crate::editor::Editor, row_idx: usize| -> String {
            let tab = &mut editor.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let page = view.page(&window, index, tab.selection, Default::default());
            page.rows[row_idx]
                .glyphs
                .iter()
                .map(|g| g.text)
                .collect::<String>()
        };
        assert_eq!(rendered_line(&mut editor, 0), "- \u{2610} Todo");
        assert_eq!(rendered_line(&mut editor, 1), "\u{2022} \u{2611} Done");

        // Click column 2 on row 0 (the checkbox) to toggle it on.
        let now = Instant::now();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                40,
                7,
                now,
            );
        }
        assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2611} Todo");

        // Pressing Space while cursor sits on the checkbox toggles it back off.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "- [ ] Todo\n- [x] Done\n");
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} \u{2610} Todo");

        // Ctrl-Z undoes the toggle.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            40,
            7,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "- [x] Todo\n- [x] Done\n");

        // Alt-click on the checkbox reveals the raw syntax for editing.
        let later = now + Duration::from_secs(1);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            editor.send(
                Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::ALT,
                }),
                40,
                7,
                later,
            );
        }
        assert_eq!(rendered_line(&mut editor, 0), "\u{2022} [x] Todo");
    }

    #[test]
    fn partial_and_canceled_task_checkboxes_render_colors_reveal_and_toggle() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text = "- [~] Tilde\n- [/] Slash\n- [-] Dropped\n";
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("tasks.md".into(), Document::new(text.into()))],
            false,
        );
        // Move cursor to the end so every checkbox renders collapsed.
        editor.tabs[0].selection = Selection::at(text.len());
        let view = crate::layout::View {
            width: 40,
            height: 6,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let row_snapshot = |editor: &mut crate::editor::Editor,
                            row_idx: usize|
         -> (String, Option<crate::style::Color>) {
            let tab = &mut editor.tabs[0];
            let index = tab.document.tree();
            let window = view.window(&tab.document.text, index, tab.selection.cursor);
            let page = view.page(&window, index, tab.selection, Default::default());
            let line: String = page.rows[row_idx].glyphs.iter().map(|g| g.text).collect();
            let color = page.rows[row_idx].glyphs[2].foreground.explicit();
            (line, color)
        };

        assert_eq!(
            row_snapshot(&mut editor, 0),
            (
                "\u{2022} \u{25E9} Tilde".to_string(),
                Some(AnsiColor::Yellow.into())
            )
        );
        assert_eq!(
            row_snapshot(&mut editor, 1),
            (
                "\u{2022} \u{25E9} Slash".to_string(),
                Some(AnsiColor::Yellow.into())
            )
        );
        assert_eq!(
            row_snapshot(&mut editor, 2),
            (
                "\u{2022} \u{2612} Dropped".to_string(),
                Some(AnsiColor::Red.into())
            )
        );

        let now = Instant::now();
        let click = |editor: &mut crate::editor::Editor,
                     col: u16,
                     row: u16,
                     modifiers: KeyModifiers,
                     at: Instant| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                editor.send(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: col,
                        row,
                        modifiers,
                    }),
                    40,
                    7,
                    at,
                );
            }
        };

        // Clicking [~] marks it checked ([x], green).
        click(&mut editor, 2, 0, KeyModifiers::NONE, now);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- [x] Tilde\n- [/] Slash\n- [-] Dropped\n"
        );
        assert_eq!(
            row_snapshot(&mut editor, 0),
            (
                "\u{2022} \u{2611} Tilde".to_string(),
                Some(AnsiColor::Green.into())
            )
        );

        // Pressing Space on [/] marks it checked ([x], green).
        let slash_start = editor.tabs[0]
            .document
            .source()
            .find("[/]")
            .expect("slash task");
        editor.tabs[0].selection = Selection::at(slash_start);
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            40,
            7,
            now,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "- [x] Tilde\n- [x] Slash\n- [-] Dropped\n"
        );
        assert_eq!(
            row_snapshot(&mut editor, 1),
            (
                "\u{2022} \u{2611} Slash".to_string(),
                Some(AnsiColor::Green.into())
            )
        );

        // Clicking [-] resets it to unchecked ([ ], cyan).
        let t2 = now + Duration::from_secs(1);
        click(&mut editor, 2, 2, KeyModifiers::NONE, t2);
        assert_eq!(
            editor.tabs[0].document.source(),
            "- [x] Tilde\n- [x] Slash\n- [ ] Dropped\n"
        );
        assert_eq!(
            row_snapshot(&mut editor, 2),
            (
                "\u{2022} \u{2610} Dropped".to_string(),
                Some(AnsiColor::Cyan.into())
            )
        );

        // Undo restores [-] and Alt-click reveals its raw brackets.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            40,
            7,
            t2,
        );
        assert_eq!(
            editor.tabs[0].document.source(),
            "- [x] Tilde\n- [x] Slash\n- [-] Dropped\n"
        );
        let t3 = t2 + Duration::from_secs(1);
        click(&mut editor, 2, 2, KeyModifiers::ALT, t3);
        assert_eq!(
            row_snapshot(&mut editor, 2),
            (
                "\u{2022} [-] Dropped".to_string(),
                Some(AnsiColor::Red.into())
            )
        );
    }

    #[test]
    fn revealed_list_bullets_and_checkboxes_keep_state_colors() {
        use crate::style::Color;
        use crate::style::RgbColor;
        use crate::theme::DEFAULT_THEME;
        use crate::theme::ThemeColor;

        // Unordered bullets keep their bullet color when revealed by cursor
        // placement (before or after the marker) or by an active search match.
        let bullets = "- top\n  * nested\n    + deep\n> - quoted\n";
        let expected_bullet = ThemeColor::Color(AnsiColor::Cyan.into());
        for (marker_byte, expected_char, row_idx, glyph_idx) in [
            (0usize, "-", 0usize, 0usize),
            (bullets.find('*').unwrap(), "*", 1, 2),
            (bullets.find('+').unwrap(), "+", 2, 4),
            (bullets.find("- quoted").unwrap(), "-", 3, 2),
        ] {
            for cursor in [marker_byte, marker_byte + 1] {
                let page = layout(bullets, cursor, 40, 10, false);
                let glyph = &page.rows[row_idx].glyphs[glyph_idx];
                assert_eq!(glyph.text.as_str(), expected_char);
                assert_eq!(glyph.foreground, expected_bullet);
                // The separating space after the bullet stays uncolored.
                assert_eq!(
                    page.rows[row_idx].glyphs[glyph_idx + 1].foreground,
                    ThemeColor::Inherit
                );
            }
        }

        // Active search match over a bullet also keeps its color.
        let mut cache = crate::markdown::SyntaxCache::default();
        let bullet_idx = crate::markdown::parse(bullets, &mut cache);
        let matched = bullet_idx.formats(bullets, 0..bullets.len(), bullets.len(), Some(&(0..1)));
        assert!(matches!(matched.formats[0].text, super::FormatText::Source));
        assert_eq!(matched.formats[0].foreground, expected_bullet);

        // Task checkboxes keep their state color on all three characters
        // (`[`, state char, `]`) when revealed by cursor or search match, on
        // both bullet and ordered lists.
        let tasks = "- [ ] open\n- [\t] tab\n- [x] done\n- [X] upper\n- [~] tilde\n- [/] slash\n- \
                     [-] drop\n1. [x] ordered\n";
        let cases = [
            (
                tasks.find("[ ]").unwrap(),
                "[ ]",
                ThemeColor::Color(AnsiColor::Cyan.into()),
            ),
            (
                tasks.find("[\t]").unwrap(),
                "[\t]",
                ThemeColor::Color(AnsiColor::Cyan.into()),
            ),
            (
                tasks.find("[x]").unwrap(),
                "[x]",
                ThemeColor::Color(AnsiColor::Green.into()),
            ),
            (
                tasks.find("[X]").unwrap(),
                "[X]",
                ThemeColor::Color(AnsiColor::Green.into()),
            ),
            (
                tasks.find("[~]").unwrap(),
                "[~]",
                ThemeColor::Color(AnsiColor::Yellow.into()),
            ),
            (
                tasks.find("[/]").unwrap(),
                "[/]",
                ThemeColor::Color(AnsiColor::Yellow.into()),
            ),
            (
                tasks.find("[-]").unwrap(),
                "[-]",
                ThemeColor::Color(AnsiColor::Red.into()),
            ),
            (
                tasks.rfind("[x]").unwrap(),
                "[x]",
                ThemeColor::Color(AnsiColor::Green.into()),
            ),
        ];
        let task_idx = crate::markdown::parse(tasks, &mut cache);
        for (row_idx, (start, token, expected_color)) in cases.into_iter().enumerate() {
            for cursor in [start + 1, start + 2] {
                let md = task_idx.formats(tasks, 0..tasks.len(), cursor, None);
                for offset in start..start + 3 {
                    let fmt = md.formats[offset];
                    assert!(
                        !fmt.is_hidden(),
                        "byte {offset} of {token:?} should be visible"
                    );
                    assert!(matches!(fmt.text, super::FormatText::Source));
                    assert_eq!(
                        fmt.foreground, expected_color,
                        "byte {offset} of {token:?} at cursor {cursor}"
                    );
                }
                assert_eq!(md.formats[start - 1].foreground, ThemeColor::Inherit);
                assert_eq!(md.formats[start + 3].foreground, ThemeColor::Inherit);

                // Verify laid-out glyphs carry the same color on `[`, state,
                // `]`.
                let page = layout(tasks, cursor, 40, 12, false);
                let checkbox_glyphs: Vec<_> = page.rows[row_idx]
                    .glyphs
                    .iter()
                    .filter(|g| (start..start + 3).contains(&g.offset))
                    .collect();
                assert_eq!(checkbox_glyphs.len(), 3, "{token:?} at cursor {cursor}");
                for g in checkbox_glyphs {
                    assert_eq!(g.foreground, expected_color, "{token:?} glyph {:?}", g.text);
                }
            }

            // Active search match overlapping the checkbox reveals and colors
            // all three bytes.
            let matched_task = task_idx.formats(
                tasks,
                0..tasks.len(),
                tasks.len(),
                Some(&(start + 1..start + 2)),
            );
            for offset in start..start + 3 {
                let fmt = matched_task.formats[offset];
                assert!(!fmt.is_hidden());
                assert!(matches!(fmt.text, super::FormatText::Source));
                assert_eq!(fmt.foreground, expected_color);
            }
        }

        // Custom theme colors (including explicit terminal default resets)
        // apply identically when revealed and when collapsed.
        let mut custom = DEFAULT_THEME.clone();
        let bullet_rgb = ThemeColor::Color(Color::Rgb(RgbColor(0x11, 0x22, 0x33)));
        let checked_rgb = ThemeColor::Color(Color::Rgb(RgbColor(0x44, 0x55, 0x66)));
        custom.markdown.bullet = bullet_rgb;
        custom.markdown.task_checked = checked_rgb;
        custom.markdown.task_unchecked = ThemeColor::Default;

        let sample = "- [x] Done\n- [ ] Open\n";
        let sample_idx = crate::markdown::parse(sample, &mut cache);
        let revealed_bullet = sample_idx.formats_for_selection_with_theme(
            sample,
            0..sample.len(),
            0,
            0,
            None,
            false,
            &custom,
        );
        assert_eq!(revealed_bullet.formats[0].foreground, bullet_rgb);

        let revealed_checked = sample_idx.formats_for_selection_with_theme(
            sample,
            0..sample.len(),
            3,
            3,
            None,
            false,
            &custom,
        );
        for offset in 2..5 {
            assert_eq!(revealed_checked.formats[offset].foreground, checked_rgb);
        }

        let open_start = sample.find("[ ]").unwrap();
        let revealed_unchecked = sample_idx.formats_for_selection_with_theme(
            sample,
            0..sample.len(),
            open_start + 1,
            open_start + 1,
            None,
            false,
            &custom,
        );
        for offset in open_start..open_start + 3 {
            assert_eq!(
                revealed_unchecked.formats[offset].foreground,
                ThemeColor::Default
            );
        }
    }

    #[test]
    fn blockquotes_callouts_rules_and_nested_bullets_render_and_reveal() {
        // Nested unordered bullets use distinct glyphs by depth and reveal when
        // editing.
        let bullets = "- top\n  * nested\n    + deep\n";
        let end = bullets.len();
        assert_eq!(
            preview(bullets, end),
            "\u{2022} top\n  \u{25E6} nested\n    \u{25AA} deep\n"
        );
        assert_eq!(
            preview(bullets, 0),
            "- top\n  \u{25E6} nested\n    \u{25AA} deep\n"
        );

        // Blockquotes and nested blockquotes replace leading > with vertical
        // bars.
        let quotes = "> outer\n> > inner\n> > line 2\n";
        assert_eq!(
            preview(quotes, quotes.len()),
            "\u{2502} outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
        );
        assert_eq!(
            preview(quotes, 0),
            "> outer\n\u{2502} \u{2502} inner\n\u{2502} \u{2502} line 2\n"
        );

        // GFM callouts style the bar and bold tag, hiding [! and ] while cursor
        // is away.
        for (tag, expected_color) in [
            ("NOTE", AnsiColor::Blue),
            ("TIP", AnsiColor::Green),
            ("IMPORTANT", AnsiColor::Magenta),
            ("WARNING", AnsiColor::Yellow),
            ("CAUTION", AnsiColor::Red),
        ] {
            let doc = format!("> [!{tag}]\n> Body text\n");
            let page = layout(&doc, doc.len(), 40, 10, false);
            let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
            let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(row0, format!("\u{2502} {tag}"));
            assert_eq!(row1, "\u{2502} Body text");
            assert_eq!(
                page.rows[0].glyphs[0].foreground.explicit(),
                Some(expected_color.into())
            );
            assert_eq!(
                page.rows[1].glyphs[0].foreground.explicit(),
                Some(expected_color.into())
            );
            assert_eq!(
                page.rows[0].glyphs[2].foreground.explicit(),
                Some(expected_color.into())
            );
            assert!(page.rows[0].glyphs[2].modifiers.contains(Effects::BOLD));

            // Moving cursor inside the tag reveals raw [!TAG].
            let inside = doc.find("[!").unwrap() + 2;
            let revealed = layout(&doc, inside, 40, 10, false);
            let raw_row0: String = revealed.rows[0].glyphs.iter().map(|g| g.text).collect();
            assert_eq!(raw_row0, format!("\u{2502} [!{tag}]"));
        }

        // Horizontal rules fill the available row width and reveal raw dashes
        // on cursor entry.
        let rule_doc = "above\n\n---\n\nbelow";
        let page = layout(rule_doc, 0, 12, 10, false);
        let rule_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(rule_row, "\u{2500}".repeat(11));
        assert_eq!(
            page.rows[2].glyphs[0].foreground.explicit(),
            Some(AnsiColor::BrightBlack.into())
        );
        let on_rule = rule_doc.find("---").unwrap();
        let revealed_rule = layout(rule_doc, on_rule, 12, 10, false);
        let raw_rule: String = revealed_rule.rows[2]
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect();
        assert_eq!(raw_rule, "---");
    }

    #[test]
    fn links_hide_syntax_until_edited_and_preview_target_in_status_bar() {
        let text = "See [docs](https://example.org), [**bold**][r], <https://a.test>, [](keep), \
                    and [a `]` b](x.md).\n\n[r]: ref.md\n";
        // Cursor at end hides link syntax except empty-label links.
        assert_eq!(
            preview(text, text.len()),
            "See docs, bold, https://a.test, [](keep), and a ] b.\n\n[r]: ref.md\n"
        );

        // Cursor inside the inline link reveals its raw syntax while staying
        // underlined.
        let inside = text.find("docs").unwrap();
        let page = layout(text, inside, 120, 10, false);
        let line0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(line0.starts_with("See [docs](https://example.org), bold,"));
        assert_eq!(
            page.link_at_cursor(inside),
            Some(&Target::Url("https://example.org".into()))
        );

        let editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new(text.into()))],
            false,
        );
        let status = editor.status_for(page.link_at_cursor(inside));
        assert!(
            status.contains("-> https://example.org"),
            "status: {status}"
        );
        let default_status = editor.status_for(page.link_at_cursor(0));
        assert!(!default_status.contains("-> "), "status: {default_status}");
    }

    #[test]
    fn blockquotes_and_callouts_inside_lists_render_bars_and_headers() {
        // 7. Blockquotes and callouts inside lists render vertical bars and
        //    callout styling on line 1.
        let lq = "- > [!NOTE]\n  > body\n";
        let page = layout(lq, lq.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "\u{2022} \u{2502} NOTE");
        assert_eq!(row1, "  \u{2502} body");
        assert_eq!(
            page.rows[0].glyphs[2].foreground.explicit(),
            Some(AnsiColor::Blue.into())
        );
        assert_eq!(
            page.rows[1].glyphs[2].foreground.explicit(),
            Some(AnsiColor::Blue.into())
        );
    }

    #[test]
    fn lazy_quote_continuation_with_four_spaces_preserves_literal_gt() {
        // 6. Lazy quote continuation with 4+ spaces preserves literal '>'.
        let lazy = "> paragraph\n    > literal\n";
        let page = layout(lazy, lazy.len(), 40, 10, false);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let row1: String = page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "\u{2502} paragraph");
        assert_eq!(row1, "    > literal");
    }

    #[test]
    fn collapsed_reference_links_hide_trailing_brackets() {
        // 6. Collapsed reference links hide their trailing `[]`.
        let collapsed = "See [docs][].\n\n[docs]: https://example.org\n";
        assert_eq!(
            preview(collapsed, collapsed.len()),
            "See docs.\n\n[docs]: https://example.org\n"
        );
    }

    #[test]
    fn link_labels_with_inline_html_brackets_keep_full_label() {
        // 2. Link labels containing inline HTML brackets keep the full label
        //    parsed (hiding allowed `<span>` tags while preserving the link).
        let html_link = "[<span title=\"]\">hello</span>](url)\n";
        assert_eq!(preview(html_link, html_link.len()), "hello\n");
        let page = layout(html_link, html_link.len(), 80, 10, false);
        assert_eq!(
            page.link(0, page.hit(0, 0, 0, 10).unwrap()),
            Some(&Target::Url("url".into()))
        );
        let comment_link = "[<!-- ] -->hi](url)\n";
        assert_eq!(preview(comment_link, comment_link.len()), "<!-- ] -->hi\n");
    }

    #[test]
    fn nested_blockquote_continuation_inside_list_and_outer_quote() {
        // 3. Nested blockquote continuation lines inside a list inside an outer
        //    blockquote render both quote bars cleanly without turning lazy
        //    over-indented lines into quote bars.
        let nested = "> 10. > body\n>     > next\n\nend\n";
        assert_eq!(
            preview(nested, nested.len()),
            "\u{2502} 10. \u{2502} body\n\u{2502}     \u{2502} next\n\nend\n"
        );
        let lazy_nested = "> > body\n>     > lazy\n\nend\n";
        assert_eq!(
            preview(lazy_nested, lazy_nested.len()),
            "\u{2502} \u{2502} body\n\u{2502}     > lazy\n\nend\n"
        );
    }

    #[test]
    fn setext_headings_scale_hide_underline_and_reveal_on_edit() {
        let doc = "Main Title\n===\n\nSub Title\r\n---\r\n\r\nbody\n";
        let page = layout(doc, doc.len(), 60, 20, true);
        assert_eq!(preview(doc, doc.len()), "Main Title\n\nSub Title\n\nbody\n");
        assert_eq!(page.rows[0].heading, Some(1));
        assert_eq!(page.rows[0].scale, 3);
        assert!(page.rows[0].glyphs[0].modifiers.contains(Effects::BOLD));
        assert_eq!(page.rows[2].heading, Some(2));
        assert_eq!(page.rows[2].scale, 2);

        // Moving the cursor onto the title reveals the underline at normal
        // scale while keeping the title scaled.
        let editing = layout(doc, 2, 60, 20, true);
        assert_eq!(preview(doc, 2), "Main Title\n===\n\nSub Title\n\nbody\n");
        assert_eq!(editing.rows[0].scale, 3);
        assert_eq!(editing.rows[1].scale, 1);

        // Setext at EOF without a trailing newline hides the underline without
        // emitting a trailing blank row, keeps right-of-title clicks at the end
        // of the title, and selects to true EOF when dragging below the file.
        let eof = "intro\n\nTail\n---";
        assert_eq!(preview(eof, 0), "intro\n\nTail");
        let eof_page = layout(eof, 0, 60, 20, true);
        assert_eq!(eof_page.rows.len(), 3);
        assert_eq!(eof_page.rows[2].heading, Some(2));
        assert_eq!(eof_page.rows[2].scale, 2);
        assert_eq!(eof_page.hit(50, 2, 0, 20), Some((2, "intro\n\nTail".len())));
        assert_eq!(eof_page.hit(50, 10, 0, 20), Some((2, eof.len())));

        // Dragging from byte 0 to EOF while drag_reveal keeps the underline
        // hidden still places the caret on the last visible row.
        let drag_page = crate::layout::test_selected_layout(
            eof,
            Selection {
                anchor: 0,
                cursor: eof.len(),
                drag_reveal: Some(crate::selection::DragReveal::character(0, 0)),
            },
            60,
            20,
            true,
        );
        assert_eq!(drag_page.caret, (2, drag_page.rows[2].width));

        // Multiline Setext inside a blockquote scales every content line and
        // hides the underline line when the cursor is outside.
        let quoted = "> Line 1\n> Line 2\n> ===\n> body\n";
        assert_eq!(
            preview(quoted, quoted.len()),
            "\u{2502} Line 1\n\u{2502} Line 2\n\u{2502} body\n"
        );
        let qpage = layout(quoted, quoted.len(), 60, 20, true);
        assert_eq!(qpage.rows[0].scale, 3);
        assert_eq!(qpage.rows[1].scale, 3);
        assert_eq!(qpage.rows[2].scale, 1);

        // Window starting on line 2 of a multiline Setext heading keeps its
        // heading styling and hides the underline.
        let line2_start = quoted.find("> Line 2").unwrap();
        let prev = crate::markdown::test_tree(quoted);
        let win_md = crate::markdown::viewport_markdown(
            &prev,
            &quoted[line2_start..],
            line2_start..quoted.len(),
            quoted.len(),
            quoted.len(),
            None,
            false,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        assert_eq!(win_md.formats[line2_start].heading, Some(1));
        assert_eq!(win_md.hidden_lines.len(), 1);

        // Setext underlines with trailing spaces or tabs hide the entire
        // underline line without dropping following content.
        let spaced = "Title\n===  \nSub\n---\t\r\nbody";
        assert_eq!(preview(spaced, spaced.len()), "Title\nSub\nbody");

        // Bare CR after the underline does not swallow following text on the
        // same LF-delimited line, and a trailing lone CR keeps the EOF caret
        // on the last row.
        let bare_cr = "Title\n---\rFollowing\n";
        let cr_preview = preview(bare_cr, bare_cr.len());
        assert!(cr_preview.contains("Following"), "got: {cr_preview:?}");

        let lone_cr_eof = "intro\n\nTitle\n---\r";
        let cr_eof_page = layout(lone_cr_eof, lone_cr_eof.len(), 60, 20, true);
        assert_eq!(cr_eof_page.caret.0, cr_eof_page.rows.len() - 1);
        assert!(cr_eof_page.caret.1 > 0);

        // CR-only documents do not bleed Setext heading styles across earlier
        // content on the same LF-delimited line.
        let cr_only = "plain\rTitle\r===";
        let cr_only_page = layout(cr_only, cr_only.len(), 60, 20, true);
        assert_eq!(cr_only_page.rows[0].heading, None);

        // Repeated Setext headings extend the viewport window whenever either
        // H1 or H2 falls back to normal scale (plain mode or narrow Kitty).
        let many: String = (0..40).map(|i| format!("H{i}\n===\n")).collect();
        let rope = crop::Rope::from(many.as_str());
        let many_prev = crate::markdown::test_tree(&many);
        for (width, kitty) in [(60, false), (6, true)] {
            let view = crate::layout::View {
                width,
                height: 20,
                kitty,
                explicit_width: false,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let win = view.window(&rope, &many_prev, 0);
            let win_page = view.page(&win, &many_prev, Selection::at(0), Default::default());
            assert!(
                win_page.rows.len() >= usize::from(view.height),
                "width={width} kitty={kitty}: expected >= {} rows, got {}",
                view.height,
                win_page.rows.len()
            );
        }
    }

    #[test]
    fn atx_heading_attributes_hide_until_edited_or_matched() {
        let doc = "# Alpha {#intro .lead}\n## Beta ## {#sec}\n### Gamma {#g} ###  \nend\n";
        assert_eq!(preview(doc, doc.len()), "Alpha\nBeta\nGamma\nend\n");
        // Cursor inside the heading reveals `#` and `{#intro .lead}`.
        assert_eq!(
            preview(doc, 3),
            "# Alpha {#intro .lead}\nBeta\nGamma\nend\n"
        );
        // Active search match inside `{#sec}` reveals that heading's syntax
        // while keeping other headings clean.
        let sec = doc.find("sec").unwrap();
        let mut cache = crate::markdown::SyntaxCache::default();
        let index = crate::markdown::parse(doc, &mut cache);
        let md = index.formats(doc, 0..doc.len(), doc.len(), Some(&(sec..sec + 3)));
        assert!(!md.formats[sec].is_hidden());
        assert!(md.formats[doc.find("intro").unwrap()].is_hidden());
    }

    #[test]
    fn backslash_escapes_hard_breaks_and_html_entities_render_and_reveal_on_edit() {
        // Escaped punctuation hides `\` outside the escape and reveals it when
        // editing inside.
        let esc = "Show \\*literal\\* and a\\\\b";
        assert_eq!(preview(esc, esc.len()), "Show *literal* and a\\b");
        assert_eq!(
            preview(esc, esc.find('*').unwrap()),
            "Show \\*literal* and a\\b"
        );

        // Backslash hard breaks hide `\` when outside and reveal when the
        // cursor or selection anchor touches the backslash.
        let br = "line1\\\nline2\r\nline3\\\r\nline4";
        assert_eq!(preview(br, br.len()), "line1\nline2\nline3\nline4");
        let bs = br.find('\\').unwrap();
        assert_eq!(preview(br, bs), "line1\\\nline2\nline3\nline4");
        assert_eq!(preview(br, bs + 1), "line1\\\nline2\nline3\nline4");
        let anchor_br = crate::layout::test_selected_layout(
            br,
            Selection {
                anchor: bs + 1,
                cursor: 0,
                drag_reveal: None,
            },
            40,
            10,
            false,
        );
        let anchor_br_row0: String = anchor_br.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(anchor_br_row0, "line1\\");

        // Single-grapheme HTML entities (including two-codepoint base+combining
        // entities like `&NotEqualTilde;`) decode in prose and tables, and
        // inherit OSC 66 explicit width and script sizing.
        let ent =
            "A &mdash; B &copy; ^&alpha;^ &#x27; &NotEqualTilde;\n\n| &amp; |\n| --- |\n| &lt; |";
        let page = crate::layout::test_layout_with_caps(ent, ent.len(), 60, 20, true, true);
        let row0: String = page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "A \u{2014} B \u{00A9} \u{03B1} ' \u{2242}\u{0338}");
        let dash = page.rows[0]
            .glyphs
            .iter()
            .find(|g| g.text == "\u{2014}")
            .unwrap();
        assert_eq!(dash.explicit_width, Some(2));
        let alpha = page.rows[0]
            .glyphs
            .iter()
            .find(|g| g.text == "\u{03B1}")
            .unwrap();
        assert_eq!(alpha.script, Some(crate::markdown::Script::Superscript));
        let tbl_row: String = page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert!(tbl_row.contains('&'), "table header row: {tbl_row:?}");
        let tbl_body: String = page.rows[4].glyphs.iter().map(|g| g.text).collect();
        assert!(tbl_body.contains('<'), "table body row: {tbl_body:?}");

        // Cursor inside `&mdash;` reveals raw entity source.
        let inside_ent = ent.find("mdash").unwrap();
        let edited = crate::layout::test_layout_with_caps(ent, inside_ent, 60, 20, true, true);
        let edited_row0: String = edited.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(edited_row0.starts_with("A &mdash; B \u{00A9}"));

        // Control chars, zero-width entities, combining-mark-attached entities,
        // multi-grapheme HTML5 entities, and decoded modifiers that would merge
        // with adjacent graphemes stay literal.
        let literal = "x &#10; &ZeroWidthSpace; &amp;\u{301} &fjlig; \
                       &ThickSpace;\n\u{1F44D}&#x1F3FD; &#x1F44D;\u{1F3FD} e&#x301; y";
        assert_eq!(preview(literal, literal.len()), literal);

        // Adjacent rendered entities whose decoded forms would merge into one
        // grapheme stay literal, even across hidden Markdown syntax like links,
        // while visible separators allow both to decode.
        let adj = "&#x1F1FA;&#x1F1F8; &#x1F1FA;+&#x1F1F8; [&#x1F1FA;](u)&#x1F1F8; \
                   [&#x1F1FA;](u)\u{1F1F8} \u{1F44D}[&#x1F3FD;](u) &mdash;&mdash;";
        assert_eq!(
            preview(adj, adj.len()),
            "\u{1F1FA}&#x1F1F8; \u{1F1FA}+\u{1F1F8} \u{1F1FA}&#x1F1F8; &#x1F1FA;\u{1F1F8} \
             \u{1F44D}&#x1F3FD; \u{2014}\u{2014}"
        );

        // Decoded breakable space entities wrap like literal spaces, while
        // nonbreaking spaces stay intact in prose and table cells.
        let ws = "abc&#32;def";
        let ws_page = layout(ws, ws.len(), 6, 10, false);
        assert_eq!(crate::layout::row_texts(&ws_page), ["abc", "def"]);
        assert_eq!(ws_page.rows[1].home(), ws.find("def").unwrap());

        let nbsp_tbl = "| &nbsp;label | a&nbsp;b |\n| --- | --- |\n";
        let nbsp_page = layout(nbsp_tbl, nbsp_tbl.len(), 40, 10, false);
        let nbsp_row: String = nbsp_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(nbsp_row.contains("\u{00A0}label"), "row: {nbsp_row:?}");
        assert!(nbsp_row.contains("a\u{00A0}b"), "row: {nbsp_row:?}");

        // Partial selection anchored inside an entity keeps it expanded so
        // selected bytes stay visible, and clicking outside keeps the anchor
        // revealed until mouse-up so the click does not shift the target.
        let partial = "&amp; tail";
        let mut sel = Selection {
            anchor: 1,
            cursor: 5,
            drag_reveal: None,
        };
        let partial_page = crate::layout::test_selected_layout(partial, sel, 40, 10, false);
        let partial_row: String = partial_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(partial_row, "&amp; tail");

        let t_col = 6u16;
        let t_offset = partial.find('t').unwrap();
        assert_eq!(partial_page.hit(t_col, 0, 0, 10), Some((0, t_offset)));
        let mut clicks = crate::selection::Clicks::default();
        let now = std::time::Instant::now();
        let down = crate::terminal::event::MouseEvent {
            kind: crate::terminal::event::MouseEventKind::Down(
                crate::terminal::event::MouseButton::Left,
            ),
            column: t_col,
            row: 0,
            modifiers: crate::terminal::event::KeyModifiers::NONE,
        };
        assert_eq!(
            sel.mouse(
                down,
                partial_page.hit(t_col, 0, 0, 10),
                partial,
                &mut clicks,
                now,
            ),
            Some(0)
        );
        let mid_click_page = crate::layout::test_selected_layout(partial, sel, 40, 10, false);
        let mid_click_row: String = mid_click_page.rows[0]
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect();
        assert_eq!(mid_click_row, "&amp; tail");
        let up = crate::terminal::event::MouseEvent {
            kind: crate::terminal::event::MouseEventKind::Up(
                crate::terminal::event::MouseButton::Left,
            ),
            column: t_col,
            row: 0,
            modifiers: crate::terminal::event::KeyModifiers::NONE,
        };
        assert_eq!(
            sel.mouse(
                up,
                mid_click_page.hit(t_col, 0, 0, 10),
                partial,
                &mut clicks,
                now,
            ),
            Some(0)
        );
        assert_eq!(sel, Selection::at(t_offset));

        // GFM table cells with `\\|` map to a three-byte Escape node; hide
        // both backslashes when outside and reveal them when editing inside.
        let escaped_pipe_tbl = "| a\\\\|b | c\\\\\\|d |\n| --- | --- |\n";
        let tbl_page = layout(escaped_pipe_tbl, escaped_pipe_tbl.len(), 40, 10, false);
        let tbl_row: String = tbl_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(tbl_row.contains("a|b"), "row: {tbl_row:?}");
        assert!(tbl_row.contains("c\\|d"), "row: {tbl_row:?}");
        let inside_tbl_escape = escaped_pipe_tbl.find("\\\\|").unwrap() + 1;
        let tbl_edit_page = layout(escaped_pipe_tbl, inside_tbl_escape, 40, 10, false);
        let tbl_edit_row: String = tbl_edit_page.rows[0]
            .glyphs
            .iter()
            .map(|g| g.text)
            .collect();
        assert!(tbl_edit_row.contains("a\\\\|b"), "row: {tbl_edit_row:?}");

        // Non-active search matches inside entities and hidden escape prefixes
        // highlight the rendered glyph in both prose and tables.
        let dup = "&amp; and &amp; and \\*one\\*\n| &amp; | a\\\\|b |\n| --- | --- |\n";
        let m_ent1 = 1..4;
        let m_ent2 = 11..14;
        let m_esc1 = dup.find("\\*").unwrap()..dup.find("\\*").unwrap() + 1;
        let m_esc2 = dup.rfind("\\*").unwrap()..dup.rfind("\\*").unwrap() + 1;
        let m_tbl_ent = dup.rfind("amp").unwrap()..dup.rfind("amp").unwrap() + 3;
        let m_tbl_esc = dup.find("\\\\|").unwrap()..dup.find("\\\\|").unwrap() + 1;
        let matches = vec![m_ent1.clone(), m_ent2, m_esc1, m_esc2, m_tbl_ent, m_tbl_esc];
        let mut cache = crate::markdown::SyntaxCache::default();
        let match_page = crate::layout::layout(
            dup,
            Selection::at(m_ent1.end),
            crate::find::Highlights {
                matches: &matches,
                active: Some(&m_ent1),
            },
            60,
            10,
            false,
            &mut cache,
        );
        let second_amp = match_page.rows[0]
            .glyphs
            .iter()
            .rfind(|g| g.text == "&")
            .unwrap();
        assert!(second_amp.matched);
        let escaped_stars: Vec<_> = match_page.rows[0]
            .glyphs
            .iter()
            .filter(|g| g.text == "*")
            .collect();
        assert_eq!(escaped_stars.len(), 2);
        assert!(escaped_stars.iter().all(|g| g.matched));
        let tbl_amp = match_page.rows[1]
            .glyphs
            .iter()
            .find(|g| g.text == "&")
            .unwrap();
        assert!(tbl_amp.matched);
        let tbl_pipe = match_page.rows[1]
            .glyphs
            .iter()
            .find(|g| g.text == "|")
            .unwrap();
        assert!(tbl_pipe.matched);

        // Non-active search matches on hidden hard-break backslashes highlight
        // the line's break cell.
        let hb_doc = "one\\\ntwo\\\nthree";
        let hb1 = hb_doc.find('\\').unwrap()..hb_doc.find('\\').unwrap() + 1;
        let hb2 = hb_doc.rfind('\\').unwrap()..hb_doc.rfind('\\').unwrap() + 1;
        let hb_matches = vec![hb1.clone(), hb2];
        let hb_page = crate::layout::layout(
            hb_doc,
            Selection::at(hb1.end),
            crate::find::Highlights {
                matches: &hb_matches,
                active: Some(&hb1),
            },
            40,
            10,
            false,
            &mut cache,
        );
        let hb_row0: String = hb_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(hb_row0, "one\\");
        let hb_row1: String = hb_page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(hb_row1, "two");
        assert_eq!(
            hb_page.rows[1].break_highlight,
            Some((
                hb_page.rows[1].width,
                crate::layout::BreakHighlight::Matched
            ))
        );

        // Wrapped table whitespace entities preserve selection and search-match
        // highlights without changing wrap positions when the line fills the
        // full column width.
        let tbl_ws = "| ab&#32;def | x |\n| --- | --- |\n| abc&#32;def | y |\n";
        let sp1 = tbl_ws.find("&#32;").unwrap()..tbl_ws.find("&#32;").unwrap() + 5;
        let sp2 = tbl_ws.rfind("&#32;").unwrap()..tbl_ws.rfind("&#32;").unwrap() + 5;
        let sp_matches = vec![sp1.clone(), sp2.clone()];
        let tbl_ws_plain = layout(tbl_ws, tbl_ws.len(), 10, 10, false);
        let tbl_ws_page = crate::layout::layout(
            tbl_ws,
            Selection::at(tbl_ws.len()),
            crate::find::Highlights {
                matches: &sp_matches,
                active: None,
            },
            10,
            10,
            false,
            &mut cache,
        );
        assert_eq!(tbl_ws_page.rows.len(), tbl_ws_plain.rows.len());
        assert!(
            tbl_ws_page
                .rows
                .iter()
                .flat_map(|r| &r.glyphs)
                .filter(|g| g.matched)
                .count()
                >= 2,
            "wrapped &#32; entities should keep search match highlights"
        );
        let tbl_ws_sel = crate::layout::test_selected_layout(
            tbl_ws,
            Selection {
                anchor: sp2.start,
                cursor: sp2.end,
                drag_reveal: None,
            },
            10,
            10,
            false,
        );
        assert_eq!(tbl_ws_sel.rows.len(), tbl_ws_plain.rows.len());
        assert!(
            tbl_ws_sel
                .rows
                .iter()
                .flat_map(|r| &r.glyphs)
                .any(|g| g.selected),
            "selected wrapped &#32; entity should stay highlighted"
        );

        // Newline-terminated unclosed tables preserve edge highlights set by
        // `table::reflow` for trailing wrapped whitespace entities.
        for eof_tbl in [
            "a | b\n--- | ---\nx | abc&#32;\n",
            "a | b\n--- | ---\nx | abc&#32;",
        ] {
            let start = eof_tbl.find("&#32;").unwrap();
            let sel_page = crate::layout::test_selected_layout(
                eof_tbl,
                Selection {
                    anchor: start,
                    cursor: start + 5,
                    drag_reveal: None,
                },
                8,
                10,
                false,
            );
            assert!(
                sel_page.rows.iter().any(|r| matches!(
                    r.break_highlight,
                    Some((_, crate::layout::BreakHighlight::Selected))
                )),
                "expected preserved table edge break_highlight for {eof_tbl:?}"
            );
            let match_range = start..start + 5;
            let match_vec = vec![match_range];
            let m_page = crate::layout::layout(
                eof_tbl,
                Selection::at(0),
                crate::find::Highlights {
                    matches: &match_vec,
                    active: None,
                },
                8,
                10,
                false,
                &mut cache,
            );
            assert!(
                m_page.rows.iter().any(|r| matches!(
                    r.break_highlight,
                    Some((_, crate::layout::BreakHighlight::Matched))
                )),
                "expected preserved table edge match highlight for {eof_tbl:?}"
            );
        }

        // Hit-testing an escaped character returns the start of the escape so
        // dragging `a` to `*` in `a\*b` (or `x` to `|` in `| x\|y |`) selects
        // only the preceding text and never splits the backslash off.
        let esc_hit = "a\\*b";
        let esc_page = layout(esc_hit, esc_hit.len(), 20, 10, false);
        assert_eq!(esc_page.rows[0].hit(0), 0);
        assert_eq!(esc_page.rows[0].hit(1), 1);
        assert_eq!(esc_page.rows[0].hit(2), 3);

        let tbl_esc_hit = "| x\\|y |\n| --- |\n";
        let tbl_esc_page = layout(tbl_esc_hit, tbl_esc_hit.len(), 20, 10, false);
        let pipe_col = tbl_esc_page.rows[0]
            .glyphs
            .iter()
            .find(|g| g.text == "|")
            .unwrap()
            .x;
        assert_eq!(
            tbl_esc_page.rows[0].hit(pipe_col),
            tbl_esc_hit.find("\\|").unwrap()
        );

        // Double-click word selection resolves across decoded HTML entities and
        // escapes while keeping Markdown delimiters and multi-digit list
        // numbers intact as boundaries.
        let word_doc = "clich&eacute; isn&apos;t a &mdash; b a\\*b abc**def**";
        let word_prev = crate::markdown::test_tree(word_doc);
        let eacute = word_doc.find("&eacute;").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                0,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(0.."clich&eacute;".len())
        );
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                eacute,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(0.."clich&eacute;".len())
        );
        let apos = word_doc.find("&apos;").unwrap();
        let isnt_start = word_doc.find("isn").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                apos,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(isnt_start..isnt_start + "isn&apos;t".len())
        );
        let mdash = word_doc.find("&mdash;").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                mdash,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(mdash..mdash + "&mdash;".len())
        );
        let esc_star = word_doc.find("\\*").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                esc_star,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(esc_star..esc_star + 2)
        );
        let abc_start = word_doc.find("abc").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &word_prev,
                word_doc,
                abc_start,
                word_doc.len(),
                word_doc.len(),
                None,
                false,
                None,
            ),
            Some(abc_start..abc_start + 3)
        );

        let list_word_doc = "1. first\n99. clich&eacute; _foo caf&eacute;_ foo_bar";
        let list_word_prev = crate::markdown::test_tree(list_word_doc);
        let ninety_nine = list_word_doc.find("99").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &list_word_prev,
                list_word_doc,
                ninety_nine,
                list_word_doc.len(),
                list_word_doc.len(),
                None,
                false,
                None,
            ),
            Some(ninety_nine..ninety_nine + 2)
        );
        let em_cafe = list_word_doc.find("caf&eacute;").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &list_word_prev,
                list_word_doc,
                em_cafe,
                list_word_doc.len(),
                list_word_doc.len(),
                None,
                false,
                None,
            ),
            Some(em_cafe..em_cafe + "caf&eacute;".len())
        );
        let snake = list_word_doc.find("foo_bar").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &list_word_prev,
                list_word_doc,
                snake,
                list_word_doc.len(),
                list_word_doc.len(),
                None,
                false,
                None,
            ),
            Some(snake..snake + "foo_bar".len())
        );

        // Text-sizing mode matches layout visibility inside edited scripts:
        // when Kitty sizing is active and the cursor is inside
        // `^clich&eacute;^`, `&eacute;` is revealed so double-clicking `eacute`
        // selects `eacute`.
        let script_word = "^clich&eacute;^";
        let script_prev = crate::markdown::test_tree(script_word);
        let eacute_word = script_word.find("eacute").unwrap();
        assert_eq!(
            crate::markdown::rendered_word_range(
                &script_prev,
                script_word,
                eacute_word,
                2,
                2,
                None,
                true,
                None,
            ),
            Some(eacute_word..eacute_word + "eacute".len())
        );
        assert_eq!(
            crate::markdown::rendered_word_range(
                &script_prev,
                script_word,
                script_word.find("&eacute;").unwrap(),
                2,
                2,
                None,
                false,
                None,
            ),
            Some(1..script_word.len() - 1)
        );
    }

    #[test]
    fn html_inline_styles_scripts_links_headings_and_rules_render_and_reveal() {
        // Inline HTML formatting hides GitHub-allowed tags when outside,
        // applies effects, and leaves sanitized tags like `<u>` as plain text.
        let inline = "<b>b</b> <strong>s</strong> <i>i</i> <em>e</em> <s>x</s> <del>d</del> \
                      <strike>k</strike> <u>u</u> <ins>n</ins> <mark>m</mark> <code>c</code> \
                      <kbd>K</kbd> <tt>t</tt> <samp>o</samp> <small>q</small>";
        assert_eq!(
            preview(inline, inline.len()),
            "b s i e x d k <u>u</u> n m c K t o q"
        );
        let page = layout(inline, inline.len(), 80, 10, true);
        let glyph_mods = |ch: &str| {
            page.rows[0]
                .glyphs
                .iter()
                .find(|g| g.text == ch)
                .unwrap()
                .modifiers
        };
        assert!(glyph_mods("b").contains(Effects::BOLD));
        assert!(glyph_mods("s").contains(Effects::BOLD));
        assert!(glyph_mods("i").contains(Effects::ITALIC));
        assert!(glyph_mods("e").contains(Effects::ITALIC));
        assert!(glyph_mods("x").contains(Effects::STRIKETHROUGH));
        assert!(glyph_mods("d").contains(Effects::STRIKETHROUGH));
        assert!(glyph_mods("k").contains(Effects::STRIKETHROUGH));
        assert!(!glyph_mods("u").contains(Effects::UNDERLINE));
        assert!(glyph_mods("n").contains(Effects::UNDERLINE));
        assert!(glyph_mods("m").contains(Effects::INVERT));
        assert!(glyph_mods("c").contains(Effects::INVERT));
        assert!(glyph_mods("K").contains(Effects::INVERT));
        assert!(glyph_mods("t").contains(Effects::INVERT));
        assert!(glyph_mods("o").contains(Effects::INVERT));
        assert!(glyph_mods("q").contains(Effects::DIMMED));

        // Cursor inside `<b>b</b>` reveals its tags.
        assert!(preview(inline, 3).starts_with("<b>b</b> s"));

        // HTML `<sup>`/`<sub>` render with OSC 66 in Kitty mode, stay literal
        // in plain mode, preserve outer script on mixed Markdown/HTML nesting,
        // and clip multiline blockquotes.
        let scripts = "x<sup>2</sup> + H<sub>2</sub>O ^a<sub>b</sub>c^ <sup>d~e~f</sup>";
        let kitty_page = layout(scripts, scripts.len(), 80, 10, true);
        let kitty_text: String = kitty_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(kitty_text, "x2 + H2O a<sub>b</sub>c d~e~f");
        assert_eq!(
            kitty_page.rows[0].glyphs[1].script,
            Some(crate::markdown::Script::Superscript)
        );
        let h2_sub = kitty_page.rows[0]
            .glyphs
            .iter()
            .filter(|g| g.text == "2")
            .nth(1)
            .unwrap();
        assert_eq!(h2_sub.script, Some(crate::markdown::Script::Subscript));

        let plain_page = layout(scripts, scripts.len(), 80, 10, false);
        let plain_text: String = plain_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(plain_text, scripts);

        let quoted_sup = "> <sup>one\n> two</sup>";
        let qpage = layout(quoted_sup, quoted_sup.len(), 40, 10, true);
        assert_eq!(qpage.rows[1].glyphs[0].text, "\u{2502}");
        assert_eq!(qpage.rows[1].glyphs[0].script, None);
        assert_eq!(
            qpage.rows[1].glyphs[2].script,
            Some(crate::markdown::Script::Superscript)
        );

        // HTML `<a href="...">` hides tags, underlines label, resolves target,
        // and reveals when editing inside.
        let link_doc = "Visit <a href=\"https://example.com\">Docs</a> now";
        assert_eq!(preview(link_doc, link_doc.len()), "Visit Docs now");
        let link_page = layout(link_doc, link_doc.len(), 60, 10, true);
        let docs_col = "Visit ".len() as u16;
        let hit = link_page.hit(docs_col, 0, 0, 10).unwrap();
        assert_eq!(
            link_page.link(docs_col, hit),
            Some(&Target::Url("https://example.com".into()))
        );
        assert_eq!(preview(link_doc, link_doc.find("Docs").unwrap()), link_doc);

        // HTML headings scale in Kitty mode, hide tags until edited, and
        // resolve `#id` and slug anchors; `<hr>` renders as a horizontal rule.
        let block_doc =
            "<h1 id=\"intro\">Main <b>Title</b></h1>\n<h2>Sub Title</h2>\n<hr class=\"s\">\nend\n";
        let bpage = layout(block_doc, block_doc.len(), 60, 15, true);
        assert_eq!(bpage.rows[0].heading, Some(1));
        assert_eq!(bpage.rows[0].scale, 3);
        let row0: String = bpage.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row0, "Main Title");
        assert_eq!(bpage.rows[1].heading, Some(2));
        assert_eq!(bpage.rows[1].scale, 2);
        let row1: String = bpage.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(row1, "Sub Title");
        assert!(bpage.rows[2].glyphs.iter().all(|g| g.text == "\u{2500}"));
        let block_tree =
            md_syntax::DocumentTree::from_str(block_doc, crate::markdown::md_syntax_options());
        assert_eq!(crate::markdown::anchor(&block_tree, "intro"), Some(0));
        assert_eq!(
            crate::markdown::anchor(&block_tree, "sub-title"),
            Some(block_doc.find("<h2>").unwrap())
        );

        // Editing the `<hr>` line reveals the raw `<hr>` tag.
        let hr_pos = block_doc.find("<hr").unwrap();
        let hr_edit = layout(block_doc, hr_pos, 60, 15, true);
        let hr_row: String = hr_edit.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(hr_row, "<hr class=\"s\">");

        // Empty tags, unclosed tags, and tags glued to combining marks stay
        // literal.
        let safe = "<b></b> <b>open <b>a</b>\u{301} <a href=\"u\"></a>";
        assert_eq!(preview(safe, safe.len()), safe);

        // `<kbd>` suppresses spellchecking just like `<code>`.
        let kbd_doc = "Press <kbd>mispelled</kbd> and mispelled";
        let kbd_idx = crate::markdown::parse(kbd_doc, &mut crate::markdown::SyntaxCache::default());
        let kbd_word = kbd_doc.find("mispelled").unwrap();
        let prose_word = kbd_doc.rfind("mispelled").unwrap();
        assert!(kbd_idx.no_spell().iter().any(|r| r.contains(&kbd_word)));
        assert!(!kbd_idx.no_spell().iter().any(|r| r.contains(&prose_word)));

        // HTML formatting and links work inside GFM tables, while `<h1>` inside
        // tables or Markdown headings stays literal without changing the row's
        // heading level; inline `<h1>` in a paragraph renders as bold text.
        let table_doc = "| <b>bold</b> | <a href=\"https://example.com\">link</a> | <h1>hdr</h1> \
                         |\n| --- | --- | --- |\n";
        let tpage = layout(table_doc, table_doc.len(), 80, 10, true);
        let trow: String = tpage.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(trow.contains("bold"));
        assert!(trow.contains("link"));
        assert!(trow.contains("<h1>hdr</h1>"));
        assert!(!trow.contains("<b>"));
        assert!(!trow.contains("<a "));
        assert_eq!(tpage.rows[0].heading, None);

        let inline_hdr = "prefix <h1>inline</h1> suffix";
        let ipage = layout(inline_hdr, inline_hdr.len(), 60, 10, true);
        let irow: String = ipage.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(irow, "prefix inline suffix");
        assert_eq!(ipage.rows[0].heading, None);
        assert!(
            ipage.rows[0].glyphs["prefix ".len()]
                .modifiers
                .contains(Effects::BOLD)
        );

        let nested_hdr = "## <h1>Inner</h1>\n> <h1>Quoted</h1>\n> <hr>\n";
        let npage = layout(nested_hdr, nested_hdr.len(), 60, 10, true);
        assert_eq!(npage.rows[0].heading, Some(2));
        let nrow0: String = npage.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(nrow0, "<h1>Inner</h1>");
        assert_eq!(npage.rows[1].heading, Some(1));
        assert_eq!(npage.rows[1].glyphs[0].text, "\u{2502}");
        assert!(npage.rows[2].glyphs[0].text == "\u{2502}");
        assert!(
            npage.rows[2].glyphs[2..]
                .iter()
                .all(|g| g.text == "\u{2500}")
        );

        // HTML heading anchor lookup handles list-like text, inline HTML +
        // entities, surrounding whitespace, multiline headings inside
        // blockquotes, and earliest-wins ID precedence.
        let anchor_doc = "<h1>1. Overview</h1>\n<h2><i>Hello</i> &amp; World</h2>\n<h3>  Spaced  \
                          </h3>\n\n> <h2>First\n> Second</h2>\n\n# Custom\n<h2 \
                          id=\"custom\">Later ID</h2>\n";
        let anchor_tree =
            md_syntax::DocumentTree::from_str(anchor_doc, crate::markdown::md_syntax_options());
        assert_eq!(crate::markdown::anchor(&anchor_tree, "1-overview"), Some(0));
        assert_eq!(
            crate::markdown::anchor(&anchor_tree, "hello--world"),
            Some(anchor_doc.find("<h2>").unwrap())
        );
        assert_eq!(
            crate::markdown::anchor(&anchor_tree, "spaced"),
            Some(anchor_doc.find("<h3>").unwrap())
        );
        assert_eq!(
            crate::markdown::anchor(&anchor_tree, "first-second"),
            Some(anchor_doc.find("<h2>First").unwrap())
        );
        assert_eq!(
            crate::markdown::anchor(&anchor_tree, "custom"),
            Some(anchor_doc.find("<h2 id=\"custom\">").unwrap())
        );

        // Multiline anchors containing both text and an inline image keep the
        // text underlined and clickable.
        let mixed_link =
            "Visit <a href=\"https://example.com/mix\">First\nSecond <img src=\"x.png\"></a> end";
        let mpage = layout(mixed_link, mixed_link.len(), 60, 10, true);
        let first_col = "Visit ".len() as u16;
        let first_hit = mpage.hit(first_col, 0, 0, 10).unwrap();
        assert_eq!(
            mpage.link(first_col, first_hit),
            Some(&Target::Url("https://example.com/mix".into()))
        );
        assert!(
            mpage.rows[0].glyphs["Visit ".len()]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        let second_hit = mpage.hit(0, 1, 0, 10).unwrap();
        assert_eq!(
            mpage.link(0, second_hit),
            Some(&Target::Url("https://example.com/mix".into()))
        );

        // Standalone HTML heading before a Markdown heading still sets
        // `Format::no_image` on the HTML heading range.
        let hdr_order = "<h1>Earlier</h1>\n\n# Later\n";
        let hdr_idx =
            crate::markdown::parse(hdr_order, &mut crate::markdown::SyntaxCache::default());
        let hdr_md = hdr_idx.formats(hdr_order, 0..hdr_order.len(), hdr_order.len(), None);
        assert!(hdr_md.formats[hdr_order.find("Earlier").unwrap()].no_image);
        assert!(hdr_md.formats[hdr_order.find("Later").unwrap()].no_image);

        // Nested script inside an outer script containing an image keeps both
        // script delimiter pairs visible.
        let nested_img_script = "x^a~b~![dot](a.png)^";
        let nspage = layout(nested_img_script, nested_img_script.len(), 60, 10, true);
        let nsrow: String = nspage.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(nsrow.starts_with("x^a~b~"));
        assert!(nspage.rows[0].glyphs.iter().all(|g| g.script.is_none()));

        // Multiline HTML links in blockquotes exclude the continuation quote
        // bar from underlining and hit-testing while still revealing both tags
        // when editing inside.
        let quoted_link = "> <a href=\"https://example.com/q\">first\n> second</a>";
        let ql_page = layout(quoted_link, quoted_link.len(), 60, 10, true);
        assert_eq!(ql_page.rows[1].glyphs[0].text, "\u{2502}");
        assert!(
            !ql_page.rows[1].glyphs[0]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        let bar_hit = ql_page.hit(0, 1, 0, 10).unwrap();
        assert_eq!(ql_page.link(0, bar_hit), None);
        let second_hit = ql_page.hit(2, 1, 0, 10).unwrap();
        assert_eq!(
            ql_page.link(2, second_hit),
            Some(&Target::Url("https://example.com/q".into()))
        );
        assert!(
            ql_page.rows[1].glyphs[2]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        // Editing inside line 2 reveals `<a href="...">` on line 1 too.
        let ql_edit = layout(
            quoted_link,
            quoted_link.find("second").unwrap(),
            60,
            10,
            true,
        );
        let ql_row0: String = ql_edit.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(ql_row0.contains("<a href=\"https://example.com/q\">first"));

        // Multiline image-only HTML anchors inside blockquotes preserve the
        // anchor wrapper lines and attach the target to the image.
        let quoted_img_anchor = "> <a href=\"#target\">\n> <img src=\"a.png\">\n> </a>";
        let qia_idx = crate::markdown::parse(
            quoted_img_anchor,
            &mut crate::markdown::SyntaxCache::default(),
        );
        let qia_md = qia_idx.formats(
            quoted_img_anchor,
            0..quoted_img_anchor.len(),
            quoted_img_anchor.len(),
            None,
        );
        assert_eq!(qia_md.images.len(), 1);
        assert_eq!(qia_md.links.len(), 1);
        assert_eq!(qia_md.links[0].range, qia_md.images[0].range);
        assert!(!qia_md.formats[quoted_img_anchor.find("<a ").unwrap()].is_hidden());
        assert!(!qia_md.formats[quoted_img_anchor.find("</a>").unwrap()].is_hidden());

        // Multiline HTML inline formatting in blockquotes excludes the
        // continuation quote bar while revealing both tags when editing inside.
        let quoted_mark = "> <mark>first\n> second</mark>";
        let qm_page = layout(quoted_mark, quoted_mark.len(), 60, 10, true);
        assert_eq!(qm_page.rows[1].glyphs[0].text, "\u{2502}");
        assert!(
            !qm_page.rows[1].glyphs[0]
                .modifiers
                .contains(Effects::INVERT)
        );
        assert!(
            qm_page.rows[0].glyphs[2]
                .modifiers
                .contains(Effects::INVERT)
        );
        assert!(
            qm_page.rows[1].glyphs[2]
                .modifiers
                .contains(Effects::INVERT)
        );
        let qm_edit = layout(
            quoted_mark,
            quoted_mark.find("second").unwrap(),
            60,
            10,
            true,
        );
        let qm_row0: String = qm_edit.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert!(qm_row0.contains("<mark>first"));

        // Multiline opening tag with a single-line label still clips link
        // styling and hit-testing to container-stripped content lines.
        let multiline_open_link = "> <a\n> href=\"https://example.com/m\">Docs</a>";
        let mol_page = layout(multiline_open_link, multiline_open_link.len(), 60, 10, true);
        assert_eq!(mol_page.rows[1].glyphs[0].text, "\u{2502}");
        assert!(
            !mol_page.rows[1].glyphs[0]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        let mol_bar_hit = mol_page.hit(0, 1, 0, 10).unwrap();
        assert_eq!(mol_page.link(0, mol_bar_hit), None);
        let docs_x = mol_page.rows[1]
            .glyphs
            .iter()
            .find(|g| g.text == "D")
            .unwrap()
            .x;
        let docs_hit = mol_page.hit(docs_x, 1, 0, 10).unwrap();
        assert_eq!(
            mol_page.link(docs_x, docs_hit),
            Some(&Target::Url("https://example.com/m".into()))
        );

        // Deeply nested HTML tags merge into O(1) effect runs and avoid
        // quadratic work during formatting.
        let depth = 2000;
        let nested_html = format!("{}x{}", "<b>".repeat(depth), "</b>".repeat(depth));
        let nested_idx =
            crate::markdown::parse(&nested_html, &mut crate::markdown::SyntaxCache::default());
        let nested_md =
            nested_idx.formats(&nested_html, 0..nested_html.len(), nested_html.len(), None);
        let x_pos = depth * 3;
        assert!(nested_md.formats[x_pos].modifiers.contains(Effects::BOLD));
        assert!(!nested_md.formats[x_pos].is_hidden());
        assert!(nested_md.formats[0].is_hidden());
        assert!(nested_md.formats[nested_html.len() - 1].is_hidden());

        // HTML blocks decode character entities and keep literal Markdown
        // delimiters intact in both preview and heading anchor lookup.
        let html_ent_doc = "<h2>Research &amp; \
                            Development</h2>\n<h2>_config_</h2>\n<p>Caf&eacute; &mdash; open</p>\n";
        let he_page = layout(html_ent_doc, html_ent_doc.len(), 80, 10, true);
        let he_row0: String = he_page.rows[0].glyphs.iter().map(|g| g.text).collect();
        let he_row1: String = he_page.rows[1].glyphs.iter().map(|g| g.text).collect();
        let he_row2: String = he_page.rows[2].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(he_row0, "Research & Development");
        assert_eq!(he_page.rows[0].heading, Some(2));
        assert_eq!(he_row1, "_config_");
        assert_eq!(he_row2, "Caf\u{00E9} \u{2014} open");
        let html_ent_tree =
            md_syntax::DocumentTree::from_str(html_ent_doc, crate::markdown::md_syntax_options());
        assert_eq!(
            crate::markdown::anchor(&html_ent_tree, "research--development"),
            Some(0)
        );
        assert_eq!(
            crate::markdown::anchor(&html_ent_tree, "_config_"),
            Some(html_ent_doc.find("<h2>_config_</h2>").unwrap())
        );
        assert_eq!(crate::markdown::anchor(&html_ent_tree, "config"), None);

        // Editing inside `&amp;` in an HTML heading reveals both the entity and
        // the heading tags.
        let amp_pos = html_ent_doc.find("&amp;").unwrap() + 1;
        let he_edit = layout(html_ent_doc, amp_pos, 80, 10, true);
        let he_edit_row0: String = he_edit.rows[0].glyphs.iter().map(|g| g.text).collect();
        assert_eq!(he_edit_row0, "<h2>Research &amp; Development</h2>");

        // Entities inside a cross-block HTML comment stay literal in paragraph
        // text.
        let comment_ent = "<!--\n\n&amp; --> &amp;";
        assert_eq!(
            preview(comment_ent, comment_ent.len()),
            "<!--\n\n&amp; --> &"
        );

        // Nested Markdown and HTML links resolve the innermost target on both
        // click and cursor lookup, including across multiline HTML anchors.
        let nested_link = "See <a href=\"outer.md\">before [inside](inner.md) after</a>";
        let nl_page = layout(nested_link, nested_link.len(), 80, 10, true);
        let before_col = "See ".len() as u16;
        let inside_col = "See before ".len() as u16;
        let before_hit = nl_page.hit(before_col, 0, 0, 10).unwrap();
        let inside_hit = nl_page.hit(inside_col, 0, 0, 10).unwrap();
        assert_eq!(
            nl_page.link(before_col, before_hit),
            Some(&Target::Url("outer.md".into()))
        );
        assert_eq!(
            nl_page.link(inside_col, inside_hit),
            Some(&Target::Url("inner.md".into()))
        );
        assert_eq!(
            nl_page.link_at_cursor(nested_link.find("inside").unwrap()),
            Some(&Target::Url("inner.md".into()))
        );
        assert_eq!(
            nl_page.link_at_cursor(nested_link.find("before").unwrap()),
            Some(&Target::Url("outer.md".into()))
        );

        let multi_nested = "See <a href=\"outer.md\">before\n[inside\nlink](inner.md)\nafter</a>";
        let mn_page = layout(multi_nested, multi_nested.len(), 80, 10, true);
        let mn_inside = mn_page.hit(0, 1, 0, 10).unwrap();
        let mn_link = mn_page.hit(0, 2, 0, 10).unwrap();
        let mn_after = mn_page.hit(0, 3, 0, 10).unwrap();
        assert_eq!(
            mn_page.link(0, mn_inside),
            Some(&Target::Url("inner.md".into()))
        );
        assert_eq!(
            mn_page.link(0, mn_link),
            Some(&Target::Url("inner.md".into()))
        );
        assert_eq!(
            mn_page.link(0, mn_after),
            Some(&Target::Url("outer.md".into()))
        );
        assert_eq!(
            mn_page.link_at_cursor(multi_nested.find("link").unwrap()),
            Some(&Target::Url("inner.md".into()))
        );

        let html_in_md = "[before <a href=\"inner.md\">click</a> after](outer.md)";
        let him_page = layout(html_in_md, html_in_md.len(), 80, 10, true);
        let click_col = "before ".len() as u16;
        let click_hit = him_page.hit(click_col, 0, 0, 10).unwrap();
        assert_eq!(
            him_page.link(click_col, click_hit),
            Some(&Target::Url("inner.md".into()))
        );
        let outer_hit = him_page.hit(0, 0, 0, 10).unwrap();
        assert_eq!(
            him_page.link(0, outer_hit),
            Some(&Target::Url("outer.md".into()))
        );

        // Cross-block HTML anchors and multiline HTML anchors with nested
        // Markdown linked images preserve inner Markdown link precedence and
        // never underline or hit-test continuation blockquote bars.
        let cross_block_img = "<a href=\"outer.md\">\n\n[![alt](a.png)](inner.md)\n\n</a>";
        let cbi_page = layout(cross_block_img, cross_block_img.len(), 80, 10, true);
        let cbi_img_offset = cross_block_img.find("![alt]").unwrap();
        assert_eq!(
            cbi_page.link_at_cursor(cbi_img_offset),
            Some(&Target::Url("inner.md".into()))
        );

        let multi_md_img = "See <a href=\"outer.md\">[![a\nb](a.png)](inner.md)</a>";
        let mmi_page = layout(multi_md_img, multi_md_img.len(), 80, 10, true);
        assert_eq!(
            mmi_page.link_at_cursor(multi_md_img.find("![a").unwrap()),
            Some(&Target::Url("inner.md".into()))
        );

        let quoted_multi_img = "> See <a href=\"outer.md\">some <img\n> src=\"a.png\"> text</a>";
        let qmi_bar2 = quoted_multi_img.find("\n> ").unwrap() + 1;
        let qmi_page = layout(
            quoted_multi_img,
            quoted_multi_img.find("src=").unwrap(),
            80,
            10,
            true,
        );
        assert_eq!(qmi_page.rows[1].glyphs[0].text, "\u{2502}");
        assert!(
            !qmi_page.rows[1].glyphs[0]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        let qmi_bar_hit = qmi_page.hit(0, 1, 0, 10).unwrap();
        assert_eq!(qmi_page.link(0, qmi_bar_hit), None);
        assert_eq!(qmi_page.link_at_cursor(qmi_bar2), None);

        let quoted_wrapper_multi_img = "> <a href=\"outer.md\">\n> <img\n> src=\"a.png\">\n> </a>";
        let qw_bar2 = quoted_wrapper_multi_img.find("> src=").unwrap();
        let qw_page = layout(
            quoted_wrapper_multi_img,
            quoted_wrapper_multi_img.find("src=").unwrap(),
            80,
            10,
            true,
        );
        assert_eq!(qw_page.rows[2].glyphs[0].text, "\u{2502}");
        assert!(
            !qw_page.rows[2].glyphs[0]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        let qw_bar_hit = qw_page.hit(0, 2, 0, 10).unwrap();
        assert_eq!(qw_page.link(0, qw_bar_hit), None);
        assert_eq!(qw_page.link_at_cursor(qw_bar2), None);

        // Inline anchors wrapping multiline `<img>` tags (or multiple images
        // where neither anchor tag is standalone on its line) hide their
        // opening/closing tags without treating them as standalone wrappers.
        for sample in [
            "See <a href=\"full.png\"><img\n src=\"thumb.png\"></a> here",
            "<a href=\"full.png\"><img\n src=\"thumb.png\"></a>",
            "<a href=\"full.png\"><img src=\"a.png\">\n<img src=\"b.png\"></a>",
            "See <a href=\"full.png\">\n<img src=\"thumb.png\">\n</a> here",
            "plain\r<a href=\"full.png\">\n<img src=\"thumb.png\"></a>",
        ] {
            let idx = crate::markdown::parse(sample, &mut crate::markdown::SyntaxCache::default());
            let md = idx.formats(sample, 0..sample.len(), sample.len(), None);
            let open_pos = sample.find("<a ").unwrap();
            let close_pos = sample.find("</a>").unwrap();
            assert!(
                md.formats[open_pos].is_hidden(),
                "expected <a ...> hidden for {sample:?}"
            );
            assert!(
                md.formats[close_pos].is_hidden(),
                "expected </a> hidden for {sample:?}"
            );
            let img_pos = sample.find("<img").unwrap();
            assert!(
                md.links
                    .iter()
                    .any(|l| l.range.contains(&img_pos)
                        && l.target == Target::Url("full.png".into())),
                "expected image clickable for {sample:?}"
            );
        }

        // An image-only wrapper with even one standalone anchor tag line keeps
        // its wrapper tags intact so hiding them does not leave a blank line.
        let half_wrapper = "<a href=\"full.png\">\n<img src=\"thumb.png\"></a>";
        let hw_idx =
            crate::markdown::parse(half_wrapper, &mut crate::markdown::SyntaxCache::default());
        let hw_md = hw_idx.formats(
            half_wrapper,
            0..half_wrapper.len(),
            half_wrapper.len(),
            None,
        );
        assert!(!hw_md.formats[0].is_hidden());
        assert!(!hw_md.formats[half_wrapper.find("</a>").unwrap()].is_hidden());
        let hw_img = half_wrapper.find("<img").unwrap();
        assert!(
            hw_md
                .links
                .iter()
                .any(|l| l.range.contains(&hw_img) && l.target == Target::Url("full.png".into()))
        );

        // Suppressed HTML comments inside `<a href="...">` are neither
        // underlined nor clickable while surrounding link text remains active.
        let comment_link = "<a href=\"target.md\">before<!-- hidden -->after</a>";
        let cl_page = layout(comment_link, comment_link.len(), 80, 10, true);
        let comment_col = "before<!-- ".len() as u16;
        let cl_before_hit = cl_page.hit(0, 0, 0, 10).unwrap();
        let cl_comment_hit = cl_page.hit(comment_col, 0, 0, 10).unwrap();
        let cl_after_col = "before<!-- hidden -->".len() as u16;
        let cl_after_hit = cl_page.hit(cl_after_col, 0, 0, 10).unwrap();
        assert_eq!(
            cl_page.link(0, cl_before_hit),
            Some(&Target::Url("target.md".into()))
        );
        assert_eq!(cl_page.link(comment_col, cl_comment_hit), None);
        assert!(
            !cl_page.rows[0].glyphs[comment_col as usize]
                .modifiers
                .contains(Effects::UNDERLINE)
        );
        assert_eq!(
            cl_page.link(cl_after_col, cl_after_hit),
            Some(&Target::Url("target.md".into()))
        );

        // Bare `\r` boundaries prevent standalone HTML headings and `<hr>` from
        // bleeding onto preceding text, and clip CR-separated blockquoted
        // scripts to content lines.
        let cr_hdr = "plain\r<h1>Title</h1>\nplain\r<hr>\n";
        let cr_page = layout(cr_hdr, cr_hdr.len(), 80, 10, true);
        assert_eq!(cr_page.rows[0].heading, None);
        assert!(!cr_page.rows[0].glyphs[0].modifiers.contains(Effects::BOLD));
        assert!(
            cr_page.rows[0].glyphs["plain\r".len()]
                .modifiers
                .contains(Effects::BOLD)
        );
        let cr_row1: String = cr_page.rows[1].glyphs.iter().map(|g| g.text).collect();
        assert!(cr_row1.contains("<hr>"));

        let cr_script = "> <sup>one\r> two</sup>";
        let crs_idx =
            crate::markdown::parse(cr_script, &mut crate::markdown::SyntaxCache::default());
        let crs_md = crs_idx.formats_with_text_sizing(
            cr_script,
            0..cr_script.len(),
            cr_script.len(),
            None,
            true,
        );
        assert_eq!(
            crs_md.formats[cr_script.find("one").unwrap()].script,
            Some(crate::markdown::Script::Superscript)
        );
        assert_eq!(crs_md.formats[cr_script.rfind('>').unwrap()].script, None);
        assert_eq!(
            crs_md.formats[cr_script.find("two").unwrap()].script,
            Some(crate::markdown::Script::Superscript)
        );

        // Incremental DocumentTree edit updates HTML formatting accurately.
        let before_str = "<b>bold</b> text";
        let mut doc = Document::new(before_str.into());
        let _ = doc.tree();
        let insert_at = before_str.len();
        doc.replace(
            Selection::at(insert_at),
            insert_at..insert_at,
            " <i>ital</i>",
            None,
        );
        let after_str = doc.source();
        let md = crate::markdown::viewport_markdown(
            doc.tree(),
            after_str,
            0..after_str.len(),
            after_str.len(),
            after_str.len(),
            None,
            false,
            None,
            &crate::theme::DEFAULT_THEME,
        );
        let ital_start = after_str.find("ital").unwrap();
        assert!(md.formats[ital_start].modifiers.contains(Effects::ITALIC));
        assert!(md.formats[ital_start - 1].is_hidden());
    }

    #[test]
    fn clickable_link_matches_pretty_display_mode_across_link_forms() {
        // 1. Standard Markdown link: pretty mode is clickable; cursor inside or
        //    an active Find match on closing syntax reveals it and suppresses
        //    plain click while keeping `Page::link` (Ctrl-click) intact.
        let text = "See [docs](#target) and <https://example.org> and [](empty.md)";
        let outside = layout(text, 0, 80, 10, false);
        let docs_col = "See ".len() as u16;
        let docs_hit = outside.hit(docs_col, 0, 0, 10).unwrap();
        assert_eq!(
            outside.clickable_link(docs_col, docs_hit),
            Some(&Target::Url("#target".into()))
        );
        assert_eq!(
            outside.link(docs_col, docs_hit),
            Some(&Target::Url("#target".into()))
        );

        let inside_docs = text.find("docs").unwrap();
        let revealed = layout(text, inside_docs, 80, 10, false);
        let url_col = text.find("#target").unwrap() as u16;
        let url_hit = revealed.hit(url_col, 0, 0, 10).unwrap();
        assert_eq!(revealed.clickable_link(url_col, url_hit), None);
        assert_eq!(
            revealed.link(url_col, url_hit),
            Some(&Target::Url("#target".into()))
        );

        // Active Find match on the closing `)` reveals `[docs](#target)` even
        // though `cursor == outer.end`.
        let close_paren = text.find(')').unwrap();
        let mut cache = crate::markdown::SyntaxCache::default();
        let active_range = close_paren..close_paren + 1;
        let matched = crate::layout::layout(
            text,
            Selection {
                anchor: close_paren,
                cursor: close_paren + 1,
                drag_reveal: None,
            },
            crate::find::Highlights {
                matches: std::slice::from_ref(&active_range),
                active: Some(&active_range),
            },
            80,
            10,
            false,
            &mut cache,
        );
        let matched_hit = matched.hit(url_col, 0, 0, 10).unwrap();
        assert_eq!(matched.clickable_link(url_col, matched_hit), None);
        assert_eq!(
            matched.link(url_col, matched_hit),
            Some(&Target::Url("#target".into()))
        );

        // Empty-label link is clickable when cursor is outside, not when
        // inside.
        let empty_start = text.find("[](empty.md)").unwrap();
        let empty_col = outside.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == empty_start + 3)
            .unwrap()
            .x;
        let empty_hit = outside.hit(empty_col, 0, 0, 10).unwrap();
        assert_eq!(
            outside.clickable_link(empty_col, empty_hit),
            Some(&Target::Url("empty.md".into()))
        );
        let inside_empty = layout(text, empty_start + 1, 80, 10, false);
        let inside_empty_col = inside_empty.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == empty_start + 3)
            .unwrap()
            .x;
        let inside_empty_hit = inside_empty.hit(inside_empty_col, 0, 0, 10).unwrap();
        assert_eq!(
            inside_empty.clickable_link(inside_empty_col, inside_empty_hit),
            None
        );
        assert_eq!(
            inside_empty.link(inside_empty_col, inside_empty_hit),
            Some(&Target::Url("empty.md".into()))
        );

        // 2. Multiline HTML link: editing on line 1 reveals line 2 as well, and
        //    an active match on `</a>` reveals both lines.
        let multi = "> <a href=\"#target\">first\n> second</a>";
        let multi_outside = layout(multi, multi.len(), 60, 10, false);
        let line2_hit = multi_outside.hit(2, 1, 0, 10).unwrap();
        assert_eq!(
            multi_outside.clickable_link(2, line2_hit),
            Some(&Target::Url("#target".into()))
        );

        let multi_edit = layout(multi, multi.find("first").unwrap(), 60, 10, false);
        let line2_edit_hit = multi_edit.hit(2, 1, 0, 10).unwrap();
        assert_eq!(multi_edit.clickable_link(2, line2_edit_hit), None);
        assert_eq!(
            multi_edit.link(2, line2_edit_hit),
            Some(&Target::Url("#target".into()))
        );

        let close_tag = multi.find("</a>").unwrap()..multi.len();
        let multi_matched = crate::layout::layout(
            multi,
            Selection {
                anchor: close_tag.start,
                cursor: close_tag.end,
                drag_reveal: None,
            },
            crate::find::Highlights {
                matches: std::slice::from_ref(&close_tag),
                active: Some(&close_tag),
            },
            60,
            10,
            false,
            &mut cache,
        );
        let line1_first_x = multi_matched.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == multi.find("first").unwrap())
            .unwrap()
            .x;
        let line1_hit = multi_matched.hit(line1_first_x, 0, 0, 10).unwrap();
        assert_eq!(multi_matched.clickable_link(line1_first_x, line1_hit), None);
        assert_eq!(
            multi_matched.link(line1_first_x, line1_hit),
            Some(&Target::Url("#target".into()))
        );

        // 3. Nested HTML + Markdown link: editing outer keeps inner pretty link
        //    clickable; editing inner reveals both without falling back to
        //    outer.
        let nested = "<a href=\"#outer\">outer [inner](#inner)</a>";
        let on_outer = layout(nested, nested.find("outer ").unwrap(), 80, 10, false);
        let outer_x = on_outer.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == nested.find("outer ").unwrap())
            .unwrap()
            .x;
        let inner_x = on_outer.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == nested.find("inner").unwrap())
            .unwrap()
            .x;
        assert_eq!(
            on_outer.clickable_link(outer_x, on_outer.hit(outer_x, 0, 0, 10).unwrap()),
            None
        );
        assert_eq!(
            on_outer.clickable_link(inner_x, on_outer.hit(inner_x, 0, 0, 10).unwrap()),
            Some(&Target::Url("#inner".into()))
        );

        let on_inner = layout(nested, nested.find("inner").unwrap(), 80, 10, false);
        let inner_edit_x = on_inner.rows[0]
            .glyphs
            .iter()
            .find(|g| g.offset == nested.find("inner").unwrap())
            .unwrap()
            .x;
        let inner_edit_hit = on_inner.hit(inner_edit_x, 0, 0, 10).unwrap();
        assert_eq!(on_inner.clickable_link(inner_edit_x, inner_edit_hit), None);
        assert_eq!(
            on_inner.link(inner_edit_x, inner_edit_hit),
            Some(&Target::Url("#inner".into()))
        );

        // 4. Footnote markers: clickable when cursor is at boundary, revealed
        //    when cursor is strictly inside.
        let foot = "See [^note]\n\n[^note]: body";
        let def_start = foot.find("[^note]:").unwrap();
        let at_def_start = layout(foot, def_start, 60, 10, false);
        let def_hit = at_def_start.hit(2, 2, 0, 10).unwrap();
        assert_eq!(
            at_def_start.clickable_link(2, def_hit),
            Some(&Target::Reference("note".into()))
        );
        let inside_def = layout(foot, def_start + 2, 60, 10, false);
        let inside_def_hit = inside_def.hit(3, 2, 0, 10).unwrap();
        assert_eq!(inside_def.clickable_link(3, inside_def_hit), None);
        assert_eq!(
            inside_def.link(3, inside_def_hit),
            Some(&Target::Reference("note".into()))
        );
    }
}
