/// Controls which Markdown syntax extensions are enabled during parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Options {
    /// GitHub Flavored Markdown pipe tables.
    pub tables: bool,
    /// GitHub Flavored Markdown task list checkboxes (`[ ]`, `[x]`).
    pub task_lists: bool,
    /// Extended task list checkbox states (`[~]` and `[/]` for partial, `[-]`
    /// for canceled) when `task_lists` is enabled.
    pub extended_task_lists: bool,
    /// GitHub Flavored Markdown strikethrough (`~~text~~`, and `~text~` when
    /// `subscript` is disabled).
    pub strikethrough: bool,
    /// GitHub Flavored Markdown extended autolink literals (`www.`, `http://`,
    /// `https://`, `ftp://`, `mailto:`, `xmpp:`, and bare email addresses).
    ///
    /// Runs strictly post-emphasis per GFM Section 6.9 (matching `comrak` and
    /// standard post-processing autolink parsers): bare URLs containing
    /// emphasis-flanking punctuation should use `<...>` angle autolinks.
    pub autolinks: bool,
    /// GitHub callout alerts inside blockquotes (`> [!NOTE]`, `TIP`,
    /// `IMPORTANT`, `WARNING`, `CAUTION`).
    pub alerts: bool,
    /// Footnote references (`[^id]`) and definitions (`[^id]: ...`).
    pub footnotes: bool,
    /// Inline (`$...$`) and display (`$$...$$`) LaTeX math spans.
    pub math: bool,
    /// Superscript spans (`^text^`).
    pub superscript: bool,
    /// Subscript spans (`~text~`). When enabled alongside `strikethrough`,
    /// single tildes parse as subscript and double tildes parse as
    /// strikethrough.
    pub subscript: bool,
    /// Inserted or underlined inline spans (`++text++`).
    pub insert: bool,
    /// Highlighted or marked inline spans (`==text==`).
    pub highlight: bool,
    /// Leading YAML frontmatter delimited by `---` and closed by `---` or
    /// `...`.
    pub yaml_frontmatter: bool,
    /// Leading TOML frontmatter delimited by `+++` and closed by `+++`.
    pub toml_frontmatter: bool,
    /// Trailing ATX heading attributes (`{#id .class key=value}`).
    pub heading_attributes: bool,
}

impl Options {
    /// Strict CommonMark 0.31.2 with no extensions enabled.
    pub const fn commonmark() -> Self {
        Self {
            tables: false,
            task_lists: false,
            extended_task_lists: false,
            strikethrough: false,
            autolinks: false,
            alerts: false,
            footnotes: false,
            math: false,
            superscript: false,
            subscript: false,
            insert: false,
            highlight: false,
            yaml_frontmatter: false,
            toml_frontmatter: false,
            heading_attributes: false,
        }
    }

    /// Standard GitHub Flavored Markdown (tables, task lists, strikethrough,
    /// autolink literals, alerts, and footnotes).
    pub const fn gfm() -> Self {
        Self {
            tables: true,
            task_lists: true,
            strikethrough: true,
            autolinks: true,
            alerts: true,
            footnotes: true,
            ..Self::commonmark()
        }
    }

    /// Full extended profile: GFM plus extended task lists, math, superscript,
    /// subscript, insert, highlight, YAML (`---`) and TOML (`+++`)
    /// frontmatter, and heading attributes.
    pub const fn extended() -> Self {
        Self {
            extended_task_lists: true,
            math: true,
            superscript: true,
            subscript: true,
            insert: true,
            highlight: true,
            yaml_frontmatter: true,
            toml_frontmatter: true,
            heading_attributes: true,
            ..Self::gfm()
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::extended()
    }
}
