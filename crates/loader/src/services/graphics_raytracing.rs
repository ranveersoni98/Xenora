// SPDX-License-Identifier: GPL-3.0-or-later

//! Xenora synthetic Win64 raytracing ABI. All records are little-endian.

use super::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ServicesState};
use crate::cpu::ExitReason;
use crate::graphics::GraphicsContext;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::HResult;
use std::sync::Arc;
use xenora_ref::raytracing::{
    CullFaces, Instance, InstanceOptions, MAX_BOTTOM_LEVEL_STRUCTURES, MAX_INSTANCES, MAX_RAYS,
    MAX_TRIANGLES, MAX_VERTEX_STRIDE, MAX_VERTICES, Ray, RaytracingError, TraceOptions,
    TriangleGeometry, TriangleIndices,
};

const MODULE: &str = "xenora_graphics.dll";
type Body = fn(&mut GraphicsContext, &[u64], &mut GuestMemory) -> Result<(), RaytracingError>;

fn invalid() -> RaytracingError {
    RaytracingError::InvalidGeometry("guest argument".into())
}

fn hresult(error: &RaytracingError) -> u64 {
    let win32 = |code| HResult::from_win32(code).guest_return();
    match error {
        RaytracingError::InvalidGeometry(_)
        | RaytracingError::InvalidInstance(_)
        | RaytracingError::InvalidRay(_)
        | RaytracingError::InvalidHandle => win32(ERROR_INVALID_PARAMETER),
        RaytracingError::Lifetime => win32(ERROR_ACCESS_DENIED),
        RaytracingError::ResourceLimit(_) => win32(14),
        RaytracingError::UnsupportedHardware => win32(ERROR_NOT_SUPPORTED),
        RaytracingError::Backend(_) => HResult::FAIL.guest_return(),
    }
}

fn read(
    memory: &GuestMemory,
    address: u64,
    len: usize,
    alignment: u64,
) -> Result<Vec<u8>, RaytracingError> {
    if address == 0 || !address.is_multiple_of(alignment) {
        return Err(invalid());
    }
    let mut bytes = vec![0; len];
    memory
        .read_bytes(address, &mut bytes)
        .map_err(|_| invalid())?;
    Ok(bytes)
}

fn writable(
    memory: &GuestMemory,
    address: u64,
    len: usize,
    alignment: u64,
) -> Result<(), RaytracingError> {
    if address == 0 || !address.is_multiple_of(alignment) {
        return Err(invalid());
    }
    memory.check_write(address, len).map_err(|_| invalid())
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("record field"))
}
fn quad(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("record field"))
}
fn float(bytes: &[u8], offset: usize) -> f32 {
    f32::from_bits(word(bytes, offset))
}
fn count(value: u64, max: usize) -> Result<usize, RaytracingError> {
    let value = value as u32 as usize;
    if !(1..=max).contains(&value) {
        return Err(invalid());
    }
    Ok(value)
}

fn query_support(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    writable(memory, a[0], 4, 4)?;
    memory
        .write_u32(a[0], u32::from(graphics.raytracing_supported()))
        .map_err(|_| invalid())
}

// A guest write may encounter a lazy-page budget after preflight. If it does,
// return the newly created object to the backend before reporting the failure.
fn publish_handle(
    graphics: &mut GraphicsContext,
    memory: &mut GuestMemory,
    out: u64,
    handle: u64,
) -> Result<(), RaytracingError> {
    if memory.write_u64(out, handle).is_err() {
        graphics.raytracing_destroy(handle)?;
        return Err(invalid());
    }
    Ok(())
}

fn create_blas(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    writable(memory, a[1], 8, 8)?;
    let desc = read(memory, a[0], 40, 8)?;
    let vertex_count = count(u64::from(word(&desc, 16)), MAX_VERTICES)?;
    let vertex_stride = word(&desc, 20) as usize;
    let index_count = count(u64::from(word(&desc, 24)), MAX_TRIANGLES * 3)?;
    let index_size = word(&desc, 28) as usize;
    let flags = word(&desc, 32);
    if !(12..=MAX_VERTEX_STRIDE).contains(&vertex_stride)
        || !vertex_stride.is_multiple_of(4)
        || !index_count.is_multiple_of(3)
        || !matches!(index_size, 2 | 4)
        || flags & !1 != 0
        || word(&desc, 36) != 0
    {
        return Err(invalid());
    }
    let vertices = read(
        memory,
        quad(&desc, 0),
        (vertex_count - 1) * vertex_stride + 12,
        4,
    )?;
    let indices = read(
        memory,
        quad(&desc, 8),
        index_count * index_size,
        index_size as u64,
    )?;
    let indices16;
    let indices32;
    let indices = if index_size == 2 {
        indices16 = indices
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>();
        TriangleIndices::U16(&indices16)
    } else {
        indices32 = indices
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect::<Vec<_>>();
        TriangleIndices::U32(&indices32)
    };
    let handle = graphics.raytracing_create_blas(&TriangleGeometry {
        vertices: &vertices,
        vertex_count,
        vertex_stride,
        indices,
        opaque: flags & 1 != 0,
    })?;
    publish_handle(graphics, memory, a[1], handle)
}

