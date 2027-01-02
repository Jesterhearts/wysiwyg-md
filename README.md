# md-edit

Yet another TUI Markdown editor. What makes this one any different?

- A focus on what-you-see-is-what-you-get. Headings, images, tables, and styling are fully rendered.
- Styled elements remain styled as you edit them.
- Headings, superscripts, and subscripts use the Kitty text sizing protocol so they appear properly
  sized and positioned rather than as simple colored elements.
- Images render inline using the kitty image protocols, allowing for rich document presentation.

> [!NOTE]
> This targets modern terminal emulators such as term41, Kitty, and Ghostty for rich presentation
> and requires modern input protocols (Kitty keyboard, SGR mouse, bracketed paste, and in-band
> resize). Use `--plain` to disable rich presentation on compatible emulators; other emulators
> should use another program.

<details>

<summary> Functionality </summary>

## Files and tabs

- Open one or more Markdown files with `md-edit notes.md draft.md`. Each file opens in its own tab.
  Without any paths, the editor opens `untitled.md` in the current directory. The terminal title
  updates to `Editing <filename>` for the active tab (with a trailing `*` when the document has
  unsaved edits) and restores (or clears, if the terminal has no title stack) when the editor exits.
- Pipe text into standard input, such as `cat notes.md | md-edit`, or use `-` to open standard input
  alongside files. Use `--` before a filename that starts with `-`. Standard input opens in a
  `[stdin]` tab that can be closed without a prompt until edited.
- Click a tab in the top bar to switch files, or press Ctrl-N, Ctrl-Tab, or Ctrl-PageDown for the
  next tab and Ctrl-Shift-Tab or Ctrl-PageUp for the previous tab. Press Ctrl-T to open a new
  untitled tab, or Ctrl-O to open a file from disk (press Tab in the Open or Save As prompt to
  complete paths). An asterisk marks tabs with unsaved edits. When tabs overflow the screen, click
  `<` or `>` to scroll the tab bar.
- Press Ctrl-S to save, or Ctrl-Shift-S (fallback: Alt-S or F12) to save under a new filename. On an
  unnamed tab, Ctrl-S prompts for a filename. If the target file already exists or changed on disk,
  press Ctrl-O to overwrite it or Esc to cancel.
- Press Ctrl-R to reload the current file from disk and refresh all images. If the tab has unsaved
  edits, press Ctrl-R again to discard them.
- Press Ctrl-W to close the current tab, or Ctrl-Q to quit. If there are unsaved edits, press the
  shortcut again to discard them.
- **In-progress changes caching**: Unsaved edits for files with a path are cached automatically in
  `md-edit/changes/` inside your platform cache directory after a short pause in typing. Saving,
  reloading, undoing back to the saved state, or explicitly discarding a tab removes its cache
  entry. If you re-open a file that still has cached changes (for example after an unexpected exit
  or while another instance has unsaved edits), a dialog prompts you with keyboard and mouse options
  to **(R)estore** the cached document, **(C)ontinue without caching** (leaving the cache file
  untouched), or **(D)elete** the cached document and continue.

## Markdown formatting

- **Inline styles**: Move inside **bold** (`**text**`, `<b>`, `<strong>`), *italic* (`*text*`,
  `<i>`, `<em>`), _**nested emphasis**_, `inline code` (`` `code` ``, `<code>`, `<kbd>`, `<tt>`,
  `<samp>`), ~~strikethrough~~ (`~~text~~`, `<s>`, `<del>`, `<strike>`), underline (`++text++`,
  `<ins>`), highlight (`==text==`, `<mark>`), `<small>` (dimmed), or `<span>` to reveal the Markdown
  delimiters or HTML tags while keeping the style. Move outside to hide them again. Use Ctrl-B
  (bold), Ctrl-I or Alt-I (italic), Ctrl-E (inline code), and Ctrl-K (link) to toggle or insert
  formatting around the cursor or selection.
- **HTML layout, alignment, colors, and breaks**: GitHub-allowed HTML containers (`<p>`, `<div>`,
  `<figure>`, `<figcaption>`) and standalone headings (`<h1>` through `<h6>`) support `align`
  (`left`, `center`, `right`) and `color` (named CSS colors and `#rgb`/`#rrggbb` hex values). HTML
  images (`<img>`) support `align` (`left`, `center`, `right`). Inline HTML formatting tags,
  `<span>`, `<small>`, inline headings, and links (`<a>`) support `color`. Standalone container tags
  hide when the cursor leaves their lines and reveal when moving onto them with Up or Down arrows
  (containers starting on the first line also reveal while on row 0). HTML `<br>` tags break lines
  in prose and table cells. Tags and attributes that GitHub's sanitizer strips (such as `<center>`,
  `<font>`, `<u>`, `<section>`, `bgcolor`, and inline CSS `style`) stay as plain text.
