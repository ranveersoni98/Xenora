// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded native Metal ray tracing over triangle geometry.
//!
//! This module builds primitive and instance acceleration structures through the
//! classic `MTLAccelerationStructureCommandEncoder` API and traces bounded ray
//! batches with `metal::raytracing::intersector<triangle_data, instancing>`.
//!
//! Capability is queried from `MTLDevice.supportsRaytracing` at runtime. The
//! property says that the Metal ray tracing API is usable on the device. It does
//! not say whether the GPU has dedicated ray tracing units, and nothing here
//! claims that it does. A device that reports no support gets
//! [`RaytracingError::UnsupportedHardware`]; there is no CPU fallback.
//!
//! The input layouts are Xenora host contracts. They are not DXR or Xbox
//! layouts, and results on Apple GPUs are not verification on Xbox hardware.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fmt;
use std::mem::{size_of, size_of_val};
use std::ptr::NonNull;
use std::sync::{Mutex, PoisonError};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{Message, sel};
use objc2_foundation::{NSArray, NSString};
use objc2_metal::{
    MTLAccelerationStructure, MTLAccelerationStructureCommandEncoder,
    MTLAccelerationStructureDescriptor, MTLAccelerationStructureInstanceDescriptor,
    MTLAccelerationStructureInstanceOptions, MTLAccelerationStructureTriangleGeometryDescriptor,
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLIndexType, MTLInstanceAccelerationStructureDescriptor,
    MTLLibrary, MTLPackedFloat3, MTLPackedFloat4x3, MTLPrimitiveAccelerationStructureDescriptor,
    MTLResource, MTLResourceOptions, MTLResourceUsage, MTLShaderValidation, MTLSize,
};

use crate::compute::{MetalError, NativeCompute, compile_options, complete_command};
use xenora_ref::raytracing as shared;

/// Most triangles in one bottom-level structure.
pub const MAX_TRIANGLES: usize = 1 << 16;
/// Most vertices in one bottom-level structure.
pub const MAX_VERTICES: usize = 3 * MAX_TRIANGLES;
/// Widest accepted distance between consecutive vertex positions, in bytes.
pub const MAX_VERTEX_STRIDE: usize = 256;
/// Most bottom-level structures referenced by one top-level structure.
pub const MAX_BOTTOM_LEVEL_STRUCTURES: usize = 64;
/// Most instances in one top-level structure.
pub const MAX_INSTANCES: usize = 1024;
/// Most rays traced by one call.
pub const MAX_RAYS: usize = 1 << 16;
/// Largest acceleration structure or build scratch allocation accepted from Metal.
pub const MAX_STRUCTURE_BYTES: usize = 64 * 1024 * 1024;
/// Largest magnitude of a position, transform element or ray component. It keeps
/// products of the inputs finite.
pub const MAX_COORDINATE: f32 = 1.0e18;
/// Smallest absolute determinant accepted for the linear part of an instance
/// transform. Traversal moves rays into object space, which needs the inverse.
pub const MIN_TRANSFORM_DETERMINANT: f64 = 1.0e-12;

/// Row-major 3x4 identity transform.
pub const IDENTITY_TRANSFORM: [[f32; 4]; 3] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
];

const POSITION_BYTES: usize = 3 * size_of::<f32>();
const MAX_TRACE_THREADS_PER_GROUP: usize = 64;
/// Hit record value that the kernel never writes.
const UNWRITTEN: u32 = u32::MAX;

const TRACE_ENTRY: &str = "xenora_trace_rays";
const TRACE_KERNEL: &str = r#"
#include <metal_stdlib>
#include <metal_raytracing>
using namespace metal;
using namespace metal::raytracing;

struct RayRecord {
    packed_float3 origin;
    float t_min;
    packed_float3 direction;
    float t_max;
    uint mask;
    uint pad0;
    uint pad1;
    uint pad2;
};

struct HitRecord {
    uint hit;
    float distance;
    uint primitive_id;
    uint instance_id;
    float2 barycentric;
    uint pad0;
    uint pad1;
};

struct TraceParams {
    uint ray_count;
    uint cull;
    uint opaque_only;
    uint pad0;
};

static_assert(sizeof(RayRecord) == 48, "RayRecord layout");
static_assert(sizeof(HitRecord) == 32, "HitRecord layout");

kernel void xenora_trace_rays(device const RayRecord *rays [[buffer(0)]],
                              device HitRecord *hits [[buffer(1)]],
                              constant TraceParams &params [[buffer(2)]],
                              instance_acceleration_structure scene [[buffer(3)]],
                              uint index [[thread_position_in_grid]]) {
    if (index >= params.ray_count) {
        return;
    }
    const RayRecord input = rays[index];
    ray query(float3(input.origin), float3(input.direction), input.t_min, input.t_max);

    intersector<triangle_data, instancing> tracer;
    tracer.assume_geometry_type(geometry_type::triangle);
    if (params.cull == 1u) {
        tracer.set_triangle_cull_mode(triangle_cull_mode::back);
    } else if (params.cull == 2u) {
        tracer.set_triangle_cull_mode(triangle_cull_mode::front);
    } else {
        tracer.set_triangle_cull_mode(triangle_cull_mode::none);
    }
    // No intersection functions are bound, so non-opaque candidates are either
    // culled by their effective opacity or treated as opaque.
    if (params.opaque_only != 0u) {
        tracer.set_opacity_cull_mode(opacity_cull_mode::non_opaque);
    } else {
        tracer.force_opacity(forced_opacity::opaque);
    }

    const intersection_result<triangle_data, instancing> found =
        tracer.intersect(query, scene, input.mask);

    HitRecord output = {};
    if (found.type == intersection_type::triangle) {
        output.hit = 1u;
        output.distance = found.distance;
        output.primitive_id = found.primitive_id;
        output.instance_id = found.instance_id;
        output.barycentric = found.triangle_barycentric_coord;
    }
    hits[index] = output;
}
"#;

/// A ray tracing request that Xenora refused or Metal failed to execute.
#[derive(Debug)]
pub enum RaytracingError {
    /// The device reports `MTLDevice.supportsRaytracing == NO`.
    UnsupportedHardware {
        /// Registered name of the refusing device.
        device: String,
    },
    /// Vertex or index input violates the triangle geometry contract.
    InvalidGeometry(String),
    /// The instance list, a transform or a structure reference is invalid.
    InvalidInstance(String),
    /// The ray batch violates the ray contract.
    InvalidRay(String),
    /// A structure was built on a different Metal device.
    DeviceMismatch,
    /// Metal reported an allocation size outside Xenora's bounds.
    ResourceLimit(String),
    /// A Metal operation failed.
    Metal(MetalError),
}

