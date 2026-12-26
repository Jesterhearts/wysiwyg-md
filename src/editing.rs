use std::ops::Range;

use crate::selection::Selection;

mod code;
mod doc;
mod heading;
mod inline;
mod link;
mod list;

pub use code::toggle_code;
pub use heading::set_heading;
pub use inline::toggle_inline;
pub use link::insert_link;
pub use list::indent_list;
pub use list::smart_enter;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditDelta {
    pub start: usize,
    pub removed_len: usize,
    pub inserted_len: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditOp {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Selection,
    pub deltas: Option<Vec<EditDelta>>,
}

impl EditOp {
    pub(super) fn single(
        range: Range<usize>,
        replacement: String,
        selection: Selection,
    ) -> Self {
        Self {
            range,
            replacement,
            selection,
            deltas: None,
        }
    }
}
