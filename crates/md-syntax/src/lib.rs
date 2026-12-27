//! Incremental GitHub Flavored Markdown parser with on-demand syntax trees.

pub mod ast;
mod ast_ops;
pub mod options;
pub mod span;
pub mod text;

pub use ast::Alert;
pub use ast::AlertKind;
pub use ast::Alignment;
pub use ast::Block;
pub use ast::BlockKind;
pub use ast::CodeBlockKind;
pub use ast::CodeLine;
pub use ast::FrontmatterKind;
pub use ast::HeadingAttributes;
pub use ast::HeadingLevel;
pub use ast::HeadingStyle;
pub use ast::HtmlBlockKind;
pub use ast::Inline;
pub use ast::InlineKind;
pub use ast::LinkDef;
pub use ast::LinkKind;
pub use ast::ListItem;
pub use ast::ListKind;
pub use ast::SyntaxTree;
pub use ast::TableCell;
pub use ast::TableRow;
pub use ast::TaskMarker;
pub use ast_ops::shift_block;
pub use ast_ops::shift_inlines;
pub use ast_ops::shift_link_def;
pub use options::Options;
pub use span::TextEdit;
pub use span::TextRange;
pub use text::LabelKey;
