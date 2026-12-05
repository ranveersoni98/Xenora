// SPDX-License-Identifier: GPL-3.0-or-later

//! Differential Metal ray tracing tests against the independent CPU reference.
//!
//! Run with Metal API and shader validation:
//!
//! ```sh
//! MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 MTL_SHADER_VALIDATION_ABORT_ON_FAULT=1 \
//!     cargo test --locked -p xenora-metal --features gpu-tests --test raytracing -- --nocapture
//! ```
//!
//! On a device without Metal ray tracing, only the capability test can pass.
//! Every other test fails naming the missing capability.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

#[path = "../support/raytracing_oracle.rs"]
mod oracle;

use objc2_metal::MTLDevice;
use xenora_metal::NativeCompute;
use xenora_metal::raytracing::{
    BottomLevelAccelerationStructure, BuildOptions, CullFaces, IDENTITY_TRANSFORM, Instance,
    InstanceOptions, MAX_INSTANCES, MAX_RAYS, MAX_TRIANGLES, Ray, RayHit, RaytracingContext,
    RaytracingError, TopLevelAccelerationStructure, TraceOptions, TriangleGeometry,
    TriangleIndices,
};

/// Allowed distance error, relative to `max(1, |t|)`. Inputs are binary32 and
/// the reference evaluates them in binary64; Metal does not specify the
/// rounding of its intersection.
const DISTANCE_TOLERANCE: f64 = 1.0e-4;
/// Allowed absolute error of each barycentric weight.
const BARYCENTRIC_TOLERANCE: f64 = 1.0e-4;

fn gpu() -> NativeCompute {
    NativeCompute::new().expect("native Metal device and queue")
}

/// A ray tracing context, or a failure that names the missing capability. A test
/// that needs ray tracing never passes without it.
fn context(gpu: &NativeCompute) -> RaytracingContext<'_> {
    match RaytracingContext::new(gpu) {
        Ok(context) => context,
        Err(error @ RaytracingError::UnsupportedHardware { .. }) => {
            panic!("CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}")
        }
        Err(error) => panic!("IMPLEMENTATION FAILURE: {error}"),
    }
}

/// How mesh data is laid out for one build.
#[derive(Clone, Copy, Debug)]
struct Layout {
    stride: usize,
    wide_indices: bool,
    compact: bool,
}

const TIGHT: Layout = Layout {
    stride: 12,
    wide_indices: false,
    compact: false,
};

fn build_mesh(
    context: &RaytracingContext<'_>,
    mesh: &oracle::Mesh,
    layout: Layout,
) -> BottomLevelAccelerationStructure {
    // Padding is all ones, a NaN pattern, so a wrong stride cannot go unnoticed.
    // The buffer ends right after the last position.
    let mut vertices = Vec::new();
    for (number, position) in mesh.positions.iter().enumerate() {
        vertices.extend(position.iter().flat_map(|value| value.to_le_bytes()));
        if number + 1 < mesh.positions.len() {
            vertices.resize((number + 1) * layout.stride, 0xff);
        }
    }
    let wide: Vec<u32> = mesh.triangles.iter().flatten().copied().collect();
    let narrow: Vec<u16>;
    let indices = if layout.wide_indices {
        TriangleIndices::U32(&wide)
    } else {
        narrow = wide
            .iter()
            .map(|&index| u16::try_from(index).expect("16-bit mesh"))
            .collect();
        TriangleIndices::U16(&narrow)
    };
    context
        .build_bottom_level(
            &TriangleGeometry {
                vertices: &vertices,
                vertex_count: mesh.positions.len(),
                vertex_stride: layout.stride,
                indices,
                opaque: mesh.opaque,
            },
            BuildOptions {
                compact: layout.compact,
            },
        )
        .expect("bottom-level build")
}

fn instance_of(placement: &oracle::Placement) -> Instance {
    Instance {
        transform: placement.rows,
        structure_index: u32::try_from(placement.mesh).expect("mesh number"),
        mask: placement.mask,
        options: InstanceOptions {
            opaque: placement.force_opaque,
            disable_triangle_culling: false,
        },
    }
}

fn build_scene(
    context: &RaytracingContext<'_>,
    meshes: &[oracle::Mesh],
    instances: &[Instance],
    layout: Layout,
) -> TopLevelAccelerationStructure {
    let bottom: Vec<_> = meshes
        .iter()
        .map(|mesh| build_mesh(context, mesh, layout))
        .collect();
    let references: Vec<_> = bottom.iter().collect();
    // The bottom-level owners drop here; the scene keeps its structures alive.
    context
        .build_top_level(&references, instances)
        .expect("top-level build")
}

fn ray_of(query: &oracle::Query) -> Ray {
    Ray {
        origin: query.origin,
        direction: query.direction,
        t_min: query.t_min,
        t_max: query.t_max,
        mask: query.mask,
    }
}

/// Trace queries sharing one opacity setting.
fn trace(
    context: &RaytracingContext<'_>,
    scene: &TopLevelAccelerationStructure,
    queries: &[oracle::Query],
) -> Vec<Option<RayHit>> {
    let opaque_only = queries[0].opaque_only;
    assert!(queries.iter().all(|query| query.opaque_only == opaque_only));
    let rays: Vec<_> = queries.iter().map(ray_of).collect();
    context
        .trace(
            scene,
            &rays,
            TraceOptions {
                cull: CullFaces::None,
                opaque_only,
            },
        )
        .expect("trace")
}

#[derive(Debug, Default)]
struct Comparison {
    hits: usize,
    misses: usize,
    ambiguous: usize,
    distance_error: f64,
    barycentric_error: f64,
}