impl fmt::Display for RaytracingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedHardware { device } => {
                write!(formatter, "Metal ray tracing is unsupported on {device}")
            }
            Self::InvalidGeometry(detail) => write!(formatter, "invalid geometry: {detail}"),
            Self::InvalidInstance(detail) => write!(formatter, "invalid instance: {detail}"),
            Self::InvalidRay(detail) => write!(formatter, "invalid ray: {detail}"),
            Self::DeviceMismatch => formatter.write_str("structure belongs to another device"),
            Self::ResourceLimit(detail) => write!(formatter, "resource limit: {detail}"),
            Self::Metal(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for RaytracingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Metal(error) => Some(error),
            _ => None,
        }
    }
}

impl From<MetalError> for RaytracingError {
    fn from(error: MetalError) -> Self {
        Self::Metal(error)
    }
}

/// Triangle list indices into a vertex buffer.
#[derive(Clone, Copy, Debug)]
pub enum TriangleIndices<'a> {
    /// 16-bit indices, three per triangle.
    U16(&'a [u16]),
    /// 32-bit indices, three per triangle.
    U32(&'a [u32]),
}

impl TriangleIndices<'_> {
    fn len(&self) -> usize {
        match self {
            Self::U16(indices) => indices.len(),
            Self::U32(indices) => indices.len(),
        }
    }

    fn first_out_of_bounds(&self, vertex_count: usize) -> Option<(usize, u32)> {
        let outside = |index: u32| index as usize >= vertex_count;
        match self {
            Self::U16(indices) => indices
                .iter()
                .map(|&index| u32::from(index))
                .enumerate()
                .find(|&(_, index)| outside(index)),
            Self::U32(indices) => indices
                .iter()
                .copied()
                .enumerate()
                .find(|&(_, index)| outside(index)),
        }
    }

    fn little_endian_bytes(&self) -> Vec<u8> {
        match self {
            Self::U16(indices) => indices.iter().flat_map(|i| i.to_le_bytes()).collect(),
            Self::U32(indices) => indices.iter().flat_map(|i| i.to_le_bytes()).collect(),
        }
    }

    fn native_type(&self) -> MTLIndexType {
        match self {
            Self::U16(_) => MTLIndexType::UInt16,
            Self::U32(_) => MTLIndexType::UInt32,
        }
    }
}

/// Indexed triangle input for one bottom-level structure.
#[derive(Clone, Copy, Debug)]
pub struct TriangleGeometry<'a> {
    /// Vertex data. Each vertex starts with three little-endian `f32` positions;
    /// the rest of its stride is ignored. The last vertex may end after its
    /// position.
    pub vertices: &'a [u8],
    /// Number of vertices described by `vertices`.
    pub vertex_count: usize,
    /// Bytes between consecutive vertices: a multiple of four, from 12 to
    /// [`MAX_VERTEX_STRIDE`].
    pub vertex_stride: usize,
    /// Triangle list indices.
    pub indices: TriangleIndices<'a>,
    /// Geometry opacity, used unless an instance forces opacity.
    pub opaque: bool,
}

impl TriangleGeometry<'_> {
    /// Check the whole geometry contract without touching Metal and return the
    /// triangle count. Degenerate triangles are accepted.
    ///
    /// # Errors
    ///
    /// Returns [`RaytracingError::InvalidGeometry`] for empty or oversized
    /// counts, a bad stride, a short vertex buffer, an index outside the vertex
    /// range, or a position that is not finite or exceeds [`MAX_COORDINATE`].
    pub fn validate(&self) -> Result<usize, RaytracingError> {
        let invalid = |detail: String| Err(RaytracingError::InvalidGeometry(detail));
        if self.vertex_count == 0 || self.vertex_count > MAX_VERTICES {
            return invalid(format!(
                "expected 1..={MAX_VERTICES} vertices, found {}",
                self.vertex_count
            ));
        }
        if self.vertex_stride < POSITION_BYTES
            || self.vertex_stride > MAX_VERTEX_STRIDE
            || !self.vertex_stride.is_multiple_of(size_of::<f32>())
        {
            return invalid(format!(
                "vertex stride must be a multiple of 4 in {POSITION_BYTES}..={MAX_VERTEX_STRIDE}, found {}",
                self.vertex_stride
            ));
        }
        let required = (self.vertex_count - 1) * self.vertex_stride + POSITION_BYTES;
        if self.vertices.len() < required {
            return invalid(format!(
                "vertex buffer holds {} bytes, {required} are required",
                self.vertices.len()
            ));
        }
        let index_count = self.indices.len();
        if index_count == 0 || !index_count.is_multiple_of(3) || index_count / 3 > MAX_TRIANGLES {
            return invalid(format!(
                "expected 1..={MAX_TRIANGLES} index triples, found {index_count} indices"
            ));
        }
        if let Some((position, index)) = self.indices.first_out_of_bounds(self.vertex_count) {
            return invalid(format!(
                "index {position} names vertex {index} of {}",
                self.vertex_count
            ));
        }
        for vertex in 0..self.vertex_count {
            let start = vertex * self.vertex_stride;
            let position = &self.vertices[start..start + POSITION_BYTES];
            for (axis, bytes) in position.as_chunks::<4>().0.iter().enumerate() {
                if !bounded(f32::from_le_bytes(*bytes)) {
                    return invalid(format!(
                        "vertex {vertex} component {axis} is not finite and bounded"
                    ));
                }
            }
        }
        Ok(index_count / 3)
    }

    /// Copy of the vertex data padded to a whole number of strides, so that every
    /// stride-aligned read Metal makes stays inside the buffer.
    fn padded_vertices(&self) -> Vec<u8> {
        let mut padded = vec![0_u8; self.vertex_count * self.vertex_stride];
        let used = self.vertices.len().min(padded.len());
        padded[..used].copy_from_slice(&self.vertices[..used]);
        padded
    }
}

/// Per-instance flags forwarded to Metal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InstanceOptions {
    /// Treat the instanced geometry as opaque, overriding its own flag.
    pub opaque: bool,
    /// Never cull this instance's triangles by facing.
    pub disable_triangle_culling: bool,
}

impl InstanceOptions {
    fn native(self) -> MTLAccelerationStructureInstanceOptions {
        let mut options = MTLAccelerationStructureInstanceOptions::None;
        if self.opaque {
            options |= MTLAccelerationStructureInstanceOptions::Opaque;
        }
        if self.disable_triangle_culling {
            options |= MTLAccelerationStructureInstanceOptions::DisableTriangleCulling;
        }
        options
    }
}

