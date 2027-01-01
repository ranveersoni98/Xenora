//! Native Metal acceleration structure sizing and synchronous builds.
//! Sizes describe Metal resources, never a serialized guest representation.

use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSArray;
use objc2_metal::{
    MTLAccelerationStructure, MTLAccelerationStructureBoundingBoxGeometryDescriptor,
    MTLAccelerationStructureCommandEncoder, MTLAccelerationStructureDescriptor,
    MTLAccelerationStructureGeometryDescriptor, MTLAccelerationStructureTriangleGeometryDescriptor,
    MTLAccelerationStructureUsage, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLInstanceAccelerationStructureDescriptor,
    MTLPrimitiveAccelerationStructureDescriptor, MTLResource, MTLResourceOptions,
};

#[derive(Clone, Copy, Debug)]
pub enum Geometry {
    Triangles(u32),
    Aabbs(u32),
}

#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    Instances(u32),
    Primitives(&'a [Geometry]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
    pub result: u64,
    pub scratch: u64,
    pub update_scratch: u64,
}

// Backend admission limits, independent of the device's hardware limits.
const MAX_ELEMENTS: u32 = 1 << 24;
const MAX_GEOMETRIES: usize = 4096;

fn validate(input: Input<'_>) -> Result<(), String> {
    let count = match input {
        Input::Instances(n) => n,
        Input::Primitives(gs) => {
            if gs.len() > MAX_GEOMETRIES {
                return Err("too many Metal geometries".into());
            }
            let mut total = 0u32;
            for &(Geometry::Triangles(n) | Geometry::Aabbs(n)) in gs {
                if n == 0 {
                    return Err("empty Metal geometry".into());
                }
                total = total.checked_add(n).ok_or("primitive count overflow")?;
            }
            total
        }
    };
    if !(1..=MAX_ELEMENTS).contains(&count) {
        return Err("Metal acceleration structure count outside backend limits".into());
    }
    Ok(())
}

type Device = ProtocolObject<dyn MTLDevice>;

fn device() -> Result<Retained<Device>, String> {
    let device = MTLCreateSystemDefaultDevice().ok_or("no default Metal device")?;
    if !device.supportsRaytracing() {
        return Err("Metal device lacks ray tracing support".into());
    }
    Ok(device)
}

fn sizes(
    device: &Device,
    descriptor: &MTLAccelerationStructureDescriptor,
    allow_update: bool,
) -> Result<Sizes, String> {
    if allow_update {
        descriptor.setUsage(MTLAccelerationStructureUsage::Refit);
    }
    let raw = device.accelerationStructureSizesWithDescriptor(descriptor);
    if raw.accelerationStructureSize == 0 {
        return Err("Metal returned an empty acceleration structure".into());
    }
    Ok(Sizes {
        result: raw.accelerationStructureSize as u64,
        scratch: raw.buildScratchBufferSize as u64,
        update_scratch: raw.refitScratchBufferSize as u64,
    })
}

fn triangles(count: u32) -> Retained<MTLAccelerationStructureTriangleGeometryDescriptor> {
    let geometry = MTLAccelerationStructureTriangleGeometryDescriptor::new();
    geometry.setVertexStride(size_of::<[f32; 3]>());
    geometry.setTriangleCount(count as usize);
    geometry
}

/// Query the default device without submitting commands or reading guest buffers.
pub fn prebuild(input: Input<'_>, allow_update: bool) -> Result<Sizes, String> {
    validate(input)?;
    let device = device()?;
    match input {
        Input::Instances(count) => {
            let desc = MTLInstanceAccelerationStructureDescriptor::new();
            desc.setInstanceCount(count as usize);
            sizes(&device, &desc, allow_update)
        }
        Input::Primitives(gs) => {
            let geometries: Vec<Retained<MTLAccelerationStructureGeometryDescriptor>> = gs
                .iter()
                .map(|g| match *g {
                    Geometry::Triangles(n) => triangles(n).into_super(),
                    Geometry::Aabbs(n) => {
                        let boxes = MTLAccelerationStructureBoundingBoxGeometryDescriptor::new();
                        boxes.setBoundingBoxCount(n as usize);
                        boxes.into_super()
                    }
                })
                .collect();
            let desc = MTLPrimitiveAccelerationStructureDescriptor::new();
            desc.setGeometryDescriptors(Some(&NSArray::from_retained_slice(&geometries)));
            sizes(&device, &desc, allow_update)
        }
    }
}

