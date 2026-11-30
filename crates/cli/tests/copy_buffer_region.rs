// SPDX-License-Identifier: GPL-3.0-or-later

//! Command lists copy between buffers in command order (#2056).
//!
//! The guest-backed upload buffer holds two triangles, A and B, which cover
//! different pixels of the 8 by 8 target. Copies are observed by drawing from
//! the destination buffer and comparing with drawing the same triangles
//! straight from the upload buffer.

use std::sync::Arc;

use xenora_loader::graphics::{
    CommandListType, GraphicsError, GraphicsHandle, ResourceDesc, ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState};

const SIDE: usize = 8;
const UPLOAD: u64 = 0x9_0000;
const CLEAR: [u8; 4] = [0, 0, 0, 255];
/// One triangle of three float4 positions.
const TRIANGLE: u64 = 48;

/// Window-space corners of triangle A (upper left) and B (lower right).
const A: [[f32; 2]; 3] = [[0.0, 0.0], [6.0, 0.0], [0.0, 6.0]];
const B: [[f32; 2]; 3] = [[8.0, 2.0], [8.0, 8.0], [2.0, 8.0]];

#[derive(Clone, Copy)]
enum Step {
    /// Copy `bytes` from `src` at `src_offset` to `dst` at `dst_offset`.
    Copy {
        dst: Buf,
        dst_offset: u64,
        src: Buf,
        src_offset: u64,
        bytes: u64,
    },
    /// Draw one triangle from `buffer` at `offset`.
    Draw(Buf, u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Buf {
    /// Guest-backed, holds A then B.
    Upload,
    /// Own storage, 128 zero bytes.
    Default,
    /// Own storage, 128 zero bytes.
    Other,
}

struct Rig {
    memory: GuestMemory,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    upload: GraphicsHandle,
    default: GraphicsHandle,
    other: GraphicsHandle,
    target: GraphicsHandle,
}

impl Rig {
    fn handle(&self, buf: Buf) -> GraphicsHandle {
        match buf {
            Buf::Upload => self.upload,
            Buf::Default => self.default,
            Buf::Other => self.other,
        }
    }
}

fn buffer_desc(width: u64) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    }
}

fn rig(state: &ServicesState) -> Rig {
    let bytes: Vec<u8> = A
        .iter()
        .chain(B.iter())
        .flat_map(|&[x, y]| [x / 4.0 - 1.0, 1.0 - y / 4.0, 0.5, 1.0])
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(UPLOAD, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    let direct = CommandListType::Direct;
    let queue = graphics.create_command_queue(device, direct).unwrap();
    let allocator = graphics.create_command_allocator(device, direct).unwrap();
    let list = graphics
        .create_command_list(device, allocator, direct)
        .unwrap();
    let vertex = ResourceStates::VERTEX_AND_CONSTANT_BUFFER;
    let upload = graphics
        .create_committed_resource(device, buffer_desc(2 * TRIANGLE), vertex, Some(UPLOAD))
        .unwrap();
    let default = graphics
        .create_committed_resource(device, buffer_desc(128), vertex, None)
        .unwrap();
    let other = graphics
        .create_committed_resource(device, buffer_desc(128), vertex, None)
        .unwrap();
    let target = graphics
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: SIDE as u64,
                height: SIDE as u32,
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
        upload,
        default,
        other,
        target,
    }
}

/// Reset the list, record `steps` and return the pixels each step wrote.
fn run(state: &ServicesState, rig: &Rig, steps: &[Step]) -> Vec<bool> {
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics.cmd_set_viewport(rig.list, SIDE, SIDE).unwrap();
    graphics
        .cmd_set_render_targets(rig.list, Some(rig.target), CLEAR)
        .unwrap();
    for &step in steps {
        match step {
            Step::Copy {
                dst,
                dst_offset,
                src,
                src_offset,
                bytes,
            } => graphics
                .cmd_copy_buffer_region(
                    rig.list,
                    rig.handle(dst),
                    dst_offset,
                    rig.handle(src),
                    src_offset,
                    bytes,
                )
                .unwrap(),
            Step::Draw(buf, offset) => {
                graphics
                    .cmd_set_vertex_buffer(rig.list, rig.handle(buf), offset as usize, 16)
                    .unwrap();
                graphics.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
            }
        }
    }
    graphics.close_command_list(rig.list).unwrap();
    let outcome = graphics
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!((outcome.width, outcome.height), (SIDE, SIDE));
    outcome
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| *pixel != CLEAR)
        .collect()
}

