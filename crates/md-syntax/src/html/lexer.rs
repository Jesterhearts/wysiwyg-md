//! WHATWG HTML5 lexer adapter backed by [`html5gum`].
//!
//! Uses `html5gum` for spec-compliant tag names (including custom elements),
//! attributes, character references (including leading zeros, NUL/surrogate
//! replacement, and C1 Windows-1252 remapping), comments, declarations,
//! processing instructions, CDATA sections, and raw-text elements while
//! preserving exact byte offsets and cross-block Markdown suppression state.
//!
//! Deliberate scoping boundaries:
//! - HTML closing tags (`</a>`, `</details>`, `</script>`, etc.) must complete
//!   within a single HTML block or inline HTML span. Malformed closing tags
//!   split across a blank line (`</details\n\n    >`) are intentionally not
//!   reassembled, matching split opening tags (`<img\n\n    src=x>`). Normal
//!   multiline closing tags inside a single block (`</details\n  >`) remain
//!   supported.
//! - Cross-block raw-text closing matches the first HTML5 `</tag>` end tag
//!   (matching CommonMark Type 1 HTML blocks) rather than carrying WHATWG
//!   `<script>` escaped/double-escaped comment sub-states (`<!--<script>`)
//!   across blocks. Within a single HTML block, `html5gum` still handles full
//!   `<script>` escape states.
//! - Processing instructions (`<? ... ?>`) stay opaque through `?>` within a
//!   single HTML block or inline HTML span (which includes CommonMark Type 3
//!   HTML blocks across blank lines). Short `<?>` and unmatched `<?` without
//!   `?>` in the same block (such as `<pre>List<?> names;</pre>`) follow HTML5
//!   bogus-comment termination at `>`.

use std::ops::Range;

use html5gum::Emitter;
use html5gum::Error;
use html5gum::State;
use html5gum::Tokenizer;

/// Fixed set of HTML raw-text elements whose inner text suppresses Markdown and
/// HTML image/tag recognition until a matching closing tag appears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RawTextTag {
    Script,
    Style,
    Textarea,
    Title,
    Xmp,
    Iframe,
    Noembed,
    Noframes,
    Noscript,
    Plaintext,
}

impl RawTextTag {
    pub(super) fn from_lowercase_name(name: &[u8]) -> Option<Self> {
        match name {
            b"script" => Some(Self::Script),
            b"style" => Some(Self::Style),
            b"textarea" => Some(Self::Textarea),
            b"title" => Some(Self::Title),
            b"xmp" => Some(Self::Xmp),
            b"iframe" => Some(Self::Iframe),
            b"noembed" => Some(Self::Noembed),
            b"noframes" => Some(Self::Noframes),
            b"noscript" => Some(Self::Noscript),
            b"plaintext" => Some(Self::Plaintext),
            _ => None,
        }
    }

    pub(super) fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Script => b"script",
            Self::Style => b"style",
            Self::Textarea => b"textarea",
            Self::Title => b"title",
            Self::Xmp => b"xmp",
            Self::Iframe => b"iframe",
            Self::Noembed => b"noembed",
            Self::Noframes => b"noframes",
            Self::Noscript => b"noscript",
            Self::Plaintext => b"plaintext",
        }
    }

    fn html5_state(self) -> State {
        match self {
            Self::Textarea | Self::Title => State::RcData,
            Self::Script => State::ScriptData,
            Self::Plaintext => State::PlainText,
            Self::Style
            | Self::Iframe
            | Self::Xmp
            | Self::Noembed
            | Self::Noframes
            | Self::Noscript => State::RawText,
        }
    }
}

/// Trailing closing-delimiter progress inside an active HTML comment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CommentCloseState {
    #[default]
    Normal,
    Dash1,
    Dash2,
    Dash2Bang,
}

/// Kind of HTML construct suppressing Markdown/HTML parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SuppressKind {
    Comment,
    Other,
}