/// Build one non-indexed, packed float3 triangle geometry. The caller owns
/// the returned native resource and must retain it for subsequent use.
pub fn build_triangles(
    data: &[[[f32; 3]; 3]],
    allow_update: bool,
) -> Result<Retained<ProtocolObject<dyn MTLAccelerationStructure>>, String> {
    Ok(build_primitives(&[(data, false)], allow_update)?.raw)
}

type Structure = Retained<ProtocolObject<dyn MTLAccelerationStructure>>;
pub type Triangle = [[f32; 3]; 3];

pub struct Built {
    raw: Structure,
    pub sizes: Sizes,
    // Traversal indirectly references each child even after the build completes.
    children: Vec<Structure>,
}

// SAFETY: only completed, immutable Metal resources cross threads. The raw
// handles stay private; no encoder or mapped pointer escapes the submitter.
// Metal resources support concurrent read use and thread-safe retain/release.
unsafe impl Send for Built {}
// SAFETY: shared access only retains or reads the completed structures above.
unsafe impl Sync for Built {}

fn upload<const N: usize>(
    device: &Device,
    data: &[[u32; N]],
) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLBuffer>>, String> {
    // SAFETY: tightly packed initialized words, copied synchronously.
    unsafe {
        device.newBufferWithBytes_length_options(
            std::ptr::NonNull::from(data).cast(),
            size_of_val(data),
            MTLResourceOptions::StorageModeShared,
        )
    }
    .ok_or_else(|| "Metal build input allocation failed".into())
}

pub fn build_primitives(
    groups: &[(&[Triangle], bool)],
    allow_update: bool,
) -> Result<Built, String> {
    if groups.len() > MAX_GEOMETRIES {
        return Err("too many geometries".into());
    }
    let counts = groups
        .iter()
        .map(|(ts, _)| u32::try_from(ts.len()).map(Geometry::Triangles))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "triangle count overflow")?;
    validate(Input::Primitives(&counts))?;
    if groups
        .iter()
        .any(|(ts, _)| ts.iter().flatten().flatten().any(|v| !v.is_finite()))
    {
        return Err("non-finite triangle vertex".into());
    }
    let device = device()?;
    let mut geometries = Vec::with_capacity(groups.len());
    for &(data, opaque) in groups {
        // SAFETY: initialized packed float3 vertices copied before returning.
        let buffer = unsafe {
            device.newBufferWithBytes_length_options(
                std::ptr::NonNull::from(data).cast(),
                size_of_val(data),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or("Metal vertex allocation failed")?;
        let geometry = triangles(data.len() as u32);
        geometry.setVertexBuffer(Some(&buffer));
        geometry.setOpaque(opaque);
        geometries.push(geometry.into_super());
    }
    let desc = MTLPrimitiveAccelerationStructureDescriptor::new();
    desc.setGeometryDescriptors(Some(&NSArray::from_retained_slice(&geometries)));
    submit(&device, &desc, allow_update, Vec::new())
}

pub struct Instance<'a> {
    pub child: &'a Built,
    pub rows: [[f32; 4]; 3],
    pub mask: u8,
}

fn instance_words(rows: [[f32; 4]; 3], mask: u8, index: u32) -> Result<[u32; 16], String> {
    let [[a, b, c, _], [d, e, f, _], [g, h, i, _]] = rows;
    let determinant = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if !determinant.is_normal() || rows.iter().flatten().any(|v| !v.is_finite()) {
        return Err("invalid instance transform".into());
    }
    // MTLAccelerationStructureInstanceDescriptor: four packed float3 columns,
    // options, mask, intersection function table offset, structure index.
    let mut words = [0; 16];
    for (i, w) in words[..12].iter_mut().enumerate() {
        *w = rows[i % 3][i / 3].to_bits();
    }
    words[13] = mask.into();
    words[15] = index;
    Ok(words)
}

