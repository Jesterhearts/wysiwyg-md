use std::ops::Range;

use crate::selection::Selection;

mod code;
mod doc;
mod heading;
mod inline;
mod link;
mod list;

pub use code::toggle_code;
#[cfg(test)]
pub(crate) use doc::block_context_at;
pub use heading::set_heading;
pub use inline::toggle_inline;
pub use link::insert_link;
pub use list::indent_list;
pub use list::paste_list_item;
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

pub fn minimal_deltas(
    base: usize,
    old: &str,
    new: &str,
) -> Vec<EditDelta> {
    if old == new {
        return Vec::new();
    }
    let mut deltas = Vec::new();
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    if old_lines.len() == new_lines.len() && old_lines.len() > 1 {
        let mut offset = base;
        for (old_line, new_line) in old_lines.into_iter().zip(new_lines) {
            diff_segment(offset, old_line, new_line, &mut deltas);
            offset += old_line.len();
        }
        return deltas;
    }
    diff_segment(base, old, new, &mut deltas);
    deltas
}

pub fn refine_deltas(
    base: usize,
    old: &str,
    new: &str,
    raw_deltas: Vec<EditDelta>,
) -> Vec<EditDelta> {
    let mut refined = Vec::with_capacity(raw_deltas.len());
    let mut shift: isize = 0;
    for d in raw_deltas {
        let Some(old_start) = d.start.checked_sub(base) else {
            return vec![EditDelta {
                start: base,
                removed_len: old.len(),
                inserted_len: new.len(),
            }];
        };
        let old_end = old_start.saturating_add(d.removed_len);
        let Some(new_start) = old_start.checked_add_signed(shift) else {
            return vec![EditDelta {
                start: base,
                removed_len: old.len(),
                inserted_len: new.len(),
            }];
        };
        let new_end = new_start.saturating_add(d.inserted_len);
        shift += d.inserted_len as isize - d.removed_len as isize;
        if old_end <= old.len()
            && new_end <= new.len()
            && old.is_char_boundary(old_start)
            && old.is_char_boundary(old_end)
            && new.is_char_boundary(new_start)
            && new.is_char_boundary(new_end)
        {
            refined.extend(minimal_deltas(
                d.start,
                &old[old_start..old_end],
                &new[new_start..new_end],
            ));
        } else {
            refined.push(d);
        }
    }
    refined
}

fn diff_segment(
    base: usize,
    old: &str,
    new: &str,
    out: &mut Vec<EditDelta>,
) {
    if old == new {
        return;
    }
    let mut prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while prefix > 0 && !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let old_rem = &old[prefix..];
    let new_rem = &new[prefix..];
    let mut suffix = old_rem
        .bytes()
        .rev()
        .zip(new_rem.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0
        && (!old_rem.is_char_boundary(old_rem.len() - suffix)
            || !new_rem.is_char_boundary(new_rem.len() - suffix))
    {
        suffix -= 1;
    }
    let old_mid = &old_rem[..old_rem.len() - suffix];
    let new_mid = &new_rem[..new_rem.len() - suffix];
    let mid_base = base + prefix;
    if old_mid.is_empty() && new_mid.is_empty() {
        return;
    }
    if !old_mid.is_empty()
        && new_mid.len() > old_mid.len()
        && let Some(pos) = new_mid.find(old_mid)
    {
        if pos > 0 {
            out.push(EditDelta {
                start: mid_base,
                removed_len: 0,
                inserted_len: pos,
            });
        }
        let tail = new_mid.len() - pos - old_mid.len();
        if tail > 0 {
            out.push(EditDelta {
                start: mid_base + old_mid.len(),
                removed_len: 0,
                inserted_len: tail,
            });
        }
        return;
    }
    if !new_mid.is_empty()
        && old_mid.len() > new_mid.len()
        && let Some(pos) = old_mid.find(new_mid)
    {
        if pos > 0 {
            out.push(EditDelta {
                start: mid_base,
                removed_len: pos,
                inserted_len: 0,
            });
        }
        let tail = old_mid.len() - pos - new_mid.len();
        if tail > 0 {
            out.push(EditDelta {
                start: mid_base + pos + new_mid.len(),
                removed_len: tail,
                inserted_len: 0,
            });
        }
        return;
    }
    out.push(EditDelta {
        start: mid_base,
        removed_len: old_mid.len(),
        inserted_len: new_mid.len(),
    });
}

#[cfg(test)]
mod tests {
    use super::EditDelta;
    use super::minimal_deltas;

    #[test]
    fn minimal_deltas_preserves_unchanged_interior_for_wrapping_unwrapping_and_utf8() {
        let old = "line 0\nline 1\nline 2";
        let wrapped = "**line 0\nline 1\nline 2**";
        assert_eq!(
            minimal_deltas(10, old, wrapped),
            vec![
                EditDelta {
                    start: 10,
                    removed_len: 0,
                    inserted_len: 2,
                },
                EditDelta {
                    start: 10 + old.len(),
                    removed_len: 0,
                    inserted_len: 2,
                },
            ]
        );
        assert_eq!(
            minimal_deltas(10, wrapped, old),
            vec![
                EditDelta {
                    start: 10,
                    removed_len: 2,
                    inserted_len: 0,
                },
                EditDelta {
                    start: 10 + wrapped.len() - 2,
                    removed_len: 2,
                    inserted_len: 0,
                },
            ]
        );

        // Single-line wrapping splits into opening and closing insertions.
        assert_eq!(
            minimal_deltas(5, "word", "**word**"),
            vec![
                EditDelta {
                    start: 5,
                    removed_len: 0,
                    inserted_len: 2,
                },
                EditDelta {
                    start: 9,
                    removed_len: 0,
                    inserted_len: 2,
                },
            ]
        );

        // Multi-byte UTF-8 sharing a leading byte stays on char boundaries.
        assert_eq!(
            minimal_deltas(0, "café", "cafè"),
            vec![EditDelta {
                start: 3,
                removed_len: 2,
                inserted_len: 2,
            }]
        );

        assert!(minimal_deltas(0, "same", "same").is_empty());

        // Refining block-level deltas splits each block into opening/closing
        // edits while leaving interior text untouched.
        let multi_old = "para one\n\npara two";
        let multi_new = "**para one**\n\n**para two**";
        let raw = vec![
            EditDelta {
                start: 0,
                removed_len: 8,
                inserted_len: 12,
            },
            EditDelta {
                start: 10,
                removed_len: 8,
                inserted_len: 12,
            },
        ];
        assert_eq!(
            super::refine_deltas(0, multi_old, multi_new, raw),
            vec![
                EditDelta {
                    start: 0,
                    removed_len: 0,
                    inserted_len: 2,
                },
                EditDelta {
                    start: 8,
                    removed_len: 0,
                    inserted_len: 2,
                },
                EditDelta {
                    start: 10,
                    removed_len: 0,
                    inserted_len: 2,
                },
                EditDelta {
                    start: 18,
                    removed_len: 0,
                    inserted_len: 2,
                },
            ]
        );
    }
}