impl Comparison {
    /// Compare one GPU result with the reference. Hit, instance and primitive
    /// must match exactly; distance and barycentrics within tolerance.
    fn check(&mut self, label: &str, answer: oracle::Answer, found: Option<RayHit>) {
        if answer.ambiguous {
            self.ambiguous += 1;
            return;
        }
        match (answer.closest, found) {
            (None, None) => self.misses += 1,
            (Some(expected), Some(found)) => {
                assert_eq!(
                    (found.instance_id, found.primitive_id),
                    (expected.instance, expected.primitive),
                    "{label}: expected {expected:?}, found {found:?}"
                );
                let distance = (f64::from(found.distance) - expected.distance).abs()
                    / expected.distance.abs().max(1.0);
                let barycentric = (f64::from(found.barycentric[0]) - expected.u)
                    .abs()
                    .max((f64::from(found.barycentric[1]) - expected.v).abs());
                assert!(
                    distance <= DISTANCE_TOLERANCE && barycentric <= BARYCENTRIC_TOLERANCE,
                    "{label}: expected {expected:?}, found {found:?}"
                );
                self.distance_error = self.distance_error.max(distance);
                self.barycentric_error = self.barycentric_error.max(barycentric);
                self.hits += 1;
            }
            (expected, found) => panic!("{label}: expected {expected:?}, found {found:?}"),
        }
    }

    fn report(&self, label: &str) {
        println!(
            "{label}: hits={} misses={} ambiguous={} max_relative_distance_error={:.3e} max_barycentric_error={:.3e}",
            self.hits, self.misses, self.ambiguous, self.distance_error, self.barycentric_error
        );
    }
}

fn compare(
    context: &RaytracingContext<'_>,
    scene: &TopLevelAccelerationStructure,
    meshes: &[oracle::Mesh],
    placements: &[oracle::Placement],
    queries: &[oracle::Query],
    label: &str,
) -> Comparison {
    let found = trace(context, scene, queries);
    assert_eq!(found.len(), queries.len());
    let mut comparison = Comparison::default();
    for (number, (query, found)) in queries.iter().zip(found).enumerate() {
        comparison.check(
            &format!("{label} ray {number} {query:?}"),
            oracle::solve(meshes, placements, query),
            found,
        );
    }
    comparison.report(label);
    comparison
}

fn triangle(opaque: bool) -> oracle::Mesh {
    oracle::Mesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        triangles: vec![[0, 1, 2]],
        opaque,
    }
}

/// Square from -1 to 1 in the plane z = 0, split along its rising diagonal.
fn square() -> oracle::Mesh {
    oracle::Mesh {
        positions: vec![
            [-1.0, -1.0, 0.0],
            [1.0, -1.0, 0.0],
            [1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0],
        ],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        opaque: true,
    }
}

fn placed(mesh: usize, rows: [[f32; 4]; 3], mask: u8) -> oracle::Placement {
    oracle::Placement {
        mesh,
        rows,
        mask,
        force_opaque: false,
    }
}

fn translation(x: f32, y: f32, z: f32) -> [[f32; 4]; 3] {
    [[1.0, 0.0, 0.0, x], [0.0, 1.0, 0.0, y], [0.0, 0.0, 1.0, z]]
}

fn down(x: f32, y: f32, z: f32) -> oracle::Query {
    oracle::Query {
        origin: [x, y, z],
        direction: [0.0, 0.0, -1.0],
        t_min: 0.0,
        t_max: f32::INFINITY,
        mask: 0xff,
        opaque_only: false,
    }
}

#[test]
fn capability_probe_matches_the_device() {
    let gpu = gpu();
    let reported = gpu.device().supportsRaytracing();
    println!(
        "device={:?} supports_raytracing={} MTL_DEBUG_LAYER={:?} MTL_SHADER_VALIDATION={:?}",
        gpu.device_name(),
        gpu.supports_raytracing(),
        std::env::var("MTL_DEBUG_LAYER").ok(),
        std::env::var("MTL_SHADER_VALIDATION").ok(),
    );
    assert_eq!(gpu.supports_raytracing(), reported);
    match RaytracingContext::new(&gpu) {
        Ok(context) => {
            assert!(reported);
            let requested = std::env::var("MTL_SHADER_VALIDATION").as_deref() == Ok("1");
            assert_eq!(context.shader_validation_verified(), requested);
            println!(
                "trace pipeline shader validation verified={}",
                context.shader_validation_verified()
            );
        }
        Err(RaytracingError::UnsupportedHardware { device }) => {
            assert!(!reported);
            assert_eq!(device, gpu.device_name());
            println!("ray tracing unsupported: no GPU intersection case counts as passed");
        }
        Err(error) => panic!("IMPLEMENTATION FAILURE: {error}"),
    }
}

