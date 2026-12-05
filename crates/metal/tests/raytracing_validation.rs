// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU-only checks of the ray tracing input contracts and of the reference used
//! by the native tests. Nothing here opens a Metal device or counts as GPU
//! verification.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

#[path = "support/raytracing_oracle.rs"]
mod oracle;

use xenora_metal::raytracing::{
    IDENTITY_TRANSFORM, Instance, InstanceOptions, MAX_BOTTOM_LEVEL_STRUCTURES, MAX_COORDINATE,
    MAX_INSTANCES, MAX_RAYS, MAX_TRIANGLES, MAX_VERTEX_STRIDE, MAX_VERTICES, Ray, RaytracingError,
    TriangleGeometry, TriangleIndices, validate_instances, validate_rays,
};

/// Three vertices of the right triangle used throughout, tightly packed.
fn triangle_bytes() -> Vec<u8> {
    [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]
        .iter()
        .flatten()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn geometry(vertices: &[u8]) -> TriangleGeometry<'_> {
    TriangleGeometry {
        vertices,
        vertex_count: 3,
        vertex_stride: 12,
        indices: TriangleIndices::U16(&[0, 1, 2]),
        opaque: true,
    }
}

fn refused_geometry(geometry: TriangleGeometry<'_>, expected: &str) {
    match geometry.validate() {
        Err(RaytracingError::InvalidGeometry(detail)) => {
            assert!(detail.contains(expected), "{detail:?} lacks {expected:?}");
        }
        other => panic!("expected a geometry refusal for {expected:?}, found {other:?}"),
    }
}

#[test]
fn geometry_bounds_are_checked() {
    let bytes = triangle_bytes();
    let good = geometry(&bytes);
    assert_eq!(good.validate().expect("valid triangle"), 1);

    for vertex_count in [0, MAX_VERTICES + 1] {
        refused_geometry(
            TriangleGeometry {
                vertex_count,
                ..good
            },
            "vertices",
        );
    }
    for vertex_stride in [0, 8, 14, MAX_VERTEX_STRIDE + 4] {
        refused_geometry(
            TriangleGeometry {
                vertex_stride,
                ..good
            },
            "stride",
        );
    }
    refused_geometry(geometry(&bytes[..bytes.len() - 1]), "bytes");
    refused_geometry(
        TriangleGeometry {
            vertex_stride: 16,
            ..good
        },
        "bytes",
    );
}

#[test]
fn the_last_vertex_may_end_after_its_position_and_padding_is_not_read() {
    // Stride 16 with NaN padding: two full strides and a bare last position.
    let mut bytes = Vec::new();
    for (number, chunk) in triangle_bytes().chunks(12).enumerate() {
        bytes.extend_from_slice(chunk);
        if number < 2 {
            bytes.extend_from_slice(&f32::NAN.to_le_bytes());
        }
    }
    assert_eq!(bytes.len(), 44);
    let padded = TriangleGeometry {
        vertex_stride: 16,
        ..geometry(&bytes)
    };
    assert_eq!(padded.validate().expect("padding is ignored"), 1);
}

#[test]
fn indices_are_checked_before_encoding() {
    let bytes = triangle_bytes();
    let good = geometry(&bytes);
    let with = |indices| TriangleGeometry { indices, ..good };

    refused_geometry(with(TriangleIndices::U16(&[])), "triples");
    refused_geometry(with(TriangleIndices::U16(&[0, 1, 2, 0])), "triples");
    refused_geometry(with(TriangleIndices::U16(&[0, 1, 3])), "names vertex 3");
    refused_geometry(
        with(TriangleIndices::U32(&[0, u32::MAX, 2])),
        "names vertex 4294967295",
    );
    let too_many = vec![0_u32; 3 * (MAX_TRIANGLES + 1)];
    refused_geometry(with(TriangleIndices::U32(&too_many)), "triples");
    let most = vec![0_u32; 3 * MAX_TRIANGLES];
    assert_eq!(
        with(TriangleIndices::U32(&most))
            .validate()
            .expect("largest list"),
        MAX_TRIANGLES
    );
}

