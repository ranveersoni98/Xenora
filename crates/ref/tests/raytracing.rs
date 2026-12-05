// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_ref::raytracing::*;

fn bytes(vertices: &[[f32; 3]]) -> Vec<u8> {
    vertices
        .iter()
        .flatten()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn triangle(vertices: &[u8], opaque: bool) -> TriangleGeometry<'_> {
    TriangleGeometry {
        vertices,
        vertex_count: 3,
        vertex_stride: 12,
        indices: TriangleIndices::U16(&[0, 1, 2]),
        opaque,
    }
}

fn instance(transform: [[f32; 4]; 3], structure_index: u32, mask: u8) -> Instance {
    Instance {
        transform,
        structure_index,
        mask,
        options: InstanceOptions::default(),
    }
}

fn ray(x: f32, y: f32) -> Ray {
    Ray {
        origin: [x, y, 4.0],
        direction: [0.0, 0.0, -2.0],
        t_min: 0.0,
        t_max: 4.0,
        mask: 0xff,
    }
}

const TRIANGLE: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]];

#[test]
fn software_known_answers_and_deterministic_ties() {
    let mut backend = SoftwareBackend::default();
    let data = bytes(&TRIANGLE);
    let geometry = TriangleGeometry {
        indices: TriangleIndices::U32(&[0, 1, 2, 0, 1, 2]),
        ..triangle(&data, true)
    };
    let bottom = backend.create_blas(&geometry).unwrap();
    let top = backend
        .create_tlas(&[bottom], &[instance(IDENTITY_TRANSFORM, 0, 1); 2])
        .unwrap();
    let hit = RayHit {
        distance: 2.0,
        primitive_id: 0,
        instance_id: 0,
        barycentric: [0.25, 0.25],
    };
    let grazing = RayHit {
        barycentric: [0.5, 0.5],
        ..hit
    };
    let interval = Ray {
        t_min: 2.0,
        t_max: 2.0,
        ..ray(0.5, 0.5)
    };
    let parallel = Ray {
        direction: [1.0, 0.0, 0.0],
        ..ray(0.5, 0.5)
    };
    let behind = Ray {
        t_min: 2.1,
        ..ray(0.5, 0.5)
    };
    let masked = Ray {
        mask: 2,
        ..ray(0.5, 0.5)
    };
    assert_eq!(
        backend
            .trace(
                top,
                &[
                    ray(0.5, 0.5),
                    ray(1.0, 1.0),
                    interval,
                    parallel,
                    behind,
                    masked,
                    ray(1.1, 1.1)
                ],
                TraceOptions::default()
            )
            .unwrap(),
        vec![Some(hit), Some(grazing), Some(hit), None, None, None, None]
    );
    assert_eq!(
        backend
            .trace(
                top,
                &[ray(0.5, 0.5)],
                TraceOptions {
                    cull: CullFaces::Back,
                    opaque_only: true
                }
            )
            .unwrap(),
        vec![Some(hit)]
    );
    assert_eq!(
        backend
            .trace(
                top,
                &[ray(0.5, 0.5)],
                TraceOptions {
                    cull: CullFaces::Front,
                    opaque_only: false
                }
            )
            .unwrap(),
        vec![None]
    );
}

#[test]
fn update_releases_dependencies_and_failure_is_atomic() {
    let mut backend = SoftwareBackend::default();
    let data = bytes(&TRIANGLE);
    let first = backend.create_blas(&triangle(&data, false)).unwrap();
    let second = backend.create_blas(&triangle(&data, true)).unwrap();
    let initial = instance(IDENTITY_TRANSFORM, 0, 1);
    let top = backend.create_tlas(&[first, second], &[initial]).unwrap();
    assert_eq!(backend.destroy(first), Err(RaytracingError::Lifetime));
    assert_eq!(backend.destroy(second), Err(RaytracingError::Lifetime));
    let rays = [ray(0.5, 0.5)];
    let options = TraceOptions {
        cull: CullFaces::None,
        opaque_only: true,
    };
    assert_eq!(backend.trace(top, &rays, options).unwrap(), vec![None]);
    assert_eq!(
        backend.update_tlas(top, &[u64::MAX], &[initial]),
        Err(RaytracingError::InvalidHandle)
    );
    assert_eq!(backend.trace(top, &rays, options).unwrap(), vec![None]);
    let mut mirrored = initial;
    mirrored.transform[0] = [-1.0, 0.0, 0.0, 1.0];
    mirrored.options.opaque = true;
    backend.update_tlas(top, &[second], &[mirrored]).unwrap();
    assert!(backend.trace(top, &rays, options).unwrap()[0].is_some());
    assert_eq!(
        backend
            .trace(
                top,
                &rays,
                TraceOptions {
                    cull: CullFaces::Back,
                    opaque_only: true
                }
            )
            .unwrap(),
        vec![None]
    );
    mirrored.options.disable_triangle_culling = true;
    backend.update_tlas(top, &[second], &[mirrored]).unwrap();
    assert!(
        backend
            .trace(
                top,
                &rays,
                TraceOptions {
                    cull: CullFaces::Back,
                    opaque_only: true
                }
            )
            .unwrap()[0]
            .is_some()
    );
    backend.destroy(first).unwrap();
    assert_eq!(backend.destroy(first), Err(RaytracingError::InvalidHandle));
    assert_ne!(backend.create_blas(&triangle(&data, false)).unwrap(), first);
    backend.destroy(top).unwrap();
    backend.destroy(second).unwrap();
    assert_eq!(
        backend.trace(top, &rays, options),
        Err(RaytracingError::InvalidHandle)
    );
}

