// SPDX-License-Identifier: GPL-3.0-or-later

//! An explicit render-target clear runs in command order (#2071).
//!
//! `ClearRenderTargetView` with no rectangles fills the whole view with one
//! colour when it is reached in the list. The scissor rectangle and the
//! viewport do not limit it. Later draws compose over the cleared texels.
//!
//! Each case runs on a fresh 8 by 6 bound target `T1` and a second, unbound
//! 8 by 6 texture `T2`, both created zeroed. The draw is one triangle that
//! covers every pixel centre, so a draw writes its colour `D` to every pixel
//! the scissor rectangle allows. `D` is read from a draw-only run on the same
//! backend. The expected images are written out by hand from those rules.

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
const ZERO: [u8; 4] = [0, 0, 0, 0];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

/// Which of the two textures a clear names.
#[derive(Clone, Copy)]
enum Texture {
    Bound,
    Unbound,
}

/// One recorded step of a command list.
#[derive(Clone, Copy)]
enum Step {
    Clear(Texture, [u8; 4]),
    Scissor(i32, i32, i32, i32),
    Draw,
    /// Bind `T1` again with the list's clear colour.
    Retarget,
}

/// What one execution leaves behind: the reported frame, `T1` and `T2`.
#[derive(Debug, PartialEq)]
struct Images {
    frame: Vec<[u8; 4]>,
    bound: Vec<[u8; 4]>,
    unbound: Vec<[u8; 4]>,
}

struct Rig {
    memory: GuestMemory,
    device: GraphicsHandle,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    buffer: GraphicsHandle,
    bound: GraphicsHandle,
    unbound: GraphicsHandle,
}

fn texture_desc(format_rgba8: bool) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width: WIDTH as u64,
        height: HEIGHT as u32,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8,
    }
}