/// One placement of a bottom-level structure. Its position in the instance list
/// is the `instance_id` reported by a hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Instance {
    /// Row-major 3x4 object-to-world transform: row `r` produces world axis `r`
    /// from `[x, y, z, 1]`.
    pub transform: [[f32; 4]; 3],
    /// Index into the bottom-level list given to the top-level build.
    pub structure_index: u32,
    /// Visibility bits. The instance is tested when `mask & ray.mask != 0`.
    pub mask: u8,
    /// Opacity and culling overrides.
    pub options: InstanceOptions,
}

impl Instance {
    fn native(&self) -> MTLAccelerationStructureInstanceDescriptor {
        let rows = &self.transform;
        // Metal's default layout is column-major: three basis columns, then
        // translation.
        let column = |index: usize| MTLPackedFloat3 {
            x: rows[0][index],
            y: rows[1][index],
            z: rows[2][index],
        };
        MTLAccelerationStructureInstanceDescriptor {
            transformationMatrix: MTLPackedFloat4x3 {
                columns: [column(0), column(1), column(2), column(3)],
            },
            options: self.options.native(),
            mask: u32::from(self.mask),
            intersectionFunctionTableOffset: 0,
            accelerationStructureIndex: self.structure_index,
        }
    }
}

const _: () = assert!(size_of::<MTLAccelerationStructureInstanceDescriptor>() == 64);

/// Check an instance list against the number of bottom-level structures without
/// touching Metal.
///
/// # Errors
///
/// Returns [`RaytracingError::InvalidInstance`] for an empty or oversized list,
/// a structure index out of range, a transform element that is not finite or
/// exceeds [`MAX_COORDINATE`], or a transform whose determinant magnitude is
/// below [`MIN_TRANSFORM_DETERMINANT`].
pub fn validate_instances(
    structure_count: usize,
    instances: &[Instance],
) -> Result<(), RaytracingError> {
    let invalid = |detail: String| Err(RaytracingError::InvalidInstance(detail));
    if structure_count == 0 || structure_count > MAX_BOTTOM_LEVEL_STRUCTURES {
        return invalid(format!(
            "expected 1..={MAX_BOTTOM_LEVEL_STRUCTURES} bottom-level structures, found {structure_count}"
        ));
    }
    if instances.is_empty() || instances.len() > MAX_INSTANCES {
        return invalid(format!(
            "expected 1..={MAX_INSTANCES} instances, found {}",
            instances.len()
        ));
    }
    for (number, instance) in instances.iter().enumerate() {
        if instance.structure_index as usize >= structure_count {
            return invalid(format!(
                "instance {number} names structure {} of {structure_count}",
                instance.structure_index
            ));
        }
        if !instance.transform.iter().flatten().copied().all(bounded) {
            return invalid(format!(
                "instance {number} has a transform element that is not finite and bounded"
            ));
        }
        let determinant = shared::linear_determinant(&instance.transform);
        if determinant.abs() < MIN_TRANSFORM_DETERMINANT {
            return invalid(format!(
                "instance {number} has a singular transform (determinant {determinant:e})"
            ));
        }
    }
    Ok(())
}

fn bounded(value: f32) -> bool {
    value.is_finite() && value.abs() <= MAX_COORDINATE
}

/// One ray of a batch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray {
    /// World-space origin.
    pub origin: [f32; 3],
    /// World-space direction. It need not have unit length.
    pub direction: [f32; 3],
    /// Start of the accepted parameter interval, at least zero.
    pub t_min: f32,
    /// End of the accepted parameter interval; may be `f32::INFINITY`.
    pub t_max: f32,
    /// Visibility bits matched against instance masks.
    pub mask: u8,
}

/// Check a ray batch without touching Metal.
///
/// # Errors
///
/// Returns [`RaytracingError::InvalidRay`] for an empty or oversized batch, an
/// origin or direction that is not finite and bounded, a zero direction, a
/// negative or non-finite `t_min`, or a `t_max` that is NaN or below `t_min`.
pub fn validate_rays(rays: &[Ray]) -> Result<(), RaytracingError> {
    let invalid = |detail: String| Err(RaytracingError::InvalidRay(detail));
    if rays.is_empty() || rays.len() > MAX_RAYS {
        return invalid(format!(
            "expected 1..={MAX_RAYS} rays, found {}",
            rays.len()
        ));
    }
    for (number, ray) in rays.iter().enumerate() {
        if !ray
            .origin
            .iter()
            .chain(&ray.direction)
            .copied()
            .all(bounded)
        {
            return invalid(format!(
                "ray {number} has an origin or direction that is not finite and bounded"
            ));
        }
        if ray.direction == [0.0; 3] {
            return invalid(format!("ray {number} has a zero direction"));
        }
        if !ray.t_min.is_finite() || ray.t_min < 0.0 || ray.t_max.is_nan() || ray.t_max < ray.t_min
        {
            return invalid(format!(
                "ray {number} needs 0 <= t_min <= t_max, found {}..{}",
                ray.t_min, ray.t_max
            ));
        }
    }
    Ok(())
}

/// Which triangle facing a trace discards. Facing follows the Metal
/// intersector's default front-facing winding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CullFaces {
    /// Test both facings.
    #[default]
    None,
    /// Discard back-facing triangles.
    Back,
    /// Discard front-facing triangles.
    Front,
}

/// Intersector settings applied to every ray of a batch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TraceOptions {
    /// Facing to discard, unless an instance disables triangle culling.
    pub cull: CullFaces,
    /// Skip triangles whose effective opacity is non-opaque. When false, every
    /// triangle is treated as opaque.
    pub opaque_only: bool,
}

/// The closest accepted triangle intersection of one ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit {
    /// Ray parameter: the hit point is `origin + distance * direction`.
    pub distance: f32,
    /// Triangle number within the instanced structure.
    pub primitive_id: u32,
    /// Position of the instance in the top-level build list.
    pub instance_id: u32,
    /// Weights of triangle vertices 1 and 2; vertex 0 has `1 - u - v`.
    pub barycentric: [f32; 2],
}

/// Settings for one bottom-level build.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuildOptions {
    /// Replace the built structure with its compacted copy.
    pub compact: bool,
}

/// Sizes recorded while building a structure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildReport {
    /// Structure bytes requested by `accelerationStructureSizesWithDescriptor`.
    pub structure_bytes: usize,
    /// Build scratch bytes requested by the same query.
    pub scratch_bytes: usize,
    /// Compacted size reported by the GPU, when compaction was requested.
    pub compacted_bytes: Option<usize>,
}

