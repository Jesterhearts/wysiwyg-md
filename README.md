# md-edit

Open a UTF-8 Markdown file with `cargo run --release -- notes.md`. A new file is created on save. If
you leave out the path, the editor opens `untitled.md` in the current directory.

Move inside **bold**, *italic*, _**nested emphasis**_, `inline code`, or ~~strikethrough~~ to reveal
the Markdown delimiters. Move outside to preview the style again. Other syntax, such as links,
lists, and fenced code, keeps its source markers.

## Headings

Type one to six hashes followed by a space. The heading grows as you type the space. The hashes
appear while you edit the line, and the text stays large. Removing the space restores normal size.

The editor probes for Kitty text sizing (OSC 66) at startup. It uses bold text at normal size when
the terminal does not support sizing or the window is too small. Use `--kitty` to force sizing or
`--plain` to skip the probe and use normal size.

## Controls

- Click to place the cursor. Scroll with the mouse wheel.
- Use the arrow keys to move and Home or End to jump within a displayed row.
- Type or paste to insert text. Use Backspace or Delete to remove text.
- Press Ctrl-S to save. Press Ctrl-Q to quit. If you have unsaved edits, press Ctrl-Q again to
  discard them.

The editor parses and lays out the whole file on each input. It is intended for small notes.
