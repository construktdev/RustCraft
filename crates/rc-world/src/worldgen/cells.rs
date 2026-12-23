//! A set of positions that iterates in the same order as the game's.
//!
//! Trees and moss patches remember their blocks in a hash table and then keep rolling dice in its
//! order. It therefore has to match bucket for bucket.

use rc_protocol::BlockPos;

const NONE: u32 = u32::MAX;
/// This many entries turn a bucket into a search tree.
const CROWDED: usize = 8;

#[derive(Clone, Debug)]
struct Entry {
    p: BlockPos,
    hash: i32,
    /// Next entry in the same bucket
    next: u32,
    /// Position in the search tree: left and right
    children: [u32; 2],
    parent: u32,
    red: bool,
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
    first: u32,
    /// Last entry, only maintained in ordinary buckets
    last: u32,
    /// Root, if the bucket is a search tree
    root: u32,
}

const EMPTY: Bucket = Bucket { first: NONE, last: NONE, root: NONE };

#[derive(Clone, Debug)]
pub struct Cells {
    buckets: Vec<Bucket>,
    entries: Vec<Entry>,
    len: usize,
}

impl Default for Cells {
    fn default() -> Self {
        Self { buckets: vec![EMPTY; 16], entries: Vec::new(), len: 0 }
    }
}

const fn spread(p: BlockPos) -> i32 {
    let hash = p.y.wrapping_add(p.z.wrapping_mul(31)).wrapping_mul(31).wrapping_add(p.x) as u32;
    (hash ^ hash >> 16) as i32
}

impl Cells {
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    const fn slot(&self, hash: i32) -> usize {
        hash as usize & (self.buckets.len() - 1)
    }

    pub fn contains(&self, p: BlockPos) -> bool {
        self.bucket(self.slot(spread(p))).any(|other| other == p)
    }

