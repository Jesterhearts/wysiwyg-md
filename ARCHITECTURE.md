# Architecture

`md-edit` is a terminal WYSIWYG Markdown editor organized as a Rust workspace with two primary
crates: the editor application (`md-edit`) and the syntax parser library (`md-syntax`). Separating
parsing from the editor keeps document syntax rules isolated from editor state, layout, background
workers, and terminal rendering.

A standalone fuzzing crate for `md-syntax`, excluded from default workspace builds, tests parser
stability and incremental parsing equivalence independently of the editor.

## Crates and Boundaries

### `md-edit` (editor application)

The binary crate owns all editing, presentation, background work, and application state built on top
of syntax trees from `md-syntax`.

Responsibilities:

- Managing multi-tab document state, rope-backed text buffers, undo and redo history, selections,
  clipboard access, configuration, themes, and file I/O.
- Implementing editing commands, structural Markdown editing, document formatting, search and
  replace, navigation, spellchecking, interactive buffer-vs-disk merging, and UI overlays (command
  palette, help, context menus, and dialogs).
- Translating visible syntax tree ranges into styled text, viewport layout, code-fence highlighting,
  local image and math previews, sidebar indicators, and terminal output.
- Running background workers for non-blocking diffing, media decoding, and unsaved-change caching.

Boundary:

- `md-edit` must not implement custom Markdown or embedded HTML parsing. Any feature that needs to
  recognize or interpret document syntax must query `md-syntax`.

### `md-syntax` (parser library)

The library crate owns all Markdown and embedded HTML parsing for the workspace.

Responsibilities:

- Parsing CommonMark, GitHub Flavored Markdown, editor syntax extensions (such as frontmatter, math,
  alerts, footnotes, and extra inline markup), and supported embedded HTML structures.
- Maintaining a persistent, incrementally updated syntax tree with structural sharing,
  relative-offset storage, lazy inline parsing, and lazy HTML analysis.
- Providing lightweight tree views and syntax-level queries (such as block and inline traversal,
  offset lookups, container prefixes, marker inspection, anchor generation, and plain-text
  extraction) so the editor never re-parses raw Markdown text.

Boundary:

- `md-syntax` has no dependency on `md-edit`, terminal I/O, layout, rendering, or UI state.

## High-Level Data Flow

Dependencies flow strictly in one direction: `md-edit` depends on `md-syntax`, and `md-syntax` knows
nothing about `md-edit`.

```text
Terminal input and file I/O (md-edit)
                |
                v
Document buffers and editor state (md-edit)
                |
                v
Incremental syntax tree and HTML analysis (md-syntax)
                |
                v
Viewport queries, layout, and styling (md-edit)
                |
                v
Terminal rendering and rich media output (md-edit)
```

On each edit, the editor updates the document text and applies the change incrementally to the
syntax tree. Only the visible viewport (plus a modest margin) is queried, styled, and laid out for
rendering. Background workers handle ongoing tasks such as diffing, media decoding, and
unsaved-change caching so slow work does not block typing or scrolling.

## Core Subsystems

### Syntax engine (`md-syntax`)

`md-syntax` uses an immutable, persistent syntax tree with relative offsets inside nested block
containers. Untouched subtrees are shared across edits and undo snapshots. Inline syntax and
embedded HTML analysis are computed lazily on demand so edits remain fast even in large documents.

### Document and editing core (`md-edit`)

Each open tab pairs a rope text buffer with its current persistent syntax tree. Because both support
cheap immutable snapshots, undo and redo history stores full document states without copying the
text or re-parsing. Structural editing commands and the document formatter read structure directly
from the syntax tree.

When a file changes on disk while open, an interactive merge view lets the user compare buffer and
disk changes side by side, choose how to resolve each hunk (keeping the buffer, disk, or both in
either order), and view a read-only preview of the merged document through the normal WYSIWYG
rendering pipeline before saving.