type Structure = Retained<ProtocolObject<dyn MTLAccelerationStructure>>;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// A built primitive acceleration structure over triangles (BLAS).
pub struct BottomLevelAccelerationStructure {
    structure: Structure,
    triangle_count: usize,
    report: BuildReport,
}

impl BottomLevelAccelerationStructure {
    /// Number of triangles the structure was built from.
    #[must_use]
    pub const fn triangle_count(&self) -> usize {
        self.triangle_count
    }

    /// Sizes recorded during the build.
    #[must_use]
    pub const fn report(&self) -> BuildReport {
        self.report
    }

    /// Size of the live Metal structure, in bytes.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        autoreleasepool(|_| self.structure.size())
    }
}

/// A built instance acceleration structure (TLAS). It keeps the bottom-level
/// structures it references alive.
pub struct TopLevelAccelerationStructure {
    structure: Structure,
    bottom_level: Vec<Structure>,
    instance_triangles: Vec<usize>,
    report: BuildReport,
}

impl TopLevelAccelerationStructure {
    /// Number of instances in the structure.
    #[must_use]
    pub fn instance_count(&self) -> usize {
        self.instance_triangles.len()
    }

    /// Sizes recorded during the build.
    #[must_use]
    pub const fn report(&self) -> BuildReport {
        self.report
    }
}

impl NativeCompute {
    /// Whether the device reports `MTLDevice.supportsRaytracing`. This covers
    /// use of the Metal ray tracing API from compute pipelines. It does not
    /// report dedicated ray tracing units.
    #[must_use]
    pub fn supports_raytracing(&self) -> bool {
        autoreleasepool(|_| self.device().supportsRaytracing())
    }
}

fn require_support(
    supported: bool,
    device: impl FnOnce() -> String,
) -> Result<(), RaytracingError> {
    if supported {
        Ok(())
    } else {
        Err(RaytracingError::UnsupportedHardware { device: device() })
    }
}

/// Ray tracing on one [`NativeCompute`] device.
///
/// Every call is synchronous: it commits its own command buffer and returns only
/// after Metal reports completion. That wait is the barrier between a
/// bottom-level build, the top-level build that references it and the trace.
pub struct RaytracingContext<'gpu> {
    owned: OwnedRaytracingContext,
    _gpu: &'gpu NativeCompute,
}

impl<'gpu> RaytracingContext<'gpu> {
    /// Check device support and compile the intersection kernel.
    pub fn new(gpu: &'gpu NativeCompute) -> Result<Self, RaytracingError> {
        Ok(Self {
            owned: OwnedRaytracingContext::new(gpu)?,
            _gpu: gpu,
        })
    }

    /// Whether shader validation was requested and reported active.
    #[must_use]
    pub const fn shader_validation_verified(&self) -> bool {
        self.owned.shader_validation
    }

    /// Build a primitive acceleration structure from indexed triangles.
    pub fn build_bottom_level(
        &self,
        geometry: &TriangleGeometry<'_>,
        options: BuildOptions,
    ) -> Result<BottomLevelAccelerationStructure, RaytracingError> {
        self.owned
            .build_bottom_level_with_limit(geometry, options, MAX_STRUCTURE_BYTES)
    }

    /// Build an instance acceleration structure over completed bottom-level structures.
    pub fn build_top_level(
        &self,
        structures: &[&BottomLevelAccelerationStructure],
        instances: &[Instance],
    ) -> Result<TopLevelAccelerationStructure, RaytracingError> {
        self.owned
            .build_top_level_with_limit(structures, instances, MAX_STRUCTURE_BYTES, false)
    }

    /// Trace a batch and return its closest hits in input order.
    pub fn trace(
        &self,
        scene: &TopLevelAccelerationStructure,
        rays: &[Ray],
        options: TraceOptions,
    ) -> Result<Vec<Option<RayHit>>, RaytracingError> {
        self.owned.trace(scene, rays, options)
    }
}

struct OwnedRaytracingContext {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Option<Retained<ProtocolObject<dyn MTLComputePipelineState>>>,
    shader_validation: bool,
}

impl OwnedRaytracingContext {
    /// Check device support and compile the intersection kernel.
    ///
    /// # Errors
    ///
    /// Returns [`RaytracingError::UnsupportedHardware`] when the device reports
    /// no ray tracing support, or a Metal error when compilation fails or a
    /// requested shader validation is not active.
    fn new(gpu: &NativeCompute) -> Result<Self, RaytracingError> {
        let mut context = Self::uncompiled(gpu)?;
        context.ensure_pipeline()?;
        Ok(context)
    }

    fn uncompiled(gpu: &NativeCompute) -> Result<Self, RaytracingError> {
        require_support(gpu.supports_raytracing(), || gpu.device_name())?;
        Ok(Self {
            device: Message::retain(gpu.device()),
            queue: Message::retain(gpu.queue()),
            pipeline: None,
            shader_validation: false,
        })
    }

    fn ensure_pipeline(&mut self) -> Result<(), RaytracingError> {
        if self.pipeline.is_some() {
            return Ok(());
        }
        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self
                .device
                .newLibraryWithSource_options_error(
                    &NSString::from_str(TRACE_KERNEL),
                    Some(&options),
                )
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let function = library
                .newFunctionWithName(&NSString::from_str(TRACE_ENTRY))
                .ok_or_else(|| {
                    MetalError::new("newFunctionWithName", format!("missing {TRACE_ENTRY}"))
                })?;
            let pipeline = self
                .device
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|error| {
                    MetalError::new(
                        "newComputePipelineStateWithFunction",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let shader_validation = crate::archive::current_shader_validation();
            if shader_validation {
                require_active_validation(&pipeline)?;
            }
            self.pipeline = Some(pipeline);
            self.shader_validation = shader_validation;
            Ok(())
        })
    }

