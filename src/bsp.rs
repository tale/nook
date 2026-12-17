//! Binary space partitioning tree for one workspace.
//!
//! Layout is pure: the tree plus an area gives every window its rect. Direction
//! queries work on those rects rather than on tree shape, so focus moves to the
//! window that is visually adjacent.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn inset(self, d: f64) -> Rect {
        Rect {
            x: self.x + d,
            y: self.y + d,
            w: (self.w - 2.0 * d).max(1.0),
            h: (self.h - 2.0 * d).max(1.0),
        }
    }

    pub fn max_x(self) -> f64 {
        self.x + self.w
    }

    pub fn max_y(self) -> f64 {
        self.y + self.h
    }

    pub fn contains(self, (px, py): (f64, f64)) -> bool {
        px >= self.x && px < self.max_x() && py >= self.y && py < self.max_y()
    }

    fn round(self) -> Rect {
        Rect {
            x: self.x.round(),
            y: self.y.round(),
            w: self.w.round(),
            h: self.h.round(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// Horizontal splits place children side by side. Vertical splits stack them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Horizontal,
    Vertical,
}

// Keeps a resized split from collapsing a window to nothing.
const MIN_RATIO: f64 = 0.1;
const MAX_RATIO: f64 = 0.9;

// Rounded layout rects can leave adjacent edges a pixel apart.
const EDGE_TOLERANCE: f64 = 2.0;

#[derive(Debug)]
enum Node {
    Leaf(u32),
    Split {
        axis: Axis,
        ratio: f64,
        first: Box<Node>,
        second: Box<Node>,
    },
}

#[derive(Debug, Default)]
pub struct Tree {
    root: Option<Node>,
}

impl Tree {
    pub fn contains(&self, wid: u32) -> bool {
        self.root.as_ref().is_some_and(|root| root.contains(wid))
    }

    pub fn windows(&self) -> Vec<u32> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            root.collect(&mut out);
        }
        out
    }

    /// Splits `near` (or the last window) along its longer side and puts the
    /// new window in the second half.
    pub fn insert(&mut self, wid: u32, near: Option<u32>, area: Rect) {
        if self.contains(wid) {
            return;
        }

        let Some(root) = &self.root else {
            self.root = Some(Node::Leaf(wid));
            return;
        };

        let target = near.filter(|&n| root.contains(n)).unwrap_or_else(|| root.last_leaf());

        let rect = self
            .layout(area, 0.0)
            .into_iter()
            .find(|&(w, _)| w == target)
            .map_or(area, |(_, r)| r);

        let axis = if rect.w >= rect.h {
            Axis::Horizontal
        } else {
            Axis::Vertical
        };

        let Some(leaf) = self.root.as_mut().and_then(|r| r.find_mut(target)) else {
            return;
        };

        let old = std::mem::replace(leaf, Node::Leaf(wid));
        *leaf = Node::Split {
            axis,
            ratio: 0.5,
            first: Box::new(old),
            second: Box::new(Node::Leaf(wid)),
        };
    }

    pub fn remove(&mut self, wid: u32) {
        self.root = self.root.take().and_then(|root| root.without(wid));
    }

    pub fn layout(&self, area: Rect, gap: f64) -> Vec<(u32, Rect)> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            root.layout_into(area, gap, &mut out);
        }
        out
    }

    /// The window whose rect is nearest to `wid` in `dir` and overlaps it on
    /// the other axis.
    pub fn neighbor(&self, wid: u32, dir: Dir, area: Rect) -> Option<u32> {
        let rects = self.layout(area, 0.0);
        let &(_, cur) = rects.iter().find(|&&(w, _)| w == wid)?;

        rects
            .iter()
            .filter(|&&(w, _)| w != wid)
            .filter_map(|&(w, r)| {
                let (distance, overlap) = match dir {
                    Dir::Left => (cur.x - r.max_x(), overlap(cur.y, cur.max_y(), r.y, r.max_y())),
                    Dir::Right => (r.x - cur.max_x(), overlap(cur.y, cur.max_y(), r.y, r.max_y())),
                    Dir::Up => (cur.y - r.max_y(), overlap(cur.x, cur.max_x(), r.x, r.max_x())),
                    Dir::Down => (r.y - cur.max_y(), overlap(cur.x, cur.max_x(), r.x, r.max_x())),
                };
                (distance >= -EDGE_TOLERANCE && overlap > 0.0).then_some((w, distance, overlap))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)))
            .map(|(w, _, _)| w)
    }

    pub fn swap(&mut self, a: u32, b: u32) {
        if let Some(root) = &mut self.root {
            root.swap(a, b);
        }
    }

    /// Pushes the divider nearest to `wid` that runs across `dir`.
    pub fn resize(&mut self, wid: u32, dir: Dir, step: f64) {
        let (axis, delta) = match dir {
            Dir::Left => (Axis::Horizontal, -step),
            Dir::Right => (Axis::Horizontal, step),
            Dir::Up => (Axis::Vertical, -step),
            Dir::Down => (Axis::Vertical, step),
        };

        if let Some(root) = &mut self.root {
            root.push_divider(wid, axis, delta);
        }
    }

    pub fn balance(&mut self) {
        if let Some(root) = &mut self.root {
            root.balance();
        }
    }

    /// Flips the split that holds `wid` directly.
    pub fn toggle_split(&mut self, wid: u32) {
        if let Some(root) = &mut self.root {
            root.toggle_parent(wid);
        }
    }
}

