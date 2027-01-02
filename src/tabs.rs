use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use percent_encoding::percent_decode_str;

use crate::cache::TabCache;
use crate::diff::TabDiff;
use crate::document::Document;
use crate::find::MatchReveal;
use crate::layout::Anchor;
use crate::layout::CaretHint;
use crate::layout::StableBlockPreview;
use crate::markdown;
use crate::markdown::Target;
use crate::selection::Selection;

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TabId(u64);

impl TabId {
    fn next() -> Self {
        Self(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

pub struct Tab {
    pub id: TabId,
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
    pub diff: TabDiff,
    pub cache: TabCache,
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
        let initial_revision = document.revision();
        Self {
            id: TabId::next(),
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
            diff: TabDiff::default(),
            cache: TabCache::new(initial_revision),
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

    /// Applies a sorted, disjoint slice of ascending
    /// [`crate::editing::EditDelta`]s to `details_open` and `revealed_details`
    /// in a single `O(D + M log D)` rebuild instead of rebuilding the map once
    /// per delta.
    pub fn adjust_details_after_deltas(
        &mut self,
        deltas: &[crate::editing::EditDelta],
    ) {
        if deltas.is_empty() || (self.details_open.is_empty() && self.revealed_details.is_none()) {
            return;
        }
        let sorted_disjoint = deltas
            .windows(2)
            .all(|w| w[0].start.saturating_add(w[0].removed_len) <= w[1].start);
        if !sorted_disjoint {
            for d in deltas.iter().rev() {
                self.adjust_details_after_edit(&(d.start..d.start + d.removed_len), d.inserted_len);
            }
            return;
        }

        let mut prefix_shifts = Vec::with_capacity(deltas.len() + 1);
        prefix_shifts.push(0isize);
        let mut shift = 0isize;
        for d in deltas {
            shift += d.inserted_len as isize - d.removed_len as isize;
            prefix_shifts.push(shift);
        }

        let shift_offset = |offset: usize| -> Option<usize> {
            let idx = deltas.partition_point(|d| d.start + d.removed_len <= offset);
            if let Some(d) = deltas.get(idx)
                && d.start <= offset
            {
                return None;
            }
            offset.checked_add_signed(prefix_shifts[idx])
        };

        let mut updated = HashMap::with_capacity(self.details_open.len());
        for (offset, open) in self.details_open.drain() {
            if let Some(new_offset) = shift_offset(offset) {
                updated.insert(new_offset, open);
            }
        }
        self.details_open = updated;
        self.revealed_details = self.revealed_details.and_then(shift_offset);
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

    pub fn jump(
        &mut self,
        offset: usize,
    ) {
        self.selection = Selection::at(self.document.snap_clamped_cursor(offset));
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
            let offset = markdown::anchor(self.document.tree(), fragment)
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
        let offset = markdown::footnote(current.document.tree(), &target)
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

#[cfg(test)]
mod tests {

    use super::Tab;
    use super::follow;
    use crate::document::Document;
    use crate::document::History;
    use crate::layout::test_layout as layout;
    use crate::layout::test_selected_layout as selected_layout;
    use crate::markdown::Target;
    use crate::selection::Selection;

    #[test]
    fn footnotes_jump_both_ways_and_leave_body_editable() {
        let text = "see [^note]\n\n[^note]: body";
        let page = layout(text, 0, 40, 10, false);
        let mut tabs = vec![Tab::new("notes.md".into(), Document::new(text.into()))];
        let mut active = 0;
        for (row, column, expected) in [(0, 5, 13), (2, 2, 4)] {
            let target = page
                .link(column, page.hit(column, row, 0, 10).unwrap())
                .unwrap();
            follow(&mut tabs, &mut active, target.clone(), false).unwrap();
            assert_eq!(tabs[0].selection.cursor, expected);
        }
        assert_eq!(page.link(9, page.hit(9, 2, 0, 10).unwrap()), None);
    }

    #[test]
    fn file_links_replace_or_add_tabs_and_preserve_unsaved_history() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.md");
        let second = dir.path().join("second file.md");
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&second, "intro\r\n# Next *step*\r\n").unwrap();
        let mut tabs = vec![Tab::new(first.clone(), Document::new("first".into()))];
        let mut active = 0;
        let link = Target::Url("second%20file.md#next-step".into());
        follow(&mut tabs, &mut active, link.clone(), false).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[active].path.as_deref(), Some(second.as_path()));
        assert_eq!(tabs[active].newline, "\r\n");
        assert_eq!(tabs[active].selection.cursor, 7);
        follow(
            &mut tabs,
            &mut active,
            Target::Url(format!("file://{}", first.display()).into()),
            true,
        )
        .unwrap();
        assert_eq!(active, 1);
        assert_eq!(tabs[active].path.as_deref(), Some(first.as_path()));
        tabs[active]
            .document
            .replace(Selection::at(0), 0..0, "edit ", None);
        follow(&mut tabs, &mut active, link, true).unwrap();
        assert_eq!(active, 0);
        assert_eq!(tabs.len(), 2);
        follow(
            &mut tabs,
            &mut active,
            Target::Url("first.md".into()),
            false,
        )
        .unwrap();
        assert_eq!(tabs[active].document.source(), "edit first");
        std::fs::write(dir.path().join("third.md"), "third").unwrap();
        follow(
            &mut tabs,
            &mut active,
            Target::Url("third.md".into()),
            false,
        )
        .unwrap();
        assert_eq!(active, 2);
        tabs[1].document.restore(History::Undo).unwrap();
        assert_eq!(tabs[1].document.source(), "first");
    }

    #[test]
    fn failed_navigation_keeps_the_original_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.md");
        std::fs::write(dir.path().join("binary"), [255]).unwrap();
        let mut tabs = vec![Tab::new(path.clone(), Document::new("# Title".into()))];
        let mut active = 0;
        for url in [
            "missing.md",
            "binary",
            ".",
            "file://remote/path",
            "javascript:test",
            "#missing",
        ] {
            assert!(follow(&mut tabs, &mut active, Target::Url(url.into()), false).is_err());
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[active].path.as_deref(), Some(path.as_path()));
            assert_eq!(tabs[active].document.source(), "# Title");
        }
    }

    #[test]
    fn stdin_tab_navigation_and_tab_bar_label() {
        use crate::render::TabBar;

        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("linked.md");
        std::fs::write(&linked, "linked body").unwrap();

        // Unedited [stdin] follows internal anchors and replaces on file link.
        let mut tabs = vec![Tab::from_stdin(Document::from_stdin(
            "# Top\n\n## Section\n".into(),
        ))];
        let mut active = 0;
        follow(
            &mut tabs,
            &mut active,
            Target::Url("#section".into()),
            false,
        )
        .unwrap();
        assert_eq!(tabs[0].selection.cursor, 7);

        // Absolute file link replaces unedited [stdin] tab.
        follow(
            &mut tabs,
            &mut active,
            Target::Url(format!("file://{}", linked.display()).into()),
            false,
        )
        .unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].path.as_deref(), Some(linked.as_path()));

        // Edited [stdin] opens a new tab instead of discarding edits.
        let mut tabs = vec![
            Tab::from_stdin(Document::from_stdin("from stdin".into())),
            Tab::new(dir.path().join("other.md"), Document::new("other".into())),
        ];
        tabs[0]
            .document
            .replace(Selection::at(0), 0..0, "edit ", None);
        let bar = TabBar::new(&tabs, 0, None, 30, 5);
        let page = selected_layout("edit from stdin", Selection::default(), 30, 3, false);
        let mut buf = crate::render::Screen::new(30, 5);
        crate::render::body(
            &mut buf,
            &page,
            0,
            3,
            &crate::render::Footer::Status("status"),
            &bar,
        );
        let row0: String = (0..30).map(|x| buf[(x, 0)].symbol().to_owned()).collect();
        assert!(row0.starts_with("*[stdin] "));
        assert!(row0.contains("other.md"));

        let mut active = 0;
        follow(
            &mut tabs,
            &mut active,
            Target::Url(format!("file://{}", linked.display()).into()),
            false,
        )
        .unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(active, 2);
        assert_eq!(tabs[0].path, None);
    }