- **Superscript and subscript**: Use `^sup^` or `<sup>sup</sup>` for superscript and `~sub~` or
  `<sub>sub</sub>` for subscript. Terminals with Kitty text sizing support render the text smaller
  and shifted up or down, hiding the delimiters when the cursor is outside. In `--plain` mode or
  terminals without text sizing support, the delimiters stay visible so the markup stays clear.
- **Escapes, hard line breaks, and HTML entities**: Backslash escapes (`\*`, `\|`), trailing
  backslash hard line breaks (`\` at the end of a line), and single-grapheme HTML character entities
  (`&amp;`, `&mdash;`, `&#x27;`, in both Markdown and HTML blocks) render cleanly when the cursor is
  outside and reveal the raw source when editing.
- **Headings**: Type one to six `#` characters followed by a space (optional trailing `{#id .class}`
  attributes hide when the cursor leaves the line), underline text with `===` or `---` (Setext H1
  and H2), write standalone HTML headings (`<h1>` through `<h6>`), or press Ctrl-1 through Ctrl-6
  (or Alt-1 through Alt-6) to toggle a heading level on the current line. Headings grow as you type
  and stay large while you edit the line; inline HTML heading tags render as bold. Use `--kitty` to
  force scaled headings, scripts, and images, or `--plain` to disable them.
- **Lists and task lists**: Ordered lists count up automatically from the first number, even if you
  type `1.` on each line. Unordered bullets render with nested bullet glyphs when the cursor is
  outside the marker. Task list checkboxes (`- [ ]`, `- [x]`, `- [~]` or `- [/]` for partial, and
  `- [-]` for canceled) render as colored checkboxes; click a checkbox or press Space on it to
  toggle its state (`[ ]` or partial to `[x]`, `[x]` or canceled to `[ ]`), or Alt-click or arrow
  inside to edit the raw brackets. Pressing Enter continues lists and blockquotes; ordered lists
  repeat the `1.` auto-number syntax when the list uses it (or has a single item starting with
  `1.`), and increment otherwise. Pressing Enter before a list marker inside list text (such as
  `- [ ] `) moves that marker to the next list item without duplicating the current list's prefix.
  Pressing Enter on an empty list item continues the previous list item with matching indentation,
  and pressing Enter a third time restores the cursor to the beginning of the line (or enclosing
  blockquote prefix); pressing Enter on an empty blockquote or first empty list item clears the
  prefix. Press Tab or Shift-Tab on list lines to indent or outdent them. Pasting a list item of the
  same type (bullet into bullet or ordered into ordered) into an empty list entry replaces the empty
  item while keeping its indentation and enclosing blockquote prefix. Saving keeps your original
  Markdown.
- **Blockquotes, callouts, and rules**: Blockquotes render with vertical bars, and GitHub alerts
  (`> [!NOTE]`, `> [!TIP]`, `> [!IMPORTANT]`, `> [!WARNING]`, `> [!CAUTION]`) color their bars and
  bold header labels. Horizontal rules (`---`, `***`, `___`, or standalone `<hr>`) draw across the
  line width until the cursor moves onto them.
- **Frontmatter**: A leading YAML (`--- ... ---`) or TOML (`+++ ... +++`) metadata block renders as
  a collapsible `Frontmatter` section with syntax highlighting when expanded.
- **Fenced code**: Add a language name or file extension after the opening backticks or tildes (for
  example ```` ```rust ```` or `~~~py`) for syntax highlighting using your terminal palette. Set
  `NO_COLOR` to disable syntax colors.
- **Tables**: Align columns with `:---`, `:---:`, or `---:`. Pipes appear as vertical borders and
  wide cells wrap inside their columns. Saving keeps the original Markdown.
- **Collapsible sections**: HTML `<details>` blocks render with an arrow twisty next to their
  `<summary>` text (or `Details` if no summary is given). Blocks start collapsed unless marked
  `<details open>`. Click the summary row, or press Enter or Space on it, to hide or show the block
  without modifying the file. Alt-click or press Right arrow to reveal and edit the raw tags.
  Searching or jumping to a heading inside a collapsed block expands it automatically.

## Images

Local PNG, JPEG, GIF, WebP, BMP, and SVG images render in terminals with Kitty graphics support.
Both Markdown (`![alt](path.png)`) and HTML (`<img src="path.png" width="300" />`) syntax work.
Relative paths start in the current file's directory.

- Standalone images render at full aspect ratio with a caption below. Click an image or move onto
  its line to edit the source while keeping the preview visible.
- Inline images render on a single text row. Click an inline image to reveal and edit its source in
  place, and move away to show the image again.
- Double-click an image to select the entire image element. Ctrl-click to open the image in your
  system viewer, or to follow a wrapping link.
- Images stay cached while you edit. Press Ctrl-R to reload the document and refresh images if they
  changed on disk.
- Remote HTTP and HTTPS image URLs appear as clickable placeholders. In `--plain` mode or terminals
  without Kitty graphics, images appear as text placeholders.

## Math equations

Inline math (`$E = mc^2$`) and display math blocks (`$$ ... $$`) render as SVG graphics in terminals
with Kitty graphics support. The editor probes your terminal's dark or light theme on startup and
renders equation text to match.

- Inline equations (`$...$`) render on a single text row aligned with surrounding text. Click an
  equation or move the cursor inside it to reveal and edit the LaTeX source, then move away to
  render it again.
- Standalone display math blocks (`$$...$$`, single-line or multi-line) render across multiple rows.
  Click or move onto the block to edit the LaTeX source while keeping a live preview below it.
- Invalid LaTeX displays an inline error notice without jumping the viewport while you edit.
- In `--plain` mode or terminals without Kitty graphics, equations render as colored text with `$`
  and `$$` delimiters hidden until the cursor enters them.

## Links and footnotes

- Markdown links (`[label](url)`), angle-bracket autolinks (`<https://example.com>`,
  `<user@example.com>`), and HTML links (`<a href="...">text</a>`) hide their link syntax when the
  cursor is outside and reveal it when editing inside. Moving the cursor onto a link previews its
  target in the status bar. Bare URLs in plain text are not auto-detected as links.
- Click an underlined link in display mode to follow it. To edit a link instead, Alt-click it, drag
  to select, or move into it with the arrow keys. While editing inside a link, clicking moves the
  cursor instead of following it; Ctrl-click still opens it in a new tab.
- Click a local file link to open it in the current tab, or Ctrl-click to open it in a new tab.
  Links also open in a new tab when the current file has unsaved edits. Use `#heading-name` to jump
  to a Markdown or HTML heading (by explicit `#id` or heading slug) in the current file or another
  file.
- Click a footnote reference (`[^note]`) to jump to its definition, and click the definition marker
  (`[^note]:`) to jump back.
- HTTP, HTTPS, and mailto links open in your system's default application.

## Editing, clipboard, and search

- **Mouse**: Click to place the cursor, Shift-click to select between the cursor and the clicked
  cell, drag to select (drag to the top or bottom edge of the screen to scroll), double-click to
  select a word (drag after double-clicking to extend by word), triple-click to select a paragraph,
  list item, or table cell, right-click to open a context menu (Copy, Cut, Paste, and style toggles
  whenever text is selected; otherwise spelling suggestions on a misspelled word, or Paste, Save,
  Undo, and Redo anywhere else in the document), use the scroll wheel to scroll, and click the mouse
  Back or Forward buttons to move through navigation history.
- **Navigation**: Use arrow keys, Home and End (within a displayed row), Page Up and Page Down,
  Ctrl-Home and Ctrl-End (start and end of file), and Ctrl-Left or Ctrl-Right to jump by word. Press
  Alt-Left and Alt-Right (or the mouse Back and Forward buttons) to move back and forward through
  cursor and file navigation history. Hold Shift to extend the selection. Press Ctrl-A to select the
  whole file, or Esc to clear the selection.
- **Word deletion**: Press Ctrl-Backspace or Ctrl-Delete to delete a word backward or forward (also
  works in the Find, Replace, Open, and Save As bars).
- **Copy, cut, and paste**: Press Ctrl-C to copy, Ctrl-X to cut (including hidden Markdown markers),
  and Ctrl-V to paste. Copy, cut, and paste also work in the Find, Replace, Open, and Save As bars.
- **Find and replace**: Press Ctrl-F to search the current file, or Ctrl-H to open Find and Replace.
  Single-line selections prefill the search bar. Press Enter, Down, or F3 for the next match, and
  Up, Shift-Enter, or Shift-F3 for the previous match. In Replace mode, press Tab to switch between
  Find and Replace, Enter in the Replace field to replace the current match, or Ctrl-L to replace
  all matches in one undoable step. Press Ctrl-T to toggle case sensitivity, Ctrl-U to clear the
  active field, or Esc to close the bar. Press F3 or Shift-F3 after closing to repeat the search.
- **Centered prose mode**: Press F8 to toggle centered prose mode on or off, or start with
  `--centered` (or `--no-centered` to override your config file) and `--line-wrap COLS`. Prose
  (paragraphs, headings, lists, blockquotes, horizontal rules, and collapsible section headers)
  wraps to the configured column width and centers in the terminal. Wide tables, code blocks, and
  standalone images or display math blocks expand up to the terminal width and center when wider
  than the prose column (very large code blocks over 16 KB use full terminal width).
- **Sidebar**: Press F6 to toggle the left sidebar on or off, or start with `--sidebar` /
  `--no-sidebar`, `--sidebar-line-numbers` / `--no-sidebar-line-numbers`, and `--sidebar-diff` /
  `--no-sidebar-diff`. The sidebar shows right-aligned source line numbers (highlighting the active
  line and leaving wrapped continuations blank) and live diff indicators (`+` green for added lines,
  `-` red for deleted lines, `~` yellow for modified lines, comparing against Git `HEAD` for tracked
  files, refreshed on Ctrl-R reload, and against the last saved state otherwise). It automatically
  hides when the terminal is too narrow. You can also toggle the sidebar and each indicator from the
  Ctrl-P command palette.
- **Scrollbar**: A right-edge vertical scrollbar indicator (shaded track with a solid thumb) shows
  your position in documents that overflow the viewport, and stays blank when the whole document
  fits on screen. Start with `--scrollbar` / `--no-scrollbar`, set `scrollbar = false` in
  `config.toml`, or toggle **Config: Scrollbar** in the Ctrl-P command palette.
- **Spellcheck**: Misspelled words in prose, headings, lists, blockquotes, tables, and link text
  appear with a red curly underline (or a red underline in `--plain` mode). Code blocks, inline
  code, `<kbd>` tags, YAML and TOML frontmatter, math equations, HTML tags, URLs, emails, and
  technical identifiers are skipped.
  - Right-click a misspelled word, or press Alt-. with the cursor on it, to open the suggestions
    menu. Choose a suggestion to replace the word (undoable with Ctrl-Z), add the word to your
    personal dictionary (`md-edit/dictionary.txt` in your config directory), or ignore it for the
    current session.
  - Press F7 to toggle spellchecking on or off, or start with `--no-spell` (or `--spell` to override
    your config file).
  - Uses a system Hunspell dictionary matching your locale (or `--lang LANG`) when installed, and
    falls back to a built-in English dictionary.
- **Document formatting**: Format the current Markdown buffer to match `mdformat` (preserving GFM
  tables, task lists, strikethrough, `md-edit` extensions, block-level HTML blocks, and verbatim
  HTML entities in prose; inline HTML tags inside paragraphs are formatted as normal Markdown prose,
  matching `mdformat`) from the Ctrl-P command palette using **Format: Format Document** (uses the
  configured default width, 100 characters if unspecified) or **Format: Format Document to Width**
  (prompts for a one-time wrap width). Enable automatic formatting on save with
  `format_on_save = true` in `config.toml`, `--format-on-save` (or `--no-format-on-save`), or
  **Config: Format on Save** in the command palette, and set the default width with `format_width`,
  `--format-width COLS`, or **Config: Format Width**. Formatting is undoable with Ctrl-Z.
- **Command palette**: Press Ctrl-P to open a searchable command palette. Type to fuzzy-filter
  editor actions (files, tabs, search, formatting, navigation, and help) and session configuration
  options (`centered`, `line_wrap`, `sidebar`, `sidebar_line_numbers`, `sidebar_diff`, `scrollbar`,
  `format_on_save`, `format_width`, `spellcheck`, `lang`, `kitty` mode, `theme`, and
  `theme_background`). Use Up/Down, Tab, Page Up/Page Down, or the mouse wheel to move through
  matches, Enter or click to run an item, and Esc or Ctrl-P to close.
- **Themes**: Import Helix `.toml` color themes (including `[palette]` definitions, nested scope
  tables, and `inherits`). Place theme files in `md-edit/themes/` inside your platform configuration
  directory; `md-edit` also falls back to `helix/themes/` in the same configuration directory. Set
  `theme` for a fixed theme, or set `theme_dark` and `theme_light` to select a theme automatically
  from the terminal's startup dark or light mode probe. Set `theme_background = false` (or
  `--no-theme-background`) to keep your terminal's background and transparency instead of painting
  the theme's canvas background. Use `--theme NAME` on the command line or **Config: Theme** and
  **Config: Theme Background** in the Ctrl-P command palette to change themes for the current
  session.
