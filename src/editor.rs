use std::fs;
use std::io;
use std::num::NonZeroU16;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use crate::cache;
use crate::cli::startup_path_key;
use crate::clipboard;
use crate::config;
use crate::context_menu;
use crate::diff;
use crate::document::Document;
use crate::document::History;
use crate::document::SaveOutcome;
use crate::editing;
use crate::find;
use crate::help;
use crate::images;
use crate::layout;
use crate::markdown;
use crate::merge;
use crate::navigation::NavigationHistory;
use crate::palette;
use crate::render;
use crate::save_as;
use crate::scrollbar;
use crate::selection::Clicks;
use crate::selection::DragScroll;
use crate::selection::Selection;
use crate::sidebar;
use crate::spell;
use crate::style::Size;
use crate::tabs;
use crate::tabs::Tab;
use crate::terminal::Capture;
use crate::terminal::EventSource;
#[cfg(test)]
use crate::terminal::FnEventSource;
use crate::terminal::LoopEvent;
use crate::terminal::PopupHover;
use crate::terminal::TerminalCapabilities;
use crate::terminal::TerminalInput;
use crate::terminal::TerminalTheme;
use crate::terminal::event::Event;
use crate::terminal::event::WindowPixels;
use crate::terminal::mark_title_modified;
use crate::terminal::poll_next_event_from;
use crate::terminal::sync_mouse_motion;
use crate::terminal::sync_window_title;
use crate::terminal::terminal_geometry;
use crate::terminal::window_pixels;
use crate::theme;

mod cache_ops;
mod dispatch;
mod drag;
mod find_ops;
mod image_sync;
mod nav_ops;
mod status;

#[cfg(test)]
pub use dispatch::Action;
pub use dispatch::is_selection_event;
#[cfg(test)]
pub use dispatch::key_action;
pub use find_ops::active_highlights;
#[cfg(test)]
pub use find_ops::apply_find;
pub(crate) use image_sync::contains_blank_line;
pub(crate) use image_sync::sync_tab_image_state;
pub(crate) use image_sync::update_stable_preview;
pub(crate) use status::ConfirmAction;
pub(crate) use status::Conflict;
pub(crate) use status::ConflictKind;
#[cfg(test)]
pub(crate) use status::STATUS_MESSAGE_TIMEOUT;
pub(crate) use status::StatusOverride;

pub struct Editor {
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub first_visible: Option<usize>,
    pub clicks: Clicks,
    pub drag_scroll: DragScroll,
    pub follow: bool,
    pub scrolled: bool,
    pub(crate) status: StatusOverride,
    pub find: find::Find,
    pub save_as: save_as::SavePrompt,
    pub help: help::HelpPane,
    pub merge: Option<merge::MergeEditor>,
    pub palette: palette::CommandPalette,
    pub recovery: cache::RecoveryDialog,
    pub(crate) absorb_left_release: bool,
    pub spell: spell::SpellChecker,
    pub context_menu: context_menu::ContextMenu,
    pub history: NavigationHistory,
    pub syntax: markdown::SyntaxCache,
    pub images: images::ImageStore,
    pub diffs: diff::DiffWorker,
    pub cache: cache::CacheStore,
    pub clipboard: clipboard::Clipboard,
    pub cell: images::CellSize,
    pub placement_sizing: images::PlacementSizing,
    pub kitty: bool,
    pub explicit_width: bool,
    pub kitty_graphics: bool,
    pub curly_underlines: bool,
    pub kitty_mode: config::KittyMode,
    pub auto_caps: Option<TerminalCapabilities>,
    pub pending_kitty_cleanup: bool,
    pub theme: TerminalTheme,
    pub color_theme: theme::Theme,
    pub prose: config::ProseConfig,
    pub format: config::FormatConfig,
    pub sidebar: config::SidebarConfig,
    pub scrollbar: bool,
}

impl Editor {
    #[cfg(test)]
    pub fn new(
        tabs: Vec<Tab>,
        kitty: bool,
    ) -> Self {
        Self::with_capabilities(
            tabs,
            TerminalCapabilities {
                sizing: kitty,
                explicit_width: kitty,
                graphics: kitty,
                curly_underlines: kitty,
                theme: TerminalTheme::Dark,
            },
        )
    }

    #[cfg(test)]
    pub fn with_capabilities(
        tabs: Vec<Tab>,
        caps: TerminalCapabilities,
    ) -> Self {
        let spell = spell::SpellChecker::lazy(spell::SpellConfig {
            enabled: false,
            lang: None,
            personal_dict_path: None,
        });
        Self::with_spell(tabs, caps, spell)
    }

    #[cfg(test)]
    pub fn with_spell(
        tabs: Vec<Tab>,
        caps: TerminalCapabilities,
        spell: spell::SpellChecker,
    ) -> Self {
        Self::with_config(tabs, caps, spell, config::ProseConfig::default())
    }

    #[cfg(test)]
    pub fn with_cache(
        tabs: Vec<Tab>,
        kitty: bool,
        cache: cache::CacheStore,
    ) -> Self {
        let caps = TerminalCapabilities {
            sizing: kitty,
            explicit_width: kitty,
            graphics: kitty,
            curly_underlines: kitty,
            theme: TerminalTheme::Dark,
        };
        let kitty_mode = if kitty {
            config::KittyMode::On
        } else {
            config::KittyMode::Off
        };
        let spell = spell::SpellChecker::lazy(spell::SpellConfig {
            enabled: false,
            lang: None,
            personal_dict_path: None,
        });
        Self::with_session_config(
            tabs,
            caps,
            kitty_mode,
            Some(caps),
            spell,
            config::ProseConfig::default(),
            config::FormatConfig::default(),
            config::SidebarConfig::disabled(),
            false,
            theme::Theme::default_ansi(),
            cache,
        )
    }