/// Mutually exclusive lexical state preserved across Markdown block boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LexMode {
    #[default]
    Normal,
    Comment {
        state: CommentCloseState,
    },
    Cdata {
        brackets: u8,
    },
    RawText {
        tag: RawTextTag,
    },
}

impl LexMode {
    pub(super) fn is_suppressed(self) -> bool {
        !matches!(self, Self::Normal)
    }

    pub(super) fn suppress_kind(self) -> SuppressKind {
        match self {
            Self::Comment { .. } => SuppressKind::Comment,
            Self::Normal | Self::Cdata { .. } | Self::RawText { .. } => SuppressKind::Other,
        }
    }

    /// Resets partial `--`, `--!`, or `]]` closing delimiter runs when moving
    /// across non-contiguous source slices.
    pub(super) fn break_delimiter_run(&mut self) {
        match self {
            Self::Comment { state } => *state = CommentCloseState::Normal,
            Self::Cdata { brackets } => *brackets = 0,
            Self::Normal | Self::RawText { .. } => {}
        }
    }

    /// Advances an active suppression mode across `bytes`. Returns
    /// `Some(consumed)` once suppression ends (transitioning back to
    /// [`LexMode::Normal`]), or `None` if suppression stays active through the
    /// end of `bytes`.
    pub(super) fn advance_suppression(
        &mut self,
        bytes: &[u8],
    ) -> Option<usize> {
        match self {
            Self::Normal => Some(0),
            Self::Comment { state } => {
                let consumed = advance_comment_close(bytes, state)?;
                *self = Self::Normal;
                Some(consumed)
            }
            Self::Cdata { brackets } => {
                let consumed = advance_cdata_close(bytes, brackets)?;
                *self = Self::Normal;
                Some(consumed)
            }
            Self::RawText { tag } => {
                let end = find_raw_text_close(bytes, *tag)?;
                *self = Self::Normal;
                Some(end)
            }
        }
    }
}

/// Parsed HTML attribute (ASCII-lowercased name, HTML5-decoded value when `=`
/// was present).
pub(super) struct TagAttr {
    pub(super) name: Vec<u8>,
    pub(super) value: Option<String>,
}

/// Token emitted by [`tokenize`].
pub(super) enum HtmlToken<'a> {
    Text {
        range: Range<usize>,
        decoded: &'a str,
    },
    OpenTag {
        range: Range<usize>,
        name: &'a [u8],
        attrs: &'a [TagAttr],
    },
    CloseTag {
        range: Range<usize>,
        name: &'a [u8],
    },
    /// Entered a comment, CDATA section, processing instruction, or raw-text
    /// element at byte `pos`.
    SuppressStart {
        pos: usize,
        kind: SuppressKind,
    },
    /// Exited a comment, CDATA section, processing instruction, or raw-text
    /// element at exclusive byte offset `pos`.
    SuppressEnd {
        pos: usize,
        kind: SuppressKind,
    },
}

enum EmitterSignal {
    Stop,
    SkipTo(usize),
}