    fn bucket(&self, slot: usize) -> impl Iterator<Item = BlockPos> {
        let mut at = self.buckets[slot].first;
        std::iter::from_fn(move || {
            let entry = self.entries.get(at as usize)?;
            at = entry.next;
            Some(entry.p)
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = BlockPos> {
        (0..self.buckets.len()).flat_map(|slot| self.bucket(slot))
    }

    pub fn insert(&mut self, p: BlockPos) -> bool {
        let hash = spread(p);
        let slot = self.slot(hash);
        let mut depth = 0;
        for other in self.bucket(slot) {
            if other == p {
                return false;
            }
            depth += 1;
        }
        let new = self.entries.len() as u32;
        self.entries.push(Entry { p, hash, next: NONE, children: [NONE; 2], parent: NONE, red: false });
        self.len += 1;
        if self.buckets[slot].root != NONE {
            // In the search tree the new entry follows the one it hangs under.
            let parent = self.attach(slot, new);
            self.at(new).next = self.at(parent).next;
            self.at(parent).next = new;
            self.root_to_front(slot);
        } else {
            self.append(slot, new);
            if depth >= CROWDED {
                // Small tables grow early instead.
                if self.buckets.len() < 64 { self.grow() } else { self.treeify(slot) }
            }
        }
        if self.len > self.buckets.len() / 4 * 3 {
            self.grow();
        }
        true
    }

    fn at(&mut self, entry: u32) -> &mut Entry {
        &mut self.entries[entry as usize]
    }

    fn append(&mut self, slot: usize, entry: u32) {
        let last = std::mem::replace(&mut self.buckets[slot].last, entry);
        if self.buckets[slot].first == NONE {
            self.buckets[slot].first = entry;
        } else {
            self.at(last).next = entry;
        }
    }

    fn grow(&mut self) {
        let size = self.buckets.len();
        self.buckets.resize(size * 2, EMPTY);
        for slot in 0..size {
            let old = std::mem::replace(&mut self.buckets[slot], EMPTY);
            let mut counts = [0; 2];
            let mut at = old.first;
            while at != NONE {
                let next = std::mem::replace(&mut self.at(at).next, NONE);
                let to = self.slot(self.entries[at as usize].hash);
                counts[usize::from(to != slot)] += 1;
                self.append(to, at);
                at = next;
            }
            if old.root == NONE {
                continue;
            }
            for (to, count) in [(slot, counts[0]), (slot + size, counts[1])] {
                if count == counts[0] + counts[1] && count > 6 {
                    self.buckets[to].root = old.root;
                } else if count > 6 {
                    self.treeify(to);
                }
            }
        }
    }

    /// Removes the first position.
    pub fn pop(&mut self) -> Option<BlockPos> {
        let slot = self.buckets.iter().position(|bucket| bucket.first != NONE)?;
        let first = self.buckets[slot].first;
        self.buckets[slot].first = self.entries[first as usize].next;
        if self.buckets[slot].root != NONE {
            self.detach(slot, first);
        }
        self.len -= 1;
        Some(self.entries[first as usize].p)
    }

    // --- Search trees: ordinary red-black trees, ordered by hash value

    fn treeify(&mut self, slot: usize) {
        self.buckets[slot].root = NONE;
        let mut at = self.buckets[slot].first;
        while at != NONE {
            let entry = self.at(at);
            (entry.children, entry.parent) = ([NONE; 2], NONE);
            let next = entry.next;
            self.attach(slot, at);
            at = next;
        }
        self.root_to_front(slot);
    }

    /// The root is always first in the order of the bucket.
    fn root_to_front(&mut self, slot: usize) {
        let Bucket { first, root, .. } = self.buckets[slot];
        if root == first {
            return;
        }
        let mut before = first;
        while self.entries[before as usize].next != root {
            before = self.entries[before as usize].next;
        }
        self.at(before).next = self.at(root).next;
        self.at(root).next = first;
        self.buckets[slot].first = root;
    }

    fn is_red(&self, entry: u32) -> bool {
        entry != NONE && self.entries[entry as usize].red
    }

    fn parent(&self, entry: u32) -> u32 {
        self.entries[entry as usize].parent
    }

    fn child(&self, entry: u32, side: usize) -> u32 {
        self.entries[entry as usize].children[side]
    }

    fn side(&self, entry: u32) -> usize {
        usize::from(self.child(self.parent(entry), 1) == entry)
    }

    /// Puts `new` in the place of `old`, whose children stay where they are.
    fn replace(&mut self, slot: usize, old: u32, new: u32) {
        let parent = self.parent(old);
        if parent == NONE {
            self.buckets[slot].root = new;
        } else {
            let side = self.side(old);
            self.at(parent).children[side] = new;
        }
        if new != NONE {
            self.at(new).parent = parent;
        }
    }

    /// Rotates `entry` down to side `side`.
    fn rotate(&mut self, slot: usize, entry: u32, side: usize) {
        let up = self.child(entry, 1 - side);
        let inner = self.child(up, side);
        self.replace(slot, entry, up);
        self.at(entry).children[1 - side] = inner;
        if inner != NONE {
            self.at(inner).parent = entry;
        }
        self.at(up).children[side] = entry;
        self.at(entry).parent = up;
    }

    /// Attaches an entry to the tree and returns the one it went under.
    fn attach(&mut self, slot: usize, new: u32) -> u32 {
        let hash = self.entries[new as usize].hash;
        let (mut parent, mut side, mut at) = (NONE, 0, self.buckets[slot].root);
        while at != NONE {
            (parent, side) = (at, usize::from(self.entries[at as usize].hash < hash));
            at = self.child(at, side);
        }
        self.at(new).parent = parent;
        if parent == NONE {
            self.at(new).red = false;
            self.buckets[slot].root = new;
            return NONE;
        }
        self.at(parent).children[side] = new;
        self.at(new).red = true;

        let mut at = new;
        while self.is_red(self.parent(at)) {
            let mut up = self.parent(at);
            let top = self.parent(up);
            if top == NONE {
                break;
            }
            let side = self.side(up);
            let uncle = self.child(top, 1 - side);
            if self.is_red(uncle) {
                self.at(uncle).red = false;
                self.at(up).red = false;
                self.at(top).red = true;
                at = top;
                continue;
            }
            if self.side(at) != side {
                self.rotate(slot, up, side);
                up = at;
            }
            self.at(up).red = false;
            self.at(top).red = true;
            self.rotate(slot, top, 1 - side);
            break;
        }
        let root = self.buckets[slot].root;
        self.at(root).red = false;
        parent
    }

    fn detach(&mut self, slot: usize, entry: u32) {
        let [left, right] = self.entries[entry as usize].children;
        if left != NONE && right != NONE {
            // Swaps places with the next larger entry.
            let mut heir = right;
            while self.child(heir, 0) != NONE {
                heir = self.child(heir, 0);
            }
            let (old, new) = (self.entries[entry as usize].clone(), self.entries[heir as usize].clone());
            self.replace(slot, entry, heir);
            if new.parent == entry {
                self.at(heir).children = [left, entry];
                self.at(entry).parent = heir;
            } else {
                self.at(heir).children = old.children;
                self.at(new.parent).children[0] = entry;
                self.at(entry).parent = new.parent;
                self.at(right).parent = heir;
            }
            self.at(left).parent = heir;
            self.at(entry).children = new.children;
            if new.children[1] != NONE {
                self.at(new.children[1]).parent = entry;
            }
            self.at(heir).red = old.red;
            self.at(entry).red = new.red;
        }
        let [left, right] = self.entries[entry as usize].children;
        let heir = if left == NONE { right } else { left };
        let red = self.entries[entry as usize].red;
        if heir != NONE {
            self.replace(slot, entry, heir);
            if !red {
                self.blacken(slot, heir);
            }
        } else {
            if !red {
                self.blacken(slot, entry);
            }
            self.replace(slot, entry, NONE);
        }
    }

    /// Compensates for a black entry missing above `at`.
    fn blacken(&mut self, slot: usize, mut at: u32) {
        while self.parent(at) != NONE && !self.is_red(at) {
            let (up, side) = (self.parent(at), self.side(at));
            let mut sibling = self.child(up, 1 - side);
            if self.is_red(sibling) {
                self.at(sibling).red = false;
                self.at(up).red = true;
                self.rotate(slot, up, side);
                sibling = self.child(up, 1 - side);
            }
            if sibling == NONE {
                at = up;
                continue;
            }
            let [near, far] = [side, 1 - side].map(|side| self.child(sibling, side));
            if !self.is_red(near) && !self.is_red(far) {
                self.at(sibling).red = true;
                at = up;
                continue;
            }
            if !self.is_red(far) {
                self.at(near).red = false;
                self.at(sibling).red = true;
                self.rotate(slot, sibling, 1 - side);
                sibling = near;
            }
            self.at(sibling).red = self.entries[up as usize].red;
            let far = self.child(sibling, 1 - side);
            if far != NONE {
                self.at(far).red = false;
            }
            self.at(up).red = false;
            self.rotate(slot, up, side);
            at = self.buckets[slot].root;
        }
        self.at(at).red = false;
    }
}

impl Extend<BlockPos> for Cells {
    fn extend<T: IntoIterator<Item = BlockPos>>(&mut self, iter: T) {
        iter.into_iter().for_each(|p| {
            self.insert(p);
        });
    }
}

/// Smallest and largest position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub min: BlockPos,
    pub max: BlockPos,
}

impl Bounds {
    pub fn around(cells: impl IntoIterator<Item = BlockPos>) -> Option<Self> {
        cells.into_iter().fold(None, |bounds: Option<Self>, p| {
            let Self { min, max } = bounds.unwrap_or(Self { min: p, max: p });
            Some(Self {
                min: BlockPos::new(min.x.min(p.x), min.y.min(p.y), min.z.min(p.z)),
                max: BlockPos::new(max.x.max(p.x), max.y.max(p.y), max.z.max(p.z)),
            })
        })
    }

    pub const fn contains(&self, p: BlockPos) -> bool {
        self.min.x <= p.x
            && p.x <= self.max.x
            && self.min.y <= p.y
            && p.y <= self.max.y
            && self.min.z <= p.z
            && p.z <= self.max.z
    }

    /// Extended on all sides.
    pub const fn grown(&self, by: i32) -> Self {
        Self { min: self.min.offset(-by, -by, -by), max: self.max.offset(by, by, by) }
    }

    pub const fn meets(&self, other: &Self) -> bool {
        self.min.x <= other.max.x
            && self.max.x >= other.min.x
            && self.min.y <= other.max.y
            && self.max.y >= other.min.y
            && self.min.z <= other.max.z
            && self.max.z >= other.min.z
    }

    /// Smallest cuboid around both.
    pub fn joined(&self, other: &Self) -> Self {
        Self::around([self.min, self.max, other.min, other.max]).unwrap_or(*self)
    }

    pub const fn center(&self) -> BlockPos {
        let [x, y, z] = self.size();
        self.min.offset(x / 2, y / 2, z / 2)
    }

    /// The same cuboid with its lower edge at this height.
    pub const fn at_height(&self, y: i32) -> Self {
        let up = y - self.min.y;
        Self { min: self.min.offset(0, up, 0), max: self.max.offset(0, up, 0) }
    }

    /// Extent in x, y and z.
    pub const fn size(&self) -> [i32; 3] {
        [self.max.x - self.min.x + 1, self.max.y - self.min.y + 1, self.max.z - self.min.z + 1]
    }
}

/// All positions of a cuboid, x runs fastest, then y, then z.
pub fn block_box(min: BlockPos, max: BlockPos) -> impl Iterator<Item = BlockPos> {
    let rows = (min.z..=max.z).flat_map(move |z| (min.y..=max.y).map(move |y| (y, z)));
    rows.flat_map(move |(y, z)| (min.x..=max.x).map(move |x| BlockPos::new(x, y, z)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_keep_every_place_once() {
        let mut cells = Cells::default();
        for i in 0..200 {
            assert!(cells.insert(BlockPos::new(i % 7, i / 7, -i)));
            assert!(!cells.insert(BlockPos::new(i % 7, i / 7, -i)));
        }
        assert_eq!(cells.iter().count(), 200);
        assert_eq!(cells.pop(), cells.clone().iter().next().and(Some(BlockPos::new(0, 0, 0))));
        assert_eq!(cells.iter().count(), 199);
        assert!(!cells.contains(BlockPos::new(0, 0, 0)));
    }

    #[test]
    fn crowded_buckets_lose_nothing() {
        // Nothing but positions that share a bucket in small tables.
        let place = |i: i32| BlockPos::new(i * 1024, 0, 0);
        let mut cells = Cells::default();
        let mut seen = 0;
        for i in 0..400 {
            cells.insert(place(i * 37 % 400));
            if i % 3 == 0 {
                assert!(cells.pop().is_some());
                seen += 1;
            }
        }
        while cells.pop().is_some() {
            seen += 1;
        }
        assert!(seen == 400 && cells.is_empty() && cells.iter().next().is_none());
    }

    /// Order as in `new HashSet<>()` in Java: buckets 1, 2, but 16 in bucket 0 first.
    #[test]
    fn order_follows_the_buckets() {
        let mut cells = Cells::default();
        cells.extend([2, 1, 17, 16].map(|x| BlockPos::new(x, 0, 0)));
        assert_eq!(cells.iter().map(|p| p.x).collect::<Vec<_>>(), [16, 1, 17, 2]);
    }
}
