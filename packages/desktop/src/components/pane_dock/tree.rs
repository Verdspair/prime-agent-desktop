//! Pure binary layout tree with deterministic SplitId derived from boundary anchor leaves.
//! Zero GPUI dependency, zero `thread_local`, zero counters, zero `Vec<usize>` path addressing.

use std::collections::BTreeSet;

pub type LeafId = String;

/// Stable identity of a Split node derived from the two extreme leaves bordering its divider:
/// `left_anchor` = leftmost leaf of `before`, `right_anchor` = leftmost leaf of `after`.
///
/// Uniqueness proof: in a strict binary tree, distinct Split nodes have either disjoint leaf sets
/// or nested leaf sets. Disjoint sets cannot share both anchor leaves. For nested ancestor/descendant
/// splits, one anchor leaf lies in the other split's sibling half, so both anchors cannot coincide.
/// Consequently `SplitId` identifies a Split without adding any field to `TileNode` and without counters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SplitId {
    pub left_anchor: LeafId,
    pub right_anchor: LeafId,
}

impl SplitId {
    pub fn new(left: impl Into<LeafId>, right: impl Into<LeafId>) -> Self {
        Self { left_anchor: left.into(), right_anchor: right.into() }
    }

    pub fn as_element_key(&self) -> String {
        format!("split:{}|{}", self.left_anchor, self.right_anchor)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Left and right columns (vertical divider). `before` is on the left.
    Horizontal,
    /// Top and bottom rows (horizontal divider). `before` is on the top.
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropEdge {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

impl DropEdge {
    pub fn direction(self) -> Option<Direction> {
        match self {
            Self::Left | Self::Right => Some(Direction::Horizontal),
            Self::Top | Self::Bottom => Some(Direction::Vertical),
            Self::Center => None,
        }
    }

    pub fn side(self) -> Option<Side> {
        match self {
            Self::Left | Self::Top => Some(Side::Before),
            Self::Right | Self::Bottom => Some(Side::After),
            Self::Center => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LeafData<T> {
    pub id: LeafId,
    pub payload: T,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node<T> {
    Leaf(LeafData<T>),
    Split {
        direction: Direction,
        ratio: f32,
        before: Box<Node<T>>,
        after: Box<Node<T>>,
    },
}

#[allow(dead_code)]
pub type Tree<T> = Node<T>;

pub fn leftmost_leaf_id<T>(node: &Node<T>) -> &str {
    match node {
        Node::Leaf(l) => &l.id,
        Node::Split { before, .. } => leftmost_leaf_id(before),
    }
}

pub fn split_id_of<T>(before: &Node<T>, after: &Node<T>) -> SplitId {
    SplitId {
        left_anchor: leftmost_leaf_id(before).to_string(),
        right_anchor: leftmost_leaf_id(after).to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RatioBounds {
    pub min: f32,
    pub max: f32,
    pub min_leaf_px: f32,
}

impl Default for RatioBounds {
    fn default() -> Self {
        Self { min: 0.12, max: 0.88, min_leaf_px: 80.0 }
    }
}

impl RatioBounds {
    pub fn clamp_for_span(&self, ratio: f32, inner_span_px: f32) -> f32 {
        let ratio = if ratio.is_finite() { ratio } else { 0.5 };
        if inner_span_px <= 1.0 || !inner_span_px.is_finite() {
            return self.clamp_default(ratio);
        }
        let min_px_ratio = (self.min_leaf_px / inner_span_px).clamp(0.0, 0.45);
        let lo = self.min.max(min_px_ratio).min(0.5);
        let hi = self.max.min(1.0 - min_px_ratio).max(0.5);
        ratio.clamp(lo, hi)
    }

    pub fn clamp_default(&self, ratio: f32) -> f32 {
        let (lo, hi) = if self.min <= self.max { (self.min, self.max) } else { (self.max, self.min) };
        if ratio.is_finite() { ratio.clamp(lo, hi) } else { 0.5 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneCommand<T> {
    ResizeSplit {
        split_id: SplitId,
        ratio: f32,
        inner_axis_span_px: Option<f32>,
    },
    MovePane {
        src_leaf_id: LeafId,
        anchor_leaf_id: LeafId,
        direction: Direction,
        side: Side,
        ratio: f32,
    },
    DockPane {
        src_leaf_id: LeafId,
        target_leaf_id: LeafId,
        edge: DropEdge,
        ratio: f32,
    },
    SwapPane {
        leaf_a: LeafId,
        leaf_b: LeafId,
    },
    SplitLeaf {
        target_leaf_id: LeafId,
        new_leaf: LeafData<T>,
        direction: Direction,
        side: Side,
        ratio: f32,
    },
    ClosePane {
        leaf_id: LeafId,
    },
    ZoomPane {
        leaf_id: Option<LeafId>,
    },
    EqualizeSplit {
        split_id: SplitId,
    },
    BalanceTree,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TreeMutationResult {
    pub changed: bool,
    pub structural_changed: bool,
    pub removed_split_ids: Vec<SplitId>,
    pub created_split_id: Option<SplitId>,
    pub zoomed_leaf_after: Option<LeafId>,
    pub reason: Option<&'static str>,
}

impl TreeMutationResult {
    fn unchanged(zoom: Option<LeafId>, reason: &'static str) -> Self {
        Self {
            changed: false,
            structural_changed: false,
            removed_split_ids: Vec::new(),
            created_split_id: None,
            zoomed_leaf_after: zoom,
            reason: Some(reason),
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry<T> {
    pub label: String,
    pub actor: String,
    pub tree: Node<T>,
    pub zoomed_leaf: Option<LeafId>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutHistory<T> {
    undo: Vec<HistoryEntry<T>>,
    redo: Vec<HistoryEntry<T>>,
    capacity: usize,
}

impl<T: Clone> Default for LayoutHistory<T> {
    fn default() -> Self {
        Self { undo: Vec::new(), redo: Vec::new(), capacity: 50 }
    }
}

#[allow(dead_code)]
impl<T: Clone> LayoutHistory<T> {
    pub fn with_capacity(capacity: usize) -> Self {
        Self { undo: Vec::new(), redo: Vec::new(), capacity: capacity.max(1) }
    }

    pub fn can_undo(&self) -> bool { !self.undo.is_empty() }
    pub fn can_redo(&self) -> bool { !self.redo.is_empty() }
    pub fn undo_len(&self) -> usize { self.undo.len() }
    pub fn redo_len(&self) -> usize { self.redo.len() }

    pub fn peek_undo(&self) -> Option<&HistoryEntry<T>> { self.undo.last() }
    pub fn discard_last_undo(&mut self) -> bool { self.undo.pop().is_some() }

    pub fn record(&mut self, label: &str, actor: &str, tree: &Node<T>, zoomed_leaf: &Option<LeafId>) {
        self.undo.push(HistoryEntry {
            label: label.to_string(),
            actor: actor.to_string(),
            tree: tree.clone(),
            zoomed_leaf: zoomed_leaf.clone(),
        });
        if self.undo.len() > self.capacity {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn undo(&mut self, tree: &mut Node<T>, zoomed_leaf: &mut Option<LeafId>) -> bool {
        if let Some(entry) = self.undo.pop() {
            self.redo.push(HistoryEntry {
                label: entry.label,
                actor: entry.actor,
                tree: tree.clone(),
                zoomed_leaf: zoomed_leaf.clone(),
            });
            *tree = entry.tree;
            *zoomed_leaf = entry.zoomed_leaf;
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self, tree: &mut Node<T>, zoomed_leaf: &mut Option<LeafId>) -> bool {
        if let Some(entry) = self.redo.pop() {
            self.undo.push(HistoryEntry {
                label: entry.label,
                actor: entry.actor,
                tree: tree.clone(),
                zoomed_leaf: zoomed_leaf.clone(),
            });
            *tree = entry.tree;
            *zoomed_leaf = entry.zoomed_leaf;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

pub fn find_leaf<'a, T>(node: &'a Node<T>, id: &str) -> Option<&'a LeafData<T>> {
    match node {
        Node::Leaf(l) if l.id == id => Some(l),
        Node::Leaf(_) => None,
        Node::Split { before, after, .. } => find_leaf(before, id).or_else(|| find_leaf(after, id)),
    }
}

pub fn contains_leaf<T>(node: &Node<T>, id: &str) -> bool { find_leaf(node, id).is_some() }

pub fn leaf_count<T>(node: &Node<T>) -> usize {
    match node {
        Node::Leaf(_) => 1,
        Node::Split { before, after, .. } => leaf_count(before) + leaf_count(after),
    }
}

pub fn collect_leaf_ids<T>(node: &Node<T>) -> Vec<LeafId> {
    let mut out = Vec::new();
    match node {
        Node::Leaf(l) => out.push(l.id.clone()),
        Node::Split { before, after, .. } => {
            out.extend(collect_leaf_ids(before));
            out.extend(collect_leaf_ids(after));
        }
    }
    out
}

pub fn collect_split_ids<T>(node: &Node<T>) -> Vec<SplitId> {
    let mut out = Vec::new();
    fn walk<T>(n: &Node<T>, out: &mut Vec<SplitId>) {
        if let Node::Split { before, after, .. } = n {
            out.push(split_id_of(before, after));
            walk(before, out);
            walk(after, out);
        }
    }
    walk(node, &mut out);
    out
}

#[allow(dead_code)]
pub fn find_resize_split_id<T>(node: &Node<T>, before_id: &str, after_id: &str, direction: Direction) -> Option<SplitId> {
    match node {
        Node::Leaf(_) => None,
        Node::Split { direction: d, before, after, .. } => {
            if *d == direction && contains_leaf(before, before_id) && contains_leaf(after, after_id) {
                return Some(split_id_of(before, after));
            }
            find_resize_split_id(before, before_id, after_id, direction)
                .or_else(|| find_resize_split_id(after, before_id, after_id, direction))
        }
    }
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

/// Detach a leaf. The parent Split is replaced by the surviving sibling subtree,
/// which removes degree-1 Splits structurally and never creates unary nodes.
pub fn detach_leaf<T: Clone>(node: &mut Node<T>, target_id: &str) -> Option<LeafData<T>> {
    match node {
        Node::Leaf(_) => None,
        Node::Split { before, after, .. } => {
            if let Node::Leaf(l) = before.as_ref() {
                if l.id == target_id {
                    let removed = l.clone();
                    *node = (**after).clone();
                    return Some(removed);
                }
            }
            if let Node::Leaf(l) = after.as_ref() {
                if l.id == target_id {
                    let removed = l.clone();
                    *node = (**before).clone();
                    return Some(removed);
                }
            }
            detach_leaf(before, target_id).or_else(|| detach_leaf(after, target_id))
        }
    }
}

pub fn wrap_leaf_with_split<T: Clone>(
    node: &mut Node<T>,
    target_id: &str,
    new_leaf: LeafData<T>,
    direction: Direction,
    side: Side,
    ratio: f32,
) -> bool {
    match node {
        Node::Leaf(l) if l.id == target_id => {
            let existing = node.clone();
            let nl = Node::Leaf(new_leaf);
            let (before, after) = match side {
                Side::Before => (nl, existing),
                Side::After => (existing, nl),
            };
            *node = Node::Split { direction, ratio, before: Box::new(before), after: Box::new(after) };
            true
        }
        Node::Leaf(_) => false,
        Node::Split { before, after, .. } => {
            wrap_leaf_with_split(before, target_id, new_leaf.clone(), direction, side, ratio)
                || wrap_leaf_with_split(after, target_id, new_leaf, direction, side, ratio)
        }
    }
}

pub fn swap_leaves<T: Clone>(node: &mut Node<T>, a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    let (Some(la), Some(lb)) = (find_leaf(node, a).cloned(), find_leaf(node, b).cloned()) else {
        return false;
    };
    fn apply<T: Clone>(node: &mut Node<T>, a: &str, b: &str, la: &LeafData<T>, lb: &LeafData<T>) {
        match node {
            Node::Leaf(l) if l.id == a => *node = Node::Leaf(lb.clone()),
            Node::Leaf(l) if l.id == b => *node = Node::Leaf(la.clone()),
            Node::Leaf(_) => {}
            Node::Split { before, after, .. } => {
                apply(before, a, b, la, lb);
                apply(after, a, b, la, lb);
            }
        }
    }
    apply(node, a, b, &la, &lb);
    true
}

fn find_split_mut_by_key<'a, T>(
    node: &'a mut Node<T>,
    key: &SplitId,
) -> Option<&'a mut f32> {
    match node {
        Node::Leaf(_) => None,
        Node::Split { ratio, before, after, .. } => {
            if &split_id_of(before, after) == key {
                Some(ratio)
            } else {
                if let Some(found) = find_split_mut_by_key(before, key) {
                    return Some(found);
                }
                find_split_mut_by_key(after, key)
            }
        }
    }
}

fn balance_node<T>(node: &mut Node<T>, changed: &mut bool) {
    match node {
        Node::Leaf(_) => {}
        Node::Split { ratio, before, after, .. } => {
            if (*ratio - 0.5).abs() > 1e-6 {
                *ratio = 0.5;
                *changed = true;
            }
            balance_node(before, changed);
            balance_node(after, changed);
        }
    }
}

fn split_set<T>(t: &Node<T>) -> BTreeSet<SplitId> {
    collect_split_ids(t).into_iter().collect()
}

/// Pure Reducer shared by human drag, buttons, keyboard and model commands.
pub fn reduce<T: Clone>(
    tree: &mut Node<T>,
    zoomed_leaf: &mut Option<LeafId>,
    cmd: PaneCommand<T>,
    bounds: RatioBounds,
) -> TreeMutationResult {
    match cmd {
        PaneCommand::ResizeSplit { split_id, ratio, inner_axis_span_px } => {
            if !ratio.is_finite() {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "non_finite_ratio");
            }
            let r = match inner_axis_span_px {
                Some(span) => bounds.clamp_for_span(ratio, span),
                None => bounds.clamp_default(ratio),
            };
            let Some(cur_ratio) = find_split_mut_by_key(tree, &split_id) else {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "split_not_found");
            };
            if (*cur_ratio - r).abs() < 1e-7 {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "ratio_unchanged");
            }
            *cur_ratio = r;
            // Unzoom on resize so the divider being moved is visible.
            let unzoomed = zoomed_leaf.take().is_some();
            TreeMutationResult {
                changed: true,
                structural_changed: false,
                removed_split_ids: Vec::new(),
                created_split_id: Some(split_id),
                zoomed_leaf_after: None,
                reason: if unzoomed { Some("unzoomed_for_resize_visibility") } else { None },
            }
        }
        PaneCommand::MovePane { src_leaf_id, anchor_leaf_id, direction, side, ratio } => {
            if src_leaf_id == anchor_leaf_id {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "source_equals_anchor");
            }
            if !ratio.is_finite() || ratio <= 0.0 || ratio >= 1.0 {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "ratio_out_of_range");
            }
            if !contains_leaf(tree, &src_leaf_id) || !contains_leaf(tree, &anchor_leaf_id) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "leaf_not_found");
            }
            let before_set = split_set(tree);
            let mut working = tree.clone();
            let Some(moved) = detach_leaf(&mut working, &src_leaf_id) else {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "detach_failed");
            };
            if !contains_leaf(&working, &anchor_leaf_id) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "anchor_detached");
            }
            let r = bounds.clamp_default(ratio);
            if !wrap_leaf_with_split(&mut working, &anchor_leaf_id, moved, direction, side, r) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "anchor_replace_failed");
            }
            let after_set = split_set(&working);
            let removed: Vec<SplitId> = before_set.difference(&after_set).cloned().collect();
            let created_key = {
                // Find split directly containing anchor with matching direction & ratio (the newly created one).
                find_split_wrapping_anchor(&working, &anchor_leaf_id)
            };
            *tree = working;
            *zoomed_leaf = None;
            TreeMutationResult {
                changed: true,
                structural_changed: true,
                removed_split_ids: removed,
                created_split_id: created_key,
                zoomed_leaf_after: None,
                reason: None,
            }
        }
        PaneCommand::DockPane { src_leaf_id, target_leaf_id, edge, ratio } => {
            match (edge.direction(), edge.side()) {
                (Some(dir), Some(side)) => reduce(
                    tree, zoomed_leaf,
                    PaneCommand::MovePane { src_leaf_id, anchor_leaf_id: target_leaf_id, direction: dir, side, ratio },
                    bounds,
                ),
                _ => reduce(tree, zoomed_leaf, PaneCommand::SwapPane { leaf_a: src_leaf_id, leaf_b: target_leaf_id }, bounds),
            }
        }
        PaneCommand::SwapPane { leaf_a, leaf_b } => {
            if leaf_a == leaf_b {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "swap_same_leaf");
            }
            if !swap_leaves(tree, &leaf_a, &leaf_b) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "swap_leaf_missing");
            }
            *zoomed_leaf = None;
            TreeMutationResult {
                changed: true,
                structural_changed: true,
                removed_split_ids: Vec::new(),
                created_split_id: None,
                zoomed_leaf_after: None,
                reason: None,
            }
        }
        PaneCommand::SplitLeaf { target_leaf_id, new_leaf, direction, side, ratio } => {
            if contains_leaf(tree, &new_leaf.id) || !contains_leaf(tree, &target_leaf_id) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "duplicate_or_missing_leaf");
            }
            if !ratio.is_finite() || ratio <= 0.0 || ratio >= 1.0 {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "ratio_out_of_range");
            }
            let r = bounds.clamp_default(ratio);
            if !wrap_leaf_with_split(tree, &target_leaf_id, new_leaf, direction, side, r) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "target_missing");
            }
            let key = find_split_wrapping_anchor(tree, &target_leaf_id);
            *zoomed_leaf = None;
            TreeMutationResult {
                changed: true,
                structural_changed: true,
                removed_split_ids: Vec::new(),
                created_split_id: key,
                zoomed_leaf_after: None,
                reason: None,
            }
        }
        PaneCommand::ClosePane { leaf_id } => {
            if leaf_count(tree) <= 1 {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "cannot_close_last_leaf");
            }
            if !contains_leaf(tree, &leaf_id) {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "leaf_not_found");
            }
            let before_set = split_set(tree);
            let _ = detach_leaf(tree, &leaf_id);
            let after_set = split_set(tree);
            let removed: Vec<SplitId> = before_set.difference(&after_set).cloned().collect();
            if zoomed_leaf.as_deref() == Some(leaf_id.as_str()) {
                *zoomed_leaf = None;
            }
            TreeMutationResult {
                changed: true,
                structural_changed: true,
                removed_split_ids: removed,
                created_split_id: None,
                zoomed_leaf_after: zoomed_leaf.clone(),
                reason: None,
            }
        }
        PaneCommand::ZoomPane { leaf_id } => {
            if let Some(ref id) = leaf_id {
                if !contains_leaf(tree, id) {
                    return TreeMutationResult::unchanged(zoomed_leaf.clone(), "zoom_target_missing");
                }
            }
            if *zoomed_leaf == leaf_id {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "zoom_unchanged");
            }
            *zoomed_leaf = leaf_id;
            TreeMutationResult {
                changed: true,
                structural_changed: false,
                removed_split_ids: Vec::new(),
                created_split_id: None,
                zoomed_leaf_after: zoomed_leaf.clone(),
                reason: None,
            }
        }
        PaneCommand::EqualizeSplit { split_id } => reduce(
            tree, zoomed_leaf,
            PaneCommand::ResizeSplit { split_id, ratio: 0.5, inner_axis_span_px: None },
            bounds,
        ),
        PaneCommand::BalanceTree => {
            let mut changed = false;
            balance_node(tree, &mut changed);
            if !changed {
                return TreeMutationResult::unchanged(zoomed_leaf.clone(), "already_balanced");
            }
            *zoomed_leaf = None;
            TreeMutationResult {
                changed: true,
                structural_changed: false,
                removed_split_ids: Vec::new(),
                created_split_id: None,
                zoomed_leaf_after: None,
                reason: None,
            }
        }
    }
}

