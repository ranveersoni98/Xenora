// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE32+ ray tracing witness. The expected records below follow from
//! the planar top/bottom triangles and affine placements in the guest source;
//! they do not call either implementation to derive expected values.

use std::sync::Arc;

use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup, run_synthetic_startup_interpreted_scheduled,
};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/guest-raytracing.exe");
const IMAGE_BASE: u64 = 0x1_4000_0000;
const COUNT: usize = 8;
const RECORD: usize = 32;
const HEADER: usize = 16;
const HIT_BYTES: usize = 5 * COUNT * RECORD;
const REPORT_BYTES: usize = HEADER + HIT_BYTES + 2 * COUNT * 4;
const TOLERANCE: f32 = 1e-4;

#[derive(Clone, Copy)]
struct Expected {
    instance: u32,
    primitive: u32,
    t: f32,
    uv: [f32; 2],
}

const fn hit(instance: u32, primitive: u32, t: f32, u: f32, v: f32) -> Option<Expected> {
    Some(Expected {
        instance,
        primitive,
        t,
        uv: [u, v],
    })
}

const BOX_TOP: Option<Expected> = hit(1, 0, 4.0, 0.375, 0.375);
const GROUND_LEFT: Option<Expected> = hit(0, 1, 8.0, 0.34375, 0.140625);
const ROTATED_TOP: Option<Expected> = hit(2, 0, 6.0, 0.375, 0.375);
const GROUND_NEAR: Option<Expected> = hit(0, 0, 8.0, 0.046875, 0.484375);
const GROUND_RIGHT: Option<Expected> = hit(0, 0, 8.0, 0.2421875, 0.515625);
const BOX_OTHER_TRIANGLE: Option<Expected> = hit(1, 1, 4.0, 0.375, 0.375);
const BOX_UNDERSIDE: Option<Expected> = hit(1, 2, 1.875, 0.375, 0.375);
const ROTATED_UNDERSIDE: Option<Expected> = hit(2, 2, 0.875, 0.375, 0.375);

const EXPECTED: [[Option<Expected>; COUNT]; 5] = [
    [
        BOX_TOP,
        GROUND_LEFT,
        ROTATED_TOP,
        None,
        GROUND_NEAR,
        GROUND_RIGHT,
        BOX_OTHER_TRIANGLE,
        None,
    ],
    [
        GROUND_NEAR,
        BOX_TOP,
        ROTATED_TOP,
        None,
        GROUND_NEAR,
        GROUND_RIGHT,
        None,
        None,
    ],
    [
        None,
        None,
        None,
        None,
        BOX_UNDERSIDE,
        ROTATED_UNDERSIDE,
        None,
        None,
    ],
    [None, None, None, None, None, ROTATED_UNDERSIDE, None, None],
    [
        BOX_TOP,
        GROUND_LEFT,
        GROUND_RIGHT,
        None,
        GROUND_NEAR,
        GROUND_RIGHT,
        BOX_OTHER_TRIANGLE,
        None,
    ],
];

const BLACK: [u8; 4] = [0, 0, 0, 255];
const RED: [u8; 4] = [192, 0, 0, 255];
const SHADOW: [u8; 4] = [64, 0, 0, 255];
const GREEN: [u8; 4] = [0, 192, 0, 255];
const BLUE: [u8; 4] = [0, 0, 192, 255];
const PIXELS: [[[u8; 4]; COUNT]; 2] = [
    [GREEN, RED, BLUE, BLACK, SHADOW, SHADOW, GREEN, BLACK],
    [RED, GREEN, BLUE, BLACK, RED, SHADOW, BLACK, BLACK],
];

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn float(bytes: &[u8], offset: usize) -> f32 {
    f32::from_bits(word(bytes, offset))
}