    fn build_bottom_level_with_limit(
        &self,
        geometry: &TriangleGeometry<'_>,
        options: BuildOptions,
        byte_limit: usize,
    ) -> Result<BottomLevelAccelerationStructure, RaytracingError> {
        let triangle_count = geometry.validate()?;
        autoreleasepool(|_| {
            let vertex_buffer = self.input_buffer(&geometry.padded_vertices())?;
            let index_buffer = self.input_buffer(&geometry.indices.little_endian_bytes())?;

            let triangles = MTLAccelerationStructureTriangleGeometryDescriptor::descriptor();
            triangles.setVertexBuffer(Some(&vertex_buffer));
            triangles.setVertexStride(geometry.vertex_stride);
            triangles.setIndexBuffer(Some(&index_buffer));
            triangles.setIndexType(geometry.indices.native_type());
            triangles.setTriangleCount(triangle_count);
            triangles.setOpaque(geometry.opaque);

            let descriptor = MTLPrimitiveAccelerationStructureDescriptor::descriptor();
            let geometries = NSArray::from_retained_slice(&[Retained::into_super(triangles)]);
            descriptor.setGeometryDescriptors(Some(&geometries));

            let (mut structure, mut report) = self.build(&descriptor, byte_limit)?;
            if options.compact {
                let (compacted, bytes) = self.compact(&structure, report.structure_bytes)?;
                structure = compacted;
                report.compacted_bytes = Some(bytes);
            }
            Ok(BottomLevelAccelerationStructure {
                structure,
                triangle_count,
                report,
            })
        })
    }

    fn build_top_level_with_limit(
        &self,
        structures: &[&BottomLevelAccelerationStructure],
        instances: &[Instance],
        byte_limit: usize,
        world_facing: bool,
    ) -> Result<TopLevelAccelerationStructure, RaytracingError> {
        validate_instances(structures.len(), instances)?;
        autoreleasepool(|_| {
            for bottom in structures {
                self.require_same_device(&bottom.structure)?;
            }
            let records: Vec<_> = instances.iter().map(|instance| {
                let mut native = instance.native();
                // The shared guest contract defines facing in world space.
                // Reflection reverses winding, so override Metal's default
                // object-space winding only for these guest instances.
                if world_facing && shared::linear_determinant(&instance.transform) < 0.0 {
                    native.options |= MTLAccelerationStructureInstanceOptions::TriangleFrontFacingWindingCounterClockwise;
                }
                native
            }).collect();
            let instance_buffer = self.input_buffer(plain_bytes(&records))?;
            let bottom_level: Vec<Structure> = structures
                .iter()
                .map(|bottom| bottom.structure.clone())
                .collect();

            let descriptor = MTLInstanceAccelerationStructureDescriptor::descriptor();
            descriptor.setInstancedAccelerationStructures(Some(&NSArray::from_retained_slice(
                &bottom_level,
            )));
            descriptor.setInstanceDescriptorBuffer(Some(&instance_buffer));
            descriptor.setInstanceCount(records.len());
            // SAFETY: The stride is the size of the default descriptor type and
            // the buffer holds exactly `records.len()` of them from offset zero.
            unsafe {
                descriptor.setInstanceDescriptorStride(size_of::<
                    MTLAccelerationStructureInstanceDescriptor,
                >());
            }

            let (structure, report) = self.build(&descriptor, byte_limit)?;
            Ok(TopLevelAccelerationStructure {
                structure,
                instance_triangles: instances
                    .iter()
                    .map(|instance| structures[instance.structure_index as usize].triangle_count)
                    .collect(),
                bottom_level,
                report,
            })
        })
    }

