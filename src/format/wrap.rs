/// One token inside a paragraph line before wrapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WrapToken {
    /// Allowed wrap point (collapses consecutive ASCII whitespace/soft breaks).
    Break,
    /// Indivisible text that may contain preserved whitespace (such as inside
    /// links, code spans, math, inline HTML, or non-breaking spaces) as well as
    /// any arbitrary Unicode scalar value, including NUL.
    Atom(String),
}

/// One physical line accumulated before wrapping.
#[derive(Clone, Debug)]
pub(super) struct WrapLine {
    pub tokens: Vec<WrapToken>,
    /// True when the line starts inside a multiline verbatim inline
    /// (`DisplayMath`, multiline `InlineMath`, or multiline `InlineHtml`) so
    /// paragraph postprocessing leaves its indentation and syntax untouched.
    pub starts_verbatim: bool,
}

impl WrapLine {
    pub(super) fn new(starts_verbatim: bool) -> Self {
        Self {
            tokens: Vec::new(),
            starts_verbatim,
        }
    }
}

/// Structured buffer of inline lines accumulated while rendering a paragraph,
/// heading, or table cell without relying on in-band sentinel characters.
#[derive(Clone, Debug)]
pub(super) struct InlineBuf {
    pub lines: Vec<WrapLine>,
}

impl InlineBuf {
    pub(super) fn new() -> Self {
        Self {
            lines: vec![WrapLine::new(false)],
        }
    }

    /// Appends non-verbatim text, splitting on literal `\n` into separate
    /// physical lines.
    pub(super) fn push_atom(
        &mut self,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                self.lines.push(WrapLine::new(false));
            }
            if !part.is_empty() {
                push_atom_to_line(self.lines.last_mut().expect("non-empty lines"), part);
            }
        }
    }

    /// Appends an allowed wrap point (collapsing adjacent breaks).
    pub(super) fn push_break(&mut self) {
        let line = self.lines.last_mut().expect("non-empty lines");
        if !matches!(line.tokens.last(), Some(WrapToken::Break)) {
            line.tokens.push(WrapToken::Break);
        }
    }

    /// Appends text that may contain spaces/tabs/newlines where every run of
    /// `[ \t\n]+` becomes an allowed wrap point (for paragraph prose).
    pub(super) fn push_wrappable(
        &mut self,
        text: &str,
    ) {
        let mut start = 0usize;
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if matches!(bytes[i], b' ' | b'\t' | b'\n') {
                if i > start {
                    push_atom_to_line(
                        self.lines.last_mut().expect("non-empty lines"),
                        &text[start..i],
                    );
                }
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
                    i += 1;
                }
                self.push_break();
                start = i;
            } else {
                i += 1;
            }
        }
        if start < bytes.len() {
            push_atom_to_line(
                self.lines.last_mut().expect("non-empty lines"),
                &text[start..],
            );
        }
    }

    /// Appends verbatim inline content (`DisplayMath`, `InlineMath`,
    /// `InlineHtml`), keeping internal spaces and newlines intact and marking
    /// lines that start inside a multiline verbatim inline.
    pub(super) fn push_verbatim(
        &mut self,
        text: &str,
    ) {
        let has_newline = text.contains('\n');
        let at_line_start = self.lines.last().is_some_and(|line| line.tokens.is_empty());
        if has_newline
            && at_line_start
            && let Some(last) = self.lines.last_mut()
        {
            last.starts_verbatim = true;
        }
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                self.lines.push(WrapLine::new(true));
            }
            if !part.is_empty() {
                push_atom_to_line(self.lines.last_mut().expect("non-empty lines"), part);
            }
        }
    }

    /// Appends another [`InlineBuf`] onto `self`.
    pub(super) fn extend_from(
        &mut self,
        other: Self,
    ) {
        let mut iter = other.lines.into_iter();
        if let Some(first) = iter.next() {
            if self.lines.last().is_some_and(|l| l.tokens.is_empty()) && first.starts_verbatim {
                self.lines
                    .last_mut()
                    .expect("non-empty lines")
                    .starts_verbatim = true;
            }
            let cur = self.lines.last_mut().expect("non-empty lines");
            for tok in first.tokens {
                match tok {
                    WrapToken::Break => {
                        if !matches!(cur.tokens.last(), Some(WrapToken::Break)) {
                            cur.tokens.push(WrapToken::Break);
                        }
                    }
                    WrapToken::Atom(s) => push_atom_to_line(cur, &s),
                }
            }
        }
        self.lines.extend(iter);
    }

    /// Flattens the buffer into a single string with every wrap break rendered
    /// as a literal ASCII space `' '` (used for headings, table cells, and
    /// unbreakable link/image labels).
    pub(super) fn into_plain_string(self) -> String {
        self.to_plain_string()
    }

    /// Borrows `self` and renders it into a plain string with every wrap break
    /// rendered as a literal ASCII space `' '`.
    pub(super) fn to_plain_string(&self) -> String {
        let mut out = String::new();
        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            for tok in &line.tokens {
                match tok {
                    WrapToken::Break => out.push(' '),
                    WrapToken::Atom(s) => out.push_str(s),
                }
            }
        }
        out
    }

    /// Flattens each physical line into a single indivisible `Atom` (turning
    /// `Break` into `' '`) while preserving line boundaries and
    /// `starts_verbatim` flags. Used for link and image labels so paragraph
    /// wrapping never splits inside `[...]` while multiline verbatim HTML and
    /// math retain their verbatim protection.
    pub(super) fn into_unwrappable(mut self) -> Self {
        for line in &mut self.lines {
            let mut flat = String::new();
            for tok in line.tokens.drain(..) {
                match tok {
                    WrapToken::Break => flat.push(' '),
                    WrapToken::Atom(s) => flat.push_str(&s),
                }
            }
            if !flat.is_empty() {
                line.tokens.push(WrapToken::Atom(flat));
            }
        }
        self
    }

    /// Wraps each physical line in `self` using `first_line_width` for the
    /// very first output line and `rest_width` for continuation lines, matching
    /// `mdformat`'s `_wrap` (Python `textwrap.TextWrapper` with
    /// `break_long_words=False`, `break_on_hyphens=False`, `expand_tabs=False`,
    /// `replace_whitespace=False`).
    ///
    /// When `first_line_can_start_block` is true, guards against wrapping that
    /// would isolate a standalone complete inline HTML tag on line 0
    /// (CommonMark type 7 HTML block).
    pub(super) fn wrap_to_width(
        &self,
        first_line_width: usize,
        rest_width: usize,
        first_line_can_start_block: bool,
    ) -> (String, Vec<bool>) {
        let first_line_width = first_line_width.max(1);
        let rest_width = rest_width.max(1);
        let mut out_lines: Vec<String> = Vec::new();
        let mut out_verbatim: Vec<bool> = Vec::new();
        for (line_idx, line) in self.lines.iter().enumerate() {
            let line_first_width = if line_idx == 0 {
                first_line_width
            } else {
                rest_width
            };
            let wrapped = wrap_line_tokens(&line.tokens, line_first_width, rest_width);
            for (sub_idx, part) in wrapped.split('\n').enumerate() {
                out_lines.push(part.to_owned());
                out_verbatim.push(sub_idx == 0 && line.starts_verbatim);
            }
        }
        // Prevent wrapping from isolating a standalone complete inline HTML tag
        // (CommonMark type 7 HTML block, such as `<span>` alone on line 0) at
        // the start of a paragraph when another wrapped line follows it.
        if first_line_can_start_block
            && out_lines.len() >= 2
            && !out_verbatim[0]
            && md_syntax::block::starts_html_block(out_lines[0].trim_matches([' ', '\t']))
        {
            let second = out_lines.remove(1);
            let _ = out_verbatim.remove(1);
            out_lines[0].push(' ');
            out_lines[0].push_str(&second);
        }
        (out_lines.join("\n"), out_verbatim)
    }
}

