//! Persistent balanced B-tree (sum-tree) indexed by aggregated subtree
//! summaries.
//!
//! Internal and leaf nodes are stored behind `Arc` so cloning a [`SumTree`] is
//! `O(1)` with structural sharing across snapshots (for example undo/redo
//! history). Mutations (`split_at`, `concat`, `splice_discard`, `update_at`,
//! `visit_where_mut`) use copy-on-write via `Arc::make_mut` /
//! `Arc::unwrap_or_clone`: unshared trees mutate in place, while shared trees
//! copy only the `O(log N)` spine nodes along the modified path.

use std::ops::ControlFlow;
use std::ops::Range;
use std::sync::Arc;

/// Minimum number of items in a non-root leaf or children in a non-root
/// internal node.
const MIN_DEGREE: usize = 8;
/// Maximum number of items in a leaf or children in an internal node.
const MAX_DEGREE: usize = MIN_DEGREE * 2;

/// Associative summary monoid cached on every node of a [`SumTree`].
pub(crate) trait Summary: Copy + Default {
    /// Combines two adjacent left-to-right summaries.
    fn add(
        self,
        other: Self,
    ) -> Self;
}

/// Element stored in the leaves of a [`SumTree`].
pub(crate) trait Item: Clone {
    type Summary: Summary;

    fn summary(&self) -> Self::Summary;
}

/// Internal node metadata pairing the item count with the user summary.
#[derive(Clone, Copy, Debug)]
struct NodeMeta<S> {
    item_count: usize,
    summary: S,
}

impl<S: Summary> Default for NodeMeta<S> {
    fn default() -> Self {
        Self {
            item_count: 0,
            summary: S::default(),
        }
    }
}

impl<S: Summary> NodeMeta<S> {
    fn add(
        self,
        other: Self,
    ) -> Self {
        Self {
            item_count: self.item_count + other.item_count,
            summary: self.summary.add(other.summary),
        }
    }
}

#[derive(Clone)]
enum Node<T: Item> {
    Leaf {
        meta: NodeMeta<T::Summary>,
        items: Vec<T>,
    },
    Internal {
        meta: NodeMeta<T::Summary>,
        children: Vec<Arc<Node<T>>>,
    },
}

impl<T: Item> Node<T> {
    fn new_leaf(items: Vec<T>) -> Arc<Self> {
        let mut summary = T::Summary::default();
        for item in &items {
            summary = summary.add(item.summary());
        }
        let meta = NodeMeta {
            item_count: items.len(),
            summary,
        };
        Arc::new(Self::Leaf { meta, items })
    }

    fn new_internal(children: Vec<Arc<Self>>) -> Arc<Self> {
        let mut meta = NodeMeta::default();
        for child in &children {
            meta = meta.add(child.meta());
        }
        Arc::new(Self::Internal { meta, children })
    }

    fn meta(&self) -> NodeMeta<T::Summary> {
        match self {
            Self::Leaf { meta, .. } | Self::Internal { meta, .. } => *meta,
        }
    }

    fn degree(&self) -> usize {
        match self {
            Self::Leaf { items, .. } => items.len(),
            Self::Internal { children, .. } => children.len(),
        }
    }

    fn recompute_meta(&mut self) {
        match self {
            Self::Leaf { meta, items } => {
                let mut summary = T::Summary::default();
                for item in items.iter() {
                    summary = summary.add(item.summary());
                }
                *meta = NodeMeta {
                    item_count: items.len(),
                    summary,
                };
            }
            Self::Internal { meta, children } => {
                let mut total = NodeMeta::default();
                for child in children.iter() {
                    total = total.add(child.meta());
                }
                *meta = total;
            }
        }
    }

    fn split_half(&mut self) -> Arc<Self> {
        match self {
            Self::Leaf { items, .. } => {
                let mid = items.len() / 2;
                let right_items = items.split_off(mid);
                self.recompute_meta();
                Self::new_leaf(right_items)
            }
            Self::Internal { children, .. } => {
                let mid = children.len() / 2;
                let right_children = children.split_off(mid);
                self.recompute_meta();
                Self::new_internal(right_children)
            }
        }
    }

    fn append_same_height(
        &mut self,
        other: Arc<Self>,
    ) {
        match (self, Arc::unwrap_or_clone(other)) {
            (
                Self::Leaf {
                    meta,
                    items: left_items,
                },
                Self::Leaf {
                    meta: right_meta,
                    items: right_items,
                },
            ) => {
                left_items.extend(right_items);
                *meta = meta.add(right_meta);
            }
            (
                Self::Internal {
                    meta,
                    children: left_children,
                },
                Self::Internal {
                    meta: right_meta,
                    children: right_children,
                },
            ) => {
                left_children.extend(right_children);
                *meta = meta.add(right_meta);
            }
            _ => unreachable!("mismatched node heights in append_same_height"),
        }
    }

    fn prepend_same_height(
        &mut self,
        other: Arc<Self>,
    ) {
        match (self, Arc::unwrap_or_clone(other)) {
            (
                Self::Leaf {
                    meta,
                    items: right_items,
                },
                Self::Leaf {
                    meta: left_meta,
                    items: mut left_items,
                },
            ) => {
                left_items.append(right_items);
                *right_items = left_items;
                *meta = left_meta.add(*meta);
            }
            (
                Self::Internal {
                    meta,
                    children: right_children,
                },
                Self::Internal {
                    meta: left_meta,
                    children: mut left_children,
                },
            ) => {
                left_children.append(right_children);
                *right_children = left_children;
                *meta = left_meta.add(*meta);
            }
            _ => unreachable!("mismatched node heights in prepend_same_height"),
        }
    }

    #[cfg(test)]
    fn into_items_into(
        self: Arc<Self>,
        out: &mut Vec<T>,
    ) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node.as_ref() {
                Self::Leaf { items, .. } => out.extend(items.iter().cloned()),
                Self::Internal { children, .. } => {
                    for child in children.iter().rev() {
                        stack.push(Arc::clone(child));
                    }
                }
            }
        }
    }
}

/// Persistent balanced B-tree storing items of type `T` with cached [`Summary`]
/// values.
///
/// Cloning a `SumTree` is `O(1)` via structural sharing of `Arc` nodes.
pub(crate) struct SumTree<T: Item> {
    root: Option<Arc<Node<T>>>,
    /// Height of `root`: `0` for an empty tree or a single leaf, `>= 1` for
    /// internal roots.
    height: usize,
}

impl<T: Item> Clone for SumTree<T> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.as_ref().map(Arc::clone),
            height: self.height,
        }
    }
}