    /// Trace a batch and return the closest hit of each ray, in input order.
    ///
    /// # Errors
    ///
    /// Returns [`RaytracingError::InvalidRay`] or
    /// [`RaytracingError::DeviceMismatch`] before encoding, or a Metal error
    /// when the dispatch fails or leaves a result unwritten or out of range.
    pub fn trace(
        &self,
        scene: &TopLevelAccelerationStructure,
        rays: &[Ray],
        options: TraceOptions,
    ) -> Result<Vec<Option<RayHit>>, RaytracingError> {
        validate_rays(rays)?;
        let pipeline = self.pipeline.as_ref().ok_or_else(|| {
            MetalError::new(
                "ray tracing pipeline",
                "intersection pipeline is not initialized",
            )
        })?;
        autoreleasepool(|_| {
            self.require_same_device(&scene.structure)?;
            let records: Vec<RayRecord> = rays.iter().map(RayRecord::from).collect();
            let ray_buffer = self.input_buffer(plain_bytes(&records))?;
            let unwritten = vec![HitRecord::UNWRITTEN; rays.len()];
            let hit_buffer = self.input_buffer(plain_bytes(&unwritten))?;
            let params = TraceParams {
                // Bounded by MAX_RAYS above.
                ray_count: rays.len() as u32,
                cull: match options.cull {
                    CullFaces::None => 0,
                    CullFaces::Back => 1,
                    CullFaces::Front => 2,
                },
                opaque_only: u32::from(options.opaque_only),
                padding: 0,
            };

            let command = self.command_buffer()?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "encoder creation failed")
            })?;
            encoder.setComputePipelineState(pipeline);
            // SAFETY: The indices and record layouts match the trusted kernel.
            // Both buffers hold `rays.len()` records, the parameter bytes are
            // copied during the call, and the scene and every structure it
            // references stay borrowed until the command has completed.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(&ray_buffer), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&hit_buffer), 0, 1);
                encoder.setBytes_length_atIndex(
                    NonNull::from(&params).cast::<c_void>(),
                    size_of_val(&params),
                    2,
                );
                encoder.setAccelerationStructure_atBufferIndex(Some(&scene.structure), 3);
            }
            // Bottom-level structures are reached only through the instances, so
            // they must be declared resident explicitly.
            for bottom in &scene.bottom_level {
                encoder
                    .useResource_usage(ProtocolObject::from_ref(&**bottom), MTLResourceUsage::Read);
            }
            let group = pipeline
                .maxTotalThreadsPerThreadgroup()
                .min(MAX_TRACE_THREADS_PER_GROUP);
            encoder.dispatchThreads_threadsPerThreadgroup(row(rays.len()), row(group));
            encoder.endEncoding();
            complete_command(&command)?;

            read_hits(&hit_buffer, rays.len(), &scene.instance_triangles)
        })
    }

    fn require_same_device(&self, structure: &Structure) -> Result<(), RaytracingError> {
        if structure.device().registryID() == self.device.registryID() {
            Ok(())
        } else {
            Err(RaytracingError::DeviceMismatch)
        }
    }

    fn input_buffer(&self, bytes: &[u8]) -> Result<Buffer, MetalError> {
        // SAFETY: Metal copies exactly `bytes.len()` initialized bytes from the
        // live slice during this call. Callers never pass an empty slice.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                NonNull::from(bytes).cast::<c_void>(),
                bytes.len(),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| MetalError::new("newBufferWithBytes", "ray tracing buffer failed"))
    }

    fn command_buffer(&self) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError> {
        self.queue
            .commandBuffer()
            .ok_or_else(|| MetalError::new("commandBuffer", "command buffer creation failed"))
    }

    /// Encode acceleration structure commands into a new command buffer and wait
    /// for it to complete.
    fn run_structure_commands(
        &self,
        encode: impl FnOnce(&ProtocolObject<dyn MTLAccelerationStructureCommandEncoder>),
    ) -> Result<(), MetalError> {
        let command = self.command_buffer()?;
        let encoder = command
            .accelerationStructureCommandEncoder()
            .ok_or_else(|| {
                MetalError::new(
                    "accelerationStructureCommandEncoder",
                    "encoder creation failed",
                )
            })?;
        encode(&encoder);
        encoder.endEncoding();
        complete_command(&command)
    }

    fn allocate_structure(&self, bytes: usize) -> Result<Structure, MetalError> {
        self.device
            .newAccelerationStructureWithSize(bytes)
            .ok_or_else(|| {
                MetalError::new(
                    "newAccelerationStructureWithSize",
                    format!("failed to allocate {bytes} bytes"),
                )
            })
    }

    fn build(
        &self,
        descriptor: &MTLAccelerationStructureDescriptor,
        byte_limit: usize,
    ) -> Result<(Structure, BuildReport), RaytracingError> {
        let sizes = self
            .device
            .accelerationStructureSizesWithDescriptor(descriptor);
        let structure_bytes = sizes.accelerationStructureSize;
        let scratch_bytes = sizes.buildScratchBufferSize;
        if structure_bytes == 0
            || structure_bytes > byte_limit
            || scratch_bytes > MAX_STRUCTURE_BYTES
        {
            return Err(RaytracingError::ResourceLimit(format!(
                "build needs {structure_bytes} structure and {scratch_bytes} scratch bytes, structure limit {byte_limit}, scratch limit {MAX_STRUCTURE_BYTES}"
            )));
        }
        let structure = self.allocate_structure(structure_bytes)?;
        if structure.size() > byte_limit {
            return Err(RaytracingError::ResourceLimit(format!(
                "allocated structure exceeds {byte_limit} bytes"
            )));
        }
        let scratch = self
            .device
            .newBufferWithLength_options(
                scratch_bytes.max(1),
                MTLResourceOptions::StorageModePrivate,
            )
            .ok_or_else(|| MetalError::new("newBufferWithLength", "scratch allocation failed"))?;
        self.run_structure_commands(|encoder| {
            // Structure and scratch have the sizes queried for this descriptor
            // on this device, and the descriptor's inputs were validated.
            encoder.buildAccelerationStructure_descriptor_scratchBuffer_scratchBufferOffset(
                &structure, descriptor, &scratch, 0,
            );
        })?;
        Ok((
            structure,
            BuildReport {
                structure_bytes,
                scratch_bytes,
                compacted_bytes: None,
            },
        ))
    }

    fn compact(
        &self,
        source: &Structure,
        source_bytes: usize,
    ) -> Result<(Structure, usize), RaytracingError> {
        let size_buffer = self.input_buffer(&0_u32.to_le_bytes())?;
        self.run_structure_commands(|encoder| {
            encoder.writeCompactedAccelerationStructureSize_toBuffer_offset(
                source,
                &size_buffer,
                0,
            );
        })?;
        // SAFETY: The shared buffer holds one `u32` and the command that wrote it
        // has completed.
        let bytes = unsafe { size_buffer.contents().cast::<u32>().as_ptr().read() } as usize;
        if bytes == 0 || bytes > source_bytes {
            return Err(RaytracingError::ResourceLimit(format!(
                "compacted size {bytes} is outside 1..={source_bytes}"
            )));
        }
        let destination = self.allocate_structure(bytes)?;
        self.run_structure_commands(|encoder| {
            // The destination has the compacted size the GPU reported for the
            // source, and the two structures are separate allocations.
            encoder
                .copyAndCompactAccelerationStructure_toAccelerationStructure(source, &destination);
        })?;
        Ok((destination, bytes))
    }
}

/// Maximum live bottom-level structures in a persistent backend.
const MAX_LIVE_BLAS: usize = shared::MAX_BOTTOM_LEVEL_STRUCTURES;
/// Maximum live top-level structures in a persistent backend.
const MAX_LIVE_TLAS: usize = shared::MAX_TOP_LEVEL_STRUCTURES;

struct PersistentScene {
    scene: TopLevelAccelerationStructure,
    bottom_handles: Vec<u64>,
}

/// Persistent guest-facing implementation of the shared ray tracing contract.
/// Each successful build owns a native acceleration structure until destruction.
/// The context retains the device and queue independently of the caller.
pub struct PersistentRaytracingBackend {
    state: Mutex<PersistentState>,
}

struct PersistentState {
    context: OwnedRaytracingContext,
    bottom: BTreeMap<u64, BottomLevelAccelerationStructure>,
    top: BTreeMap<u64, PersistentScene>,
    next_handle: u64,
}

// SAFETY: Metal resource objects may move between threads. All access to
// this state is serialized by its owning mutex, and every submitted command
// completes before the state can be moved or accessed by another thread.
unsafe impl Send for PersistentState {}

impl PersistentRaytracingBackend {
    /// Retain the native device and queue if the device reports ray tracing support.
    /// The first BLAS creation compiles the intersection pipeline, keeping
    /// initialization failures local to the ray tracing service.
    pub fn new(gpu: &NativeCompute) -> Result<Self, RaytracingError> {
        Ok(Self {
            state: Mutex::new(PersistentState {
                context: OwnedRaytracingContext::uncompiled(gpu)?,
                bottom: BTreeMap::new(),
                top: BTreeMap::new(),
                next_handle: 1,
            }),
        })
    }
}

impl PersistentState {
    fn available_bytes(&self) -> usize {
        autoreleasepool(|_| {
            let bottom: usize = self.bottom.values().map(|blas| blas.structure.size()).sum();
            let top: usize = self
                .top
                .values()
                .map(|tlas| tlas.scene.structure.size())
                .sum();
            MAX_STRUCTURE_BYTES - bottom - top
        })
    }

    fn next_handle(&self) -> Result<u64, shared::RaytracingError> {
        if self.next_handle == u64::MAX {
            return Err(shared::RaytracingError::ResourceLimit(
                "handle space exhausted".into(),
            ));
        }
        Ok(self.next_handle)
    }

