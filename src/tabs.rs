use std::borrow::Cow;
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
    pub document: Document,
    pub selection: Selection,
    pub last_match: Option<MatchReveal>,
    pub preferred_caret: Option<CaretHint>,
    pub revealed_inline_image: Option<usize>,
    pub stable_image_preview: Option<StableBlockPreview>,
    pub top: Anchor,
    pub newline: &'static str,
}

impl Tab {
    pub fn new(
        path: PathBuf,
        document: Document,
    ) -> Self {
        Self::with_path(Some(path), document)
    }

    pub fn from_stdin(document: Document) -> Self {
        Self::with_path(None, document)
    }

    fn with_path(
        path: Option<PathBuf>,
        document: Document,
    ) -> Self {
        let newline = if document.source().contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        Self {
            path,
            document,
            newline,
            selection: Selection::default(),
            last_match: None,
            preferred_caret: None,
            revealed_inline_image: None,
            stable_image_preview: None,
            top: Anchor::default(),
        }
    }

    pub fn label(&self) -> Cow<'_, str> {
        match &self.path {
            Some(path) => path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy(),
            None => Cow::Borrowed("[stdin]"),
        }
    }

    pub fn display_path(&self) -> Cow<'_, str> {
        match &self.path {
            Some(path) => Cow::Owned(path.display().to_string()),
            None => Cow::Borrowed("[stdin]"),
        }
    }

    pub fn active_match(&self) -> Option<&Range<usize>> {
        self.last_match
            .as_ref()
            .filter(|m| m.selection == self.selection.range())
            .map(|m| &m.exact)
    }

    fn jump(
        &mut self,
        offset: usize,
    ) {
        self.selection = Selection::at(self.document.snap_cursor(offset));
        self.last_match = None;
        self.preferred_caret = None;
        self.revealed_inline_image = None;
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
