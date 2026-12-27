use std::ops::Range;

/// Half-open byte range `[start, end)` inside a UTF-8 source string.
///
/// The invariant `start <= end` is checked on construction.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextRange {
    start: usize,
    end: usize,
}

impl TextRange {
    /// Creates a new byte range and checks that `start <= end`.
    #[track_caller]
    pub fn new(
        start: usize,
        end: usize,
    ) -> Self {
        assert!(
            start <= end,
            "TextRange start ({start}) must be <= end ({end})"
        );
        Self { start, end }
    }

    /// Creates an empty range at `offset`.
    pub const fn empty(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    /// Returns the inclusive start byte offset.
    pub const fn start(self) -> usize {
        self.start
    }

    /// Returns the exclusive end byte offset.
    pub const fn end(self) -> usize {
        self.end
    }

    /// Returns the byte length of this range.
    pub const fn len(self) -> usize {
        self.end - self.start
    }

    /// Returns true if the range contains zero bytes.
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// Converts this range to a standard library `Range<usize>`.
    pub const fn as_range(self) -> Range<usize> {
        self.start..self.end
    }

    /// Slices `source` with this range.
    pub fn slice(
        self,
        source: &str,
    ) -> &str {
        &source[self.start..self.end]
    }

    /// Returns true if `offset` lies inside `[start, end)`.
    pub const fn contains(
        self,
        offset: usize,
    ) -> bool {
        self.start <= offset && offset < self.end
    }

    /// Returns true if `offset` lies inside `[start, end]`.
    pub const fn contains_inclusive(
        self,
        offset: usize,
    ) -> bool {
        self.start <= offset && offset <= self.end
    }

    /// Returns true if this range shares at least one byte with `other`.
    pub const fn overlaps(
        self,
        other: Self,
    ) -> bool {
        !self.is_empty() && !other.is_empty() && self.start < other.end && other.start < self.end
    }

    /// Adds a non-negative base offset to both ends of this range.
    #[track_caller]
    pub fn offset_by(
        self,
        base: usize,
    ) -> Self {
        Self {
            start: self.start.checked_add(base).expect("TextRange overflow"),
            end: self.end.checked_add(base).expect("TextRange overflow"),
        }
    }

    /// Shifts both ends of this range by a signed byte delta.
    #[track_caller]
    pub fn shift(
        self,
        delta: isize,
    ) -> Self {
        Self {
            start: self
                .start
                .checked_add_signed(delta)
                .expect("TextRange shift underflow or overflow"),
            end: self
                .end
                .checked_add_signed(delta)
                .expect("TextRange shift underflow or overflow"),
        }
    }
}

impl From<Range<usize>> for TextRange {
    #[track_caller]
    fn from(range: Range<usize>) -> Self {
        Self::new(range.start, range.end)
    }
}

impl From<TextRange> for Range<usize> {
    fn from(range: TextRange) -> Self {
        range.start..range.end
    }
}

/// Describes a single replacement edit applied to a source document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextEdit {
    /// Byte range in the previous document that was replaced.
    pub old_range: TextRange,
    /// Byte length of the replacement text in the new document.
    pub new_len: usize,
}

impl TextEdit {
    /// Creates a new edit replacing `old_range` with `new_len` bytes.
    pub fn new(
        old_range: impl Into<TextRange>,
        new_len: usize,
    ) -> Self {
        Self {
            old_range: old_range.into(),
            new_len,
        }
    }

    /// Returns the byte range occupied by the replacement in the new document.
    pub fn new_range(self) -> TextRange {
        TextRange::new(
            self.old_range.start(),
            self.old_range.start() + self.new_len,
        )
    }

    /// Returns the signed change in document byte length (`new_len - old_len`).
    pub fn delta(self) -> isize {
        self.new_len as isize - self.old_range.len() as isize
    }
}

#[cfg(test)]
mod tests {
    use super::TextEdit;
    use super::TextRange;

    #[test]
    fn range_accessors_and_shifts_work() {
        let r = TextRange::new(4, 10);
        assert_eq!(r.start(), 4);
        assert_eq!(r.end(), 10);
        assert_eq!(r.len(), 6);
        assert!(!r.is_empty());
        assert!(r.contains(4));
        assert!(!r.contains(10));
        assert!(r.contains_inclusive(10));
        assert_eq!(r.offset_by(3), TextRange::new(7, 13));
        assert_eq!(r.shift(-2), TextRange::new(2, 8));
        assert_eq!(r.slice("0123456789ab"), "456789");

        // Empty ranges contain no bytes and never overlap anything.
        assert!(!TextRange::empty(2).overlaps(TextRange::new(1, 3)));
        assert!(!TextRange::new(1, 3).overlaps(TextRange::empty(2)));
        assert!(!TextRange::empty(2).overlaps(TextRange::empty(2)));
        assert!(!TextRange::new(1, 3).overlaps(TextRange::new(3, 5)));
        assert!(TextRange::new(1, 4).overlaps(TextRange::new(3, 5)));
    }

    #[test]
    #[should_panic(expected = "must be <= end")]
    fn inverted_range_panics() {
        let _ = TextRange::new(5, 4);
    }

    #[test]
    fn edit_computes_new_range_and_delta() {
        let edit = TextEdit::new(3..7, 10);
        assert_eq!(edit.new_range(), TextRange::new(3, 13));
        assert_eq!(edit.delta(), 6);

        let shrink = TextEdit::new(5..9, 1);
        assert_eq!(shrink.new_range(), TextRange::new(5, 6));
        assert_eq!(shrink.delta(), -3);
    }
}