#[test]
fn positions_must_be_finite_and_bounded() {
    for (component, value) in [
        (0, f32::NAN),
        (4, f32::INFINITY),
        (8, f32::NEG_INFINITY),
        (5, MAX_COORDINATE * 2.0),
    ] {
        let mut bytes = triangle_bytes();
        bytes[component * 4..component * 4 + 4].copy_from_slice(&value.to_le_bytes());
        refused_geometry(geometry(&bytes), "not finite and bounded");
    }
}

fn instance() -> Instance {
    Instance {
        transform: IDENTITY_TRANSFORM,
        structure_index: 0,
        mask: 0xff,
        options: InstanceOptions::default(),
    }
}

fn refused_instances(structures: usize, instances: &[Instance], expected: &str) {
    match validate_instances(structures, instances) {
        Err(RaytracingError::InvalidInstance(detail)) => {
            assert!(detail.contains(expected), "{detail:?} lacks {expected:?}");
        }
        other => panic!("expected an instance refusal for {expected:?}, found {other:?}"),
    }
}

#[test]
fn instance_lists_are_bounded() {
    validate_instances(1, &[instance()]).expect("identity");
    validate_instances(1, &vec![instance(); MAX_INSTANCES]).expect("capacity");
    refused_instances(1, &[], "instances");
    refused_instances(1, &vec![instance(); MAX_INSTANCES + 1], "instances");
    refused_instances(0, &[instance()], "bottom-level");
    refused_instances(
        MAX_BOTTOM_LEVEL_STRUCTURES + 1,
        &[instance()],
        "bottom-level",
    );
    let dangling = Instance {
        structure_index: 2,
        ..instance()
    };
    refused_instances(2, &[instance(), dangling], "instance 1 names structure 2");
}

#[test]
fn instance_transforms_must_be_finite_and_invertible() {
    for (row, column, value) in [(0, 0, f32::NAN), (2, 3, f32::INFINITY), (1, 3, 1.0e19)] {
        let mut broken = instance();
        broken.transform[row][column] = value;
        refused_instances(1, &[broken], "not finite and bounded");
    }
    let mut flat = instance();
    flat.transform[2] = [0.0, 0.0, 0.0, 1.0];
    refused_instances(1, &[flat], "singular");
    let mut collapsed = instance();
    collapsed.transform[1] = collapsed.transform[0];
    refused_instances(1, &[collapsed], "singular");

    // The third row is exactly the sum of the first two. Naive triple
    // products in binary64 can suffer cancellation and report a nonzero determinant.
    let singular = Instance {
        transform: [
            [3127531.0, 4495856.0, 2618440.0, 0.0],
            [3407625.0, 2471825.0, 3240190.0, 0.0],
            [6535156.0, 6967681.0, 5858630.0, 0.0],
        ],
        ..instance()
    };
    refused_instances(1, &[singular], "singular");

    let mut mirrored = instance();
    mirrored.transform[0][0] = -1.0;
    validate_instances(1, &[mirrored]).expect("a mirrored transform is invertible");
}

fn ray() -> Ray {
    Ray {
        origin: [0.0, 0.0, 1.0],
        direction: [0.0, 0.0, -1.0],
        t_min: 0.0,
        t_max: f32::INFINITY,
        mask: 0xff,
    }
}

#[test]
fn ray_batches_are_checked() {
    validate_rays(&[ray()]).expect("unbounded far limit");
    validate_rays(&[Ray {
        t_min: 2.0,
        t_max: 2.0,
        ..ray()
    }])
    .expect("empty interval is well formed");
    validate_rays(&vec![ray(); MAX_RAYS]).expect("largest batch");

    let refused = [
        Ray {
            origin: [f32::NAN, 0.0, 0.0],
            ..ray()
        },
        Ray {
            direction: [0.0, f32::INFINITY, 0.0],
            ..ray()
        },
        Ray {
            direction: [0.0; 3],
            ..ray()
        },
        Ray {
            t_min: -1.0,
            ..ray()
        },
        Ray {
            t_min: f32::NAN,
            ..ray()
        },
        Ray {
            t_min: f32::INFINITY,
            ..ray()
        },
        Ray {
            t_max: f32::NAN,
            ..ray()
        },
        Ray {
            t_min: 2.0,
            t_max: 1.0,
            ..ray()
        },
    ];
    for bad in refused {
        assert!(
            matches!(
                validate_rays(&[ray(), bad]),
                Err(RaytracingError::InvalidRay(_))
            ),
            "{bad:?}"
        );
    }
    for batch in [Vec::new(), vec![ray(); MAX_RAYS + 1]] {
        assert!(matches!(
            validate_rays(&batch),
            Err(RaytracingError::InvalidRay(_))
        ));
    }
}