/// Runs a single WHATWG HTML5 lexical pass over `html`, resuming `mode` if a
/// comment, CDATA section, or raw-text element is active and calling `emit` for
/// each text run, complete open/close tag, or suppression boundary. Stops early
/// if `emit` returns `false`.
pub(super) fn tokenize(
    html: &str,
    mode: &mut LexMode,
    mut emit: impl for<'t> FnMut(HtmlToken<'t>) -> bool,
) {
    let bytes = html.as_bytes();
    let start_offset = if mode.is_suppressed() {
        let kind = mode.suppress_kind();
        let Some(pos) = mode.advance_suppression(bytes) else {
            return;
        };
        if !emit(HtmlToken::SuppressEnd { pos, kind }) {
            return;
        }
        pos
    } else {
        0
    };

    let mut cursor = start_offset;
    let mut no_pi_close = false;
    while cursor < html.len() {
        let slice = &html[cursor..];
        let emitter = Html5Emitter {
            bytes: slice.as_bytes(),
            base: cursor,
            mode,
            no_pi_close: &mut no_pi_close,
            emit: &mut emit,
            stopped: false,
            pending_skip_to: None,
            position: 0,
            tag_start: 0,
            is_end_tag: false,
            tag_name: Vec::new(),
            last_start_tag: Vec::new(),
            active_raw: None,
            collect_attrs: false,
            seen_attrs: 0,
            attrs: Vec::new(),
            cur_attr_name: Vec::new(),
            cur_attr_value: None,
            text_buf: Vec::new(),
            text_start: 0,
            text_end: 0,
            is_real_comment: false,
            eof_in_comment: false,
            cdata_close_end: None,
            cdata_unclosed: false,
        };

        let mut tokenizer = Tokenizer::new_with_emitter(slice, emitter);
        match tokenizer.next() {
            Some(Ok(EmitterSignal::SkipTo(abs_pos))) => {
                debug_assert!(abs_pos > cursor);
                cursor = abs_pos;
            }
            Some(Ok(EmitterSignal::Stop) | Err(_)) | None => break,
        }
    }
}

struct Html5Emitter<'a, 'b, F> {
    bytes: &'a [u8],
    base: usize,
    mode: &'b mut LexMode,
    no_pi_close: &'b mut bool,
    emit: &'b mut F,
    stopped: bool,
    pending_skip_to: Option<usize>,
    position: usize,
    tag_start: usize,
    is_end_tag: bool,
    tag_name: Vec<u8>,
    last_start_tag: Vec<u8>,
    active_raw: Option<RawTextTag>,
    collect_attrs: bool,
    seen_attrs: u16,
    attrs: Vec<TagAttr>,
    cur_attr_name: Vec<u8>,
    cur_attr_value: Option<Vec<u8>>,
    text_buf: Vec<u8>,
    text_start: usize,
    text_end: usize,
    is_real_comment: bool,
    eof_in_comment: bool,
    cdata_close_end: Option<usize>,
    cdata_unclosed: bool,
}

impl<F> Html5Emitter<'_, '_, F>
where
    F: for<'t> FnMut(HtmlToken<'t>) -> bool,
{
    fn flush_cdata_if_ended(&mut self) {
        if let Some(end) = self.cdata_close_end
            && self.position >= end
        {
            self.cdata_close_end = None;
            if !self.stopped
                && !(self.emit)(HtmlToken::SuppressEnd {
                    pos: self.base + end,
                    kind: SuppressKind::Other,
                })
            {
                self.stopped = true;
            }
        }
    }

    fn in_suppressed_body(&self) -> bool {
        self.active_raw.is_some()
            || self.cdata_unclosed
            || self.cdata_close_end.is_some_and(|end| self.position <= end)
    }

    fn flush_text(&mut self) {
        if self.text_buf.is_empty() || self.stopped {
            self.text_buf.clear();
            return;
        }
        if self.text_start < self.text_end {
            let lossy = String::from_utf8_lossy(&self.text_buf);
            let normalized = crate::text::replace_nul(&lossy);
            let range = self.base + self.text_start..self.base + self.text_end;
            if !(self.emit)(HtmlToken::Text {
                range,
                decoded: &normalized,
            }) {
                self.stopped = true;
            }
        }
        self.text_buf.clear();
    }

    fn finish_attr(&mut self) {
        if !self.collect_attrs || self.cur_attr_name.is_empty() {
            self.cur_attr_name.clear();
            self.cur_attr_value = None;
            return;
        }
        // Per WHATWG HTML5, duplicate attributes on the same start tag are
        // discarded even when the first occurrence has no value or an empty
        // value. Track inspected attributes in an O(1) bitmask.
        let bit = attr_bit(&self.cur_attr_name);
        if bit == 0 || self.seen_attrs & bit != 0 {
            self.cur_attr_name.clear();
            self.cur_attr_value = None;
            return;
        }
        self.seen_attrs |= bit;
        let name = std::mem::take(&mut self.cur_attr_name);
        let value = self.cur_attr_value.take().map(|bytes| {
            let lossy = String::from_utf8_lossy(&bytes);
            crate::text::replace_nul(&lossy)
        });
        self.attrs.push(TagAttr { name, value });
    }
}