impl Node {
    fn contains(&self, wid: u32) -> bool {
        match self {
            Node::Leaf(w) => *w == wid,
            Node::Split { first, second, .. } => first.contains(wid) || second.contains(wid),
        }
    }

    fn collect(&self, out: &mut Vec<u32>) {
        match self {
            Node::Leaf(w) => out.push(*w),
            Node::Split { first, second, .. } => {
                first.collect(out);
                second.collect(out);
            }
        }
    }

    fn last_leaf(&self) -> u32 {
        match self {
            Node::Leaf(w) => *w,
            Node::Split { second, .. } => second.last_leaf(),
        }
    }

    fn find_mut(&mut self, wid: u32) -> Option<&mut Node> {
        match self {
            Node::Leaf(w) if *w == wid => Some(self),
            Node::Leaf(_) => None,
            Node::Split { first, second, .. } => {
                if first.contains(wid) {
                    first.find_mut(wid)
                } else {
                    second.find_mut(wid)
                }
            }
        }
    }

    fn without(self, wid: u32) -> Option<Node> {
        match self {
            Node::Leaf(w) if w == wid => None,
            Node::Leaf(_) => Some(self),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.without(wid), second.without(wid)) {
                (Some(first), Some(second)) => Some(Node::Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
        }
    }

    fn layout_into(&self, r: Rect, gap: f64, out: &mut Vec<(u32, Rect)>) {
        match self {
            Node::Leaf(w) => out.push((*w, r.round())),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (a, b) = split(r, *axis, *ratio, gap);
                first.layout_into(a, gap, out);
                second.layout_into(b, gap, out);
            }
        }
    }

    fn swap(&mut self, a: u32, b: u32) {
        match self {
            Node::Leaf(w) if *w == a => *w = b,
            Node::Leaf(w) if *w == b => *w = a,
            Node::Leaf(_) => {}
            Node::Split { first, second, .. } => {
                first.swap(a, b);
                second.swap(a, b);
            }
        }
    }

    // None: `wid` is not below this node. Some(moved): whether a divider moved.
    // Recursion returns from the leaf upward, so the nearest ancestor wins.
    fn push_divider(&mut self, wid: u32, want: Axis, delta: f64) -> Option<bool> {
        match self {
            Node::Leaf(w) => (*w == wid).then_some(false),
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let moved = first
                    .push_divider(wid, want, delta)
                    .or_else(|| second.push_divider(wid, want, delta))?;

                if moved || *axis != want {
                    return Some(moved);
                }

                *ratio = (*ratio + delta).clamp(MIN_RATIO, MAX_RATIO);
                Some(true)
            }
        }
    }

    fn balance(&mut self) {
        if let Node::Split {
            ratio, first, second, ..
        } = self
        {
            *ratio = 0.5;
            first.balance();
            second.balance();
        }
    }

    fn toggle_parent(&mut self, wid: u32) -> bool {
        let Node::Split {
            axis, first, second, ..
        } = self
        else {
            return false;
        };

        let is_parent = matches!(**first, Node::Leaf(w) if w == wid) || matches!(**second, Node::Leaf(w) if w == wid);

        if is_parent {
            *axis = match axis {
                Axis::Horizontal => Axis::Vertical,
                Axis::Vertical => Axis::Horizontal,
            };
            return true;
        }

        first.toggle_parent(wid) || second.toggle_parent(wid)
    }
}

