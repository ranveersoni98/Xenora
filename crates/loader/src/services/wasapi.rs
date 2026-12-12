// SPDX-License-Identifier: GPL-3.0-or-later

//! Partial shared-mode Windows Audio Session API render endpoint.
//! Public contracts: Microsoft Learn mmdeviceapi.h and audioclient.h.
//! The private trampoline module is an internal loader implementation detail.

use super::{ServicesState, com};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

/// Private module containing guest-callable COM methods.
pub const MODULE: &str = "xenora_wasapi.dll";
const CLASS: [u8; 16] = [
    0x95, 0x03, 0xde, 0xbc, 0x2f, 0xe5, 0x7c, 0x46, 0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e,
];
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const ENUMERATOR: [u8; 16] = [
    0xd2, 0x64, 0x56, 0xa9, 0x14, 0x96, 0x35, 0x4f, 0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6,
];
const DEVICE: [u8; 16] = [
    0x3f, 0x06, 0x66, 0xd6, 0x87, 0x15, 0x43, 0x4e, 0x81, 0xf1, 0xb9, 0x48, 0xe8, 0x07, 0x36, 0x3f,
];
const CLIENT: [u8; 16] = [
    0x4c, 0xad, 0xb9, 0x1c, 0xfa, 0xdb, 0x32, 0x4c, 0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2,
];
const RENDER: [u8; 16] = [
    0xfc, 0xac, 0x94, 0xf2, 0x46, 0x31, 0x83, 0x44, 0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2,
];
const S_OK: u32 = 0;
const E_NOTIMPL: u32 = 0x8000_4001;
const E_NOINTERFACE: u32 = 0x8000_4002;
const E_POINTER: u32 = 0x8000_4003;
const E_INVALIDARG: u32 = 0x8007_0057;
const E_OUTOFMEMORY: u32 = 0x8007_000e;
const E_NOTFOUND: u32 = 0x8007_0490;
const NO_AGGREGATION: u32 = 0x8004_0110;
const NOT_INITIALIZED: u32 = 0x8889_0001;
const ALREADY_INITIALIZED: u32 = 0x8889_0002;
const DEVICE_INVALIDATED: u32 = 0x8889_0004;
const NOT_STOPPED: u32 = 0x8889_0005;
const BUFFER_TOO_LARGE: u32 = 0x8889_0006;
const OUT_OF_ORDER: u32 = 0x8889_0007;
const UNSUPPORTED_FORMAT: u32 = 0x8889_0008;
const INVALID_SIZE: u32 = 0x8889_0009;
const BUFFER_OPERATION_PENDING: u32 = 0x8889_000b;
const RATE: usize = 48_000;
const MAX_OBJECTS: usize = 256;
const MAX_FRAMES: usize = RATE;
// KSDATAFORMAT_SUBTYPE_PCM and IEEE_FLOAT differ in their first DWORD.
const PCM_SUBTYPE: [u8; 16] = [
    1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
const FLOAT_SUBTYPE: [u8; 16] = [
    3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Enumerator,
    Device,
    Client,
    Render,
    Spatial,
    Formats,
    SpatialStream,
}

impl Kind {
    fn iid(self) -> [u8; 16] {
        match self {
            Self::Enumerator => ENUMERATOR,
            Self::Device => DEVICE,
            Self::Client => CLIENT,
            Self::Render => RENDER,
            Self::Spatial => [
                0x66, 0xe0, 0xf8, 0xbb, 0xaa, 0xaa, 0xbe, 0x49, 0x9a, 0x4d, 0xfd, 0x2a, 0x85, 0x8e,
                0xa2, 0x7f,
            ],
            Self::Formats => [
                0x58, 0xa8, 0xda, 0xdc, 0x5a, 0x89, 0x22, 0x4a, 0xa5, 0xeb, 0x67, 0xbd, 0xa5, 6, 9,
                0x6d,
            ],
            Self::SpatialStream => [
                0x73, 0xf4, 0xb5, 0xba, 0x23, 0xb4, 0x7b, 0x47, 0x85, 0xf5, 0xb5, 0xa3, 0x32, 0xa0,
                0x41, 0x53,
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct Format {
    channels: usize,
    float: bool,
}

impl Format {
    fn bytes_per_frame(self) -> usize {
        self.channels * if self.float { 4 } else { 2 }
    }

    fn read(memory: &GuestMemory, address: u64) -> Result<Self, u32> {
        let mut bytes = [0; 18];
        memory
            .read_bytes(address, &mut bytes)
            .map_err(|_| E_POINTER)?;
        let word = |offset| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let rate = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let avg = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let tag = if word(0) == 0xfffe {
            if word(16) < 22 {
                return Err(E_INVALIDARG);
            }
            let mut extension = [0; 22];
            memory
                .read_bytes(address.checked_add(18).ok_or(E_POINTER)?, &mut extension)
                .map_err(|_| E_POINTER)?;
            let mask = u32::from_le_bytes(extension[2..6].try_into().unwrap());
            if u16::from_le_bytes(extension[..2].try_into().unwrap()) != word(14)
                || !matches!((word(2), mask), (1, 0 | 4) | (2, 0 | 3))
            {
                return Err(UNSUPPORTED_FORMAT);
            }
            match extension[6..].try_into().unwrap() {
                PCM_SUBTYPE => 1,
                FLOAT_SUBTYPE => 3,
                _ => return Err(UNSUPPORTED_FORMAT),
            }
        } else {
            if word(16) != 0 {
                return Err(UNSUPPORTED_FORMAT);
            }
            word(0)
        };
        let float = match (tag, word(14)) {
            (1, 16) => false,
            (3, 32) => true,
            _ => return Err(UNSUPPORTED_FORMAT),
        };
        let format = Self {
            channels: usize::from(word(2)),
            float,
        };
        if !(1..=2).contains(&format.channels) || rate != RATE as u32 {
            return Err(UNSUPPORTED_FORMAT);
        }
        if usize::from(word(12)) != format.bytes_per_frame() || avg != rate * word(12) as u32 {
            return Err(E_INVALIDARG);
        }
        Ok(format)
    }
}

struct Packet {
    address: u64,
    frames: usize,
    thread: u64,
}

struct Stream {
    format: Format,
    capacity: usize,
    started: bool,
    queue: VecDeque<[f32; 2]>,
    packet: Option<Packet>,
    zero_packet_thread: Option<u64>,
}

struct Object {
    kind: Kind,
    references: u32,
    parent: Option<u64>,
    stream: Option<Stream>,
}

#[derive(Default)]
pub(super) struct Wasapi {
    tables: BTreeMap<Kind, Vec<u64>>,
    objects: BTreeMap<u64, Object>,
    heap: Option<u64>,
}

impl Wasapi {
    pub(super) fn has_started(&self) -> bool {
        self.objects
            .values()
            .any(|object| object.stream.as_ref().is_some_and(|stream| stream.started))
    }

    pub(super) fn drain(&mut self, frames: usize) -> Vec<f64> {
        let mut result = vec![0.0f64; frames * 2];
        for stream in self
            .objects
            .values_mut()
            .filter_map(|object| object.stream.as_mut())
        {
            if stream.started {
                for (destination, source) in result
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(stream.queue.drain(..frames.min(stream.queue.len())))
                {
                    destination[0] += f64::from(source[0]);
                    destination[1] += f64::from(source[1]);
                }
            }
        }
        // The final shared device mixer clips after combining with XAudio2.
        result
    }

    pub(super) fn retire_thread(&mut self, memory: &mut GuestMemory, thread: u64) {
        for stream in self
            .objects
            .values_mut()
            .filter_map(|object| object.stream.as_mut())
        {
            if stream
                .packet
                .as_ref()
                .is_some_and(|packet| packet.thread == thread)
            {
                let packet = stream.packet.take().expect("matching packet");
                memory.release_heap_allocation(self.heap.expect("packet heap"), packet.address);
            }
            if stream.zero_packet_thread == Some(thread) {
                stream.zero_packet_thread = None;
            }
        }
    }

    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    fn allocate(
        &mut self,
        memory: &mut GuestMemory,
        kind: Kind,
        parent: Option<u64>,
        output: u64,
    ) -> u32 {
        if memory.write_u64(output, 0).is_err() {
            return E_POINTER;
        }
        if self.objects.len() >= MAX_OBJECTS {
            return E_OUTOFMEMORY;
        }
        let Some(heap) = self.heap(memory) else {
            return E_OUTOFMEMORY;
        };
        let table = &self.tables[&kind];
        let Ok(address) = memory.map_heap_allocation(heap, (table.len() + 1) * 8) else {
            return E_OUTOFMEMORY;
        };
        let result = memory.write_u64(address, address + 8).and_then(|()| {
            for (index, entry) in table.iter().enumerate() {
                memory.write_u64(address + 8 + index as u64 * 8, *entry)?;
            }
            memory.write_u64(output, address)
        });
        if result.is_err() {
            memory.release_heap_allocation(heap, address);
            return E_POINTER;
        }
        if let Some(parent) = parent {
            let parent = self.objects.get_mut(&parent).unwrap();
            parent.references = parent.references.saturating_add(1);
        }
        self.objects.insert(
            address,
            Object {
                kind,
                parent,
                references: 1,
                stream: None,
            },
        );
        S_OK
    }

    fn release(&mut self, memory: &mut GuestMemory, address: u64) -> u32 {
        let Some(object) = self.objects.get_mut(&address) else {
            return 0;
        };
        object.references -= 1;
        let remaining = object.references;
        if remaining == 0 {
            let object = self.objects.remove(&address).unwrap();
            let heap = self.heap.unwrap();
            if let Some(packet) = object.stream.and_then(|stream| stream.packet) {
                memory.release_heap_allocation(heap, packet.address);
            }
            memory.release_heap_allocation(heap, address);
            if let Some(parent) = object.parent {
                // Only render clients borrow packets from their parent audio client.
                if object.kind == Kind::Render
                    && let Some(stream) = self
                        .objects
                        .get_mut(&parent)
                        .and_then(|p| p.stream.as_mut())
                {
                    if let Some(packet) = stream.packet.take() {
                        memory.release_heap_allocation(heap, packet.address);
                    }
                    stream.zero_packet_thread = None;
                }
                self.release(memory, parent);
            }
        }
        remaining
    }
}

fn guid(memory: &GuestMemory, address: u64) -> Option<[u8; 16]> {
    let mut bytes = [0; 16];
    memory.read_bytes(address, &mut bytes).ok()?;
    Some(bytes)
}

pub(super) fn activate(
    state: &ServicesState,
    memory: &mut GuestMemory,
    class: &[u8; 16],
    iid: &[u8; 16],
    outer: u64,
    class_context: u32,
    output: u64,
) -> Option<u32> {
    if *class != CLASS {
        return None;
    }
    if class_context & 1 == 0 {
        return Some(com::REGDB_E_CLASSNOTREG as u32);
    }
    if outer != 0 {
        return Some(NO_AGGREGATION);
    }
    if *iid != UNKNOWN && *iid != ENUMERATOR {
        return Some(E_NOINTERFACE);
    }
    Some(state.wasapi.lock().expect("WASAPI state").allocate(
        memory,
        Kind::Enumerator,
        None,
        output,
    ))
}

const ENUMERATOR_METHODS: &[&str] = &[
    "QueryInterface",
    "AddRef",
    "Release",
    "EnumAudioEndpoints",
    "GetDefaultAudioEndpoint",
    "GetDevice",
    "RegisterEndpointNotificationCallback",
    "UnregisterEndpointNotificationCallback",
];
const DEVICE_METHODS: &[&str] = &[
    "QueryInterface",
    "AddRef",
    "Release",
    "Activate",
    "OpenPropertyStore",
    "GetId",
    "GetState",
];
const CLIENT_METHODS: &[&str] = &[
    "QueryInterface",
    "AddRef",
    "Release",
    "Initialize",
    "GetBufferSize",
    "GetStreamLatency",
    "GetCurrentPadding",
    "IsFormatSupported",
    "GetMixFormat",
    "GetDevicePeriod",
    "Start",
    "Stop",
    "Reset",
    "SetEventHandle",
    "GetService",
];
const RENDER_METHODS: &[&str] = &[
    "QueryInterface",
    "AddRef",
    "Release",
    "GetBuffer",
    "ReleaseBuffer",
];

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (kind, name, methods) in [
        (Kind::Enumerator, "IMMDeviceEnumerator", ENUMERATOR_METHODS),
        (Kind::Device, "IMMDevice", DEVICE_METHODS),
        (
            Kind::Spatial,
            "ISpatialAudioClient",
            &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetStaticObjectPosition",
                "GetNativeStaticObjectTypeMask",
                "GetMaxDynamicObjectCount",
                "GetSupportedAudioObjectFormatEnumerator",
                "GetMaxFrameCount",
                "IsAudioObjectFormatSupported",
                "IsSpatialAudioStreamAvailable",
                "ActivateSpatialAudioStream",
            ],
        ),
        (
            Kind::Formats,
            "IAudioFormatEnumerator",
            &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetCount",
                "GetFormat",
            ],
        ),
        (
            Kind::SpatialStream,
            "ISpatialAudioObjectRenderStream",
            &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetAvailableDynamicObjectCount",
                "GetService",
                "Start",
                "Stop",
                "Reset",
                "BeginUpdatingAudioObjects",
                "EndUpdatingAudioObjects",
                "ActivateSpatialAudioObject",
            ],
        ),
        (Kind::Client, "IAudioClient", CLIENT_METHODS),
        (Kind::Render, "IAudioRenderClient", RENDER_METHODS),
    ] {
        let mut table = Vec::new();
        for (slot, method) in methods.iter().enumerate() {
            let symbol = format!("{name}.{method}");
            let owned = Arc::clone(state);
            registry.register_with_status(
                MODULE,
                &symbol,
                ServiceStatus::Partial,
                move |args, cpu, memory| {
                    let mut wasapi = owned.wasapi.lock().expect("WASAPI state");
                    Ok(wasapi
                        .call(&owned, memory, args, cpu.gs_base, kind, slot)
                        .unwrap_or_else(|error| error) as u64)
                },
            );
            let index = registry
                .service_index(MODULE, &symbol)
                .expect("WASAPI method");
            table.push(registry.dynamic_trampolines().expose(index));
        }
        state
            .wasapi
            .lock()
            .expect("WASAPI state")
            .tables
            .insert(kind, table);
    }
}

fn pointer(memory: &mut GuestMemory, output: u64, value: u64) -> Result<u32, u32> {
    memory.write_u64(output, value).map_err(|_| E_POINTER)?;
    Ok(S_OK)
}

fn number(memory: &mut GuestMemory, output: u64, value: usize) -> Result<u32, u32> {
    memory
        .write_u32(output, value as u32)
        .map_err(|_| E_POINTER)?;
    Ok(S_OK)
}

impl Wasapi {
    fn call(
        &mut self,
        state: &ServicesState,
        memory: &mut GuestMemory,
        args: &Win64Args,
        thread: u64,
        kind: Kind,
        slot: usize,
    ) -> Result<u32, u32> {
        let address = args.rcx;
        let object = self
            .objects
            .get_mut(&address)
            .filter(|object| object.kind == kind)
            .ok_or(E_INVALIDARG)?;
        match slot {
            0 => {
                pointer(memory, args.r8, 0)?;
                let iid = guid(memory, args.rdx).ok_or(E_POINTER)?;
                if iid != UNKNOWN && iid != kind.iid() {
                    return Err(E_NOINTERFACE);
                }
                pointer(memory, args.r8, address)?;
                object.references = object.references.saturating_add(1);
                return Ok(S_OK);
            }
            1 => {
                object.references = object.references.saturating_add(1);
                return Ok(object.references);
            }
            2 => return Ok(self.release(memory, address)),
            _ => {}
        }
        match (kind, slot) {
            (Kind::Enumerator, 4) => {
                pointer(memory, args.r9, 0)?;
                if args.rdx as u32 > 2 || args.r8 as u32 > 2 {
                    return Err(E_INVALIDARG);
                }
                if args.rdx as u32 != 0 {
                    return Err(E_NOTFOUND);
                }
                Ok(self.allocate(memory, Kind::Device, None, args.r9))
            }
            (Kind::Device, 3) => {
                let output = args.get(4, memory).map_err(|_| E_POINTER)?;
                pointer(memory, output, 0)?;
                let iid = guid(memory, args.rdx).ok_or(E_POINTER)?;
                if iid == Kind::Spatial.iid() {
                    return Ok(self.allocate(memory, Kind::Spatial, None, output));
                }
                if iid != CLIENT {
                    return Err(E_NOINTERFACE);
                }
                if args.r9 != 0 {
                    return Err(E_NOTIMPL);
                }
                if args.r8 & 1 == 0 {
                    return Err(E_INVALIDARG);
                }
                Ok(self.allocate(memory, Kind::Client, None, output))
            }
            // Setup only. A failed activation at title+0x4dcbc9d can strand the stream lock.
            (Kind::Spatial, 6) => Ok(self.allocate(memory, Kind::Formats, Some(address), args.rdx)),
            (Kind::Formats, 3) => number(memory, args.rdx, 1),
            (Kind::Formats, 4) => {
                if args.rdx as u32 != 0 {
                    return Err(E_INVALIDARG);
                }
                pointer(memory, args.r8, 0)?;
                let heap = com::task_heap(state, memory).ok_or(E_OUTOFMEMORY)?;
                let format = memory
                    .map_heap_allocation(heap, 18)
                    .map_err(|_| E_OUTOFMEMORY)?;
                // Mono 48 kHz IEEE float WAVEFORMATEX.
                memory
                    .write_bytes(
                        format,
                        &[
                            3, 0, 1, 0, 0x80, 0xbb, 0, 0, 0, 0xee, 2, 0, 4, 0, 32, 0, 0, 0,
                        ],
                    )
                    .map_err(|_| E_POINTER)?;
                pointer(memory, args.r8, format)
            }
            (Kind::Spatial, 8 | 9) => Ok(S_OK),
            (Kind::Spatial, 10) => {
                Ok(self.allocate(memory, Kind::SpatialStream, Some(address), args.r9))
            }
            (Kind::Device, 6) => number(memory, args.rdx, 1),
            (Kind::Client, _) => self.client(state, memory, args, slot),
            (Kind::Render, _) => self.render(memory, args, thread, slot),
            _ => Err(E_NOTIMPL),
        }
    }

    fn client(
        &mut self,
        state: &ServicesState,
        memory: &mut GuestMemory,
        args: &Win64Args,
        slot: usize,
    ) -> Result<u32, u32> {
        let address = args.rcx;
        let object = self.objects.get_mut(&address).unwrap();
        match slot {
            3 => {
                if object.stream.is_some() {
                    return Err(ALREADY_INITIALIZED);
                }
                if args.rdx as u32 != 0 || args.r8 as u32 != 0 {
                    return Err(E_NOTIMPL);
                }
                let duration = args.r9 as i64;
                let period = args.get(4, memory).map_err(|_| E_POINTER)?;
                let format = Format::read(memory, args.get(5, memory).map_err(|_| E_POINTER)?)?;
                let session = args.get(6, memory).map_err(|_| E_POINTER)?;
                if session != 0 && guid(memory, session).ok_or(E_POINTER)? != [0; 16] {
                    return Err(E_NOTIMPL);
                }
                if duration < 0 || period != 0 {
                    return Err(E_INVALIDARG);
                }
                let frames = (duration as u128 * RATE as u128)
                    .div_ceil(10_000_000)
                    .max(480);
                if frames > MAX_FRAMES as u128 {
                    return Err(E_INVALIDARG);
                }
                object.stream = Some(Stream {
                    format,
                    capacity: frames as usize,
                    started: false,
                    queue: VecDeque::new(),
                    packet: None,
                    zero_packet_thread: None,
                });
                return Ok(S_OK);
            }
            7 => {
                if args.r9 != 0 {
                    pointer(memory, args.r9, 0)?;
                }
                match args.rdx as u32 {
                    0 if args.r9 == 0 => return Err(E_POINTER),
                    0 => {}
                    1 => return Err(E_NOTIMPL),
                    _ => return Err(E_INVALIDARG),
                }
                Format::read(memory, args.r8)?;
                return Ok(S_OK);
            }
            8 => {
                pointer(memory, args.rdx, 0)?;
                let heap = com::task_heap(state, memory).ok_or(E_OUTOFMEMORY)?;
                let format = memory
                    .map_heap_allocation(heap, 40)
                    .map_err(|_| E_OUTOFMEMORY)?;
                let mut bytes = [0u8; 40];
                bytes[0..2].copy_from_slice(&0xfffeu16.to_le_bytes());
                bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
                bytes[4..8].copy_from_slice(&(RATE as u32).to_le_bytes());
                bytes[8..12].copy_from_slice(&(RATE as u32 * 8).to_le_bytes());
                bytes[12..14].copy_from_slice(&8u16.to_le_bytes());
                bytes[14..16].copy_from_slice(&32u16.to_le_bytes());
                bytes[16..18].copy_from_slice(&22u16.to_le_bytes());
                bytes[18..20].copy_from_slice(&32u16.to_le_bytes());
                bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
                bytes[24..40].copy_from_slice(&FLOAT_SUBTYPE);
                if memory.write_bytes(format, &bytes).is_err()
                    || pointer(memory, args.rdx, format).is_err()
                {
                    memory.release_heap_allocation(heap, format);
                    return Err(E_POINTER);
                }
                return Ok(S_OK);
            }
            9 => {
                if args.rdx == 0 && args.r8 == 0 {
                    return Err(E_POINTER);
                }
                if args.rdx != 0 {
                    pointer(memory, args.rdx, 100_000)?;
                }
                if args.r8 != 0 {
                    pointer(memory, args.r8, 100_000)?;
                }
                return Ok(S_OK);
            }
            13 => return Err(E_NOTIMPL),
            14 => {
                pointer(memory, args.r8, 0)?;
                if object.stream.is_none() {
                    return Err(NOT_INITIALIZED);
                }
                if guid(memory, args.rdx).ok_or(E_POINTER)? != RENDER {
                    return Err(E_NOINTERFACE);
                }
                if let Some((&existing, _)) = self
                    .objects
                    .iter()
                    .find(|(_, entry)| entry.kind == Kind::Render && entry.parent == Some(address))
                {
                    pointer(memory, args.r8, existing)?;
                    let object = self.objects.get_mut(&existing).unwrap();
                    object.references = object.references.saturating_add(1);
                    return Ok(S_OK);
                }
                return Ok(self.allocate(memory, Kind::Render, Some(address), args.r8));
            }
            _ => {}
        }
        let stream = object.stream.as_mut().ok_or(NOT_INITIALIZED)?;
        match slot {
            4 => number(memory, args.rdx, stream.capacity),
            5 => pointer(
                memory,
                args.rdx,
                (stream.capacity as u64 * 10_000_000) / RATE as u64,
            ),
            6 => number(memory, args.rdx, stream.queue.len()),
            10 => {
                if stream.started {
                    return Err(NOT_STOPPED);
                }
                state
                    .xaudio2()
                    .prepare_output()
                    .map_err(|_| DEVICE_INVALIDATED)?;
                stream.started = true;
                Ok(S_OK)
            }
            11 => {
                if !stream.started {
                    return Ok(1);
                }
                stream.started = false;
                Ok(S_OK)
            }
            12 => {
                if stream.started {
                    return Err(NOT_STOPPED);
                }
                if stream.packet.is_some() {
                    return Err(BUFFER_OPERATION_PENDING);
                }
                stream.queue.clear();
                stream.zero_packet_thread = None;
                Ok(S_OK)
            }
            _ => Err(E_NOTIMPL),
        }
    }

    fn render(
        &mut self,
        memory: &mut GuestMemory,
        args: &Win64Args,
        thread: u64,
        slot: usize,
    ) -> Result<u32, u32> {
        let parent = self.objects[&args.rcx].parent.unwrap();
        let heap = self.heap.unwrap();
        let stream = self
            .objects
            .get_mut(&parent)
            .unwrap()
            .stream
            .as_mut()
            .unwrap();
        let frames = args.rdx as u32 as usize;
        match slot {
            3 => {
                if args.r8 == 0 {
                    return Err(E_POINTER);
                }
                if stream.packet.is_some() {
                    return Err(OUT_OF_ORDER);
                }
                if frames > stream.capacity - stream.queue.len() {
                    return Err(BUFFER_TOO_LARGE);
                }
                if frames == 0 {
                    stream.zero_packet_thread = Some(thread);
                    return Ok(S_OK);
                }
                pointer(memory, args.r8, 0)?;
                let size = frames * stream.format.bytes_per_frame();
                let address = memory
                    .map_heap_allocation(heap, size)
                    .map_err(|_| E_OUTOFMEMORY)?;
                if pointer(memory, args.r8, address).is_err() {
                    memory.release_heap_allocation(heap, address);
                    return Err(E_POINTER);
                }
                stream.zero_packet_thread = None;
                stream.packet = Some(Packet {
                    address,
                    frames,
                    thread,
                });
                Ok(S_OK)
            }
            4 => {
                if args.r8 as u32 & !2 != 0 {
                    return Err(E_INVALIDARG);
                }
                if frames == 0
                    && stream.packet.is_none()
                    && stream.zero_packet_thread == Some(thread)
                {
                    stream.zero_packet_thread = None;
                    return Ok(S_OK);
                }
                let packet = stream.packet.as_ref().ok_or(OUT_OF_ORDER)?;
                if packet.thread != thread {
                    return Err(OUT_OF_ORDER);
                }
                if frames != 0 && frames != packet.frames {
                    return Err(INVALID_SIZE);
                }
                let mut bytes = vec![0; frames * stream.format.bytes_per_frame()];
                if frames != 0 && args.r8 & 2 == 0 {
                    memory
                        .read_bytes(packet.address, &mut bytes)
                        .map_err(|_| E_POINTER)?;
                }
                let format = stream.format;
                let mut decoded = Vec::with_capacity(frames);
                for frame in bytes.chunks_exact(format.bytes_per_frame()) {
                    let sample = |channel: usize| {
                        if format.float {
                            let at = channel * 4;
                            let value = f32::from_le_bytes(frame[at..at + 4].try_into().unwrap());
                            value.is_finite().then_some(value).ok_or(E_INVALIDARG)
                        } else {
                            let at = channel * 2;
                            Ok(
                                f32::from(i16::from_le_bytes(
                                    frame[at..at + 2].try_into().unwrap(),
                                )) / 32768.0,
                            )
                        }
                    };
                    decoded.push([sample(0)?, sample(format.channels - 1)?]);
                }
                stream.queue.extend(decoded);
                let packet = stream.packet.take().unwrap();
                memory.release_heap_allocation(heap, packet.address);
                Ok(S_OK)
            }
            _ => Err(E_NOTIMPL),
        }
    }
}

impl ServicesState {
    pub(crate) fn stop_wasapi_for_device_failure(&self) {
        let mut wasapi = self.wasapi.lock().expect("WASAPI state");
        for object in wasapi.objects.values_mut() {
            if let Some(stream) = object.stream.as_mut() {
                stream.started = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Stream {
        Stream {
            format: Format {
                channels: 2,
                float: true,
            },
            capacity: 480,
            started: true,
            queue: VecDeque::new(),
            packet: None,
            zero_packet_thread: None,
        }
    }

    fn client(wasapi: &mut Wasapi, address: u64, stream: Stream) {
        wasapi.objects.insert(
            address,
            Object {
                kind: Kind::Client,
                references: 1,
                parent: None,
                stream: Some(stream),
            },
        );
    }

    #[test]
    fn exiting_thread_releases_its_packets_before_teb_reuse() {
        use super::super::{MockClock, events::Waitable, threads::ThreadRequest};
        use crate::cpu::{CpuState, Register};
        use crate::memory::MemoryPermissions;

        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = GuestMemory::new();
        const OUTPUT: u64 = 0x10000;
        memory
            .map_region(OUTPUT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        state
            .attach_scheduler(&CpuState::new(0x1000, 0x2000), &memory)
            .unwrap();
        let create_worker = |memory: &mut GuestMemory| {
            let request = ThreadRequest {
                stack: 0,
                start: 0x1000,
                parameter: 0,
                suspended: false,
                reservation: false,
                id_output: 0,
            };
            let handle = state.create_thread(0, memory, &request).unwrap();
            let (object, _) = state.thread_handle(0, handle).unwrap();
            let id = match *object.lock().unwrap() {
                Waitable::Thread { id, .. } => id,
                _ => panic!("expected guest thread"),
            };
            assert!(state.close_thread_waitable(handle));
            let teb = state.threads.lock().unwrap().threads[&id]
                .cpu
                .as_ref()
                .unwrap()
                .gs_base;
            (id, teb)
        };
        let (first, teb) = create_worker(&mut memory);
        let (other, other_teb) = create_worker(&mut memory);
        let render_call =
            |wasapi: &mut Wasapi, memory: &mut GuestMemory, thread, slot, values: [u64; 3]| {
                let mut cpu = CpuState::new(0, 0);
                for (register, value) in [Register::Rcx, Register::Rdx, Register::R8]
                    .into_iter()
                    .zip(values)
                {
                    cpu.set(register, value);
                }
                wasapi.render(memory, &Win64Args::new(&cpu), thread, slot)
            };
        let (occupied, other_address) = {
            let mut wasapi = state.wasapi.lock().unwrap();
            wasapi.heap(&mut memory).unwrap();
            let mut owned = stream();
            owned.queue.push_back([0.25, 0.5]);
            client(&mut wasapi, 1, owned);
            client(&mut wasapi, 2, stream());
            client(&mut wasapi, 3, stream());
            for parent in 1..=3 {
                wasapi.objects.insert(
                    parent + 10,
                    Object {
                        kind: Kind::Render,
                        references: 1,
                        parent: Some(parent),
                        stream: None,
                    },
                );
            }
            assert_eq!(
                render_call(&mut wasapi, &mut memory, teb, 3, [11, 1, OUTPUT]),
                Ok(S_OK)
            );
            let occupied = memory.read_u64(OUTPUT).unwrap();
            assert_eq!(
                render_call(&mut wasapi, &mut memory, teb, 3, [12, 0, OUTPUT]),
                Ok(S_OK)
            );
            assert_eq!(
                render_call(&mut wasapi, &mut memory, other_teb, 3, [13, 1, OUTPUT]),
                Ok(S_OK)
            );
            let other_address = memory.read_u64(OUTPUT).unwrap();
            (occupied, other_address)
        };

        state.end_thread(first, 0, &mut memory);
        let (replacement, replacement_teb) = create_worker(&mut memory);
        assert_ne!(first, replacement);
        assert_eq!(teb, replacement_teb);
        {
            let mut wasapi = state.wasapi.lock().unwrap();
            let owned = wasapi.objects[&1].stream.as_ref().unwrap();
            assert!(owned.packet.is_none());
            assert_eq!(owned.queue.front(), Some(&[0.25, 0.5]));
            assert!(memory.read_u64(occupied).is_err());
            assert!(
                wasapi.objects[&2]
                    .stream
                    .as_ref()
                    .unwrap()
                    .zero_packet_thread
                    .is_none()
            );
            assert_eq!(
                wasapi.objects[&3]
                    .stream
                    .as_ref()
                    .unwrap()
                    .packet
                    .as_ref()
                    .unwrap()
                    .address,
                other_address
            );
            assert!(memory.read_u64(other_address).is_ok());
            assert_eq!(
                render_call(&mut wasapi, &mut memory, replacement_teb, 4, [11, 1, 2]),
                Err(OUT_OF_ORDER)
            );
            assert_eq!(
                render_call(&mut wasapi, &mut memory, replacement_teb, 4, [12, 0, 0]),
                Err(OUT_OF_ORDER)
            );
            assert_eq!(
                render_call(
                    &mut wasapi,
                    &mut memory,
                    replacement_teb,
                    3,
                    [11, 1, OUTPUT]
                ),
                Ok(S_OK)
            );
            assert_eq!(
                render_call(&mut wasapi, &mut memory, replacement_teb, 4, [11, 1, 2]),
                Ok(S_OK)
            );
            assert_eq!(
                wasapi.objects[&1]
                    .stream
                    .as_ref()
                    .unwrap()
                    .queue
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [[0.25, 0.5], [0.0, 0.0]]
            );
            assert_eq!(
                render_call(&mut wasapi, &mut memory, other_teb, 4, [13, 1, 2]),
                Ok(S_OK)
            );
        }
        state.end_thread(replacement, 0, &mut memory);
        state.end_thread(other, 0, &mut memory);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn shared_accumulator_preserves_headroom_until_final_mix() {
        use super::super::MockClock;
        use crate::memory::MemoryPermissions;
        use xenora_xaudio2::{BufferDesc, WaveFormat};

        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        {
            let mut wasapi = state.wasapi.lock().unwrap();
            for address in [1, 2] {
                let mut stream = stream();
                stream.queue.push_back([f32::MAX, -f32::MAX]);
                client(&mut wasapi, address, stream);
            }
        }
        let pcm = state.drain_wasapi_pcm_wide(1);
        let sum = f64::from(f32::MAX) * 2.0;
        assert_eq!(pcm, [sum, -sum]);

        let mut memory = GuestMemory::new();
        let buffer = 0x10000;
        memory
            .map_region(buffer, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(buffer, (-f32::MAX).to_bits()).unwrap();
        memory.write_u32(buffer + 4, f32::MAX.to_bits()).unwrap();

        let mut audio = state.xaudio2();
        let engine = audio.runtime.create_engine(0, 1).unwrap();
        audio
            .runtime
            .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 6)
            .unwrap();
        let mut bytes = Vec::new();
        bytes.extend(3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(48_000u32.to_le_bytes());
        bytes.extend(384_000u32.to_le_bytes());
        bytes.extend(8u16.to_le_bytes());
        bytes.extend(32u16.to_le_bytes());
        bytes.extend(0u16.to_le_bytes());
        let format = WaveFormat::parse(&bytes).unwrap();
        for _ in 0..2 {
            let voice = audio
                .runtime
                .create_source_voice(engine, &format, 0, 2.0, 0, 0, 0)
                .unwrap();
            audio
                .runtime
                .submit_source_buffer(
                    voice,
                    &BufferDesc {
                        flags: 0,
                        audio_bytes: 8,
                        audio_data: buffer,
                        play_begin: 0,
                        play_length: 0,
                        loop_begin: 0,
                        loop_length: 0,
                        loop_count: 0,
                        context: 0,
                    },
                    0,
                )
                .unwrap();
            audio.runtime.start(voice, 0, 0).unwrap();
        }
        let engines = audio.begin_processing_passes().unwrap();
        assert_eq!(engines, [engine]);
        audio.prepare_render_events(&engines).unwrap();
        let (mixed, _) = audio.render_segment(&engines, &memory, pcm, 1).unwrap();
        assert_eq!(mixed, [0.0, 0.0]);
        audio.end_processing_passes(engines);
    }
}