impl<T: Item> Default for SumTree<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Item> SumTree<T> {
    pub(crate) fn new() -> Self {
        Self {
            root: None,
            height: 0,
        }
    }

    /// Builds a balanced tree from `items` in `O(N)` time.
    pub(crate) fn from_items(items: impl IntoIterator<Item = T>) -> Self {
        let mut iter = items.into_iter();
        let mut leaves: Vec<Arc<Node<T>>> = Vec::new();
        loop {
            let mut chunk = Vec::with_capacity(MAX_DEGREE);
            for _ in 0..MAX_DEGREE {
                match iter.next() {
                    Some(item) => chunk.push(item),
                    None => break,
                }
            }
            if chunk.is_empty() {
                break;
            }
            leaves.push(Node::new_leaf(chunk));
        }

        if leaves.is_empty() {
            return Self::new();
        }
        rebalance_tail_nodes(&mut leaves);

        let mut level = leaves;
        let mut height = 0;
        while level.len() > 1 {
            let mut next_level = Vec::with_capacity(level.len().div_ceil(MAX_DEGREE));
            let mut drain = level.into_iter();
            loop {
                let mut children = Vec::with_capacity(MAX_DEGREE);
                for _ in 0..MAX_DEGREE {
                    match drain.next() {
                        Some(child) => children.push(child),
                        None => break,
                    }
                }
                if children.is_empty() {
                    break;
                }
                next_level.push(Node::new_internal(children));
            }
            rebalance_tail_nodes(&mut next_level);
            level = next_level;
            height += 1;
        }

        Self {
            root: level.pop(),
            height,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.meta().item_count)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub(crate) fn summary(&self) -> T::Summary {
        self.root
            .as_ref()
            .map_or_else(T::Summary::default, |r| r.meta().summary)
    }

    /// Returns the item at `index` along with the summary of all items strictly
    /// preceding `index`.
    pub(crate) fn get_with_prefix(
        &self,
        index: usize,
    ) -> Option<(T::Summary, &T)> {
        let mut node = self.root.as_deref()?;
        if index >= node.meta().item_count {
            return None;
        }
        let mut remaining = index;
        let mut prefix = T::Summary::default();
        loop {
            match node {
                Node::Leaf { items, .. } => {
                    for item in &items[..remaining] {
                        prefix = prefix.add(item.summary());
                    }
                    return Some((prefix, &items[remaining]));
                }
                Node::Internal { children, .. } => {
                    let mut next = None;
                    for child in children {
                        let meta = child.meta();
                        if remaining < meta.item_count {
                            next = Some(child.as_ref());
                            break;
                        }
                        remaining -= meta.item_count;
                        prefix = prefix.add(meta.summary);
                    }
                    node = next.expect("index within node item_count");
                }
            }
        }
    }

    pub(crate) fn get(
        &self,
        index: usize,
    ) -> Option<&T> {
        self.get_with_prefix(index).map(|(_, item)| item)
    }

    /// Returns the first `(index, prefix_summary)` for which
    /// `should_advance(prefix.add(item_summary))` is false (equivalent to
    /// `slice::partition_point` over cumulative summaries).
    ///
    /// `should_advance` must be monotone: once it returns false for a prefix
    /// summary, it must remain false for all larger prefixes.
    pub(crate) fn partition_point<F>(
        &self,
        mut should_advance: F,
    ) -> (usize, T::Summary)
    where
        F: FnMut(T::Summary) -> bool,
    {
        let Some(mut node) = self.root.as_deref() else {
            return (0, T::Summary::default());
        };
        let mut index = 0usize;
        let mut prefix = T::Summary::default();
        loop {
            match node {
                Node::Leaf { items, .. } => {
                    for item in items {
                        let next = prefix.add(item.summary());
                        if should_advance(next) {
                            prefix = next;
                            index += 1;
                        } else {
                            return (index, prefix);
                        }
                    }
                    return (index, prefix);
                }
                Node::Internal { children, .. } => {
                    let mut descended = None;
                    for child in children {
                        let meta = child.meta();
                        let next = prefix.add(meta.summary);
                        if should_advance(next) {
                            prefix = next;
                            index += meta.item_count;
                        } else {
                            descended = Some(child.as_ref());
                            break;
                        }
                    }
                    match descended {
                        Some(child) => node = child,
                        None => return (index, prefix),
                    }
                }
            }
        }
    }

    /// Returns the aggregated summary of all items in `range` in `O(log N)`.
    pub(crate) fn summary_of_range(
        &self,
        range: Range<usize>,
    ) -> T::Summary {
        assert!(range.start <= range.end, "inverted range");
        assert!(
            range.end <= self.len(),
            "range end {} exceeds tree len {}",
            range.end,
            self.len()
        );
        if range.is_empty() {
            return T::Summary::default();
        }
        let Some(root) = self.root.as_deref() else {
            return T::Summary::default();
        };
        summary_of_range_in_node(root, range.start, range.end)
    }

    /// Finds the smallest index `i >= start` whose item satisfies
    /// `item_matches(item)`, skipping any subtree where
    /// `subtree_may_match(subtree_summary)` is false.
    pub(crate) fn find_first_from<P, Q>(
        &self,
        start: usize,
        mut subtree_may_match: P,
        mut item_matches: Q,
    ) -> Option<(usize, T::Summary, &T)>
    where
        P: FnMut(T::Summary) -> bool,
        Q: FnMut(&T) -> bool,
    {
        self.find_first_with_prefix_from(
            start,
            |_, summary| subtree_may_match(summary),
            |_, item| item_matches(item),
        )
    }

    /// Finds the smallest index `i >= start` whose item satisfies
    /// `item_matches(prefix, item)`, skipping any subtree where
    /// `subtree_may_match(prefix, subtree_summary)` is false.
    pub(crate) fn find_first_with_prefix_from<P, Q>(
        &self,
        start: usize,
        mut subtree_may_match: P,
        mut item_matches: Q,
    ) -> Option<(usize, T::Summary, &T)>
    where
        P: FnMut(T::Summary, T::Summary) -> bool,
        Q: FnMut(T::Summary, &T) -> bool,
    {
        let root = self.root.as_deref()?;
        if start >= root.meta().item_count {
            return None;
        }
        find_first_in_node(
            root,
            0,
            T::Summary::default(),
            start,
            &mut subtree_may_match,
            &mut item_matches,
        )
    }

    /// Finds the largest index `i < end` whose item satisfies
    /// `item_matches(item)`, skipping any subtree where
    /// `subtree_may_match(subtree_summary)` is false.
    pub(crate) fn find_last_before<P, Q>(
        &self,
        end: usize,
        mut subtree_may_match: P,
        mut item_matches: Q,
    ) -> Option<(usize, T::Summary, &T)>
    where
        P: FnMut(T::Summary) -> bool,
        Q: FnMut(&T) -> bool,
    {
        self.find_last_with_prefix_before(
            end,
            |_, summary| subtree_may_match(summary),
            |_, item| item_matches(item),
        )
    }

    /// Finds the largest index `i < end` whose item satisfies
    /// `item_matches(prefix, item)`, skipping any subtree where
    /// `subtree_may_match(prefix, subtree_summary)` is false.
    pub(crate) fn find_last_with_prefix_before<P, Q>(
        &self,
        end: usize,
        mut subtree_may_match: P,
        mut item_matches: Q,
    ) -> Option<(usize, T::Summary, &T)>
    where
        P: FnMut(T::Summary, T::Summary) -> bool,
        Q: FnMut(T::Summary, &T) -> bool,
    {
        let root = self.root.as_deref()?;
        let clamped_end = end.min(root.meta().item_count);
        if clamped_end == 0 {
            return None;
        }
        find_last_in_node(
            root,
            0,
            T::Summary::default(),
            clamped_end,
            &mut subtree_may_match,
            &mut item_matches,
        )
    }

    /// Visits every item in document order whose ancestor subtrees satisfy
    /// `subtree_may_match`, skipping non-matching subtrees in `O(log N)`.
    pub(crate) fn visit_where<P, V>(
        &self,
        mut subtree_may_match: P,
        mut visit: V,
    ) where
        P: FnMut(T::Summary) -> bool,
        V: FnMut(usize, T::Summary, &T),
    {
        let Some(root) = self.root.as_deref() else {
            return;
        };
        if !subtree_may_match(root.meta().summary) {
            return;
        }
        let mut stack: Vec<(usize, T::Summary, &Node<T>)> = vec![(0, T::Summary::default(), root)];
        while let Some((base_idx, mut prefix, node)) = stack.pop() {
            match node {
                Node::Leaf { items, .. } => {
                    for (offset, item) in items.iter().enumerate() {
                        let item_sum = item.summary();
                        if subtree_may_match(item_sum) {
                            visit(base_idx + offset, prefix, item);
                        }
                        prefix = prefix.add(item_sum);
                    }
                }
                Node::Internal { children, .. } => {
                    // Collect matching children left-to-right, then push in
                    // reverse so the stack pops in document order.
                    let mut child_idx = base_idx;
                    let mut to_push = Vec::new();
                    for child in children {
                        let meta = child.meta();
                        if subtree_may_match(meta.summary) {
                            to_push.push((child_idx, prefix, child.as_ref()));
                        }
                        child_idx += meta.item_count;
                        prefix = prefix.add(meta.summary);
                    }
                    for entry in to_push.into_iter().rev() {
                        stack.push(entry);
                    }
                }
            }
        }
    }

    /// Visits items in document order starting at `start_idx` whose ancestor
    /// subtrees satisfy `subtree_may_match`, stopping early when `visit`
    /// returns [`ControlFlow::Break`].
    pub(crate) fn visit_where_from<P, V>(
        &self,
        start_idx: usize,
        mut subtree_may_match: P,
        mut visit: V,
    ) where
        P: FnMut(T::Summary) -> bool,
        V: FnMut(usize, T::Summary, &T) -> ControlFlow<()>,
    {
        let Some(root) = self.root.as_deref() else {
            return;
        };
        if start_idx >= root.meta().item_count || !subtree_may_match(root.meta().summary) {
            return;
        }
        let mut stack: Vec<(usize, T::Summary, &Node<T>)> = vec![(0, T::Summary::default(), root)];
        while let Some((base_idx, mut prefix, node)) = stack.pop() {
            match node {
                Node::Leaf { items, .. } => {
                    for (offset, item) in items.iter().enumerate() {
                        let idx = base_idx + offset;
                        let item_sum = item.summary();
                        if idx >= start_idx
                            && subtree_may_match(item_sum)
                            && visit(idx, prefix, item).is_break()
                        {
                            return;
                        }
                        prefix = prefix.add(item_sum);
                    }
                }
                Node::Internal { children, .. } => {
                    let mut child_idx = base_idx;
                    let mut to_push = Vec::new();
                    for child in children {
                        let meta = child.meta();
                        let child_end = child_idx + meta.item_count;
                        if child_end > start_idx && subtree_may_match(meta.summary) {
                            to_push.push((child_idx, prefix, child.as_ref()));
                        }
                        child_idx = child_end;
                        prefix = prefix.add(meta.summary);
                    }
                    for entry in to_push.into_iter().rev() {
                        stack.push(entry);
                    }
                }
            }
        }
    }

    /// Mutably visits every item in document order whose ancestor subtrees
    /// satisfy `subtree_may_match`, skipping non-matching subtrees in
    /// `O(log N)` using copy-on-write on shared nodes.
    ///
    /// Callers must not mutate fields that change `item.summary()`.
    pub(crate) fn visit_where_mut<P, V>(
        &mut self,
        mut subtree_may_match: P,
        mut visit: V,
    ) where
        P: FnMut(T::Summary) -> bool,
        V: FnMut(&mut T),
        T::Summary: PartialEq + std::fmt::Debug,
    {
        let Some(root_arc) = self.root.as_mut() else {
            return;
        };
        if !subtree_may_match(root_arc.meta().summary) {
            return;
        }
        let mut stack: Vec<&mut Node<T>> = vec![Arc::make_mut(root_arc)];
        while let Some(node) = stack.pop() {
            match node {
                Node::Leaf { items, .. } => {
                    for item in items.iter_mut() {
                        let before = item.summary();
                        if subtree_may_match(before) {
                            visit(item);
                            debug_assert_eq!(
                                item.summary(),
                                before,
                                "visit_where_mut must not change item summary"
                            );
                        }
                    }
                }
                Node::Internal { children, .. } => {
                    let mut to_push = Vec::new();
                    for child in children.iter_mut() {
                        if subtree_may_match(child.meta().summary) {
                            to_push.push(Arc::make_mut(child));
                        }
                    }
                    for entry in to_push.into_iter().rev() {
                        stack.push(entry);
                    }
                }
            }
        }
    }

    /// Iterates over `(index, prefix_summary, &item)` for all indices in
    /// `range` in `O(log N + range.len())`.
    pub(crate) fn iter_range(
        &self,
        range: Range<usize>,
    ) -> RangeIter<'_, T> {
        assert!(range.start <= range.end, "inverted range");
        assert!(
            range.end <= self.len(),
            "range end {} exceeds tree len {}",
            range.end,
            self.len()
        );
        if range.is_empty() {
            return RangeIter {
                stack: Vec::new(),
                next_idx: range.start,
                end_idx: range.end,
                prefix: T::Summary::default(),
            };
        }
        let mut stack: Vec<(&Node<T>, usize)> = Vec::with_capacity(self.height + 1);
        let mut prefix = T::Summary::default();
        if let Some(mut node) = self.root.as_deref() {
            let mut remaining = range.start;
            loop {
                match node {
                    Node::Leaf { items, .. } => {
                        for item in &items[..remaining] {
                            prefix = prefix.add(item.summary());
                        }
                        stack.push((node, remaining));
                        break;
                    }
                    Node::Internal { children, .. } => {
                        let mut chosen = 0;
                        for (i, child) in children.iter().enumerate() {
                            let meta = child.meta();
                            if remaining < meta.item_count {
                                chosen = i;
                                break;
                            }
                            remaining -= meta.item_count;
                            prefix = prefix.add(meta.summary);
                        }
                        stack.push((node, chosen));
                        node = &children[chosen];
                    }
                }
            }
        }
        RangeIter {
            stack,
            next_idx: range.start,
            end_idx: range.end,
            prefix,
        }
    }