impl<F> Emitter for Html5Emitter<'_, '_, F>
where
    F: for<'t> FnMut(HtmlToken<'t>) -> bool,
{
    type Token = EmitterSignal;

    fn set_last_start_tag(
        &mut self,
        last_start_tag: Option<&[u8]>,
    ) {
        self.last_start_tag.clear();
        if let Some(tag) = last_start_tag {
            self.last_start_tag.extend_from_slice(tag);
        }
    }

    fn emit_eof(&mut self) {
        self.flush_cdata_if_ended();
        self.flush_text();
        if self.stopped {
            return;
        }
        if let Some(tag) = self.active_raw {
            *self.mode = LexMode::RawText { tag };
        } else if self.cdata_unclosed {
            let tail = self.bytes.get(self.tag_start + 9..).unwrap_or(&[]);
            *self.mode = LexMode::Cdata {
                brackets: trailing_byte_run(tail, b']'),
            };
        }
    }

    fn emit_error(
        &mut self,
        error: Error,
    ) {
        match error {
            Error::EofInComment => self.eof_in_comment = true,
            Error::EofInCdata => self.cdata_unclosed = true,
            _ => {}
        }
    }

    fn pop_token(&mut self) -> Option<Self::Token> {
        if self.stopped {
            Some(EmitterSignal::Stop)
        } else {
            self.pending_skip_to.take().map(EmitterSignal::SkipTo)
        }
    }

    fn init_string(&mut self) {
        self.flush_cdata_if_ended();
        if self.text_buf.is_empty() && !self.in_suppressed_body() {
            self.text_start = self.position;
        }
    }

    fn emit_string(
        &mut self,
        c: &[u8],
    ) {
        self.flush_cdata_if_ended();
        if self.in_suppressed_body() || self.stopped {
            return;
        }
        self.text_end = self.position;
        self.text_buf.extend_from_slice(c);
    }

    fn start_open_tag(&mut self) {
        self.flush_cdata_if_ended();
        self.tag_start = self.position.saturating_sub(1);
    }

    fn init_start_tag(&mut self) {
        self.is_end_tag = false;
        self.tag_name.clear();
        self.attrs.clear();
        self.cur_attr_name.clear();
        self.cur_attr_value = None;
        self.collect_attrs = false;
        self.seen_attrs = 0;
    }

    fn init_end_tag(&mut self) {
        self.is_end_tag = true;
        self.tag_name.clear();
        self.collect_attrs = false;
    }

    fn init_comment(&mut self) {
        self.flush_text();
        self.is_real_comment = self.bytes[self.tag_start..].starts_with(b"<!--");
        self.eof_in_comment = false;
    }

    fn emit_current_tag(&mut self) -> Option<State> {
        self.finish_attr();
        self.flush_text();
        if self.stopped {
            return None;
        }
        if self.is_end_tag {
            if let Some(raw) = self.active_raw
                && self.tag_name == raw.as_bytes()
            {
                self.active_raw = None;
                self.last_start_tag.clear();
                if !(self.emit)(HtmlToken::SuppressEnd {
                    pos: self.base + self.position,
                    kind: SuppressKind::Other,
                }) {
                    self.stopped = true;
                }
                return None;
            }
            self.last_start_tag.clear();
            if !(self.emit)(HtmlToken::CloseTag {
                range: self.base + self.tag_start..self.base + self.position,
                name: &self.tag_name,
            }) {
                self.stopped = true;
            }
            return None;
        }

        // HTML ignores a trailing `/` on non-void raw-text elements (for
        // example `<script/>`), so always enter raw-text mode.
        if let Some(raw_tag) = RawTextTag::from_lowercase_name(&self.tag_name) {
            self.last_start_tag.clear();
            self.last_start_tag.extend_from_slice(raw_tag.as_bytes());
            self.active_raw = Some(raw_tag);
            if !(self.emit)(HtmlToken::SuppressStart {
                pos: self.base + self.tag_start,
                kind: SuppressKind::Other,
            }) {
                self.stopped = true;
                return None;
            }
            return Some(raw_tag.html5_state());
        }

        self.last_start_tag.clear();
        self.last_start_tag.extend_from_slice(&self.tag_name);
        if !(self.emit)(HtmlToken::OpenTag {
            range: self.base + self.tag_start..self.base + self.position,
            name: &self.tag_name,
            attrs: &self.attrs,
        }) {
            self.stopped = true;
        }
        None
    }

    fn emit_current_comment(&mut self) {
        if !self.is_real_comment || self.stopped {
            return;
        }
        if !(self.emit)(HtmlToken::SuppressStart {
            pos: self.base + self.tag_start,
            kind: SuppressKind::Comment,
        }) {
            self.stopped = true;
            return;
        }
        if self.eof_in_comment {
            let tail = self.bytes.get(self.tag_start + 4..).unwrap_or(&[]);
            *self.mode = LexMode::Comment {
                state: trailing_comment_state(tail),
            };
        } else if !(self.emit)(HtmlToken::SuppressEnd {
            pos: self.base + self.position,
            kind: SuppressKind::Comment,
        }) {
            self.stopped = true;
        }
    }

    fn emit_current_doctype(&mut self) {}

    fn emit_current_processing_instruction(&mut self) {}

    fn set_self_closing(&mut self) {}

    fn set_force_quirks(&mut self) {}

    fn push_tag_name(
        &mut self,
        s: &[u8],
    ) {
        self.tag_name.extend_from_slice(s);
    }

    fn push_comment(
        &mut self,
        _s: &[u8],
    ) {
    }

    fn push_doctype_name(
        &mut self,
        _s: &[u8],
    ) {
    }

    fn init_doctype(&mut self) {
        self.flush_text();
    }

    fn init_processing_instruction(&mut self) {
        self.flush_text();
        let rest = self.bytes.get(self.position..).unwrap_or(&[]);
        if rest.starts_with(b">") {
            // Short `<?>` (for example Java generics) terminates immediately at
            // `>` rather than searching forward for a later `?>`.
            return;
        }
        // Keep CommonMark/XML processing instructions (`<? ... ?>`) opaque
        // through `?>` within a single HTML block or inline HTML span (which
        // includes CommonMark Type 3 HTML blocks spanning blank lines). If no
        // `?>` exists in this slice, fall back to HTML5 bogus-comment
        // termination at `>`.
        if !*self.no_pi_close {
            if let Some(rel) = find_bytes(rest, b"?>") {
                let end = self.base + self.position + rel + 2;
                if !self.stopped
                    && (!(self.emit)(HtmlToken::SuppressStart {
                        pos: self.base + self.tag_start,
                        kind: SuppressKind::Other,
                    }) || !(self.emit)(HtmlToken::SuppressEnd {
                        pos: end,
                        kind: SuppressKind::Other,
                    }))
                {
                    self.stopped = true;
                    return;
                }
                self.pending_skip_to = Some(end);
                return;
            }
            *self.no_pi_close = true;
        }
    }

    fn init_attribute(&mut self) {
        if self.is_end_tag {
            return;
        }
        self.finish_attr();
        if !self.collect_attrs && tag_needs_attrs(&self.tag_name) {
            self.collect_attrs = true;
        }
    }

    fn init_attribute_value(&mut self) {
        if self.collect_attrs {
            self.cur_attr_value = Some(Vec::new());
        }
    }

    fn push_attribute_name(
        &mut self,
        s: &[u8],
    ) {
        if self.collect_attrs {
            self.cur_attr_name.extend_from_slice(s);
        }
    }

    fn push_attribute_value(
        &mut self,
        s: &[u8],
    ) {
        if self.collect_attrs
            && let Some(val) = &mut self.cur_attr_value
        {
            val.extend_from_slice(s);
        }
    }

    fn set_doctype_public_identifier(
        &mut self,
        _value: &[u8],
    ) {
    }

    fn set_doctype_system_identifier(
        &mut self,
        _value: &[u8],
    ) {
    }

    fn push_doctype_public_identifier(
        &mut self,
        _s: &[u8],
    ) {
    }

    fn push_doctype_system_identifier(
        &mut self,
        _s: &[u8],
    ) {
    }

    fn push_processing_instruction_target(
        &mut self,
        _value: &[u8],
    ) {
    }

    fn push_processing_instruction_data(
        &mut self,
        _value: &[u8],
    ) {
    }

    fn current_is_appropriate_end_tag_token(&mut self) -> bool {
        self.is_end_tag && !self.last_start_tag.is_empty() && self.tag_name == self.last_start_tag
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&mut self) -> bool {
        self.flush_text();
        if !self.stopped
            && !(self.emit)(HtmlToken::SuppressStart {
                pos: self.base + self.tag_start,
                kind: SuppressKind::Other,
            })
        {
            self.stopped = true;
            return true;
        }
        if let Some(rel) = find_bytes(&self.bytes[self.position..], b"]]>") {
            self.cdata_close_end = Some(self.position + rel + 3);
        } else {
            self.cdata_unclosed = true;
        }
        true
    }

    #[inline]
    fn move_position(
        &mut self,
        offset: isize,
    ) {
        self.position = self.position.saturating_add_signed(offset);
    }
}

