# md-edit

Yet another TUI Markdown editor. What makes this one any different?

- A focus on what-you-see-is-what-you-get. Headings, images, and styling are fully rendered.
- Styled elements remain styled as you edit them.
- Headings are rendered using the kitty text sizing protocol so they appear properly styled rather
  than as simple colored elements.
- Images render inline using the kitty image protocols, allowing for rich document presentation.

<details>

<summary> Functionality </summary>

Open one or more UTF-8 Markdown files with `cargo run --release -- notes.md draft.md`. Each distinct
file opens in a tab, with the first file active. Press Ctrl-N or Ctrl-P to switch tabs.

New files are created on save. If you leave out all paths on a terminal, the editor opens
`untitled.md` in the current directory.

You can also pipe UTF-8 text into standard input, such as `cat notes.md | md-edit`. Use `-` to open
standard input alongside other files, such as `cat notes.md | md-edit - draft.md`. Use `--` before a
filename that starts with `-`. Standard input opens in a `[stdin]` tab that starts clean so you can
close or quit right away for quick viewing. If you edit it, the editor asks before discarding your
changes.

Move inside **bold**, *italic*, _**nested emphasis**_, `inline code`, or ~~strikethrough~~ to reveal
the Markdown delimiters while keeping the style, including on the delimiters. Move outside to hide
the delimiters again. Links and fenced code keep their source markers.

Ordered lists count up from the first number, even if you type `1.` for every item. Each nested list
counts separately. Move the cursor onto a number to edit the original digits. Saving keeps the
numbers you typed.

## Fenced code

Add a language name or file extension after the opening backticks or tildes, for example
```` ```rust ```` or `~~~py`. The editor uses the first word to look up a language in Syntect's
bundled syntax definitions. Colors follow your terminal palette. If the language is missing or
unknown, the code stays plain. If your shell sets `NO_COLOR`, unset it to see syntax colors.

## Tables

Use `:---` to align a column to the left, `:---:` to center it, or `---:` to align it to the right.
Alignment applies to the header and each wrapped line. Columns default to left alignment.

The editor shows each pipe you type between cells as a vertical border. It leaves unfinished rows
open until you type the closing pipe. If a row is too wide, the editor sizes the columns for the
whole table and wraps long cells inside their columns. The borders and line breaks are for display
only. Saving keeps the original Markdown.

The editor keeps the source layout if a quote, list or footnote marker precedes the table on the
same line. It also keeps that layout if aligning the columns would make a fitting table too wide, or
if the separators and the widest character in each column cannot fit together.

## Headings

Type one to six hashes followed by a space. The heading grows as you type the space. The hashes
appear while you edit the line, and the text stays large. Removing the space restores normal size.

The editor probes for Kitty text sizing (OSC 66) at startup. It uses bold text at normal size when
the terminal does not support sizing or the window is too small. Use `--kitty` to force sizing or
`--plain` to skip the probe and use normal size.

## Images

Local PNG, JPEG, GIF, WebP and BMP images render inline using the Kitty graphics protocol when Kitty
mode is active (`--kitty` or detected at startup). Both Markdown images (`![alt](path.png)`) and
HTML `<img>` tags (`<img src="path.png" width="300" />`) are supported. Relative paths start in the
current file's directory.

- Standalone images on their own line render at full aspect ratio with a caption below. Click an
  image or move onto its line to reveal the source above the image while keeping the preview visible
  for live edits. While you edit the path, the preview keeps its height even if the path is
  temporarily incomplete.
- Inline images inside a line of text render on a single row. Click an inline image to place the
  cursor at its start and reveal the source in place; move away to show the image again.
- Double-click an image to select the entire image element. Ctrl-click to open the image in the
  system viewer (or follow the wrapping link for linked images).
- Remote HTTP/HTTPS image URLs are not fetched automatically and appear as clickable placeholders.
  In `--plain` mode or on terminals without Kitty support, images degrade to text placeholders.
  Images inside fenced code, tables and headings keep their raw syntax.

## Links and tabs

- With multiple files open, click a filename in the top row to switch tabs. The active tab is
  highlighted. An asterisk marks unsaved edits. If the tabs do not fit, click `<` or `>` at the edge
  of the row to scroll one tab at a time. Scrolling keeps the current file active.
- Click an underlined Markdown link to follow it. To edit the link, move into it with the arrow keys
  or drag to select text. Shift-click also works if your terminal passes it to the editor.
- Click a footnote reference such as `[^note]` to jump to its definition. Click the `[^note]:`
  marker to return to the first reference.
- Click a file link to open an existing UTF-8 file in the current tab. Relative paths start in the
  current file's directory. Use `#heading-name` to jump to a heading here or in another file.