    /// Splits `self` into `(0..index, index..self.len())` in `O(log N)`,
    /// sharing untouched subtrees via `Arc`.
    pub(crate) fn split_at(
        mut self,
        index: usize,
    ) -> (Self, Self) {
        let len = self.len();
        assert!(index <= len, "split index {index} exceeds tree len {len}");
        if index == 0 {
            return (Self::new(), self);
        }
        if index == len {
            return (self, Self::new());
        }
        let root = self.root.take().expect("non-empty tree");
        let height = self.height;
        split_node(root, height, index)
    }

    /// Concatenates `left` and `right` into one balanced tree in `O(log N)`.
    pub(crate) fn concat(
        left: Self,
        right: Self,
    ) -> Self {
        let Some(left_root) = left.root else {
            return right;
        };
        let Some(right_root) = right.root else {
            return Self {
                root: Some(left_root),
                height: left.height,
            };
        };

        if left.height == right.height {
            if left_root.degree() + right_root.degree() <= MAX_DEGREE {
                let mut merged = left_root;
                Arc::make_mut(&mut merged).append_same_height(right_root);
                return Self {
                    root: Some(merged),
                    height: left.height,
                };
            }
            let (l, r) = balance_pair(left_root, right_root);
            return Self {
                root: Some(Node::new_internal(vec![l, r])),
                height: left.height + 1,
            };
        }

        if left.height > right.height {
            let (root, extra) = concat_right(left_root, left.height, right_root, right.height);
            if let Some(split) = extra {
                Self {
                    root: Some(Node::new_internal(vec![root, split])),
                    height: left.height + 1,
                }
            } else {
                Self {
                    root: Some(root),
                    height: left.height,
                }
            }
        } else {
            let (root, extra) = concat_left(left_root, left.height, right_root, right.height);
            if let Some(split) = extra {
                Self {
                    root: Some(Node::new_internal(vec![root, split])),
                    height: right.height + 1,
                }
            } else {
                Self {
                    root: Some(root),
                    height: right.height,
                }
            }
        }
    }