fn find_split_wrapping_anchor<T>(node: &Node<T>, anchor_id: &str) -> Option<SplitId> {
    // The new split created by wrapping anchor directly contains anchor as a direct child leaf.
    match node {
        Node::Leaf(_) => None,
        Node::Split { before, after, .. } => {
            let direct_before = matches!(before.as_ref(), Node::Leaf(l) if l.id == anchor_id);
            let direct_after = matches!(after.as_ref(), Node::Leaf(l) if l.id == anchor_id);
            if direct_before || direct_after {
                return Some(split_id_of(before, after));
            }
            find_split_wrapping_anchor(before, anchor_id).or_else(|| find_split_wrapping_anchor(after, anchor_id))
        }
    }
}

#[allow(dead_code)]
pub fn reduce_with_history<T: Clone>(
    tree: &mut Node<T>,
    zoomed_leaf: &mut Option<LeafId>,
    history: &mut LayoutHistory<T>,
    cmd: PaneCommand<T>,
    bounds: RatioBounds,
    label: &str,
    actor: &str,
    record_history: bool,
) -> TreeMutationResult {
    let snapshot = tree.clone();
    let snapshot_zoom = zoomed_leaf.clone();
    let res = reduce(tree, zoomed_leaf, cmd, bounds);
    if res.changed && record_history {
        history.record(label, actor, &snapshot, &snapshot_zoom);
    }
    res
}