fn split(r: Rect, axis: Axis, ratio: f64, gap: f64) -> (Rect, Rect) {
    match axis {
        Axis::Horizontal => {
            let avail = (r.w - gap).max(2.0);
            let w = avail * ratio;
            (
                Rect { w, ..r },
                Rect {
                    x: r.x + w + gap,
                    w: avail - w,
                    ..r
                },
            )
        }
        Axis::Vertical => {
            let avail = (r.h - gap).max(2.0);
            let h = avail * ratio;
            (
                Rect { h, ..r },
                Rect {
                    y: r.y + h + gap,
                    h: avail - h,
                    ..r
                },
            )
        }
    }
}

fn overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> f64 {
    a1.min(b1) - a0.max(b0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1000.0,
        h: 600.0,
    };

    fn rect_of(tree: &Tree, wid: u32) -> Rect {
        tree.layout(AREA, 0.0).into_iter().find(|&(w, _)| w == wid).unwrap().1
    }

    #[test]
    fn insert_splits_along_longer_side() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);
        tree.insert(3, Some(2), AREA);

        assert_eq!(
            rect_of(&tree, 1),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 500.0,
                h: 600.0
            }
        );
        assert_eq!(
            rect_of(&tree, 2),
            Rect {
                x: 500.0,
                y: 0.0,
                w: 500.0,
                h: 300.0
            }
        );
        assert_eq!(
            rect_of(&tree, 3),
            Rect {
                x: 500.0,
                y: 300.0,
                w: 500.0,
                h: 300.0
            }
        );
    }

    #[test]
    fn gaps_separate_windows() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);

        let rects = tree.layout(AREA, 10.0);
        assert_eq!(rects[0].1.w, 495.0);
        assert_eq!(rects[1].1.x, 505.0);
    }

    #[test]
    fn remove_collapses_parent() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);
        tree.insert(3, Some(2), AREA);

        tree.remove(2);
        assert!(!tree.contains(2));
        assert_eq!(
            rect_of(&tree, 3),
            Rect {
                x: 500.0,
                y: 0.0,
                w: 500.0,
                h: 600.0
            }
        );

        tree.remove(1);
        tree.remove(3);
        assert!(tree.windows().is_empty());
    }

    #[test]
    fn neighbor_follows_geometry() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);
        tree.insert(3, Some(2), AREA);

        assert_eq!(tree.neighbor(1, Dir::Right, AREA), Some(2));
        assert_eq!(tree.neighbor(3, Dir::Left, AREA), Some(1));
        assert_eq!(tree.neighbor(2, Dir::Down, AREA), Some(3));
        assert_eq!(tree.neighbor(3, Dir::Up, AREA), Some(2));
        assert_eq!(tree.neighbor(1, Dir::Left, AREA), None);
    }

    #[test]
    fn resize_moves_nearest_matching_divider() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);
        tree.insert(3, Some(2), AREA);

        tree.resize(3, Dir::Left, 0.1);
        assert_eq!(rect_of(&tree, 1).w, 400.0);

        tree.resize(3, Dir::Up, 0.1);
        assert_eq!(rect_of(&tree, 2).h, 240.0);

        for _ in 0..20 {
            tree.resize(1, Dir::Left, 0.1);
        }
        assert_eq!(rect_of(&tree, 1).w, 100.0);
    }

    #[test]
    fn swap_balance_and_toggle() {
        let mut tree = Tree::default();
        tree.insert(1, None, AREA);
        tree.insert(2, Some(1), AREA);
        tree.resize(1, Dir::Right, 0.2);

        tree.swap(1, 2);
        assert_eq!(tree.windows(), vec![2, 1]);

        tree.balance();
        assert_eq!(rect_of(&tree, 2).w, 500.0);

        tree.toggle_split(1);
        assert_eq!(
            rect_of(&tree, 1),
            Rect {
                x: 0.0,
                y: 300.0,
                w: 1000.0,
                h: 300.0
            }
        );
    }
}
