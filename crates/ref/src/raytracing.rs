// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded software triangle acceleration structures for the synthetic ray tracing interface.

use std::collections::BTreeMap;
use std::fmt;
use std::mem::size_of;

pub const MAX_TRIANGLES: usize = 1 << 16;
pub const MAX_VERTICES: usize = 3 * MAX_TRIANGLES;
pub const MAX_VERTEX_STRIDE: usize = 256;
pub const MAX_BOTTOM_LEVEL_STRUCTURES: usize = 64;
pub const MAX_TOP_LEVEL_STRUCTURES: usize = 16;
pub const MAX_INSTANCES: usize = 1024;
pub const MAX_RAYS: usize = 1 << 16;
pub const MAX_STRUCTURE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_COORDINATE: f32 = 1.0e18;
pub const MIN_TRANSFORM_DETERMINANT: f64 = 1.0e-12;
pub const IDENTITY_TRANSFORM: [[f32; 4]; 3] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RaytracingError {
    InvalidGeometry(String),
    InvalidInstance(String),
    InvalidRay(String),
    InvalidHandle,
    Lifetime,
    ResourceLimit(String),
    UnsupportedHardware,
    Backend(String),
}

impl fmt::Display for RaytracingError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGeometry(detail) => write!(out, "invalid geometry: {detail}"),
            Self::InvalidInstance(detail) => write!(out, "invalid instance: {detail}"),
            Self::InvalidRay(detail) => write!(out, "invalid ray: {detail}"),
            Self::InvalidHandle => out.write_str("invalid acceleration structure handle"),
            Self::Lifetime => out.write_str("bottom-level structure is still referenced"),
            Self::ResourceLimit(detail) => write!(out, "resource limit: {detail}"),
            Self::UnsupportedHardware => out.write_str("ray tracing is unsupported"),
            Self::Backend(detail) => write!(out, "ray tracing backend: {detail}"),
        }
    }
}

impl std::error::Error for RaytracingError {}