fn push_atom_to_line(
    line: &mut WrapLine,
    part: &str,
) {
    if let Some(WrapToken::Atom(prev)) = line.tokens.last_mut() {
        prev.push_str(part);
    } else {
        line.tokens.push(WrapToken::Atom(part.to_owned()));
    }
}

/// Mirrors Python `textwrap.TextWrapper._wrap_chunks` with
/// `break_long_words=False`, `break_on_hyphens=False`, `drop_whitespace=True`.
fn wrap_line_tokens(
    tokens: &[WrapToken],
    first_width: usize,
    rest_width: usize,
) -> String {
    if tokens.is_empty() {
        return String::new();
    }

    let chunks: Vec<(&str, bool, usize)> = tokens
        .iter()
        .map(|tok| match tok {
            WrapToken::Break => (" ", true, 1),
            WrapToken::Atom(s) => (s.as_str(), false, s.chars().count()),
        })
        .collect();

    let mut lines: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < chunks.len() {
        let width = if lines.is_empty() {
            first_width
        } else {
            rest_width
        };
        let mut cur_line: Vec<(&str, bool, usize)> = Vec::new();
        let mut cur_len = 0usize;

        // Drop leading wrap break on continuation lines, keeping leading break
        // on the very first line (matches Python `TextWrapper`).
        if chunks[idx].1 && !lines.is_empty() {
            idx += 1;
            if idx >= chunks.len() {
                break;
            }
        }

        while idx < chunks.len() {
            let chunk = chunks[idx];
            if cur_len + chunk.2 <= width {
                cur_line.push(chunk);
                cur_len += chunk.2;
                idx += 1;
            } else {
                break;
            }
        }

        // Next chunk is too wide to fit on any line: place it alone if the
        // current line is empty.
        if idx < chunks.len() && chunks[idx].2 > width && cur_line.is_empty() {
            cur_line.push(chunks[idx]);
            idx += 1;
        }

        // Drop trailing wrap break on the line.
        if let Some(&(_, true, _)) = cur_line.last() {
            cur_line.pop();
        }

        if !cur_line.is_empty() {
            let mut line = String::new();
            for (slice, _, _) in cur_line {
                line.push_str(slice);
            }
            lines.push(line);
        }
    }

    lines.join("\n")
}
