// SPDX-License-Identifier: GPL-3.0-or-later

//! The frame exports called through the import registry, as a guest calls
//! them: four arguments in registers and the rest on the guest stack.

use super::*;
use crate::cpu::{CpuState, Register};
use crate::graphics::frame::{AddressMode, BorderColor, CompareFunction, CullMode, FilterMode};
use crate::import_table::ImportName;
use crate::memory::MemoryPermissions;
use crate::services::MockClock;

const RSP: u64 = 0x7000;
const RETURN: u64 = 0x1000;
const SLOT: u64 = 0x6000;
const OUT: u64 = 0x10000;
const STRUCT: u64 = 0x11000;

const E_INVALIDARG: u64 = 0x8007_0057;
const E_ACCESSDENIED: u64 = 0x8007_0005;

struct Guest {
    registry: ImportRegistry,
    state: Arc<ServicesState>,
    memory: GuestMemory,
}

impl Guest {
    fn new() -> Self {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::super::graphics::register(&mut registry, &state);
        register(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [SLOT, RSP, OUT, STRUCT] {
            memory
                .map_region(base, 0x1000, MemoryPermissions::READ_WRITE)
                .expect("region");
        }
        Self {
            registry,
            state,
            memory,
        }
    }

    fn call(&mut self, symbol: &str, args: &[u64]) -> u64 {
        let trampoline = self
            .registry
            .bind_slot(
                MODULE,
                &ImportName::Name(symbol.to_owned()),
                SLOT,
                &mut self.memory,
            )
            .expect("registered export")
            .address();
        let mut cpu = CpuState::default();
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args.iter().copied())
        {
            cpu.set(register, value);
        }
        cpu.set(Register::Rsp, RSP);
        self.memory.write_u64(RSP, RETURN).expect("return address");
        for (index, value) in args.iter().copied().enumerate().skip(4) {
            self.memory
                .write_u64(RSP + 0x28 + (index as u64 - 4) * 8, value)
                .expect("stack argument");
        }
        self.registry
            .dispatch(trampoline, &mut cpu, &mut self.memory)
            .expect("service call");
        cpu.get(Register::Rax)
    }

    fn ok(&mut self, symbol: &str, args: &[u64]) {
        assert_eq!(self.call(symbol, args), 0, "{symbol} {args:x?}");
    }

    /// Call a creation export whose last argument is the out pointer.
    fn create(&mut self, symbol: &str, args: &[u64]) -> u64 {
        let mut all = args.to_vec();
        all.push(OUT);
        self.ok(symbol, &all);
        self.memory.read_u64(OUT).expect("handle")
    }

    fn structure(&mut self, words: &[u32]) -> u64 {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.memory.write_bytes(STRUCT, &bytes).expect("structure");
        STRUCT
    }

    fn footprint(&mut self, buffer: u64, pitch: u32, texture: u64) -> u64 {
        self.structure(&[
            buffer as u32,
            (buffer >> 32) as u32,
            0,
            0,
            pitch,
            0,
            texture as u32,
            (texture >> 32) as u32,
        ])
    }

    fn words(&self, address: u64, count: usize) -> Vec<u64> {
        (0..count)
            .map(|index| {
                self.memory
                    .read_u64(address + index as u64 * 8)
                    .expect("word")
            })
            .collect()
    }
}