pub fn build_instances(instances: &[Instance<'_>], allow_update: bool) -> Result<Built, String> {
    validate(Input::Instances(
        u32::try_from(instances.len()).map_err(|_| "instance count overflow")?,
    ))?;
    let device = instances[0].child.raw.device();
    let mut children = Vec::with_capacity(instances.len());
    let mut records = Vec::with_capacity(instances.len());
    for instance in instances {
        if instance.child.raw.device().registryID() != device.registryID() {
            return Err("instance belongs to another Metal device".into());
        }
        if !instance.child.children.is_empty() {
            return Err("nested instance structure".into());
        }
        records.push(instance_words(
            instance.rows,
            instance.mask,
            children.len() as u32,
        )?);
        children.push(instance.child.raw.clone());
    }
    let buffer = upload(&device, &records)?;
    let desc = MTLInstanceAccelerationStructureDescriptor::new();
    desc.setInstanceCount(records.len());
    desc.setInstanceDescriptorBuffer(Some(&buffer));
    desc.setInstancedAccelerationStructures(Some(&NSArray::from_retained_slice(&children)));
    submit(&device, &desc, allow_update, children)
}

fn submit(
    device: &Device,
    desc: &MTLAccelerationStructureDescriptor,
    allow_update: bool,
    children: Vec<Structure>,
) -> Result<Built, String> {
    let requirements = sizes(device, desc, allow_update)?;
    if requirements.scratch == 0 {
        return Err("zero-length build scratch is unsupported".into());
    }
    let structure = device
        .newAccelerationStructureWithSize(requirements.result as usize)
        .ok_or("Metal acceleration structure allocation failed")?;
    let scratch = device
        .newBufferWithLength_options(
            requirements.scratch as usize,
            MTLResourceOptions::StorageModePrivate,
        )
        .ok_or("Metal scratch allocation failed")?;
    let queue = device.newCommandQueue().ok_or("Metal queue unavailable")?;
    let command = queue
        .commandBuffer()
        .ok_or("Metal command buffer unavailable")?;
    let encoder = command
        .accelerationStructureCommandEncoder()
        .ok_or("Metal acceleration structure encoder unavailable")?;
    encoder.buildAccelerationStructure_descriptor_scratchBuffer_scratchBufferOffset(
        &structure, desc, &scratch, 0,
    );
    encoder.endEncoding();
    command.commit();
    crate::wait_and_check_command(&command).map_err(|e| e.to_string())?;
    Ok(Built {
        raw: structure,
        sizes: requirements,
        children,
    })
}

/// Trace one opaque triangle ray through a completed instance structure.
/// Returns the nearest ray parameter, or `None` for a miss.
pub fn closest_hit(
    scene: &Built,
    origin: [f32; 3],
    direction: [f32; 3],
    interval: [f32; 2],
    mask: u8,
) -> Result<Option<f32>, String> {
    use objc2_foundation::NSString;
    use objc2_metal::{MTLBuffer, MTLComputeCommandEncoder, MTLLibrary, MTLResourceUsage, MTLSize};
    if scene.children.is_empty()
        || direction == [0.; 3]
        || interval[0] < 0.
        || interval[1] < interval[0]
        || origin
            .iter()
            .chain(&direction)
            .chain(&interval)
            .any(|x| !x.is_finite())
    {
        return Err("invalid instance scene or ray".into());
    }
    const SOURCE: &str = r#"
        #include <metal_stdlib>
        #include <metal_raytracing>
        using namespace metal;
        using namespace metal::raytracing;
        kernel void nearest(instance_acceleration_structure scene [[buffer(0)]],
                            constant float *args [[buffer(1)]], device float *result [[buffer(2)]]) {
            ray query(float3(args[0],args[1],args[2]),float3(args[3],args[4],args[5]),args[6],args[7]);
            intersector<triangle_data,instancing> tracer;
            tracer.assume_geometry_type(geometry_type::triangle);
            tracer.force_opacity(forced_opacity::opaque);
            tracer.accept_any_intersection(false);
            auto hit=tracer.intersect(query,scene,uint(args[8]));
            result[0]=hit.type==intersection_type::triangle ? hit.distance : -1.0f;
        }
    "#;
    let device = scene.raw.device();
    let lib = device
        .newLibraryWithSource_options_error(&NSString::from_str(SOURCE), None)
        .map_err(|e| e.to_string())?;
    let kernel = lib
        .newFunctionWithName(&NSString::from_str("nearest"))
        .ok_or("missing ray kernel")?;
    let pipeline = device
        .newComputePipelineStateWithFunction_error(&kernel)
        .map_err(|e| e.to_string())?;
    let args = [
        origin[0],
        origin[1],
        origin[2],
        direction[0],
        direction[1],
        direction[2],
        interval[0],
        interval[1],
        f32::from(mask),
    ];
    let input = upload(&device, &[args.map(f32::to_bits)])?;
    let output = upload(&device, &[[f32::NAN.to_bits()]])?;
    let queue = device.newCommandQueue().ok_or("Metal queue unavailable")?;
    let cmd = queue
        .commandBuffer()
        .ok_or("Metal command buffer unavailable")?;
    let enc = cmd
        .computeCommandEncoder()
        .ok_or("Metal compute encoder unavailable")?;
    enc.setComputePipelineState(&pipeline);
    for child in &scene.children {
        enc.useResource_usage(ProtocolObject::from_ref(&**child), MTLResourceUsage::Read);
    }
    // SAFETY: bindings match the kernel above and all resources live through completion.
    unsafe {
        enc.setAccelerationStructure_atBufferIndex(Some(&scene.raw), 0);
        enc.setBuffer_offset_atIndex(Some(&input), 0, 1);
        enc.setBuffer_offset_atIndex(Some(&output), 0, 2);
    }
    let one = MTLSize {
        width: 1,
        height: 1,
        depth: 1,
    };
    enc.dispatchThreads_threadsPerThreadgroup(one, one);
    enc.endEncoding();
    cmd.commit();
    crate::wait_and_check_command(&cmd).map_err(|e| e.to_string())?;
    // SAFETY: the shared four-byte output has completed its only GPU write.
    let t = unsafe { output.contents().cast::<f32>().read() };
    if t == -1. {
        Ok(None)
    } else if (interval[0]..=interval[1]).contains(&t) {
        Ok(Some(t))
    } else {
        Err("invalid ray result".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_layout_transposes_translation_and_preserves_mask() {
        let rows = [[1., 0., 0., 4.], [0., 2., 0., 5.], [0., 0., 3., 6.]];
        let words = instance_words(rows, 0x81, 7).unwrap();
        assert_eq!(
            &words[9..],
            &[4f32.to_bits(), 5f32.to_bits(), 6f32.to_bits(), 0, 129, 0, 7]
        );
        assert!(instance_words([[f32::NAN; 4]; 3], 0, 0).is_err());
        assert!(instance_words([[0.; 4]; 3], 0, 0).is_err());
    }

    #[test]
    fn rejects_invalid_counts_before_device_access() {
        use Geometry::*;
        for input in [
            Input::Instances(0),
            Input::Instances(MAX_ELEMENTS + 1),
            Input::Primitives(&[]),
            Input::Primitives(&[Triangles(1), Aabbs(0)]),
            Input::Primitives(&[Triangles(u32::MAX), Aabbs(1)]),
            Input::Primitives(&[Triangles(MAX_ELEMENTS), Aabbs(1)]),
            Input::Primitives(&[Triangles(1); MAX_GEOMETRIES + 1]),
        ] {
            assert!(validate(input).is_err());
        }
        assert!(build_triangles(&[], false).is_err());
        assert!(build_triangles(&[[[f32::NAN; 3]; 3]], false).is_err());
    }

    #[cfg(feature = "gpu-tests")]
    #[test]
    fn native_sizes_and_triangle_build() -> Result<(), String> {
        for input in [
            Input::Instances(1),
            Input::Primitives(&[Geometry::Aabbs(1)]),
            Input::Primitives(&[Geometry::Triangles(1)]),
        ] {
            assert!(prebuild(input, true)?.result > 0);
        }
        let triangle = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]];
        let child = build_primitives(&[(&[triangle], true)], true)?;
        let scene = build_instances(
            &[Instance {
                child: &child,
                rows: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 2.]],
                mask: 1,
            }],
            false,
        )?;
        drop(child);
        let trace = |mask| closest_hit(&scene, [0.25, 0.25, 0.], [0., 0., 1.], [0., 3.], mask);
        assert_eq!(trace(1)?, Some(2.));
        assert_eq!(trace(2)?, None);
        Ok(())
    }
}