    #[test]
    fn adjust_details_after_deltas_matches_sequential_reverse_updates() {
        use crate::editing::EditDelta;

        let deltas = vec![
            EditDelta {
                start: 5,
                removed_len: 0,
                inserted_len: 4,
            },
            EditDelta {
                start: 10,
                removed_len: 6,
                inserted_len: 2,
            },
            EditDelta {
                start: 20,
                removed_len: 3,
                inserted_len: 7,
            },
        ];

        for revealed in [None, Some(0), Some(5), Some(12), Some(16), Some(25)] {
            let mut batched = Tab::untitled(Document::untitled());
            let mut sequential = Tab::untitled(Document::untitled());
            for offset in [0, 4, 5, 9, 10, 12, 16, 19, 20, 22, 23, 30] {
                let open = offset % 2 == 0;
                batched.details_open.insert(offset, open);
                sequential.details_open.insert(offset, open);
            }
            batched.revealed_details = revealed;
            sequential.revealed_details = revealed;

            batched.adjust_details_after_deltas(&deltas);
            for d in deltas.iter().rev() {
                sequential
                    .adjust_details_after_edit(&(d.start..d.start + d.removed_len), d.inserted_len);
            }

            assert_eq!(batched.details_open, sequential.details_open);
            assert_eq!(batched.revealed_details, sequential.revealed_details);
        }
    }
}