#[test]
fn a_guest_frame_renders_through_the_registered_exports() {
    let mut guest = Guest::new();
    let device = guest.create("XenoraCreateDevice", &[]);
    let queue = guest.create("XenoraCreateCommandQueue", &[device, 0]);

    // Upload: matrix, tint, three vertices of a covering triangle.
    let upload = guest.create("XenoraFrameCreateBuffer", &[device, 2, 608]);
    guest.ok("XenoraFrameMap", &[upload, OUT]);
    let data = guest.memory.read_u64(OUT).expect("mapped address");
    let mut bytes = vec![0u8; 608];
    let mut put = |at: usize, values: &[f32]| {
        for (index, value) in values.iter().enumerate() {
            bytes[at + index * 4..at + index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
    };
    for row in 0..4 {
        put(row * 16 + row * 4, &[1.0]);
    }
    put(256, &[0.0, 1.0, 1.0, 1.0]);
    for (index, [x, y]) in [[-1.0, 1.0], [3.0, 1.0], [-1.0, -3.0]].iter().enumerate() {
        put(512 + index * 32, &[*x, *y, 0.25, 1.0, 1.0, 1.0, 1.0, 1.0]);
    }
    guest.memory.write_bytes(data, &bytes).expect("upload");

    let desc = guest.structure(&[128, 96, 1, 28, 1, 4]);
    let target = guest.create("XenoraFrameCreateTexture2D", &[device, desc]);
    let readback = guest.create("XenoraFrameCreateBuffer", &[device, 3, 512 * 96]);
    guest.ok("XenoraFrameMap", &[readback, OUT]);
    let pixels = guest.memory.read_u64(OUT).expect("mapped address");
    let views = guest.create("XenoraFrameCreateDescriptorHeap", &[device, 0, 2]);
    let targets = guest.create("XenoraFrameCreateDescriptorHeap", &[device, 2, 1]);
    guest.ok(
        "XenoraFrameCreateConstantBufferView",
        &[views, 0, upload, 0, 256],
    );
    guest.ok(
        "XenoraFrameCreateConstantBufferView",
        &[views, 1, upload, 256, 256],
    );
    guest.ok("XenoraFrameCreateRenderTargetView", &[targets, 0, target]);
    let desc = guest.structure(&[0, 28, 0, 0, 0, 0, 0, 0, 0, 0]);
    let pipeline = guest.create("XenoraFrameCreatePipelineState", &[device, desc]);

    let list = guest.create("XenoraFrameCreateCommandList", &[device]);
    guest.ok("XenoraFrameSetRenderTargets", &[list, targets, 0, 0, 0]);
    let color = guest.structure(&[0, 0, 0, 0x3f80_0000]);
    guest.ok(
        "XenoraFrameClearRenderTargetView",
        &[list, targets, 0, color],
    );
    let viewport = guest.structure(&[0, 0, 128f32.to_bits(), 96f32.to_bits(), 0, 0x3f80_0000]);
    guest.ok("XenoraFrameSetViewport", &[list, viewport]);
    let rect = guest.structure(&[0, 0, 128, 48]);
    guest.ok("XenoraFrameSetScissorRect", &[list, rect]);
    guest.ok("XenoraFrameSetPipelineState", &[list, pipeline]);
    guest.ok("XenoraFrameSetDescriptorHeaps", &[list, views, 0]);
    guest.ok("XenoraFrameSetGraphicsConstantBuffer", &[list, 0, 0]);
    guest.ok("XenoraFrameSetGraphicsConstantBuffer", &[list, 1, 1]);
    guest.ok(
        "XenoraFrameSetVertexBuffer",
        &[list, 0, upload, 512, 96, 32],
    );
    guest.ok("XenoraFrameDrawInstanced", &[list, 3, 1, 0, 0]);
    guest.ok("XenoraFrameResourceBarrier", &[list, target, 4, 0x800]);
    let footprint = guest.footprint(readback, 512, target);
    guest.ok("XenoraFrameCopyTextureToBuffer", &[list, footprint]);
    guest.ok("XenoraFrameCloseCommandList", &[list]);
    guest.ok("XenoraFrameExecute", &[queue, list]);

    for y in 0..96u64 {
        for x in 0..128u64 {
            let mut texel = [0; 4];
            guest
                .memory
                .read_bytes(pixels + y * 512 + x * 4, &mut texel)
                .expect("pixel");
            let expected = if y < 48 {
                [0, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            };
            assert_eq!(texel, expected, "pixel ({x}, {y})");
        }
    }
    guest.ok("XenoraFrameGetInfo", &[OUT]);
    // Backend, submissions, passes, draws, uploaded, read back, misses.
    let info = guest.words(OUT, 8);
    assert_eq!(&info[..4], &[0, 1, 1, 1]);
    // The whole upload buffer is snapshotted: vertices and both constants.
    assert_eq!(&info[4..], &[608, 512 * 96, 0, 1]);
    guest.ok("XenoraFrameGetMemoryInfo", &[OUT]);
    let memory = guest.words(OUT, 8);
    assert_eq!(&memory[..4], &[608, 512 * 96, 0, 128 * 96 * 4]);
    assert_eq!(memory[6], 3);
}

#[test]
fn bad_arguments_fail_without_creating_anything() {
    let mut guest = Guest::new();
    let device = guest.create("XenoraCreateDevice", &[]);
    let usage = |guest: &Guest| {
        guest
            .state
            .graphics
            .lock()
            .expect("graphics")
            .frame_memory_usage()
    };
    assert_eq!(
        guest.call("XenoraFrameCreateBuffer", &[device, 2, 256, 0]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("XenoraFrameCreateBuffer", &[device, 4, 256, OUT]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("XenoraFrameCreateBuffer", &[device + 99, 2, 256, OUT]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("XenoraFrameCreateTexture2D", &[device, STRUCT + 2, OUT]),
        E_INVALIDARG
    );
    let unknown_flag = guest.structure(&[4, 4, 1, 28, 8, 0]);
    assert_eq!(
        guest.call("XenoraFrameCreateTexture2D", &[device, unknown_flag, OUT]),
        E_INVALIDARG
    );
    let reserved = guest.structure(&[0, 28, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(
        guest.call("XenoraFrameCreatePipelineState", &[device, reserved, OUT]),
        E_INVALIDARG
    );
    assert_eq!(usage(&guest).resources, 0);

    let buffer = guest.create("XenoraFrameCreateBuffer", &[device, 1, 256]);
    assert_eq!(guest.call("XenoraFrameMap", &[buffer, OUT]), E_INVALIDARG);
    assert_eq!(guest.call("XenoraDestroyDevice", &[device]), E_ACCESSDENIED);
    guest.ok("XenoraFrameDestroyResource", &[buffer]);
    assert_eq!(
        guest.call("XenoraFrameDestroyResource", &[buffer]),
        E_INVALIDARG
    );
    guest.ok("XenoraDestroyDevice", &[device]);
}

/// A `D3D12_SAMPLER_DESC` with the given filter, U and V modes, border colour
/// and LOD range.
fn sampler_words(filter: u32, modes: [u32; 2], border: [f32; 4], lod: [f32; 2]) -> [u32; 13] {
    let mut words = [0u32; 13];
    words[0] = filter;
    words[1] = modes[0];
    words[2] = modes[1];
    words[3] = 3;
    words[5] = 1;
    words[6] = 1;
    for (word, channel) in words[7..11].iter_mut().zip(border) {
        *word = channel.to_bits();
    }
    words[11] = lod[0].to_bits();
    words[12] = lod[1].to_bits();
    words
}

fn parse(words: [u32; 13]) -> Result<SamplerDesc, FrameError> {
    let mut bytes = [0u8; 52];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
    sampler_desc(&bytes)
}

#[test]
fn d3d12_sampler_descriptions_map_to_filters_and_address_modes() {
    // MIN_MAG_MIP_LINEAR with wrap and mirror.
    let linear = parse(sampler_words(0x15, [1, 2], [0.5; 4], [-4.0, f32::MAX])).expect("linear");
    assert_eq!(
        (linear.min_filter, linear.mag_filter, linear.mip_filter),
        (FilterMode::Linear, FilterMode::Linear, FilterMode::Linear)
    );
    assert_eq!(
        (linear.address_u, linear.address_v, linear.min_lod),
        (AddressMode::Wrap, AddressMode::Mirror, 0.0)
    );
    // MIN_POINT_MAG_LINEAR_MIP_POINT with border and mirror once.
    let mixed = parse(sampler_words(0x04, [4, 5], [1.0; 4], [0.0, 3.0])).expect("mixed");
    assert_eq!(
        (mixed.min_filter, mixed.mag_filter, mixed.mip_filter),
        (FilterMode::Nearest, FilterMode::Linear, FilterMode::Nearest)
    );
    assert_eq!(mixed.border_color, BorderColor::OpaqueWhite);
    assert_eq!(mixed.address_v, AddressMode::MirrorOnce);
    for words in [
        // Anisotropic filter, unknown address mode, unrepresentable border.
        sampler_words(0x55, [1, 1], [0.0; 4], [0.0, 1.0]),
        sampler_words(0, [6, 1], [0.0; 4], [0.0, 1.0]),
        sampler_words(0, [4, 1], [0.5; 4], [0.0, 1.0]),
        sampler_words(0, [1, 1], [0.0; 4], [2.0, 1.0]),
        sampler_words(0, [1, 1], [0.0; 4], [0.0, f32::NAN]),
    ] {
        assert!(parse(words).is_err(), "{words:?}");
    }
}

#[test]
fn pipeline_descriptions_map_to_targets_depth_and_culling() {
    let parse = |words: [u32; 10]| {
        let mut bytes = [0u8; 40];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *chunk = word.to_le_bytes();
        }
        pipeline_desc(&bytes)
    };
    let shadow = parse([0, 0, 40, 1, 1, 2, 3, 0, 0, 0]).expect("depth only");
    assert_eq!((shadow.color_format, shadow.cull), (None, CullMode::Back));
    let stencil = parse([2, 87, 45, 1, 0, 4, 1, 1, 2, 0]).expect("stencil");
    let state = stencil.depth.expect("depth");
    assert_eq!(
        (state.compare, state.stencil, state.write),
        (CompareFunction::LessEqual, StencilMode::TestEqual, false)
    );
    assert!(stencil.front_counter_clockwise);
    for words in [
        // Depth state without a depth format.
        [0, 28, 0, 1, 0, 0, 0, 0, 0, 0],
        // Depth write without the test.
        [0, 28, 40, 0, 1, 0, 0, 0, 0, 0],
        // Stencil without a stencil plane.
        [0, 28, 40, 1, 1, 2, 0, 0, 1, 0],
        // A depth format as the colour target.
        [0, 40, 0, 0, 0, 0, 0, 0, 0, 0],
        // A textured program without a colour target.
        [1, 0, 40, 1, 1, 2, 0, 0, 0, 0],
        // Unknown comparison, cull mode, boolean and reserved values.
        [0, 28, 40, 1, 1, 9, 0, 0, 0, 0],
        [0, 28, 0, 0, 0, 0, 4, 0, 0, 0],
        [0, 28, 0, 0, 0, 0, 0, 2, 0, 0],
        [0, 28, 0, 0, 0, 0, 0, 0, 0, 1],
    ] {
        assert!(parse(words).is_err(), "{words:?}");
    }
}

#[test]
fn a_guest_waits_on_a_fence_for_asynchronous_work() {
    let mut guest = Guest::new();
    let device = guest.create("XenoraCreateDevice", &[]);
    let queue = guest.create("XenoraCreateCommandQueue", &[device, 0]);
    let fence = guest.create("XenoraCreateFence", &[device, 0]);
    let upload = guest.create("XenoraFrameCreateBuffer", &[device, 2, 256]);
    guest.ok("XenoraFrameMap", &[upload, OUT]);
    let source = guest.memory.read_u64(OUT).expect("address");
    guest
        .memory
        .write_u64(source, 0x1122_3344_5566_7788)
        .expect("write");
    let readback = guest.create("XenoraFrameCreateBuffer", &[device, 3, 256]);
    guest.ok("XenoraFrameMap", &[readback, OUT]);
    let destination = guest.memory.read_u64(OUT).expect("address");
    let list = guest.create("XenoraFrameCreateCommandList", &[device]);
    guest.ok(
        "XenoraFrameCopyBufferRegion",
        &[list, readback, 0, upload, 0, 8],
    );
    guest.ok("XenoraFrameCloseCommandList", &[list]);
    guest.ok("XenoraFrameExecuteAsync", &[queue, list, fence, 3]);
    assert_eq!(guest.memory.read_u64(destination), Ok(0), "not collected");
    guest.ok("XenoraGetFenceCompletedValue", &[fence, OUT]);
    assert_eq!(guest.memory.read_u64(OUT), Ok(3));
    assert_eq!(
        guest.memory.read_u64(destination),
        Ok(0x1122_3344_5566_7788)
    );

    guest.memory.write_u64(source, 9).expect("write");
    guest.ok("XenoraFrameExecuteAsync", &[queue, list, fence, 4]);
    // A signal on the queue follows the pending submission.
    guest.ok("XenoraQueueSignal", &[queue, fence, 5]);
    assert_eq!(guest.memory.read_u64(destination), Ok(9));
    guest.ok("XenoraFrameWaitFence", &[fence, 5, 0]);
    assert_eq!(
        guest.call("XenoraFrameWaitFence", &[fence, 6, 1]),
        0x8007_05b4
    );
    assert_eq!(
        guest.call("XenoraFrameWaitFence", &[fence, 5, 60_000]),
        E_INVALIDARG
    );
}
