# Architecture

`md-edit` is a Rust workspace with two primary crates: a core terminal editor (`md-edit`) and a
syntax parser library (`md-syntax`). This split keeps all document parsing isolated from editor
state, formatting, layout, and terminal rendering.

## Crates

### `md-edit` (workspace root)

The core editor binary crate. It contains pure editing, presentation, and application logic built on
top of persistent syntax trees produced by `md-syntax`.

Responsibilities:

- Managing text buffers, undo/redo history (storing `O(1)` detached `DocumentTree` snapshots),
  selections, tabs, clipboard access, and file I/O.
- Running editor commands, structural editing actions, search and replace, navigation, and document
  formatting directly against `DocumentTree` Red-Node queries.
- Translating visible `DocumentTree` ranges (`containers_overlapping`, `children_overlapping`,
  `html_in_range`) into display styles, layout, inline media and math previews, spellcheck ranges,
  and terminal output without parallel AST caches.
- Handling theme-independent syntect code-fence highlighting (`SyntaxCache`, keyed by immutable
  green `NodeId`), configuration, command-line options, and interactive UI overlays.

Boundary:

- `md-edit` must not implement custom Markdown or embedded HTML parsing logic. Any feature that
  needs to recognize or interpret document syntax must consume `DocumentTree` queries, ASTs, or
  syntax helpers from `md-syntax`.

### `md-syntax` (`crates/md-syntax`)

The syntax parsing library crate. It owns all Markdown and embedded HTML parsing for the workspace.

Responsibilities:

- Parsing CommonMark, GitHub Flavored Markdown, editor syntax extensions (such as frontmatter, math,
  alerts, footnotes, and extra inline markup), and embedded HTML structures needed by the editor.
- Maintaining the persistent, `Arc`-backed Green-Red `DocumentTree` backed by nested relative-offset
  `SumTree`s (at the document root and inside nested containers such as `BlockQuote`, `List`,
  `ListItem`, `FootnoteDefinition`, and `Table`).
- Applying edits persistently (`DocumentTree::apply_edit`) with structural sharing of untouched
  subtrees, lazy Phase-2 inline resolution cached on immutable green nodes, and lazily cached
  `SumTree`-guided HTML analysis (`html_document`, `details_blocks`, `html_in_range`).
- Providing zero-clone Red-Node views (`SyntaxNode`, `InlineList`, `InlineNode`) with `parent()`,
  `siblings()`, `node_at_offset()`, `covering_node()`, `containers_overlapping()`, and syntax-level
  query helpers (such as `line_containers`, `line_continuation_prefix`, marker inspection, anchor
  generation, and plain-text extraction) so the editor does not re-parse raw Markdown text.

Boundary:

- `md-syntax` has no dependency on `md-edit`, terminal I/O, layout, rendering, or UI state.

A standalone fuzzing crate under `crates/md-syntax/fuzz` (excluded from default workspace builds)
tests parser stability and incremental equivalence independently of the editor.

## Data Flow and Dependency Direction

Dependencies flow in one direction: `md-edit` depends on `md-syntax`, and `md-syntax` knows nothing
about `md-edit`.

```text
Source text and user edits (md-edit)
                |
                v
Persistent Green-Red DocumentTree & HTML analysis (md-syntax)
                |
                v
Zero-clone SyntaxNode / InlineNode & viewport HTML views
                |
                v
Editing, formatting, layout, and rendering (md-edit)
```

Key invariants:

- **Single source of truth for syntax:** Display styling, structural editing, document formatting,
  navigation, and spellcheck filtering all derive structure from `md-syntax` rather than scanning
  Markdown text independently or maintaining shadow AST caches in `md-edit`.
- **Exact source spans:** `md-syntax` stores relative offsets in persistent `SumTree`s and computes
  exact absolute byte ranges on demand so `md-edit` can map between raw text, rendered views, cursor
  positions, and edits without custom re-parsing or manual offset shifting.
- **Reasonable-document HTML assumptions:** `md-syntax` targets normal Markdown documents with
  modest embedded HTML rather than adversarial HTML inputs (such as 200k nested `<div>`s or bizarre
  HTML/Markdown intermixing). HTML analysis is computed lazily once per `DocumentTree` snapshot
  (skipping non-HTML subtrees via `SumTree` flags) and sliced in memory for viewport queries; active
  HTML suppression does not close inside Markdown code blocks, link definitions, or heading
  attribute blocks, and only standard HTML5 raw-text/RCDATA tags (`<script>`, `<style>`, `<iframe>`,
  `<textarea>`, `<title>`) suppress content until their closing tag.
