//! Abstract UTF-8 text source for incremental and windowed parsing.
//!
//! Implementing [`TextSource`] on a rope or gap buffer lets
//! [`crate::IncrementalParser`] slice only the dirty or visible byte ranges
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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::Arc;

    use super::TextSource;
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
}