fn buffer_desc(bytes: u64) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: bytes,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    }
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
            buffer_desc(bytes.len() as u64),
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .unwrap();
    let bound = graphics
        .create_committed_resource(
            device,
            texture_desc(true),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let unbound = graphics
        .create_committed_resource(
            device,
            texture_desc(true),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    graphics.close_command_list(list).unwrap();
    Rig {
        memory,
        device,
        queue,
        allocator,
        list,
        buffer,
        bound,
        unbound,
    }
}

fn texels(bytes: &[u8]) -> Vec<[u8; 4]> {
    bytes.as_chunks::<4>().0.to_vec()
}

/// Record `steps` on a fresh rig after binding `T1`, execute, and return the
/// images.
fn run(state: &ServicesState, steps: &[Step]) -> Images {
    let rig = rig(state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_set_viewport(rig.list, WIDTH, HEIGHT).unwrap();
    graphics
        .cmd_set_render_targets(rig.list, Some(rig.bound), CLEAR)
        .unwrap();
    graphics
        .cmd_set_vertex_buffer(rig.list, rig.buffer, 0, 16)
        .unwrap();
    let mut draws = 0;
    for &step in steps {
        match step {
            Step::Clear(texture, color) => {
                let target = match texture {
                    Texture::Bound => rig.bound,
                    Texture::Unbound => rig.unbound,
                };
                graphics
                    .cmd_clear_render_target(rig.list, target, color)
                    .unwrap();
            }
            Step::Scissor(left, top, right, bottom) => graphics
                .cmd_set_scissor_rect(rig.list, left, top, right, bottom)
                .unwrap(),
            Step::Draw => {
                graphics.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
                draws += 1;
            }
            Step::Retarget => graphics
                .cmd_set_render_targets(rig.list, Some(rig.bound), CLEAR)
                .unwrap(),
        }
    }
    graphics.close_command_list(rig.list).unwrap();
    let outcome = graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(outcome.draw_count, draws);
    assert_eq!((outcome.width, outcome.height), (WIDTH, HEIGHT));
    Images {
        frame: texels(&outcome.pixels),
        bound: texels(graphics.resource_bytes(rig.bound).unwrap()),
        unbound: texels(graphics.resource_bytes(rig.unbound).unwrap()),
    }
}

/// An 8 by 6 image of `fill` with `color` on every pixel whose `x` is in `xs`
/// and `y` is in `ys`.
fn image(
    fill: [u8; 4],
    xs: std::ops::Range<usize>,
    ys: std::ops::Range<usize>,
    color: [u8; 4],
) -> Vec<[u8; 4]> {
    (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
        .map(|(x, y)| {
            if xs.contains(&x) && ys.contains(&y) {
                color
            } else {
                fill
            }
        })
        .collect()
}

fn solid(color: [u8; 4]) -> Vec<[u8; 4]> {
    vec![color; WIDTH * HEIGHT]
}

/// The bound target and the reported frame both show `bound`.
fn framed(bound: Vec<[u8; 4]>, unbound: Vec<[u8; 4]>) -> Images {
    Images {
        frame: bound.clone(),
        bound,
        unbound,
    }
}

fn check_clears(state: &ServicesState, backend: &str) {
    use Step::{Clear, Draw, Retarget, Scissor};
    use Texture::{Bound, Unbound};

    let baseline = run(state, &[Draw]);
    let draw = baseline.frame[0];
    assert_eq!(
        baseline.frame,
        solid(draw),
        "{backend}: the draw covers all"
    );
    for color in [CLEAR, ZERO, BLUE, GREEN] {
        assert_ne!(draw, color, "{backend}: the draw colour must stand out");
    }

    let cases: Vec<(&str, Vec<Step>, Images)> = vec![
        (
            "a clear with no draw reaches the target and the frame",
            vec![Clear(Bound, BLUE)],
            framed(solid(BLUE), solid(ZERO)),
        ),
        (
            "a draw composes over the clear",
            vec![Clear(Bound, BLUE), Scissor(2, 1, 5, 4), Draw],
            framed(image(BLUE, 2..5, 1..4, draw), solid(ZERO)),
        ),
        (
            "a clear after a draw replaces it",
            vec![Draw, Clear(Bound, BLUE)],
            framed(solid(BLUE), solid(ZERO)),
        ),
        (
            "the scissor rectangle does not limit a clear",
            vec![Scissor(2, 1, 5, 4), Clear(Bound, BLUE)],
            framed(solid(BLUE), solid(ZERO)),
        ),
        (
            "a later clear wins",
            vec![Clear(Bound, BLUE), Clear(Bound, GREEN)],
            framed(solid(GREEN), solid(ZERO)),
        ),
        (
            "a clear between draws",
            vec![
                Scissor(0, 0, 2, 6),
                Draw,
                Clear(Bound, GREEN),
                Scissor(6, 0, 8, 6),
                Draw,
            ],
            framed(image(GREEN, 6..8, 0..HEIGHT, draw), solid(ZERO)),
        ),
        (
            "a later bind clears with its own colour",
            vec![Clear(Bound, BLUE), Retarget, Scissor(2, 1, 5, 4), Draw],
            framed(image(CLEAR, 2..5, 1..4, draw), solid(ZERO)),
        ),
        (
            "an unbound texture is cleared and the bound one is not",
            vec![Clear(Unbound, GREEN), Draw],
            framed(solid(draw), solid(GREEN)),
        ),
    ];
    for (name, steps, expected) in cases {
        assert_eq!(run(state, &steps), expected, "{backend}, {name}");
    }
}

#[test]
fn the_reference_clears_render_targets_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_clears(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_clears_render_targets_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_clears(&state, "metal");
}

#[test]
fn clears_of_anything_but_an_rgba8_texture_are_refused_when_recorded() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    let other_device = graphics.create_device().unwrap();
    let foreign = graphics
        .create_committed_resource(
            other_device,
            texture_desc(true),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let other_format = graphics
        .create_committed_resource(
            rig.device,
            texture_desc(false),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let gone = graphics
        .create_committed_resource(rig.device, buffer_desc(64), ResourceStates::COMMON, None)
        .unwrap();
    graphics.destroy_resource(gone).unwrap();

    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    let mut zero_desc = texture_desc(true);
    zero_desc.width = 0;
    let zero = graphics
        .create_committed_resource(rig.device, zero_desc, ResourceStates::RENDER_TARGET, None)
        .unwrap();
    let mut array_desc = texture_desc(true);
    array_desc.depth_or_array_size = 2;
    let array = graphics
        .create_committed_resource(rig.device, array_desc, ResourceStates::RENDER_TARGET, None)
        .unwrap();
    let mut mip_desc = texture_desc(true);
    mip_desc.mip_levels = 2;
    let mip = graphics
        .create_committed_resource(rig.device, mip_desc, ResourceStates::RENDER_TARGET, None)
        .unwrap();
    for (name, target) in [
        ("buffer", rig.buffer),
        ("non-RGBA8 texture", other_format),
        ("foreign device", foreign),
        ("zero-sized texture", zero),
        ("array texture", array),
        ("mipmapped texture", mip),
    ] {
        assert!(
            matches!(
                graphics.cmd_clear_render_target(rig.list, target, BLUE),
                Err(GraphicsError::Unsupported(_))
            ),
            "{name}"
        );
    }
    assert_eq!(
        graphics.cmd_clear_render_target(rig.list, gone, BLUE),
        Err(GraphicsError::InvalidResourceHandle)
    );
    // Nothing was recorded: with one valid command so the list is not empty,
    // it executes and leaves the refused texture untouched.
    graphics.cmd_set_viewport(rig.list, WIDTH, HEIGHT).unwrap();
    graphics.close_command_list(rig.list).unwrap();
    graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(
        texels(graphics.resource_bytes(other_format).unwrap()),
        solid(ZERO)
    );
    assert_eq!(
        graphics.cmd_clear_render_target(rig.list, rig.bound, BLUE),
        Err(GraphicsError::CommandListNotRecording)
    );
}

#[test]
fn a_texture_named_by_a_recorded_clear_outlives_the_recording_list() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_clear_render_target(rig.list, rig.unbound, GREEN)
        .unwrap();
    assert_eq!(
        graphics.destroy_resource(rig.unbound),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
}

#[test]
fn a_clear_requires_render_target_state_at_execution_after_barriers() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    let target = graphics
        .create_committed_resource(rig.device, texture_desc(true), ResourceStates::COMMON, None)
        .unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_clear_render_target(rig.list, target, BLUE)
        .unwrap();
    graphics.close_command_list(rig.list).unwrap();
    assert_eq!(
        graphics.execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    assert_eq!(
        texels(graphics.resource_bytes(target).unwrap()),
        solid(ZERO)
    );

    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_resource_barrier(
            rig.list,
            target,
            ResourceStates::COMMON,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
    graphics
        .cmd_clear_render_target(rig.list, target, GREEN)
        .unwrap();
    graphics.close_command_list(rig.list).unwrap();
    graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(
        texels(graphics.resource_bytes(target).unwrap()),
        solid(GREEN)
    );
}

#[test]
fn a_clear_fills_the_whole_target_even_with_a_smaller_viewport() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_set_viewport(rig.list, 2, 3).unwrap();
    graphics
        .cmd_set_render_targets(rig.list, Some(rig.bound), CLEAR)
        .unwrap();
    graphics
        .cmd_clear_render_target(rig.list, rig.bound, BLUE)
        .unwrap();
    graphics.close_command_list(rig.list).unwrap();
    let outcome = graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!((outcome.width, outcome.height), (2, 3));
    assert_eq!(outcome.pixels, BLUE.repeat(6));
    assert_eq!(
        texels(graphics.resource_bytes(rig.bound).unwrap()),
        solid(BLUE)
    );
}