- **Viewport layout assumptions:** Viewport layout uses a generous vertical line margin
  (`2 * height.max(24) + 8`) plus collapsed `<details>` and multiline image expansion rather than
  per-Setext window probes. Intermixed overlapping HTML `<sup>`/`<sub>` and Markdown `^`/`~` spans
  across lines (such as `<sup>x^y</sup>\nw^`) are intentionally unsupported under the
  reasonable-document assumption, so neither viewport layout nor single-line selection queries
  stitch prefix script-precedence chains. Script spans check rendered viewport images
  (`Index::images`) on the fast path and query `has_image_range_in` when a multiline script extends
  beyond the queried viewport (assuming normal documents do not contain multi-thousand-line
  `<sup>`/`<sub>` or `^`/`~` spans).
- **Trusted local images:** `md-edit` only loads local image files (never remote HTTP images) and
  assumes referenced local images are trusted user files rather than adversarial codecs or
  polyglots. Decode memory budgets and file, dimension, or pixel caps are intentionally omitted
  (`Limits::no_limits()`), and JPEG decoding uses `image`'s default non-strict mode (complete local
  JPEGs assumed rather than scanning for trailing EOI markers). Upfront dimension and EXIF
  orientation probing is cached by `FileStamp` so images reserve their true height on first load:
  PNG, JPEG, and GIF use lightweight header scans; SVG/SVGZ uses font-free `usvg::Tree::from_data`
  (no system font scan on the UI thread, accepting full SVG DOM parsing for trusted local SVGs
  instead of fragile root-tag heuristics); and WebP/BMP delegate to `image::ImageReader` with a
  single `exif_metadata()` read and `Limits::no_limits()` (accepting `image-webp`'s animated chunk
  scanning and unbounded EXIF metadata reads on trusted local files). Decoded RGBA canvases use a
  soft LRU cache (visible images are always admitted because a terminal viewport naturally bounds
  how many images fit on screen, offscreen margin images prefetch while soft cache capacity remains,
  and non-visible entries evict after each frame). Decoded canvases and header, math-metric, and
  failure caches use `lru::LruCache::unbounded()` with O(1) tail eviction; header, math, and failure
  caches pause eviction during mouse drag gestures alongside a per-frame filesystem cache of
  resolved paths, file stamps, and transient probe errors. Opening images runs header validation and
  OS launcher handoff synchronously on click, matching URL links.
- **Debounced background sidebar diffs:** Sidebar diff computation (`src/diff.rs`) runs off the UI
  thread on a single lazily spawned FIFO background worker (`md-edit-diff`) after a 150ms debounce
  timeout. The worker thread owns the per-tab cached Git `HEAD` baseline map
  (`TabId -> Option<Rope>`), probing `git cat-file blob HEAD:./<file>` only on initial load,
  `Save As` to a new path, or `Ctrl-R` reload (it intentionally does not poll `.git/HEAD` or refs
  between explicit refreshes). Because debouncing and FIFO execution keep the worker ordered and
  baseline state worker-owned, completed `DiffResponse`s are applied immediately on arrival without
  generation tracking on the UI thread (accepting that saving an untracked file clears markers after
  the normal 150ms debounce). Consistent with the trusted-local-file and reasonable-document posture
  above, `git cat-file blob` runs directly on the background worker thread via `Command::output()`
  (with `GIT_OPTIONAL_LOCKS=0`, `GIT_NO_LAZY_FETCH=1`, and `GIT_TERMINAL_PROMPT=0` to avoid common
  Git stalls) without a nested timeout-supervisor thread or artificial blob-byte/line-count caps.
- **Normalized-line interactive merge view:** Buffer-vs-disk merging (`src/merge.rs`, `src/merge/`)
  compares normalized lines (`\r\n` and `\n` treated equivalently via `RopeLines`, matching the
  sidebar diff) and emits merged output using the active tab's existing newline convention
  (`tab.newline`). Line-ending-only or trailing-newline-only differences are intentionally not
  surfaced as separate merge hunks (use `Ctrl-O` to overwrite or `Ctrl-R` to reload for those).
  Consistent with `md-edit`'s 80x24 minimum terminal size and reasonable-document posture, the merge
  view renders side by side at `>= 80` columns (degrading gracefully below 80) and visualizes tabs,
  trailing spaces, control characters, and UTF-8 BOM (`\u{FEFF}`) with distinct marker styling
  rather than escaping arbitrary invisible Unicode codepoints. Stage 2 (`MergeStage::Preview`)
  reuses `md-edit`'s standard WYSIWYG layout, background sidebar diff (`md-edit-diff`, skipped when
  sidebar diff markers are disabled), and Kitty graphics/text-sizing pipeline with
  `Selection::at(usize::MAX)` so the candidate renders read-only without cursor syntax reveal and
  shows the exact bytes (including `format_on_save`) that saving will write.