- **Undo and redo**: Press Ctrl-Z to undo and Ctrl-Y (or Ctrl-Shift-Z) to redo.
- **Interactive diff and merge**: When a file changes on disk while open, press Ctrl-D at the save
  conflict prompt (or run **File: Diff Against Disk** from the Ctrl-P command palette at any time)
  to open a two-stage merge view:
  - **Stage 1 (Diff and merge)**: Shows buffer and disk side by side (or unified below 80 columns)
    with added and removed row tinting, word-level intraline highlights, and collapsible unchanged
    sections. Every hunk starts undecided so nothing is applied until you review it. Press `1`-`4`
    (or `!`/`@` for all hunks), left-click a side to pick Buffer or Disk, or right-click a hunk to
    open a 4-option menu (`Buffer`, `Disk`, `Both (Buffer First)`, `Both (Disk First)`). Click a
    collapsed section bar (or press `[`/`]` and `f`/`F`) to expand or collapse unchanged lines.
  - **Stage 2 (Rendered preview)**: Once all hunks are decided, press Enter or `P` to inspect the
    merged document in full WYSIWYG mode (including headings, images, math, collapsible `<details>`
    and frontmatter, sidebar diff indicators, and `format_on_save` formatting when enabled). Press
    `B`, Backspace, or Esc to return to the diff with your decisions and folds intact, Ctrl-S to
    apply and save, or `A` to apply the merge to the buffer as a single undoable edit.