fn check_report(report: &[u8; REPORT_BYTES]) {
    assert_eq!(
        [
            word(report, 0),
            word(report, 4),
            word(report, 8),
            word(report, 12)
        ],
        [0x5254_5931, 2, 1, 0]
    );
    for (batch, expected) in EXPECTED.iter().enumerate() {
        for (index, expected) in expected.iter().enumerate() {
            let begin = HEADER + (batch * COUNT + index) * RECORD;
            let record = &report[begin..begin + RECORD];
            let label = format!("batch {batch}, ray {index}");
            if let Some(expected) = expected {
                assert_eq!(word(record, 0), 1, "{label}");
                assert_eq!(word(record, 8), expected.primitive, "{label} primitive");
                assert_eq!(word(record, 12), expected.instance, "{label} instance");
                assert!(
                    (float(record, 4) - expected.t).abs() <= TOLERANCE * expected.t.abs().max(1.0),
                    "{label} distance {} vs {}",
                    float(record, 4),
                    expected.t
                );
                for (component, expected) in expected.uv.iter().enumerate() {
                    assert!(
                        (float(record, 16 + 4 * component) - expected).abs() <= TOLERANCE,
                        "{label} barycentric {component}: {} vs {expected}",
                        float(record, 16 + 4 * component)
                    );
                }
                assert_eq!(&record[24..], &[0; 8], "{label} reserved");
            } else {
                assert_eq!(record, &[0; RECORD], "{label} miss");
            }
        }
    }
    for (frame, expected) in PIXELS.iter().enumerate() {
        let offset = HEADER + HIT_BYTES + frame * COUNT * 4;
        assert_eq!(
            &report[offset..offset + COUNT * 4],
            expected.as_flattened(),
            "frame {frame}"
        );
    }
}

fn services() -> Arc<ServicesState> {
    Arc::new(ServicesState::new(Arc::new(MockClock::new(0))))
}

fn run_guest(state: Arc<ServicesState>, interpreter: bool) -> [u8; REPORT_BYTES] {
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: IMAGE_BASE,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = if interpreter {
        run_synthetic_startup_interpreted_scheduled(
            GUEST,
            layout,
            registry,
            state,
            1_000_000,
            64,
            |_| {},
        )
    } else {
        run_synthetic_startup(GUEST, layout, registry, 1_000_000)
    }
    .expect("start original ray tracing guest");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    let section = result
        .image
        .pe
        .sections
        .iter()
        .find(|section| section.name == ".rt")
        .expect("ray tracing report");
    let mut report = [0; REPORT_BYTES];
    result
        .image
        .memory
        .read_bytes(IMAGE_BASE + u64::from(section.virtual_address), &mut report)
        .expect("read report from guest memory");
    check_report(&report);
    report
}

#[test]
fn interpreter_and_dbt_match_independent_ray_tracing_records_and_pixels() {
    let interpreted = run_guest(services(), true);
    assert_eq!(interpreted, run_guest(services(), false));
}

#[cfg(all(feature = "gpu-tests", target_arch = "aarch64", target_os = "macos"))]
#[test]
fn native_metal_matches_reference_and_independent_ray_tracing_records_and_pixels() {
    use xenora_metal::{NativeCompute, raytracing::PersistentRaytracingBackend};
    let gpu = NativeCompute::new().expect("native Metal device");
    assert!(
        gpu.supports_raytracing(),
        "GPU verification requires an actual ray tracing device"
    );
    let state = services();
    {
        let mut graphics = state.graphics.lock().unwrap();
        graphics.set_require_metal_without_backend();
        graphics
            .set_raytracing_backend(PersistentRaytracingBackend::new(&gpu).unwrap())
            .unwrap();
    }
    let actual = run_guest(state, false);
    let expected = run_guest(services(), false);
    for (index, (metal, reference)) in actual[HEADER..HEADER + HIT_BYTES]
        .as_chunks::<RECORD>()
        .0
        .iter()
        .zip(expected[HEADER..HEADER + HIT_BYTES].as_chunks::<RECORD>().0)
        .enumerate()
    {
        assert_eq!(word(metal, 0), word(reference, 0), "hit {index}");
        assert_eq!(&metal[8..16], &reference[8..16], "ids {index}");
        let distance = float(reference, 4);
        assert!(
            (float(metal, 4) - distance).abs() <= TOLERANCE * distance.abs().max(1.0),
            "distance {index}"
        );
        for offset in [16, 20] {
            assert!(
                (float(metal, offset) - float(reference, offset)).abs() <= TOLERANCE,
                "barycentric {index}"
            );
        }
    }
    assert_eq!(
        &actual[HEADER + HIT_BYTES..],
        &expected[HEADER + HIT_BYTES..]
    );
}
