use std::collections::HashMap;
use std::ops::Range;

use md_syntax::html::HtmlDetailsBlock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailsBlock {
    pub range: Range<usize>,
    pub open_tag: Range<usize>,
    pub header: Option<Range<usize>>,
    pub footer: Option<Range<usize>>,
    pub summary: String,
    pub default_open: bool,
}

impl From<HtmlDetailsBlock> for DetailsBlock {
    fn from(block: HtmlDetailsBlock) -> Self {
        Self {
            range: block.range.start()..block.range.end(),
            open_tag: block.open_tag.start()..block.open_tag.end(),
            header: block.header.map(|r| r.start()..r.end()),
            footer: block.footer.map(|r| r.start()..r.end()),
            summary: block.summary,
            default_open: block.default_open,
        }
    }
}

pub fn is_details_open(
    overrides: &HashMap<usize, bool>,
    block: &DetailsBlock,
) -> bool {
    overrides
        .get(&block.open_tag.start)
        .copied()
        .unwrap_or(block.default_open)
}
