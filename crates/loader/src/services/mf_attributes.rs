// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded IMFAttributes / IMFMediaType for independently authored fixtures.
//! GUID and integer attributes, COM identity and lifetime only. No codecs,
//! media sources, host COM, PROPVARIANT or foreign-object interoperability.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const MOD: &str = "xenora_mf_attributes.dll";
const DLL: &str = "mfplat.dll";
const E_POINTER: u64 = 0x80004003;
const E_NOINTERFACE: u64 = 0x80004002;
const E_NOTIMPL: u64 = 0x80004001;
const E_INVALIDARG: u64 = 0x80070057;
const E_OUTOFMEMORY: u64 = 0x8007000e;
const NOT_FOUND: u64 = 0xc00d36e6;
const INVALID_TYPE: u64 = 0xc00d36bd;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const ATTR: [u8; 16] = [
    0x21, 0xd9, 0xd2, 0x2c, 0x47, 0xc4, 0xa7, 0x44, 0xa1, 0x3c, 0x4a, 0xda, 0xbf, 0xc2, 0x47, 0xe3,
];
const MEDIA: [u8; 16] = [
    0xa8, 0x0f, 0xae, 0x44, 0x31, 0xea, 0x09, 0x41, 0x8d, 0x2e, 0x4c, 0xae, 0x49, 0x97, 0xc5, 0x55,
];
const MAJOR: [u8; 16] = [
    0x8e, 0xa1, 0xeb, 0x48, 0xc9, 0xf8, 0x87, 0x46, 0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f,
];
// Public COM order from mfobjects.idl; unimplemented slots are real E_NOTIMPL
// boundaries, not successful no-op methods. Only two factories count as imports.
const NAMES: [&str; 38] = [
    "QueryInterface",
    "AddRef",
    "Release",
    "GetItem",
    "GetItemType",
    "CompareItem",
    "Compare",
    "GetUINT32",
    "GetUINT64",
    "GetDouble",
    "GetGUID",
    "GetStringLength",
    "GetString",
    "GetAllocatedString",
    "GetBlobSize",
    "GetBlob",
    "GetAllocatedBlob",
    "GetUnknown",
    "SetItem",
    "DeleteItem",
    "DeleteAllItems",
    "SetUINT32",
    "SetUINT64",
    "SetDouble",
    "SetGUID",
    "SetString",
    "SetBlob",
    "SetUnknown",
    "LockStore",
    "UnlockStore",
    "GetCount",
    "GetItemByIndex",
    "CopyAllItems",
    "GetMajorType",
    "IsCompressedFormat",
    "IsEqual",
    "GetRepresentation",
    "FreeRepresentation",
];
#[derive(Clone)]
enum Value {
    U32(u32),
    U64(u64),
    Guid([u8; 16]),
}
impl Value {
    fn kind(&self) -> u32 {
        match self {
            Self::U32(_) => 19,
            Self::U64(_) => 21,
            Self::Guid(_) => 72,
        }
    }
}
struct Object {
    refs: u32,
    media: bool,
    items: BTreeMap<[u8; 16], Value>,
}
#[derive(Default)]
struct State {
    objects: BTreeMap<u64, Object>,
}
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn guid(m: &GuestMemory, ptr: u64) -> Result<[u8; 16], ExitReason> {
    let mut g = [0; 16];
    m.read_bytes(ptr, &mut g).map_err(fault)?;
    Ok(g)
}
fn write_value(m: &mut GuestMemory, ptr: u64, value: &Value) -> Result<(), ExitReason> {
    match value {
        Value::U32(v) => m.write_u32(ptr, *v),
        Value::U64(v) => m.write_u64(ptr, *v),
        Value::Guid(v) => m.write_bytes(ptr, v),
    }
    .map_err(fault)
}
fn method(
    state: &mut State,
    m: &mut GuestMemory,
    slot: usize,
    object: u64,
    b: u64,
    c: u64,
) -> Result<u64, ExitReason> {
    let o = state.objects.get_mut(&object).ok_or(LIMIT)?;
    match slot {
        0 => {
            if c == 0 {
                return Ok(E_POINTER);
            };
            m.write_u64(c, 0).map_err(fault)?;
            let id = guid(m, b)?;
            if id != UNKNOWN && id != ATTR && !(o.media && id == MEDIA) {
                return Ok(E_NOINTERFACE);
            };
            let next = o.refs.checked_add(1).ok_or(LIMIT)?;
            m.write_u64(c, object).map_err(fault)?;
            o.refs = next;
            Ok(0)
        }
        1 => {
            o.refs = o.refs.checked_add(1).ok_or(LIMIT)?;
            Ok(u64::from(o.refs))
        }
        2 => {
            o.refs = o.refs.checked_sub(1).ok_or(LIMIT)?;
            let left = o.refs;
            if left == 0 {
                if !m.release_heap_allocation(PROCESS_HEAP, object) {
                    return Err(LIMIT);
                };
                state.objects.remove(&object);
            }
            Ok(u64::from(left))
        }
        4 | 7 | 8 | 10 => {
            if c == 0 {
                return Ok(E_POINTER);
            };
            let k = guid(m, b)?;
            let Some(v) = o.items.get(&k) else {
                return Ok(NOT_FOUND);
            };
            if slot == 4 {
                m.write_u32(c, v.kind()).map_err(fault)?;
                return Ok(0);
            };
            if !matches!(
                (slot, v),
                (7, Value::U32(_)) | (8, Value::U64(_)) | (10, Value::Guid(_))
            ) {
                return Ok(INVALID_TYPE);
            };
            write_value(m, c, v)?;
            Ok(0)
        }
        19 => {
            let k = guid(m, b)?;
            o.items.remove(&k);
            Ok(0)
        }
        20 => {
            o.items.clear();
            Ok(0)
        }
        21 | 22 | 24 => {
            let k = guid(m, b)?;
            let value = match slot {
                21 => Value::U32(c as u32),
                22 => Value::U64(c),
                _ => Value::Guid(guid(m, c)?),
            };
            if !o.items.contains_key(&k) && o.items.len() >= 256 {
                return Ok(E_OUTOFMEMORY);
            };
            o.items.insert(k, value);
            Ok(0)
        }
        30 => {
            if b == 0 {
                return Ok(E_POINTER);
            };
            m.write_u32(b, o.items.len() as u32).map_err(fault)?;
            Ok(0)
        }
        31 => {
            if c == 0 {
                return Ok(E_POINTER);
            }; // key-only form handled in adapter
            let Some((key, _)) = o.items.iter().nth(b as u32 as usize) else {
                return Ok(E_INVALIDARG);
            };
            m.write_bytes(c, key).map_err(fault)?;
            Ok(0)
        }
        32 => {
            if object == b {
                return Ok(0);
            };
            let items = o.items.clone();
            let Some(dest) = state.objects.get_mut(&b) else {
                return Ok(E_NOTIMPL);
            };
            if dest.items.len()
                + items
                    .keys()
                    .filter(|key| !dest.items.contains_key(*key))
                    .count()
                > 256
            {
                return Ok(E_OUTOFMEMORY);
            };
            dest.items.extend(items);
            Ok(0)
        }
        33 => {
            if !o.media {
                return Ok(E_NOTIMPL);
            };
            if b == 0 {
                return Ok(E_POINTER);
            };
            let Some(v) = o.items.get(&MAJOR) else {
                return Ok(NOT_FOUND);
            };
            if !matches!(v, Value::Guid(_)) {
                return Ok(INVALID_TYPE);
            };
            write_value(m, b, v)?;
            Ok(0)
        }
        _ => Ok(E_NOTIMPL),
    }
}
pub(super) fn register(registry: &mut ImportRegistry, runtime: &Arc<super::ServicesState>) {
    let state = Arc::new(Mutex::new(State::default()));
    for (slot, name) in NAMES.iter().enumerate() {
        let s = Arc::clone(&state);
        let status = if matches!(slot,0..=2|4|7|8|10|19..=22|24|30..=33) {
            ServiceStatus::Partial
        } else {
            ServiceStatus::Stub
        };
        registry.register_with_status(MOD, name, status, move |a, _, m| {
            // GetItemByIndex only supports a null PROPVARIANT output.
            if slot == 31 && a.r9 != 0 {
                return Ok(E_NOTIMPL);
            };
            method(
                &mut s.lock().expect("MF attribute objects"),
                m,
                slot,
                a.rcx,
                a.rdx,
                a.r8,
            )
        });
    }
    let tramp = registry.dynamic_trampolines();
    let methods = NAMES.map(|name| {
        tramp.expose(
            registry
                .service_index(MOD, name)
                .expect("MF attribute method"),
        )
    });
    for (symbol, media) in [("MFCreateAttributes", false), ("MFCreateMediaType", true)] {
        let s = Arc::clone(&state);
        registry.register_with_status(DLL, symbol, ServiceStatus::Partial, move |a, _, m| {
            if a.rcx == 0 {
                return Ok(E_POINTER);
            };
            m.write_u64(a.rcx, 0).map_err(fault)?;
            if !media && a.rdx as u32 > 256 {
                return Ok(E_OUTOFMEMORY);
            };
            let mut state = s.lock().expect("MF attribute objects");
            if state.objects.len() >= 128 {
                return Ok(E_OUTOFMEMORY);
            };
            let count = if media { 38 } else { 33 };
            let address = match m.map_heap_allocation(PROCESS_HEAP, 8 + count * 8) {
                Ok(p) => p,
                Err(_) => return Ok(E_OUTOFMEMORY),
            };
            let mut bytes = Vec::with_capacity(8 + count * 8);
            bytes.extend((address + 8).to_le_bytes());
            for method in &methods[..count] {
                bytes.extend(method.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(address, &bytes) {
                m.release_heap_allocation(PROCESS_HEAP, address);
                return Err(fault(e));
            }
            if let Err(e) = m.write_u64(a.rcx, address) {
                m.release_heap_allocation(PROCESS_HEAP, address);
                return Err(fault(e));
            }
            state.objects.insert(
                address,
                Object {
                    refs: 1,
                    media,
                    items: BTreeMap::new(),
                },
            );
            Ok(0)
        });
    }
    pcm::register(registry, state, methods, runtime);
}

// Wave 15: public Media Foundation COM layouts, PCM RIFF/WAVE only.
// See public mfidl.idl, mfreadwrite.idl, mfobjects.idl and mfapi.h.
mod pcm {
    use super::*;
    use crate::imports::Win64Args;
    use std::sync::atomic::{AtomicBool, Ordering};
    const PCM_MOD: &str = "xenora_mf_pcm.dll";
    const E_STREAM: u64 = 0xc00d36b3;
    const E_REQUEST: u64 = 0xc00d36b2;
    const E_TYPE: u64 = 0xc00d36b4;
    const E_MORE: u64 = 0xc00d36b9;
    const E_SCHEME: u64 = 0xc00d36c3;
    const E_FORMAT: u64 = 0xc00d36c4;
    const E_SHUTDOWN: u64 = 0xc00d3e85;
    const RESOLVER: [u8; 16] = [
        0x2d, 0xa3, 0xe5, 0xfb, 0x97, 0xa4, 0x61, 0x4b, 0xbb, 0x85, 0x97, 0xb1, 0xa8, 0x48, 0xa6,
        0xe3,
    ];
    const SOURCE: [u8; 16] = [
        0x8d, 0x80, 0x9a, 0x27, 0xc7, 0xae, 0xc8, 0x40, 0x9c, 0x6b, 0xa6, 0xb4, 0x92, 0xc7, 0x8a,
        0x66,
    ];
    const READER: [u8; 16] = [
        0xf2, 0x66, 0xae, 0x70, 0x09, 0xc8, 0x4f, 0x4e, 0x89, 0x15, 0xbd, 0xcb, 0x40, 0x6b, 0x79,
        0x93,
    ];
    const SAMPLE: [u8; 16] = [
        0xf2, 0x00, 0x0a, 0xc4, 0x3a, 0xb9, 0x80, 0x4d, 0xae, 0x8c, 0x5a, 0x1c, 0x63, 0x4f, 0x58,
        0xe4,
    ];
    const BUFFER: [u8; 16] = [
        0x93, 0xa5, 0x5f, 0x04, 0x99, 0x87, 0xb8, 0x42, 0xbc, 0x8d, 0x89, 0x68, 0xc6, 0x45, 0x35,
        0x07,
    ];
    const SUBTYPE: [u8; 16] = [
        0x9a, 0x4c, 0xe3, 0xf7, 0xe8, 0x42, 0x14, 0x47, 0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35,
        0xe5,
    ];
    const AUDIO: [u8; 16] = [
        0x61, 0x75, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ];
    const PCM: [u8; 16] = [
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ];
    const CHANNELS: [u8; 16] = [
        0xf5, 0x8b, 0xe4, 0x37, 0x5e, 0x64, 0x5b, 0x4c, 0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69,
        0x6a,
    ];
    const RATE: [u8; 16] = [
        0xe7, 0xea, 0xae, 0x5f, 0x90, 0x02, 0x31, 0x4c, 0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d,
        0xba,
    ];
    const AVG: [u8; 16] = [
        0xc8, 0x75, 0xab, 0x1a, 0xef, 0xcf, 0x1c, 0x45, 0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17,
        0x31,
    ];
    const ALIGN: [u8; 16] = [
        0x30, 0xe2, 0x2d, 0x32, 0xeb, 0x9e, 0xbd, 0x43, 0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54,
        0x1d,
    ];
    const BITS: [u8; 16] = [
        0x7f, 0xb5, 0xde, 0xf2, 0xfa, 0x40, 0x64, 0x47, 0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6,
        0x69,
    ];
    const RES_NAMES: &[&str] = &[
        "ResolverQuery",
        "ResolverAddRef",
        "ResolverRelease",
        "CreateObjectFromURL",
        "ResolverFromByteStream",
        "ResolverBeginURL",
        "ResolverEndURL",
        "ResolverBeginStream",
        "ResolverEndStream",
        "ResolverCancel",
    ];
    const SRC_NAMES: &[&str] = &[
        "SourceQuery",
        "SourceAddRef",
        "SourceRelease",
        "SourceGetEvent",
        "SourceBeginEvent",
        "SourceEndEvent",
        "SourceQueueEvent",
        "SourceCharacteristics",
        "SourcePresentation",
        "SourceStart",
        "SourceStop",
        "SourcePause",
        "SourceShutdown",
    ];
    const RD_NAMES: &[&str] = &[
        "ReaderQuery",
        "ReaderAddRef",
        "ReaderRelease",
        "GetStreamSelection",
        "SetStreamSelection",
        "GetNativeMediaType",
        "GetCurrentMediaType",
        "SetCurrentMediaType",
        "SetCurrentPosition",
        "ReadSample",
        "ReaderFlush",
        "ReaderService",
        "ReaderPresentation",
    ];
    const BF_NAMES: &[&str] = &[
        "BufferQuery",
        "BufferAddRef",
        "BufferRelease",
        "BufferLock",
        "BufferUnlock",
        "BufferGetLength",
        "BufferSetLength",
        "BufferGetMaxLength",
    ];
    const SP_EXTRA: &[&str] = &[
        "SampleGetFlags",
        "SampleSetFlags",
        "SampleGetTime",
        "SampleSetTime",
        "SampleGetDuration",
        "SampleSetDuration",
        "SampleGetBufferCount",
        "SampleGetBufferByIndex",
        "SampleContiguous",
        "SampleAddBuffer",
        "SampleRemoveBuffer",
        "SampleRemoveAll",
        "SampleGetTotalLength",
        "SampleCopyToBuffer",
    ];
    #[derive(Debug)]
    struct Wave {
        channels: u32,
        rate: u32,
        bits: u32,
        align: u32,
        bytes: Vec<u8>,
        shutdown: AtomicBool,
    }
    impl Wave {
        fn parse(input: &[u8]) -> Option<Self> {
            if input.len() < 12
                || input.len() > 4 * 1024 * 1024
                || &input[..4] != b"RIFF"
                || &input[8..12] != b"WAVE"
            {
                return None;
            }
            let le16 = |i: usize| {
                Some(u16::from_le_bytes(
                    input.get(i..i.checked_add(2)?)?.try_into().ok()?,
                ))
            };
            let le32 = |i: usize| {
                Some(u32::from_le_bytes(
                    input.get(i..i.checked_add(4)?)?.try_into().ok()?,
                ))
            };
            let end = (le32(4)? as usize).checked_add(8)?;
            if end > input.len() || end < 12 {
                return None;
            }
            let mut cursor = 12;
            let mut format = None;
            let mut data = None;
            while cursor < end {
                if cursor + 8 > end {
                    return None;
                }
                let n = le32(cursor + 4)? as usize;
                let start = cursor + 8;
                let stop = start.checked_add(n)?;
                if stop > end {
                    return None;
                }
                match &input[cursor..cursor + 4] {
                    b"fmt " => {
                        if n < 16 || format.is_some() || le16(start)? != 1 {
                            return None;
                        }
                        let c = u32::from(le16(start + 2)?);
                        let r = le32(start + 4)?;
                        let a = u32::from(le16(start + 12)?);
                        let b = u32::from(le16(start + 14)?);
                        if !(1..=2).contains(&c)
                            || !(8000..=192000).contains(&r)
                            || !matches!(b, 8 | 16 | 24 | 32)
                            || a != c * (b / 8)
                            || le32(start + 8)? != r * a
                        {
                            return None;
                        }
                        format = Some((c, r, b, a));
                    }
                    b"data" => {
                        if data.is_some() {
                            return None;
                        }
                        data = Some(&input[start..stop]);
                    }
                    _ => {}
                }
                cursor = stop.checked_add(n & 1)?;
                if cursor > end {
                    return None;
                }
            }
            let (channels, rate, bits, align) = format?;
            let data = data?;
            if data.len() % align as usize != 0 {
                return None;
            }
            Some(Self {
                channels,
                rate,
                bits,
                align,
                bytes: data.to_vec(),
                shutdown: AtomicBool::new(false),
            })
        }
        fn time(&self, offset: usize) -> u64 {
            (offset as u64 / u64::from(self.align)) * 10_000_000 / u64::from(self.rate)
        }
        fn attributes(&self) -> BTreeMap<[u8; 16], Value> {
            BTreeMap::from([
                (MAJOR, Value::Guid(AUDIO)),
                (SUBTYPE, Value::Guid(PCM)),
                (CHANNELS, Value::U32(self.channels)),
                (RATE, Value::U32(self.rate)),
                (AVG, Value::U32(self.rate * self.align)),
                (ALIGN, Value::U32(self.align)),
                (BITS, Value::U32(self.bits)),
            ])
        }
    }
    enum Kind {
        Resolver,
        Source(Arc<Wave>),
        Reader {
            wave: Arc<Wave>,
            pos: usize,
            selected: bool,
        },
        Sample {
            buffer: u64,
            time: u64,
            duration: u64,
            flags: u32,
        },
        Buffer {
            data: u64,
            max: u32,
            len: u32,
            locks: u32,
        },
    }
    struct PObj {
        refs: u32,
        kind: Kind,
    }
    #[derive(Default)]
    struct PState {
        objects: BTreeMap<u64, PObj>,
    }
    fn alloc(m: &mut GuestMemory, methods: &[u64]) -> Result<u64, ExitReason> {
        let p = m
            .map_heap_allocation(PROCESS_HEAP, 8 + methods.len() * 8)
            .map_err(fault)?;
        let mut b = Vec::with_capacity(8 + methods.len() * 8);
        b.extend((p + 8).to_le_bytes());
        for v in methods {
            b.extend(v.to_le_bytes())
        }
        if let Err(e) = m.write_bytes(p, &b) {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(fault(e));
        }
        Ok(p)
    }
    fn insert(
        s: &mut PState,
        m: &mut GuestMemory,
        table: &[u64],
        kind: Kind,
    ) -> Result<u64, ExitReason> {
        if s.objects.len() >= 128 {
            return Err(LIMIT);
        }
        let p = alloc(m, table)?;
        s.objects.insert(p, PObj { refs: 1, kind });
        Ok(p)
    }
    fn add(s: &mut PState, p: u64) -> Result<u64, ExitReason> {
        let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
        o.refs = o.refs.checked_add(1).ok_or(LIMIT)?;
        Ok(o.refs.into())
    }
    fn release(s: &mut PState, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
        let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
        o.refs = o.refs.checked_sub(1).ok_or(LIMIT)?;
        let n = o.refs;
        if n == 0 {
            let o = s.objects.remove(&p).ok_or(LIMIT)?;
            match o.kind {
                Kind::Sample { buffer, .. } => {
                    release(s, m, buffer)?;
                }
                Kind::Buffer { data, .. } => {
                    if !m.release_heap_allocation(PROCESS_HEAP, data) {
                        return Err(LIMIT);
                    }
                }
                Kind::Reader { wave, .. } => wave.shutdown.store(true, Ordering::Relaxed),
                _ => {}
            }
            if !m.release_heap_allocation(PROCESS_HEAP, p) {
                return Err(LIMIT);
            }
        }
        Ok(n.into())
    }
    fn q(
        s: &mut PState,
        m: &mut GuestMemory,
        p: u64,
        id: u64,
        out: u64,
    ) -> Result<u64, ExitReason> {
        if out == 0 {
            return Ok(E_POINTER);
        }
        m.write_u64(out, 0).map_err(fault)?;
        let id = guid(m, id)?;
        let expected = match &s.objects.get(&p).ok_or(LIMIT)?.kind {
            Kind::Resolver => RESOLVER,
            Kind::Source(_) => SOURCE,
            Kind::Reader { .. } => READER,
            Kind::Sample { .. } => SAMPLE,
            Kind::Buffer { .. } => BUFFER,
        };
        if id != UNKNOWN && id != expected && !(expected == SAMPLE && id == ATTR) {
            return Ok(E_NOINTERFACE);
        }
        add(s, p)?;
        m.write_u64(out, p).map_err(fault)?;
        Ok(0)
    }
    fn check(m: &GuestMemory, p: u64, n: usize) -> Result<(), ExitReason> {
        m.validate_access(p, n, "write").map_err(fault)
    }
    fn w32(m: &mut GuestMemory, p: u64, v: u32) -> Result<(), ExitReason> {
        if p != 0 {
            m.write_u32(p, v).map_err(fault)?
        }
        Ok(())
    }
    fn w64(m: &mut GuestMemory, p: u64, v: u64) -> Result<(), ExitReason> {
        if p != 0 {
            m.write_u64(p, v).map_err(fault)?
        }
        Ok(())
    }
    fn wide(m: &GuestMemory, p: u64) -> Result<Option<String>, ExitReason> {
        if p == 0 {
            return Ok(None);
        }
        let mut units = Vec::new();
        for i in 0..1024u64 {
            let at = p.checked_add(i * 2).ok_or(LIMIT)?;
            let mut b = [0; 2];
            m.read_bytes(at, &mut b).map_err(fault)?;
            let u = u16::from_le_bytes(b);
            if u == 0 {
                return Ok(String::from_utf16(&units).ok());
            }
            units.push(u)
        }
        Ok(None)
    }
    fn arg(a: &Win64Args, m: &GuestMemory, i: usize) -> Result<u64, ExitReason> {
        a.get(i, m).map_err(fault)
    }
    fn stream(i: u32, all: bool) -> bool {
        matches!(i, 0 | 0xfffffffd) || (all && i == 0xfffffffe)
    }
    fn tables(
        registry: &mut ImportRegistry,
        names: &[&str],
        implemented: &[usize],
        state: &Arc<Mutex<PState>>,
        f: impl Fn(&mut PState, &Win64Args, &mut GuestMemory, usize) -> Result<u64, ExitReason>
        + Send
        + Sync
        + 'static,
    ) -> Vec<u64> {
        let f = Arc::new(f);
        for (i, name) in names.iter().enumerate() {
            let s = Arc::clone(state);
            let f = Arc::clone(&f);
            registry.register_with_status(
                PCM_MOD,
                name,
                if i < 3 || implemented.contains(&i) {
                    ServiceStatus::Partial
                } else {
                    ServiceStatus::Stub
                },
                move |a, _, m| {
                    let mut s = s.lock().expect("PCM COM objects");
                    match i {
                        0 => q(&mut s, m, a.rcx, a.rdx, a.r8),
                        1 => add(&mut s, a.rcx),
                        2 => release(&mut s, m, a.rcx),
                        _ => f(&mut s, a, m, i),
                    }
                },
            );
        }
        let t = registry.dynamic_trampolines();
        names
            .iter()
            .map(|n| t.expose(registry.service_index(PCM_MOD, n).expect("PCM method")))
            .collect()
    }
    pub(super) fn register(
        registry: &mut ImportRegistry,
        attrs: Arc<Mutex<State>>,
        attr_table: [u64; 38],
        runtime: &Arc<super::super::ServicesState>,
    ) {
        let state = Arc::new(Mutex::new(PState::default()));
        let bf = tables(
            registry,
            BF_NAMES,
            &[3, 4, 5, 6, 7],
            &state,
            |s, a, m, i| {
                let Kind::Buffer {
                    data,
                    max,
                    len,
                    locks,
                } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                else {
                    return Err(LIMIT);
                };
                match i {
                    3 => {
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, a.rdx, 8)?;
                        if a.r8 != 0 {
                            check(m, a.r8, 4)?
                        }
                        if a.r9 != 0 {
                            check(m, a.r9, 4)?
                        }
                        let n = locks.checked_add(1).ok_or(LIMIT)?;
                        w64(m, a.rdx, *data)?;
                        w32(m, a.r8, *max)?;
                        w32(m, a.r9, *len)?;
                        *locks = n;
                        Ok(0)
                    }
                    4 => {
                        if *locks == 0 {
                            return Ok(E_REQUEST);
                        }
                        *locks -= 1;
                        Ok(0)
                    }
                    5 | 7 => {
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        w32(m, a.rdx, if i == 5 { *len } else { *max })?;
                        Ok(0)
                    }
                    6 => {
                        if a.rdx as u32 > *max {
                            return Ok(E_INVALIDARG);
                        }
                        *len = a.rdx as u32;
                        Ok(0)
                    }
                    _ => Ok(E_NOTIMPL),
                }
            },
        );
        // IMFSample inherits IMFAttributes. Each slot is present, with explicit
        // E_NOTIMPL for attribute mutation and unsupported buffer methods.
        let mut sp_names = vec![
            "SampleQuery".to_owned(),
            "SampleAddRef".into(),
            "SampleRelease".into(),
        ];
        for i in 3..33 {
            sp_names.push(format!("SampleAttribute{i}"))
        }
        sp_names.extend(SP_EXTRA.iter().map(|s| s.to_string()));
        let sp_refs: Vec<&str> = sp_names.iter().map(String::as_str).collect();
        let sp = tables(
            registry,
            &sp_refs,
            &[33, 34, 35, 36, 37, 38, 39, 40, 41, 45],
            &state,
            |s, a, m, i| {
                let Kind::Sample {
                    buffer,
                    time,
                    duration,
                    flags,
                } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                else {
                    return Err(LIMIT);
                };
                let b = *buffer;
                match i {
                    33 | 35 | 37 | 39 | 45 => {
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        match i {
                            33 => w32(m, a.rdx, *flags)?,
                            35 => w64(m, a.rdx, *time)?,
                            37 => w64(m, a.rdx, *duration)?,
                            39 => w32(m, a.rdx, 1)?,
                            _ => {
                                let Kind::Buffer { len, .. } =
                                    &s.objects.get(&b).ok_or(LIMIT)?.kind
                                else {
                                    return Err(LIMIT);
                                };
                                w32(m, a.rdx, *len)?
                            }
                        }
                        Ok(0)
                    }
                    34 => {
                        *flags = a.rdx as u32;
                        Ok(0)
                    }
                    36 => {
                        *time = a.rdx;
                        Ok(0)
                    }
                    38 => {
                        *duration = a.rdx;
                        Ok(0)
                    }
                    40 | 41 => {
                        let out = if i == 40 {
                            if a.rdx as u32 != 0 {
                                return Ok(E_INVALIDARG);
                            }
                            a.r8
                        } else {
                            a.rdx
                        };
                        if out == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, out, 8)?;
                        add(s, b)?;
                        w64(m, out, b)?;
                        Ok(0)
                    }
                    _ => Ok(E_NOTIMPL),
                }
            },
        );
        let src = tables(registry, SRC_NAMES, &[7, 12], &state, |s, a, m, i| {
            let Kind::Source(w) = &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind else {
                return Err(LIMIT);
            };
            match i {
                7 => {
                    if w.shutdown.load(Ordering::Relaxed) {
                        return Ok(E_SHUTDOWN);
                    }
                    if a.rdx == 0 {
                        return Ok(E_POINTER);
                    }
                    w32(m, a.rdx, 0)?;
                    Ok(0)
                }
                12 => {
                    if w.shutdown.swap(true, Ordering::Relaxed) {
                        return Ok(E_SHUTDOWN);
                    }
                    Ok(0)
                }
                _ => Ok(E_NOTIMPL),
            }
        });
        let drive = Arc::clone(runtime);
        let resolver = tables(registry, RES_NAMES, &[3], &state, move |s, a, m, i| {
            if i != 3 {
                return Ok(E_NOTIMPL);
            }
            if !matches!(&s.objects.get(&a.rcx).ok_or(LIMIT)?.kind, Kind::Resolver) {
                return Err(LIMIT);
            }
            let typ = arg(a, m, 4)?;
            let out = arg(a, m, 5)?;
            if typ == 0 || out == 0 {
                return Ok(E_POINTER);
            }
            check(m, typ, 4)?;
            check(m, out, 8)?;
            w32(m, typ, 2)?;
            w64(m, out, 0)?;
            if a.r8 as u32 != 1 || a.r9 != 0 {
                return Ok(E_NOTIMPL);
            }
            let Some(path) = wide(m, a.rdx)? else {
                return Ok(E_INVALIDARG);
            };
            if path.contains("://") || !path.to_ascii_lowercase().starts_with("c:\\") {
                return Ok(E_SCHEME);
            }
            let Some(path) = super::super::ObjectState::drive_path(path.as_bytes()) else {
                return Ok(E_INVALIDARG);
            };
            let wave = {
                let disk = drive.objects.lock().expect("guest object state");
                let Some(bytes) = disk.drive_file_bytes(&path) else {
                    return Ok(0x80070002);
                };
                Wave::parse(&bytes)
            };
            let Some(wave) = wave else {
                return Ok(E_FORMAT);
            };
            let p = insert(s, m, &src, Kind::Source(Arc::new(wave)))?;
            w32(m, typ, 0)?;
            w64(m, out, p)?;
            Ok(0)
        });
        let attr = attrs;
        let reader = tables(
            registry,
            RD_NAMES,
            &[3, 4, 5, 6, 7, 9, 10],
            &state,
            move |s, a, m, i| {
                let (wave, pos, selected) = match &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind {
                    Kind::Reader {
                        wave,
                        pos,
                        selected,
                    } => (Arc::clone(wave), *pos, *selected),
                    _ => return Err(LIMIT),
                };
                if wave.shutdown.load(Ordering::Relaxed) {
                    return Ok(E_SHUTDOWN);
                }
                if !stream(a.rdx as u32, matches!(i, 4 | 9 | 10)) {
                    return Ok(E_STREAM);
                }
                match i {
                    3 => {
                        if a.r8 == 0 {
                            return Ok(E_POINTER);
                        }
                        w32(m, a.r8, u32::from(selected))?;
                        Ok(0)
                    }
                    4 => {
                        if let Kind::Reader { selected, .. } =
                            &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                        {
                            *selected = a.r8 as u32 != 0
                        }
                        Ok(0)
                    }
                    5 | 6 => {
                        let out = if i == 5 { a.r9 } else { a.r8 };
                        if out == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, out, 8)?;
                        w64(m, out, 0)?;
                        if i == 5 && !matches!(a.r8 as u32, 0 | 0xffffffff) {
                            return Ok(E_MORE);
                        }
                        let mut a = attr.lock().expect("MF attribute objects");
                        if a.objects.len() >= 128 {
                            return Ok(E_OUTOFMEMORY);
                        }
                        let p = alloc(m, &attr_table)?;
                        a.objects.insert(
                            p,
                            Object {
                                refs: 1,
                                media: true,
                                items: wave.attributes(),
                            },
                        );
                        w64(m, out, p)?;
                        Ok(0)
                    }
                    7 => {
                        if a.r8 != 0 {
                            return Ok(E_INVALIDARG);
                        }
                        let media_type = a.r9;
                        let a = attr.lock().expect("MF attribute objects");
                        let Some(obj) = a.objects.get(&media_type) else {
                            return Ok(E_TYPE);
                        };
                        if !obj.media {
                            return Ok(E_TYPE);
                        };
                        let expected = wave.attributes();
                        for (k, v) in expected {
                            let ok = match (obj.items.get(&k), v) {
                                (Some(Value::U32(x)), Value::U32(y)) => *x == y,
                                (Some(Value::Guid(x)), Value::Guid(y)) => *x == y,
                                _ => false,
                            };
                            if !ok {
                                return Ok(E_TYPE);
                            }
                        }
                        Ok(0)
                    }
                    9 => {
                        if a.r8 as u32 != 0 {
                            return Ok(E_NOTIMPL);
                        }
                        if !selected {
                            return Ok(E_REQUEST);
                        }
                        let flags = arg(a, m, 4)?;
                        let time = arg(a, m, 5)?;
                        let sample = arg(a, m, 6)?;
                        if flags == 0 || sample == 0 {
                            return Ok(E_POINTER);
                        }
                        if a.rdx as u32 == 0xfffffffe && a.r9 == 0 {
                            return Ok(E_POINTER);
                        }
                        for (p, n) in [(a.r9, 4), (flags, 4), (time, 8), (sample, 8)] {
                            if p != 0 {
                                check(m, p, n)?
                            }
                        }
                        w32(m, a.r9, 0)?;
                        w32(m, flags, 0)?;
                        w64(m, time, wave.time(pos))?;
                        w64(m, sample, 0)?;
                        if pos == wave.bytes.len() {
                            w32(m, flags, 2)?;
                            return Ok(0);
                        }
                        if s.objects.len() > 126 {
                            return Ok(E_OUTOFMEMORY);
                        }
                        let end = (pos + 4096 * wave.align as usize).min(wave.bytes.len());
                        let data = &wave.bytes[pos..end];
                        let payload = m
                            .map_heap_allocation(PROCESS_HEAP, data.len())
                            .map_err(fault)?;
                        if let Err(e) = m.write_bytes(payload, data) {
                            m.release_heap_allocation(PROCESS_HEAP, payload);
                            return Err(fault(e));
                        }
                        let len = data.len() as u32;
                        let buffer = match insert(
                            s,
                            m,
                            &bf,
                            Kind::Buffer {
                                data: payload,
                                max: len,
                                len,
                                locks: 0,
                            },
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                m.release_heap_allocation(PROCESS_HEAP, payload);
                                return Err(e);
                            }
                        };
                        let p = match insert(
                            s,
                            m,
                            &sp,
                            Kind::Sample {
                                buffer,
                                time: wave.time(pos),
                                duration: wave.time(end) - wave.time(pos),
                                flags: 0,
                            },
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                release(s, m, buffer)?;
                                return Err(e);
                            }
                        };
                        w64(m, sample, p)?;
                        if let Kind::Reader { pos, .. } =
                            &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                        {
                            *pos = end
                        }
                        Ok(0)
                    }
                    10 => Ok(0),
                    _ => Ok(E_NOTIMPL),
                }
            },
        );
        let s = Arc::clone(&state);
        registry.register_with_status(
            DLL,
            "MFCreateSourceResolver",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.rcx == 0 {
                    return Ok(E_POINTER);
                }
                check(m, a.rcx, 8)?;
                w64(m, a.rcx, 0)?;
                let mut s = s.lock().expect("PCM COM objects");
                if s.objects.len() >= 128 {
                    return Ok(E_OUTOFMEMORY);
                }
                let p = insert(&mut s, m, &resolver, Kind::Resolver)?;
                w64(m, a.rcx, p)?;
                Ok(0)
            },
        );
        registry.register_with_status(
            "mfreadwrite.dll",
            "MFCreateSourceReaderFromMediaSource",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.r8 == 0 {
                    return Ok(E_POINTER);
                }
                check(m, a.r8, 8)?;
                w64(m, a.r8, 0)?;
                if a.rdx != 0 {
                    return Ok(E_NOTIMPL);
                }
                let mut s = state.lock().expect("PCM COM objects");
                let Some(PObj {
                    kind: Kind::Source(wave),
                    ..
                }) = s.objects.get(&a.rcx)
                else {
                    return Ok(E_INVALIDARG);
                };
                if wave.shutdown.load(Ordering::Relaxed) {
                    return Ok(E_SHUTDOWN);
                }
                let wave = Arc::clone(wave);
                if s.objects.len() >= 128 {
                    return Ok(E_OUTOFMEMORY);
                }
                let p = insert(
                    &mut s,
                    m,
                    &reader,
                    Kind::Reader {
                        wave,
                        pos: 0,
                        selected: true,
                    },
                )?;
                w64(m, a.r8, p)?;
                Ok(0)
            },
        );
    }
}
