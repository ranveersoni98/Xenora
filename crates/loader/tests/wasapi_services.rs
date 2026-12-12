// SPDX-License-Identifier: GPL-3.0-or-later

//! Boundary checks through the guest COM method trampolines.
use std::sync::Arc;
use xenora_loader::cpu::{CpuState, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const DATA: u64 = 0x50000;
const STACK: u64 = 0x80800;

struct Guest {
    state: Arc<ServicesState>,
    registry: ImportRegistry,
    memory: GuestMemory,
    cpu: CpuState,
}

impl Guest {
    fn new() -> Self {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(DATA, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x80000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let cpu = CpuState::new(0, STACK);
        Self {
            state,
            registry,
            memory,
            cpu,
        }
    }

    fn args(&mut self, values: &[u64]) -> Win64Args {
        for (index, register) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .enumerate()
        {
            self.cpu
                .set(register, values.get(index).copied().unwrap_or(0));
        }
        self.cpu.set(Register::Rsp, STACK);
        self.memory.write_u64(STACK, 0x1234).unwrap();
        for (index, value) in values.iter().enumerate().skip(4) {
            self.memory
                .write_u64(STACK + 40 + (index as u64 - 4) * 8, *value)
                .unwrap();
        }
        Win64Args::new(&self.cpu)
    }

    fn export(&mut self, symbol: &str, values: &[u64]) -> u32 {
        let args = self.args(values);
        let descriptor = self
            .registry
            .resolve("ole32.dll", &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&args, &mut self.cpu, &mut self.memory).unwrap() as u32
    }

    fn method(&mut self, object: u64, slot: u64, values: &[u64]) -> u32 {
        let mut arguments = vec![object];
        arguments.extend_from_slice(values);
        self.args(&arguments);
        let vtable = self.memory.read_u64(object).unwrap();
        let address = self.memory.read_u64(vtable + slot * 8).unwrap();
        self.registry
            .dispatch(address, &mut self.cpu, &mut self.memory)
            .unwrap();
        assert_eq!(self.cpu.rip, 0x1234);
        self.cpu.get(Register::Rax) as u32
    }

    fn object(&self) -> u64 {
        self.memory.read_u64(DATA).unwrap()
    }

    fn device(&mut self) -> u64 {
        // Windows GUID layout stores the first three fields little endian.
        self.memory
            .write_bytes(
                DATA + 16,
                &[
                    0x95, 3, 0xde, 0xbc, 0x2f, 0xe5, 0x7c, 0x46, 0x8e, 0x3d, 0xc4, 0x57, 0x92,
                    0x91, 0x69, 0x2e,
                ],
            )
            .unwrap();
        self.memory
            .write_bytes(
                DATA + 32,
                &[
                    0xd2, 0x64, 0x56, 0xa9, 0x14, 0x96, 0x35, 0x4f, 0xa7, 0x46, 0xde, 0x8d, 0xb6,
                    0x36, 0x17, 0xe6,
                ],
            )
            .unwrap();
        assert_eq!(self.export("CoInitializeEx", &[0, 0]), 0);
        assert_eq!(
            self.export("CoCreateInstance", &[DATA + 16, 0, 1, DATA + 32, DATA]),
            0
        );
        let enumerator = self.object();
        assert_eq!(self.method(enumerator, 4, &[0, 0, DATA]), 0);
        assert_eq!(self.method(enumerator, 2, &[]), 0);
        self.object()
    }
    fn stream(&mut self, tag: u16, bits: u16, channels: u16) -> (u64, u64) {
        let device = self.device();
        self.memory
            .write_bytes(
                DATA + 48,
                &[
                    0x4c, 0xad, 0xb9, 0x1c, 0xfa, 0xdb, 0x32, 0x4c, 0xb1, 0x78, 0xc2, 0xf5, 0x68,
                    0xa7, 3, 0xb2,
                ],
            )
            .unwrap();
        assert_eq!(self.method(device, 3, &[DATA + 48, 1, 0, DATA]), 0);
        let client = self.object();
        assert_eq!(self.method(client, 4, &[DATA]), 0x88890001);
        // QueryInterface returns the same client identity and increments the count.
        assert_eq!(self.method(client, 0, &[DATA + 48, DATA]), 0);
        assert_eq!(self.object(), client);
        assert_eq!(self.method(client, 2, &[]), 1);
        let align = channels * bits / 8;
        let mut format = Vec::new();
        format.extend(tag.to_le_bytes());
        format.extend(channels.to_le_bytes());
        format.extend(48000u32.to_le_bytes());
        format.extend((48000u32 * u32::from(align)).to_le_bytes());
        format.extend(align.to_le_bytes());
        format.extend(bits.to_le_bytes());
        format.extend(0u16.to_le_bytes());
        self.memory.write_bytes(DATA + 80, &format).unwrap();
        self.memory.write_u32(DATA + 84, 44100).unwrap();
        assert_eq!(
            self.method(client, 3, &[0, 0, 0, 0, DATA + 80, 0]),
            0x88890008
        );
        self.memory.write_bytes(DATA + 80, &format).unwrap();
        assert_eq!(self.method(client, 7, &[0, DATA + 80, DATA]), 0);
        assert_eq!(self.object(), 0);
        assert_eq!(self.method(client, 3, &[0, 0, 0, 0, DATA + 80, 0]), 0);
        assert_eq!(
            self.method(client, 3, &[0, 0, 0, 0, DATA + 80, 0]),
            0x88890002
        );
        self.memory
            .write_bytes(
                DATA + 64,
                &[
                    0xfc, 0xac, 0x94, 0xf2, 0x46, 0x31, 0x83, 0x44, 0xa7, 0xbf, 0xad, 0xdc, 0xa7,
                    0xc2, 0x60, 0xe2,
                ],
            )
            .unwrap();
        assert_eq!(self.method(client, 14, &[DATA + 64, DATA]), 0);
        let render = self.object();
        assert_eq!(self.method(device, 2, &[]), 0);

        (client, render)
    }
}

#[test]
fn pcm16_mono_packet_errors_and_explicit_silence() {
    let mut guest = Guest::new();
    let (client, render) = guest.stream(1, 16, 1);
    guest.memory.write_u64(DATA, 0x1234).unwrap();
    assert_eq!(guest.method(render, 3, &[0, DATA]), 0);
    assert_eq!(guest.object(), 0x1234);
    assert_eq!(guest.method(render, 4, &[0, 0]), 0);
    assert_eq!(guest.method(render, 4, &[0, 0]), 0x88890007);
    assert_eq!(guest.method(render, 3, &[481, DATA]), 0x88890006);
    assert_eq!(guest.method(render, 3, &[2, DATA]), 0);
    let packet = guest.object();
    guest
        .memory
        .write_bytes(packet, &[0, 0x40, 0, 0x80])
        .unwrap();
    assert_eq!(guest.method(render, 3, &[1, DATA]), 0x88890007);
    assert_eq!(guest.method(render, 4, &[3, 0]), 0x88890009);
    assert_eq!(guest.method(render, 4, &[1, 0]), 0x88890009);
    guest.cpu.gs_base = 0x1000;
    assert_eq!(guest.method(render, 4, &[2, 0]), 0x88890007);
    guest.cpu.gs_base = 0;
    assert_eq!(guest.method(render, 4, &[2, 0]), 0);
    assert_eq!(guest.method(render, 4, &[2, 0]), 0x88890007);
    assert_eq!(guest.method(render, 3, &[1, DATA]), 0);
    assert_eq!(guest.method(render, 4, &[1, 2]), 0);
    assert_eq!(guest.state.drain_wasapi_pcm(4), vec![0.0; 8]);
    assert_eq!(guest.method(client, 6, &[DATA]), 0);
    assert_eq!(guest.memory.read_u32(DATA).unwrap(), 3);
    assert_eq!(guest.method(client, 10, &[]), 0);
    assert_eq!(
        guest.state.drain_wasapi_pcm(4),
        vec![0.5, 0.5, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0]
    );
    assert_eq!(guest.method(client, 6, &[DATA]), 0);
    assert_eq!(guest.memory.read_u32(DATA).unwrap(), 0);
    assert_eq!(guest.method(client, 2, &[]), 1);
    assert_eq!(guest.method(render, 2, &[]), 0);
    assert!(!guest.state.has_started_wasapi());
}

#[test]
fn float_stereo_packet_preserves_channel_order_and_stop_reset() {
    let mut guest = Guest::new();
    let (client, render) = guest.stream(3, 32, 2);
    assert_eq!(guest.method(render, 3, &[1, DATA]), 0);
    let packet = guest.object();
    guest.memory.write_u32(packet, f32::NAN.to_bits()).unwrap();
    assert_eq!(guest.method(render, 4, &[1, 0]), 0x80070057);
    guest.memory.write_u32(packet, 0.25f32.to_bits()).unwrap();
    guest
        .memory
        .write_u32(packet + 4, (-0.125f32).to_bits())
        .unwrap();
    assert_eq!(guest.method(render, 4, &[1, 0]), 0);
    assert_eq!(guest.method(client, 10, &[]), 0);
    assert_eq!(guest.method(client, 12, &[]), 0x88890005);
    assert_eq!(guest.state.drain_wasapi_pcm(1), vec![0.25, -0.125]);
    assert_eq!(guest.method(client, 11, &[]), 0);
    assert_eq!(guest.method(client, 12, &[]), 0);
    assert_eq!(guest.method(render, 2, &[]), 0);
    assert_eq!(guest.method(client, 2, &[]), 0);
}

#[test]
fn spatial_setup_returns_live_stream() {
    let mut g = Guest::new();
    let device = g.device();
    g.memory
        .write_bytes(
            DATA + 48,
            &[
                0x66, 0xe0, 0xf8, 0xbb, 0xaa, 0xaa, 0xbe, 0x49, 0x9a, 0x4d, 0xfd, 0x2a, 0x85, 0x8e,
                0xa2, 0x7f,
            ],
        )
        .unwrap();
    assert_eq!(g.method(device, 3, &[DATA + 48, 1, 0, DATA]), 0);
    let client = g.object();
    assert_eq!(g.method(client, 6, &[DATA]), 0);
    let formats = g.object();
    assert_eq!(g.method(formats, 3, &[DATA]), 0);
    assert_eq!(g.memory.read_u32(DATA).unwrap(), 1);
    assert_eq!(g.method(formats, 4, &[0, DATA]), 0);
    let format = g.object();
    assert_eq!(g.memory.read_u32(format + 4).unwrap(), 48000);
    assert_eq!(g.method(client, 8, &[format]), 0);
    assert_eq!(g.method(client, 10, &[0, 0, DATA]), 0);
    let stream = g.object();
    assert_ne!(stream, 0);
    assert_eq!(g.method(client, 2, &[]), 2);
    assert_eq!(g.method(formats, 2, &[]), 0);
    assert_eq!(g.method(stream, 2, &[]), 0);
    assert_eq!(g.method(device, 2, &[]), 0);
}

#[test]
fn acp_vtable_posts_registered_messages_and_notifies_live_blocks() {
    let mut g = Guest::new();
    let export = |g: &mut Guest, name: &str, values: &[u64]| {
        let args = g.args(values);
        let d = g
            .registry
            .resolve("AcpHal.dll", &ImportName::Name(name.into()))
            .unwrap();
        (d.handler)(&args, &mut g.cpu, &mut g.memory).unwrap()
    };
    assert_eq!(export(&mut g, "AcpHalCreate", &[DATA]), 0);
    let h = g.object();
    assert_eq!(g.method(h, 0, &[8, 4]), 0);
    assert_eq!(g.method(h, 13, &[]), 0x80004001);
    assert_eq!(export(&mut g, "ApuCreateHeap", &[1024, 0]), 0);
    assert_eq!(export(&mut g, "ApuAlloc", &[DATA, DATA + 8, 64, 64, 1]), 0);
    let block = g.object();
    let device = g.memory.read_u32(DATA + 8).unwrap() as u64;
    let payload = DATA + 16;
    let msg = DATA + 64;
    g.memory.write_u32(payload, 0x12).unwrap();
    g.memory.write_u32(payload + 4, 73).unwrap();
    assert_eq!(g.method(h, 2, &[2, 0, 0, payload, 0]), 0);
    let id = 0xabcd_1234_9876_5678;
    assert_eq!(g.method(h, 2, &[1, id, 0, payload, device + 4]), 0);
    assert_eq!(g.memory.read_u32(block + 4).unwrap(), 1);
    assert_eq!(g.method(h, 4, &[]), 2);
    assert_eq!(g.method(h, 3, &[msg]), 1);
    assert_eq!(g.memory.read_u32(msg).unwrap(), 2);
    assert_eq!(g.memory.read_u32(msg + 12).unwrap(), 73);
    assert_eq!(g.method(h, 3, &[msg]), 1);
    assert_eq!(g.memory.read_u32(msg).unwrap(), 16);
    assert_eq!(g.memory.read_u32(msg + 12).unwrap(), 1);
    assert_eq!(g.memory.read_u64(msg + 16).unwrap(), id);
    assert_eq!(g.method(h, 3, &[msg]), 0);
    assert_eq!(g.method(h, 2, &[9, 0, 0, 0, device + 1]), 0);
    assert_eq!(g.memory.read_u32(block).unwrap(), 0);
    assert_eq!(export(&mut g, "ApuFree", &[block]), 0);
    assert_eq!(g.method(h, 2, &[9, 0, 0, 0, device]), 0);
    assert_eq!(g.method(h, 1, &[]), 0);
    assert_eq!(g.method(h, 5, &[]), 0);
}
