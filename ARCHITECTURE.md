# Architecture

`md-edit` is a Rust workspace with two primary crates: a core terminal editor (`md-edit`) and a
syntax parser library (`md-syntax`). This split keeps all document parsing isolated from editor
state, formatting, layout, and terminal rendering.

## Crates

### `md-edit` (workspace root)

The core editor binary crate. It contains pure editing, presentation, and application logic built on
top of ASTs produced by `md-syntax`.

Responsibilities:

- Managing text buffers, undo/redo history, selections, tabs, clipboard access, and file I/O.
- Running editor commands, structural editing actions, search and replace, navigation, and document
  formatting.
- Translating `md-syntax` ASTs into display styles, layout, inline media and math previews,
  spellcheck ranges, and terminal output.
- Handling configuration, command-line options, and interactive UI overlays.

Boundary:

- `md-edit` must not implement custom Markdown or embedded HTML parsing logic. Any feature that
  needs to recognize or interpret document syntax must consume ASTs or syntax helpers from
  `md-syntax`.

### `md-syntax` (`crates/md-syntax`)

The syntax parsing library crate. It owns all Markdown and embedded HTML parsing for the workspace.

Responsibilities:

- Parsing CommonMark, GitHub Flavored Markdown, editor syntax extensions (such as frontmatter, math,
  alerts, footnotes, and extra inline markup), and embedded HTML structures needed by the editor.
- Producing typed ASTs with exact source byte ranges.
- Maintaining incremental syntax trees so edits reparse only affected regions and viewport queries
  remain fast.
- Providing syntax-level query helpers (such as line container analysis, marker inspection, anchor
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
  Incremental parsing and HTML analysis (md-syntax)
                |
                v
     Typed ASTs with exact source spans
                |
                v
Editing, formatting, layout, and rendering (md-edit)
```

Key invariants:

- **Single source of truth for syntax:** Display styling, structural editing, document formatting,
  navigation, and spellcheck filtering all derive structure from `md-syntax` rather than scanning
  Markdown text independently.
- **Exact source spans:** `md-syntax` tracks exact byte ranges in the source buffer so `md-edit` can
  map between raw text, rendered views, cursor positions, and edits without custom re-parsing.

## Placing New Code

- **Put code in `md-syntax`** when it parses Markdown or HTML syntax, interprets delimiters or line
  prefixes, defines AST nodes, or extracts structural metadata from raw source text.
- **Put code in `md-edit`** when it edits documents, formats ASTs back to text, computes layout,
  renders to the terminal, manages editor state, or implements user commands using `md-syntax`
  outputs.
- **Extend `md-syntax` first:** If an editor feature needs syntax information that `md-syntax` does
  not yet expose, add that capability to `md-syntax` instead of writing ad-hoc parsing in `md-edit`.