    fn build_scene(
        &self,
        structures: &[u64],
        instances: &[shared::Instance],
    ) -> Result<PersistentScene, shared::RaytracingError> {
        if structures.len() > MAX_BOTTOM_LEVEL_STRUCTURES || instances.len() > MAX_INSTANCES {
            return Err(shared::RaytracingError::InvalidInstance(
                "too many structures or instances".into(),
            ));
        }
        let bottom: Vec<_> = structures
            .iter()
            .map(|handle| {
                self.bottom
                    .get(handle)
                    .ok_or(shared::RaytracingError::InvalidHandle)
            })
            .collect::<Result<_, _>>()?;
        let instances: Vec<_> = instances
            .iter()
            .map(|instance| Instance {
                transform: instance.transform,
                structure_index: instance.structure_index,
                mask: instance.mask,
                options: InstanceOptions {
                    opaque: instance.options.opaque,
                    disable_triangle_culling: instance.options.disable_triangle_culling,
                },
            })
            .collect();
        // The old scene remains live during an update until the replacement
        // has completed. Its allocation counts against the budget here.
        let scene = self.context.build_top_level_with_limit(
            &bottom,
            &instances,
            self.available_bytes(),
            true,
        )?;
        Ok(PersistentScene {
            scene,
            bottom_handles: structures.to_vec(),
        })
    }
}

impl From<RaytracingError> for shared::RaytracingError {
    fn from(error: RaytracingError) -> Self {
        match error {
            RaytracingError::UnsupportedHardware { .. } => Self::UnsupportedHardware,
            RaytracingError::InvalidGeometry(detail) => Self::InvalidGeometry(detail),
            RaytracingError::InvalidInstance(detail) => Self::InvalidInstance(detail),
            RaytracingError::InvalidRay(detail) => Self::InvalidRay(detail),
            RaytracingError::ResourceLimit(detail) => Self::ResourceLimit(detail),
            other => Self::Backend(other.to_string()),
        }
    }
}

impl PersistentState {
    fn create_blas(
        &mut self,
        geometry: &shared::TriangleGeometry<'_>,
    ) -> Result<u64, shared::RaytracingError> {
        if self.bottom.len() >= MAX_LIVE_BLAS {
            return Err(shared::RaytracingError::ResourceLimit(
                "live BLAS limit".into(),
            ));
        }
        let handle = self.next_handle()?;
        let geometry = TriangleGeometry {
            vertices: geometry.vertices,
            vertex_count: geometry.vertex_count,
            vertex_stride: geometry.vertex_stride,
            indices: match geometry.indices {
                shared::TriangleIndices::U16(indices) => TriangleIndices::U16(indices),
                shared::TriangleIndices::U32(indices) => TriangleIndices::U32(indices),
            },
            opaque: geometry.opaque,
        };
        // Refuse malformed input before compiling the optional pipeline.
        geometry.validate()?;
        self.context.ensure_pipeline()?;
        let blas = self.context.build_bottom_level_with_limit(
            &geometry,
            BuildOptions::default(),
            self.available_bytes(),
        )?;
        self.bottom.insert(handle, blas);
        self.next_handle += 1;
        Ok(handle)
    }

    fn create_tlas(
        &mut self,
        structures: &[u64],
        instances: &[shared::Instance],
    ) -> Result<u64, shared::RaytracingError> {
        if self.top.len() >= MAX_LIVE_TLAS {
            return Err(shared::RaytracingError::ResourceLimit(
                "live TLAS limit".into(),
            ));
        }
        let handle = self.next_handle()?;
        let scene = self.build_scene(structures, instances)?;
        self.top.insert(handle, scene);
        self.next_handle += 1;
        Ok(handle)
    }

    fn update_tlas(
        &mut self,
        handle: u64,
        structures: &[u64],
        instances: &[shared::Instance],
    ) -> Result<(), shared::RaytracingError> {
        if !self.top.contains_key(&handle) {
            return Err(shared::RaytracingError::InvalidHandle);
        }
        let scene = self.build_scene(structures, instances)?;
        autoreleasepool(|_| drop(self.top.insert(handle, scene)));
        Ok(())
    }

    fn trace(
        &self,
        handle: u64,
        rays: &[shared::Ray],
        options: shared::TraceOptions,
    ) -> Result<Vec<Option<shared::RayHit>>, shared::RaytracingError> {
        let scene = &self
            .top
            .get(&handle)
            .ok_or(shared::RaytracingError::InvalidHandle)?
            .scene;
        if rays.len() > MAX_RAYS {
            return Err(shared::RaytracingError::InvalidRay(
                "ray batch exceeds limit".into(),
            ));
        }
        let rays: Vec<_> = rays
            .iter()
            .map(|ray| Ray {
                origin: ray.origin,
                direction: ray.direction,
                t_min: ray.t_min,
                t_max: ray.t_max,
                mask: ray.mask,
            })
            .collect();
        let options = TraceOptions {
            cull: match options.cull {
                shared::CullFaces::None => CullFaces::None,
                shared::CullFaces::Back => CullFaces::Back,
                shared::CullFaces::Front => CullFaces::Front,
            },
            opaque_only: options.opaque_only,
        };
        let hits = self.context.trace(scene, &rays, options)?;
        Ok(hits
            .into_iter()
            .map(|hit| {
                hit.map(|hit| shared::RayHit {
                    distance: hit.distance,
                    primitive_id: hit.primitive_id,
                    instance_id: hit.instance_id,
                    barycentric: hit.barycentric,
                })
            })
            .collect())
    }

    fn destroy(&mut self, handle: u64) -> Result<(), shared::RaytracingError> {
        if self
            .top
            .values()
            .any(|scene| scene.bottom_handles.contains(&handle))
        {
            return Err(shared::RaytracingError::Lifetime);
        }
        autoreleasepool(|_| {
            if self.top.remove(&handle).is_some() || self.bottom.remove(&handle).is_some() {
                Ok(())
            } else {
                Err(shared::RaytracingError::InvalidHandle)
            }
        })
    }
}

impl shared::Backend for PersistentRaytracingBackend {
    fn supported(&self) -> bool {
        true
    }

    fn create_blas(
        &mut self,
        geometry: &shared::TriangleGeometry<'_>,
    ) -> Result<u64, shared::RaytracingError> {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .create_blas(geometry)
    }

    fn create_tlas(
        &mut self,
        structures: &[u64],
        instances: &[shared::Instance],
    ) -> Result<u64, shared::RaytracingError> {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .create_tlas(structures, instances)
    }

    fn update_tlas(
        &mut self,
        handle: u64,
        structures: &[u64],
        instances: &[shared::Instance],
    ) -> Result<(), shared::RaytracingError> {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .update_tlas(handle, structures, instances)
    }

    fn trace(
        &self,
        handle: u64,
        rays: &[shared::Ray],
        options: shared::TraceOptions,
    ) -> Result<Vec<Option<shared::RayHit>>, shared::RaytracingError> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .trace(handle, rays, options)
    }

    fn destroy(&mut self, handle: u64) -> Result<(), shared::RaytracingError> {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .destroy(handle)
    }
}