### Layout, presentation, and terminal I/O (`md-edit`)

Layout operates on a vertical window around the active scroll position rather than laying out the
whole file. Within that window, the editor resolves inline styling, syntax-highlighted code blocks,
spellcheck ranges, collapsible HTML sections, tables, and inline media.

Rendering is cursor-aware: Markdown and HTML markers hide when the cursor moves away and reappear
while editing. The terminal layer probes capabilities at startup and uses Kitty graphics and text
sizing protocols when available (for scaled headings, superscripts, subscripts, images, and rendered
math), falling back cleanly to plain text presentation otherwise. A stateless, read-only scrollbar
indicator shows scroll position without maintaining a full-document layout cache.

### Background workers (`md-edit`)

While explicit file open, reload, and save operations run synchronously, ongoing work that should
not stall typing or scrolling runs on background worker threads:

- **Diff worker**: Receives debounced immutable text snapshots from the editor and computes line
  diffs for sidebar change markers against the Git `HEAD` baseline (refreshed on open, reload, or
  path change), falling back to the document's last saved state for untracked files or when no Git
  baseline is available.
- **Media worker**: Decodes local images and renders math previews asynchronously, prioritizing
  visible items over offscreen margin prefetches and caching results in memory so scrolling and
  editing stay responsive.
- **Change cache worker**: Receives debounced immutable text snapshots from the editor and writes
  plain-text recovery files to the local cache directory using atomic file replacement, allowing
  users to restore unsaved work after an unexpected exit.

## Design Principles and Posture

- **Single source of truth for syntax**: Styling, editing, formatting, navigation, and spellcheck
  filtering all derive document structure from `md-syntax`. `md-edit` avoids shadow AST caches and
  ad-hoc Markdown or HTML scanning.
- **Exact source spans**: Relative-offset persistent trees allow fast incremental edits and exact
  byte-range mapping between raw source text, rendered views, cursor positions, and edits.
- **Viewport-first performance**: Layout, inline parsing, HTML slicing, media decoding, and scroll
  tracking avoid whole-document work on every edit so large files stay responsive.
- **Reasonable-document posture**: Both crates target normal user-authored Markdown documents rather
  than adversarial inputs (such as pathologically nested HTML or complex cross-line syntax
  intermixing). This keeps viewport layout, HTML analysis, and display rules simple and fast. For
  example, the merge view highlights common invisible characters (tabs, trailing spaces, control
  characters, and UTF-8 BOM) rather than trying to escape every invisible Unicode codepoint.
- **Trusted local files**: Images are loaded only from local paths (never remote URLs) and treated
  as trusted user files, so header probing and decoding avoid defensive sandboxing or artificial
  size limits. Likewise, Git baseline lookups run directly on the background diff worker without
  nested timeout supervisors or artificial size caps.
- **Normalized line comparisons**: Sidebar diffs and interactive merges normalize line endings when
  comparing text so line-ending differences do not create separate hunks, while preserving the
  active tab's newline convention on output.
- **Simple, non-blocking background coordination**: The editor debounces diff and unsaved-change
  cache submissions before sending immutable text snapshots to FIFO worker queues, while media
  decoding uses a visibility-prioritized queue that reprioritizes pending work as the viewport
  changes. Unsaved-change caching uses best-effort atomic writes without cross-process locks,
  keeping typing non-blocking and recovery straightforward.

## Where to Put New Code

- **Put code in `md-syntax`** when it parses Markdown or embedded HTML, interprets delimiters or
  line prefixes, defines syntax tree structure, or extracts structural metadata from source text.
- **Put code in `md-edit`** when it manages editor state, edits documents, formats syntax trees back
  to text, computes layout, runs background tasks, or renders to the terminal.
- **Extend `md-syntax` first**: If an editor feature needs syntax information that `md-syntax` does
  not yet expose, add that capability to `md-syntax` instead of writing ad-hoc parsing or shadow
  caches in `md-edit`.
