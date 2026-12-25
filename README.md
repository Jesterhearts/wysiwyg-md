# md-edit

Yet another TUI Markdown editor. What makes this one any different?

- A focus on what-you-see-is-what-you-get. Headings, images, tables, and styling are fully rendered.
- Styled elements remain styled as you edit them.
- Headings are rendered using the kitty text sizing protocol so they appear properly styled rather
  than as simple colored elements.
- Images render inline using the kitty image protocols, allowing for rich document presentation.

<details>

<summary> Functionality </summary>

## Files and tabs

- Open one or more Markdown files with `md-edit notes.md draft.md`. Each file opens in its own tab.
  Without any paths, the editor opens `untitled.md` in the current directory.
- Pipe text into standard input, such as `cat notes.md | md-edit`, or use `-` to open standard input
  alongside files. Use `--` before a filename that starts with `-`. Standard input opens in a
  `[stdin]` tab that can be closed without a prompt until edited.
- Click a tab in the top bar to switch files, or press Ctrl-N and Ctrl-P. An asterisk marks tabs
  with unsaved edits. When tabs overflow the screen, click `<` or `>` to scroll the tab bar.
- Press Ctrl-S to save. On a `[stdin]` tab, the editor prompts for a filename. If the target file
  already exists or changed on disk, press Ctrl-O to overwrite it or Esc to cancel.
- Press Ctrl-R to reload the current file from disk and refresh all images. If the tab has unsaved
  edits, press Ctrl-R again to discard them.
- Press Ctrl-W to close the current tab, or Ctrl-Q to quit. If there are unsaved edits, press the
  shortcut again to discard them.

## Markdown formatting

- **Inline styles**: Move inside **bold**, *italic*, _**nested emphasis**_, `inline code`, or
  ~~strikethrough~~ to reveal the Markdown delimiters while keeping the style. Move outside to hide
  the delimiters again.
- **Headings**: Type one to six `#` characters followed by a space. The heading grows as you type
  and stays large while you edit the line. Use `--kitty` to force scaled headings and images, or
  `--plain` to disable them.
- **Ordered lists**: Items count up automatically from the first number, even if you type `1.` on
  each line. Nested lists count separately. Move the cursor onto a number to edit the original
  digits. Saving keeps the numbers you typed.
- **Fenced code**: Add a language name or file extension after the opening backticks or tildes (for
  example ```` ```rust ```` or `~~~py`) for syntax highlighting using your terminal palette. Set
  `NO_COLOR` to disable syntax colors.
- **Tables**: Align columns with `:---`, `:---:`, or `---:`. Pipes appear as vertical borders and
  wide cells wrap inside their columns. Saving keeps the original Markdown.
- **Collapsible sections**: HTML `<details>` blocks render with an arrow twisty next to their
  `<summary>` text (or `Details` if no summary is given). Blocks start collapsed unless marked
  `<details open>`. Click the summary row, or press Enter or Space on it, to hide or show the block
  without modifying the file. Shift-click or press Right arrow to reveal and edit the raw tags.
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

## Links and footnotes

- Click an underlined link to follow it. To edit a link instead, Shift-click it, drag to select, or
  move into it with the arrow keys.
- Click a local file link to open it in the current tab, or Ctrl-click to open it in a new tab.
  Links also open in a new tab when the current file has unsaved edits. Use `#heading-name` to jump
  to a heading in the current file or another file.
- Click a footnote reference (`[^note]`) to jump to its definition, and click the definition marker
  (`[^note]:`) to jump back.
- HTTP, HTTPS, and mailto links open in your system's default application.

## Editing, clipboard, and search

- **Mouse**: Click to place the cursor, drag to select (drag to the top or bottom edge of the screen
  to scroll), double-click to select a word, triple-click to select a paragraph, and use the scroll
  wheel to scroll.
- **Navigation**: Use arrow keys, Home and End (within a displayed row), Page Up and Page Down,
  Ctrl-Home and Ctrl-End (start and end of file), and Ctrl-Left or Ctrl-Right to jump by word. Hold
  Shift to extend the selection. Press Ctrl-A to select the whole file, or Esc to clear the
  selection.
- **Copy and paste**: Press Ctrl-C to copy the selected text (including hidden Markdown markers) and
  Ctrl-V to paste. Copy and paste also work in the Find bar and Save As prompt.
- **Find**: Press Ctrl-F to search the current file. Single-line selections prefill the search bar.
  Press Enter, Down, or F3 for the next match, and Up, Shift-Enter, or Shift-F3 for the previous
  match. Press Ctrl-T to toggle case sensitivity, Ctrl-U to clear the query, or Esc to close the
  bar. Press F3 or Shift-F3 after closing to repeat the search.
- **Undo and redo**: Press Ctrl-Z to undo and Ctrl-Y (or Ctrl-Shift-Z) to redo.

</details>
