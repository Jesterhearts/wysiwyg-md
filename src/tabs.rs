use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use percent_encoding::percent_decode_str;

use crate::Document;
use crate::Selection;
use crate::find::MatchReveal;
use crate::layout::Anchor;
use crate::layout::CaretHint;
use crate::layout::StableBlockPreview;
use crate::markdown;
use crate::markdown::Target;

pub struct Tab {
    pub path: Option<PathBuf>,
    unnamed_label: &'static str,
    pub document: Document,
    pub selection: Selection,
    pub last_match: Option<MatchReveal>,
    pub preferred_caret: Option<CaretHint>,
    pub revealed_inline_image: Option<usize>,
    pub stable_image_preview: Option<StableBlockPreview>,
    pub details_open: HashMap<usize, bool>,
    pub revealed_details: Option<usize>,
    pub top: Anchor,
    pub newline: &'static str,
}

impl Tab {
    pub fn new(
        path: PathBuf,
        document: Document,
    ) -> Self {
        Self::with_path(Some(path), "[stdin]", document)
    }

    pub fn from_stdin(document: Document) -> Self {
        Self::with_path(None, "[stdin]", document)
    }

    pub fn untitled(document: Document) -> Self {
        Self::with_path(None, "untitled.md", document)
    }

    pub fn is_empty_untitled(&self) -> bool {
        self.path.is_none()
            && self.unnamed_label == "untitled.md"
            && self.document.text.is_empty()
            && !self.document.dirty()
    }

    fn with_path(
        path: Option<PathBuf>,
        unnamed_label: &'static str,
        document: Document,
    ) -> Self {
        let newline = if document.source().contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        Self {
            path,
            unnamed_label,
            document,
            newline,
            selection: Selection::default(),
            last_match: None,
            preferred_caret: None,
            revealed_inline_image: None,
            stable_image_preview: None,
            details_open: HashMap::new(),
            revealed_details: None,
            top: Anchor::default(),
        }
    }

    pub fn label(&self) -> Cow<'_, str> {
        match &self.path {
            Some(path) => path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy(),
            None => Cow::Borrowed(self.unnamed_label),
        }
    }

    pub fn display_path(&self) -> Cow<'_, str> {
        match &self.path {
            Some(path) => Cow::Owned(path.display().to_string()),
            None => Cow::Borrowed(self.unnamed_label),
        }
    }

    pub fn active_match(&self) -> Option<&Range<usize>> {
        self.last_match
            .as_ref()
            .filter(|m| m.selection == self.selection.range())
            .map(|m| &m.exact)
    }

    pub fn adjust_details_after_edit(
        &mut self,
        range: &Range<usize>,
        inserted_len: usize,
    ) {
        if self.details_open.is_empty() && self.revealed_details.is_none() {
            return;
        }
        let mut updated = HashMap::with_capacity(self.details_open.len());
        for (offset, open) in self.details_open.drain() {
            if range.end <= offset {
                updated.insert(offset - range.len() + inserted_len, open);
            } else if offset < range.start {
                updated.insert(offset, open);
            }
        }
        self.details_open = updated;
        if let Some(rev) = self.revealed_details {
            self.revealed_details = if range.end <= rev {
                Some(rev - range.len() + inserted_len)
            } else if rev < range.start {
                Some(rev)
            } else {
                None
            };
        }
    }

    pub fn expand_details_for(
        &mut self,
        blocks: &[markdown::DetailsBlock],
        range: &Range<usize>,
    ) {
        for block in blocks {
            if block.range.start < range.end
                && range.start < block.range.end
                && !markdown::is_details_open(&self.details_open, block)
            {
                self.details_open.insert(block.open_tag.start, true);
            }
        }
    }

    fn jump(
        &mut self,
        offset: usize,
    ) {
        self.selection = Selection::at(self.document.snap_cursor(offset));
        self.last_match = None;
        self.preferred_caret = None;
        self.revealed_inline_image = None;
        self.revealed_details = None;
        self.stable_image_preview = None;
    }

    fn anchor(
        &mut self,
        fragment: Option<&str>,
    ) -> io::Result<()> {
        if let Some(fragment) = fragment {
            let offset = markdown::anchor(self.document.source(), fragment)
                .ok_or_else(|| io::Error::other(format!("Heading not found: #{fragment}")))?;
            self.jump(offset);
        }
        Ok(())
    }
}

fn decode(value: &str) -> io::Result<String> {
    percent_decode_str(value)
        .decode_utf8()
        .map(|s| s.into_owned())
        .map_err(io::Error::other)
}

fn local_path(url: &str) -> io::Result<&str> {
    let Some((scheme, rest)) = url.split_once(':') else {
        return Ok(url);
    };
    if scheme.contains('/') || Path::new(url).is_absolute() {
        return Ok(url);
    }
    if !scheme.eq_ignore_ascii_case("file") {
        return Err(io::Error::other(format!(
            "Unsupported link scheme: {scheme}"
        )));
    }
    if let Some(authority) = rest.strip_prefix("//") {
        let path = authority.strip_prefix("localhost").unwrap_or(authority);
        if path.starts_with('/') {
            return Ok(path);
        }
        return Err(io::Error::other("Expected a local file URL"));
    }
    Ok(rest)
}

pub fn follow(
    tabs: &mut Vec<Tab>,
    active: &mut usize,
    target: Target,
    new_tab: bool,
) -> io::Result<()> {
    let current = &mut tabs[*active];
    let Target::Url(url) = target else {
        let offset = markdown::footnote(current.document.source(), &target)
            .ok_or_else(|| io::Error::other("No matching footnote"))?;
        current.jump(offset);
        return Ok(());
    };
    if let Some((scheme, _)) = url.split_once(':')
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto"
        )
    {
        return open::that_detached(&*url);
    }
    let (file, fragment) = match url.split_once('#') {
        Some((file, fragment)) => (file, Some(decode(fragment)?)),
        None => (url.as_ref(), None),
    };
    if file.is_empty() {
        return current.anchor(fragment.as_deref());
    }
    let file = decode(local_path(file)?)?;
    let path = match current.path.as_deref().and_then(Path::parent) {
        Some(parent) => parent.join(file),
        None => PathBuf::from(file),
    };
    let canonical = path.canonicalize()?;
    // Keep a single edit history for each file, even through symlinks.
    if let Some(index) = tabs.iter().position(|tab| {
        tab.path
            .as_deref()
            .and_then(|p| p.canonicalize().ok())
            .as_ref()
            == Some(&canonical)
    }) {
        tabs[index].anchor(fragment.as_deref())?;
        *active = index;
        return Ok(());
    }
    if !fs::metadata(&path)?.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    let source = fs::read_to_string(&path)?;
    let mut tab = Tab::new(path, Document::new(source));
    tab.anchor(fragment.as_deref())?;
    if new_tab || tabs[*active].document.dirty() {
        tabs.push(tab);
        *active = tabs.len() - 1;
    } else {
        tabs[*active] = tab;
    }
    Ok(())
}
