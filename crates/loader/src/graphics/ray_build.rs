// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU descriptors are captured at recording; GPU addresses are read at execution.
use super::{
    CommandListType, GraphicsCommand, GraphicsContext, GraphicsError, GraphicsHandle, GuestMemory,
    ResourceDimension,
};
use GraphicsError::{InvalidDescriptor as Invalid, Unsupported};
use std::{ops::Range, sync::Arc};
use xenora_metal::raytracing as rt;

type Result<T> = std::result::Result<T, GraphicsError>;
const MAX_ELEMENTS: u32 = 1 << 20;

#[derive(Debug)]
pub struct Batch {
    pub(super) resources: Vec<GraphicsHandle>,
    builds: Vec<Build>,
}

#[derive(Debug)]
struct Build {
    owner: GraphicsHandle,
    output: Range<u64>,
    scratch: Range<u64>,
    update: bool,
    source: Source,
}

#[derive(Debug)]
enum Source {
    Instances(u64, u32),
    Triangles(Vec<Mesh>),
}

#[derive(Debug)]
struct Mesh {
    vertices: u64,
    stride: u64,
    count: u32,
    indices: u64,
    width: u64,
    corners: u32,
    opaque: bool,
}

pub(super) struct Entry {
    pub(super) owner: GraphicsHandle,
    end: u64,
    structure: rt::Built,
}