    #[cfg(test)]
    pub fn with_config(
        tabs: Vec<Tab>,
        caps: TerminalCapabilities,
        spell: spell::SpellChecker,
        prose: config::ProseConfig,
    ) -> Self {
        let kitty_mode = if caps.sizing
            && caps.explicit_width
            && caps.graphics
            && caps.curly_underlines
        {
            config::KittyMode::On
        } else if !caps.sizing && !caps.explicit_width && !caps.graphics && !caps.curly_underlines {
            config::KittyMode::Off
        } else {
            config::KittyMode::Auto
        };
        Self::with_session_config(
            tabs,
            caps,
            kitty_mode,
            Some(caps),
            spell,
            prose,
            config::FormatConfig::default(),
            config::SidebarConfig::disabled(),
            false,
            theme::Theme::default_ansi(),
            cache::CacheStore::disabled(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_session_config(
        tabs: Vec<Tab>,
        caps: TerminalCapabilities,
        kitty_mode: config::KittyMode,
        auto_caps: Option<TerminalCapabilities>,
        spell: spell::SpellChecker,
        prose: config::ProseConfig,
        format: config::FormatConfig,
        sidebar: config::SidebarConfig,
        scrollbar: bool,
        color_theme: theme::Theme,
        cache: cache::CacheStore,
    ) -> Self {
        let history = tabs
            .first()
            .map(nav_ops::tab_location)
            .map(NavigationHistory::with_initial)
            .unwrap_or_default();
        let mut editor = Self {
            tabs,
            active: 0,
            first_visible: None,
            clicks: Clicks::default(),
            drag_scroll: DragScroll::default(),
            follow: true,
            scrolled: false,
            status: StatusOverride::default(),
            find: find::Find::default(),
            save_as: save_as::SavePrompt::default(),
            help: help::HelpPane::default(),
            merge: None,
            palette: palette::CommandPalette::default(),
            recovery: cache::RecoveryDialog::default(),
            absorb_left_release: false,
            spell,
            context_menu: context_menu::ContextMenu::default(),
            history,
            syntax: markdown::SyntaxCache::default(),
            images: images::ImageStore::default(),
            diffs: diff::DiffWorker::default(),
            cache,
            #[cfg(test)]
            clipboard: clipboard::Clipboard::in_memory(),
            #[cfg(not(test))]
            clipboard: clipboard::Clipboard::system(),
            cell: images::CellSize::default(),
            placement_sizing: images::PlacementSizing::FitCells,
            kitty: caps.sizing,
            explicit_width: caps.explicit_width,
            kitty_graphics: caps.graphics,
            curly_underlines: caps.curly_underlines,
            kitty_mode,
            auto_caps,
            pending_kitty_cleanup: false,
            theme: caps.theme,
            color_theme,
            prose,
            format,
            sidebar,
            scrollbar,
        };
        editor.probe_initial_caches();
        editor
    }

    pub(crate) fn apply_window_pixels(
        &mut self,
        pixels: Option<WindowPixels>,
    ) {
        match pixels {
            Some(ws) => {
                let (cell, sizing) = images::CellSize::measure_window_pixels(ws);
                self.cell = cell;
                self.placement_sizing = sizing;
            }
            None => {
                // Keep the last cell estimate for layout stability, but fall
                // back to cell-fitted placements because the terminal's actual
                // cell pitch may have changed without a pixel report.
                self.placement_sizing = images::PlacementSizing::FitCells;
            }
        }
    }

    pub(crate) fn placement_mode(&self) -> images::PlacementMode {
        match self.placement_sizing {
            images::PlacementSizing::PixelExact => images::PlacementMode::PixelExact(self.cell),
            images::PlacementSizing::FitCells => images::PlacementMode::FitCells,
        }
    }

    pub(crate) fn has_modal_overlay(&self) -> bool {
        self.recovery.is_open()
            || self.help.is_open()
            || self.merge.is_some()
            || self.palette.is_open()
            || self.context_menu.is_open()
            || self.find.is_open()
            || self.save_as.is_open()
    }

    pub(crate) fn visible_context_menu(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<context_menu::ContextMenuView> {
        (!self.recovery.is_open()
            && !self.help.is_open()
            && !self.palette.is_open()
            && !self
                .merge
                .as_ref()
                .is_some_and(merge::MergeEditor::is_preview))
        .then(|| self.context_menu.view(screen_width, screen_height))
        .flatten()
    }

    pub(crate) fn visible_recovery_dialog(
        &self,
        screen_width: u16,
        screen_height: u16,
    ) -> Option<cache::RecoveryDialogView> {
        self.recovery.view(screen_width, screen_height)
    }

    pub(crate) fn tiny_recovery_status() -> String {
        format!(
            " Resize {}x{}+ or ^Q",
            cache::MIN_DIALOG_WIDTH,
            cache::MIN_DIALOG_HEIGHT
        )
    }

    pub(crate) fn footer_status_for(
        &self,
        link: Option<&markdown::Target>,
        recovery_visible: bool,
    ) -> String {
        if self.recovery.is_open() && !recovery_visible && self.status.confirm().is_none() {
            Self::tiny_recovery_status()
        } else {
            self.status_for(link)
        }
    }

    pub(crate) fn scrollbar_layout(
        &self,
        screen_width: u16,
    ) -> scrollbar::ScrollbarLayout {
        scrollbar::compute_layout(self.scrollbar, screen_width)
    }

    pub(crate) fn sidebar_layout(
        &self,
        screen_width: u16,
    ) -> sidebar::SidebarLayout {
        let body_width = screen_width.saturating_sub(self.scrollbar_layout(screen_width).width());
        let total_lines =
            if let Some(preview) = self.merge.as_ref().and_then(merge::MergeEditor::preview) {
                sidebar::total_source_lines(&preview.rope)
            } else {
                self.tabs
                    .get(self.active)
                    .map_or(1, |tab| sidebar::total_source_lines(&tab.document.text))
            };
        sidebar::compute_layout(self.sidebar, total_lines, body_width)
    }

    pub(crate) fn scrollbar_view(
        &self,
        page: &layout::Page<'_>,
        top: usize,
        screen_width: u16,
        body_height: u16,
    ) -> scrollbar::ScrollbarView {
        let layout = self.scrollbar_layout(screen_width);
        if layout.width() == 0 || body_height == 0 {
            return scrollbar::ScrollbarView {
                layout,
                thumb: None,
            };
        }
        let text = if let Some(preview) = self.merge.as_ref().and_then(merge::MergeEditor::preview)
        {
            &preview.rope
        } else if let Some(tab) = self.tabs.get(self.active) {
            &tab.document.text
        } else {
            return scrollbar::ScrollbarView {
                layout,
                thumb: None,
            };
        };
        scrollbar::build_view(layout, text, page, top, body_height)
    }

    pub(crate) fn sidebar_view(
        &self,
        page: &layout::Page<'_>,
        top: usize,
        screen_width: u16,
        body_height: u16,
    ) -> sidebar::SidebarView {
        if let Some(preview) = self.merge.as_ref().and_then(merge::MergeEditor::preview) {
            let layout = self.sidebar_layout(screen_width);
            let diff = layout.diff_col.map(|_| &preview.diff);
            return sidebar::build_view_without_cursor(
                layout,
                &preview.rope,
                page,
                top,
                body_height,
                diff,
            );
        }
        let layout = self.sidebar_layout(screen_width);
        let Some(tab) = self.tabs.get(self.active) else {
            return sidebar::SidebarView::default();
        };
        let diff = layout.diff_col.map(|_| tab.diff.current());
        sidebar::build_view(
            layout,
            &tab.document.text,
            tab.selection.cursor,
            page,
            top,
            body_height,
            diff,
        )
    }

    pub(crate) fn apply_finished_diffs(&mut self) {
        for response in self.diffs.take_ready() {
            match response.target {
                diff::DiffTarget::Tab(tab_id) => {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                        tab.diff.apply_response(response);
                    }
                }
                diff::DiffTarget::MergePreview(generation) => {
                    if let Some(merge) = &mut self.merge {
                        merge.apply_preview_diff(generation, response.diff);
                    }
                }
            }
        }
    }

    pub(crate) fn sync_active_diff(
        &mut self,
        screen_width: u16,
        now: Instant,
    ) {
        self.apply_finished_diffs();
        let layout = self.sidebar_layout(screen_width);
        if layout.diff_col.is_none() {
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        tab.diff.observe(&tab.document, now);
        if let Some(req) =
            tab.diff
                .take_due_request(tab.id, tab.path.as_deref(), &tab.document, now)
        {
            self.diffs.submit(req);
        }
    }

    pub(crate) fn diff_debounce_deadline(
        &self,
        screen_width: u16,
    ) -> Option<Instant> {
        self.sidebar_layout(screen_width).diff_col?;
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.diff.debounce_deadline())
    }

    pub(crate) fn config_snapshot(&self) -> palette::ConfigSnapshot {
        palette::ConfigSnapshot {
            centered: self.prose.centered,
            line_wrap: self.prose.line_wrap,
            spellcheck: self.spell.is_enabled(),
            spell_lang: self.spell.requested_lang().map(str::to_owned),
            kitty_mode: self.kitty_mode,
            has_auto_kitty: self.auto_caps.is_some(),
            format_on_save: self.format.on_save,
            format_width: self.format.width,
            theme_name: self.color_theme.name.to_string(),
            theme_background: self.color_theme.use_background(),
            sidebar: self.sidebar.enabled,
            sidebar_line_numbers: self.sidebar.line_numbers,
            sidebar_diff: self.sidebar.diff,
            scrollbar: self.scrollbar,
        }
    }

    pub(crate) fn set_color_theme(
        &mut self,
        spec: Option<String>,
    ) -> io::Result<()> {
        self.context_menu.close();
        let use_bg = self.color_theme.use_background();
        let loaded = match spec {
            Some(name) => theme::load_theme(&name, use_bg)?,
            None => theme::Theme::default_ansi().with_background(use_bg),
        };
        let label = loaded.name.clone();
        self.color_theme = loaded;
        self.set_message(format!(" Theme set to {label}"));
        Ok(())
    }

    pub(crate) fn toggle_theme_background(&mut self) {
        self.context_menu.close();
        let next = !self.color_theme.use_background();
        self.color_theme.set_background(next);
        self.set_message(if next {
            " Theme background on"
        } else {
            " Theme background off (transparent)"
        });
    }

    /// Opens the command palette, or reports a status-bar message when the
    /// terminal is smaller than 24x5. Active Find, Save As, or Help overlays
    /// close before reaching here on Ctrl-P (matching how Ctrl-F closes Save
    /// As and Ctrl-O closes Find) so the warning appears in the regular status
    /// bar instead of adding a second banner overlay over document lines.
    pub(crate) fn open_palette(
        &mut self,
        screen_width: u16,
        screen_height: u16,
    ) {
        self.context_menu.close();
        if !palette::CommandPalette::can_display(screen_width, screen_height) {
            self.set_message(" Palette needs 24x5");
            return;
        }
        let snapshot = self.config_snapshot();
        self.palette.open(snapshot);
    }

    pub(crate) fn set_line_wrap(
        &mut self,
        width: NonZeroU16,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        self.prose.line_wrap = width;
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
        self.set_message(if self.prose.centered {
            format!(" Line wrap width set to {width}")
        } else {
            format!(" Line wrap width set to {width} (centered mode is off)")
        });
    }

    pub(crate) fn set_spell_lang(
        &mut self,
        lang: Option<String>,
    ) -> io::Result<()> {
        self.context_menu.close();
        self.spell.set_lang(lang)?;
        self.set_message(if self.spell.is_enabled() {
            format!(" Spellcheck language: {}", self.spell.source_label())
        } else if let Some(requested) = self.spell.requested_lang() {
            format!(" Spellcheck language set to {requested} (spellcheck is off)")
        } else {
            " Spellcheck language reset to auto (spellcheck is off)".into()
        });
        Ok(())
    }

    pub(crate) fn set_kitty_mode(
        &mut self,
        mode: config::KittyMode,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        let target = match mode {
            config::KittyMode::Auto => self.auto_caps.unwrap_or(TerminalCapabilities::PLAIN),
            config::KittyMode::On => TerminalCapabilities {
                sizing: true,
                explicit_width: true,
                graphics: true,
                curly_underlines: true,
                theme: self.theme,
            },
            config::KittyMode::Off => TerminalCapabilities {
                theme: self.theme,
                ..TerminalCapabilities::PLAIN
            },
        };
        let was_graphics = self.kitty_graphics;
        self.kitty_mode = mode;
        self.kitty = target.sizing;
        self.explicit_width = target.explicit_width;
        self.kitty_graphics = target.graphics;
        self.curly_underlines = target.curly_underlines;
        if was_graphics && !self.kitty_graphics {
            self.pending_kitty_cleanup = true;
            self.images.mark_all_untransmitted();
        }
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
            tab.stable_image_preview = None;
        }
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
        self.set_message(match mode {
            config::KittyMode::Auto => " Kitty mode set to auto",
            config::KittyMode::On => " Kitty mode on",
            config::KittyMode::Off => " Kitty mode off (plain)",
        });
    }

    pub(crate) fn toggle_prose_mode(
        &mut self,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        match self.prose.toggle() {
            layout::ProseMode::Centered { wrap_width } => {
                self.set_message(format!(" Centered prose mode on (wrap: {wrap_width})"));
            }
            layout::ProseMode::FullWidth => {
                self.set_message(" Centered prose mode off");
            }
        }
        // Defer resolving the wrap-independent anchor to the next normal frame
        // so we avoid running a duplicate layout pass or an unbalanced
        // `ImageStore::begin_frame()`.
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
    }

    pub(crate) fn toggle_sidebar(
        &mut self,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        let enabled = self.sidebar.toggle();
        self.set_message(if enabled {
            " Sidebar on"
        } else {
            " Sidebar off"
        });
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
    }

    pub(crate) fn toggle_scrollbar(
        &mut self,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        self.scrollbar = !self.scrollbar;
        self.set_message(if self.scrollbar {
            " Scrollbar on"
        } else {
            " Scrollbar off"
        });
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
    }

    pub(crate) fn toggle_sidebar_line_numbers(
        &mut self,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        let enabled = self.sidebar.toggle_line_numbers();
        self.set_message(if enabled {
            if self.sidebar.enabled {
                " Sidebar line numbers on"
            } else {
                " Sidebar line numbers on (sidebar is off)"
            }
        } else {
            " Sidebar line numbers off"
        });
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
    }

    pub(crate) fn toggle_sidebar_diff(
        &mut self,
        wrap_anchor: layout::Anchor,
        was_scrolled: bool,
    ) {
        self.context_menu.close();
        for tab in &mut self.tabs {
            tab.preferred_caret = None;
        }
        let enabled = self.sidebar.toggle_diff();
        self.set_message(if enabled {
            if self.sidebar.enabled {
                " Sidebar diff indicators on"
            } else {
                " Sidebar diff indicators on (sidebar is off)"
            }
        } else {
            " Sidebar diff indicators off"
        });
        if was_scrolled {
            self.tabs[self.active].top = wrap_anchor;
        }
    }

    pub(crate) fn toggle_format_on_save(&mut self) {
        self.context_menu.close();
        self.format.on_save = !self.format.on_save;
        self.set_message(if self.format.on_save {
            " Format on save on"
        } else {
            " Format on save off"
        });
    }

    pub(crate) fn set_format_width(
        &mut self,
        width: NonZeroU16,
    ) {
        self.context_menu.close();
        self.format.width = width;
        self.set_message(format!(" Format width set to {width}"));
    }

    /// Builds a single undoable format edit for `tab_idx`.
    ///
    /// Selection mapping follows the formatter's contract: Select All and
    /// selections in unchanged regions stay intact, while selections
    /// overlapping rewritten blocks collapse to the mapped caret.
    fn format_tab_edit(
        &self,
        tab_idx: usize,
        width: NonZeroU16,
    ) -> Result<Option<editing::EditOp>, crate::format::FormatError> {
        let tab = &self.tabs[tab_idx];
        let old = tab.document.source();
        let edited =
            crate::format::format_markdown_for_edit(old, width, tab.newline, tab.selection)?;
        if edited.text == old {
            return Ok(None);
        }
        Ok(Some(editing::EditOp {
            range: 0..old.len(),
            replacement: edited.text,
            selection: edited.selection,
            deltas: Some(edited.deltas),
        }))
    }

    /// Formats the active tab's buffer to `width` as a single undoable edit,
    /// returning `true` if the buffer changed.
    pub(crate) fn format_active_document(
        &mut self,
        width: NonZeroU16,
    ) -> bool {
        self.context_menu.close();
        let op = match self.format_tab_edit(self.active, width) {
            Ok(Some(op)) => op,
            Ok(None) => {
                self.set_message(" Already formatted");
                return false;
            }
            Err(err) => {
                self.set_message(format!(" Format skipped: {err}"));
                return false;
            }
        };
        self.apply_edit(op);
        self.set_message(format!(" Formatted document (width: {width})"));
        true
    }

    pub(crate) fn toggle_spellcheck(&mut self) {
        self.context_menu.close();
        match self.spell.toggle() {
            Ok(true) => {
                self.set_message(format!(" Spellcheck on ({})", self.spell.source_label()));
            }
            Ok(false) => {
                self.set_message(" Spellcheck off");
            }
            Err(e) => {
                self.set_message(format!(" Spellcheck error: {e}"));
            }
        }
    }

    pub(crate) fn open_spell_menu_for_word(
        &mut self,
        range: Range<usize>,
        anchor: (u16, u16),
    ) {
        let tab = &self.tabs[self.active];
        if range.start >= range.end || range.end > tab.document.text.byte_len() {
            return;
        }
        let word = tab.document.text.byte_slice(range.clone()).to_string();
        let suggestions = self.spell.suggest(&word, spell::MAX_SUGGESTIONS);
        self.context_menu
            .open_spell(range, word, suggestions, anchor);
    }

    pub(crate) fn apply_context_menu_action(
        &mut self,
        action: context_menu::ContextMenuAction,
        was_scrolled: bool,
    ) {
        let context_menu::ContextMenuAction::Run(command) = action else {
            self.restore_scroll(was_scrolled);
            return;
        };
        match command {
            context_menu::ContextMenuCommand::SpellReplace { range, replacement } => {
                if self.find.is_open() {
                    self.find.close();
                    self.history.pin_current();
                }
                if self.save_as.is_open() {
                    self.save_as.close();
                }
                let len = self.tabs[self.active].document.text.byte_len();
                if range.start <= range.end && range.end <= len {
                    let op = spell::replace_edit(
                        self.tabs[self.active].document.source(),
                        range,
                        replacement,
                    );
                    self.apply_edit(op);
                    self.snap_to_cursor();
                }
            }
            context_menu::ContextMenuCommand::SpellAddToDictionary { word } => {
                match self.spell.add_to_dictionary(&word) {
                    Ok(()) => {
                        self.set_message(format!(" Added \"{word}\" to dictionary"));
                    }
                    Err(e) => {
                        self.set_message(format!(
                            " Added \"{word}\" for session (save failed: {e})"
                        ));
                    }
                }
                self.restore_scroll(was_scrolled);
            }
            context_menu::ContextMenuCommand::SpellIgnoreSession { word } => {
                self.spell.ignore_in_session(&word);
                self.set_message(format!(" Ignored \"{word}\" for this session"));
                self.restore_scroll(was_scrolled);
            }
            context_menu::ContextMenuCommand::Copy => {
                self.copy_active();
                self.restore_scroll(was_scrolled);
            }
            context_menu::ContextMenuCommand::Cut => {
                if self.cut_active() {
                    self.snap_to_cursor();
                } else {
                    self.restore_scroll(was_scrolled);
                }
            }
            context_menu::ContextMenuCommand::Paste => {
                if self.paste_from_clipboard() {
                    self.snap_to_cursor();
                } else {
                    self.restore_scroll(was_scrolled);
                }
            }
            context_menu::ContextMenuCommand::ToggleStyle(style) => {
                self.toggle_inline_style(style);
                self.snap_to_cursor();
            }
            context_menu::ContextMenuCommand::Save => {
                self.save_active_or_prompt();
                if !self.save_as.is_open() {
                    self.restore_scroll(was_scrolled);
                }
            }
            context_menu::ContextMenuCommand::Undo => {
                self.undo_or_redo(History::Undo);
                self.snap_to_cursor();
            }
            context_menu::ContextMenuCommand::Redo => {
                self.undo_or_redo(History::Redo);
                self.snap_to_cursor();
            }
            context_menu::ContextMenuCommand::MergeHunk { hunk_index, choice } => {
                if let Some(merge) = &mut self.merge {
                    merge.apply_hunk_choice(hunk_index, choice);
                }
                self.restore_scroll(was_scrolled);
            }
        }
    }

    pub(crate) fn toggle_inline_style(
        &mut self,
        style: context_menu::InlineStyle,
    ) {
        let tab = &self.tabs[self.active];
        let source = tab.document.source();
        let tree = tab.document.tree();
        let op = match style {
            context_menu::InlineStyle::Bold => {
                editing::toggle_inline(source, tree, tab.selection, "**")
            }
            context_menu::InlineStyle::Italic => {
                editing::toggle_inline(source, tree, tab.selection, "*")
            }
            context_menu::InlineStyle::InlineCode => {
                editing::toggle_code(source, tree, tab.selection)
            }
            context_menu::InlineStyle::Strikethrough => {
                editing::toggle_inline(source, tree, tab.selection, "~~")
            }
            context_menu::InlineStyle::Underline => {
                editing::toggle_inline(source, tree, tab.selection, "++")
            }
            context_menu::InlineStyle::Highlight => {
                editing::toggle_inline(source, tree, tab.selection, "==")
            }
        };
        self.apply_edit(op);
    }

    pub(crate) fn set_message(
        &mut self,
        text: impl Into<String>,
    ) {
        self.status.set_message(text);
    }

    pub(crate) fn message(&self) -> &str {
        self.status.message()
    }

    pub(crate) fn status_message_deadline(&self) -> Option<Instant> {
        self.status.deadline()
    }

    pub(crate) fn expire_status_message(
        &mut self,
        now: Instant,
    ) -> bool {
        self.status.expire(now)
    }

    #[cfg(test)]
    pub(crate) fn confirm(&self) -> Option<ConfirmAction> {
        self.status.confirm()
    }

    #[cfg(test)]
    pub(crate) fn has_conflict(&self) -> bool {
        self.status.has_conflict()
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> String {
        self.status_for(None)
    }

    pub fn status_for(
        &self,
        link: Option<&markdown::Target>,
    ) -> String {
        if let Some(text) = self.status.override_text() {
            return text.to_owned();
        }
        let count = self.tabs.len();
        let indicator = if count > 1 {
            format!(
                "[{}/{count}] ^PgDn Next ^PgUp Prev ^W Close | ",
                self.active + 1
            )
        } else {
            String::new()
        };
        let tab = &self.tabs[self.active];
        let dirty = if tab.document.dirty() { " *" } else { "" };
        if let Some(target) = link {
            let preview = match target {
                markdown::Target::Url(url) => format!("-> {url}"),
                markdown::Target::Definition(name) | markdown::Target::Reference(name) => {
                    format!("-> [^{name}]")
                }
            };
            format!(" {indicator}{}{dirty}  |  {preview}", tab.display_path())
        } else {
            format!(
                " {indicator}{}{dirty}  |  ^P Commands  F1 Help  ^F Find  ^S Save  ^Q Quit  ^Z \
                 Undo  ^Y Redo",
                tab.display_path()
            )
        }
    }

    pub(crate) fn reload_active(
        &mut self,
        confirmed: bool,
        was_scrolled: bool,
    ) {
        let active = self.active;
        let Some(path) = self.tabs[active].path.clone() else {
            self.tabs[active].stable_image_preview = None;
            self.images.refresh();
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
            self.set_message(" Refreshed images; [stdin] has no file to reload.");
            return;
        };
        if self.tabs[active].document.dirty() && !confirmed {
            self.status.set_confirm(ConfirmAction::ReloadTab);
            self.follow = !was_scrolled;
            self.scrolled = was_scrolled;
            return;
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                let tab = &mut self.tabs[active];
                let old_cursor = tab.selection.cursor;
                let old_top = tab.top.offset;
                let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
                tab.document = Document::new(text);
                tab.newline = newline;
                let source = tab.document.source();
                let safe_cursor = source.floor_char_boundary(old_cursor.min(source.len()));
                let safe_top = source.floor_char_boundary(old_top.min(source.len()));
                let top_line = tab.document.text.line_of_byte(safe_top);
                let top_offset = tab.document.text.byte_of_line(top_line);
                let cursor = tab.document.snap_cursor(safe_cursor);
                tab.selection = Selection::at(cursor);
                tab.top.offset = top_offset;
                let tab_id = tab.id;
                let max_offset = tab.document.text.byte_len();
                let new_cursor = tab.selection.cursor;
                tab.last_match = None;
                tab.preferred_caret = None;
                tab.revealed_inline_image = None;
                tab.revealed_details = None;
                tab.details_open.clear();
                tab.diff.invalidate_baseline();
                tab.stable_image_preview = None;
                let rev = tab.document.revision();
                let had_entry = tab.cache.has_entry();
                tab.cache.on_reloaded(rev);
                if had_entry {
                    self.cache.submit_remove(path.clone());
                }
                self.diffs.cancel_tab(tab_id);
                self.history.clamp_tab(tab_id, max_offset, new_cursor);
                self.images.refresh();
                self.follow = !was_scrolled;
                self.scrolled = was_scrolled;
                self.set_message(format!(" Reloaded {}", path.display()));
            }
            Err(e) => {
                self.follow = !was_scrolled;
                self.scrolled = was_scrolled;
                self.set_message(format!(" Reload failed: {e}"));
            }
        }
    }

    pub(crate) fn save_active_to(
        &mut self,
        path: PathBuf,
        confirmed: Option<&str>,
    ) {
        let active = self.active;
        let Some(is_new_target) = self.check_save_target(active, &path) else {
            self.set_message(format!(" Already open in another tab: {}", path.display()));
            return;
        };
        let mut format_skipped = None;
        let formatted_op = if self.format.on_save {
            match self.format_tab_edit(active, self.format.width) {
                Ok(op) => op,
                Err(err) => {
                    format_skipped = Some(err);
                    None
                }
            }
        } else {
            None
        };
        let outcome = if let Some(ref op) = formatted_op {
            let candidate_rope = crop::Rope::from(op.replacement.as_str());
            self.tabs[active].document.save_candidate(
                &path,
                &candidate_rope,
                !is_new_target,
                confirmed,
            )
        } else if is_new_target {
            self.tabs[active].document.save_as(&path, confirmed)
        } else {
            self.tabs[active].document.save(&path, confirmed)
        };
        match outcome {
            Ok(SaveOutcome::Saved) => {
                let formatted = if let Some(op) = formatted_op {
                    self.apply_edit(op);
                    self.tabs[active].document.mark_saved();
                    true
                } else {
                    false
                };
                let old_path = self.tabs[active].path.clone();
                if is_new_target {
                    self.attach_tab_path(active, path.clone());
                }
                let cache_warning =
                    self.clear_tab_cache_after_save(active, old_path.as_deref(), is_new_target);
                let msg = format_saved_message(
                    &path,
                    false,
                    formatted,
                    format_skipped.as_ref(),
                    cache_warning.as_deref(),
                );
                self.set_message(msg);
            }
            Ok(SaveOutcome::Conflict(disk)) => {
                let kind = if confirmed.is_some() {
                    ConflictKind::ChangedAgain
                } else if is_new_target {
                    ConflictKind::AlreadyExists
                } else {
                    ConflictKind::ChangedOnDisk
                };
                self.status.set_conflict(Conflict { path, disk, kind });
            }
            Err(e) => self.set_message(format!(" Save failed: {e}")),
        }
    }

    pub(crate) fn open_merge_from_conflict(
        &mut self,
        conflict: Conflict,
    ) {
        self.context_menu.close();
        self.find.close();
        self.save_as.close();
        let tab = &self.tabs[self.active];
        let can_reload = tab
            .path
            .as_deref()
            .is_some_and(|p| startup_path_key(p) == startup_path_key(&conflict.path));
        let buffer = tab.document.text.clone();
        let tab_newline = tab.newline;
        let tab_id = tab.id;
        let tree = tab.document.tree();
        let merge = merge::MergeEditor::open(
            tab_id,
            conflict.path.clone(),
            tab_newline,
            buffer,
            Some(tree),
            conflict.disk.clone(),
        );
        if merge.hunk_count() == 0 {
            let exact_match = self.tabs[self.active].document.text == conflict.disk.as_str();
            let kind = if exact_match {
                ConflictKind::FormatOnSaveOnly
            } else {
                ConflictKind::LineEndingsOnly { can_reload }
            };
            self.status.set_conflict(Conflict {
                path: conflict.path,
                disk: conflict.disk,
                kind,
            });
            return;
        }
        self.merge = Some(merge);
    }

    pub(crate) fn open_merge_with_disk(
        &mut self,
        path: PathBuf,
        disk: String,
    ) {
        self.context_menu.close();
        self.find.close();
        self.save_as.close();
        let tab = &self.tabs[self.active];
        if tab.document.text == disk.as_str() {
            self.set_message(" Buffer matches file on disk");
            return;
        }
        let buffer = tab.document.text.clone();
        let tab_newline = tab.newline;
        let tab_id = tab.id;
        let tree = tab.document.tree();
        let merge = merge::MergeEditor::open(tab_id, path, tab_newline, buffer, Some(tree), disk);
        if merge.hunk_count() == 0 {
            self.set_message(" Buffer matches disk content (only line endings differ)");
            return;
        }
        self.merge = Some(merge);
    }

    pub(crate) fn open_diff_against_disk(&mut self) {
        let Some(path) = self.tabs[self.active].path.clone() else {
            self.set_message(" Save file first to diff against disk");
            return;
        };
        match fs::read_to_string(&path) {
            Ok(disk) => self.open_merge_with_disk(path, disk),
            Err(e) => self.set_message(format!(" Could not read {}: {e}", path.display())),
        }
    }

    pub(crate) fn apply_merge_action(
        &mut self,
        action: merge::MergeAction,
        width: u16,
        screen_height: u16,
        was_scrolled: bool,
    ) {
        match action {
            merge::MergeAction::Stay => {}
            merge::MergeAction::OpenHunkMenu {
                hunk_index,
                current,
                anchor,
            } => {
                self.context_menu
                    .open_merge_hunk(hunk_index, current, anchor);
                if !self.context_menu.fits(width, screen_height) {
                    self.context_menu.close();
                }
            }
            merge::MergeAction::EnterPreview { merged_text } => {
                self.context_menu.close();
                let Some(tab_newline) = self.merge.as_ref().map(merge::MergeEditor::tab_newline)
                else {
                    return;
                };
                let mut format_skipped = None;
                let (preview_text, formatted) = if self.format.on_save {
                    match crate::format::format_markdown_with_newline(
                        &merged_text,
                        self.format.width,
                        tab_newline,
                    ) {
                        Ok(formatted_text) => {
                            let changed = formatted_text != merged_text;
                            (formatted_text, changed)
                        }
                        Err(err) => {
                            format_skipped = Some(err);
                            (merged_text, false)
                        }
                    }
                } else {
                    (merged_text, false)
                };
                if let Some(merge) = &mut self.merge {
                    let (buffer_rope, preview_rope) =
                        merge.enter_preview(preview_text, formatted, format_skipped);
                    if self.sidebar.enabled && self.sidebar.diff {
                        let generation = self.diffs.submit_preview(buffer_rope, preview_rope);
                        merge.set_preview_diff_generation(generation);
                    }
                }
            }
            merge::MergeAction::ExitPreview => {
                self.context_menu.close();
                self.diffs.cancel_preview();
            }
            merge::MergeAction::Cancel => {
                self.context_menu.close();
                self.diffs.cancel_preview();
                self.merge = None;
                self.restore_scroll(was_scrolled);
                self.set_message(" Merge cancelled");
            }
            merge::MergeAction::ApplyToBuffer { text } => {
                self.context_menu.close();
                self.diffs.cancel_preview();
                let Some((merge_tab_id, merge_path, reviewed_disk)) =
                    self.merge.as_ref().map(|m| {
                        (
                            m.tab_id(),
                            m.target_path().to_path_buf(),
                            m.reviewed_disk().clone(),
                        )
                    })
                else {
                    return;
                };
                let mut status = " Applied merge to buffer (unsaved)";
                if let Some(idx) = self.tabs.iter().position(|t| t.id == merge_tab_id) {
                    self.active = idx;
                    let same_file = self.tabs[idx].path.as_deref().is_some_and(|current| {
                        startup_path_key(current) == startup_path_key(&merge_path)
                    });
                    self.replace_active_document_text(text);
                    if same_file {
                        match fs::read_to_string(&merge_path) {
                            Ok(current_disk) if reviewed_disk == current_disk.as_str() => {
                                self.tabs[idx].document.set_disk_baseline(reviewed_disk);
                                if !self.tabs[idx].document.dirty() {
                                    status = " Applied merge to buffer (matches disk)";
                                }
                            }
                            Ok(current_disk) => {
                                self.tabs[idx]
                                    .document
                                    .mark_disk_diverged(crop::Rope::from(current_disk.as_str()));
                                status = " Applied merge to buffer (unsaved; disk file changed)";
                            }
                            Err(_) => {
                                self.tabs[idx].document.mark_disk_diverged(reviewed_disk);
                                status =
                                    " Applied merge to buffer (unsaved; disk file unavailable)";
                            }
                        }
                    }
                }
                self.merge = None;
                self.snap_to_cursor();
                self.set_message(status);
            }
            merge::MergeAction::ApplyAndSave {
                text,
                path,
                confirmed_disk,
                format_status,
            } => {
                self.context_menu.close();
                let Some(merge_tab_id) = self.merge.as_ref().map(merge::MergeEditor::tab_id) else {
                    return;
                };
                let Some(active) = self.tabs.iter().position(|t| t.id == merge_tab_id) else {
                    self.diffs.cancel_preview();
                    self.merge = None;
                    return;
                };
                self.active = active;
                let Some(is_new_target) = self.check_save_target(active, &path) else {
                    if let Some(merge) = &mut self.merge {
                        merge.set_notice(format!(
                            " Already open in another tab: {}",
                            path.display()
                        ));
                    }
                    return;
                };
                let (save_text, formatted, format_skipped) = match format_status {
                    merge::MergeFormatStatus::Prepared {
                        formatted,
                        format_skipped,
                    } => (text, formatted, format_skipped),
                    merge::MergeFormatStatus::Pending => {
                        let tab_newline = self.tabs[active].newline;
                        if self.format.on_save {
                            match crate::format::format_markdown_with_newline(
                                &text,
                                self.format.width,
                                tab_newline,
                            ) {
                                Ok(formatted_text) => {
                                    let changed = formatted_text != text;
                                    (formatted_text, changed, None)
                                }
                                Err(err) => (text, false, Some(err)),
                            }
                        } else {
                            (text, false, None)
                        }
                    }
                };
                let candidate = crop::Rope::from(save_text.as_str());
                let outcome = self.tabs[active].document.save_matching_disk(
                    &path,
                    &candidate,
                    &confirmed_disk,
                );
                match outcome {
                    Ok(SaveOutcome::Saved) => {
                        self.replace_active_document_text(save_text);
                        self.tabs[active].document.mark_saved();
                        let old_path = self.tabs[active].path.clone();
                        if is_new_target {
                            self.attach_tab_path(active, path.clone());
                        }
                        self.diffs.cancel_preview();
                        self.merge = None;
                        self.snap_to_cursor();
                        let cache_warning = self.clear_tab_cache_after_save(
                            active,
                            old_path.as_deref(),
                            is_new_target,
                        );
                        let msg = format_saved_message(
                            &path,
                            true,
                            formatted,
                            format_skipped.as_ref(),
                            cache_warning.as_deref(),
                        );
                        self.set_message(msg);
                    }
                    Ok(SaveOutcome::Conflict(_)) => {
                        if let Some(merge) = &mut self.merge {
                            let notice = if merge.is_preview() {
                                " Disk file changed or was removed! Press A to apply to buffer, B \
                                 for diff, or Esc."
                            } else {
                                " Disk file changed or was removed! Press A to apply to buffer, or \
                                 Esc to cancel."
                            };
                            merge.set_notice(notice);
                        }
                    }
                    Err(e) => {
                        if let Some(merge) = &mut self.merge {
                            merge.set_notice(format!(" Save failed: {e}"));
                        }
                    }
                }
            }
        }
    }

    fn check_save_target(
        &self,
        active: usize,
        path: &Path,
    ) -> Option<bool> {
        let target_key = startup_path_key(path);
        let is_new_target = self.tabs[active]
            .path
            .as_deref()
            .is_none_or(|current| startup_path_key(current) != target_key);
        if is_new_target {
            let duplicate = self.tabs.iter().enumerate().any(|(i, tab)| {
                i != active
                    && tab
                        .path
                        .as_deref()
                        .is_some_and(|existing| startup_path_key(existing) == target_key)
            });
            if duplicate {
                return None;
            }
        }
        Some(is_new_target)
    }

    fn attach_tab_path(
        &mut self,
        active: usize,
        path: PathBuf,
    ) {
        let tab_id = self.tabs[active].id;
        self.tabs[active].path = Some(path.clone());
        self.tabs[active].diff.invalidate_baseline();
        self.tabs[active].stable_image_preview = None;
        self.diffs.cancel_tab(tab_id);
        self.history.update_tab_path(tab_id, &path);
        self.save_as.reset();
    }

    fn replace_active_document_text(
        &mut self,
        text: String,
    ) {
        let tab = &self.tabs[self.active];
        if tab.document.text == text.as_str() {
            return;
        }
        let old_len = tab.document.text.byte_len();
        let new_rope = crop::Rope::from(text.as_str());
        let raw_deltas = line_edit_deltas(&tab.document.text, &new_rope);
        let deltas = editing::refine_deltas(0, tab.document.source(), &text, raw_deltas);
        let mut cursor = tab.selection.cursor;
        for d in deltas.iter().rev() {
            cursor = crate::navigation::adjust_offset(
                cursor,
                &(d.start..d.start + d.removed_len),
                d.inserted_len,
            );
        }
        let new_len = text.len();
        // Clamp cursor to a valid UTF-8 boundary in the new text.
        let cursor = text.floor_char_boundary(cursor.min(new_len));
        let op = editing::EditOp {
            range: 0..old_len,
            replacement: text,
            selection: Selection::at(cursor),
            deltas: Some(deltas),
        };
        self.apply_edit(op);
    }

    pub(crate) fn open_file_tab(
        &mut self,
        path: PathBuf,
    ) {
        let target_key = startup_path_key(&path);
        if let Some(index) = self.tabs.iter().position(|tab| {
            tab.path
                .as_deref()
                .is_some_and(|existing| startup_path_key(existing) == target_key)
        }) {
            if index != self.active {
                let origin = self.current_location();
                self.active = index;
                self.first_visible = None;
                self.record_jump_from(origin);
            } else {
                self.first_visible = None;
            }
            self.set_message(format!(" Switched to {}", path.display()));
            return;
        }
        let document = match fs::read_to_string(&path) {
            Ok(text) => Document::new(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
            Err(e) => {
                self.set_message(format!(" Open failed: {e}"));
                return;
            }
        };
        let tab = Tab::new(path.clone(), document);
        let new_id = tab.id;
        if self.tabs[self.active].is_empty_untitled() {
            let replaced_id = self.tabs[self.active].id;
            self.tabs[self.active] = tab;
            self.diffs.cancel_tab(replaced_id);
            self.rebind_path_in_history(new_id, &path);
            let next_active = self.current_location();
            self.history.replace_removed_tab(replaced_id, next_active);
        } else {
            let origin = self.current_location();
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
            self.first_visible = None;
            self.rebind_path_in_history(new_id, &path);
            self.record_jump_from(origin);
        }
        let probe_warning = self.probe_cache_for_tab(self.active);
        if !self.recovery.is_open() {
            self.set_message(match probe_warning {
                Some(warn) => format!(" Opened {} ({warn})", path.display()),
                None => format!(" Opened {}", path.display()),
            });
        }
    }

    pub(crate) fn new_untitled_tab(&mut self) {
        let origin = self.current_location();
        self.tabs.push(Tab::untitled(Document::untitled()));
        self.active = self.tabs.len() - 1;
        self.first_visible = None;
        self.record_jump_from(origin);
    }

    pub fn footer_height(
        &self,
        total_height: u16,
        bar_height: u16,
    ) -> u16 {
        if !self.save_as.is_open()
            && self.find.is_replace()
            && total_height >= bar_height.saturating_add(4)
        {
            2
        } else {
            1
        }
    }

    pub(crate) fn copy_text(
        &mut self,
        text: &str,
    ) -> bool {
        match self.clipboard.copy(text) {
            Ok(()) => {
                self.set_message(" Copied");
                true
            }
            Err(e) => {
                self.set_message(format!(" Copy failed: {e}"));
                false
            }
        }
    }

    pub(crate) fn copy_active(&mut self) {
        let range = self.tabs[self.active].selection.range();
        if !range.is_empty() {
            let selected = self.tabs[self.active]
                .document
                .text
                .byte_slice(range)
                .to_string();
            self.copy_text(&selected);
        }
    }

    pub(crate) fn cut_active(&mut self) -> bool {
        let range = self.tabs[self.active].selection.range();
        if range.is_empty() {
            return false;
        }
        let selected = self.tabs[self.active]
            .document
            .text
            .byte_slice(range.clone())
            .to_string();
        if !self.copy_text(&selected) {
            return false;
        }
        let tab = &mut self.tabs[self.active];
        let tab_id = tab.id;
        tab.adjust_details_after_edit(&range, 0);
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            "",
            &tab.document.text,
        );
        tab.selection = Selection::at(tab.document.replace(tab.selection, range.clone(), "", None));
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        self.history.adjust_after_edit(tab_id, &range, 0);
        self.record_edit();
        self.set_message(" Cut");
        true
    }

    pub(crate) fn paste_from_clipboard(&mut self) -> bool {
        match self.clipboard.paste() {
            Ok(value) if !value.is_empty() => {
                self.paste_into_active(&value);
                true
            }
            Ok(_) => false,
            Err(e) => {
                self.set_message(format!(" Paste failed: {e}"));
                false
            }
        }
    }

    pub(crate) fn paste_into_active(
        &mut self,
        value: &str,
    ) {
        let normalized = {
            let tab = &self.tabs[self.active];
            value
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\n', tab.newline)
        };
        if let Some(leading) = md_syntax::parse_leading_list_item(&normalized) {
            let list_op = {
                let tab = &self.tabs[self.active];
                let tree = tab.document.tree();
                editing::paste_list_item(
                    &tab.document.text,
                    tab.selection,
                    leading,
                    tab.newline,
                    tree,
                )
            };
            if let Some(op) = list_op {
                self.apply_edit(op);
                return;
            }
        }
        let tab = &mut self.tabs[self.active];
        let tab_id = tab.id;
        let range = tab.selection.range();
        let changed = tab.document.text.byte_slice(range.clone()) != normalized.as_str();
        tab.adjust_details_after_edit(&range, normalized.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &range,
            &normalized,
            &tab.document.text,
        );
        tab.selection =
            Selection::at(
                tab.document
                    .replace(tab.selection, range.clone(), &normalized, None),
            );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        if changed {
            self.history
                .adjust_after_edit(tab_id, &range, normalized.len());
            self.record_edit();
        }
    }

    pub(crate) fn apply_edit(
        &mut self,
        op: editing::EditOp,
    ) {
        let tab = &mut self.tabs[self.active];
        let tab_id = tab.id;
        let changed = tab.document.text.byte_slice(op.range.clone()) != op.replacement.as_str();
        let deltas = if !changed {
            Vec::new()
        } else {
            let old = tab.document.text.byte_slice(op.range.clone()).to_string();
            match op.deltas {
                Some(raw) => editing::refine_deltas(op.range.start, &old, &op.replacement, raw),
                None => editing::minimal_deltas(op.range.start, &old, &op.replacement),
            }
        };
        tab.adjust_details_after_deltas(&deltas);
        update_stable_preview(
            &mut tab.stable_image_preview,
            &op.range,
            &op.replacement,
            &tab.document.text,
        );
        tab.selection = tab.document.replace_with_selection_and_deltas(
            tab.selection,
            op.range,
            &op.replacement,
            Some(op.selection),
            deltas.clone(),
        );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        if changed {
            for d in deltas.iter().rev() {
                self.history.adjust_after_edit(
                    tab_id,
                    &(d.start..d.start + d.removed_len),
                    d.inserted_len,
                );
            }
            self.record_edit();
        }
    }

    pub(crate) fn toggle_task(
        &mut self,
        task: &markdown::Task,
    ) {
        let tab = &mut self.tabs[self.active];
        let tab_id = tab.id;
        let check_range = task.range.start + 1..task.range.start + 2;
        if check_range.end > tab.document.text.byte_len() {
            return;
        }
        let replacement = toggled_task_marker(task.state);
        let changed = tab.document.text.byte_slice(check_range.clone()) != replacement;
        tab.adjust_details_after_edit(&check_range, replacement.len());
        update_stable_preview(
            &mut tab.stable_image_preview,
            &check_range,
            replacement,
            &tab.document.text,
        );
        tab.selection = tab.document.replace_with_selection(
            tab.selection,
            check_range.clone(),
            replacement,
            Some(Selection::at(task.range.start)),
            None,
        );
        tab.last_match = None;
        tab.preferred_caret = None;
        tab.revealed_inline_image = None;
        if changed {
            self.history
                .adjust_after_edit(tab_id, &check_range, replacement.len());
            self.record_edit();
        }
    }

    pub(crate) fn follow_link(
        &mut self,
        target: markdown::Target,
        new_tab: bool,
    ) {
        self.clicks.followed();
        let base_dir = self.tabs[self.active]
            .path
            .as_deref()
            .and_then(Path::parent);
        if let markdown::Target::Url(ref url) = target
            && let Some(open_target) = images::local_image_open_target(url, base_dir)
        {
            if let Err(e) = open_target.open_detached() {
                self.set_message(format!(" Cannot open image: {e}"));
            }
            return;
        }
        let origin = self.current_location();
        let origin_dist = self.origin_line_distance_to_current(&origin);
        let existing_ids: Vec<tabs::TabId> = self.tabs.iter().map(|t| t.id).collect();
        self.first_visible = None;
        if let Err(e) = tabs::follow(&mut self.tabs, &mut self.active, target, new_tab) {
            self.set_message(format!(" Cannot follow link: {e}"));
        } else {
            let tab = &mut self.tabs[self.active];
            let cursor = tab.selection.cursor;
            let blocks = markdown::details_blocks(tab.document.tree());
            tab.expand_details_for(&blocks, &(cursor..cursor.saturating_add(1)));
            let dest_id = tab.id;
            let dest_path = tab.path.clone();
            let opened_new_tab = !existing_ids.contains(&dest_id);
            if let Some(ref path) = dest_path
                && dest_id != origin.tab_id
            {
                self.rebind_path_in_history(dest_id, path);
            }
            let origin_still_open = self.tabs.iter().any(|t| t.id == origin.tab_id);
            if !origin_still_open {
                self.diffs.cancel_tab(origin.tab_id);
            }
            if !origin_still_open && origin.path.is_none() {
                let next_active = self.current_location();
                self.history.replace_removed_tab(origin.tab_id, next_active);
            } else {
                self.record_jump_with_origin_distance(origin, origin_dist);
            }
            if opened_new_tab
                && let Some(warn) = self.probe_cache_for_tab(self.active)
                && !self.recovery.is_open()
                && let Some(ref path) = dest_path
            {
                self.set_message(format!(" Opened {} ({warn})", path.display()));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn send(
        &mut self,
        input: Event,
        width: u16,
        height: u16,
        now: Instant,
    ) -> bool {
        // Keep image geometry and decode completions frozen while a mouse
        // gesture is in progress so row heights and hit targets stay stationary
        // until MouseUp resolves.
        let dragging = self.is_dragging();
        self.images.set_gesture_frozen(dragging);
        if !dragging {
            self.images.poll_finished();
        }
        let bar = render::TabBar::new_with_theme(
            &self.tabs,
            self.active,
            self.first_visible,
            width,
            height,
            &self.color_theme,
        );
        let preview_mode = self
            .merge
            .as_ref()
            .is_some_and(merge::MergeEditor::is_preview);
        let body_height = if preview_mode {
            merge::preview_chrome_heights(height).1
        } else {
            height.saturating_sub(self.footer_height(height, bar.height()) + bar.height())
        };
        let view = layout::View {
            width,
            height: body_height,
            kitty: self.kitty,
            explicit_width: self.explicit_width,
            prose: self.prose.mode(),
        };
        let scrollbar_layout = self.scrollbar_layout(width);
        let sidebar_layout = self.sidebar_layout(width);
        let margins = layout::PageMargins {
            left: sidebar_layout.total_width,
            right: scrollbar_layout.width(),
        };
        let window;
        let mut page;
        let dragging = self.is_dragging();
        let top = if preview_mode {
            let merge = self.merge.as_mut().expect("preview merge");
            let base_dir = merge.target_path().parent().map(Path::to_path_buf);
            let preview = merge.preview_mut().expect("preview document");
            window = view.window_with_state(
                &preview.rope,
                &preview.tree,
                preview.scroll.focus_offset(preview.rope.byte_len()),
                None,
                &preview.details_open,
            );
            let mut img_ctx = layout::ImageContext {
                store: &mut self.images,
                base_dir: base_dir.as_deref(),
                cell: self.cell,
                revealed_inline: None,
                stable_preview: None,
                kitty_graphics: self.kitty_graphics,
                theme: self.theme,
            };
            let details_ctx = layout::DetailsContext {
                open: &preview.details_open,
                revealed: None,
            };
            page = view.page_with_margins(
                &window,
                &preview.tree,
                Some(&self.syntax),
                Selection::at(usize::MAX),
                find::Highlights::default(),
                Some(&mut img_ctx),
                Some(&details_ctx),
                None,
                &self.color_theme,
                margins,
            );
            let mut resolved = match preview.scroll {
                merge::PreviewScroll::At(anchor) => page.resolve(anchor),
                merge::PreviewScroll::ToEnd if !page.rows.is_empty() => {
                    page.first_visible_above(page.rows.len() - 1, body_height)
                }
                merge::PreviewScroll::ToEnd => 0,
            };
            if page.start + page.source.len() == preview.rope.byte_len() && !page.rows.is_empty() {
                resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, body_height));
            }
            page.prepare_visible_images(&mut self.images, resolved, body_height);
            preview.scroll = merge::PreviewScroll::At(page.wrap_anchor(resolved));
            resolved
        } else {
            let tab = &mut self.tabs[self.active];
            let tree = tab.document.tree();
            let focus = if self.follow {
                tab.selection.cursor
            } else {
                tab.top.offset
            };
            window = view.window_with_state(
                &tab.document.text,
                tree,
                focus,
                tab.stable_image_preview.as_ref(),
                &tab.details_open,
            );
            let mut img_ctx = layout::ImageContext {
                store: &mut self.images,
                base_dir: tab.path.as_deref().and_then(Path::parent),
                cell: self.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: self.kitty_graphics,
                theme: self.theme,
            };
            let details_ctx = layout::DetailsContext {
                open: &tab.details_open,
                revealed: tab.revealed_details,
            };
            page = view.page_with_margins(
                &window,
                tree,
                Some(&self.syntax),
                tab.selection,
                active_highlights(&self.find, tab),
                Some(&mut img_ctx),
                Some(&details_ctx),
                Some(&mut self.spell),
                &self.color_theme,
                margins,
            );
            page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            let mut resolved = page.resolve(tab.top);
            if self.follow {
                resolved = if self.find.is_open() {
                    page.follow_match(resolved, body_height)
                } else {
                    page.follow(resolved, body_height)
                };
            } else if !dragging && page.start + page.source.len() == tab.document.text.byte_len() {
                resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, body_height));
            }
            page.prepare_visible_images(&mut self.images, resolved, body_height);
            sync_tab_image_state(tab, &page);
            tab.top = page.anchor(resolved);
            resolved
        };
        let quit = self.dispatch(
            input,
            &bar,
            view,
            sidebar_layout,
            scrollbar_layout,
            height,
            page,
            top,
            now,
        );
        self.images.set_gesture_frozen(self.is_dragging());
        quit
    }
}

fn toggled_task_marker(state: markdown::TaskState) -> &'static str {
    match state {
        markdown::TaskState::Unchecked | markdown::TaskState::Partial => "x",
        markdown::TaskState::Checked | markdown::TaskState::Canceled => " ",
    }
}