#[derive(Clone, Copy, Debug)]
pub enum TriangleIndices<'a> {
    U16(&'a [u16]),
    U32(&'a [u32]),
}

impl TriangleIndices<'_> {
    fn len(self) -> usize {
        match self {
            Self::U16(values) => values.len(),
            Self::U32(values) => values.len(),
        }
    }

    fn at(self, index: usize) -> usize {
        match self {
            Self::U16(values) => usize::from(values[index]),
            Self::U32(values) => values[index] as usize,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TriangleGeometry<'a> {
    pub vertices: &'a [u8],
    pub vertex_count: usize,
    pub vertex_stride: usize,
    pub indices: TriangleIndices<'a>,
    pub opaque: bool,
}

impl TriangleGeometry<'_> {
    /// Validates all positions and indices before reading triangles.
    pub fn validate(&self) -> Result<usize, RaytracingError> {
        let invalid = |detail: &str| RaytracingError::InvalidGeometry(detail.into());
        if !(1..=MAX_VERTICES).contains(&self.vertex_count) {
            return Err(invalid("vertex count outside limits"));
        }
        if !(12..=MAX_VERTEX_STRIDE).contains(&self.vertex_stride)
            || !self.vertex_stride.is_multiple_of(4)
        {
            return Err(invalid("invalid vertex stride"));
        }
        if self.vertices.len() < (self.vertex_count - 1) * self.vertex_stride + 12 {
            return Err(invalid("short vertex buffer"));
        }
        let count = self.indices.len();
        if count == 0 || !count.is_multiple_of(3) || count / 3 > MAX_TRIANGLES {
            return Err(invalid("invalid triangle count"));
        }
        for index in 0..count {
            if self.indices.at(index) >= self.vertex_count {
                return Err(invalid("index outside vertex buffer"));
            }
        }
        for vertex in 0..self.vertex_count {
            if !self
                .position(vertex)
                .into_iter()
                .all(|value| bounded(value as f32))
            {
                return Err(invalid("position is not finite and bounded"));
            }
        }
        Ok(count / 3)
    }

    fn position(&self, index: usize) -> Vec3 {
        let start = index * self.vertex_stride;
        std::array::from_fn(|axis| {
            let offset = start + axis * 4;
            f64::from(f32::from_le_bytes(
                self.vertices[offset..offset + 4].try_into().unwrap(),
            ))
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InstanceOptions {
    pub opaque: bool,
    pub disable_triangle_culling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Instance {
    pub transform: [[f32; 4]; 3],
    pub structure_index: u32,
    pub mask: u8,
    pub options: InstanceOptions,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray {
    pub origin: [f32; 3],
    pub direction: [f32; 3],
    pub t_min: f32,
    pub t_max: f32,
    pub mask: u8,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CullFaces {
    #[default]
    None,
    Back,
    Front,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TraceOptions {
    pub cull: CullFaces,
    pub opaque_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit {
    pub distance: f32,
    pub primitive_id: u32,
    pub instance_id: u32,
    pub barycentric: [f32; 2],
}

/// Backend implementations retain resources until explicit destruction.
pub trait Backend: Send + Sync {
    fn supported(&self) -> bool;
    fn create_blas(&mut self, geometry: &TriangleGeometry<'_>) -> Result<u64, RaytracingError>;
    fn create_tlas(
        &mut self,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<u64, RaytracingError>;
    fn update_tlas(
        &mut self,
        handle: u64,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<(), RaytracingError>;
    fn trace(
        &self,
        handle: u64,
        rays: &[Ray],
        options: TraceOptions,
    ) -> Result<Vec<Option<RayHit>>, RaytracingError>;
    fn destroy(&mut self, handle: u64) -> Result<(), RaytracingError>;
}

fn bounded(value: f32) -> bool {
    value.is_finite() && value.abs() <= MAX_COORDINATE
}

pub fn validate_instances(
    structure_count: usize,
    instances: &[Instance],
) -> Result<(), RaytracingError> {
    let invalid = |detail: &str| RaytracingError::InvalidInstance(detail.into());
    if !(1..=MAX_BOTTOM_LEVEL_STRUCTURES).contains(&structure_count)
        || !(1..=MAX_INSTANCES).contains(&instances.len())
    {
        return Err(invalid("structure or instance count outside limits"));
    }
    for instance in instances {
        if instance.structure_index as usize >= structure_count {
            return Err(invalid("instance structure index outside list"));
        }
        if !instance.transform.iter().flatten().copied().all(bounded) {
            return Err(invalid("transform is not finite and bounded"));
        }
        if inverse(instance.transform).is_none() {
            return Err(invalid("singular transform"));
        }
    }
    Ok(())
}

pub fn validate_rays(rays: &[Ray]) -> Result<(), RaytracingError> {
    let invalid = |detail: &str| RaytracingError::InvalidRay(detail.into());
    if !(1..=MAX_RAYS).contains(&rays.len()) {
        return Err(invalid("ray count outside limits"));
    }
    for ray in rays {
        if !ray
            .origin
            .iter()
            .chain(&ray.direction)
            .copied()
            .all(bounded)
            || ray.direction == [0.0; 3]
        {
            return Err(invalid("invalid origin or direction"));
        }
        if !ray.t_min.is_finite() || ray.t_min < 0.0 || ray.t_max.is_nan() || ray.t_max < ray.t_min
        {
            return Err(invalid("invalid ray parameter interval"));
        }
    }
    Ok(())
}

type Vec3 = [f64; 3];
type Triangle = [Vec3; 3];

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Determinant of a binary32 affine transform's linear part, using an
/// error-free expansion of its six signed triple products. Finite, bounded
/// inputs have products inside binary64's exponent range; the expansion
/// avoids cancellation incorrectly accepting an exactly singular transform.
pub fn linear_determinant(rows: &[[f32; 4]; 3]) -> f64 {
    // Grow a nonoverlapping expansion by a scalar using error-free TwoSum.
    fn add(expansion: &mut [f64; 12], len: &mut usize, mut q: f64) {
        let mut written = 0;
        for index in 0..*len {
            let term = expansion[index];
            let sum = q + term;
            let virtual_term = sum - q;
            let error = (q - (sum - virtual_term)) + (term - virtual_term);
            if error != 0.0 {
                expansion[written] = error;
                written += 1;
            }
            q = sum;
        }
        if q != 0.0 {
            expansion[written] = q;
            written += 1;
        }
        *len = written;
    }

    let mut expansion = [0.0; 12];
    let mut len = 0;
    for (columns, sign) in [
        ([0, 1, 2], 1.0),
        ([1, 2, 0], 1.0),
        ([2, 0, 1], 1.0),
        ([2, 1, 0], -1.0),
        ([1, 0, 2], -1.0),
        ([0, 2, 1], -1.0),
    ] {
        // A product of two binary32 numbers is exactly representable in
        // binary64. FMA then gives the exact residual of the third product.
        let first = f64::from(rows[0][columns[0]]) * f64::from(rows[1][columns[1]]);
        let third = sign * f64::from(rows[2][columns[2]]);
        let high = first * third;
        let low = first.mul_add(third, -high);
        add(&mut expansion, &mut len, low);
        add(&mut expansion, &mut len, high);
    }
    expansion[..len].iter().sum()
}

fn inverse(transform: [[f32; 4]; 3]) -> Option<([Vec3; 3], bool)> {
    let columns: [Vec3; 3] =
        std::array::from_fn(|column| std::array::from_fn(|row| f64::from(transform[row][column])));
    let cofactors = [
        cross(columns[1], columns[2]),
        cross(columns[2], columns[0]),
        cross(columns[0], columns[1]),
    ];
    let determinant = linear_determinant(&transform);
    if determinant.abs() < MIN_TRANSFORM_DETERMINANT {
        return None;
    }
    Some((
        cofactors.map(|row| row.map(|element| element / determinant)),
        determinant < 0.0,
    ))
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Vec3,
    max: Vec3,
}

impl Bounds {
    fn empty() -> Self {
        Self {
            min: [f64::INFINITY; 3],
            max: [f64::NEG_INFINITY; 3],
        }
    }
    fn include(self, other: Self) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i].min(other.min[i])),
            max: std::array::from_fn(|i| self.max[i].max(other.max[i])),
        }
    }
    fn point(point: Vec3) -> Self {
        Self {
            min: point,
            max: point,
        }
    }
    fn transform(self, transform: [[f32; 4]; 3]) -> Self {
        let mut result = Self::empty();
        // The affine image of a box has extrema at its corners. Evaluate
        // each output interval independently, rounding outward at every
        // product and sum, so cancellation cannot shrink the enclosure.
        for (axis, row) in transform.iter().enumerate() {
            let mut lower = f64::from(row[3]);
            let mut upper = lower;
            for (component, &coefficient) in row[..3].iter().enumerate() {
                let a = f64::from(coefficient) * self.min[component];
                let b = f64::from(coefficient) * self.max[component];
                lower = (lower + a.min(b).next_down()).next_down();
                upper = (upper + a.max(b).next_up()).next_up();
            }
            result.min[axis] = lower;
            result.max[axis] = upper;
        }
        result
    }
    fn intersects(self, origin: Vec3, direction: Vec3, mut near: f64, mut far: f64) -> bool {
        for axis in 0..3 {
            if direction[axis] == 0.0 {
                if origin[axis] < self.min[axis] || origin[axis] > self.max[axis] {
                    return false;
                }
                continue;
            }
            let lower = (self.min[axis] - origin[axis]).next_down();
            let upper = (self.max[axis] - origin[axis]).next_up();
            let (entry, exit) = if direction[axis] > 0.0 {
                (lower / direction[axis], upper / direction[axis])
            } else {
                (upper / direction[axis], lower / direction[axis])
            };
            near = near.max(entry.next_down());
            far = far.min(exit.next_up());
            if near > far {
                return false;
            }
        }
        true
    }
}

struct Node {
    bounds: Bounds,
    kind: NodeKind,
}

enum NodeKind {
    Leaf(usize),
    Branch { left: usize, right: usize },
}

struct Bvh {
    nodes: Vec<Node>,
}

impl Bvh {
    fn new(bounds: &[Bounds]) -> Self {
        let mut nodes = Vec::with_capacity(bounds.len() * 2 - 1);
        let mut ids: Vec<_> = (0..bounds.len()).collect();
        Self::build(&mut nodes, bounds, &mut ids);
        Self { nodes }
    }
    fn build(nodes: &mut Vec<Node>, bounds: &[Bounds], ids: &mut [usize]) -> usize {
        let total = ids
            .iter()
            .fold(Bounds::empty(), |total, &id| total.include(bounds[id]));
        let index = nodes.len();
        nodes.push(Node {
            bounds: total,
            kind: NodeKind::Leaf(ids[0]),
        });
        if ids.len() > 1 {
            let extent = sub(total.max, total.min);
            let axis = (0..3)
                .max_by(|&a, &b| extent[a].total_cmp(&extent[b]))
                .unwrap();
            let center = |id: usize| bounds[id].min[axis] + bounds[id].max[axis];
            let midpoint = ids.len() / 2;
            ids.select_nth_unstable_by(midpoint, |&a, &b| {
                center(a).total_cmp(&center(b)).then(a.cmp(&b))
            });
            let (left_ids, right_ids) = ids.split_at_mut(midpoint);
            let left = Self::build(nodes, bounds, left_ids);
            let right = Self::build(nodes, bounds, right_ids);
            nodes[index].kind = NodeKind::Branch { left, right };
        }
        index
    }
    fn visit(
        &self,
        index: usize,
        origin: Vec3,
        direction: Vec3,
        near: f64,
        far: f64,
        leaf: &mut impl FnMut(usize),
    ) {
        let node = &self.nodes[index];
        if !node.bounds.intersects(origin, direction, near, far) {
            return;
        }
        match node.kind {
            NodeKind::Leaf(id) => leaf(id),
            NodeKind::Branch { left, right } => {
                self.visit(left, origin, direction, near, far, leaf);
                self.visit(right, origin, direction, near, far, leaf);
            }
        }
    }
    fn bytes(&self) -> usize {
        self.nodes.capacity() * size_of::<Node>()
    }
}

struct Blas {
    triangles: Vec<Triangle>,
    bvh: Bvh,
    opaque: bool,
}

impl Blas {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.triangles.capacity() * size_of::<Triangle>() + self.bvh.bytes()
    }
}

struct Placement {
    instance: Instance,
    inverse: [Vec3; 3],
    reverses_winding: bool,
    handle: u64,
}

struct Tlas {
    structures: Vec<u64>,
    placements: Vec<Placement>,
    bvh: Bvh,
}

impl Tlas {
    fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.structures.capacity() * size_of::<u64>()
            + self.placements.capacity() * size_of::<Placement>()
            + self.bvh.bytes()
    }
}

/// Handles are monotonically allocated for this backend's lifetime.
/// The live resource budget includes all owned triangle, instance and BVH arrays.
#[derive(Default)]
pub struct SoftwareBackend {
    next: u64,
    bottom: BTreeMap<u64, Blas>,
    top: BTreeMap<u64, Tlas>,
}

impl SoftwareBackend {
    fn allocate_handle(&mut self) -> Result<u64, RaytracingError> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| RaytracingError::ResourceLimit("handle space exhausted".into()))?;
        Ok(self.next)
    }
    fn check_budget(&self, added: usize) -> Result<(), RaytracingError> {
        let live = self.bottom.values().map(Blas::bytes).sum::<usize>()
            + self.top.values().map(Tlas::bytes).sum::<usize>();
        if live + added > MAX_STRUCTURE_BYTES {
            return Err(RaytracingError::ResourceLimit(
                "live acceleration structure bytes".into(),
            ));
        }
        Ok(())
    }
    fn build_top(
        &self,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<Tlas, RaytracingError> {
        validate_instances(structures.len(), instances)?;
        for handle in structures {
            if !self.bottom.contains_key(handle) {
                return Err(RaytracingError::InvalidHandle);
            }
        }
        self.check_budget(
            size_of::<Tlas>()
                + std::mem::size_of_val(structures)
                + instances.len() * size_of::<Placement>()
                + (2 * instances.len() - 1) * size_of::<Node>(),
        )?;
        let mut placements = Vec::with_capacity(instances.len());
        let mut bounds = Vec::with_capacity(instances.len());
        for &instance in instances {
            let handle = structures[instance.structure_index as usize];
            let (inverse, reverses_winding) =
                inverse(instance.transform).expect("validated transform");
            placements.push(Placement {
                instance,
                inverse,
                reverses_winding,
                handle,
            });
            bounds.push(
                self.bottom[&handle].bvh.nodes[0]
                    .bounds
                    .transform(instance.transform),
            );
        }
        Ok(Tlas {
            structures: structures.to_vec(),
            placements,
            bvh: Bvh::new(&bounds),
        })
    }
}

impl Backend for SoftwareBackend {
    fn supported(&self) -> bool {
        true
    }
    fn create_blas(&mut self, geometry: &TriangleGeometry<'_>) -> Result<u64, RaytracingError> {
        if self.bottom.len() >= MAX_BOTTOM_LEVEL_STRUCTURES {
            return Err(RaytracingError::ResourceLimit(
                "live bottom-level structures".into(),
            ));
        }
        let count = geometry.validate()?;
        self.check_budget(
            size_of::<Blas>() + count * size_of::<Triangle>() + (2 * count - 1) * size_of::<Node>(),
        )?;
        let triangles: Vec<_> = (0..count)
            .map(|id| {
                std::array::from_fn(|vertex| {
                    geometry.position(geometry.indices.at(id * 3 + vertex))
                })
            })
            .collect();
        let bounds: Vec<_> = triangles
            .iter()
            .map(|triangle| {
                triangle.iter().fold(Bounds::empty(), |total, &point| {
                    total.include(Bounds::point(point))
                })
            })
            .collect();
        let structure = Blas {
            triangles,
            bvh: Bvh::new(&bounds),
            opaque: geometry.opaque,
        };
        self.check_budget(structure.bytes())?;
        let handle = self.allocate_handle()?;
        self.bottom.insert(handle, structure);
        Ok(handle)
    }
    fn create_tlas(
        &mut self,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<u64, RaytracingError> {
        if self.top.len() >= MAX_TOP_LEVEL_STRUCTURES {
            return Err(RaytracingError::ResourceLimit(
                "live top-level structures".into(),
            ));
        }
        let structure = self.build_top(structures, instances)?;
        self.check_budget(structure.bytes())?;
        let handle = self.allocate_handle()?;
        self.top.insert(handle, structure);
        Ok(handle)
    }
    fn update_tlas(
        &mut self,
        handle: u64,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<(), RaytracingError> {
        if !self.top.contains_key(&handle) {
            return Err(RaytracingError::InvalidHandle);
        }
        let replacement = self.build_top(structures, instances)?;
        // Keep the old object live until replacement has succeeded.
        self.check_budget(replacement.bytes())?;
        self.top.insert(handle, replacement);
        Ok(())
    }
    fn trace(
        &self,
        handle: u64,
        rays: &[Ray],
        options: TraceOptions,
    ) -> Result<Vec<Option<RayHit>>, RaytracingError> {
        validate_rays(rays)?;
        let top = self
            .top
            .get(&handle)
            .ok_or(RaytracingError::InvalidHandle)?;
        Ok(rays
            .iter()
            .map(|ray| self.trace_one(top, ray, options))
            .collect())
    }
    fn destroy(&mut self, handle: u64) -> Result<(), RaytracingError> {
        if self.top.remove(&handle).is_some() {
            return Ok(());
        }
        if self
            .top
            .values()
            .any(|top| top.structures.contains(&handle))
        {
            return Err(RaytracingError::Lifetime);
        }
        self.bottom
            .remove(&handle)
            .map(|_| ())
            .ok_or(RaytracingError::InvalidHandle)
    }
}

impl SoftwareBackend {
    fn trace_one(&self, top: &Tlas, ray: &Ray, options: TraceOptions) -> Option<RayHit> {
        let origin = ray.origin.map(f64::from);
        let direction = ray.direction.map(f64::from);
        let near = f64::from(ray.t_min);
        // RayHit stores binary32 distance, so a hit outside its finite domain is unrepresentable.
        let far = f64::from(ray.t_max).min(f64::from(f32::MAX));
        let mut closest: Option<(f64, RayHit)> = None;
        top.bvh
            .visit(0, origin, direction, near, far, &mut |instance_id| {
                let placement = &top.placements[instance_id];
                let instance = placement.instance;
                let bottom = &self.bottom[&placement.handle];
                if instance.mask & ray.mask == 0
                    || (options.opaque_only && !(instance.options.opaque || bottom.opaque))
                {
                    return;
                }
                let translation = instance.transform.map(|row| f64::from(row[3]));
                let object_origin = placement
                    .inverse
                    .map(|row| dot(row, sub(origin, translation)));
                let object_direction = placement.inverse.map(|row| dot(row, direction));
                let far = closest.map_or(far, |hit| hit.0);
                bottom.bvh.visit(
                    0,
                    object_origin,
                    object_direction,
                    near,
                    far,
                    &mut |primitive_id| {
                        let Some((t, u, v, front)) = intersect(
                            bottom.triangles[primitive_id],
                            object_origin,
                            object_direction,
                            near,
                            far,
                        ) else {
                            return;
                        };
                        let front = front ^ placement.reverses_winding;
                        if !instance.options.disable_triangle_culling
                            && ((front && options.cull == CullFaces::Front)
                                || (!front && options.cull == CullFaces::Back))
                        {
                            return;
                        }
                        let hit = RayHit {
                            distance: t as f32,
                            instance_id: instance_id as u32,
                            primitive_id: primitive_id as u32,
                            barycentric: [u as f32, v as f32],
                        };
                        if closest.is_none_or(|(prior_t, prior)| {
                            (t, hit.instance_id, hit.primitive_id)
                                < (prior_t, prior.instance_id, prior.primitive_id)
                        }) {
                            closest = Some((t, hit));
                        }
                    },
                );
            });
        closest.map(|(_, hit)| hit)
    }
}

/// Möller–Trumbore intersection in object space. No normalization is performed,
/// so the ray's parameter is unchanged by an affine inverse transform.
fn intersect(
    triangle: Triangle,
    origin: Vec3,
    direction: Vec3,
    near: f64,
    far: f64,
) -> Option<(f64, f64, f64, bool)> {
    let edge_a = sub(triangle[1], triangle[0]);
    let edge_b = sub(triangle[2], triangle[0]);
    let p = cross(direction, edge_b);
    let determinant = dot(edge_a, p);
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    let translated = sub(origin, triangle[0]);
    let u = dot(translated, p) / determinant;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross(translated, edge_a);
    let v = dot(direction, q) / determinant;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = dot(edge_b, q) / determinant;
    if !(near..=far).contains(&t) {
        return None;
    }
    Some((t, u, v, determinant > 0.0))
}

#[cfg(test)]
mod bounds_tests {
    use super::*;

    #[test]
    fn transformed_bounds_enclose_cancelled_large_terms() {
        let large = 1e18_f32;
        let local = Bounds {
            min: [f64::from(large), 1.0, 0.0],
            max: [f64::from(large), 2.0, 2.0],
        };
        let world = local.transform([
            [1.0, 1.0, 0.0, -large],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ]);
        // Mathematically x_world = y_local, even though naive binary64
        // evaluation of x_local + y_local - large rounds to zero.
        assert!(world.min[0] <= 1.0 && world.max[0] >= 2.0);
        assert!(world.intersects([1.5, 1.5, 4.0], [0.0, 0.0, -1.0], 0.0, 5.0));
        assert!(world.intersects([1.5, 1.5, -1.0], [0.0, 0.0, 1.0], 0.0, 5.0));
    }
}

#[cfg(test)]
mod determinant_tests {
    use super::*;

    #[test]
    fn singular_rows_with_large_cancellation_are_refused() {
        let rows = [
            [3127531.0, 4495856.0, 2618440.0, 0.0],
            [3407625.0, 2471825.0, 3240190.0, 0.0],
            [6535156.0, 6967681.0, 5858630.0, 0.0],
        ];
        assert_eq!(linear_determinant(&rows), 0.0);
        assert!(matches!(
            validate_instances(
                1,
                &[Instance {
                    transform: rows,
                    structure_index: 0,
                    mask: 1,
                    options: InstanceOptions::default(),
                }]
            ),
            Err(RaytracingError::InvalidInstance(_))
        ));
        let mut nonsingular = rows;
        nonsingular[2][2] += 1.0;
        let expected = 3127531_i64 * 2471825 - 4495856_i64 * 3407625;
        assert_eq!(linear_determinant(&nonsingular), expected as f64);
    }
}