- **Lock-free debounced blind-write change caching:** Unsaved document edits (`src/cache.rs`,
  `src/cache/`, `src/editor/cache_ops.rs`, `src/render/recovery.rs`) are cached as plain Markdown
  text under `<cache_dir>/md-edit/changes/<sha256>.md`, keyed on demand by each document's canonical
  normalized path (`cli::startup_path_key`). After a 1-second debounced input timeout
  (`CACHE_DEBOUNCE`), the editor clones an `O(1)` `crop::Rope` snapshot onto a lazily spawned single
  FIFO background worker thread (`md-edit-cache`) using a one-way `mpsc` channel so typing never
  blocks on disk I/O. The worker writes the full document to a unique temporary file in the cache
  directory and atomically replaces the cache entry via `persist`. Both writes and
  save/reload/discard removals flow through the same FIFO channel, while tab-open `load`, modal
  recovery `remove`, and editor exit send a flush barrier so no stale write can race with open or
  cleanup. Writes are intentionally blind without file locking or entry-identity compare-and-delete:
  multiple processes trampling each other's cache is accepted because users expect their most
  recently edited document in the cache, and atomic rename prevents torn or corrupted files.
  Background cache write and cleanup errors are intentionally best-effort and silent (no
  bidirectional worker event channel, deferred warning queues, or exit stderr plumbing); only
  foreground open/delete errors during recovery disable caching for that tab and show a status
  message. Cache files store only raw Markdown text (no serialized editor state), so choosing
  `(R)estore` always starts at the top of the document (byte 0) while preserving the disk baseline
  for undo/redo (recording any line-ending change on the undo entry in `O(1)`). Re-opening a file
  with a cache entry opens a single-layout modal recovery dialog (`44x10` minimum; smaller terminals
  block recovery choices while allowing safe `Ctrl-Q` exit) accepting keyboard and mouse inputs for
  `(R)estore`, `(C)ontinue without caching`, or `(D)elete` and continue. Confirming keys require
  `KeyEventKind::Press`, while the editor intentionally stays on its base Kitty keyboard mode
  (`CSI > 1 u`) with single-step choices and no repeat-cooldown timers (holding a key or
  double-clicking across multiple queued dialogs is an explicitly accepted tradeoff, matching
  `Ctrl-Q`/`Ctrl-W` prompts and non-Kitty terminals). Cleanup on save, reload, undo-to-clean, or
  explicit discard only runs when the tab has written or restored an entry
  (`TabCache::has_entry()`), so untouched tabs and `(C)ontinue without caching` tabs never modify or
  delete existing cache files. Saving to a new target path (`Save As`) removes any owned entry for
  the previous path and probes the new destination so any existing recovery draft is handled via the
  recovery dialog (or disables caching if unreadable) instead of being overwritten by later edits.
  Cache paths are resolved on demand rather than pinned per tab; externally retargeting a symlink on
  disk while open in a tab is an accepted edge case.
- **Source-mapped right-edge scrollbar indicator:** The vertical scrollbar (`src/scrollbar.rs`,
  `src/render/scrollbar.rs`) is a stateless, read-only position indicator (no mouse click or drag
  scrolling) that reserves 1 column on the right edge when enabled and the terminal has at least
  `MIN_CONTENT_WIDTH + 1` columns (leaving that column blank when the document fits on screen so
  editing or toggling folds across the one-screen threshold never triggers text reflow or layout
  oscillation). Short documents whose `total_source_lines(text)` stays within
  `layout::window_margin(height) - 1` (a position-independent guarantee that
  `View::window_with_state` spans the entire document at every scroll position) use exact visual
  cell heights from `page.rows`, so short files with heavy wrapping, scaled headings, or tall images
  still display an accurate thumb without switching coordinate spaces mid-scroll. Larger documents
  map directly to raw source lines via `crop::Rope::line_of_byte` in `O(log N)` with zero caches or
  edit invalidation, reserving the first and last track rows strictly for BOF and EOF when at least
  3 track rows and interior positions exist. Accepting raw source-line proportion across collapsed
  `<details>` blocks, frontmatter, Setext underlines, wrapping, tables, and images keeps the
  indicator stateless and preserves `md-edit`'s `O(viewport)` layout, lazy Phase-2 inline parsing,
  and lazy image probing without drag state machines or fold-map maintenance.

## Placing New Code

- **Put code in `md-syntax`** when it parses Markdown or HTML syntax, interprets delimiters or line
  prefixes, defines syntax tree nodes or structural flags, or extracts structural metadata from raw
  source text.
- **Put code in `md-edit`** when it edits documents, formats syntax trees back to text, computes
  layout, renders to the terminal, manages editor state, or implements user commands using
  `md-syntax` outputs.
- **Extend `md-syntax` first:** If an editor feature needs syntax information that `md-syntax` does
  not yet expose, add that capability to `md-syntax` instead of writing ad-hoc parsing or shadow
  caches in `md-edit`.