fn check_copies(state: &ServicesState, backend: &str) {
    use Buf::{Default, Other, Upload};
    use Step::Draw;
    let copy = |dst, dst_offset, src, src_offset, bytes| Step::Copy {
        dst,
        dst_offset,
        src,
        src_offset,
        bytes,
    };
    let rig = rig(state);
    let nothing = vec![false; SIDE * SIDE];
    // The oracles: A, B and both, drawn straight from the upload buffer.
    let a = run(state, &rig, &[Draw(Upload, 0)]);
    let b = run(state, &rig, &[Draw(Upload, TRIANGLE)]);
    let both = run(state, &rig, &[Draw(Upload, 0), Draw(Upload, TRIANGLE)]);
    assert!(
        a.contains(&true) && b.contains(&true),
        "{backend}: A and B draw"
    );
    assert_ne!(a, b, "{backend}: A and B cover different pixels");

    let cases: Vec<(&str, Vec<Step>, &Vec<bool>)> = vec![
        // Untouched own storage is zero: a degenerate triangle.
        ("before any copy", vec![Draw(Default, 0)], &nothing),
        (
            "B to an offset",
            vec![
                copy(Default, 16, Upload, TRIANGLE, TRIANGLE),
                Draw(Default, 16),
            ],
            &b,
        ),
        (
            "a draw before the copy sees the old bytes",
            vec![
                Draw(Other, 0),
                copy(Other, 0, Upload, 0, TRIANGLE),
                Draw(Other, 0),
            ],
            &a,
        ),
        (
            "two copies in order",
            vec![
                copy(Default, 64, Upload, 0, TRIANGLE),
                Draw(Default, 64),
                copy(Default, 64, Upload, TRIANGLE, TRIANGLE),
                Draw(Default, 64),
            ],
            &both,
        ),
        // Default still holds B at 16 from the earlier list.
        ("the copy persists", vec![Draw(Default, 16)], &b),
        (
            "own storage to own storage",
            vec![copy(Other, 32, Default, 16, TRIANGLE), Draw(Other, 32)],
            &b,
        ),
        (
            "a zero-byte copy changes nothing",
            vec![copy(Other, 32, Upload, 0, 0), Draw(Other, 32)],
            &b,
        ),
    ];
    for (name, steps, expected) in cases {
        assert_eq!(&run(state, &rig, &steps), expected, "{backend}, {name}");
    }
    // A partial copy changes only its bytes: replacing B's first vertex
    // (16 bytes) at Other + 32 with A's gives corners (0, 0), (8, 8) and
    // (2, 8), a triangle that is neither A nor B and still draws.
    let partial = run(
        state,
        &rig,
        &[copy(Other, 32, Upload, 0, 16), Draw(Other, 32)],
    );
    assert!(
        partial != a && partial != b && partial.contains(&true),
        "{backend}: the partial copy changes the triangle"
    );
}

#[test]
fn the_reference_copies_buffers_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    check_copies(&state, "reference");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn native_metal_copies_buffers_in_command_order() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    xenora::hosted_graphics::install_metal(&state).unwrap();
    check_copies(&state, "metal");
}

#[test]
fn unsupported_or_invalid_copies_are_refused_when_recorded() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    let (upload, default, other, target) = (rig.upload, rig.default, rig.other, rig.target);
    let bad = GraphicsHandle {
        id: 9999,
        generation: 1,
    };
    let unsupported = |result| matches!(result, Err(GraphicsError::Unsupported(_)));
    // Ranges: the destination and source are 128 and 96 bytes long.
    for (dst_offset, src_offset, bytes) in [
        (100, 0, 29),
        (128, 0, 1),
        (0, 48, 49),
        (0, 96, 1),
        (u64::MAX, 0, 2),
        (0, u64::MAX, 2),
        (0, 0, u64::MAX),
    ] {
        assert_eq!(
            graphics
                .cmd_copy_buffer_region(rig.list, default, dst_offset, upload, src_offset, bytes),
            Err(GraphicsError::CopyOutOfRange),
            "dst {dst_offset}, src {src_offset}, {bytes} bytes"
        );
    }
    // The last byte of each buffer is in range.
    assert_eq!(
        graphics.cmd_copy_buffer_region(rig.list, default, 127, upload, 95, 1),
        Ok(())
    );
    assert!(unsupported(
        graphics.cmd_copy_buffer_region(rig.list, upload, 0, default, 0, 16)
    ));
    assert!(unsupported(
        graphics.cmd_copy_buffer_region(rig.list, default, 0, default, 64, 16)
    ));
    assert!(unsupported(
        graphics.cmd_copy_buffer_region(rig.list, target, 0, other, 0, 16)
    ));
    assert!(unsupported(
        graphics.cmd_copy_buffer_region(rig.list, other, 0, target, 0, 16)
    ));
    assert_eq!(
        graphics.cmd_copy_buffer_region(rig.list, bad, 0, upload, 0, 16),
        Err(GraphicsError::InvalidResourceHandle)
    );
    assert_eq!(
        graphics.cmd_copy_buffer_region(rig.list, default, 0, bad, 0, 16),
        Err(GraphicsError::InvalidResourceHandle)
    );
    graphics.close_command_list(rig.list).unwrap();
    assert_eq!(
        graphics.cmd_copy_buffer_region(rig.list, default, 0, upload, 0, 16),
        Err(GraphicsError::CommandListNotRecording)
    );
}

/// A buffer named by a copy in a recording list cannot be destroyed, as for
/// every other resource a recording list references.
#[test]
fn buffers_named_by_a_recorded_copy_outlive_the_recording_list() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let rig = rig(&state);
    let mut graphics = state.graphics.lock().unwrap();
    graphics
        .reset_command_list(rig.list, rig.allocator)
        .unwrap();
    graphics
        .cmd_copy_buffer_region(rig.list, rig.default, 0, rig.other, 0, 16)
        .unwrap();
    for buffer in [rig.default, rig.other] {
        assert_eq!(
            graphics.destroy_resource(buffer),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
    }
    graphics.close_command_list(rig.list).unwrap();
}
