// SPDX-License-Identifier: GPL-3.0-or-later

//! `CopyResource` copies a whole resource in command order (#2076).
//!
//! The destination takes the source's contents as they are when the copy is
//! reached in the list. Both resources must match in type, size and format.
//! Textures here are 8 by 6 RGBA8. The draw is one triangle that covers
//! every pixel centre, and both backends draw it in opaque red. A scissor
//! rectangle limits it to a block, so a drawn texture is the bind's clear
//! colour with a red block. The expected images are written out by hand.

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
const BLUE: [u8; 4] = [0, 0, 255, 255];
const ZERO: [u8; 4] = [0, 0, 0, 0];
const DRAW: [u8; 4] = [255, 0, 0, 255];

/// One recorded step of a command list.
#[derive(Clone, Copy)]
enum Step {
    /// Bind a texture with a clear colour.
    Bind(Tex, [u8; 4]),
    Scissor(i32, i32, i32, i32),
    Draw,
    Copy(Tex, Tex),
}

/// The textures of a rig.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Tex {
    Source,
    Destination,
}

struct Rig {
    memory: GuestMemory,
    bytes: Vec<u8>,
    device: GraphicsHandle,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    upload: GraphicsHandle,
    default: GraphicsHandle,
    source: GraphicsHandle,
    destination: GraphicsHandle,
}

impl Rig {
    fn tex(&self, tex: Tex) -> GraphicsHandle {
        match tex {
            Tex::Source => self.source,
            Tex::Destination => self.destination,
        }
    }
}

fn texture_desc(width: u64, height: u32) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width,
        height,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: true,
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
    let upload = graphics
        .create_committed_resource(
            device,
            buffer_desc(bytes.len() as u64),
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTICES),
        )
        .unwrap();
    let default = graphics
        .create_committed_resource(
            device,
            buffer_desc(bytes.len() as u64),
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    let mut texture = || {
        graphics
            .create_committed_resource(
                device,
                texture_desc(WIDTH as u64, HEIGHT as u32),
                ResourceStates::RENDER_TARGET,
                None,
            )
            .unwrap()
    };
    let source = texture();
    let destination = texture();
    graphics.close_command_list(list).unwrap();
    Rig {
        memory,
        bytes,
        device,
        queue,
        allocator,
        list,
        upload,
        default,
        source,
        destination,
    }
}

fn texels(bytes: &[u8]) -> Vec<[u8; 4]> {
    bytes.as_chunks::<4>().0.to_vec()
}

/// What one execution leaves behind: the reported frame and both textures.
#[derive(Debug, PartialEq)]
struct Images {
    frame: Vec<[u8; 4]>,
    source: Vec<[u8; 4]>,
    destination: Vec<[u8; 4]>,
}