    /// Replaces `range` with `replacement` in `O(log N + K)` and drops the
    /// removed subtree directly without flattening its items into a vector.
    pub(crate) fn splice_discard(
        &mut self,
        range: Range<usize>,
        replacement: impl IntoIterator<Item = T>,
    ) {
        let len = self.len();
        assert!(range.start <= range.end, "inverted splice range");
        assert!(
            range.end <= len,
            "splice end {} exceeds tree len {}",
            range.end,
            len
        );
        let tree = std::mem::take(self);
        let (left, rest) = tree.split_at(range.start);
        let (_removed, right) = rest.split_at(range.end - range.start);
        let middle = Self::from_items(replacement);
        *self = Self::concat(Self::concat(left, middle), right);
    }

    /// Drains all items from uniquely owned subtrees iteratively into `out`,
    /// skipping shared subtrees (`Arc::strong_count > 1`) in `O(1)`.
    pub(crate) fn drain_unique_items_into(
        mut self,
        out: &mut Vec<T>,
    ) {
        let Some(root) = self.root.take() else {
            return;
        };
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let Ok(owned) = Arc::try_unwrap(node) else {
                continue;
            };
            match owned {
                Node::Leaf { items, .. } => out.extend(items),
                Node::Internal { children, .. } => {
                    for child in children.into_iter().rev() {
                        stack.push(child);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn update_at(
        &mut self,
        index: usize,
        f: impl FnOnce(&mut T),
    ) {
        let len = self.len();
        assert!(
            index < len,
            "update_at index {index} exceeds tree len {len}"
        );
        let root = self.root.as_mut().expect("non-empty tree");
        update_at_in_node(root, index, f);
    }

    #[cfg(test)]
    pub(crate) fn splice(
        &mut self,
        range: Range<usize>,
        replacement: impl IntoIterator<Item = T>,
    ) -> Vec<T> {
        let len = self.len();
        assert!(range.start <= range.end, "inverted splice range");
        assert!(
            range.end <= len,
            "splice end {} exceeds tree len {}",
            range.end,
            len
        );
        let tree = std::mem::take(self);
        let (left, rest) = tree.split_at(range.start);
        let (removed, right) = rest.split_at(range.end - range.start);
        let middle = Self::from_items(replacement);
        *self = Self::concat(Self::concat(left, middle), right);
        removed.into_items()
    }

    #[cfg(test)]
    pub(crate) fn into_items(self) -> Vec<T> {
        let mut out = Vec::with_capacity(self.len());
        if let Some(root) = self.root {
            root.into_items_into(&mut out);
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn assert_invariants(&self)
    where
        T::Summary: PartialEq + std::fmt::Debug,
    {
        let Some(root) = self.root.as_deref() else {
            assert_eq!(self.height, 0);
            return;
        };
        assert_node_invariants(root, self.height, true);
    }

    #[cfg(test)]
    fn shared_leaf_count(
        &self,
        other: &Self,
    ) -> usize {
        let mut other_ptrs = std::collections::HashSet::new();
        if let Some(root) = other.root.as_ref() {
            collect_leaf_ptrs(root, &mut other_ptrs);
        }
        let mut shared = 0usize;
        if let Some(root) = self.root.as_ref() {
            let mut my_ptrs = std::collections::HashSet::new();
            collect_leaf_ptrs(root, &mut my_ptrs);
            for p in my_ptrs {
                if other_ptrs.contains(&p) {
                    shared += 1;
                }
            }
        }
        shared
    }
}

#[cfg(test)]
fn collect_leaf_ptrs<T: Item>(
    node: &Arc<Node<T>>,
    out: &mut std::collections::HashSet<usize>,
) {
    match node.as_ref() {
        Node::Leaf { .. } => {
            out.insert(Arc::as_ptr(node) as usize);
        }
        Node::Internal { children, .. } => {
            for child in children {
                collect_leaf_ptrs(child, out);
            }
        }
    }
}

#[cfg(test)]
fn update_at_in_node<T: Item>(
    node: &mut Arc<Node<T>>,
    index: usize,
    f: impl FnOnce(&mut T),
) {
    match Arc::make_mut(node) {
        Node::Leaf { meta, items } => {
            f(&mut items[index]);
            let mut summary = T::Summary::default();
            for item in items.iter() {
                summary = summary.add(item.summary());
            }
            meta.summary = summary;
        }
        Node::Internal { meta, children } => {
            let mut remaining = index;
            for child in children.iter_mut() {
                let count = child.meta().item_count;
                if remaining < count {
                    update_at_in_node(child, remaining, f);
                    break;
                }
                remaining -= count;
            }
            let mut total = NodeMeta::default();
            for child in children.iter() {
                total = total.add(child.meta());
            }
            *meta = total;
        }
    }
}

/// Cursor-backed iterator over a contiguous index range of a [`SumTree`].
pub(crate) struct RangeIter<'a, T: Item> {
    stack: Vec<(&'a Node<T>, usize)>,
    next_idx: usize,
    end_idx: usize,
    prefix: T::Summary,
}

impl<'a, T: Item> Iterator for RangeIter<'a, T> {
    type Item = (usize, T::Summary, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_idx >= self.end_idx {
            return None;
        }
        loop {
            let (node, pos) = self.stack.last_mut()?;
            match node {
                Node::Leaf { items, .. } => {
                    if *pos < items.len() {
                        let item = &items[*pos];
                        let idx = self.next_idx;
                        let item_prefix = self.prefix;
                        self.prefix = self.prefix.add(item.summary());
                        *pos += 1;
                        self.next_idx += 1;
                        return Some((idx, item_prefix, item));
                    }
                    self.stack.pop();
                    advance_parent(&mut self.stack);
                }
                Node::Internal { children, .. } => {
                    if *pos < children.len() {
                        let child = &children[*pos];
                        self.stack.push((child, 0));
                    } else {
                        self.stack.pop();
                        advance_parent(&mut self.stack);
                    }
                }
            }
        }
    }
}

fn advance_parent<T: Item>(stack: &mut Vec<(&Node<T>, usize)>) {
    while let Some((node, pos)) = stack.last_mut() {
        *pos += 1;
        let len = match node {
            Node::Leaf { items, .. } => items.len(),
            Node::Internal { children, .. } => children.len(),
        };
        if *pos < len {
            return;
        }
        stack.pop();
    }
}

fn summary_of_range_in_node<T: Item>(
    node: &Node<T>,
    start: usize,
    end: usize,
) -> T::Summary {
    let meta = node.meta();
    if start == 0 && end == meta.item_count {
        return meta.summary;
    }
    match node {
        Node::Leaf { items, .. } => {
            let mut sum = T::Summary::default();
            for item in &items[start..end] {
                sum = sum.add(item.summary());
            }
            sum
        }
        Node::Internal { children, .. } => {
            let mut sum = T::Summary::default();
            let mut offset = 0usize;
            for child in children {
                let count = child.meta().item_count;
                let child_end = offset + count;
                if child_end > start && offset < end {
                    let sub_start = start.saturating_sub(offset);
                    let sub_end = end.min(child_end) - offset;
                    sum = sum.add(summary_of_range_in_node(child, sub_start, sub_end));
                }
                offset = child_end;
                if offset >= end {
                    break;
                }
            }
            sum
        }
    }
}

fn find_first_in_node<'a, T, P, Q>(
    node: &'a Node<T>,
    base_idx: usize,
    base_prefix: T::Summary,
    start: usize,
    subtree_may_match: &mut P,
    item_matches: &mut Q,
) -> Option<(usize, T::Summary, &'a T)>
where
    T: Item,
    P: FnMut(T::Summary, T::Summary) -> bool,
    Q: FnMut(T::Summary, &T) -> bool,
{
    let meta = node.meta();
    if base_idx + meta.item_count <= start || !subtree_may_match(base_prefix, meta.summary) {
        return None;
    }
    match node {
        Node::Leaf { items, .. } => {
            let mut prefix = base_prefix;
            for (i, item) in items.iter().enumerate() {
                let idx = base_idx + i;
                if idx >= start && item_matches(prefix, item) {
                    return Some((idx, prefix, item));
                }
                prefix = prefix.add(item.summary());
            }
            None
        }
        Node::Internal { children, .. } => {
            let mut child_idx = base_idx;
            let mut prefix = base_prefix;
            for child in children {
                let child_meta = child.meta();
                if child_idx + child_meta.item_count > start
                    && let Some(found) = find_first_in_node(
                        child,
                        child_idx,
                        prefix,
                        start,
                        subtree_may_match,
                        item_matches,
                    )
                {
                    return Some(found);
                }
                child_idx += child_meta.item_count;
                prefix = prefix.add(child_meta.summary);
            }
            None
        }
    }
}

fn find_last_in_node<'a, T, P, Q>(
    node: &'a Node<T>,
    base_idx: usize,
    base_prefix: T::Summary,
    end: usize,
    subtree_may_match: &mut P,
    item_matches: &mut Q,
) -> Option<(usize, T::Summary, &'a T)>
where
    T: Item,
    P: FnMut(T::Summary, T::Summary) -> bool,
    Q: FnMut(T::Summary, &T) -> bool,
{
    let meta = node.meta();
    if base_idx >= end || !subtree_may_match(base_prefix, meta.summary) {
        return None;
    }
    match node {
        Node::Leaf { items, .. } => {
            let limit = (end - base_idx).min(items.len());
            let mut prefix = base_prefix;
            let mut last_match = None;
            for (i, item) in items[..limit].iter().enumerate() {
                if item_matches(prefix, item) {
                    last_match = Some((base_idx + i, prefix, item));
                }
                prefix = prefix.add(item.summary());
            }
            last_match
        }
        Node::Internal { children, .. } => {
            let mut child_idx = base_idx;
            let mut prefix = base_prefix;
            let mut candidates = Vec::with_capacity(children.len());
            for child in children {
                if child_idx >= end {
                    break;
                }
                let child_meta = child.meta();
                if subtree_may_match(prefix, child_meta.summary) {
                    candidates.push((child_idx, prefix, child.as_ref()));
                }
                child_idx += child_meta.item_count;
                prefix = prefix.add(child_meta.summary);
            }
            for (c_idx, c_prefix, child) in candidates.into_iter().rev() {
                if let Some(found) =
                    find_last_in_node(child, c_idx, c_prefix, end, subtree_may_match, item_matches)
                {
                    return Some(found);
                }
            }
            None
        }
    }
}

/// Ensures the final node in `nodes` has at least `MIN_DEGREE` elements when
/// `nodes.len() >= 2` by redistributing with its predecessor.
fn rebalance_tail_nodes<T: Item>(nodes: &mut [Arc<Node<T>>]) {
    let len = nodes.len();
    if len < 2 {
        return;
    }
    let last_deg = nodes[len - 1].degree();
    if last_deg >= MIN_DEGREE {
        return;
    }
    let prev_deg = nodes[len - 2].degree();
    let total = prev_deg + last_deg;
    let target_left = total / 2;
    let move_count = prev_deg - target_left;
    let (head, tail) = nodes.split_at_mut(len - 1);
    let left = Arc::make_mut(&mut head[len - 2]);
    let right = Arc::make_mut(&mut tail[0]);
    match (left, right) {
        (Node::Leaf { items: l, .. }, Node::Leaf { items: r, .. }) => {
            let split_at = l.len() - move_count;
            let mut moved = l.split_off(split_at);
            moved.append(r);
            *r = moved;
        }
        (Node::Internal { children: l, .. }, Node::Internal { children: r, .. }) => {
            let split_at = l.len() - move_count;
            let mut moved = l.split_off(split_at);
            moved.append(r);
            *r = moved;
        }
        _ => unreachable!("mismatched sibling kinds"),
    }
    Arc::make_mut(&mut nodes[len - 2]).recompute_meta();
    Arc::make_mut(&mut nodes[len - 1]).recompute_meta();
}

/// Ensures both `left` and `right` (same height, combined degree `>
/// MAX_DEGREE`) have at least `MIN_DEGREE` elements.
fn balance_pair<T: Item>(
    mut left: Arc<Node<T>>,
    mut right: Arc<Node<T>>,
) -> (Arc<Node<T>>, Arc<Node<T>>) {
    let left_deg = left.degree();
    let right_deg = right.degree();
    debug_assert!(left_deg + right_deg > MAX_DEGREE);
    if left_deg >= MIN_DEGREE && right_deg >= MIN_DEGREE {
        return (left, right);
    }
    let target_left = (left_deg + right_deg) / 2;
    if left_deg < MIN_DEGREE {
        let borrow = target_left - left_deg;
        match (Arc::make_mut(&mut left), Arc::make_mut(&mut right)) {
            (Node::Leaf { items: l, .. }, Node::Leaf { items: r, .. }) => {
                l.extend(r.drain(..borrow));
            }
            (Node::Internal { children: l, .. }, Node::Internal { children: r, .. }) => {
                l.extend(r.drain(..borrow));
            }
            _ => unreachable!("mismatched node kinds"),
        }
    } else {
        let give = left_deg - target_left;
        match (Arc::make_mut(&mut left), Arc::make_mut(&mut right)) {
            (Node::Leaf { items: l, .. }, Node::Leaf { items: r, .. }) => {
                let split_at = l.len() - give;
                let mut moved = l.split_off(split_at);
                moved.append(r);
                *r = moved;
            }
            (Node::Internal { children: l, .. }, Node::Internal { children: r, .. }) => {
                let split_at = l.len() - give;
                let mut moved = l.split_off(split_at);
                moved.append(r);
                *r = moved;
            }
            _ => unreachable!("mismatched node kinds"),
        }
    }
    Arc::make_mut(&mut left).recompute_meta();
    Arc::make_mut(&mut right).recompute_meta();
    (left, right)
}

fn concat_right<T: Item>(
    mut left: Arc<Node<T>>,
    left_height: usize,
    right: Arc<Node<T>>,
    right_height: usize,
) -> (Arc<Node<T>>, Option<Arc<Node<T>>>) {
    debug_assert!(left_height > right_height);
    let left_mut = Arc::make_mut(&mut left);
    let Node::Internal {
        ref mut children, ..
    } = *left_mut
    else {
        unreachable!("left_height > right_height implies internal node");
    };

    if left_height == right_height + 1 {
        let last = children.pop().expect("non-empty internal node");
        if last.degree() + right.degree() <= MAX_DEGREE {
            let mut merged = last;
            Arc::make_mut(&mut merged).append_same_height(right);
            children.push(merged);
        } else {
            let (l, r) = balance_pair(last, right);
            children.push(l);
            children.push(r);
        }
    } else {
        let last = children.pop().expect("non-empty internal node");
        let (updated, extra) = concat_right(last, left_height - 1, right, right_height);
        children.push(updated);
        if let Some(split) = extra {
            children.push(split);
        }
    }

    if children.len() > MAX_DEGREE {
        let right_split = left_mut.split_half();
        (left, Some(right_split))
    } else {
        left_mut.recompute_meta();
        (left, None)
    }
}

fn concat_left<T: Item>(
    left: Arc<Node<T>>,
    left_height: usize,
    mut right: Arc<Node<T>>,
    right_height: usize,
) -> (Arc<Node<T>>, Option<Arc<Node<T>>>) {
    debug_assert!(right_height > left_height);
    let right_mut = Arc::make_mut(&mut right);
    let Node::Internal {
        ref mut children, ..
    } = *right_mut
    else {
        unreachable!("right_height > left_height implies internal node");
    };

    if right_height == left_height + 1 {
        let first = children.remove(0);
        if left.degree() + first.degree() <= MAX_DEGREE {
            let mut merged = first;
            Arc::make_mut(&mut merged).prepend_same_height(left);
            children.insert(0, merged);
        } else {
            let (l, r) = balance_pair(left, first);
            children.insert(0, r);
            children.insert(0, l);
        }
    } else {
        let first = children.remove(0);
        let (updated, extra) = concat_left(left, left_height, first, right_height - 1);
        if let Some(split) = extra {
            children.insert(0, split);
        }
        children.insert(0, updated);
    }

    if children.len() > MAX_DEGREE {
        let right_split = right_mut.split_half();
        (right, Some(right_split))
    } else {
        right_mut.recompute_meta();
        (right, None)
    }
}

fn tree_from_children<T: Item>(
    mut children: Vec<Arc<Node<T>>>,
    child_height: usize,
) -> SumTree<T> {
    if children.is_empty() {
        SumTree::new()
    } else if children.len() == 1 {
        SumTree {
            root: children.pop(),
            height: child_height,
        }
    } else {
        SumTree {
            root: Some(Node::new_internal(children)),
            height: child_height + 1,
        }
    }
}

fn split_node<T: Item>(
    node: Arc<Node<T>>,
    height: usize,
    index: usize,
) -> (SumTree<T>, SumTree<T>) {
    match Arc::try_unwrap(node) {
        Ok(Node::Leaf { mut items, .. }) => {
            let right_items = items.split_off(index);
            split_leaf_items(items, right_items)
        }
        Err(shared) if matches!(shared.as_ref(), Node::Leaf { .. }) => {
            let Node::Leaf { items, .. } = shared.as_ref() else {
                unreachable!()
            };
            split_leaf_items(items[..index].to_vec(), items[index..].to_vec())
        }
        Ok(Node::Internal { children, .. }) => split_internal_children(children, height, index),
        Err(shared) => {
            let Node::Internal { children, .. } = shared.as_ref() else {
                unreachable!()
            };
            split_internal_children(children.clone(), height, index)
        }
    }
}

fn split_leaf_items<T: Item>(
    left_items: Vec<T>,
    right_items: Vec<T>,
) -> (SumTree<T>, SumTree<T>) {
    let left = if left_items.is_empty() {
        SumTree::new()
    } else {
        SumTree {
            root: Some(Node::new_leaf(left_items)),
            height: 0,
        }
    };
    let right = if right_items.is_empty() {
        SumTree::new()
    } else {
        SumTree {
            root: Some(Node::new_leaf(right_items)),
            height: 0,
        }
    };
    (left, right)
}

fn split_internal_children<T: Item>(
    children: Vec<Arc<Node<T>>>,
    height: usize,
    index: usize,
) -> (SumTree<T>, SumTree<T>) {
    let mut remaining = index;
    let mut left_children = Vec::new();
    let mut right_children = Vec::new();
    let mut mid_child: Option<(Arc<Node<T>>, usize)> = None;

    for child in children {
        if mid_child.is_some() {
            right_children.push(child);
            continue;
        }
        let count = child.meta().item_count;
        if remaining == 0 {
            right_children.push(child);
        } else if remaining >= count {
            remaining -= count;
            left_children.push(child);
        } else {
            mid_child = Some((child, remaining));
            remaining = 0;
        }
    }

    let left_prefix = tree_from_children(left_children, height - 1);
    let right_suffix = tree_from_children(right_children, height - 1);
    match mid_child {
        Some((mid, mid_idx)) => {
            let (mid_left, mid_right) = split_node(mid, height - 1, mid_idx);
            (
                SumTree::concat(left_prefix, mid_left),
                SumTree::concat(mid_right, right_suffix),
            )
        }
        None => (left_prefix, right_suffix),
    }
}

#[cfg(test)]
fn assert_node_invariants<T: Item>(
    node: &Node<T>,
    expected_height: usize,
    is_root: bool,
) where
    T::Summary: PartialEq + std::fmt::Debug,
{
    let deg = node.degree();
    assert!(deg <= MAX_DEGREE, "node degree {deg} exceeds {MAX_DEGREE}");
    if is_root {
        assert!(deg >= 1, "root must be non-empty");
        if expected_height > 0 {
            assert!(deg >= 2, "internal root must have >= 2 children");
        }
    } else {
        assert!(
            deg >= MIN_DEGREE,
            "non-root node degree {deg} < {MIN_DEGREE}"
        );
    }

    match node {
        Node::Leaf { meta, items } => {
            assert_eq!(expected_height, 0, "leaf at non-zero height");
            let mut sum = T::Summary::default();
            for item in items {
                sum = sum.add(item.summary());
            }
            assert_eq!(meta.item_count, items.len());
            assert_eq!(meta.summary, sum);
        }
        Node::Internal { meta, children } => {
            assert!(expected_height > 0, "internal node at height 0");
            let mut total = NodeMeta::default();
            for child in children {
                assert_node_invariants(child, expected_height - 1, false);
                total = total.add(child.meta());
            }
            assert_eq!(meta.item_count, total.item_count);
            assert_eq!(meta.summary, total.summary);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;

    use super::Item;
    use super::SumTree;
    use super::Summary;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestItem {
        len: usize,
        blocks: usize,
        flag: bool,
        all_true: bool,
        tag: u32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestSummary {
        len: usize,
        blocks: usize,
        any_flag: bool,
        all_true: bool,
    }

    impl Default for TestSummary {
        fn default() -> Self {
            Self {
                len: 0,
                blocks: 0,
                any_flag: false,
                all_true: true,
            }
        }
    }

    impl Summary for TestSummary {
        fn add(
            self,
            other: Self,
        ) -> Self {
            Self {
                len: self.len + other.len,
                blocks: self.blocks + other.blocks,
                any_flag: self.any_flag || other.any_flag,
                all_true: self.all_true && other.all_true,
            }
        }
    }

    impl Item for TestItem {
        type Summary = TestSummary;

        fn summary(&self) -> Self::Summary {
            TestSummary {
                len: self.len,
                blocks: self.blocks,
                any_flag: self.flag,
                all_true: self.all_true,
            }
        }
    }

    fn slice_summary(items: &[TestItem]) -> TestSummary {
        items
            .iter()
            .fold(TestSummary::default(), |acc, x| acc.add(x.summary()))
    }

    #[test]
    fn persistent_snapshots_share_untouched_subtrees_across_splices_and_updates() {
        let initial: Vec<TestItem> = (0..500)
            .map(|i| TestItem {
                len: (i % 7) + 1,
                blocks: 1,
                flag: i % 13 == 0,
                all_true: true,
                tag: i as u32,
            })
            .collect();
        let snapshot = SumTree::from_items(initial.clone());
        let mut edited = snapshot.clone();

        // Splice in the middle of `edited`; `snapshot` must stay untouched and
        // share most leaf allocations with `edited`.
        edited.splice_discard(
            240..250,
            [TestItem {
                len: 99,
                blocks: 2,
                flag: true,
                all_true: false,
                tag: 9999,
            }],
        );
        snapshot.assert_invariants();
        edited.assert_invariants();

        assert_eq!(snapshot.len(), 500);
        assert_eq!(snapshot.summary(), slice_summary(&initial));
        assert_eq!(edited.len(), 491);
        assert!(
            snapshot.shared_leaf_count(&edited) >= 20,
            "expected structural sharing of untouched leaves"
        );

        // `update_at` mutates one leaf along a shared spine via copy-on-write.
        let before_update = edited.clone();
        edited.update_at(10, |it| it.len = 777);
        before_update.assert_invariants();
        edited.assert_invariants();
        assert_ne!(before_update.get(10).unwrap().len, 777);
        assert_eq!(edited.get(10).unwrap().len, 777);
        assert!(before_update.shared_leaf_count(&edited) >= 20);

        // `visit_where_mut` mutates only matching items in `edited` while
        // preserving prior snapshots via copy-on-write.
        let before_visit = edited.clone();
        edited.visit_where_mut(
            |s| s.any_flag,
            |it| {
                it.tag = it.tag.wrapping_add(100_000);
            },
        );
        before_visit.assert_invariants();
        edited.assert_invariants();
        assert_eq!(before_visit.summary(), edited.summary());
        for i in 0..edited.len() {
            let old = before_visit.get(i).unwrap();
            let new = edited.get(i).unwrap();
            if old.flag {
                assert_eq!(new.tag, old.tag.wrapping_add(100_000));
            } else {
                assert_eq!(new.tag, old.tag);
            }
        }
    }

    #[test]
    fn randomized_splices_and_queries_match_reference_vec() {
        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let make_item = |rng: &mut dyn FnMut() -> u64| TestItem {
            len: ((rng() % 19) + 1) as usize,
            blocks: (rng() % 3) as usize,
            flag: rng().is_multiple_of(11),
            all_true: !rng().is_multiple_of(5),
            tag: 0,
        };

        let initial: Vec<TestItem> = (0..120).map(|_| make_item(&mut next_u64)).collect();
        let mut reference = initial.clone();
        let mut tree = SumTree::from_items(initial);
        tree.assert_invariants();

        for step in 0..400 {
            let len = reference.len();
            let a = (next_u64() as usize) % (len + 1);
            let b = (next_u64() as usize) % (len + 1);
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
            let repl_len = if next_u64().is_multiple_of(12) {
                (next_u64() % 80) as usize
            } else {
                (next_u64() % 10) as usize
            };
            let repl: Vec<TestItem> = (0..repl_len).map(|_| make_item(&mut next_u64)).collect();

            // Retain a snapshot on every 10th step to exercise copy-on-write
            // splits and concats on shared nodes as well as unshared ones.
            let saved = if step % 10 == 0 {
                Some((tree.clone(), reference.clone()))
            } else {
                None
            };

            let expected_removed: Vec<TestItem> =
                reference.splice(start..end, repl.iter().copied()).collect();
            let actual_removed = tree.splice(start..end, repl);
            assert_eq!(actual_removed, expected_removed, "step {step}");
            tree.assert_invariants();
            assert_eq!(tree.len(), reference.len(), "step {step}");
            assert_eq!(tree.summary(), slice_summary(&reference), "step {step}");

            if let Some((snap_tree, snap_ref)) = saved {
                snap_tree.assert_invariants();
                assert_eq!(snap_tree.len(), snap_ref.len(), "snapshot step {step}");
                assert_eq!(
                    snap_tree.summary(),
                    slice_summary(&snap_ref),
                    "snapshot summary step {step}"
                );
            }

            let new_len = reference.len();
            if new_len > 0 {
                let q1 = (next_u64() as usize) % (new_len + 1);
                let q2 = (next_u64() as usize) % (new_len + 1);
                let (lo, hi) = if q1 <= q2 { (q1, q2) } else { (q2, q1) };
                assert_eq!(
                    tree.summary_of_range(lo..hi),
                    slice_summary(&reference[lo..hi]),
                    "step {step} range {lo}..{hi}"
                );

                let iter_items: Vec<_> = tree.iter_range(lo..hi).map(|(_, _, &it)| it).collect();
                assert_eq!(iter_items, reference[lo..hi], "step {step}");

                let total_len = tree.summary().len;
                let probe = (next_u64() as usize) % (total_len + 2);
                let (idx, prefix) = tree.partition_point(|s| s.len <= probe);
                let mut acc = 0usize;
                let mut exp_idx = 0usize;
                for it in &reference {
                    if acc + it.len <= probe {
                        acc += it.len;
                        exp_idx += 1;
                    } else {
                        break;
                    }
                }
                assert_eq!(idx, exp_idx, "step {step} probe {probe}");
                assert_eq!(prefix, slice_summary(&reference[..exp_idx]), "step {step}");

                let first_flagged = tree.find_first_from(lo, |s| s.any_flag, |it| it.flag);
                let exp_flagged = reference[lo..]
                    .iter()
                    .position(|it| it.flag)
                    .map(|p| lo + p);
                assert_eq!(
                    first_flagged.map(|(i, _, _)| i),
                    exp_flagged,
                    "step {step} from {lo}"
                );
                if let Some((i, p, item)) = first_flagged {
                    assert_eq!(p, slice_summary(&reference[..i]));
                    assert_eq!(*item, reference[i]);
                }

                let last_flagged = tree.find_last_before(hi, |s| s.any_flag, |it| it.flag);
                let exp_last = reference[..hi].iter().rposition(|it| it.flag);
                assert_eq!(
                    last_flagged.map(|(i, _, _)| i),
                    exp_last,
                    "step {step} before {hi}"
                );
                if let Some((i, p, item)) = last_flagged {
                    assert_eq!(p, slice_summary(&reference[..i]));
                    assert_eq!(*item, reference[i]);
                }
            }

            let mut visited = Vec::new();
            tree.visit_where(
                |s| s.any_flag,
                |idx, prefix, &item| {
                    visited.push((idx, prefix, item));
                },
            );
            let mut exp_visited = Vec::new();
            let mut running = TestSummary::default();
            for (i, &it) in reference.iter().enumerate() {
                if it.flag {
                    exp_visited.push((i, running, it));
                }
                running = running.add(it.summary());
            }
            assert_eq!(visited, exp_visited, "step {step}");

            if !reference.is_empty() {
                let start = (next_u64() as usize) % (reference.len() + 1);
                let limit = ((next_u64() as usize) % 4) + 1;
                let mut from_visited = Vec::new();
                tree.visit_where_from(
                    start,
                    |s| s.any_flag,
                    |idx, prefix, &item| {
                        from_visited.push((idx, prefix, item));
                        if from_visited.len() >= limit {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                );
                let exp_from: Vec<_> = exp_visited
                    .iter()
                    .copied()
                    .filter(|&(i, _, _)| i >= start)
                    .take(limit)
                    .collect();
                assert_eq!(from_visited, exp_from, "step {step} start {start}");
            }
        }
    }
}
