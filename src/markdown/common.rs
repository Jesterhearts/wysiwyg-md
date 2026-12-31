use std::borrow::Cow;

use crop::Rope;
use md_syntax::TextRange;
use md_syntax::TextSource;

/// Zero-copy [`TextSource`] adapter over a [`crop::Rope`].
pub(crate) struct RopeSource<'a>(pub(crate) &'a Rope);

impl TextSource for RopeSource<'_> {
    fn byte_len(&self) -> usize {
        self.0.byte_len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        (offset < self.0.byte_len()).then(|| self.0.byte(offset))
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        rope_slice_range(self.0, range)
    }
}

/// Owned zero-copy [`TextSource`] snapshot backed by [`crop::Rope`].
///
/// Cloning a `crop::Rope` is `O(1)` via structural sharing, so storing an
/// `OwnedRopeSource` inside [`md_syntax::DocumentTree`] keeps persistent
/// tree snapshots and undo/redo history `O(1)` without flattening the buffer.
pub(crate) struct OwnedRopeSource(pub(crate) Rope);

impl TextSource for OwnedRopeSource {
    fn byte_len(&self) -> usize {
        self.0.byte_len()
    }

    fn byte_at(
        &self,
        offset: usize,
    ) -> Option<u8> {
        (offset < self.0.byte_len()).then(|| self.0.byte(offset))
    }

    fn slice_range(
        &self,
        range: TextRange,
    ) -> Cow<'_, str> {
        rope_slice_range(&self.0, range)
    }
}

fn rope_slice_range(
    rope: &Rope,
    range: TextRange,
) -> Cow<'_, str> {
    let slice = rope.byte_slice(range.start()..range.end());
    let mut chunks = slice.chunks();
    let Some(first) = chunks.next() else {
        return Cow::Borrowed("");
    };
    if chunks.next().is_none() {
        return Cow::Borrowed(first);
    }
    Cow::Owned(slice.to_string())
}

pub(crate) const fn md_syntax_options() -> md_syntax::Options {
    md_syntax::Options {
        autolinks: false,
        ..md_syntax::Options::extended()
    }
}

pub(crate) const fn md_syntax_options_no_frontmatter() -> md_syntax::Options {
    md_syntax::Options {
        yaml_frontmatter: false,
        toml_frontmatter: false,
        ..md_syntax_options()
    }
}