/// Record `steps` on a fresh rig, execute, and return the images.
fn run(state: &ServicesState, steps: &[Step]) -> Images {
    let rig = rig(state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_set_viewport(rig.list, WIDTH, HEIGHT).unwrap();
    graphics
        .cmd_set_vertex_buffer(rig.list, rig.upload, 0, 16)
        .unwrap();
    let mut draws = 0;
    for &step in steps {
        match step {
            Step::Bind(tex, color) => graphics
                .cmd_set_render_targets(rig.list, Some(rig.tex(tex)), color)
                .unwrap(),
            Step::Scissor(left, top, right, bottom) => graphics
                .cmd_set_scissor_rect(rig.list, left, top, right, bottom)
                .unwrap(),
            Step::Draw => {
                graphics.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
                draws += 1;
            }
            Step::Copy(dst, src) => {
                let dst = rig.tex(dst);
                let src = rig.tex(src);
                for (resource, after) in [
                    (dst, ResourceStates::COPY_DEST),
                    (src, ResourceStates::COPY_SOURCE),
                ] {
                    graphics
                        .cmd_resource_barrier(
                            rig.list,
                            resource,
                            ResourceStates::RENDER_TARGET,
                            after,
                        )
                        .unwrap();
                }
                graphics.cmd_copy_resource(rig.list, dst, src).unwrap();
                for (resource, before) in [
                    (dst, ResourceStates::COPY_DEST),
                    (src, ResourceStates::COPY_SOURCE),
                ] {
                    graphics
                        .cmd_resource_barrier(
                            rig.list,
                            resource,
                            before,
                            ResourceStates::RENDER_TARGET,
                        )
                        .unwrap();
                }
            }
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
        source: texels(graphics.resource_bytes(rig.source).unwrap()),
        destination: texels(graphics.resource_bytes(rig.destination).unwrap()),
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

fn check_texture_copies(state: &ServicesState, backend: &str) {
    use Step::{Bind, Copy, Draw, Scissor};
    use Tex::{Destination as D, Source as S};

    // The source drawn: the clear colour with a red block at x 2..5, y 1..4.
    let drawn = image(CLEAR, 2..5, 1..4, DRAW);
    let draw_source = [Bind(S, CLEAR), Scissor(2, 1, 5, 4), Draw];

    let cases: Vec<(&str, Vec<Step>, Images)> = vec![
        (
            "a copy takes the drawn source",
            [&draw_source[..], &[Copy(D, S)]].concat(),
            Images {
                frame: drawn.clone(),
                source: drawn.clone(),
                destination: drawn.clone(),
            },
        ),
        (
            "a copy before the draw takes the source as it was",
            [&[Copy(D, S)], &draw_source[..]].concat(),
            Images {
                frame: drawn.clone(),
                source: drawn.clone(),
                destination: solid(ZERO),
            },
        ),
        (
            // The frame before the copy is blue with one red pixel, so a
            // stale frame cannot pass for the copied one.
            "a copy into the bound target replaces the reported frame",
            [
                &draw_source[..],
                &[Bind(D, BLUE), Scissor(0, 0, 1, 1), Draw, Copy(D, S)],
            ]
            .concat(),
            Images {
                frame: drawn.clone(),
                source: drawn.clone(),
                destination: drawn.clone(),
            },
        ),
        (
            "a draw composes over a copy into the bound target",
            [
                &draw_source[..],
                &[Bind(D, BLUE), Copy(D, S), Scissor(6, 0, 8, 6), Draw],
            ]
            .concat(),
            {
                let mut both = drawn.clone();
                for y in 0..HEIGHT {
                    for x in 6..8 {
                        both[y * WIDTH + x] = DRAW;
                    }
                }
                Images {
                    frame: both.clone(),
                    source: drawn.clone(),
                    destination: both,
                }
            },
        ),
    ];
    for (name, steps, expected) in cases {
        assert_eq!(run(state, &steps), expected, "{backend}, {name}");
    }
}

#[test]
fn the_reference_copies_whole_textures_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_texture_copies(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_copies_whole_textures_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_texture_copies(&state, "metal");
}

#[test]
fn a_whole_buffer_copy_reads_a_guest_backed_source() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    assert!(
        graphics
            .resource_bytes(rig.default)
            .unwrap()
            .iter()
            .all(|&b| b == 0)
    );
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_resource_barrier(
            rig.list,
            rig.default,
            ResourceStates::COMMON,
            ResourceStates::COPY_DEST,
        )
        .unwrap();
    graphics
        .cmd_resource_barrier(
            rig.list,
            rig.upload,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            ResourceStates(
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0 | ResourceStates::COPY_SOURCE.0,
            ),
        )
        .unwrap();
    graphics
        .cmd_copy_resource(rig.list, rig.default, rig.upload)
        .unwrap();
    graphics.close_command_list(rig.list).unwrap();
    graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(
        graphics.resource_bytes(rig.default).unwrap(),
        &rig.bytes[..]
    );
}

#[test]
fn mismatched_or_unwritable_copies_are_refused_when_recorded() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    let device = rig.device;
    let narrow = graphics
        .create_committed_resource(
            device,
            texture_desc(WIDTH as u64 - 1, HEIGHT as u32),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let short = graphics
        .create_committed_resource(
            device,
            texture_desc(WIDTH as u64, HEIGHT as u32 - 1),
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let other_format = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                format_rgba8: false,
                ..texture_desc(WIDTH as u64, HEIGHT as u32)
            },
            ResourceStates::RENDER_TARGET,
            None,
        )
        .unwrap();
    let longer = graphics
        .create_committed_resource(
            device,
            buffer_desc(rig.bytes.len() as u64 + 4),
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    let gone = graphics
        .create_committed_resource(device, buffer_desc(16), ResourceStates::COMMON, None)
        .unwrap();
    graphics.destroy_resource(gone).unwrap();

    let foreign_device = graphics.create_device().unwrap();
    let foreign = graphics
        .create_committed_resource(
            foreign_device,
            buffer_desc(rig.bytes.len() as u64),
            ResourceStates::COPY_SOURCE,
            None,
        )
        .unwrap();
    let unsupported_shapes = [
        ResourceDesc {
            width: 0,
            ..texture_desc(WIDTH as u64, HEIGHT as u32)
        },
        ResourceDesc {
            depth_or_array_size: 2,
            ..texture_desc(WIDTH as u64, HEIGHT as u32)
        },
        ResourceDesc {
            mip_levels: 2,
            ..texture_desc(WIDTH as u64, HEIGHT as u32)
        },
        ResourceDesc {
            format_rgba8: false,
            ..texture_desc(WIDTH as u64, HEIGHT as u32)
        },
        ResourceDesc {
            dimension: ResourceDimension::Texture3D,
            ..texture_desc(WIDTH as u64, HEIGHT as u32)
        },
        buffer_desc(0),
    ];
    let unsupported_pairs: Vec<_> = unsupported_shapes
        .into_iter()
        .map(|desc| {
            let dst = graphics
                .create_committed_resource(device, desc.clone(), ResourceStates::COPY_DEST, None)
                .unwrap();
            let src = graphics
                .create_committed_resource(device, desc, ResourceStates::COPY_SOURCE, None)
                .unwrap();
            (dst, src)
        })
        .collect();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    for (name, dst, src) in [
        ("texture into buffer", rig.default, rig.source),
        ("buffer into texture", rig.destination, rig.default),
        ("narrower texture", narrow, rig.source),
        ("shorter texture", rig.destination, short),
        ("other format", other_format, rig.source),
        ("longer buffer", longer, rig.default),
    ] {
        assert_eq!(
            graphics.cmd_copy_resource(rig.list, dst, src),
            Err(GraphicsError::CopyResourceMismatch),
            "{name}"
        );
    }
    for (name, dst, src) in [
        ("same texture", rig.source, rig.source),
        ("guest-backed destination", rig.upload, rig.default),
        ("foreign source", rig.default, foreign),
        ("foreign destination", foreign, rig.default),
    ] {
        assert!(
            matches!(
                graphics.cmd_copy_resource(rig.list, dst, src),
                Err(GraphicsError::Unsupported(_))
            ),
            "{name}"
        );
    }
    for (dst, src) in unsupported_pairs {
        assert!(matches!(
            graphics.cmd_copy_resource(rig.list, dst, src),
            Err(GraphicsError::Unsupported(_))
        ));
    }
    for (dst, src) in [(gone, rig.default), (rig.default, gone)] {
        assert_eq!(
            graphics.cmd_copy_resource(rig.list, dst, src),
            Err(GraphicsError::InvalidResourceHandle)
        );
    }
    // Nothing was recorded: with one valid command so the list is not empty,
    // it executes and leaves every destination untouched.
    graphics.cmd_set_viewport(rig.list, WIDTH, HEIGHT).unwrap();
    graphics.close_command_list(rig.list).unwrap();
    graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    for handle in [rig.default, rig.destination, narrow, other_format, longer] {
        assert!(
            graphics
                .resource_bytes(handle)
                .unwrap()
                .iter()
                .all(|&b| b == 0)
        );
    }
    assert_eq!(
        graphics.cmd_copy_resource(rig.list, rig.default, rig.upload),
        Err(GraphicsError::CommandListNotRecording)
    );
}

#[test]
fn resources_named_by_a_recorded_copy_outlive_the_recording_list() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_copy_resource(rig.list, rig.destination, rig.source)
        .unwrap();
    for handle in [rig.destination, rig.source] {
        assert_eq!(
            graphics.destroy_resource(handle),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
    }
}

#[test]
fn whole_copy_checks_both_states_at_execution_and_preserves_dest_on_failure() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    let bytes = rig.bytes.len() as u64;
    for (src_state, dst_state) in [
        (ResourceStates::COMMON, ResourceStates::COPY_DEST),
        (ResourceStates::COPY_SOURCE, ResourceStates::COMMON),
        (
            ResourceStates(ResourceStates::COPY_SOURCE.0 | ResourceStates::RENDER_TARGET.0),
            ResourceStates::COPY_DEST,
        ),
    ] {
        let src = graphics
            .create_committed_resource(rig.device, buffer_desc(bytes), src_state, Some(VERTICES))
            .unwrap();
        let dst = graphics
            .create_committed_resource(rig.device, buffer_desc(bytes), dst_state, None)
            .unwrap();
        graphics
            .reset_command_list(rig.list, rig.allocator)
            .unwrap();
        graphics.cmd_copy_resource(rig.list, dst, src).unwrap();
        graphics.close_command_list(rig.list).unwrap();
        assert_eq!(
            graphics.execute_command_list(rig.queue, rig.list, &rig.memory),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        assert_eq!(
            graphics.resource_bytes(dst).unwrap(),
            vec![0; bytes as usize]
        );
    }
}

#[test]
fn whole_copy_faulting_guest_source_does_not_change_destination() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    let bytes = rig.bytes.len() as u64;
    let src = graphics
        .create_committed_resource(
            rig.device,
            buffer_desc(bytes),
            ResourceStates::COPY_SOURCE,
            Some(VERTICES + 0x1000),
        )
        .unwrap();
    let dst = graphics
        .create_committed_resource(
            rig.device,
            buffer_desc(bytes),
            ResourceStates::COPY_DEST,
            None,
        )
        .unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_copy_resource(rig.list, dst, src).unwrap();
    graphics.close_command_list(rig.list).unwrap();
    assert!(matches!(
        graphics.execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::Memory(_))
    ));
    assert_eq!(
        graphics.resource_bytes(dst).unwrap(),
        vec![0; bytes as usize]
    );
}