fn right_triangle() -> oracle::Mesh {
    oracle::Mesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        triangles: vec![[0, 1, 2]],
        opaque: false,
    }
}

fn query(origin: [f32; 3], direction: [f32; 3]) -> oracle::Query {
    oracle::Query {
        origin,
        direction,
        t_min: 0.0,
        t_max: f32::INFINITY,
        mask: 0xff,
        opaque_only: false,
    }
}

fn expect(answer: oracle::Answer, distance: f64, u: f64, v: f64) {
    assert!(!answer.ambiguous);
    let hit = answer.closest.expect("a hit");
    assert_eq!((hit.primitive, hit.instance), (0, 0));
    assert!((hit.distance - distance).abs() < 1.0e-12, "{hit:?}");
    assert!((hit.u - u).abs() < 1.0e-12, "{hit:?}");
    assert!((hit.v - v).abs() < 1.0e-12, "{hit:?}");
}

/// Known answers worked by hand, so the reference is not its own authority.
#[test]
fn reference_known_answers() {
    let meshes = [right_triangle()];
    let at = |rows| {
        [oracle::Placement {
            mesh: 0,
            rows,
            mask: 0x0f,
            force_opaque: false,
        }]
    };
    let identity = at(IDENTITY_TRANSFORM);
    let down = query([0.25, 0.5, 2.0], [0.0, 0.0, -1.0]);
    expect(oracle::solve(&meshes, &identity, &down), 2.0, 0.25, 0.5);
    // The parameter is in units of the direction, whatever its length.
    let fast = query([0.25, 0.5, 2.0], [0.0, 0.0, -4.0]);
    expect(oracle::solve(&meshes, &identity, &fast), 0.5, 0.25, 0.5);

    // world = (5 - y, x + 1, z): vertices (5,1,0), (5,2,0), (4,1,0).
    let turned = at([
        [0.0, -1.0, 0.0, 5.0],
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 0.0],
    ]);
    let over = query([4.5, 1.25, 3.0], [0.0, 0.0, -1.0]);
    expect(oracle::solve(&meshes, &turned, &over), 3.0, 0.25, 0.5);

    let miss = |answer: oracle::Answer| {
        assert!(!answer.ambiguous && answer.closest.is_none(), "{answer:?}");
    };
    miss(oracle::solve(&meshes, &turned, &down));
    miss(oracle::solve(
        &meshes,
        &identity,
        &oracle::Query { mask: 0x10, ..down },
    ));
    miss(oracle::solve(
        &meshes,
        &identity,
        &oracle::Query { t_min: 2.5, ..down },
    ));
    miss(oracle::solve(
        &meshes,
        &identity,
        &oracle::Query { t_max: 1.5, ..down },
    ));
    miss(oracle::solve(
        &meshes,
        &identity,
        &oracle::Query {
            opaque_only: true,
            ..down
        },
    ));
}

#[test]
fn reference_marks_rounding_dependent_rays() {
    let meshes = [right_triangle()];
    let placements = [oracle::Placement {
        mesh: 0,
        rows: IDENTITY_TRANSFORM,
        mask: 0xff,
        force_opaque: false,
    }];
    let down = query([0.25, 0.5, 2.0], [0.0, 0.0, -1.0]);
    for doubtful in [
        query([0.5, 0.0, 2.0], [0.0, 0.0, -1.0]),
        oracle::Query { t_min: 2.0, ..down },
        oracle::Query { t_max: 2.0, ..down },
        query([-1.0, 0.25, 0.0], [1.0, 0.0, 0.0]),
    ] {
        assert!(
            oracle::solve(&meshes, &placements, &doubtful).ambiguous,
            "{doubtful:?}"
        );
    }
}