fn tag_needs_attrs(name: &[u8]) -> bool {
    matches!(name, b"a" | b"img" | b"details")
        || super::HtmlContainerKind::from_lowercase_name(name).is_some()
        || super::InlineTagName::from_lowercase_name(name).is_some()
        || super::heading_level_from_lowercase_name(name).is_some()
}

fn attr_bit(name: &[u8]) -> u16 {
    match name {
        b"href" => 1 << 0,
        b"src" => 1 << 1,
        b"alt" => 1 << 2,
        b"width" => 1 << 3,
        b"height" => 1 << 4,
        b"open" => 1 << 5,
        b"id" => 1 << 6,
        b"align" => 1 << 7,
        b"color" => 1 << 8,
        b"bgcolor" => 1 << 9,
        _ => 0,
    }
}

fn advance_comment_close(
    bytes: &[u8],
    state: &mut CommentCloseState,
) -> Option<usize> {
    for (idx, &b) in bytes.iter().enumerate() {
        match (*state, b) {
            (CommentCloseState::Normal, b'-') => *state = CommentCloseState::Dash1,
            (CommentCloseState::Dash1, b'-') => *state = CommentCloseState::Dash2,
            (CommentCloseState::Dash1, _) => *state = CommentCloseState::Normal,
            (CommentCloseState::Dash2, b'>') | (CommentCloseState::Dash2Bang, b'>') => {
                *state = CommentCloseState::Normal;
                return Some(idx + 1);
            }
            (CommentCloseState::Dash2, b'-') => {}
            (CommentCloseState::Dash2, b'!') => *state = CommentCloseState::Dash2Bang,
            (CommentCloseState::Dash2, _) => *state = CommentCloseState::Normal,
            (CommentCloseState::Dash2Bang, b'-') => *state = CommentCloseState::Dash1,
            (CommentCloseState::Dash2Bang, _) => *state = CommentCloseState::Normal,
            (CommentCloseState::Normal, _) => {}
        }
    }
    None
}

