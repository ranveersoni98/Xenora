// SPDX-License-Identifier: GPL-3.0-or-later

//! A flat draw renders a triangle list from its start vertex with the view's
//! stride (#2101).
//!
//! Two triangles split the 8 by 6 target along its diagonal. In window
//! coordinates:
//!
//! - A has corners (0, 0), (8, 0) and (0, 6). Pixel (x, y), with centre
//!   (x + 0.5, y + 0.5), is inside iff (x + 0.5) / 8 + (y + 0.5) / 6 < 1,
//!   that is iff 6x + 8y < 41.
//! - B has corners (8, 6), (0, 6) and (8, 0). Pixel (x, y) is inside iff
//!   6x + 8y > 41.
//!
//! 6x + 8y is even and 41 is odd, so no pixel centre lies on the shared edge.
//! Together A and B cover every pixel, and no pixel is in both. Both backends
//! draw flat triangles in opaque red over the black clear colour.

use std::sync::Arc;

use xenora_loader::graphics::{
    CommandListType, GraphicsError, GraphicsHandle, ResourceDesc, ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState};

const WIDTH: usize = 8;
const HEIGHT: usize = 6;
const VERTICES: u64 = 0x9_0000;
const CLEAR: [u8; 4] = [0, 0, 0, 255];

const A: [[f32; 2]; 3] = [[0.0, 0.0], [8.0, 0.0], [0.0, 6.0]];
const B: [[f32; 2]; 3] = [[8.0, 6.0], [0.0, 6.0], [8.0, 0.0]];
/// A degenerate pair of extra vertices that would cover pixels if they
/// formed a triangle with anything.
const EXTRA: [[f32; 2]; 2] = [[0.0, 0.0], [16.0, 12.0]];

fn in_a(x: usize, y: usize) -> bool {
    6 * x + 8 * y < 41
}

fn in_b(x: usize, y: usize) -> bool {
    6 * x + 8 * y > 41
}