fn span(base: u64, bytes: u64, alignment: u64) -> Result<Range<u64>> {
    if base == 0 || bytes == 0 || !base.is_multiple_of(alignment) {
        return Err(Invalid);
    }
    Ok(base..base.checked_add(bytes).ok_or(Invalid)?)
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

fn native(error: String) -> GraphicsError {
    eprintln!("BVH Metal: {error}");
    Unsupported("Metal acceleration structure")
}

impl Mesh {
    fn decode(m: &GuestMemory, p: u64) -> Result<Self> {
        span(p, 56, 8)?;
        let flags = m.read_u32(p + 4)?;
        if m.read_u32(p)? != 0 || flags > 1 || m.read_u64(p + 8)? != 0 || m.read_u32(p + 20)? != 6 {
            return Err(Unsupported("expected untransformed float3 triangles"));
        }
        let count = m.read_u32(p + 28)?;
        let indices = m.read_u64(p + 32)?;
        let (width, corners) = match (m.read_u32(p + 16)?, m.read_u32(p + 24)?) {
            (0, 0) if indices == 0 => (0, count),
            (42, n) => (4, n),
            (57, n) => (2, n),
            _ => return Err(Unsupported("triangle index format")),
        };
        let stride = m.read_u64(p + 48)?;
        if count == 0
            || corners == 0
            || !corners.is_multiple_of(3)
            || stride < 12
            || stride % 4 != 0
        {
            return Err(Invalid);
        }
        Ok(Self {
            vertices: m.read_u64(p + 40)?,
            stride,
            count,
            indices,
            width,
            corners,
            opaque: flags == 1,
        })
    }

    fn ranges(&self) -> Result<Vec<Range<u64>>> {
        let size = self
            .stride
            .checked_mul(u64::from(self.count - 1))
            .and_then(|n| n.checked_add(12))
            .ok_or(Invalid)?;
        let mut spans = vec![span(self.vertices, size, 4)?];
        if self.width != 0 {
            spans.push(span(
                self.indices,
                self.width * u64::from(self.corners),
                self.width,
            )?);
        }
        Ok(spans)
    }

    fn read(&self, m: &GuestMemory) -> Result<Vec<rt::Triangle>> {
        self.ranges()?;
        let mut triangles = vec![[[0.; 3]; 3]; (self.corners / 3) as usize];
        for (i, vertex) in triangles.iter_mut().flatten().enumerate() {
            let p = self.indices + i as u64 * self.width;
            let index = match self.width {
                2 => u32::from(m.read_u16(p)?),
                4 => m.read_u32(p)?,
                _ => i as u32,
            };
            if index >= self.count {
                return Err(Invalid);
            }
            let v = self.vertices + u64::from(index) * self.stride;
            for (j, x) in vertex.iter_mut().enumerate() {
                *x = f32::from_bits(m.read_u32(v + j as u64 * 4)?);
            }
        }
        Ok(triangles)
    }
}

impl GraphicsContext {
    /// Diagnostic query for a guest-built top-level structure. All triangles
    /// are treated as opaque, independent of material or shader bindings.
    pub fn ray_closest_hit(
        &self,
        address: u64,
        origin: [f32; 3],
        direction: [f32; 3],
        interval: [f32; 2],
        mask: u8,
    ) -> Result<Option<f32>> {
        let scene = self.ray_structures.get(&address).ok_or(Invalid)?;
        rt::closest_hit(&scene.structure, origin, direction, interval, mask).map_err(native)
    }

    fn ray_owner(&self, device: GraphicsHandle, r: &Range<u64>) -> Result<GraphicsHandle> {
        let mut found = self.resources.values().filter(|b| {
            b.device == device
                && b.desc.dimension == ResourceDimension::Buffer
                && b.guest_backing_addr
                    .is_some_and(|base| base <= r.start && r.end - base <= b.shadow_len)
        });
        let handle = found
            .next()
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .handle;
        if found.next().is_some() {
            return Err(Invalid);
        }
        Ok(handle)
    }

    pub(crate) fn record_ray_builds(
        &mut self,
        device: GraphicsHandle,
        list: GraphicsHandle,
        m: &GuestMemory,
        n: u64,
        p: u64,
    ) -> Result<()> {
        let target = self.recording_list(list)?;
        if target.device != device
            || !matches!(
                target.list_type,
                CommandListType::Direct | CommandListType::Compute
            )
            || !(1..=64).contains(&n)
        {
            return Err(Invalid);
        }
        // Provisional batched ABI: standard 48-byte build followed by 32 extension bytes.
        span(p, n * 80, 8)?;
        let mut batch = Batch {
            resources: vec![],
            builds: vec![],
        };
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        let mut remaining = MAX_ELEMENTS;
        let mut geometry_budget = 4096;
        for i in 0..n {
            let d = p + i * 80;
            let flags = m.read_u32(d + 12)?;
            if flags & !0x1d != 0
                || flags & 12 == 12
                || m.read_u32(d + 20)? != 0
                || m.read_u64(d + 32)? != 0
            {
                return Err(Unsupported("BVH flags, update source or descriptor layout"));
            }
            for offset in [48, 56, 64, 72] {
                if m.read_u64(d + offset)? != 0 {
                    return Err(Unsupported("BVH batch extension"));
                }
            }
            let count = m.read_u32(d + 16)?;
            let data = m.read_u64(d + 24)?;
            let update = flags & 1 != 0;
            let (source, sizes) = match m.read_u32(d + 8)? {
                0 => {
                    remaining = remaining.checked_sub(count).ok_or(Invalid)?;
                    reads.push(span(data, u64::from(count) * 64, 16)?);
                    (
                        Source::Instances(data, count),
                        rt::prebuild(rt::Input::Instances(count), update),
                    )
                }
                1 => {
                    if count == 0 || count > geometry_budget {
                        return Err(Invalid);
                    }
                    geometry_budget -= count;
                    span(data, 56 * u64::from(count), 8)?;
                    let mut meshes = Vec::new();
                    let mut shapes = Vec::new();
                    for j in 0..count {
                        let mesh = Mesh::decode(m, data + 56 * u64::from(j))?;
                        remaining = remaining.checked_sub(mesh.corners / 3).ok_or(Invalid)?;
                        reads.extend(mesh.ranges()?);
                        shapes.push(rt::Geometry::Triangles(mesh.corners / 3));
                        meshes.push(mesh);
                    }
                    (
                        Source::Triangles(meshes),
                        rt::prebuild(rt::Input::Primitives(&shapes), update),
                    )
                }
                _ => return Err(Invalid),
            };
            let sizes = sizes.map_err(native)?;
            let output = span(m.read_u64(d)?, sizes.result, 256)?;
            let scratch = span(m.read_u64(d + 40)?, sizes.scratch, 256)?;
            for r in [&output, &scratch] {
                if writes.iter().any(|other| overlaps(other, r)) {
                    return Err(Invalid);
                }
                writes.push(r.clone());
            }
            batch.builds.push(Build {
                owner: self.ray_owner(device, &output)?,
                output,
                scratch,
                update,
                source,
            });
        }
        for r in &reads {
            if writes.iter().any(|w| overlaps(w, r)) {
                return Err(Invalid);
            }
        }
        for r in reads.iter().chain(&writes) {
            let h = self.ray_owner(device, r)?;
            if !batch.resources.contains(&h) {
                batch.resources.push(h);
            }
        }
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::BuildAccelerationStructures(Arc::new(
                batch,
            )));
        Ok(())
    }

    pub(super) fn execute_ray_builds(&mut self, m: &GuestMemory, batch: &Batch) -> Result<()> {
        if batch
            .resources
            .iter()
            .any(|h| !self.resources.contains_key(h))
        {
            return Err(GraphicsError::InvalidResourceHandle);
        }
        let mut pending = Vec::new();
        for b in &batch.builds {
            for r in [&b.output, &b.scratch] {
                m.check_write(r.start, (r.end - r.start) as usize)?;
            }
            let structure = match &b.source {
                Source::Triangles(meshes) => {
                    let groups = meshes
                        .iter()
                        .map(|mesh| Ok((mesh.read(m)?, mesh.opaque)))
                        .collect::<Result<Vec<_>>>()?;
                    let refs = groups
                        .iter()
                        .map(|(ts, o)| (ts.as_slice(), *o))
                        .collect::<Vec<_>>();
                    rt::build_primitives(&refs, b.update)
                }
                Source::Instances(base, count) => {
                    let mut instances = Vec::new();
                    for i in 0..*count {
                        let p = base + u64::from(i) * 64;
                        let id_mask = m.read_u32(p + 48)?;
                        if id_mask & 0xffffff != 0 || m.read_u32(p + 52)? != 0 {
                            return Err(Unsupported("instance ID, contribution or flags"));
                        }
                        let addr = m.read_u64(p + 56)?;
                        let child = self.ray_structures.get(&addr).ok_or(Invalid)?;
                        if self.resources[&child.owner].device != self.resources[&b.owner].device
                            || batch.builds.iter().any(|other| {
                                overlaps(&(addr..child.end), &other.output)
                                    || overlaps(&(addr..child.end), &other.scratch)
                            })
                        {
                            return Err(Invalid);
                        }
                        let mut rows = [[0.; 4]; 3];
                        for (j, v) in rows.iter_mut().flatten().enumerate() {
                            *v = f32::from_bits(m.read_u32(p + j as u64 * 4)?);
                        }
                        instances.push(rt::Instance {
                            child: &child.structure,
                            rows,
                            mask: (id_mask >> 24) as u8,
                        });
                    }
                    rt::build_instances(&instances, b.update)
                }
            }
            .map_err(native)?;
            if structure.sizes.result > b.output.end - b.output.start
                || structure.sizes.scratch > b.scratch.end - b.scratch.start
            {
                return Err(Invalid);
            }
            pending.push((
                b.output.start,
                Entry {
                    owner: b.owner,
                    end: b.output.end,
                    structure,
                },
            ));
        }
        self.ray_structures.retain(|&start, e| {
            !batch.builds.iter().any(|b| {
                overlaps(&(start..e.end), &b.output) || overlaps(&(start..e.end), &b.scratch)
            })
        });
        self.ray_structures.extend(pending);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[cfg(feature = "gpu-tests")]
    #[test]
    fn queued_guest_triangle_and_instance_traversal() {
        use super::super::{ResourceDesc, ResourceStates};
        let mut g = GraphicsContext::new();
        let dev = g.create_device().unwrap();
        let alloc = g
            .create_command_allocator(dev, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(dev, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(dev, CommandListType::Direct)
            .unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 0x500000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let buffer = g
            .create_committed_resource(
                dev,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 0x500000,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                Some(0x10000),
            )
            .unwrap();
        // Reuse the CPU descriptor and scratch allocation across ordered commands.
        for (kind, dst, data) in [(1, 0x100000, 0x11000), (0, 0x200000, 0x12000)] {
            m.write_u64(0x10000, dst).unwrap();
            m.write_u32(0x10008, kind).unwrap();
            m.write_u32(0x10010, 1).unwrap();
            m.write_u64(0x10018, data).unwrap();
            m.write_u64(0x10028, 0x300000).unwrap();
            m.write_u32(0x11014, 6).unwrap();
            m.write_u32(0x1101c, 3).unwrap();
            m.write_u64(0x11028, 0x13000).unwrap();
            m.write_u64(0x11030, 12).unwrap();
            g.record_ray_builds(dev, list, &m, 1, 0x10000).unwrap();
        }
        assert!(g.destroy_resource(buffer).is_err());
        for addr in [0x1300c, 0x1301c, 0x12000, 0x12014, 0x12028] {
            m.write_u32(addr, 1f32.to_bits()).unwrap();
        }
        m.write_u32(0x12030, 0xff000000).unwrap();
        m.write_u64(0x12038, 0x100000).unwrap();
        g.close_command_list(list).unwrap();
        g.phoenix_v36_enqueue(queue, &[list]).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        assert_eq!(
            g.ray_closest_hit(0x200000, [0.25, 0.25, -1.], [0., 0., 1.], [0., 3.], 255)
                .unwrap(),
            Some(1.)
        );
    }

    #[test]
    fn rejects_extensions_and_invalid_batches_before_recording() {
        let mut g = GraphicsContext::new();
        let dev = g.create_device().unwrap();
        let alloc = g
            .create_command_allocator(dev, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(dev, alloc, CommandListType::Direct)
            .unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(0x10040, 1).unwrap();
        assert!(matches!(
            g.record_ray_builds(dev, list, &m, 1, 0x10000),
            Err(Unsupported("BVH batch extension"))
        ));
        assert!(g.record_ray_builds(dev, list, &m, 65, 0x10000).is_err());
        assert!(g.record_ray_builds(dev, list, &m, 1, u64::MAX - 7).is_err());
        assert!(g.command_lists[&list].commands.is_empty());
    }

    #[test]
    fn indexed_mesh_reads_live_vertices_and_checks_indices() {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        for (offset, value) in [
            (16, 57),
            (20, 6),
            (24, 3),
            (28, 3),
            (32, 0x10100),
            (40, 0x10200),
            (48, 16),
        ] {
            m.write_u32(0x10000 + offset, value).unwrap();
        }
        let mesh = Mesh::decode(&m, 0x10000).unwrap();
        m.write_u32(0x10100, 2).unwrap();
        m.write_u32(0x10220, 4f32.to_bits()).unwrap();
        assert_eq!(mesh.read(&m).unwrap()[0][0], [4., 0., 0.]);
        m.write_u32(0x10100, 3).unwrap();
        assert!(mesh.read(&m).is_err());
        m.write_u64(0x10030, u64::MAX - 3).unwrap();
        assert!(Mesh::decode(&m, 0x10000).unwrap().ranges().is_err());
    }
}