fn trailing_comment_state(tail: &[u8]) -> CommentCloseState {
    if tail.ends_with(b"--!") {
        CommentCloseState::Dash2Bang
    } else if tail.ends_with(b"--") {
        CommentCloseState::Dash2
    } else if tail.ends_with(b"-") {
        CommentCloseState::Dash1
    } else {
        CommentCloseState::Normal
    }
}

fn advance_cdata_close(
    bytes: &[u8],
    brackets: &mut u8,
) -> Option<usize> {
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b']' {
            *brackets = (*brackets).saturating_add(1).min(2);
        } else if b == b'>' && *brackets >= 2 {
            *brackets = 0;
            return Some(idx + 1);
        } else {
            *brackets = 0;
        }
    }
    None
}

fn trailing_byte_run(
    bytes: &[u8],
    needle: u8,
) -> u8 {
    let mut count = 0u8;
    for &b in bytes.iter().rev() {
        if b == needle {
            count = count.saturating_add(1).min(2);
            if count == 2 {
                break;
            }
        } else {
            break;
        }
    }
    count
}

fn find_bytes(
    haystack: &[u8],
    needle: &[u8],
) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Locates the exclusive end offset of the first HTML5 closing tag for `tag`
/// (`</tag>` or `</tag ...>`) in `bytes`, without cross-block `<script>`
/// escape sub-states.
fn find_raw_text_close(
    bytes: &[u8],
    tag: RawTextTag,
) -> Option<usize> {
    if tag == RawTextTag::Plaintext {
        return None;
    }
    let target = tag.as_bytes();
    let mut i = 0;
    while i + 2 + target.len() < bytes.len() {
        let rel = find_bytes(&bytes[i..], b"</")?;
        let name_start = i + rel + 2;
        let name_end = name_start + target.len();
        if name_end >= bytes.len() {
            return None;
        }
        if bytes[name_start..name_end].eq_ignore_ascii_case(target) {
            match bytes[name_end] {
                b'>' => return Some(name_end + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' | b'/' => {
                    return skip_end_tag_tail(bytes, name_end);
                }
                _ => {}
            }
        }
        i = name_start;
    }
    None
}