#[cfg(test)]
pub(crate) fn step_editor<D, P, R, N>(
    editor: &mut Editor,
    mut size: Size,
    draw_fn: D,
    poll_fn: P,
    read_fn: R,
    now_fn: N,
) -> io::Result<bool>
where
    D: FnMut(&mut Editor, &layout::Page<'_>, usize, u16, u16, &render::TabBar) -> io::Result<()>,
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
    N: FnMut() -> Instant,
{
    let mut source = FnEventSource { poll_fn, read_fn };
    step_editor_with_source(editor, &mut size, draw_fn, &mut source, now_fn)
}

fn line_byte_start(
    rope: &crop::Rope,
    line: usize,
) -> usize {
    if line < rope.line_len() {
        rope.byte_of_line(line)
    } else {
        rope.byte_len()
    }
}

fn line_edit_deltas(
    old: &crop::Rope,
    new: &crop::Rope,
) -> Vec<editing::EditDelta> {
    let mut deltas = Vec::new();
    for seg in diff::diff_segments(old, new) {
        match seg {
            diff::DiffSegment::Hunk { buffer, disk, .. } => {
                let old_start = line_byte_start(old, buffer.start);
                let old_end = line_byte_start(old, buffer.end);
                let new_start = line_byte_start(new, disk.start);
                let new_end = line_byte_start(new, disk.end);
                deltas.push(editing::EditDelta {
                    start: old_start,
                    removed_len: old_end.saturating_sub(old_start),
                    inserted_len: new_end.saturating_sub(new_start),
                });
            }
            diff::DiffSegment::Unchanged { buffer, disk } => {
                let old_start = line_byte_start(old, buffer.start);
                let old_end = line_byte_start(old, buffer.end);
                let new_start = line_byte_start(new, disk.start);
                let new_end = line_byte_start(new, disk.end);
                if old.byte_slice(old_start..old_end) != new.byte_slice(new_start..new_end) {
                    // Normalized diff matched lines whose raw line endings
                    // changed; emit per-line byte deltas so downstream offset
                    // mapping stays exact.
                    for (b_line, d_line) in buffer.zip(disk) {
                        let bs = line_byte_start(old, b_line);
                        let be = line_byte_start(old, b_line + 1);
                        let ds = line_byte_start(new, d_line);
                        let de = line_byte_start(new, d_line + 1);
                        if old.byte_slice(bs..be) != new.byte_slice(ds..de) {
                            deltas.push(editing::EditDelta {
                                start: bs,
                                removed_len: be.saturating_sub(bs),
                                inserted_len: de.saturating_sub(ds),
                            });
                        }
                    }
                }
            }
        }
    }
    deltas
}

fn step_editor_with_source<D, S, N>(
    editor: &mut Editor,
    size: &mut Size,
    mut draw_fn: D,
    source: &mut S,
    mut now_fn: N,
) -> io::Result<bool>
where
    D: FnMut(&mut Editor, &layout::Page<'_>, usize, u16, u16, &render::TabBar) -> io::Result<()>,
    S: EventSource + ?Sized,
    N: FnMut() -> Instant,
{
    let current_size = *size;
    let queued = source.poll(Duration::ZERO)?;
    // Preserve existing image geometry while a mouse drag is active or while
    // additional terminal input is already queued so filesystem changes cannot
    // shift click targets before queued input drains.
    let freeze_images = editor.is_dragging() || queued;
    editor.images.set_gesture_frozen(freeze_images);
    let bar = render::TabBar::new_with_theme(
        &editor.tabs,
        editor.active,
        editor.first_visible,
        current_size.width,
        current_size.height,
        &editor.color_theme,
    );
    let preview_mode = editor
        .merge
        .as_ref()
        .is_some_and(merge::MergeEditor::is_preview);
    let height = if preview_mode {
        merge::preview_chrome_heights(current_size.height).1
    } else {
        current_size
            .height
            .saturating_sub(editor.footer_height(current_size.height, bar.height()) + bar.height())
    };
    let view = layout::View {
        width: current_size.width,
        height,
        kitty: editor.kitty,
        explicit_width: editor.explicit_width,
        prose: editor.prose.mode(),
    };
    let scrollbar_layout = editor.scrollbar_layout(current_size.width);
    let sidebar_layout = editor.sidebar_layout(current_size.width);
    let margins = layout::PageMargins {
        left: sidebar_layout.total_width,
        right: scrollbar_layout.width(),
    };
    let window;
    let mut page;
    let top = if preview_mode {
        let merge = editor.merge.as_mut().expect("preview merge");
        let base_dir = merge.target_path().parent().map(Path::to_path_buf);
        let preview = merge.preview_mut().expect("preview document");
        window = view.window_with_state(
            &preview.rope,
            &preview.tree,
            preview.scroll.focus_offset(preview.rope.byte_len()),
            None,
            &preview.details_open,
        );
        let mut img_ctx = layout::ImageContext {
            store: &mut editor.images,
            base_dir: base_dir.as_deref(),
            cell: editor.cell,
            revealed_inline: None,
            stable_preview: None,
            kitty_graphics: editor.kitty_graphics,
            theme: editor.theme,
        };
        let details_ctx = layout::DetailsContext {
            open: &preview.details_open,
            revealed: None,
        };
        page = view.page_with_margins(
            &window,
            &preview.tree,
            Some(&editor.syntax),
            Selection::at(usize::MAX),
            find::Highlights::default(),
            Some(&mut img_ctx),
            Some(&details_ctx),
            None,
            &editor.color_theme,
            margins,
        );
        let mut resolved = match preview.scroll {
            merge::PreviewScroll::At(anchor) => page.resolve(anchor),
            merge::PreviewScroll::ToEnd if !page.rows.is_empty() => {
                page.first_visible_above(page.rows.len() - 1, height)
            }
            merge::PreviewScroll::ToEnd => 0,
        };
        if page.start + page.source.len() == preview.rope.byte_len() && !page.rows.is_empty() {
            resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, height));
        }
        page.prepare_visible_images(&mut editor.images, resolved, height);
        preview.scroll = merge::PreviewScroll::At(page.wrap_anchor(resolved));
        resolved
    } else {
        let dragging = editor.is_dragging();
        let tab = &mut editor.tabs[editor.active];
        let tree = tab.document.tree();
        let focus = if editor.follow {
            tab.selection.cursor
        } else {
            tab.top.offset
        };
        window = view.window_with_state(
            &tab.document.text,
            tree,
            focus,
            tab.stable_image_preview.as_ref(),
            &tab.details_open,
        );
        let mut img_ctx = layout::ImageContext {
            store: &mut editor.images,
            base_dir: tab.path.as_deref().and_then(Path::parent),
            cell: editor.cell,
            revealed_inline: tab.revealed_inline_image,
            stable_preview: tab.stable_image_preview.as_ref(),
            kitty_graphics: editor.kitty_graphics,
            theme: editor.theme,
        };
        let details_ctx = layout::DetailsContext {
            open: &tab.details_open,
            revealed: tab.revealed_details,
        };
        page = view.page_with_margins(
            &window,
            tree,
            Some(&editor.syntax),
            tab.selection,
            active_highlights(&editor.find, tab),
            Some(&mut img_ctx),
            Some(&details_ctx),
            Some(&mut editor.spell),
            &editor.color_theme,
            margins,
        );
        page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
        let mut resolved = page.resolve(tab.top);
        if editor.follow {
            resolved = if editor.find.is_open() {
                page.follow_match(resolved, height)
            } else {
                page.follow(resolved, height)
            };
        } else if !dragging && page.start + page.source.len() == tab.document.text.byte_len() {
            resolved = resolved.min(page.first_visible_above(page.rows.len() - 1, height));
        }
        page.prepare_visible_images(&mut editor.images, resolved, height);
        sync_tab_image_state(tab, &page);
        tab.top = page.anchor(resolved);
        resolved
    };
    if editor.status.deadline().is_some() {
        editor.status.expire(now_fn());
    }
    // Observe document revisions and flush pending status warnings before
    // drawing, while deferring due cache writes to `LoopEvent::CacheFlush` so
    // any already-queued input drains first.
    editor.observe_caches(now_fn());
    editor.sync_active_diff(current_size.width, now_fn());
    draw_fn(editor, &page, top, current_size.width, height, &bar)?;
    if editor.status.is_pending_message() {
        editor.status.arm_deadline(now_fn());
    }
    let defer_images = editor.is_dragging();
    let drag_scroll_at = editor.drag_scroll_deadline();
    let status_timeout_at = editor.status_message_deadline();
    let diff_debounce_at = editor.diff_debounce_deadline(current_size.width);
    let cache_debounce_at = editor.cache_debounce_deadline();
    let recovery_dialog = editor.visible_recovery_dialog(current_size.width, current_size.height);
    let hover_menu = editor.visible_context_menu(current_size.width, current_size.height);
    let hover_popup = recovery_dialog
        .as_ref()
        .map(PopupHover::Recovery)
        .or_else(|| hover_menu.as_ref().map(PopupHover::ContextMenu));
    match poll_next_event_from(
        &mut editor.images,
        &mut editor.diffs,
        defer_images,
        drag_scroll_at,
        status_timeout_at,
        diff_debounce_at,
        cache_debounce_at,
        hover_popup,
        source,
        &mut now_fn,
    )? {
        LoopEvent::ImageUpdate => Ok(false),
        LoopEvent::DiffUpdate => {
            editor.sync_active_diff(current_size.width, now_fn());
            Ok(false)
        }
        LoopEvent::CacheFlush => {
            editor.sync_caches(now_fn());
            Ok(false)
        }
        LoopEvent::DragScrollTick => {
            editor.tick_drag_scroll(&page, top, height, now_fn());
            Ok(false)
        }
        LoopEvent::StatusTimeout => {
            editor.expire_status_message(now_fn());
            Ok(false)
        }
        LoopEvent::Input(input) => {
            if let Event::Resize {
                width,
                height,
                pixels,
            } = input
            {
                // Update cell pixel metrics when pixel geometry is reported,
                // falling back to platform pixel lookup if a mode 2048 report
                // omitted pixel dimensions, and to FitCells if neither source
                // provides current pixel geometry.
                editor.apply_window_pixels(pixels.or_else(window_pixels));
                if width > 0 && height > 0 {
                    *size = Size::new(width, height);
                }
            }
            let quit = editor.dispatch(
                input,
                &bar,
                view,
                sidebar_layout,
                scrollbar_layout,
                current_size.height,
                page,
                top,
                now_fn(),
            );
            Ok(quit)
        }
    }
}