impl Drop for PersistentState {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            self.top.clear();
            self.bottom.clear();
        });
    }
}

fn require_active_validation(
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
) -> Result<(), MetalError> {
    if !pipeline.respondsToSelector(sel!(shaderValidation)) {
        return Err(MetalError::new(
            "shaderValidation",
            "the runtime lacks the pipeline state query",
        ));
    }
    // SAFETY: The selector exists and this new pipeline is private to the
    // current thread.
    if unsafe { pipeline.shaderValidation() } != MTLShaderValidation::Enabled {
        return Err(MetalError::new(
            "shaderValidation",
            "shader validation requested but inactive for the ray tracing pipeline",
        ));
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RayRecord {
    origin: [f32; 3],
    t_min: f32,
    direction: [f32; 3],
    t_max: f32,
    mask: u32,
    padding: [u32; 3],
}

impl From<&Ray> for RayRecord {
    fn from(ray: &Ray) -> Self {
        Self {
            origin: ray.origin,
            t_min: ray.t_min,
            direction: ray.direction,
            t_max: ray.t_max,
            mask: u32::from(ray.mask),
            padding: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HitRecord {
    hit: u32,
    distance: f32,
    primitive_id: u32,
    instance_id: u32,
    barycentric: [f32; 2],
    padding: [u32; 2],
}

impl HitRecord {
    const UNWRITTEN: Self = Self {
        hit: UNWRITTEN,
        distance: 0.0,
        primitive_id: 0,
        instance_id: 0,
        barycentric: [0.0; 2],
        padding: [0; 2],
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TraceParams {
    ray_count: u32,
    cull: u32,
    opaque_only: u32,
    padding: u32,
}

const _: () = assert!(size_of::<RayRecord>() == 48);
const _: () = assert!(size_of::<HitRecord>() == 32);
const _: () = assert!(size_of::<TraceParams>() == 16);

/// Types whose every byte is initialized: `repr(C)` aggregates of 32-bit fields
/// without implicit padding, as asserted by their size checks.
trait PlainRecord: Copy {}
impl PlainRecord for RayRecord {}
impl PlainRecord for HitRecord {}
impl PlainRecord for MTLAccelerationStructureInstanceDescriptor {}

fn plain_bytes<T: PlainRecord>(records: &[T]) -> &[u8] {
    // SAFETY: `PlainRecord` types have no uninitialized bytes, and the returned
    // slice borrows `records` for the same lifetime and exact byte length.
    unsafe { std::slice::from_raw_parts(records.as_ptr().cast::<u8>(), size_of_val(records)) }
}

fn read_hits(
    buffer: &ProtocolObject<dyn MTLBuffer>,
    count: usize,
    instance_triangles: &[usize],
) -> Result<Vec<Option<RayHit>>, RaytracingError> {
    let records = buffer.contents().cast::<HitRecord>().as_ptr();
    (0..count)
        .map(|number| {
            // SAFETY: The completed command wrote into a shared buffer holding
            // `count` records; every bit pattern is a valid `HitRecord`.
            let record = unsafe { records.add(number).read() };
            decode_hit(number, record, instance_triangles)
        })
        .collect()
}

fn decode_hit(
    number: usize,
    record: HitRecord,
    instance_triangles: &[usize],
) -> Result<Option<RayHit>, RaytracingError> {
    let broken = |detail: String| Err(MetalError::new("ray tracing results", detail).into());
    match record.hit {
        0 => Ok(None),
        1 => {
            let triangles = instance_triangles.get(record.instance_id as usize);
            if triangles.is_none_or(|&count| record.primitive_id as usize >= count) {
                return broken(format!(
                    "ray {number} reported primitive {} of instance {}",
                    record.primitive_id, record.instance_id
                ));
            }
            if !record.distance.is_finite()
                || !record.barycentric.iter().all(|value| value.is_finite())
            {
                return broken(format!("ray {number} reported a non-finite hit"));
            }
            Ok(Some(RayHit {
                distance: record.distance,
                primitive_id: record.primitive_id,
                instance_id: record.instance_id,
                barycentric: record.barycentric,
            }))
        }
        other => broken(format!("ray {number} has hit flag {other:#x}")),
    }
}

fn row(width: usize) -> MTLSize {
    MTLSize {
        width,
        height: 1,
        depth: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsupported_device_is_refused_by_name() {
        let error = require_support(false, || "test device".to_owned()).expect_err("refused");
        assert!(
            matches!(&error, RaytracingError::UnsupportedHardware { device } if device == "test device")
        );
        require_support(true, || unreachable!("the name is only read on refusal"))
            .expect("accepted");
    }

    #[test]
    fn row_major_transforms_become_metal_columns() {
        let instance = Instance {
            transform: [
                [1.0, 2.0, 3.0, 4.0],
                [5.0, 6.0, 7.0, 8.0],
                [9.0, 10.0, 11.0, 12.0],
            ],
            structure_index: 7,
            mask: 0xa5,
            options: InstanceOptions {
                opaque: true,
                disable_triangle_culling: true,
            },
        };
        let native = instance.native();
        let columns = native.transformationMatrix.columns;
        assert_eq!([columns[0].x, columns[0].y, columns[0].z], [1.0, 5.0, 9.0]);
        assert_eq!([columns[2].x, columns[2].y, columns[2].z], [3.0, 7.0, 11.0]);
        assert_eq!([columns[3].x, columns[3].y, columns[3].z], [4.0, 8.0, 12.0]);
        assert_eq!(native.mask, 0xa5);
        assert_eq!(native.accelerationStructureIndex, 7);
        assert_eq!(native.options.0, (1 << 0) | (1 << 2));
    }

    #[test]
    fn unwritten_and_out_of_range_records_are_errors() {
        let triangles = [2_usize];
        let hit = HitRecord {
            hit: 1,
            distance: 1.0,
            primitive_id: 1,
            instance_id: 0,
            barycentric: [0.25, 0.25],
            padding: [0; 2],
        };
        assert!(decode_hit(0, hit, &triangles).expect("valid").is_some());
        for broken in [
            HitRecord::UNWRITTEN,
            HitRecord { hit: 2, ..hit },
            HitRecord {
                instance_id: 1,
                ..hit
            },
            HitRecord {
                primitive_id: 2,
                ..hit
            },
            HitRecord {
                distance: f32::NAN,
                ..hit
            },
        ] {
            assert!(decode_hit(0, broken, &triangles).is_err());
        }
    }
}
