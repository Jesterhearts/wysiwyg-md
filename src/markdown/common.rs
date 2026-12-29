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
        let slice = self.0.byte_slice(range.start()..range.end());
        let mut chunks = slice.chunks();
        let Some(first) = chunks.next() else {
            return Cow::Borrowed("");
        };
        if chunks.next().is_none() {
            return Cow::Borrowed(first);
        }
        Cow::Owned(slice.to_string())
    }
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