fn sync_active_window_title(
    out: &mut impl io::Write,
    last_title: &mut Option<String>,
    editor: &Editor,
) -> io::Result<bool> {
    let tab = &editor.tabs[editor.active];
    sync_window_title(out, last_title, &tab.label(), tab.document.dirty())
}

#[allow(clippy::too_many_arguments)]
pub fn edit(
    tabs: Vec<Tab>,
    caps: TerminalCapabilities,
    kitty_mode: config::KittyMode,
    auto_caps: Option<TerminalCapabilities>,
    spell: spell::SpellChecker,
    prose: config::ProseConfig,
    format: config::FormatConfig,
    sidebar: config::SidebarConfig,
    scrollbar: bool,
    color_theme: theme::Theme,
    cache: cache::CacheStore,
) -> io::Result<()> {
    let mut capture = Capture::enter(caps.graphics)?;
    let (mut size, initial_pixels) = terminal_geometry()?;
    let mut input = TerminalInput::open()?;
    let mut editor = Editor::with_session_config(
        tabs,
        caps,
        kitty_mode,
        auto_caps,
        spell,
        prose,
        format,
        sidebar,
        scrollbar,
        color_theme,
        cache,
    );
    editor.apply_window_pixels(initial_pixels);
    let mut screen = render::Screen::new(0, 0);
    let mut last_title = None;
    let mut mouse_motion = false;
    loop {
        if editor.kitty_graphics {
            capture.mark_kitty_graphics();
        }
        let draw_size = size;
        let quit = step_editor_with_source(
            &mut editor,
            &mut size,
            |editor, page, top, width, height, bar| {
                if sync_active_window_title(&mut io::stdout(), &mut last_title, editor)? {
                    mark_title_modified();
                }
                let kitty_graphics = editor.kitty_graphics;
                let clear_kitty_graphics = std::mem::take(&mut editor.pending_kitty_cleanup);
                let curly_underlines = editor.curly_underlines;
                let footer_rows = editor.footer_height(draw_size.height, bar.height());
                let recovery_dialog =
                    editor.visible_recovery_dialog(draw_size.width, draw_size.height);
                let context_menu = editor.visible_context_menu(draw_size.width, draw_size.height);
                sync_mouse_motion(
                    &mut io::stdout(),
                    &mut mouse_motion,
                    context_menu.is_some() || recovery_dialog.is_some(),
                )?;
                let palette_view = editor.palette.view(draw_size.width, draw_size.height);
                let sidebar_view = editor.sidebar_view(page, top, width, height);
                let scrollbar_view = editor.scrollbar_view(page, top, width, height);
                let color_theme = &editor.color_theme;
                let draw_options = render::DrawOptions {
                    kitty_graphics,
                    clear_kitty_graphics,
                    curly_underlines,
                    placement_mode: editor.placement_mode(),
                    context_menu: context_menu.as_ref(),
                    palette: palette_view.as_ref(),
                    recovery: recovery_dialog.as_ref(),
                    sidebar: (sidebar_view.layout.total_width > 0).then_some(&sidebar_view),
                    scrollbar: (scrollbar_view.layout.width() > 0).then_some(&scrollbar_view),
                    theme: color_theme,
                };
                if editor.help.is_open() {
                    let help_view = editor.help.view(draw_size.width, draw_size.height);
                    render::draw_help(
                        &mut screen,
                        draw_size,
                        &help_view,
                        kitty_graphics,
                        clear_kitty_graphics,
                        kitty_graphics.then_some(&mut editor.images),
                        color_theme,
                    )
                } else if let Some(merge_editor) = &mut editor.merge {
                    if let Some(chrome) = merge_editor.preview_chrome() {
                        let preview_options = render::DrawOptions {
                            context_menu: None,
                            palette: None,
                            ..draw_options
                        };
                        render::draw_merge_preview(
                            &mut screen,
                            draw_size,
                            page,
                            top,
                            height,
                            &chrome,
                            preview_options,
                            kitty_graphics.then_some(&mut editor.images),
                        )
                    } else {
                        let merge_view = merge_editor.view(draw_size.width, draw_size.height);
                        render::draw_merge_diff(
                            &mut screen,
                            draw_size,
                            &merge_view,
                            context_menu.as_ref(),
                            kitty_graphics,
                            clear_kitty_graphics,
                            kitty_graphics.then_some(&mut editor.images),
                            color_theme,
                        )
                    }
                } else if editor.save_as.is_open() {
                    let save_bar =
                        render::SaveBar::new_with_theme(&editor.save_as.view(), width, color_theme);
                    render::draw_with_options(
                        &mut screen,
                        draw_size,
                        page,
                        top,
                        height,
                        render::Footer::Save(&save_bar),
                        bar,
                        draw_options,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                } else if editor.find.is_open() {
                    let find_bar = render::FindBar::new_with_theme(
                        &editor.find.view(),
                        width,
                        footer_rows,
                        color_theme,
                    );
                    render::draw_with_options(
                        &mut screen,
                        draw_size,
                        page,
                        top,
                        height,
                        render::Footer::Find(&find_bar),
                        bar,
                        draw_options,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                } else {
                    let link = page.link_at_cursor(editor.tabs[editor.active].selection.cursor);
                    let status = editor.footer_status_for(link, recovery_dialog.is_some());
                    render::draw_with_options(
                        &mut screen,
                        draw_size,
                        page,
                        top,
                        height,
                        render::Footer::Status(&status),
                        bar,
                        draw_options,
                        kitty_graphics.then_some(&mut editor.images),
                    )
                }
            },
            &mut input,
            Instant::now,
        )?;
        if quit {
            return Ok(());
        }
    }
}

fn format_saved_message(
    path: &Path,
    merged: bool,
    formatted: bool,
    format_skipped: Option<&crate::format::FormatError>,
    cache_warning: Option<&str>,
) -> String {
    let verb = match (merged, formatted) {
        (true, true) => "Merged, formatted, and saved",
        (true, false) => "Merged and saved",
        (false, true) => "Formatted and saved",
        (false, false) => "Saved",
    };
    let mut notes = Vec::new();
    if let Some(err) = format_skipped {
        notes.push(format!("format skipped: {err}"));
    }
    if let Some(warn) = cache_warning {
        notes.push(warn.to_string());
    }
    if notes.is_empty() {
        format!(" {verb} {}", path.display())
    } else {
        format!(" {verb} {} ({})", path.display(), notes.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::selection::Selection;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn eof_scroll_clamp_prevents_upward_scroll_and_keeps_resize_clicks_fixed() {
        use crate::terminal::event::Event;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();

        // When `editor.follow` is false and an image near EOF collapses after a
        // failed decode, the resolved scroll position must clamp to the new
        // viewport bottom so a subsequent ScrollDown never moves upward.
        let trunc_path = dir.path().join("eof_trunc.png");
        write_test_png(&trunc_path, 200, 200, [10, 20, 30, 255]);
        let full = std::fs::read(&trunc_path).unwrap();
        std::fs::write(&trunc_path, &full[..full.len() / 2]).unwrap();
        let eof_note = dir.path().join("eof_scroll.md");
        let mut eof_src = String::new();
        for i in 1..=10 {
            eof_src.push_str(&format!("Line {i}\n"));
        }
        eof_src.push_str("![bad](eof_trunc.png)\n");
        let mut eof_ed =
            crate::editor::Editor::new(vec![Tab::new(eof_note, Document::new(eof_src))], true);
        let term_size = crate::style::Size::new(60, 7); // 6 body rows + 1 status bar
        // Frame 0 queues async decode (10 text lines + 4 loading rows = 14
        // rows).
        let scroll_events = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        ]));
        for _ in 0..4 {
            let _ = crate::editor::step_editor(
                &mut eof_ed,
                term_size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |_| Ok(!scroll_events.borrow().is_empty()),
                || Ok(scroll_events.borrow_mut().pop_front().expect("scroll")),
                Instant::now,
            )
            .unwrap();
        }
        assert!(!eof_ed.follow);
        // Let the truncated PNG fail decode on the worker thread, then apply
        // it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while eof_ed.images.has_pending() {
            assert!(Instant::now() < deadline);
            eof_ed.images.poll_finished();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut top_after_collapse = 0usize;
        let mut top_after_scroll = 0usize;
        let one_scroll = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Key(crate::terminal::event::KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )),
        ]));
        let _ = crate::editor::step_editor(
            &mut eof_ed,
            term_size,
            |_ed, _page, top, _w, _h, _bar| {
                top_after_collapse = top;
                Ok(())
            },
            |_| Ok(!one_scroll.borrow().is_empty()),
            || Ok(one_scroll.borrow_mut().pop_front().expect("scroll")),
            Instant::now,
        )
        .unwrap();
        let _ = crate::editor::step_editor(
            &mut eof_ed,
            term_size,
            |_ed, _page, top, _w, _h, _bar| {
                top_after_scroll = top;
                Ok(())
            },
            |_| Ok(!one_scroll.borrow().is_empty()),
            || Ok(one_scroll.borrow_mut().pop_front().expect("esc")),
            Instant::now,
        )
        .unwrap();
        assert!(
            top_after_scroll >= top_after_collapse,
            "ScrollDown after image collapse must not move viewport upward ({top_after_collapse} \
             -> {top_after_scroll})"
        );

        // Clicking after resizing a scrolled-to-EOF viewport must keep the
        // viewport fixed between MouseDown and MouseUp so the click lands on a
        // single line instead of selecting across rows.
        let click_note = dir.path().join("resize_click.md");
        let click_src = (0..10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut click_ed =
            crate::editor::Editor::new(vec![Tab::new(click_note, Document::new(click_src))], false);
        // Start at Ctrl-End in a 5-row terminal (4 body rows), render so top
        // scrolls to line6, then resize to 12 rows.
        click_ed.send(
            Event::Key(crate::terminal::event::KeyEvent::new(
                KeyCode::End,
                KeyModifiers::CONTROL,
            )),
            60,
            5,
            Instant::now(),
        );
        click_ed.send(
            Event::Key(crate::terminal::event::KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )),
            60,
            5,
            Instant::now(),
        );
        let click_seq = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Key(crate::terminal::event::KeyEvent::new(
                KeyCode::Char('X'),
                KeyModifiers::NONE,
            )),
        ]));
        let big_size = crate::style::Size::new(60, 12);
        for _ in 0..3 {
            let _ = crate::editor::step_editor(
                &mut click_ed,
                big_size,
                |_ed, _page, _top, _w, _h, _bar| Ok(()),
                |_| Ok(!click_seq.borrow().is_empty()),
                || Ok(click_seq.borrow_mut().pop_front().expect("click")),
                Instant::now,
            )
            .unwrap();
        }
        let after_click = click_ed.tabs[0].document.text.to_string();
        assert!(
            after_click.starts_with("line0\nline1\nline2\nline3\nline4\nline5\n"),
            "click after resize must not select and replace lines 0..6: {after_click:?}"
        );
        assert!(
            after_click.contains("liXne6"),
            "click at column 2 on displayed line6 must insert X into line6: {after_click:?}"
        );
    }

    #[test]
    fn editor_stdin_ephemeral_quit_and_save_as_lifecycle() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let now = Instant::now();
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

        // 1. Ephemeral view: unedited stdin quits immediately on Ctrl-Q and
        //    Ctrl-W.
        let mut editor = crate::editor::Editor::new(
            vec![Tab::from_stdin(Document::from_stdin("# Hello\n".into()))],
            false,
        );
        assert!(editor.status().contains("[stdin]"));
        assert!(!editor.status().contains('*'));
        assert!(editor.send(ctrl('q'), 60, 10, now));
        assert!(editor.send(ctrl('w'), 60, 10, now));

        // 2. Edited stdin requires confirmation to quit or close; undo restores
        //    clean state.
        editor.send(key(KeyCode::Char('!')), 60, 10, now);
        assert!(editor.tabs[0].document.dirty());
        assert!(editor.status().contains("[stdin] *"));
        assert!(!editor.send(ctrl('q'), 60, 10, now));
        assert_eq!(editor.confirm(), Some(super::ConfirmAction::QuitAll));
        assert!(editor.send(ctrl('q'), 60, 10, now));
        editor.send(ctrl('z'), 60, 10, now);
        assert!(!editor.tabs[0].document.dirty());
        assert!(editor.send(ctrl('q'), 60, 10, now));

        // 3. Save As from unedited stdin creates a new file and attaches the
        //    tab to it.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("saved.md");
        let existing = dir.path().join("existing.md");
        let open_other = dir.path().join("other.md");
        std::fs::write(&existing, "on disk").unwrap();
        std::fs::write(&open_other, "other").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::from_stdin(Document::from_stdin("from stdin\n".into())),
                Tab::new(open_other.clone(), Document::new("other".into())),
            ],
            false,
        );

        // Ctrl-S while Find is open closes Find and opens Save As.
        editor.send(ctrl('f'), 60, 10, now);
        assert!(editor.find.is_open());
        editor.send(ctrl('s'), 60, 10, now);
        assert!(!editor.find.is_open());
        assert!(editor.save_as.is_open());
        assert_eq!(editor.save_as.view().path, "untitled.md");

        // Clicking on the Save As bar keeps it open; clicking in the document
        // closes it.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 9,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            10,
            now,
        );
        assert!(editor.save_as.is_open());
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
            60,
            10,
            now,
        );
        assert!(!editor.save_as.is_open());

        // Saving to a path already open in another tab is rejected.
        editor.send(ctrl('s'), 60, 10, now);
        editor.send(
            Event::Paste(open_other.to_string_lossy().into()),
            60,
            10,
            now,
        );
        editor.send(key(KeyCode::Enter), 60, 10, now);
        assert!(!editor.save_as.is_open());
        assert_eq!(editor.tabs[0].path, None);
        assert!(editor.status().contains("Already open in another tab"));
        assert_eq!(std::fs::read_to_string(&open_other).unwrap(), "other");

        // Saving to an existing file warns instead of overwriting; Esc cancels
        // and keeps [stdin].
        editor.send(ctrl('s'), 60, 10, now);
        editor.send(Event::Paste(existing.to_string_lossy().into()), 60, 10, now);
        editor.send(key(KeyCode::Enter), 60, 10, now);
        assert!(editor.has_conflict());
        assert_eq!(editor.tabs[0].path, None);
        assert!(editor.status().contains("File already exists on disk"));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "on disk");

        editor.send(key(KeyCode::Esc), 60, 10, now);
        assert!(!editor.has_conflict());
        assert_eq!(editor.tabs[0].path, None);

        // Reopening Ctrl-S remembers the previous path; confirming with Ctrl-O
        // overwrites if unchanged, or warns again if changed externally.
        editor.send(ctrl('s'), 60, 10, now);
        assert_eq!(editor.save_as.view().path, existing.to_string_lossy());
        editor.send(key(KeyCode::Enter), 60, 10, now);
        assert!(editor.has_conflict());
        std::fs::write(&existing, "changed again").unwrap();
        editor.send(ctrl('o'), 60, 10, now);
        assert!(editor.has_conflict());
        assert_eq!(editor.tabs[0].path, None);
        assert!(editor.status().contains("File changed again on disk"));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "changed again");

        // Cancel and save to a fresh target path.
        editor.send(key(KeyCode::Esc), 60, 10, now);
        editor.send(ctrl('s'), 60, 10, now);
        editor.send(Event::Paste(target.to_string_lossy().into()), 60, 10, now);
        editor.send(key(KeyCode::Enter), 60, 10, now);
        assert!(!editor.save_as.is_open());
        assert_eq!(editor.tabs[0].path.as_deref(), Some(target.as_path()));
        assert!(!editor.tabs[0].document.dirty());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "from stdin\n");
        assert!(editor.status().contains("Saved"));

        // Subsequent edits save directly to `target` without reopening Save As.
        editor.send(key(KeyCode::Char('>')), 60, 10, now);
        editor.send(ctrl('s'), 60, 10, now);
        assert!(!editor.save_as.is_open());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fr>om stdin\n");
    }

    #[test]
    fn editor_save_as_ctrl_o_overwrites_and_attaches_path() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("overwrite.md");
        std::fs::write(&existing, "old content").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::from_stdin(Document::from_stdin("new content".into()))],
            false,
        );
        let now = Instant::now();
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

        editor.send(ctrl('s'), 60, 10, now);
        editor.send(Event::Paste(existing.to_string_lossy().into()), 60, 10, now);
        editor.send(key(KeyCode::Enter), 60, 10, now);
        assert!(editor.has_conflict());
        assert_eq!(editor.tabs[0].path, None);

        editor.send(ctrl('o'), 60, 10, now);
        assert!(!editor.has_conflict());
        assert_eq!(editor.tabs[0].path.as_deref(), Some(existing.as_path()));
        assert!(!editor.tabs[0].document.dirty());
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new content");
        assert!(editor.status().contains("Saved"));
    }

    #[test]
    fn ctrl_r_reloads_document_confirms_dirty_edits_and_refreshes_images() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let note_path = dir.path().join("note.md");
        std::fs::write(&note_path, "first version\nsecond line").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                note_path.clone(),
                Document::new("first version\nsecond line".into()),
            )],
            true,
        );
        editor.images = crate::images::ImageStore::synchronous();
        let now = Instant::now();

        // Create a 2x2 PNG referenced by the note and render/transmit it.
        let img_path = dir.path().join("dot.png");
        let red = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        red.save(&img_path).unwrap();
        let first_display = editor.images.resolve(
            "dot.png",
            "dot",
            crate::markdown::ImageSizeHint::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (40, 20),
            crate::images::CellSize::default(),
            true,
        );
        let crate::images::ImageDisplay::Ready(first_img) = first_display else {
            panic!("expected decoded image");
        };
        editor.images.mark_transmitted(first_img.id);

        // Move cursor to end, update file on disk to shorter CRLF content, and
        // reload cleanly with Ctrl-R.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        std::fs::write(&note_path, "short\r\nv2").unwrap();
        let green = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]));
        green.save(&img_path).unwrap();

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");
        assert_eq!(editor.tabs[0].newline, "\r\n");
        assert_eq!(editor.tabs[0].selection, Selection::at("short\r\nv2".len()));
        assert!(editor.status().contains("Reloaded"));
        assert_eq!(editor.images.take_pending_deletes(), vec![first_img.id]);

        // The refreshed image store decodes fresh pixels with a new Kitty ID.
        let second_display = editor.images.resolve(
            "dot.png",
            "dot",
            crate::markdown::ImageSizeHint::default(),
            crate::images::ImageMode::Block,
            Some(dir.path()),
            (40, 20),
            crate::images::CellSize::default(),
            true,
        );
        let crate::images::ImageDisplay::Ready(second_img) = second_display else {
            panic!("expected refreshed image");
        };
        assert_ne!(second_img.id, first_img.id);
        let (_, _, rgba, transmitted) = editor.images.image_data(second_img.id).unwrap();
        assert!(!transmitted);
        assert_eq!(&rgba[0..4], &[0, 255, 0, 255]);

        // Dirty edits require a second Ctrl-R to confirm discarding changes.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            40,
            10,
            now,
        );
        assert!(editor.tabs[0].document.dirty());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(editor.status().contains("Press Ctrl-R again"));
        assert_eq!(editor.tabs[0].document.source(), "short\r\nv2!");

        // Confirm reload with a second Ctrl-R.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(!editor.tabs[0].document.dirty());
        assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");

        // Reloading a missing file reports an error and keeps the buffer
        // intact.
        std::fs::remove_file(&note_path).unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert!(editor.status().contains("Reload failed"));
        assert_eq!(editor.tabs[0].document.source(), "short\r\nv2");

        // Reloading a [stdin] tab refreshes images without losing text.
        let mut stdin_editor = crate::editor::Editor::new(
            vec![Tab::from_stdin(Document::from_stdin("piped".into()))],
            true,
        );
        stdin_editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            40,
            10,
            now,
        );
        assert_eq!(stdin_editor.tabs[0].document.source(), "piped");
        assert!(stdin_editor.status().contains("Refreshed images"));
    }

    #[test]
    fn reload_normalizes_multibyte_cursor_and_scroll_offsets() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utf8.md");
        let initial = "012345678901234567890123456789\nsecond\nthird\n";
        std::fs::write(&path, initial).unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(path.clone(), Document::new(initial.into()))],
            false,
        );
        let now = Instant::now();
        // Place both cursor and scroll offset on byte offsets that will land
        // inside 4-byte UTF-8 emoji characters after reloading.
        editor.tabs[0].selection = Selection::at(22);
        editor.tabs[0].top = crate::layout::Anchor::at_offset(22);
        editor.follow = false;
        editor.scrolled = true;

        let replaced = format!("abc\n{}", "😀".repeat(15));
        std::fs::write(&path, &replaced).unwrap();

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            30,
            6,
            now,
        );
        assert_eq!(editor.tabs[0].document.source(), replaced);
        assert!(replaced.is_char_boundary(editor.tabs[0].selection.cursor));
        assert!(replaced.is_char_boundary(editor.tabs[0].top.offset));

        // A subsequent layout/dispatch step must not panic on the reloaded
        // offsets.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            30,
            6,
            now,
        );

        // Reloading an unchanged wrapped paragraph preserves the scrolled row.
        let wrapped = "word ".repeat(80);
        std::fs::write(&path, &wrapped).unwrap();
        let mut wrap_ed =
            crate::editor::Editor::new(vec![Tab::new(path, Document::new(wrapped))], false);
        for _ in 0..3 {
            wrap_ed.send(
                Event::Mouse(crate::terminal::event::MouseEvent {
                    kind: crate::terminal::event::MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                20,
                6,
                now,
            );
        }
        let before_top = wrap_ed.tabs[0].top;
        assert_ne!(before_top, crate::layout::Anchor::at_offset(0));
        wrap_ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            20,
            6,
            now,
        );
        assert_eq!(wrap_ed.tabs[0].top, before_top);
    }

    #[test]
    fn in_editor_new_tab_open_file_tab_completion_and_save_as() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("alpha.md");
        let second = dir.path().join("alpine.md");
        let existing = dir.path().join("taken.md");
        std::fs::write(&first, "first body").unwrap();
        std::fs::write(&second, "second body").unwrap();
        std::fs::write(&existing, "existing body").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(first.clone(), Document::new("first body".into()))],
            false,
        );
        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 80, 10, now);
        };

        // Ctrl-T creates a clean untitled tab.
        press(&mut editor, KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.active, 1);
        assert_eq!(editor.tabs[1].label(), "untitled.md");
        assert!(!editor.tabs[1].document.dirty());

        // Ctrl-O opens the Open prompt; typing a prefix and pressing Tab
        // completes the longest common prefix and then cycles candidates.
        press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(editor.save_as.is_open());
        let prefix = format!("{}/al", dir.path().display());
        for c in prefix.chars() {
            press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            editor.save_as.view().path,
            format!("{}/alp", dir.path().display())
        );
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.save_as.view().path, first.display().to_string());
        press(&mut editor, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(editor.save_as.view().path, second.display().to_string());

        // Submitting replaces the empty untitled tab with second.md.
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.tabs[1].path.as_deref(), Some(second.as_path()));
        assert_eq!(editor.tabs[1].document.source(), "second body");

        // Opening an already-open file switches to its existing tab.
        press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
        press(&mut editor, KeyCode::Char('u'), KeyModifiers::CONTROL);
        for c in first.display().to_string().chars() {
            press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(editor.tabs.len(), 2);
        assert_eq!(editor.active, 0);

        // Ctrl-Shift-S opens Save As for a named tab and warns if target exists
        // on disk.
        press(
            &mut editor,
            KeyCode::Char('S'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(editor.save_as.is_open());
        assert_eq!(editor.save_as.view().path, first.display().to_string());
        for c in existing.display().to_string().chars() {
            press(&mut editor, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut editor, KeyCode::Enter, KeyModifiers::NONE);
        assert!(editor.status().contains("File already exists on disk"));

        // Confirm overwrite with Ctrl-O updates the file and retargets the tab.
        press(&mut editor, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(editor.status().contains("Saved"));
        assert_eq!(editor.tabs[0].path.as_deref(), Some(existing.as_path()));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "first body");
    }

    #[test]
    fn terminal_title_tracks_active_tab_across_tab_and_file_changes() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let alpha = dir.path().join("alpha.md");
        let beta = dir.path().join("beta.md");
        let saved = dir.path().join("saved.md");
        std::fs::write(&alpha, "alpha body").unwrap();
        std::fs::write(&beta, "beta body").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![
                Tab::new(alpha.clone(), Document::new("alpha body".into())),
                Tab::new(beta.clone(), Document::new("beta body".into())),
            ],
            false,
        );
        let size = crate::style::Size::new(60, 10);
        let now = Instant::now();
        let events = RefCell::new(VecDeque::from([
            // Typing in alpha.md marks it dirty and updates the title with '*'.
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            // Additional edits while already dirty should not re-emit the
            // title.
            Event::Key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)),
            // Undo back to the initial text clears the dirty marker.
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            // Redo restores the dirty marker.
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            // Ctrl-N switches to clean beta.md.
            Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            // Ctrl-T opens a new clean untitled.md tab.
            Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            // Typing in untitled.md marks it dirty.
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            // Ctrl-S opens Save As, paste target path, press Enter to save
            // cleanly.
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Event::Paste(saved.display().to_string()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            // Ctrl-W closes saved.md and returns to clean beta.md.
            Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            // F1 opens help without changing or re-emitting the title.
            Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            // Esc closes help; Alt-Left navigates back to dirty alpha.md.
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            // Ctrl-S saves alpha.md and clears the dirty marker.
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            // Edit alpha.md again, then confirm reload with Ctrl-R twice to
            // clear dirty.
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            // Final harmless key so the draw after reload runs.
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        ]));

        let mut emitted = Vec::new();
        let mut last_title = None;
        while !events.borrow().is_empty() {
            let _ = crate::editor::step_editor(
                &mut editor,
                size,
                |ed, _page, _top, _w, _h, _bar| {
                    let mut out = Vec::new();
                    if crate::editor::sync_active_window_title(&mut out, &mut last_title, ed)? {
                        emitted.push(String::from_utf8(out).unwrap());
                    }
                    Ok(())
                },
                |_| Ok(!events.borrow().is_empty()),
                || Ok(events.borrow_mut().pop_front().expect("event")),
                || now,
            )
            .unwrap();
        }

        assert_eq!(
            emitted,
            vec![
                "\x1b]0;Editing alpha.md\x07",
                "\x1b]0;Editing alpha.md*\x07",
                "\x1b]0;Editing alpha.md\x07",
                "\x1b]0;Editing alpha.md*\x07",
                "\x1b]0;Editing beta.md\x07",
                "\x1b]0;Editing untitled.md\x07",
                "\x1b]0;Editing untitled.md*\x07",
                "\x1b]0;Editing saved.md\x07",
                "\x1b]0;Editing beta.md\x07",
                "\x1b]0;Editing alpha.md*\x07",
                "\x1b]0;Editing alpha.md\x07",
                "\x1b]0;Editing alpha.md*\x07",
                "\x1b]0;Editing alpha.md\x07",
            ]
        );
    }

    #[test]
    fn f8_toggles_centered_prose_mode_and_preserves_scroll_and_wrap_width() {
        use std::num::NonZeroU16;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let text: String = (0..30)
            .map(|i| format!("Paragraph line {i:02} with several words.\n"))
            .collect();
        let tabs = vec![Tab::new("notes.md".into(), Document::new(text))];
        let spell = crate::spell::SpellChecker::lazy(crate::spell::SpellConfig {
            enabled: false,
            lang: None,
            personal_dict_path: None,
        });
        let prose = crate::config::ProseConfig {
            centered: false,
            line_wrap: NonZeroU16::new(64).unwrap(),
        };
        let mut editor = crate::editor::Editor::with_config(
            tabs,
            crate::terminal::TerminalCapabilities::PLAIN,
            spell,
            prose,
        );
        let now = Instant::now();

        // Scroll down first so we verify F8 preserves scroll position.
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            100,
            10,
            now,
        );
        assert!(editor.scrolled);
        let top_before = editor.tabs[0].top;

        // Press F8 to enable centered prose mode at configured wrap width 64.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            10,
            now,
        );
        assert!(editor.prose.centered);
        assert_eq!(editor.prose.line_wrap.get(), 64);
        assert!(
            editor
                .status()
                .contains("Centered prose mode on (wrap: 64)")
        );
        assert!(editor.scrolled);
        assert!(!editor.follow);
        assert_eq!(editor.tabs[0].top.offset, top_before.offset);

        // Press F8 again to disable centered prose mode, retaining wrap width
        // 64.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            10,
            now,
        );
        assert!(!editor.prose.centered);
        assert_eq!(editor.prose.line_wrap.get(), 64);
        assert!(editor.status().contains("Centered prose mode off"));
        assert!(editor.scrolled);
        assert!(!editor.follow);
        assert_eq!(editor.tabs[0].top.offset, top_before.offset);

        // Long wrapped single-line paragraph: toggling F8 while scrolled
        // preserves the visible source text rather than keeping the raw
        // wrapped-row index.
        let long_para: String = (0..260).map(|i| format!("word{i:03} ")).collect();
        let mut long_ed = crate::editor::Editor::with_config(
            vec![Tab::new("long.md".into(), Document::new(long_para))],
            crate::terminal::TerminalCapabilities::PLAIN,
            crate::spell::SpellChecker::lazy(crate::spell::SpellConfig {
                enabled: false,
                lang: None,
                personal_dict_path: None,
            }),
            crate::config::ProseConfig {
                centered: false,
                line_wrap: NonZeroU16::new(40).unwrap(),
            },
        );
        for _ in 0..4 {
            long_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                100,
                10,
                now,
            );
        }
        let top_row_offset = |ed: &mut crate::editor::Editor| -> usize {
            let view = crate::layout::View {
                width: 100,
                height: 9,
                kitty: false,
                explicit_width: false,
                prose: ed.prose.mode(),
            };
            let tab = &ed.tabs[0];
            let tree = tab.document.tree();
            let window = view.window(&tab.document.text, tree, tab.top.offset);
            let page = view.page(&window, tree, tab.selection, Default::default());
            let top = page.resolve(tab.top);
            page.rows[top].home()
        };
        let before_offset = top_row_offset(&mut long_ed);
        assert!(before_offset > 900);

        // Enable centered mode (wrap 40): top row must still contain
        // before_offset.
        long_ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            10,
            now,
        );
        let centered_offset = top_row_offset(&mut long_ed);
        assert!(
            centered_offset <= before_offset && before_offset - centered_offset < 40,
            "expected centered top near {before_offset}, got {centered_offset}"
        );

        // Disable centered mode again: top row stays near the same source text.
        long_ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            10,
            now,
        );
        let restored_offset = top_row_offset(&mut long_ed);
        assert!(
            restored_offset <= centered_offset && centered_offset - restored_offset < 100,
            "expected restored top near {centered_offset}, got {restored_offset}"
        );

        // Wrapped table: scrolling into a continuation visual row of a table
        // record and toggling F8 preserves the exact table anchor row.
        let long_cell: String = (0..60).map(|i| format!("item{i:02} ")).collect();
        let table_doc =
            format!("| Left | Right |\n| --- | --- |\n| {long_cell} | short |\n| tail | row |\n");
        let mut table_ed = crate::editor::Editor::with_config(
            vec![Tab::new("table.md".into(), Document::new(table_doc))],
            crate::terminal::TerminalCapabilities::PLAIN,
            crate::spell::SpellChecker::lazy(crate::spell::SpellConfig {
                enabled: false,
                lang: None,
                personal_dict_path: None,
            }),
            crate::config::ProseConfig {
                centered: false,
                line_wrap: NonZeroU16::new(25).unwrap(),
            },
        );
        for _ in 0..2 {
            table_ed.send(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                60,
                8,
                now,
            );
        }
        let table_top_before = table_ed.tabs[0].top;
        table_ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            60,
            8,
            now,
        );
        assert_eq!(table_ed.tabs[0].top, table_top_before);

        // Revealed block image preview: scrolling into a preview slice while
        // the editable source line wraps differently across prose modes keeps
        // the exact same preview slice at the top of the viewport.
        let dir = tempfile::tempdir().unwrap();
        crate::images::write_test_png(&dir.path().join("tall.png"), 200, 200, [40, 80, 120, 255]);
        let mut img_source = String::from(
            "![A long descriptive caption for a tall architecture diagram](tall.png)\n",
        );
        for i in 1..=20 {
            img_source.push_str(&format!("line {i}\n"));
        }
        let mut img_ed = crate::editor::Editor::with_config(
            vec![Tab::new(
                dir.path().join("note.md"),
                Document::new(img_source),
            )],
            crate::terminal::TerminalCapabilities {
                sizing: true,
                explicit_width: true,
                graphics: true,
                curly_underlines: true,
                theme: crate::terminal::TerminalTheme::Dark,
            },
            crate::spell::SpellChecker::lazy(crate::spell::SpellConfig {
                enabled: false,
                lang: None,
                personal_dict_path: None,
            }),
            crate::config::ProseConfig {
                centered: false,
                line_wrap: NonZeroU16::new(30).unwrap(),
            },
        );
        img_ed.images = crate::images::ImageStore::synchronous();
        img_ed.cell = crate::images::CellSize {
            width: 10,
            height: 20,
        };
        // Scroll down 1 wheel step (3 rows: 1 source row + 2 preview slices)
        // so preview slice 2 is at the top of the viewport.
        img_ed.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            100,
            16,
            now,
        );
        let top_slice = |ed: &mut crate::editor::Editor| -> Option<u16> {
            let view = crate::layout::View {
                width: 100,
                height: 15,
                kitty: true,
                explicit_width: true,
                prose: ed.prose.mode(),
            };
            let tab = &ed.tabs[0];
            let tree = tab.document.tree();
            let window = view.window(&tab.document.text, tree, tab.top.offset);
            let mut ctx = crate::layout::ImageContext {
                store: &mut ed.images,
                base_dir: Some(dir.path()),
                cell: ed.cell,
                revealed_inline: tab.revealed_inline_image,
                stable_preview: tab.stable_image_preview.as_ref(),
                kitty_graphics: true,
                theme: ed.theme,
            };
            let page = view.page_with_images(
                &window,
                tree,
                tab.selection,
                Default::default(),
                Some(&mut ctx),
            );
            let top = page.resolve(tab.top);
            match page.rows[top].block_image {
                Some(crate::layout::BlockImageRow::Slice { slice_row, .. }) => Some(slice_row),
                _ => None,
            }
        };
        let initial_slice = top_slice(&mut img_ed).expect("top row should be a preview slice");
        assert_eq!(initial_slice, 2);

        // Toggle F8 on (source wraps from 1 row to 3 rows): top visible row
        // must remain preview slice 2.
        img_ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            16,
            now,
        );
        assert_eq!(top_slice(&mut img_ed), Some(initial_slice));

        // Toggle F8 off again: top visible row remains preview slice 2.
        img_ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            16,
            now,
        );
        assert_eq!(top_slice(&mut img_ed), Some(initial_slice));
    }

    #[test]
    fn f8_closes_open_spell_menu_and_toggles_centered_mode() {
        use std::num::NonZeroU16;
        use std::time::Instant;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;

        let mut ed = crate::editor::Editor::with_config(
            vec![Tab::new(
                std::path::PathBuf::from("note.md"),
                Document::new("Hello wrld\n".into()),
            )],
            crate::terminal::TerminalCapabilities {
                sizing: false,
                explicit_width: false,
                graphics: false,
                curly_underlines: false,
                theme: crate::terminal::TerminalTheme::Dark,
            },
            crate::spell::SpellChecker::lazy(crate::spell::SpellConfig {
                enabled: true,
                lang: None,
                personal_dict_path: None,
            }),
            crate::config::ProseConfig {
                centered: false,
                line_wrap: NonZeroU16::new(40).unwrap(),
            },
        );
        ed.tabs[0].selection = Selection::at(7);
        let now = Instant::now();

        // Open the spelling suggestions menu with Alt-.
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT)),
            100,
            16,
            now,
        );
        assert!(ed.context_menu.is_spell_menu());
        assert!(!ed.prose.centered);

        // Pressing F8 closes the menu and toggles centered prose mode on.
        ed.send(
            Event::Key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            100,
            16,
            now,
        );
        assert!(!ed.context_menu.is_open());
        assert!(ed.prose.centered);
        assert_eq!(ed.message(), " Centered prose mode on (wrap: 40)");
    }

    #[test]
    fn multi_tab_status_uses_ctrl_pgdn_and_ctrl_pgup_labels() {
        let single = crate::editor::Editor::new(
            vec![Tab::new("one.md".into(), Document::new("one".into()))],
            false,
        );
        assert!(!single.status().contains("^PgDn Next"));

        let multi = crate::editor::Editor::new(
            vec![
                Tab::new("one.md".into(), Document::new("one".into())),
                Tab::new("two.md".into(), Document::new("two".into())),
            ],
            false,
        );
        let status = multi.status();
        assert!(status.contains("[1/2] ^PgDn Next ^PgUp Prev ^W Close | "));
        assert!(!status.contains("^N Next"));
    }

    #[test]
    fn resize_pixel_metrics_toggle_between_pixel_exact_and_fit_cells() {
        use std::collections::VecDeque;

        use crate::style::Size;
        use crate::terminal::FnEventSource;
        use crate::terminal::event::Event;
        use crate::terminal::event::WindowPixels;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("note.md".into(), Document::new("hello".into()))],
            true,
        );
        assert_eq!(
            editor.placement_mode(),
            crate::images::PlacementMode::FitCells
        );

        let mut size = Size::new(80, 24);
        let mut events = VecDeque::from([
            Event::Resize {
                width: 100,
                height: 30,
                pixels: Some(WindowPixels {
                    cols: 100,
                    rows: 30,
                    pixel_width: 1200,
                    pixel_height: 720,
                }),
            },
            Event::Resize {
                width: 100,
                height: 30,
                pixels: Some(WindowPixels {
                    cols: 100,
                    rows: 30,
                    pixel_width: 100,
                    pixel_height: 720,
                }),
            },
        ]);
        let mut source = FnEventSource {
            poll_fn: |_| Ok(true),
            read_fn: || Ok(events.pop_front().expect("queued resize")),
        };

        super::step_editor_with_source(
            &mut editor,
            &mut size,
            |_, _, _, _, _, _| Ok(()),
            &mut source,
            Instant::now,
        )
        .unwrap();
        assert_eq!(
            editor.placement_mode(),
            crate::images::PlacementMode::PixelExact(crate::images::CellSize {
                width: 12,
                height: 24,
            })
        );

        // Missing pixel metrics after a valid measurement keep the last cell
        // dimensions but reset placement sizing to FitCells so images cannot
        // overflow if the terminal's font size changed.
        editor.apply_window_pixels(None);
        assert_eq!(
            editor.cell,
            crate::images::CellSize {
                width: 12,
                height: 24,
            }
        );
        assert_eq!(
            editor.placement_mode(),
            crate::images::PlacementMode::FitCells
        );

        // Clamped pixel dimensions also fall back to FitCells so placements
        // stay bounded to the terminal grid.
        super::step_editor_with_source(
            &mut editor,
            &mut size,
            |_, _, _, _, _, _| Ok(()),
            &mut source,
            Instant::now,
        )
        .unwrap();
        assert_eq!(
            editor.cell,
            crate::images::CellSize {
                width: 4,
                height: 24,
            }
        );
        assert_eq!(
            editor.placement_mode(),
            crate::images::PlacementMode::FitCells
        );
    }

    #[test]
    fn step_editor_debounces_and_applies_background_diff_updates() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crate::diff::DIFF_DEBOUNCE;
        use crate::diff::DiffMark;
        use crate::style::Size;
        use crate::terminal::FnEventSource;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyCode;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::KeyModifiers;

        let mut editor = crate::editor::Editor::new(
            vec![Tab::untitled(Document::new("alpha\nbeta\n".into()))],
            true,
        );
        editor.sidebar.enabled = true;
        editor.sidebar.line_numbers = true;
        editor.sidebar.diff = true;

        let mut size = Size::new(80, 24);
        let now = Cell::new(Instant::now());
        let events = RefCell::new(VecDeque::from([Event::Key(KeyEvent::new(
            KeyCode::Char('X'),
            KeyModifiers::NONE,
        ))]));
        let mut source = FnEventSource {
            poll_fn: |timeout| {
                if !events.borrow().is_empty() {
                    Ok(true)
                } else {
                    if timeout > Duration::ZERO {
                        now.set(now.get() + timeout);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Ok(false)
                }
            },
            read_fn: || {
                Ok(events
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or(Event::FocusGained))
            },
        };

        // First step delivers the key edit without running the worker yet.
        super::step_editor_with_source(
            &mut editor,
            &mut size,
            |_, _, _, _, _, _| Ok(()),
            &mut source,
            || now.get(),
        )
        .unwrap();
        assert_eq!(editor.tabs[0].document.text.to_string(), "Xalpha\nbeta\n");
        assert!(!editor.diffs.has_pending());
        assert_eq!(editor.tabs[0].diff.current().mark_at(0), None);

        // Step until the debounce expires, the background worker finishes, and
        // the draw callback observes the applied diff marker.
        let mut saw_modified_in_draw = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !saw_modified_in_draw {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for debounced background diff update"
            );
            super::step_editor_with_source(
                &mut editor,
                &mut size,
                |ed, page, top, width, height, _| {
                    let view = ed.sidebar_view(page, top, width, height);
                    if view.rows.first().and_then(|r| r.diff) == Some(DiffMark::Modified) {
                        saw_modified_in_draw = true;
                    }
                    Ok(())
                },
                &mut source,
                || now.get(),
            )
            .unwrap();
            now.set(now.get() + DIFF_DEBOUNCE);
        }
        assert_eq!(
            editor.tabs[0].diff.current().mark_at(0),
            Some(DiffMark::Modified)
        );
        assert_eq!(editor.tabs[0].diff.current().mark_at(1), None);
    }

    #[test]
    fn status_messages_revert_to_default_ribbon_after_timeout_while_prompts_persist() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "hello world\n").unwrap();

        let mut editor = crate::editor::Editor::new(
            vec![Tab::new(
                path.clone(),
                Document::new("hello world\n".into()),
            )],
            false,
        );
        let size = crate::style::Size::new(80, 10);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let events = RefCell::new(VecDeque::new());

        let step = |editor: &mut crate::editor::Editor, draw_cost: Duration| {
            let mut drawn_status = String::new();
            let quit = crate::editor::step_editor(
                editor,
                size,
                |ed, page, _top, _w, _h, _bar| {
                    let link = page.link_at_cursor(ed.tabs[ed.active].selection.cursor);
                    drawn_status = ed.status_for(link);
                    if !draw_cost.is_zero() {
                        clock.set(clock.get() + draw_cost);
                    }
                    Ok(())
                },
                |timeout| {
                    if !events.borrow().is_empty() {
                        return Ok(true);
                    }
                    if !timeout.is_zero() {
                        clock.set(clock.get() + timeout);
                    }
                    Ok(false)
                },
                || Ok(events.borrow_mut().pop_front().expect("queued event")),
                || clock.get(),
            )
            .unwrap();
            assert!(!quit);
            drawn_status
        };

        // 1. Ctrl-S sets "Saved <path>" as pending; even if the command and the
        //    first draw (for example, transmitting Kitty images) take longer
        //    than STATUS_MESSAGE_TIMEOUT, the countdown starts after the draw
        //    finishes and reverts to the default ribbon after a full timeout.
        events.borrow_mut().push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
        )));
        let before_save = step(&mut editor, Duration::ZERO);
        assert!(before_save.contains("^P Commands"));
        assert!(editor.status().starts_with(" Saved "));
        assert_eq!(editor.status_message_deadline(), None);

        let t_draw_start = t0 + super::STATUS_MESSAGE_TIMEOUT + Duration::from_secs(1);
        let draw_cost = super::STATUS_MESSAGE_TIMEOUT + Duration::from_secs(1);
        clock.set(t_draw_start);
        let save_deadline = t_draw_start + draw_cost + super::STATUS_MESSAGE_TIMEOUT;

        // Next step draws "Saved <path>", arms the deadline after draw
        // finishes, and waits for the full timeout to expire.
        let while_saved = step(&mut editor, draw_cost);
        assert!(while_saved.starts_with(" Saved "));
        assert_eq!(clock.get(), save_deadline);
        assert!(editor.message().is_empty());
        assert_eq!(editor.status_message_deadline(), None);
        assert!(editor.status().contains("^P Commands"));

        // 2. Ctrl-A + Ctrl-C sets "Copied"; once displayed, no-op events
        //    (MouseMoved, FocusLost, Resize) preserve the message and keep its
        //    original deadline.
        let t_copy = clock.get();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            80,
            10,
            t_copy,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            80,
            10,
            t_copy,
        );
        assert_eq!(editor.status(), " Copied");
        assert_eq!(editor.status_message_deadline(), None);

        // Display "Copied" while delivering a no-op FocusLost so the deadline
        // is armed at `t_copy` without clearing the message.
        events.borrow_mut().push_back(Event::FocusLost);
        let displayed_copy = step(&mut editor, Duration::ZERO);
        assert_eq!(displayed_copy, " Copied");
        let copy_deadline = t_copy + super::STATUS_MESSAGE_TIMEOUT;
        assert_eq!(editor.status_message_deadline(), Some(copy_deadline));

        let t_mid = t_copy + Duration::from_secs(1);
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 5,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            80,
            10,
            t_mid,
        );
        editor.send(Event::FocusLost, 80, 10, t_mid + Duration::from_millis(500));
        editor.send(
            Event::Resize {
                width: 80,
                height: 10,
                pixels: None,
            },
            80,
            10,
            t_mid + Duration::from_secs(1),
        );
        assert_eq!(editor.status(), " Copied");
        assert_eq!(editor.status_message_deadline(), Some(copy_deadline));

        // Waiting for the remaining timeout clears "Copied".
        clock.set(t_mid + Duration::from_secs(1));
        let while_copied = step(&mut editor, Duration::ZERO);
        assert_eq!(while_copied, " Copied");
        assert_eq!(clock.get(), copy_deadline);
        assert!(editor.status().contains("^P Commands"));

        // 3. Normal user input clears a transient message immediately and
        //    cancels its timeout.
        let t_next = clock.get();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            10,
            t_next,
        );
        events.borrow_mut().push_back(Event::FocusLost);
        let _ = step(&mut editor, Duration::ZERO);
        assert!(editor.status().starts_with(" Saved "));
        assert!(editor.status_message_deadline().is_some());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            80,
            10,
            t_next + Duration::from_millis(500),
        );
        assert!(editor.status().contains("^P Commands"));
        assert_eq!(editor.status_message_deadline(), None);

        // 4. Interactive confirmation and conflict prompts do not time out.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
            80,
            10,
            t_next + Duration::from_secs(1),
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            80,
            10,
            t_next + Duration::from_secs(1),
        );
        assert_eq!(editor.confirm(), Some(super::ConfirmAction::QuitAll));
        assert_eq!(editor.status_message_deadline(), None);
        assert!(!editor.expire_status_message(t_next + Duration::from_secs(60)));
        assert!(editor.status().contains("Press Ctrl-Q again"));

        std::fs::write(&path, "external change\n").unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            80,
            10,
            t_next + Duration::from_secs(2),
        );
        assert!(editor.has_conflict());
        assert_eq!(editor.status_message_deadline(), None);
        assert!(!editor.expire_status_message(t_next + Duration::from_secs(60)));
        assert!(editor.status().contains("Ctrl-O to overwrite"));
    }

    #[test]
    fn save_conflict_ctrl_d_opens_merge_editor_and_saves_undoable_result() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "a\nbase1\nb\nbase2\nc\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(
                path.clone(),
                Document::new("a\nbase1\nb\nbase2\nc\n".into()),
            )],
            false,
        );
        // Edit buffer locally, then write a conflicting disk change.
        editor.replace_active_document_text("a\nbuf1\nb\nbuf2\nc\n".into());
        std::fs::write(&path, "a\ndisk1\nb\ndisk2\nc\n").unwrap();

        let t0 = Instant::now();
        // Ctrl-S detects conflict.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.has_conflict());
        assert!(editor.status().contains("Ctrl-D to merge"));

        // Ctrl-D opens merge editor with both hunks undecided.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_some());

        // Ctrl-S is blocked while hunks remain undecided.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_some());

        // Hunk 0 -> Disk (2), Tab to Hunk 1 -> Buffer (1), Ctrl-S -> Save.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert_eq!(editor.tabs[0].document.source(), "a\ndisk1\nb\nbuf2\nc\n");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "a\ndisk1\nb\nbuf2\nc\n"
        );
        assert!(!editor.tabs[0].document.dirty());

        // Ctrl-Z reverts the merge as a single undoable step.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert_eq!(editor.tabs[0].document.source(), "a\nbuf1\nb\nbuf2\nc\n");
    }

    #[test]
    fn merge_apply_and_save_detects_second_disk_change_without_losing_decisions() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "old\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new("old\n".into()))],
            false,
        );
        editor.replace_active_document_text("buf\n".into());
        std::fs::write(&path, "disk1\n").unwrap();

        let t0 = Instant::now();
        editor.open_diff_against_disk();
        assert!(editor.merge.is_some());

        // Disk changes again while user is reviewing.
        std::fs::write(&path, "disk2\n").unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        // Merge stays open and disk2 was not overwritten.
        assert!(editor.merge.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk2\n");
        let view = editor.merge.as_mut().unwrap().view(100, 24);
        assert!(
            view.notice
                .unwrap()
                .contains("Disk file changed or was removed")
        );

        // Reverting disk back to the original saved baseline (`old\n`) must
        // STILL conflict because the user reviewed `disk1\n`, not `old\n`.
        std::fs::write(&path, "old\n").unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");

        // Deleting the file on disk during review must also conflict rather
        // than recreating it.
        std::fs::remove_file(&path).unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_some());
        assert!(!path.exists());
    }

    #[test]
    fn merge_apply_and_save_honors_format_on_save() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Title\n\nbase\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(
                path.clone(),
                Document::new("# Title\n\nbase\n".into()),
            )],
            false,
        );
        editor.format.on_save = true;
        editor.replace_active_document_text("# Title\n\n*   item\n".into());
        std::fs::write(&path, "# Title\n\n*   disk   item\n").unwrap();

        let t0 = Instant::now();
        editor.open_diff_against_disk();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        let expected = "# Title\n\n- disk item\n";
        assert_eq!(editor.tabs[0].document.source(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);

        // Merging a CRLF disk file into an LF buffer normalizes line endings to
        // the active tab's LF convention.
        std::fs::write(&path, "# Title\r\n\r\n*   crlf   item\r\n").unwrap();
        editor.open_diff_against_disk();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert_eq!(editor.tabs[0].newline, "\n");
        let expected_lf = "# Title\n\n- crlf item\n";
        assert_eq!(editor.tabs[0].document.source(), expected_lf);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected_lf);
    }

    #[test]
    fn multi_hunk_merge_preserves_details_open_in_unchanged_middle_section() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("details.md");
        let base =
            "top old\n\n<details>\n<summary>Info</summary>\n\nbody\n</details>\n\nbottom old\n";
        let disk = "top new line 1\ntop new line \
                    2\n\n<details>\n<summary>Info</summary>\n\nbody\n</details>\n\nbottom new\n";
        std::fs::write(&path, base).unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new(base.into()))],
            false,
        );
        let old_details_offset = base.find("<details>").unwrap();
        editor.tabs[0].details_open.insert(old_details_offset, true);
        let old_cursor = base.find("body").unwrap();
        editor.tabs[0].selection = Selection::at(old_cursor);

        std::fs::write(&path, disk).unwrap();
        let t0 = Instant::now();
        editor.open_diff_against_disk();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        let expected_details_offset = disk.find("<details>").unwrap();
        assert_eq!(
            editor.tabs[0].details_open.get(&expected_details_offset),
            Some(&true)
        );
        // Cursor inside the unchanged middle section shifts cleanly with the
        // inserted lines above it.
        assert_eq!(editor.tabs[0].selection.cursor, disk.find("body").unwrap());
    }

    #[test]
    fn line_ending_only_conflict_preserves_ctrl_o_overwrite_after_ctrl_d() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.md");
        std::fs::write(&path, "one\ntwo\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new("one\ntwo\n".into()))],
            false,
        );
        // Disk changes only line endings from LF to CRLF.
        std::fs::write(&path, "one\r\ntwo\r\n").unwrap();
        let t0 = Instant::now();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.has_conflict());

        // Pressing Ctrl-D keeps the conflict armed so Ctrl-O still overwrites.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert!(editor.has_conflict());
        assert!(editor.status().contains("Only line endings differ"));
        assert!(editor.status().contains("Ctrl-O to overwrite"));

        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(!editor.has_conflict());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn line_edit_deltas_account_for_mixed_line_ending_normalization() {
        let old = crop::Rope::from("a\r\nb\nc\n");
        let new = crop::Rope::from("a\r\nb\r\nchanged\r\n");
        let raw = super::line_edit_deltas(&old, &new);
        let refined = crate::editing::refine_deltas(0, &old.to_string(), &new.to_string(), raw);
        // Verify applying the deltas shifts line 3 (`c` -> `changed`) cleanly.
        let mut cursor = old.to_string().find('c').unwrap();
        for d in refined.iter().rev() {
            cursor = crate::navigation::adjust_offset(
                cursor,
                &(d.start..d.start + d.removed_len),
                d.inserted_len,
            );
        }
        assert_eq!(cursor, new.to_string().find("changed").unwrap());
    }

    #[test]
    fn diff_against_disk_reports_identical_and_unnamed_tabs() {
        use super::Editor;

        let mut untitled = Editor::new(vec![Tab::untitled(Document::untitled())], false);
        untitled.open_diff_against_disk();
        assert!(untitled.merge.is_none());
        assert!(untitled.status().contains("Save file first"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same.md");
        std::fs::write(&path, "hello\n").unwrap();
        let mut editor = Editor::new(vec![Tab::new(path, Document::new("hello\n".into()))], false);
        editor.open_diff_against_disk();
        assert!(editor.merge.is_none());
        assert!(editor.status().contains("matches file on disk"));
    }

    #[test]
    fn apply_merge_to_buffer_stays_dirty_when_result_matches_old_clean_snapshot() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("merge-dirty.md");
        let original = "first\nmiddle\nlast\n";
        std::fs::write(&path, original).unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new(original.into()))],
            false,
        );
        // Edit first line locally while disk changes last line.
        editor.apply_edit(crate::editing::EditOp {
            range: 0..5,
            replacement: "local".into(),
            selection: Selection::at(5),
            deltas: None,
        });
        let disk = "first\nmiddle\ndisk\n";
        std::fs::write(&path, disk).unwrap();

        let t0 = Instant::now();
        editor.open_diff_against_disk();
        assert!(editor.merge.is_some());
        // Hunk 0 (first vs local): choose Disk ("first").
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        // Move to hunk 1 (last vs disk) and choose Buffer ("last").
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        // Apply to buffer without saving. Result equals the original clean
        // snapshot ("first\nmiddle\nlast\n"), which differs from disk.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert_eq!(editor.tabs[0].document.source(), original);
        assert!(editor.tabs[0].document.dirty());
        assert!(editor.status().contains("unsaved"));
    }

    #[test]
    fn apply_merge_to_buffer_stays_dirty_and_protected_when_disk_changes_or_disappears() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let t0 = Instant::now();

        // Case 1: file changes again on disk after choosing all Disk hunks.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("changed.md");
        std::fs::write(&path, "base\n").unwrap();
        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new("base\n".into()))],
            false,
        );
        std::fs::write(&path, "disk v1\n").unwrap();
        editor.open_diff_against_disk();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        // External write happens before applying.
        std::fs::write(&path, "disk v2\n").unwrap();
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_some());
        // Apply to buffer after conflict must stay dirty and protect disk v2.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert_eq!(editor.tabs[0].document.source(), "disk v1\n");
        assert!(editor.tabs[0].document.dirty());
        assert!(editor.status().contains("unsaved"));
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.has_conflict());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk v2\n");

        // Case 2: file is deleted during review after choosing all Disk hunks.
        let path2 = dir.path().join("deleted.md");
        std::fs::write(&path2, "base\n").unwrap();
        let mut editor2 = Editor::new(
            vec![Tab::new(path2.clone(), Document::new("base\n".into()))],
            false,
        );
        std::fs::write(&path2, "disk v1\n").unwrap();
        editor2.open_diff_against_disk();
        editor2.send(
            Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        std::fs::remove_file(&path2).unwrap();
        editor2.send(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor2.merge.is_none());
        assert_eq!(editor2.tabs[0].document.source(), "disk v1\n");
        assert!(editor2.tabs[0].document.dirty());
        assert!(editor2.status().contains("unsaved"));
    }

    #[test]
    fn merge_mouse_selects_side_and_right_click_menu_picks_both_orders() {
        use super::Editor;
        use crate::merge::LayoutMode;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mouse-merge.md");
        std::fs::write(&path, "a\nbase1\nb\nbase2\nc\n").unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(
                path.clone(),
                Document::new("a\nbuf1\nb\nbuf2\nc\n".into()),
            )],
            false,
        );
        std::fs::write(&path, "a\ndisk1\nb\ndisk2\nc\n").unwrap();

        let t0 = Instant::now();
        editor.open_diff_against_disk();
        let (divider_x, hunk0_y, hunk1_y) = {
            let merge = editor.merge.as_mut().unwrap();
            let view = merge.view(100, 24);
            let LayoutMode::SideBySide { divider_x, .. } = view.layout.mode else {
                panic!("expected side-by-side");
            };
            let hdr = view.layout.header_rows(24);
            let scroll = view.scroll;
            (
                divider_x,
                hdr + (view.layout.hunk_first_row[0] + 1 - scroll) as u16,
                hdr + (view.layout.hunk_first_row[1] + 1 - scroll) as u16,
            )
        };

        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        // Left-click Buffer side of hunk 0 to select Buffer.
        editor.send(
            mouse(MouseEventKind::Down(MouseButton::Left), 5, hunk0_y),
            100,
            24,
            t0,
        );

        // Right-click hunk 1 to open the 4-option context menu.
        editor.send(
            mouse(
                MouseEventKind::Down(MouseButton::Right),
                divider_x + 5,
                hunk1_y,
            ),
            100,
            24,
            t0,
        );
        assert!(editor.context_menu.is_merge_hunk_menu());
        let menu_view = editor.visible_context_menu(100, 24).expect("visible menu");
        assert_eq!(menu_view.rows.len(), 4);

        // Hover over row 3 ("Both (Disk First)") and left-click it.
        let target_col = menu_view.rect.x + 2;
        let target_row = menu_view.rect.y + 1 + 3;
        editor.send(
            mouse(MouseEventKind::Moved, target_col, target_row),
            100,
            24,
            t0,
        );
        assert_eq!(
            editor.visible_context_menu(100, 24).unwrap().selected_row,
            3
        );
        editor.send(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                target_col,
                target_row,
            ),
            100,
            24,
            t0,
        );
        assert!(!editor.context_menu.is_open());

        // Right-click hunk 0 and press Esc: closes only the menu, keeps merge
        // open.
        editor.send(
            mouse(MouseEventKind::Down(MouseButton::Right), 5, hunk0_y),
            100,
            24,
            t0,
        );
        assert!(editor.context_menu.is_merge_hunk_menu());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(!editor.context_menu.is_open());
        assert!(editor.merge.is_some());

        // Apply & Save writes Buffer for hunk 0 and Both (Disk First) for hunk
        // 1.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        let expected = "a\nbuf1\nb\ndisk2\nbuf2\nc\n";
        assert_eq!(editor.tabs[0].document.source(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn merge_stage2_preview_formats_preserves_diff_state_toggles_details_and_saves_exact_bytes() {
        use super::Editor;
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.md");
        let base =
            "# Title\n\n<details>\n<summary>Notes</summary>\n\nhidden body\n</details>\n\nold\n";
        std::fs::write(&path, base).unwrap();

        let mut editor = Editor::new(
            vec![Tab::new(path.clone(), Document::new(base.into()))],
            false,
        );
        editor.format.on_save = true;
        // Disk replaces `old` with an unformatted `* item` bullet so
        // `format_on_save` normalizes it to `- item` in Stage 2 preview.
        let disk = base.replace("old\n", "*   disk item\n");
        std::fs::write(&path, &disk).unwrap();

        let t0 = Instant::now();
        editor.open_diff_against_disk();
        assert!(editor.merge.is_some());

        // Enter is blocked while hunk 0 is still undecided.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(!editor.merge.as_ref().unwrap().is_preview());

        // Pick Disk and enter Stage 2 preview via Enter.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        let merge = editor.merge.as_ref().unwrap();
        assert!(merge.is_preview());
        let preview = merge.preview().unwrap();
        assert!(preview.formatted);
        assert!(preview.text.contains("- disk item\n"));
        assert!(!preview.text.contains("*   disk item"));
        let previewed_bytes = preview.text.clone();

        // Click the `<details>` summary row (row 0 = header, row 1 = `# Title`,
        // row 2 = blank, row 3 = `> Notes`) to expand it in preview without
        // mutating the underlying tab's `details_open`.
        let sb_w = editor.sidebar_layout(100).total_width;
        editor.send(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: sb_w + 2,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            100,
            24,
            t0,
        );
        assert!(
            !editor
                .merge
                .as_ref()
                .unwrap()
                .preview()
                .unwrap()
                .details_open
                .is_empty()
        );
        assert!(editor.tabs[0].details_open.is_empty());

        // Press B to return to Stage 1 diff; decisions are preserved.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(!editor.merge.as_ref().unwrap().is_preview());

        // Re-enter preview via `P`. Pressing Enter in Stage 2 must not
        // accidentally save (guards against Enter key repeats from Stage 1);
        // Ctrl-S writes the exact previewed bytes.
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.as_ref().unwrap().is_preview());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.as_ref().unwrap().is_preview());
        editor.send(
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            100,
            24,
            t0,
        );
        assert!(editor.merge.is_none());
        assert_eq!(editor.tabs[0].document.source(), previewed_bytes);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), previewed_bytes);
        assert!(editor.status().contains("Merged, formatted, and saved"));
    }
}