#[test]
fn validates_geometry_instance_and_ray_limits_and_recovers() {
    let mut backend = SoftwareBackend::default();
    let data = bytes(&TRIANGLE);
    let valid = triangle(&data, true);
    assert!(matches!(
        backend.create_blas(&TriangleGeometry {
            vertices: &data[..35],
            ..valid
        }),
        Err(RaytracingError::InvalidGeometry(_))
    ));
    assert!(matches!(
        backend.create_blas(&TriangleGeometry {
            indices: TriangleIndices::U32(&[0, 1, 3]),
            ..valid
        }),
        Err(RaytracingError::InvalidGeometry(_))
    ));
    let mut nan = data.clone();
    nan[..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        backend.create_blas(&TriangleGeometry {
            vertices: &nan,
            ..valid
        }),
        Err(RaytracingError::InvalidGeometry(_))
    ));
    let handles: Vec<_> = (0..MAX_BOTTOM_LEVEL_STRUCTURES)
        .map(|_| backend.create_blas(&valid).unwrap())
        .collect();
    assert!(matches!(
        backend.create_blas(&valid),
        Err(RaytracingError::ResourceLimit(_))
    ));
    let singular = instance([[0.0; 4]; 3], 0, 1);
    assert!(matches!(
        backend.create_tlas(&handles, &[singular]),
        Err(RaytracingError::InvalidInstance(_))
    ));
    let placement = instance(IDENTITY_TRANSFORM, 0, 1);
    let tops: Vec<_> = (0..MAX_TOP_LEVEL_STRUCTURES)
        .map(|_| backend.create_tlas(&handles, &[placement]).unwrap())
        .collect();
    assert!(matches!(
        backend.create_tlas(&handles, &[placement]),
        Err(RaytracingError::ResourceLimit(_))
    ));
    assert!(matches!(
        backend.trace(
            tops[0],
            &[Ray {
                direction: [0.0; 3],
                ..ray(0.0, 0.0)
            }],
            TraceOptions::default()
        ),
        Err(RaytracingError::InvalidRay(_))
    ));
    assert!(
        backend
            .trace(tops[0], &[ray(0.5, 0.5)], TraceOptions::default())
            .unwrap()[0]
            .is_some()
    );
    for handle in tops.into_iter().chain(handles) {
        backend.destroy(handle).unwrap();
    }
}

