// SPDX-License-Identifier: GPL-3.0-or-later

//! A scissor rectangle limits which pixels a draw writes (#2050).
//!
//! Each draw is one triangle that covers every pixel centre of the 8 by 6
//! target, so without a scissor rectangle every pixel takes the draw's colour.
//! D3D12 rectangles have inclusive `left`/`top` and exclusive
//! `right`/`bottom`: pixel `(x, y)` is written iff `left <= x < right` and
//! `top <= y < bottom`. The expected pixel sets below are written out by hand
//! from that rule.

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

/// A named case: the steps to record and the pixels they write.
type Case = (&'static str, Vec<Step>, Vec<(usize, usize)>);

/// One recorded step of a command list.
#[derive(Clone, Copy)]
enum Step {
    Scissor(i32, i32, i32, i32),
    Draw,
    /// Bind the target again with the same clear colour.
    Retarget,
}

struct Rig {
    memory: GuestMemory,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    buffer: GraphicsHandle,
    target: GraphicsHandle,
}

fn rig(state: &ServicesState) -> Rig {
    // A triangle with window corners (0, 0), (16, 0) and (0, 12) covers
    // every pixel centre of the 8 by 6 target.
    let bytes: Vec<u8> = [[0.0f32, 0.0], [16.0, 0.0], [0.0, 12.0]]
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
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTICES, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    let direct = CommandListType::Direct;
    let queue = graphics.create_command_queue(device, direct).unwrap();
    let allocator = graphics.create_command_allocator(device, direct).unwrap();
    let list = graphics
        .create_command_list(device, allocator, direct)
        .unwrap();
    let buffer = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: bytes.len() as u64,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .unwrap();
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
    graphics.close_command_list(list).unwrap();
    Rig {
        memory,
        queue,
        allocator,
        list,
        buffer,
        target,
    }
}

/// Reset the list, record `steps` and return the written pixels as `(x, y)`.
fn run(state: &ServicesState, rig: &Rig, steps: &[Step]) -> Vec<(usize, usize)> {
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_set_viewport(rig.list, WIDTH, HEIGHT).unwrap();
    graphics
        .cmd_set_render_targets(rig.list, Some(rig.target), CLEAR)
        .unwrap();
    graphics
        .cmd_set_vertex_buffer(rig.list, rig.buffer, 0, 16)
        .unwrap();
    let mut draws = 0;
    for &step in steps {
        match step {
            Step::Scissor(left, top, right, bottom) => graphics
                .cmd_set_scissor_rect(rig.list, left, top, right, bottom)
                .unwrap(),
            Step::Draw => {
                graphics.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
                draws += 1;
            }
            Step::Retarget => graphics
                .cmd_set_render_targets(rig.list, Some(rig.target), CLEAR)
                .unwrap(),
        }
    }
    graphics.close_command_list(rig.list).unwrap();
    let outcome = graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(outcome.draw_count, draws);
    assert_eq!((outcome.width, outcome.height), (WIDTH, HEIGHT));
    outcome
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, pixel)| **pixel != CLEAR)
        .map(|(index, _)| (index % WIDTH, index / WIDTH))
        .collect()
}

/// Every pixel with `x` in `xs` and `y` in `ys`, in raster order.
fn block(xs: std::ops::Range<usize>, ys: std::ops::Range<usize>) -> Vec<(usize, usize)> {
    ys.flat_map(|y| xs.clone().map(move |x| (x, y))).collect()
}

fn check_rectangles(state: &ServicesState, backend: &str) {
    use Step::{Draw, Retarget, Scissor};
    let rig = rig(state);
    let all = block(0..WIDTH, 0..HEIGHT);
    let cases: Vec<Case> = vec![
        ("no rectangle", vec![Draw], all.clone()),
        ("inside", vec![Scissor(2, 1, 5, 4), Draw], block(2..5, 1..4)),
        ("one pixel", vec![Scissor(7, 5, 8, 6), Draw], vec![(7, 5)]),
        ("whole target", vec![Scissor(0, 0, 8, 6), Draw], all.clone()),
        ("empty width", vec![Scissor(3, 1, 3, 5), Draw], vec![]),
        ("empty height", vec![Scissor(1, 4, 6, 4), Draw], vec![]),
        (
            "partly outside",
            vec![Scissor(-4, -4, 3, 100), Draw],
            block(0..3, 0..HEIGHT),
        ),
        ("fully outside", vec![Scissor(10, 10, 20, 20), Draw], vec![]),
        (
            "fully negative",
            vec![Scissor(-9, -9, -1, -1), Draw],
            vec![],
        ),
        (
            "replaced between draws",
            vec![Scissor(0, 0, 2, 6), Draw, Scissor(6, 0, 8, 6), Draw],
            [block(0..2, 0..HEIGHT), block(6..8, 0..HEIGHT)].concat(),
        ),
        (
            "persists across draws",
            vec![Scissor(1, 2, 4, 3), Draw, Draw],
            block(1..4, 2..3),
        ),
        (
            "persists across a render-target bind",
            vec![Scissor(5, 0, 8, 2), Retarget, Draw],
            block(5..8, 0..2),
        ),
        // The previous case's rectangle does not leak into the reset list.
        ("reset list starts without one", vec![Draw], all.clone()),
    ];
    for (name, steps, expected) in cases {
        let mut expected = expected;
        expected.sort_by_key(|&(x, y)| (y, x));
        assert_eq!(run(state, &rig, &steps), expected, "{backend}, {name}");
    }
}

#[test]
fn the_reference_writes_only_inside_the_scissor_rectangle() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_rectangles(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_writes_only_inside_the_scissor_rectangle() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_rectangles(&state, "metal");
}

#[test]
fn inverted_rectangles_are_refused_when_recorded() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    for (left, top, right, bottom) in [
        (5, 1, 2, 4),
        (2, 4, 5, 1),
        (0, 0, -1, 6),
        (i32::MAX, 0, i32::MIN, 6),
    ] {
        assert_eq!(
            graphics.cmd_set_scissor_rect(rig.list, left, top, right, bottom),
            Err(GraphicsError::InvalidScissorRect),
            "({left}, {top}, {right}, {bottom})"
        );
    }
    graphics.close_command_list(rig.list).unwrap();
    assert_eq!(
        graphics.cmd_set_scissor_rect(rig.list, 0, 0, 1, 1),
        Err(GraphicsError::CommandListNotRecording)
    );
}