fn scene(memory: &GuestMemory, a: &[u64]) -> Result<(Vec<u64>, Vec<Instance>), RaytracingError> {
    let structures = count(a[1], MAX_BOTTOM_LEVEL_STRUCTURES)?;
    let instances = count(a[3], MAX_INSTANCES)?;
    let structures = read(memory, a[0], structures * 8, 8)?
        .as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(u64::from_le_bytes)
        .collect();
    let instances = read(memory, a[2], instances * 64, 4)?
        .as_chunks::<64>()
        .0
        .iter()
        .map(|record| {
            let mask = u8::try_from(word(record, 52)).map_err(|_| invalid())?;
            let flags = word(record, 56);
            if flags & !3 != 0 || word(record, 60) != 0 {
                return Err(invalid());
            }
            Ok(Instance {
                transform: std::array::from_fn(|row| {
                    std::array::from_fn(|col| float(record, row * 16 + col * 4))
                }),
                structure_index: word(record, 48),
                mask,
                options: InstanceOptions {
                    opaque: flags & 1 != 0,
                    disable_triangle_culling: flags & 2 != 0,
                },
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((structures, instances))
}

fn create_tlas(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    writable(memory, a[4], 8, 8)?;
    let (structures, instances) = scene(memory, a)?;
    let handle = graphics.raytracing_create_tlas(&structures, &instances)?;
    publish_handle(graphics, memory, a[4], handle)
}

fn update_tlas(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    let (structures, instances) = scene(memory, &a[1..])?;
    graphics.raytracing_update_tlas(a[0], &structures, &instances)
}

fn trace(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    let count = count(a[2], MAX_RAYS)?;
    let flags = a[3] as u32;
    if flags & !7 != 0 {
        return Err(invalid());
    }
    let cull = match flags & 3 {
        0 => CullFaces::None,
        1 => CullFaces::Back,
        2 => CullFaces::Front,
        _ => return Err(invalid()),
    };
    writable(memory, a[4], count * 32, 4)?;
    let rays = read(memory, a[1], count * 48, 4)?
        .as_chunks::<48>()
        .0
        .iter()
        .map(|record| {
            let mask = u8::try_from(word(record, 32)).map_err(|_| invalid())?;
            let t_min = float(record, 12);
            let t_max = float(record, 28);
            if record[36..].iter().any(|&byte| byte != 0)
                || !t_min.is_finite()
                || !t_max.is_finite()
            {
                return Err(invalid());
            }
            Ok(Ray {
                origin: std::array::from_fn(|axis| float(record, axis * 4)),
                direction: std::array::from_fn(|axis| float(record, 16 + axis * 4)),
                t_min,
                t_max,
                mask,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let hits = graphics.raytracing_trace(
        a[0],
        &rays,
        TraceOptions {
            cull,
            opaque_only: flags & 4 != 0,
        },
    )?;
    if hits.len() != count {
        return Err(RaytracingError::Backend("incorrect hit count".into()));
    }
    let mut bytes = vec![0; count * 32];
    for (record, hit) in bytes.as_chunks_mut::<32>().0.iter_mut().zip(hits) {
        if let Some(hit) = hit {
            for (field, value) in [
                1,
                hit.distance.to_bits(),
                hit.primitive_id,
                hit.instance_id,
                hit.barycentric[0].to_bits(),
                hit.barycentric[1].to_bits(),
            ]
            .into_iter()
            .enumerate()
            {
                record[field * 4..field * 4 + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
    }
    memory.write_bytes(a[4], &bytes).map_err(|_| invalid())
}

fn destroy(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), RaytracingError> {
    graphics.raytracing_destroy(a[0])
}

const EXPORTS: [(&str, usize, Body); 6] = [
    ("XenoraRaytracingQuerySupport", 1, query_support),
    ("XenoraCreateBlas", 2, create_blas),
    ("XenoraCreateTlas", 5, create_tlas),
    ("XenoraUpdateTlasInstances", 5, update_tlas),
    ("XenoraTraceRays", 5, trace),
    ("XenoraDestroyAccelerationStructure", 1, destroy),
];

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (name, count, body) in EXPORTS {
        let state = Arc::clone(state);
        registry.register(MODULE, name, move |args, _cpu, memory| {
            let mut values = [0; 5];
            for (index, value) in values.iter_mut().take(count).enumerate() {
                *value = args.get(index, memory).map_err(ExitReason::MemoryFault)?;
            }
            let mut graphics = state
                .graphics
                .lock()
                .map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))?;
            Ok(match body(&mut graphics, &values[..count], memory) {
                Ok(()) => HResult::OK.guest_return(),
                Err(error) => hresult(&error),
            })
        });
        registry.set_status(MODULE, name, ServiceStatus::Implemented);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const PAGE: u64 = 0x10000;
    const OUT: u64 = PAGE + 0x200;
    const DESC: u64 = PAGE + 0x40;
    const VERTICES: u64 = PAGE + 0x80;
    const INDICES: u64 = PAGE + 0x100;
    const E_INVALIDARG: u64 = 0x8007_0057;

    fn memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(PAGE, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut desc = Vec::new();
        desc.extend(VERTICES.to_le_bytes());
        desc.extend(INDICES.to_le_bytes());
        for word in [3u32, 12, 3, 2, 1, 0] {
            desc.extend(word.to_le_bytes());
        }
        memory.write_bytes(DESC, &desc).unwrap();
        let vertices: Vec<_> = [-1.0f32, -1.0, 0.0, 1.0, -1.0, 0.0, 0.0, 1.0, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        memory.write_bytes(VERTICES, &vertices).unwrap();
        memory.write_bytes(INDICES, &[0, 0, 1, 0, 2, 0]).unwrap();
        memory.write_u64(OUT, 0xfeed).unwrap();
        memory
    }

    #[test]
    fn bad_outputs_and_descriptors_leave_the_guest_sentinel_intact() {
        let mut graphics = GraphicsContext::new();
        let mut memory = memory();
        assert_eq!(
            hresult(&create_blas(&mut graphics, &[DESC, PAGE + 0x1000], &mut memory).unwrap_err()),
            E_INVALIDARG
        );
        memory.write_u32(DESC + 36, 1).unwrap();
        assert_eq!(
            hresult(&create_blas(&mut graphics, &[DESC, OUT], &mut memory).unwrap_err()),
            E_INVALIDARG
        );
        assert_eq!(memory.read_u64(OUT).unwrap(), 0xfeed);
        memory.write_u32(DESC + 36, 0).unwrap();
        create_blas(&mut graphics, &[DESC, OUT], &mut memory).unwrap();
        let handle = memory.read_u64(OUT).unwrap();
        graphics.raytracing_destroy(handle).unwrap();
        assert!(matches!(
            graphics.raytracing_destroy(handle),
            Err(RaytracingError::InvalidHandle)
        ));
    }

    #[test]
    fn native_requirement_refuses_software_and_stale_or_foreign_handles() {
        let mut first = GraphicsContext::new();
        let mut second = GraphicsContext::new();
        let mut memory = memory();
        create_blas(&mut first, &[DESC, OUT], &mut memory).unwrap();
        let handle = memory.read_u64(OUT).unwrap();
        assert!(matches!(
            second.raytracing_destroy(handle),
            Err(RaytracingError::InvalidHandle)
        ));
        assert!(matches!(
            first.set_raytracing_backend(xenora_ref::raytracing::SoftwareBackend::default()),
            Err(RaytracingError::Lifetime)
        ));
        second.set_require_metal_without_backend();
        query_support(&mut second, &[OUT], &mut memory).unwrap();
        assert_eq!(memory.read_u32(OUT).unwrap(), 0);
        assert!(matches!(
            create_blas(&mut second, &[DESC, OUT], &mut memory),
            Err(RaytracingError::UnsupportedHardware)
        ));
    }

    #[test]
    fn invalid_ray_flags_or_infinite_guest_interval_leave_hit_bytes_untouched() {
        let mut graphics = GraphicsContext::new();
        let mut memory = memory();
        let ray = PAGE + 0x300;
        let hit = PAGE + 0x400;
        memory.write_u32(ray + 16, 1.0f32.to_bits()).unwrap();
        memory.write_u32(ray + 28, f32::INFINITY.to_bits()).unwrap();
        memory.write_bytes(hit, &[0xab; 32]).unwrap();
        for flags in [0, 3, 8] {
            assert_eq!(
                hresult(&trace(&mut graphics, &[0, ray, 1, flags, hit], &mut memory).unwrap_err()),
                E_INVALIDARG
            );
            let mut bytes = [0; 32];
            memory.read_bytes(hit, &mut bytes).unwrap();
            assert_eq!(bytes, [0xab; 32]);
        }
    }
}
