// SPDX-License-Identifier: GPL-3.0-or-later

//! An indexed draw renders a triangle list from its start index with its base
//! vertex (#2125).
//!
//! Vertices 0..3 are triangle A, with window corners (0, 0), (8, 0) and
//! (0, 6). Vertices 3..6 are triangle B, with corners (8, 6), (0, 6) and
//! (8, 0). On the 8 by 6 target:
//!
//! - pixel (x, y) is in A iff (x + 0.5) / 8 + (y + 0.5) / 6 < 1, that is iff
//!   6x + 8y < 41;
//! - it is in B iff 6x + 8y > 41.
//!
//! 6x + 8y is even, so no pixel centre lies on the shared edge, and together
//! A and B cover every pixel. The 16-bit index buffer holds
//! `[0, 1, 2, 3, 4, 5, 3, 4, 5]`. Both backends draw flat triangles in
//! opaque red over the black clear colour.

use std::sync::Arc;

use xenora_loader::graphics::{
    CommandListType, GraphicsError, ResourceDesc, ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState};

const WIDTH: usize = 8;
const HEIGHT: usize = 6;
const VERTICES: u64 = 0x9_0000;
const INDICES: u64 = 0xA_0000;
const R16_UINT: u32 = 57;
const R32_UINT: u32 = 42;
const CLEAR: [u8; 4] = [0, 0, 0, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const CORNERS: [[f32; 2]; 6] = [
    [0.0, 0.0],
    [8.0, 0.0],
    [0.0, 6.0],
    [8.0, 6.0],
    [0.0, 6.0],
    [8.0, 0.0],
];
const INDEX_LIST: [u16; 9] = [0, 1, 2, 3, 4, 5, 3, 4, 5];

/// A named case: index count, start index, base vertex and written pixels.
type Case = (&'static str, (u32, u32, i32), Vec<(usize, usize)>);

fn pixels(covered: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize)> {
    (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
        .filter(|&(x, y)| covered(x, y))
        .collect()
}

fn in_a(x: usize, y: usize) -> bool {
    6 * x + 8 * y < 41
}

fn in_b(x: usize, y: usize) -> bool {
    6 * x + 8 * y > 41
}

fn buffer(bytes: usize) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: bytes as u64,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    }
}

/// Execute one indexed draw and return the written pixels, or the error.
fn run(
    state: &ServicesState,
    (count, start, base): (u32, u32, i32),
    instances: u32,
) -> Result<Vec<(usize, usize)>, GraphicsError> {
    run_with(
        state,
        (count, start, base),
        instances,
        R16_UINT,
        &CORNERS,
        false,
    )
}

fn run_with(
    state: &ServicesState,
    (count, start, base): (u32, u32, i32),
    instances: u32,
    index_format: u32,
    corners: &[[f32; 2]; 6],
    alias_target: bool,
) -> Result<Vec<(usize, usize)>, GraphicsError> {
    let vertices: Vec<u8> = corners
        .iter()
        .flat_map(|&[x, y]| {
            [
                x / WIDTH as f32 * 2.0 - 1.0,
                1.0 - y / HEIGHT as f32 * 2.0,
                0.5,
                1.0,
            ]
        })
        .flat_map(f32::to_le_bytes)
        .collect();
    let indices: Vec<u8> = if index_format == R16_UINT {
        INDEX_LIST.into_iter().flat_map(u16::to_le_bytes).collect()
    } else {
        INDEX_LIST
            .into_iter()
            .map(u32::from)
            .flat_map(u32::to_le_bytes)
            .collect()
    };
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTICES, 0x1000, MemoryPermissions::READ_ONLY, &vertices)
        .unwrap();
    memory
        .map_region_with_data(INDICES, 0x1000, MemoryPermissions::READ_ONLY, &indices)
        .unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    let direct = CommandListType::Direct;
    let queue = graphics.create_command_queue(device, direct).unwrap();
    let allocator = graphics.create_command_allocator(device, direct).unwrap();
    let list = graphics
        .create_command_list(device, allocator, direct)
        .unwrap();
    let vb = graphics
        .create_committed_resource(
            device,
            buffer(vertices.len()),
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .unwrap();
    let ib = graphics
        .create_committed_resource(
            device,
            buffer(indices.len()),
            ResourceStates::INDEX_BUFFER,
            Some(INDICES),
        )
        .unwrap();
    let (target, expected) = if alias_target {
        let owned = graphics
            .create_committed_resource(
                device,
                buffer(vertices.len()),
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        graphics
            .cmd_copy_buffer_region(list, owned, 0, vb, 0, vertices.len() as u64)
            .unwrap();
        // The deliberately aliased binding would overwrite the vertex buffer.
        graphics.cmd_set_vertex_buffer(list, owned, 0, 16).unwrap();
        (owned, vertices)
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
        graphics.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        (target, graphics.resource_bytes(target).unwrap().to_vec())
    };
    graphics.cmd_set_viewport(list, WIDTH, HEIGHT).unwrap();
    graphics
        .cmd_set_render_targets(list, Some(target), CLEAR)
        .unwrap();
    graphics
        .cmd_set_index_buffer(list, ib, 0, index_format)
        .unwrap();
    graphics
        .cmd_draw_indexed_instanced(list, count, instances, start, base, 0)
        .unwrap();
    graphics.close_command_list(list).unwrap();
    let result = graphics.execute_command_list(queue, list, &memory);
    if result.is_err() {
        assert_eq!(graphics.resource_bytes(target).unwrap(), expected);
    }
    let outcome = result?;
    // Fewer than three indices or zero instances draws nothing and is not counted.
    assert_eq!(
        outcome.draw_count,
        usize::from(count >= 3 && instances != 0)
    );
    assert_eq!((outcome.width, outcome.height), (WIDTH, HEIGHT));
    assert_eq!(outcome.pixels.len(), WIDTH * HEIGHT * 4);
    let texels = outcome.pixels.as_chunks::<4>().0;
    for texel in texels {
        assert!(*texel == RED || *texel == CLEAR, "unexpected {texel:?}");
    }
    Ok(texels
        .iter()
        .enumerate()
        .filter(|(_, texel)| **texel == RED)
        .map(|(index, _)| (index % WIDTH, index / WIDTH))
        .collect())
}

fn check_indexed_lists(state: &ServicesState, backend: &str) {
    assert_eq!(pixels(in_a).len() + pixels(in_b).len(), WIDTH * HEIGHT);
    let cases: Vec<Case> = vec![
        ("one triangle", (3, 0, 0), pixels(in_a)),
        ("two triangles", (6, 0, 0), pixels(|_, _| true)),
        ("from start index six", (3, 6, 0), pixels(in_b)),
        ("partial triangle discarded", (5, 0, 0), pixels(in_a)),
        ("B twice from start index three", (6, 3, 0), pixels(in_b)),
        ("base vertex three", (3, 0, 3), pixels(in_b)),
        ("fewer than three indices", (2, 0, 0), vec![]),
        (
            "trailing indices beyond buffer are discarded",
            (5, 6, 0),
            pixels(in_b),
        ),
        ("negative base vertex", (6, 3, -3), pixels(in_a)),
    ];
    for (name, draw, expected) in cases {
        for format in [R16_UINT, R32_UINT] {
            assert_eq!(
                run_with(state, draw, 1, format, &CORNERS, false).unwrap(),
                expected,
                "{backend}, {name}, format {format}"
            );
        }
    }
    assert_eq!(run(state, (12, u32::MAX, i32::MIN), 0).unwrap(), vec![]);
    let mut corners = CORNERS;
    corners[5][0] = f32::NAN;
    assert_eq!(
        run_with(state, (6, 0, 0), 1, R16_UINT, &corners, false),
        Err(GraphicsError::InvalidDescriptor)
    );
    assert_eq!(
        run_with(state, (6, 0, 0), 1, R16_UINT, &CORNERS, true),
        Err(GraphicsError::InvalidDescriptor)
    );
}

#[test]
fn the_reference_draws_indexed_triangle_lists() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_indexed_lists(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_draws_indexed_triangle_lists() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_indexed_lists(&state, "metal");
}

#[test]
fn lists_past_the_index_buffer_and_instancing_are_refused() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    // The fourth triangle needs indices 9, 10 and 11; the buffer holds 9.
    assert_eq!(
        run(&state, (12, 0, 0), 1),
        Err(GraphicsError::IndexOutOfRange)
    );
    assert_eq!(
        run(&state, (u32::MAX, u32::MAX, 0), 1),
        Err(GraphicsError::IndexOutOfRange)
    );
    assert_eq!(
        run(&state, (3, 0, 0), 2),
        Err(GraphicsError::InvalidDescriptor)
    );
}
