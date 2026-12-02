// SPDX-License-Identifier: GPL-3.0-or-later
//! Original CPU reference acceleration structures. Not a hardware or Xbox layout.
#![cfg_attr(not(test), allow(dead_code))]

const MAX_ITEMS: usize = 65_536;
const MAX_BATCH: usize = 16;
const HEADER: usize = 16;
const ITEM_BYTES: usize = 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BvhError {
    Bounds,
    Invalid,
    Unsupported,
    Capacity,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub lo: [f32; 3],
    pub hi: [f32; 3],
}
impl Bounds {
    pub fn new(lo: [f32; 3], hi: [f32; 3]) -> Result<Self, BvhError> {
        for i in 0..3 {
            if !lo[i].is_finite() || !hi[i].is_finite() || lo[i] > hi[i] {
                return Err(BvhError::Invalid);
            }
        }
        Ok(Self { lo, hi })
    }
    fn union(self, b: Self) -> Self {
        Self {
            lo: std::array::from_fn(|i| self.lo[i].min(b.lo[i])),
            hi: std::array::from_fn(|i| self.hi[i].max(b.hi[i])),
        }
    }
    fn overlaps(self, b: Self) -> bool {
        (0..3).all(|i| self.lo[i] <= b.hi[i] && b.lo[i] <= self.hi[i])
    }
    fn center(self, i: usize) -> f64 {
        (f64::from(self.lo[i]) + f64::from(self.hi[i])) * 0.5
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Primitive {
    pub id: u32,
    pub bounds: Bounds,
}
#[derive(Clone, Debug, PartialEq)]
struct Node {
    bounds: Bounds,
    kind: NodeKind,
}
#[derive(Clone, Debug, PartialEq)]
enum NodeKind {
    Leaf(u32),
    Branch(usize, usize),
}
#[derive(Clone, Debug, PartialEq)]
pub struct Bvh {
    items: Vec<Primitive>,
    nodes: Vec<Node>,
    root: Option<usize>,
    wide: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prebuild {
    pub nodes: usize,
    pub serialized_bytes: usize,
}

/// The sizes describe this fixture format, never D3D12 or Metal GPU allocations.
pub fn prebuild(count: usize) -> Result<Prebuild, BvhError> {
    if count > MAX_ITEMS {
        return Err(BvhError::Capacity);
    }
    Ok(Prebuild {
        nodes: if count == 0 { 0 } else { 2 * count - 1 },
        serialized_bytes: HEADER + ITEM_BYTES * count,
    })
}
fn morton(p: Bounds, scene: Bounds, wide: bool) -> u64 {
    let bits = if wide { 21 } else { 10 };
    let top = (1u64 << bits) - 1;
    let q: [u64; 3] = std::array::from_fn(|i| {
        let lo = f64::from(scene.lo[i]);
        let span = f64::from(scene.hi[i]) - lo;
        if span == 0.0 {
            0
        } else {
            (((p.center(i) - lo) / span).clamp(0.0, 1.0) * top as f64).floor() as u64
        }
    });
    let mut code = 0u64;
    for bit in 0..bits {
        for (axis, v) in q.iter().enumerate() {
            code |= ((v >> bit) & 1) << (bit * 3 + axis);
        }
    }
    code
}
fn tree(items: &[Primitive], nodes: &mut Vec<Node>) -> usize {
    let kind = if items.len() == 1 {
        NodeKind::Leaf(items[0].id)
    } else {
        let mid = items.len() / 2;
        let a = tree(&items[..mid], nodes);
        let b = tree(&items[mid..], nodes);
        NodeKind::Branch(a, b)
    };
    let bounds = match &kind {
        NodeKind::Leaf(_) => items[0].bounds,
        NodeKind::Branch(a, b) => nodes[*a].bounds.union(nodes[*b].bounds),
    };
    let at = nodes.len();
    nodes.push(Node { bounds, kind });
    at
}
impl Bvh {
    pub fn build(items: &[Primitive], wide: bool) -> Result<Self, BvhError> {
        let sizes = prebuild(items.len())?;
        let mut ids = std::collections::BTreeSet::new();
        for p in items {
            Bounds::new(p.bounds.lo, p.bounds.hi)?;
            if !ids.insert(p.id) {
                return Err(BvhError::Invalid);
            }
        }
        let mut ordered = items.to_vec();
        let mut nodes = Vec::with_capacity(sizes.nodes);
        let root = if let Some(scene) = items.iter().map(|p| p.bounds).reduce(Bounds::union) {
            ordered.sort_unstable_by_key(|p| (morton(p.bounds, scene, wide), p.id));
            Some(tree(&ordered, &mut nodes))
        } else {
            None
        };
        Ok(Self {
            items: ordered,
            nodes,
            root,
            wide,
        })
    }
    pub fn bounds(&self) -> Option<Bounds> {
        self.root.map(|r| self.nodes[r].bounds)
    }
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
    pub fn uses_wide_morton(&self) -> bool {
        self.wide
    }
    pub fn copy_structure(&self) -> Self {
        self.clone()
    }
    /// Exact AABB overlap for leaves, sorted by ID. No ray or GPU dispatch.
    pub fn query(&self, b: Bounds) -> Result<Vec<u32>, BvhError> {
        Bounds::new(b.lo, b.hi)?;
        let mut hits = Vec::new();
        let mut pending = Vec::new();
        if let Some(root) = self.root {
            pending.push(root);
        }
        while let Some(i) = pending.pop() {
            let node = &self.nodes[i];
            if !node.bounds.overlaps(b) {
                continue;
            }
            match &node.kind {
                NodeKind::Leaf(id) => hits.push(*id),
                NodeKind::Branch(a, b) => {
                    pending.push(*b);
                    pending.push(*a);
                }
            }
        }
        hits.sort_unstable();
        Ok(hits)
    }
    /// Portable fixture-only format; stores primitives, not native GPU nodes.
    pub fn serialize(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER + ITEM_BYTES * self.items.len());
        b.extend_from_slice(b"XBVH");
        for v in [1u32, u32::from(self.wide), self.items.len() as u32] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for p in &self.items {
            b.extend_from_slice(&p.id.to_le_bytes());
            for f in p.bounds.lo.into_iter().chain(p.bounds.hi) {
                b.extend_from_slice(&f.to_bits().to_le_bytes());
            }
        }
        b
    }
    pub fn rehydrate(bytes: &[u8]) -> Result<Self, BvhError> {
        if bytes.len() < HEADER || &bytes[..4] != b"XBVH" {
            return Err(BvhError::Invalid);
        }
        let word = |offset: usize| -> Result<u32, BvhError> {
            let s = bytes
                .get(offset..offset.checked_add(4).ok_or(BvhError::Bounds)?)
                .ok_or(BvhError::Bounds)?;
            Ok(u32::from_le_bytes(
                s.try_into().map_err(|_| BvhError::Bounds)?,
            ))
        };
        if word(4)? != 1 || word(8)? > 1 {
            return Err(BvhError::Unsupported);
        }
        let count = word(12)? as usize;
        if prebuild(count)?.serialized_bytes != bytes.len() {
            return Err(BvhError::Bounds);
        }
        let mut items = Vec::with_capacity(count);
        for i in 0..count {
            let o = HEADER + i * ITEM_BYTES;
            let mut f = [0.0; 6];
            for (j, v) in f.iter_mut().enumerate() {
                *v = f32::from_bits(word(o + 4 + 4 * j)?);
            }
            items.push(Primitive {
                id: word(o)?,
                bounds: Bounds::new([f[0], f[1], f[2]], [f[3], f[4], f[5]])?,
            });
        }
        Self::build(&items, word(8)? == 1)
    }
}
#[derive(Clone, Debug, Default)]
pub struct Builder {
    wide: bool,
}
impl Builder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_64_bit_morton_codes(&mut self, wide: bool) {
        self.wide = wide;
    }
    pub fn build(&self, items: &[Primitive]) -> Result<Bvh, BvhError> {
        Bvh::build(items, self.wide)
    }
    /// Batch is bounded by both aggregate primitive count and number of structures.
    pub fn build_batch(&self, batches: &[&[Primitive]]) -> Result<Vec<Bvh>, BvhError> {
        if batches.len() > MAX_BATCH {
            return Err(BvhError::Capacity);
        }
        let total = batches.iter().try_fold(0usize, |n, b| {
            n.checked_add(b.len()).ok_or(BvhError::Capacity)
        })?;
        prebuild(total)?;
        batches.iter().map(|b| self.build(b)).collect()
    }
    pub fn rehydrate_batch(&self, batches: &[&[u8]]) -> Result<Vec<Bvh>, BvhError> {
        if batches.len() > MAX_BATCH {
            return Err(BvhError::Capacity);
        }
        let size = batches.iter().try_fold(0usize, |n, b| {
            n.checked_add(b.len()).ok_or(BvhError::Capacity)
        })?;
        if size > MAX_BATCH * HEADER + ITEM_BYTES * MAX_ITEMS {
            return Err(BvhError::Capacity);
        }
        let results: Vec<Bvh> = batches
            .iter()
            .map(|b| Bvh::rehydrate(b))
            .collect::<Result<_, _>>()?;
        prebuild(results.iter().map(|b| b.items.len()).sum())?;
        Ok(results)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn p(id: u32, x: f32) -> Primitive {
        Primitive {
            id,
            bounds: Bounds::new([x, 0.0, 0.0], [x + 1.0, 1.0, 1.0]).unwrap(),
        }
    }
    #[test]
    fn wave27_empty() {
        let b = Bvh::build(&[], false).unwrap();
        assert_eq!(b.node_count(), 0);
        assert_eq!(b.bounds(), None);
        assert_eq!(Bvh::rehydrate(&b.serialize()), Ok(b));
    }
    #[test]
    fn wave27_prebuild() {
        assert_eq!(
            prebuild(3),
            Ok(Prebuild {
                nodes: 5,
                serialized_bytes: 100
            })
        );
        assert_eq!(prebuild(MAX_ITEMS + 1), Err(BvhError::Capacity));
    }
    #[test]
    fn wave27_bounds() {
        let b = Bvh::build(&[p(9, 5.0), p(2, -2.0)], false).unwrap();
        assert_eq!(
            b.bounds(),
            Some(Bounds {
                lo: [-2.0, 0.0, 0.0],
                hi: [6.0, 1.0, 1.0]
            })
        );
        assert_eq!(b.node_count(), 3);
    }
    #[test]
    fn wave27_overlap() {
        let b = Bvh::build(&[p(5, 0.0), p(3, 1.0), p(2, 8.0)], false).unwrap();
        assert_eq!(
            b.query(Bounds::new([1.0, 0.0, 0.0], [1.0, 1.0, 1.0]).unwrap()),
            Ok(vec![3, 5])
        );
    }
    #[test]
    fn wave27_morton() {
        let scene = Bounds::new([0.0; 3], [1.0; 3]).unwrap();
        let a = Bounds::new([1.0; 3], [1.0; 3]).unwrap();
        assert_eq!(morton(a, scene, false), (1 << 30) - 1);
        assert_eq!(morton(a, scene, true), (1u64 << 63) - 1);
    }
    #[test]
    fn wave27_determinism() {
        let items = [p(2, 2.0), p(7, 0.0), p(3, 1.0)];
        let mut rev = items;
        rev.reverse();
        for wide in [false, true] {
            assert_eq!(Bvh::build(&items, wide), Bvh::build(&rev, wide));
        }
    }
    #[test]
    fn wave27_copy_and_rehydrate() {
        let mut builder = Builder::new();
        builder.set_64_bit_morton_codes(true);
        let b = builder.build(&[p(1, 0.0), p(2, 2.0)]).unwrap();
        assert!(b.uses_wide_morton());
        assert_eq!(b.copy_structure(), b);
        assert_eq!(Bvh::rehydrate(&b.serialize()), Ok(b));
    }
    #[test]
    fn wave27_malformed() {
        let b = Bvh::build(&[p(1, 0.0)], false).unwrap().serialize();
        for n in 0..b.len() {
            assert!(Bvh::rehydrate(&b[..n]).is_err());
        }
        let mut x = b;
        x[20..24].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        assert_eq!(Bvh::rehydrate(&x), Err(BvhError::Invalid));
    }
    #[test]
    fn wave27_duplicate() {
        assert_eq!(
            Bvh::build(&[p(1, 0.0), p(1, 2.0)], false),
            Err(BvhError::Invalid)
        );
    }
    #[test]
    fn wave27_batch() {
        let builder = Builder::new();
        let a = [p(1, 0.0)];
        let b = [p(2, 2.0), p(3, 4.0)];
        let result = builder.build_batch(&[&a, &b]).unwrap();
        let bytes: Vec<Vec<u8>> = result.iter().map(Bvh::serialize).collect();
        let slices: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
        assert_eq!(builder.rehydrate_batch(&slices), Ok(result));
        assert_eq!(
            builder.build_batch(&[&[] as &[Primitive]; 17]),
            Err(BvhError::Capacity)
        );
    }
    #[test]
    fn wave27_extreme() {
        let a = Primitive {
            id: 1,
            bounds: Bounds::new([-f32::MAX; 3], [f32::MAX; 3]).unwrap(),
        };
        assert!(Bvh::build(&[a], true).is_ok());
    }
    #[test]
    fn wave27_query_reference() {
        let items: Vec<_> = (0..100).map(|i| p(i, (i * 37 % 100) as f32)).collect();
        let q = Bounds::new([20.0, 0.0, 0.0], [30.0, 1.0, 1.0]).unwrap();
        let expected: Vec<_> = items
            .iter()
            .filter(|p| p.bounds.overlaps(q))
            .map(|p| p.id)
            .collect();
        for wide in [false, true] {
            assert_eq!(
                Bvh::build(&items, wide).unwrap().query(q),
                Ok(expected.clone())
            );
        }
    }
}