fn skip_end_tag_tail(
    bytes: &[u8],
    start: usize,
) -> Option<usize> {
    enum TailState {
        BeforeName,
        Name,
        AfterName,
        BeforeValue,
        UnquotedValue,
        DoubleQuoted,
        SingleQuoted,
    }

    let mut state = TailState::BeforeName;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match state {
            TailState::BeforeName => match b {
                b'>' => return Some(i + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' | b'/' => {}
                _ => state = TailState::Name,
            },
            TailState::Name => match b {
                b'>' => return Some(i + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' => state = TailState::AfterName,
                b'/' => state = TailState::BeforeName,
                b'=' => state = TailState::BeforeValue,
                _ => {}
            },
            TailState::AfterName => match b {
                b'>' => return Some(i + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' => {}
                b'/' => state = TailState::BeforeName,
                b'=' => state = TailState::BeforeValue,
                _ => state = TailState::Name,
            },
            TailState::BeforeValue => match b {
                b'>' => return Some(i + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' => {}
                b'"' => state = TailState::DoubleQuoted,
                b'\'' => state = TailState::SingleQuoted,
                _ => state = TailState::UnquotedValue,
            },
            TailState::UnquotedValue => match b {
                b'>' => return Some(i + 1),
                b'\t' | b'\n' | b'\r' | b'\x0C' | b' ' => state = TailState::BeforeName,
                _ => {}
            },
            TailState::DoubleQuoted => {
                if b == b'"' {
                    state = TailState::BeforeName;
                }
            }
            TailState::SingleQuoted => {
                if b == b'\'' {
                    state = TailState::BeforeName;
                }
            }
        }
        i += 1;
    }
    None
}