/// The pixels for which `covered` holds, in raster order.
fn pixels(covered: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize)> {
    (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
        .filter(|&(x, y)| covered(x, y))
        .collect()
}

/// Vertex bytes for window-space `corners`, each vertex a float4 clip-space
/// position followed by `padding` bytes of 0xEE.
fn vertex_bytes(corners: &[[f32; 2]], padding: usize) -> Vec<u8> {
    corners
        .iter()
        .flat_map(|&[x, y]| {
            let mut vertex: Vec<u8> = [
                x / WIDTH as f32 * 2.0 - 1.0,
                1.0 - y / HEIGHT as f32 * 2.0,
                0.5,
                1.0,
            ]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
            vertex.extend(std::iter::repeat_n(0xEE, padding));
            vertex
        })
        .collect()
}

/// A named case: the draw and the pixels it writes.
type Case = (&'static str, Draw, Vec<(usize, usize)>);

struct Draw {
    corners: Vec<[f32; 2]>,
    stride: usize,
    vertex_count: u32,
    start_vertex: u32,
    instance_count: u32,
    offset: usize,
    foreign_device: bool,
    owned_backing: bool,
    target_alias: bool,
    start_instance: u32,
}

impl Draw {
    fn new(corners: &[&[[f32; 2]]], vertex_count: u32, start_vertex: u32) -> Self {
        Self {
            corners: corners.concat(),
            stride: 16,
            vertex_count,
            start_vertex,
            instance_count: 1,
            offset: 0,
            foreign_device: false,
            owned_backing: false,
            target_alias: false,
            start_instance: 0,
        }
    }
}

/// Execute one flat draw and return the written pixels, or the error.
fn run(state: &ServicesState, draw: &Draw) -> Result<Vec<(usize, usize)>, GraphicsError> {
    let mut bytes = vec![0xEE; draw.offset];
    bytes.extend(vertex_bytes(&draw.corners, draw.stride.saturating_sub(16)));
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTICES, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    let direct = CommandListType::Direct;
    let queue = graphics.create_command_queue(device, direct).unwrap();
    let allocator = graphics.create_command_allocator(device, direct).unwrap();
    let list: GraphicsHandle = graphics
        .create_command_list(device, allocator, direct)
        .unwrap();
    let buffer_device = if draw.foreign_device {
        graphics.create_device().unwrap()
    } else {
        device
    };
    let buffer_desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: bytes.len() as u64,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let upload = graphics
        .create_committed_resource(
            buffer_device,
            buffer_desc.clone(),
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .unwrap();
    let buffer = if draw.owned_backing {
        let owned = graphics
            .create_committed_resource(
                buffer_device,
                buffer_desc,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        graphics
            .cmd_copy_buffer_region(list, owned, 0, upload, 0, bytes.len() as u64)
            .unwrap();
        owned
    } else {
        upload
    };
    let (target, original) = if draw.target_alias {
        assert!(draw.owned_backing);
        // The recorded copy precedes the draw. The buffer must still contain
        // the copied vertex bytes after the draw is refused.
        (buffer, bytes)
    } else {
        let target = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: WIDTH as u64,
                    height: HEIGHT as u32,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::RENDER_TARGET,
                None,
            )
            .unwrap();
        let original = graphics.resource_bytes(target).unwrap().to_vec();
        (target, original)
    };
    graphics.cmd_set_viewport(list, WIDTH, HEIGHT).unwrap();
    graphics
        .cmd_set_render_targets(list, Some(target), CLEAR)
        .unwrap();
    graphics
        .cmd_set_vertex_buffer(list, buffer, draw.offset, draw.stride)
        .unwrap();
    graphics
        .cmd_draw_instanced(
            list,
            draw.vertex_count,
            draw.instance_count,
            draw.start_vertex,
            draw.start_instance,
        )
        .unwrap();
    graphics.close_command_list(list).unwrap();
    let result = graphics.execute_command_list(queue, list, &memory);
    if result.is_err() {
        assert_eq!(graphics.resource_bytes(target).unwrap(), original);
    }
    let outcome = result?;
    // A draw with fewer than three vertices draws nothing and is not
    // counted, as on main.
    assert_eq!(
        outcome.draw_count,
        usize::from(draw.vertex_count >= 3 && draw.instance_count != 0)
    );
    assert_eq!(outcome.pixels.len(), WIDTH * HEIGHT * 4);
    assert_eq!((outcome.width, outcome.height), (WIDTH, HEIGHT));
    let red = [255, 0, 0, 255];
    let texels = outcome.pixels.as_chunks::<4>().0;
    for texel in texels {
        assert!(*texel == red || *texel == CLEAR, "unexpected {texel:?}");
    }
    Ok(texels
        .iter()
        .enumerate()
        .filter(|(_, texel)| **texel == red)
        .map(|(index, _)| (index % WIDTH, index / WIDTH))
        .collect())
}

fn check_triangle_lists(state: &ServicesState, backend: &str) {
    // The hand-derived sets partition the target.
    assert_eq!(pixels(in_a).len() + pixels(in_b).len(), WIDTH * HEIGHT);
    let all = pixels(|_, _| true);
    let cases: Vec<Case> = vec![
        ("one triangle", Draw::new(&[&A], 3, 0), pixels(in_a)),
        ("two triangles", Draw::new(&[&A, &B], 6, 0), all.clone()),
        ("the second only", Draw::new(&[&A, &B], 3, 3), pixels(in_b)),
        (
            "a trailing partial triangle is discarded",
            Draw::new(&[&A, &EXTRA], 5, 0),
            pixels(in_a),
        ),
        (
            "a start vertex past a partial triangle",
            Draw::new(&[&EXTRA, &B], 3, 2),
            pixels(in_b),
        ),
        (
            "two triangles with a 32-byte stride",
            Draw {
                stride: 32,
                ..Draw::new(&[&A, &B], 6, 0)
            },
            all.clone(),
        ),
        (
            "the second triangle with a 20-byte stride",
            Draw {
                stride: 20,
                ..Draw::new(&[&A, &B], 3, 3)
            },
            pixels(in_b),
        ),
        ("fewer than three vertices", Draw::new(&[&A], 2, 0), vec![]),
        (
            "three instances from instance five",
            Draw {
                instance_count: 3,
                start_instance: 5,
                ..Draw::new(&[&A, &B], 3, 3)
            },
            pixels(in_b),
        ),
        (
            "two triangles from the largest start and count",
            Draw {
                instance_count: u32::MAX,
                start_instance: u32::MAX,
                ..Draw::new(&[&A, &B], 6, 0)
            },
            all.clone(),
        ),
        (
            "no instances with nonzero start instance",
            Draw {
                instance_count: 0,
                start_instance: u32::MAX,
                ..Draw::new(&[&A, &B], 6, 0)
            },
            vec![],
        ),
        (
            "unbacked trailing vertices are discarded",
            Draw::new(&[&A], 5, 0),
            pixels(in_a),
        ),
        (
            "nonzero view offset",
            Draw {
                offset: 12,
                ..Draw::new(&[&A], 3, 0)
            },
            pixels(in_a),
        ),
        (
            "zero instances",
            Draw {
                instance_count: 0,
                ..Draw::new(&[&A], 3, u32::MAX)
            },
            vec![],
        ),
    ];
    for (name, draw, expected) in cases {
        assert_eq!(run(state, &draw).unwrap(), expected, "{backend}, {name}");
    }
}

#[test]
fn the_reference_draws_flat_triangle_lists() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_triangle_lists(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_draws_flat_triangle_lists() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_triangle_lists(&state, "metal");
    check_late_nonfinite_vertex(&state);
    check_aliased_target(&state);
}

#[test]
fn draws_past_the_vertex_buffer_are_refused() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    // Six vertices are drawn but the buffer holds three.
    assert_eq!(
        run(&state, &Draw::new(&[&A], 6, 0)),
        Err(GraphicsError::IndexOutOfRange)
    );
    // The second triangle starts past the buffer.
    assert_eq!(
        run(&state, &Draw::new(&[&A], 3, 3)),
        Err(GraphicsError::IndexOutOfRange)
    );
}

#[test]
fn invalid_stride_range_and_device_are_refused() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    for stride in [0, 12] {
        assert_eq!(
            run(
                &state,
                &Draw {
                    stride,
                    ..Draw::new(&[&A], 3, 0)
                }
            ),
            Err(GraphicsError::InvalidDescriptor)
        );
    }
    assert_eq!(
        run(&state, &Draw::new(&[&A], u32::MAX, u32::MAX)),
        Err(GraphicsError::IndexOutOfRange)
    );
    assert!(matches!(
        run(
            &state,
            &Draw {
                foreign_device: true,
                ..Draw::new(&[&A], 3, 0)
            }
        ),
        Err(GraphicsError::Unsupported(_))
    ));
}

fn check_late_nonfinite_vertex(state: &ServicesState) {
    let mut draw = Draw {
        instance_count: 4,
        start_instance: 3,
        ..Draw::new(&[&A, &B], 6, 0)
    };
    draw.corners[5][0] = f32::NAN;
    for owned_backing in [false, true] {
        draw.owned_backing = owned_backing;
        assert_eq!(run(state, &draw), Err(GraphicsError::InvalidDescriptor));
    }
}

#[test]
fn late_nonfinite_vertex_leaves_target_untouched() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_late_nonfinite_vertex(&state);
}

fn check_aliased_target(state: &ServicesState) {
    let draw = Draw {
        instance_count: 2,
        owned_backing: true,
        target_alias: true,
        ..Draw::new(&[&A, &B], 6, 0)
    };
    assert_eq!(run(state, &draw), Err(GraphicsError::InvalidDescriptor));
}

#[test]
fn aliased_vertex_buffer_and_target_are_refused() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_aliased_target(&state);
}