/// A four-instance scene whose expected results are worked by hand and must also
/// agree with the reference, over several buffer layouts.
#[test]
fn authored_instances_match_hand_values_and_the_reference() {
    let gpu = gpu();
    let context = context(&gpu);
    let meshes = [triangle(true), square()];
    let placements = [
        placed(0, IDENTITY_TRANSFORM, 0x01),
        // world = (3 - y, x, z): a quarter turn and a shift.
        placed(
            0,
            [
                [0.0, -1.0, 0.0, 3.0],
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            0x02,
        ),
        // The square, doubled in x and y, five units behind the first triangle.
        placed(
            1,
            [
                [2.0, 0.0, 0.0, 0.0],
                [0.0, 2.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, -5.0],
            ],
            0x04,
        ),
        // world = (x + y/2 - 4, y, z + 1): a shear, which is not a rigid motion.
        placed(
            0,
            [
                [1.0, 0.5, 0.0, -4.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 1.0],
            ],
            0x08,
        ),
    ];

    // (instance, primitive, distance, u, v), or None for a miss.
    type Expected = Option<(u32, u32, f32, f32, f32)>;
    let near: Expected = Some((0, 0, 1.0, 0.2, 0.3));
    // Object point (0.1, 0.15) lies above the diagonal, in the second triangle.
    let far: Expected = Some((2, 1, 6.0, 0.55, 0.025));
    let stacked = down(0.2, 0.3, 1.0);
    let limits = |t_min, t_max| oracle::Query {
        t_min,
        t_max,
        ..stacked
    };
    let masked = |mask| oracle::Query { mask, ..stacked };
    let cases: Vec<(oracle::Query, Expected)> = vec![
        (down(0.25, 0.5, 2.0), Some((0, 0, 2.0, 0.25, 0.5))),
        (down(2.75, 0.25, 4.0), Some((1, 0, 4.0, 0.25, 0.25))),
        (down(-3.375, 0.5, 3.0), Some((3, 0, 2.0, 0.375, 0.5))),
        // The distance is the ray parameter, so a longer direction shortens it.
        (
            oracle::Query {
                direction: [0.0, 0.0, -4.0],
                ..down(0.25, 0.5, 2.0)
            },
            Some((0, 0, 0.5, 0.25, 0.5)),
        ),
        (
            oracle::Query {
                direction: [0.125, 0.25, -1.0],
                ..down(0.0, 0.0, 2.0)
            },
            Some((0, 0, 2.0, 0.25, 0.5)),
        ),
        (stacked, near),
        // Interval limits one part in a thousand either side of each surface.
        (limits(0.999, f32::INFINITY), near),
        (limits(1.001, f32::INFINITY), far),
        (limits(0.0, 1.001), near),
        (limits(0.0, 0.999), None),
        (limits(5.994, f32::INFINITY), far),
        (limits(6.006, f32::INFINITY), None),
        (limits(0.0, 6.006), near),
        (limits(1.5, 6.006), far),
        (limits(1.5, 5.994), None),
        // Instance masks filter the nearer surface.
        (masked(0x04), far),
        (masked(0x05), near),
        (masked(0x02), None),
        (masked(0x00), None),
        (down(5.0, 5.0, 2.0), None),
        (
            oracle::Query {
                direction: [0.0, 0.0, 1.0],
                ..down(0.25, 0.5, 2.0)
            },
            None,
        ),
    ];
    let queries: Vec<_> = cases.iter().map(|(query, _)| *query).collect();
    let instances: Vec<_> = placements.iter().map(instance_of).collect();

    for layout in [
        TIGHT,
        Layout {
            stride: 16,
            wide_indices: true,
            compact: false,
        },
        Layout {
            stride: 32,
            wide_indices: false,
            compact: true,
        },
    ] {
        let scene = build_scene(&context, &meshes, &instances, layout);
        assert_eq!(scene.instance_count(), placements.len());
        let found = trace(&context, &scene, &queries);
        for (number, ((_, expected), found)) in cases.iter().zip(&found).enumerate() {
            match (expected, found) {
                (None, None) => {}
                (Some((instance, primitive, distance, u, v)), Some(found)) => {
                    assert_eq!(
                        (found.instance_id, found.primitive_id),
                        (*instance, *primitive),
                        "{layout:?} case {number}"
                    );
                    for (actual, wanted) in [
                        (found.distance, *distance),
                        (found.barycentric[0], *u),
                        (found.barycentric[1], *v),
                    ] {
                        assert!(
                            (actual - wanted).abs() <= 1.0e-4,
                            "{layout:?} case {number}: {found:?}"
                        );
                    }
                }
                _ => panic!("{layout:?} case {number}: expected {expected:?}, found {found:?}"),
            }
        }
        let comparison = compare(
            &context,
            &scene,
            &meshes,
            &placements,
            &queries,
            &format!("authored {layout:?}"),
        );
        assert_eq!(comparison.ambiguous, 0, "every authored ray is decidable");
    }
}

/// Repeatable pseudo-random numbers (xorshift64*), so failures reproduce.
struct Sequence(u64);

impl Sequence {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn between(&mut self, low: f32, high: f32) -> f32 {
        let unit = (self.next() >> 40) as f32 / (1_u64 << 24) as f32;
        low + unit * (high - low)
    }

    fn point(&mut self, extent: f32) -> [f32; 3] {
        [(); 3].map(|()| self.between(-extent, extent))
    }
}

fn octahedron() -> oracle::Mesh {
    oracle::Mesh {
        positions: vec![
            [1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
        ],
        triangles: vec![
            [0, 2, 4],
            [2, 1, 4],
            [1, 3, 4],
            [3, 0, 4],
            [2, 0, 5],
            [1, 2, 5],
            [3, 1, 5],
            [0, 3, 5],
        ],
        opaque: true,
    }
}

fn soup(sequence: &mut Sequence, triangles: u32) -> oracle::Mesh {
    let mut positions = Vec::new();
    for _ in 0..triangles {
        let centre = sequence.point(1.0);
        for _ in 0..3 {
            let offset = sequence.point(0.6);
            positions.push([0, 1, 2].map(|axis| centre[axis] + offset[axis]));
        }
    }
    oracle::Mesh {
        positions,
        triangles: (0..triangles)
            .map(|t| [3 * t, 3 * t + 1, 3 * t + 2])
            .collect(),
        opaque: true,
    }
}

/// Rotation about z then x, with per-axis scale (possibly mirrored), a shear and
/// a translation.
fn random_transform(sequence: &mut Sequence, number: usize) -> [[f32; 4]; 3] {
    let (sin_z, cos_z) = sequence.between(0.0, std::f32::consts::TAU).sin_cos();
    let (sin_x, cos_x) = sequence.between(0.0, std::f32::consts::TAU).sin_cos();
    let rotation = [
        [cos_z, -sin_z, 0.0],
        [cos_x * sin_z, cos_x * cos_z, -sin_x],
        [sin_x * sin_z, sin_x * cos_z, cos_x],
    ];
    let mut scale = [(); 3].map(|()| sequence.between(0.4, 1.8));
    if number % 4 == 3 {
        scale[0] = -scale[0];
    }
    let shear = sequence.between(-0.5, 0.5);
    let offset = sequence.point(4.0);
    [0, 1, 2].map(|row| {
        let [x, y, z] = [0, 1, 2].map(|column| rotation[row][column] * scale[column]);
        [x, y + shear * x, z, offset[row]]
    })
}

#[test]
fn random_batches_match_the_reference() {
    let gpu = gpu();
    let context = context(&gpu);
    let mut sequence = Sequence(0x5845_4e4f_5241_0001);
    let meshes = [octahedron(), square(), soup(&mut sequence, 96)];
    let placements: Vec<_> = (0..24)
        .map(|number| {
            let masks = [0x01, 0x02, 0x04, 0xff, 0x03, 0x00];
            placed(
                number % meshes.len(),
                random_transform(&mut sequence, number),
                masks[number % masks.len()],
            )
        })
        .collect();
    let queries: Vec<_> = (0..8192)
        .map(|number| {
            let origin = sequence.point(12.0);
            let target = sequence.point(5.0);
            let speed = sequence.between(0.25, 4.0);
            let direction = [0, 1, 2].map(|axis| (target[axis] - origin[axis]) * speed / 10.0);
            let (t_min, t_max) = if number % 3 == 0 {
                let start = sequence.between(0.0, 12.0 / speed);
                (start, start + sequence.between(0.0, 20.0 / speed))
            } else {
                (0.0, f32::INFINITY)
            };
            let masks = [0xff, 0x01, 0x02, 0x04, 0x03];
            oracle::Query {
                origin,
                direction,
                t_min,
                t_max,
                mask: masks[number % masks.len()],
                opaque_only: false,
            }
        })
        .collect();
    let instances: Vec<_> = placements.iter().map(instance_of).collect();
    let scene = build_scene(
        &context,
        &meshes,
        &instances,
        Layout {
            stride: 16,
            wide_indices: true,
            compact: false,
        },
    );

    let comparison = compare(&context, &scene, &meshes, &placements, &queries, "random");
    // The batch must exercise both outcomes, and decide nearly every ray.
    assert!(comparison.hits >= 1000, "{comparison:?}");
    assert!(comparison.misses >= 1000, "{comparison:?}");
    assert!(comparison.ambiguous <= queries.len() / 50, "{comparison:?}");
}

#[test]
fn compaction_keeps_the_intersections() {
    let gpu = gpu();
    let context = context(&gpu);
    let mut sequence = Sequence(0x5845_4e4f_5241_0002);
    let meshes = [soup(&mut sequence, 512)];
    let placements = [placed(0, IDENTITY_TRANSFORM, 0xff)];
    let queries: Vec<_> = (0..2048)
        .map(|_| {
            let origin = [
                sequence.between(-1.5, 1.5),
                sequence.between(-1.5, 1.5),
                4.0,
            ];
            down(origin[0], origin[1], origin[2])
        })
        .collect();

    let plain = build_mesh(&context, &meshes[0], TIGHT);
    let compacted = build_mesh(
        &context,
        &meshes[0],
        Layout {
            compact: true,
            ..TIGHT
        },
    );
    let report = compacted.report();
    let bytes = report.compacted_bytes.expect("compaction was requested");
    println!(
        "compaction: requested={} compacted={bytes} allocated_plain={} allocated_compacted={}",
        report.structure_bytes,
        plain.allocated_bytes(),
        compacted.allocated_bytes()
    );
    assert_eq!(plain.report().compacted_bytes, None);
    assert!(bytes > 0 && bytes <= report.structure_bytes);
    assert!(compacted.allocated_bytes() >= bytes);
    assert!(compacted.allocated_bytes() <= plain.allocated_bytes());
    assert_eq!(compacted.triangle_count(), 512);

    let instances: Vec<_> = placements.iter().map(instance_of).collect();
    for (bottom, label) in [(&plain, "uncompacted"), (&compacted, "compacted")] {
        let scene = context
            .build_top_level(&[bottom], &instances)
            .expect("top-level build");
        let comparison = compare(&context, &scene, &meshes, &placements, &queries, label);
        assert!(comparison.hits >= 500, "{comparison:?}");
    }
}

/// Facing is checked by its complements, without assuming which side Metal calls
/// the front: each ray sees exactly one of front and back culled, and reversing
/// the winding or the viewing side exchanges them.
#[test]
fn triangle_culling_and_the_instance_override() {
    let gpu = gpu();
    let context = context(&gpu);
    let forward = triangle(true);
    let mut reversed = triangle(true);
    reversed.triangles = vec![[0, 2, 1]];
    let meshes = [forward, reversed];
    let instance = |mesh: u32, x: f32, disable_triangle_culling: bool| Instance {
        transform: translation(x, 0.0, 0.0),
        structure_index: mesh,
        mask: 0xff,
        options: InstanceOptions {
            opaque: false,
            disable_triangle_culling,
        },
    };
    let instances = [
        instance(0, 0.0, false),
        instance(1, 3.0, false),
        instance(0, 6.0, true),
        instance(1, 9.0, true),
    ];
    let scene = build_scene(&context, &meshes, &instances, TIGHT);

    let from_above = |x: f32| ray_of(&down(x + 0.2, 0.5, 1.0));
    let from_below = Ray {
        origin: [0.2, 0.5, -1.0],
        direction: [0.0, 0.0, 1.0],
        ..from_above(0.0)
    };
    let rays = [
        from_above(0.0),
        from_above(3.0),
        from_above(6.0),
        from_above(9.0),
        from_below,
    ];
    let run = |cull| {
        context
            .trace(
                &scene,
                &rays,
                TraceOptions {
                    cull,
                    opaque_only: false,
                },
            )
            .expect("trace")
    };
    let none = run(CullFaces::None);
    let back = run(CullFaces::Back);
    let front = run(CullFaces::Front);
    println!("culling none={none:?}\nculling back={back:?}\nculling front={front:?}");

    assert!(none.iter().all(Option::is_some));
    // Vertex order carries through to the barycentric weights.
    let weights = |hit: Option<RayHit>| hit.expect("hit").barycentric;
    for (number, expected) in [(0, [0.2, 0.5]), (1, [0.5, 0.2])] {
        let found = weights(none[number]);
        assert!(
            (found[0] - expected[0]).abs() <= 1.0e-4 && (found[1] - expected[1]).abs() <= 1.0e-4,
            "ray {number}: {found:?}"
        );
    }
    for number in [0, 1, 4] {
        assert_ne!(
            back[number].is_some(),
            front[number].is_some(),
            "ray {number} must be culled by exactly one setting"
        );
        for kept in [back[number], front[number]].into_iter().flatten() {
            assert_eq!(Some(kept), none[number]);
        }
    }
    assert_ne!(back[0].is_some(), back[1].is_some(), "reversed winding");
    assert_ne!(
        back[0].is_some(),
        back[4].is_some(),
        "opposite viewing side"
    );
    for number in [2, 3] {
        assert_eq!(back[number], none[number], "override under back culling");
        assert_eq!(front[number], none[number], "override under front culling");
    }
}

#[test]
fn opacity_filter_honours_geometry_and_instance_flags() {
    let gpu = gpu();
    let context = context(&gpu);
    let meshes = [triangle(false), triangle(true)];
    let placements = [
        placed(0, IDENTITY_TRANSFORM, 0xff),
        oracle::Placement {
            force_opaque: true,
            ..placed(0, translation(3.0, 0.0, 0.0), 0xff)
        },
        placed(1, translation(6.0, 0.0, 0.0), 0xff),
        // A non-opaque surface in front of an opaque one.
        placed(0, translation(9.0, 0.0, 0.0), 0xff),
        placed(1, translation(9.0, 0.0, -1.0), 0xff),
    ];
    let instances: Vec<_> = placements.iter().map(instance_of).collect();
    let scene = build_scene(&context, &meshes, &instances, TIGHT);
    for opaque_only in [false, true] {
        let queries: Vec<_> = [0.0, 3.0, 6.0, 9.0]
            .iter()
            .map(|&x| oracle::Query {
                opaque_only,
                ..down(x + 0.2, 0.5, 1.0)
            })
            .collect();
        let found: Vec<_> = trace(&context, &scene, &queries)
            .iter()
            .map(|hit| hit.map(|hit| hit.instance_id))
            .collect();
        let expected = if opaque_only {
            [None, Some(1), Some(2), Some(4)]
        } else {
            [Some(0), Some(1), Some(2), Some(3)]
        };
        assert_eq!(found, expected, "opaque_only={opaque_only}");
        let comparison = compare(
            &context,
            &scene,
            &meshes,
            &placements,
            &queries,
            &format!("opaque_only={opaque_only}"),
        );
        assert_eq!(comparison.ambiguous, 0);
    }
}

/// A flat grid of unit cells in the plane z = 0, two triangles each.
fn grid(columns: u32, rows: u32) -> oracle::Mesh {
    let mut positions = Vec::new();
    for row in 0..=rows {
        for column in 0..=columns {
            positions.push([column as f32, row as f32, 0.0]);
        }
    }
    let mut triangles = Vec::new();
    for row in 0..rows {
        for column in 0..columns {
            let corner = row * (columns + 1) + column;
            let above = corner + columns + 1;
            triangles.push([corner, corner + 1, above + 1]);
            triangles.push([corner, above + 1, above]);
        }
    }
    oracle::Mesh {
        positions,
        triangles,
        opaque: true,
    }
}

#[test]
fn declared_limits_build_and_trace() {
    let gpu = gpu();
    let context = context(&gpu);
    let mut sequence = Sequence(0x5845_4e4f_5241_0003);

    // Largest triangle list.
    let meshes = [grid(256, 128)];
    assert_eq!(meshes[0].triangles.len(), MAX_TRIANGLES);
    let placements = [placed(0, IDENTITY_TRANSFORM, 0xff)];
    let instances: Vec<_> = placements.iter().map(instance_of).collect();
    let scene = build_scene(
        &context,
        &meshes,
        &instances,
        Layout {
            stride: 12,
            wide_indices: true,
            compact: true,
        },
    );
    let queries: Vec<_> = (0..128)
        .map(|_| {
            down(
                sequence.between(0.0, 256.0),
                sequence.between(0.0, 128.0),
                3.0,
            )
        })
        .collect();
    let comparison = compare(
        &context,
        &scene,
        &meshes,
        &placements,
        &queries,
        "triangles",
    );
    assert!(comparison.hits >= 120, "{comparison:?}");

    // Largest instance list and ray batch.
    let meshes = [triangle(true)];
    let placements: Vec<_> = (0..MAX_INSTANCES)
        .map(|number| {
            let column = (number % 32) as f32;
            let row = (number / 32) as f32;
            placed(0, translation(2.0 * column, 2.0 * row, 0.0), 0xff)
        })
        .collect();
    let instances: Vec<_> = placements.iter().map(instance_of).collect();
    let scene = build_scene(&context, &meshes, &instances, TIGHT);
    let queries: Vec<_> = (0..MAX_RAYS)
        .map(|number| {
            let cell = number % MAX_INSTANCES;
            let x = 2.0 * (cell % 32) as f32 + 0.25;
            let y = 2.0 * (cell / 32) as f32 + 0.25;
            down(x, y, 2.0)
        })
        .collect();
    let found = trace(&context, &scene, &queries);
    assert_eq!(found.len(), MAX_RAYS);
    for (number, hit) in found.iter().enumerate() {
        let hit = hit.expect("every ray is aimed at its cell");
        assert_eq!(hit.instance_id as usize, number % MAX_INSTANCES);
        assert_eq!(hit.primitive_id, 0);
        assert!((hit.distance - 2.0).abs() <= 1.0e-4, "{hit:?}");
        assert!(
            hit.barycentric
                .iter()
                .all(|weight| (weight - 0.25).abs() <= 1.0e-4),
            "{hit:?}"
        );
    }
    // Exhaustive reference over a sample of the same batch.
    let sample: Vec<_> = queries.iter().step_by(61).copied().collect();
    let comparison = compare(&context, &scene, &meshes, &placements, &sample, "instances");
    assert_eq!(comparison.hits, sample.len());
}

#[test]
fn refused_requests_leave_the_context_usable() {
    let gpu = gpu();
    let context = context(&gpu);
    let mesh = triangle(true);
    let vertices: Vec<u8> = mesh
        .positions
        .iter()
        .flatten()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let broken = TriangleGeometry {
        vertices: &vertices,
        vertex_count: 3,
        vertex_stride: 12,
        indices: TriangleIndices::U16(&[0, 1, 3]),
        opaque: true,
    };
    assert!(matches!(
        context.build_bottom_level(&broken, BuildOptions::default()),
        Err(RaytracingError::InvalidGeometry(_))
    ));
    let bottom = build_mesh(&context, &mesh, TIGHT);
    let dangling = Instance {
        transform: IDENTITY_TRANSFORM,
        structure_index: 1,
        mask: 0xff,
        options: InstanceOptions::default(),
    };
    assert!(matches!(
        context.build_top_level(&[&bottom], &[dangling]),
        Err(RaytracingError::InvalidInstance(_))
    ));
    assert!(matches!(
        context.build_top_level(&[&bottom], &[]),
        Err(RaytracingError::InvalidInstance(_))
    ));
    let scene = context
        .build_top_level(
            &[&bottom],
            &[Instance {
                structure_index: 0,
                ..dangling
            }],
        )
        .expect("valid scene");
    drop(bottom);
    let ray = ray_of(&down(0.25, 0.25, 1.0));
    assert!(matches!(
        context.trace(
            &scene,
            &[Ray {
                origin: [f32::NAN; 3],
                ..ray
            }],
            TraceOptions::default()
        ),
        Err(RaytracingError::InvalidRay(_))
    ));
    let found = context
        .trace(&scene, &[ray], TraceOptions::default())
        .expect("trace after refusals");
    assert!(found[0].is_some());
}

#[test]
fn persistent_backend_scene_updates_and_shadow_batches() {
    use shared::Backend;
    use xenora_metal::raytracing::PersistentRaytracingBackend;
    use xenora_ref::raytracing as shared;

    let gpu = gpu();
    let mut metal = PersistentRaytracingBackend::new(&gpu).expect("persistent native context");
    let mut software = shared::SoftwareBackend::default();
    assert!(metal.supported());
    // Verify the native context retains its command resources itself.
    drop(gpu);

    let meshes = [triangle(false), triangle(true)];
    let mut placements = [
        placed(0, translation(0.0, 0.0, 1.0), 1),
        placed(1, IDENTITY_TRANSFORM, 3),
    ];
    let mut native_handles = Vec::new();
    let mut software_handles = Vec::new();
    for mesh in &meshes {
        let vertices: Vec<_> = mesh
            .positions
            .iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let indices: Vec<_> = mesh.triangles.iter().flatten().copied().collect();
        let geometry = shared::TriangleGeometry {
            vertices: &vertices,
            vertex_count: mesh.positions.len(),
            vertex_stride: 12,
            indices: shared::TriangleIndices::U32(&indices),
            opaque: mesh.opaque,
        };
        native_handles.push(metal.create_blas(&geometry).expect("native BLAS"));
        software_handles.push(software.create_blas(&geometry).expect("software BLAS"));
    }
    let instances_of = |placements: &[oracle::Placement]| {
        placements
            .iter()
            .map(|placement| shared::Instance {
                transform: placement.rows,
                structure_index: placement.mesh as u32,
                mask: placement.mask,
                options: shared::InstanceOptions {
                    opaque: placement.force_opaque,
                    disable_triangle_culling: placement.mesh == 1,
                },
            })
            .collect::<Vec<_>>()
    };
    let native_scene = metal
        .create_tlas(&native_handles, &instances_of(&placements))
        .expect("native TLAS");
    let software_scene = software
        .create_tlas(&software_handles, &instances_of(&placements))
        .expect("software TLAS");
    assert_eq!(
        metal.destroy(native_handles[0]),
        Err(shared::RaytracingError::Lifetime)
    );
    assert_eq!(
        software.destroy(software_handles[0]),
        Err(shared::RaytracingError::Lifetime)
    );
    let compare = |metal: &PersistentRaytracingBackend,
                   software: &shared::SoftwareBackend,
                   placements: &[oracle::Placement]| {
        for opaque_only in [false, true] {
            let queries: Vec<_> = (0..128)
                .map(|index| oracle::Query {
                    opaque_only,
                    mask: [1, 2, 4, 0][index % 4],
                    t_max: if index % 3 == 0 { 1.25 } else { 4.0 },
                    ..down(0.2 + (index / 4) as f32 * 0.01, 0.2, 2.0)
                })
                .collect();
            let rays: Vec<_> = queries
                .iter()
                .map(|ray| shared::Ray {
                    origin: ray.origin,
                    direction: ray.direction,
                    t_min: ray.t_min,
                    t_max: ray.t_max,
                    mask: ray.mask,
                })
                .collect();
            for cull in [
                shared::CullFaces::None,
                shared::CullFaces::Back,
                shared::CullFaces::Front,
            ] {
                let options = shared::TraceOptions { cull, opaque_only };
                let actual = metal
                    .trace(native_scene, &rays, options)
                    .expect("native trace");
                let reference = software
                    .trace(software_scene, &rays, options)
                    .expect("software trace");
                assert_eq!(actual.len(), rays.len());
                assert_eq!(reference.len(), rays.len());
                for (index, (native, cpu)) in actual.into_iter().zip(reference).enumerate() {
                    let convert = |hit: shared::RayHit| RayHit {
                        distance: hit.distance,
                        instance_id: hit.instance_id,
                        primitive_id: hit.primitive_id,
                        barycentric: hit.barycentric,
                    };
                    if cull == shared::CullFaces::None {
                        let expected = oracle::solve(&meshes, placements, &queries[index]);
                        assert!(!expected.ambiguous);
                        Comparison::default().check(
                            "persistent native shadow ray",
                            expected,
                            native.map(convert),
                        );
                        Comparison::default().check(
                            "persistent software shadow ray",
                            expected,
                            cpu.map(convert),
                        );
                    }
                    let expected = oracle::Answer {
                        closest: cpu.map(|hit| oracle::Intersection {
                            distance: f64::from(hit.distance),
                            instance: hit.instance_id,
                            primitive: hit.primitive_id,
                            u: f64::from(hit.barycentric[0]),
                            v: f64::from(hit.barycentric[1]),
                        }),
                        ambiguous: false,
                    };
                    Comparison::default().check(
                        "native/software parity",
                        expected,
                        native.map(convert),
                    );
                }
            }
        }
    };
    compare(&metal, &software, &placements);

    let mut invalid = instances_of(&placements);
    invalid[0].structure_index = 2;
    assert!(matches!(
        metal.update_tlas(native_scene, &native_handles, &invalid),
        Err(shared::RaytracingError::InvalidInstance(_))
    ));
    assert!(matches!(
        software.update_tlas(software_scene, &software_handles, &invalid),
        Err(shared::RaytracingError::InvalidInstance(_))
    ));
    compare(&metal, &software, &placements);

    placements[0].rows = translation(2.0, 0.0, 1.0);
    placements[1].rows = translation(0.0, 0.0, 0.5);
    // Move the second triangle without rebuilding its BLAS.
    metal
        .update_tlas(native_scene, &native_handles, &instances_of(&placements))
        .expect("native update");
    software
        .update_tlas(
            software_scene,
            &software_handles,
            &instances_of(&placements),
        )
        .expect("software update");
    compare(&metal, &software, &placements);

    // Drop the first structure from the replacement scene and verify that its
    // handle is released while the second structure remains protected.
    let mut remaining = instances_of(&placements[1..]);
    remaining[0].structure_index = 0;
    metal
        .update_tlas(native_scene, &native_handles[1..], &remaining)
        .expect("native dependency update");
    software
        .update_tlas(software_scene, &software_handles[1..], &remaining)
        .expect("software dependency update");
    for (backend, scene, handles) in [
        (
            &mut metal as &mut dyn shared::Backend,
            native_scene,
            &native_handles,
        ),
        (
            &mut software as &mut dyn shared::Backend,
            software_scene,
            &software_handles,
        ),
    ] {
        backend
            .destroy(handles[0])
            .expect("unreferenced BLAS destroy");
        assert_eq!(
            backend.destroy(handles[1]),
            Err(shared::RaytracingError::Lifetime)
        );
        backend.destroy(scene).expect("TLAS destroy");
        backend.destroy(handles[1]).expect("remaining BLAS destroy");
        assert_eq!(
            backend.destroy(scene),
            Err(shared::RaytracingError::InvalidHandle)
        );
    }
}

#[test]
fn persistent_backend_live_limits_and_recovery() {
    use shared::Backend;
    use xenora_metal::raytracing::PersistentRaytracingBackend;
    use xenora_ref::raytracing as shared;

    let gpu = gpu();
    let mut metal = PersistentRaytracingBackend::new(&gpu).expect("persistent context");
    let small_vertices: Vec<_> = triangle(true)
        .positions
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let small = shared::TriangleGeometry {
        vertices: &small_vertices,
        vertex_count: 3,
        vertex_stride: 12,
        indices: shared::TriangleIndices::U16(&[0, 1, 2]),
        opaque: true,
    };
    let mut bottom: Vec<_> = (0..shared::MAX_BOTTOM_LEVEL_STRUCTURES)
        .map(|_| metal.create_blas(&small).expect("BLAS count admission"))
        .collect();
    assert!(matches!(
        metal.create_blas(&small),
        Err(shared::RaytracingError::ResourceLimit(_))
    ));
    let instance = shared::Instance {
        transform: IDENTITY_TRANSFORM,
        structure_index: 0,
        mask: 0xff,
        options: shared::InstanceOptions::default(),
    };
    let mut top: Vec<_> = (0..shared::MAX_TOP_LEVEL_STRUCTURES)
        .map(|_| {
            metal
                .create_tlas(&bottom[..1], &[instance])
                .expect("TLAS count admission")
        })
        .collect();
    assert!(matches!(
        metal.create_tlas(&bottom[..1], &[instance]),
        Err(shared::RaytracingError::ResourceLimit(_))
    ));
    let removed = top.pop().unwrap();
    metal.destroy(removed).expect("release TLAS slot");
    let replacement = metal
        .create_tlas(&bottom[..1], &[instance])
        .expect("reuse TLAS slot");
    assert_ne!(replacement, removed);
    top.push(replacement);
    let removed = bottom.pop().unwrap();
    metal.destroy(removed).expect("release BLAS slot");
    let replacement = metal.create_blas(&small).expect("reuse BLAS slot");
    assert_ne!(replacement, removed);
    bottom.push(replacement);
    for handle in top.into_iter().chain(bottom) {
        metal.destroy(handle).expect("release count test resource");
    }

    // Query the actual structure size on this device using the existing
    // standalone host API. Rebuild this same geometry into the persistent
    // table until either its byte budget or handle count is exhausted.
    let mesh = grid(256, 128);
    let vertices: Vec<_> = mesh
        .positions
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let indices: Vec<_> = mesh.triangles.iter().flatten().copied().collect();
    let geometry = shared::TriangleGeometry {
        vertices: &vertices,
        vertex_count: mesh.positions.len(),
        vertex_stride: 12,
        indices: shared::TriangleIndices::U32(&indices),
        opaque: true,
    };
    let probe = context(&gpu)
        .build_bottom_level(
            &TriangleGeometry {
                vertices: &vertices,
                vertex_count: mesh.positions.len(),
                vertex_stride: 12,
                indices: TriangleIndices::U32(&indices),
                opaque: true,
            },
            BuildOptions::default(),
        )
        .expect("native size probe");
    let single_bytes = probe.allocated_bytes();
    let required = single_bytes.max(probe.report().structure_bytes);
    drop(probe);
    assert!(single_bytes > 0 && required <= shared::MAX_STRUCTURE_BYTES);
    let admitted = (1 + (shared::MAX_STRUCTURE_BYTES - required) / single_bytes)
        .min(shared::MAX_BOTTOM_LEVEL_STRUCTURES);
    assert!(admitted > 0);
    let mut handles: Vec<_> = (0..admitted)
        .map(|_| metal.create_blas(&geometry).expect("budget admission"))
        .collect();
    assert!(matches!(
        metal.create_blas(&geometry),
        Err(shared::RaytracingError::ResourceLimit(_))
    ));
    println!(
        "persistent BLAS budget: native bytes per structure={single_bytes}, admitted={admitted}, byte limit={}",
        shared::MAX_STRUCTURE_BYTES
    );
    let removed = handles.pop().unwrap();
    metal
        .destroy(removed)
        .expect("return native allocation to budget");
    let replacement = metal.create_blas(&geometry).expect("reclaim budget");
    assert_ne!(replacement, removed);
    handles.push(replacement);
    for handle in handles {
        metal.destroy(handle).expect("release budget test resource");
    }
}

#[test]
fn persistent_backend_mirrored_instance_culling() {
    use xenora_metal::raytracing::PersistentRaytracingBackend;
    use xenora_ref::raytracing as shared;

    let gpu = gpu();
    let mut metal = PersistentRaytracingBackend::new(&gpu).expect("persistent context");
    let mut software = shared::SoftwareBackend::default();
    let vertices: Vec<_> = triangle(true)
        .positions
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let geometry = shared::TriangleGeometry {
        vertices: &vertices,
        vertex_count: 3,
        vertex_stride: 12,
        indices: shared::TriangleIndices::U16(&[0, 1, 2]),
        opaque: true,
    };
    let identity = shared::Instance {
        transform: IDENTITY_TRANSFORM,
        structure_index: 0,
        mask: 0xff,
        options: shared::InstanceOptions::default(),
    };
    let reflected = shared::Instance {
        transform: [
            [-1.0, 0.0, 0.0, 3.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
        ..identity
    };
    let ray = shared::Ray {
        origin: [0.25, 0.25, 1.0],
        direction: [0.0, 0.0, -1.0],
        t_min: 0.0,
        t_max: 2.0,
        mask: 0xff,
    };
    let rays = [
        ray,
        shared::Ray {
            origin: [2.75, 0.25, 1.0],
            ..ray
        },
    ];
    for backend in [&mut metal as &mut dyn shared::Backend, &mut software] {
        let bottom = backend.create_blas(&geometry).unwrap();
        let top = backend
            .create_tlas(&[bottom], &[identity, reflected])
            .unwrap();
        // In world space the identity triangle has normal +Z, while an
        // X reflection changes the cross product to -Z. Both rays hit the
        // triangle interiors at t=1 and weights (1/4, 1/4).
        for (cull, expected) in [
            (shared::CullFaces::None, [true, true]),
            (shared::CullFaces::Back, [true, false]),
            (shared::CullFaces::Front, [false, true]),
        ] {
            let hits = backend
                .trace(
                    top,
                    &rays,
                    shared::TraceOptions {
                        cull,
                        opaque_only: true,
                    },
                )
                .unwrap();
            assert_eq!(hits.len(), expected.len());
            for (index, (hit, wanted)) in hits.into_iter().zip(expected).enumerate() {
                assert_eq!(hit.is_some(), wanted, "ray={index} cull={cull:?}");
                if let Some(hit) = hit {
                    assert_eq!((hit.instance_id, hit.primitive_id), (index as u32, 0));
                    assert!((hit.distance - 1.0).abs() <= 1.0e-4);
                    assert!(
                        hit.barycentric
                            .iter()
                            .all(|value| (value - 0.25).abs() <= 1.0e-4)
                    );
                }
            }
        }
        backend.destroy(top).unwrap();
        backend.destroy(bottom).unwrap();
    }
}
