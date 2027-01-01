//! Abstract UTF-8 text source for incremental and windowed parsing.
//!
//! Implementing [`TextSource`] on a rope or gap buffer lets
//! [`crate::DocumentTree`] slice only the dirty or visible byte ranges
//! without flattening the entire document into a single contiguous `String`.

use std::borrow::Cow;
use std::sync::Arc;

use crate::span::TextRange;

/// Read-only view over a UTF-8 Markdown source document.
pub trait TextSource {
    /// Total length of the source document in UTF-8 bytes.
    fn byte_len(&self) -> usize;

    /// Returns true if the source document contains zero bytes.
    fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    /// Returns the raw UTF-8 byte at `offset`, or `None` if `offset >=
    /// self.byte_len()`.
    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8>;

    /// Returns the UTF-8 text covering `range`.
    ///
    /// Callers guarantee `range.end() <= self.byte_len()` and that both
    /// endpoints lie on UTF-8 character boundaries.
    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str>;
}

impl TextSource for str {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        self.as_bytes().get(offset).copied()
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        Cow::Borrowed(range.slice(self))
    }
}

impl TextSource for String {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        self.as_bytes().get(offset).copied()
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        Cow::Borrowed(range.slice(self))
    }
}

impl<T: TextSource + ?Sized> TextSource for Arc<T> {
    fn byte_len(&self) -> usize {
        (**self).byte_len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        (**self).byte_at(offset)
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        (**self).slice_range(range)
    }
}

impl TextSource for Box<str> {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        self.as_bytes().get(offset).copied()
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        Cow::Borrowed(range.slice(self))
    }
}

impl TextSource for Cow<'_, str> {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        self.as_bytes().get(offset).copied()
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        Cow::Borrowed(range.slice(self))
    }
}

impl<T: TextSource + ?Sized> TextSource for &T {
    fn byte_len(&self) -> usize {
        (**self).byte_len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        (**self).byte_at(offset)
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        (**self).slice_range(range)
    }
}

fn floor_char_boundary(
    source: &dyn TextSource,
    mut pos: usize,
) -> usize {
    while pos > 0 && source.byte_at(pos).is_some_and(|b| b & 0xC0 == 0x80) {
        pos -= 1;
    }
    pos
}

fn ceil_char_boundary(
    source: &dyn TextSource,
    mut pos: usize,
) -> usize {
    let len = source.byte_len();
    while pos < len && source.byte_at(pos).is_some_and(|b| b & 0xC0 == 0x80) {
        pos += 1;
    }
    pos
}

/// Returns true if `offset` lies on a Unicode extended grapheme cluster
/// boundary in `source` (UAX #29).
pub fn is_grapheme_boundary(
    source: &dyn TextSource,
    offset: usize,
) -> bool {
    let len = source.byte_len();
    if offset > len {
        return false;
    }
    if offset == 0 || offset == len {
        return true;
    }
    let Some(prev) = source.byte_at(offset - 1) else {
        return true;
    };
    let Some(next) = source.byte_at(offset) else {
        return true;
    };
    if prev.is_ascii() && next.is_ascii() {
        return !(prev == b'\r' && next == b'\n');
    }
    const CHUNK: usize = 64;
    let chunk_start = floor_char_boundary(source, offset.saturating_sub(CHUNK));
    let chunk_end = ceil_char_boundary(source, (offset + CHUNK).min(len));
    let chunk = source.slice_range(TextRange::new(chunk_start, chunk_end));
    let mut cursor = unicode_segmentation::GraphemeCursor::new(offset, len, true);
    loop {
        match cursor.is_boundary(&chunk, chunk_start) {
            Ok(is_boundary) => return is_boundary,
            Err(unicode_segmentation::GraphemeIncomplete::PreContext(needed)) => {
                if needed == 0 {
                    return false;
                }
                let prev_start = floor_char_boundary(source, needed.saturating_sub(CHUNK));
                let prev_chunk = source.slice_range(TextRange::new(prev_start, needed));
                cursor.provide_context(&prev_chunk, prev_start);
            }
            Err(_) => return false,
        }
    }
}

/// Returns true if both endpoints of `range` lie on Unicode extended grapheme
/// cluster boundaries in `source`.
pub fn is_grapheme_bounded(
    source: &dyn TextSource,
    range: TextRange,
) -> bool {
    is_grapheme_boundary(source, range.start()) && is_grapheme_boundary(source, range.end())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::Arc;

    use super::TextSource;
    use super::is_grapheme_boundary;
    use super::is_grapheme_bounded;
    use crate::span::TextRange;

    #[test]
    fn text_source_impls_slice_ranges() {
        let s = "hello world";
        let owned = s.to_owned();
        let arc: Arc<str> = Arc::from(s);
        let boxed: Box<str> = s.into();
        let cow: Cow<'_, str> = Cow::Borrowed(s);
        let range = TextRange::new(6, 11);

        assert_eq!(s.byte_len(), 11);
        assert!(!s.is_empty());
        assert_eq!(s.byte_at(0), Some(b'h'));
        assert_eq!(owned.byte_at(6), Some(b'w'));
        assert_eq!(arc.byte_at(10), Some(b'd'));
        assert_eq!(boxed.byte_at(11), None);
        assert_eq!(cow.byte_at(5), Some(b' '));
        assert_eq!(s.slice_range(range), "world");
        assert_eq!(owned.slice_range(range), "world");
        assert_eq!(arc.slice_range(range), "world");
        assert_eq!(boxed.slice_range(range), "world");
        assert_eq!(cow.slice_range(range), "world");
        let empty = String::new();
        assert!(TextSource::is_empty(&empty));
    }

    #[test]
    fn grapheme_boundary_checks_bounds_and_clusters() {
        assert!(is_grapheme_boundary(&"abc", 0));
        assert!(is_grapheme_boundary(&"abc", 3));
        assert!(!is_grapheme_boundary(&"abc", 4));
        assert!(!is_grapheme_bounded(&"abc", TextRange::new(0, 4)));
        assert!(is_grapheme_bounded(&"abc", TextRange::new(0, 3)));

        assert!(!is_grapheme_boundary(&"\r\n", 1));
        assert!(!is_grapheme_boundary(&"é", 1));
        assert!(is_grapheme_boundary(&"é", 2));
        assert!(!is_grapheme_boundary(&"é", 3));

        let combining = "a\u{0301}b";
        assert!(is_grapheme_boundary(&combining, 0));
        assert!(!is_grapheme_boundary(&combining, 1));
        assert!(is_grapheme_boundary(&combining, 3));
        assert!(is_grapheme_boundary(&combining, 4));
        assert!(!is_grapheme_boundary(&combining, 5));
    }
}