// Independent brute-force oracle: transformed vertices, ray/plane intersection
// and projected signed area ratios. No object-space inverse, triangle test or BVH.
fn oracle(
    vertices: &[[f32; 3]],
    triangles: &[[usize; 3]],
    instances: &[Instance],
    ray: Ray,
) -> Option<RayHit> {
    let mut best: Option<RayHit> = None;
    for (instance_id, placement) in instances.iter().enumerate() {
        if placement.mask & ray.mask == 0 {
            continue;
        }
        let world: Vec<[f64; 3]> = vertices
            .iter()
            .map(|point| {
                placement.transform.map(|r| {
                    (0..3)
                        .map(|i| f64::from(point[i]) * f64::from(r[i]))
                        .sum::<f64>()
                        + f64::from(r[3])
                })
            })
            .collect();
        for (primitive_id, indices) in triangles.iter().enumerate() {
            let [a, b, c] = indices.map(|i| world[i]);
            // Test scenes retain constant z within each triangle. The oracle
            // solves the horizontal plane directly, avoiding the general determinant.
            let t = (a[2] - f64::from(ray.origin[2])) / f64::from(ray.direction[2]);
            if t < f64::from(ray.t_min) || t > f64::from(ray.t_max) {
                continue;
            }
            let p: [f64; 2] =
                std::array::from_fn(|i| f64::from(ray.origin[i]) + t * f64::from(ray.direction[i]));
            let area = |a: &[f64], b: &[f64], c: &[f64]| {
                (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
            };
            let denominator = area(&a, &b, &c);
            if denominator == 0.0 {
                continue;
            }
            let u = area(&a, &p, &c) / denominator;
            let v = area(&a, &b, &p) / denominator;
            if u < 0.0 || v < 0.0 || u + v > 1.0 {
                continue;
            }
            let hit = RayHit {
                distance: t as f32,
                primitive_id: primitive_id as u32,
                instance_id: instance_id as u32,
                barycentric: [u as f32, v as f32],
            };
            if best.is_none_or(|prior| {
                (hit.distance, hit.instance_id, hit.primitive_id)
                    < (prior.distance, prior.instance_id, prior.primitive_id)
            }) {
                best = Some(hit);
            }
        }
    }
    best
}

#[test]
fn multi_level_bvh_matches_brute_force_world_space_oracle() {
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    for row in 0..4 {
        for column in 0..4 {
            let start = vertices.len();
            triangles.push([start, start + 1, start + 2]);
            vertices.extend(
                TRIANGLE.map(|p| [p[0] + column as f32 * 3.0, p[1] + row as f32 * 3.0, p[2]]),
            );
        }
    }
    let mut indices: Vec<u32> = triangles.iter().flatten().map(|&i| i as u32).collect();
    // A degenerate triangle is accepted but contributes no intersection.
    triangles.push([0, 0, 0]);
    indices.extend([0, 0, 0]);
    let data = bytes(&vertices);
    let mut backend = SoftwareBackend::default();
    let bottom = backend
        .create_blas(&TriangleGeometry {
            vertices: &data,
            vertex_count: vertices.len(),
            vertex_stride: 12,
            indices: TriangleIndices::U32(&indices),
            opaque: true,
        })
        .unwrap();
    let instances = [
        instance(IDENTITY_TRANSFORM, 0, 1),
        instance(
            [
                [1.0, 0.5, 0.0, -2.0],
                [0.0, 2.0, 0.0, 1.0],
                [0.0, 0.0, 3.0, -1.0],
            ],
            0,
            2,
        ),
        instance(
            [
                [-2.0, 0.0, 0.0, 8.0],
                [0.0, 0.5, 0.0, 0.0],
                [0.0, 0.0, 1.0, 1.0],
            ],
            0,
            4,
        ),
    ];
    let top = backend.create_tlas(&[bottom], &instances).unwrap();
    let mut rays = Vec::new();
    for y in -4..50 {
        for x in -20..40 {
            rays.push(Ray {
                mask: 1 + (x + 20) as u8 % 7,
                direction: [0.03125, -0.0625, -2.0],
                ..ray(x as f32 * 0.5 + 0.125, y as f32 * 0.5 + 0.125)
            });
        }
    }
    let actual = backend.trace(top, &rays, TraceOptions::default()).unwrap();
    assert!(actual.iter().any(Option::is_some));
    assert!(actual.iter().any(Option::is_none));
    for (index, (actual, ray)) in actual.iter().zip(rays).enumerate() {
        assert_eq!(
            *actual,
            oracle(&vertices, &triangles, &instances, ray),
            "ray {index}"
        );
    }
}

#[test]
fn cumulative_structure_budget_refuses_and_reclaims_storage() {
    let mut backend = SoftwareBackend::default();
    let data = bytes(&TRIANGLE);
    let indices = [0, 1, 2].repeat(MAX_TRIANGLES);
    let geometry = TriangleGeometry {
        indices: TriangleIndices::U16(&indices),
        ..triangle(&data, true)
    };
    let mut handles = Vec::new();
    loop {
        match backend.create_blas(&geometry) {
            Ok(handle) => handles.push(handle),
            Err(RaytracingError::ResourceLimit(detail)) => {
                assert_eq!(detail, "live acceleration structure bytes");
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(!handles.is_empty());
    assert!(handles.len() < MAX_BOTTOM_LEVEL_STRUCTURES);
    backend.destroy(handles.pop().unwrap()).unwrap();
    assert!(backend.create_blas(&geometry).is_ok());
}

#[test]
fn tilted_triangle_preserves_world_ray_parameter() {
    let mut backend = SoftwareBackend::default();
    let data = bytes(&TRIANGLE);
    let bottom = backend.create_blas(&triangle(&data, true)).unwrap();
    // Object (0.5, 0.5, 0) becomes world (1.5, 2.5, 3.5).
    let transform = [
        [2.0, 0.0, 0.0, 0.5],
        [0.0, 1.0, 0.0, 2.0],
        [1.0, 0.0, 1.0, 3.0],
    ];
    let top = backend
        .create_tlas(&[bottom], &[instance(transform, 0, 1)])
        .unwrap();
    let rays = [Ray {
        origin: [0.5, 2.0, 5.5],
        direction: [0.5, 0.25, -1.0],
        t_min: 0.0,
        t_max: f32::INFINITY,
        mask: 1,
    }];
    let expected = RayHit {
        distance: 2.0,
        primitive_id: 0,
        instance_id: 0,
        barycentric: [0.25, 0.25],
    };
    assert_eq!(
        backend.trace(top, &rays, TraceOptions::default()).unwrap(),
        vec![Some(expected)]
    );
}