- **Shortcut help**: Press F1 at any time to open the keyboard shortcut cheat sheet. Scroll with the
  arrow keys, Page Up and Page Down, Home and End, or the mouse wheel, and press F1, Esc, or `q` to
  close it.

## Configuration

`md-edit` reads optional TOML settings from `md-edit/config.toml` in your platform configuration
directory:

- Linux: `$XDG_CONFIG_HOME/md-edit/config.toml` or `~/.config/md-edit/config.toml`
- macOS: `~/Library/Application Support/md-edit/config.toml`
- Windows: `%APPDATA%\md-edit\config.toml`

If the file does not exist, built-in defaults are used. Command-line flags override values from
`config.toml`. You can also change any of these options for the current session from the Ctrl-P
command palette without editing `config.toml`.

```toml
# Enable centered prose mode on startup (default: false)
centered = true

# Prose wrap width in columns for centered mode (default: 80, minimum: 1)
line_wrap = 80

# Automatically format the document on save using mdformat rules (default: false)
format_on_save = false

# Default wrap width in characters for document formatting (default: 100, minimum: 1)
format_width = 100

# Enable spellchecking on startup (default: true)
spellcheck = true

# Override the spellcheck dictionary language (default: system locale)
# lang = "en_US"

# Override Kitty terminal features: true = --kitty, false = --plain (omit to auto-detect)
# kitty = true

# Helix theme name (resolved from md-edit/themes/ then helix/themes/)
# theme = "catppuccin_mocha"

# Optional dark/light themes chosen from the terminal's startup dark/light mode probe
# (override `theme` when set; use "default" for the built-in ANSI colors)
# theme_dark = "catppuccin_mocha"
# theme_light = "catppuccin_latte"

# Paint the theme's canvas and popup background colors (default: true; set false for terminal background)
# theme_background = true

# Show the left sidebar gutter on startup (default: true)
sidebar = true

# Show source line numbers inside the sidebar (default: true)
sidebar_line_numbers = true

# Show diff indicators (+, -, ~) inside the sidebar (default: true)
sidebar_diff = true

# Show the right-edge vertical scrollbar indicator on startup (default: true)
scrollbar = true
```

</details>