- Ctrl-click a file link to open a new tab. The editor also opens a new tab if the current file has
  unsaved edits. If the target is already open, the editor switches to its tab.
- Press Ctrl-N or Ctrl-P to switch to the next or previous tab. Press Ctrl-W to close the current
  tab. If it has unsaved edits, press Ctrl-W again to discard them. Closing the last tab quits.
- HTTP, HTTPS and mailto links open in the system's default application.

## Controls

- Click to place the cursor. Drag with the left mouse button to select text. Scroll with the mouse
  wheel.
- Double-click to select a word. Triple-click to select a paragraph, including all lines between
  blank lines. Click the same cell within 400 milliseconds of each previous click.
- Press Ctrl-A to select the whole file, including hidden Markdown markers. Press Esc to clear the
  selection.
- Use the arrow keys to move and Home or End to jump within a displayed row.
- Press Page Up or Page Down to move by a screen. Ctrl-Home and Ctrl-End jump to the start and end
  of the note. Hold Shift to select as you move.
- Press Ctrl-Left or Ctrl-Right to jump to the previous or next word start.
- Hold Shift while moving to extend the selection. Type or paste to replace it. Backspace and Delete
  remove selected text.
- Press Ctrl-F to find text in the current Markdown file. If you selected up to 1,024 bytes on a
  single line, the find bar starts with that text. Type or paste to search as you type. Press Enter,
  Down, or F3 to jump to the next match, and Up, Shift-Enter, or Shift-F3 to jump to the previous
  match. Press Ctrl-T to toggle case-sensitive matching, Ctrl-U to clear the query, or Esc to close
  the find bar and keep the current match selected. After closing the find bar, press F3 or Shift-F3
  to repeat the last search.
- Press Ctrl-Z to undo and Ctrl-Y to redo. Ctrl-Shift-Z also redoes if your terminal sends it
  separately. Consecutive characters count as one edit until you pause for 750 milliseconds, move
  the cursor, or use another command. Each paste, deletion, Enter, or Tab is a separate edit. The
  editor keeps up to 1,000 edits for the current session. Saving keeps the history. Making a new
  edit after undo clears the redo history.
- Press Ctrl-S to save. On a `[stdin]` tab, the bottom bar asks for a file path (pre-filled with
  `untitled.md`). Press Enter to save to that path and switch the tab to that file, or Esc to
  cancel. If the target file already exists or changed on disk, press Ctrl-O to overwrite it or Esc
  to cancel. Moving the cursor, scrolling, or editing also cancels the prompt. If the file changes
  again before you confirm, the editor warns you again.
- If the editor cannot read the file as UTF-8, it stops the save. Move the file aside or fix its
  encoding, then press Ctrl-S again. If a symbolic link points to a missing file, repair the link
  before saving.
- Press Ctrl-Q to quit. If you have unsaved edits, press Ctrl-Q again to discard them in all tabs.

## Large notes

The editor keeps a Markdown index for each open note. Moving, scrolling, selecting and resizing
reuse the index. The editor lays out lines near the cursor or the scrolled view. It includes whole
tables so that columns stay aligned. Very long lines and large tables can still slow down scrolling.

The editor stores text in a rope. While you type in one place, it reparses the edited section and
checks that the next paragraph or heading still starts where expected. It uses top-level paragraphs
and headings after blank lines as boundaries. A single long paragraph, list, table or code block can
still take longer to edit.

The editor can reparse the entire note when you edit another section, change a fence or use
reference links. Undo and redo also rebuild the index. When the edited section grows by more than 16
KiB, the editor rebuilds the index so later edits can use the new paragraph boundaries.

</details>
