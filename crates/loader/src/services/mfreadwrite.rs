// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Media Foundation source reader over `xenora-media`, plus the
//! mfplat object model it depends on: IMFMediaBuffer, IMFSample,
//! IMFMediaType and IMFByteStream as guest COM objects.
//!
//! Public layouts come exclusively from the Microsoft Learn documentation of
//! mfobjects.idl, mfidl.idl, mfreadwrite.idl and mfapi.h. Video decodes to
//! 32-bit BGRA frames and AAC/PCM audio to interleaved signed 16-bit PCM
//! through the clean-room `xenora-media` native boundary. Media bytes never
//! leave the synthetic guest VFS contract: URL resolution is clamped to the
//! virtual drives, and the bounded host decode pipeline reads a scratch copy
//! that is deleted after owned decoded samples are cached. No protected content, network
//! input, Xbox title media or commercial codec is admitted.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use xenora_media::native::{NativeAudioFormat, NativeAudioTiming, NativeAvDecoder};

pub(crate) const MOD: &str = "xenora_mfreadwrite.dll";
pub(crate) const MFPLAT: &str = "mfplat.dll";
pub(crate) const E_POINTER: u64 = 0x8000_4003;
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000e;
pub(crate) const MF_E_INVALIDMEDIATYPE: u64 = 0xc00d_36b4;
pub(crate) const MF_E_INVALIDSTREAMNUMBER: u64 = 0xc00d_36b3;
pub(crate) const MF_E_INVALIDREQUEST: u64 = 0xc00d_36b2;
pub(crate) const MF_E_NOT_FOUND: u64 = 0xc00d_36e6;
pub(crate) const MF_E_INVALIDTYPE: u64 = 0xc00d_36bd;
pub(crate) const ERROR_FILE_NOT_FOUND: u64 = 0x8007_0002;
pub(crate) const ERROR_PATH_NOT_FOUND: u64 = 0x8007_0003;
pub(crate) const E_ACCESSDENIED: u64 = 0x8007_0005;
pub(crate) const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
pub(crate) const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
/// IID_IMFAttributes 2cd2d921-c447-44a7-a13c-4adabfc247e3
pub(crate) const IID_ATTRIBUTES: [u8; 16] = [
    0x21, 0xd9, 0xd2, 0x2c, 0x47, 0xc4, 0xa7, 0x44, 0xa1, 0x3c, 0x4a, 0xda, 0xbf, 0xc2, 0x47, 0xe3,
];
/// IID_IMFMediaType 44ae0fa8-ea31-4109-8d2e-4cae4997c555
pub(crate) const IID_MEDIA_TYPE: [u8; 16] = [
    0xa8, 0x0f, 0xae, 0x44, 0x31, 0xea, 0x09, 0x41, 0x8d, 0x2e, 0x4c, 0xae, 0x49, 0x97, 0xc5, 0x55,
];
/// IID_IMFMediaBuffer 045fa593-8799-42b8-bc8d-8968c6453507
pub(crate) const IID_MEDIA_BUFFER: [u8; 16] = [
    0x93, 0xa5, 0x5f, 0x04, 0x99, 0x87, 0xb8, 0x42, 0xbc, 0x8d, 0x89, 0x68, 0xc6, 0x45, 0x35, 0x07,
];
/// IID_IMFSample c40a00f2-b93a-4d80-ae8c-5a1c634f58e4
pub(crate) const IID_SAMPLE: [u8; 16] = [
    0xf2, 0x00, 0x0a, 0xc4, 0x3a, 0xb9, 0x80, 0x4d, 0xae, 0x8c, 0x5a, 0x1c, 0x63, 0x4f, 0x58, 0xe4,
];
/// IID_IMFByteStream ad4c1b00-4bf7-422f-9175-756693d9130d
pub(crate) const IID_BYTE_STREAM: [u8; 16] = [
    0x00, 0x1b, 0x4c, 0xad, 0xf7, 0x4b, 0x2f, 0x42, 0x91, 0x75, 0x75, 0x66, 0x93, 0xd9, 0x13, 0x0d,
];
/// IID_IMFSourceReader 70ae66f2-c809-4e4f-8915-bdcb406b7993
pub(crate) const IID_SOURCE_READER: [u8; 16] = [
    0xf2, 0x66, 0xae, 0x70, 0x09, 0xc8, 0x4f, 0x4e, 0x89, 0x15, 0xbd, 0xcb, 0x40, 0x6b, 0x79, 0x93,
];
/// MF_MT_MAJOR_TYPE 48eba18e-f8c9-4687-bf11-0a74c9f96a8f
pub(crate) const MT_MAJOR: [u8; 16] = [
    0x8e, 0xa1, 0xeb, 0x48, 0xc9, 0xf8, 0x87, 0x46, 0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f,
];
/// MF_MT_SUBTYPE f7e34c9a-42e8-4714-b74b-cb29d72c35e5
pub(crate) const MT_SUBTYPE: [u8; 16] = [
    0x9a, 0x4c, 0xe3, 0xf7, 0xe8, 0x42, 0x14, 0x47, 0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5,
];
/// MFMediaType_Audio 73647561-0000-0010-8000-00aa00389b71
pub(crate) const MEDIA_AUDIO: [u8; 16] = [
    0x61, 0x75, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFMediaType_Video 73646976-0000-0010-8000-00aa00389b71
pub(crate) const MEDIA_VIDEO: [u8; 16] = [
    0x76, 0x69, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFAudioFormat_PCM 00000001-0000-0010-8000-00aa00389b71
pub(crate) const AUDIO_PCM: [u8; 16] = [
    1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFAudioFormat_Float 00000003-0000-0010-8000-00aa00389b71
pub(crate) const AUDIO_FLOAT: [u8; 16] = [
    3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFAudioFormat_AAC 00001610-0000-0010-8000-00aa00389b71
pub(crate) const AUDIO_AAC: [u8; 16] = [
    0x10, 0x16, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFVideoFormat_RGB32 00000016-0000-0010-8000-00aa00389b71
pub(crate) const VIDEO_RGB32: [u8; 16] = [
    0x16, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFVideoFormat_ARGB32 00000015-0000-0010-8000-00aa00389b71
pub(crate) const VIDEO_ARGB32: [u8; 16] = [
    0x15, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MFVideoFormat_H264 34363248-0000-0010-8000-00aa00389b71
pub(crate) const VIDEO_H264: [u8; 16] = [
    0x48, 0x32, 0x36, 0x34, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// MF_MT_FRAME_SIZE 1652c33d-d6b2-4012-b834-72030849a37d — documented public key
pub(crate) const MT_FRAME_SIZE: [u8; 16] = [
    0x3d, 0xc3, 0x52, 0x16, 0xb2, 0xd6, 0x12, 0x40, 0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d,
];
/// MF_MT_FRAME_RATE c459a2e8-3d2c-4e44-b132-fee5156c7bb0 — documented public key
pub(crate) const MT_FRAME_RATE: [u8; 16] = [
    0xe8, 0xa2, 0x59, 0xc4, 0x2c, 0x3d, 0x44, 0x4e, 0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0,
];
/// MF_MT_AUDIO_SAMPLES_PER_SECOND 5faeeae7-0290-4c31-9e8a-c534f68d9dba
pub(crate) const MT_RATE: [u8; 16] = [
    0xe7, 0xea, 0xae, 0x5f, 0x90, 0x02, 0x31, 0x4c, 0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d, 0xba,
];
/// MF_MT_AUDIO_NUM_CHANNELS 37e48bf5-645e-4c5b-89de-ada9e29b696a
pub(crate) const MT_CHANNELS: [u8; 16] = [
    0xf5, 0x8b, 0xe4, 0x37, 0x5e, 0x64, 0x5b, 0x4c, 0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69, 0x6a,
];
/// MF_MT_AUDIO_BITS_PER_SAMPLE f2deb57f-40fa-4764-aa33-ed4f2d1ff669
pub(crate) const MT_BITS: [u8; 16] = [
    0x7f, 0xb5, 0xde, 0xf2, 0xfa, 0x40, 0x64, 0x47, 0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6, 0x69,
];
/// MF_MT_AUDIO_BLOCK_ALIGNMENT 322de230-9eeb-43bd-ab7a-ff412251541d
pub(crate) const MT_ALIGN: [u8; 16] = [
    0x30, 0xe2, 0x2d, 0x32, 0xeb, 0x9e, 0xbd, 0x43, 0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54, 0x1d,
];
/// MF_MT_AUDIO_AVG_BYTES_PER_SECOND 1aab75c8-cfef-451c-ab95-ac034b8e1731
pub(crate) const MT_AVG: [u8; 16] = [
    0xc8, 0x75, 0xab, 0x1a, 0xef, 0xcf, 0x1c, 0x45, 0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17, 0x31,
];
/// MF_MT_ALL_SAMPLES_INDEPENDENT c9173739-5e56-461c-b713-46fb995cb95f
pub(crate) const MT_INDEPENDENT: [u8; 16] = [
    0x39, 0x37, 0x17, 0xc9, 0x56, 0x5e, 0x1c, 0x46, 0xb7, 0x13, 0x46, 0xfb, 0x99, 0x5c, 0xb9, 0x5f,
];
/// MF_PD_DURATION 6c990d33-bb8e-477a-8598-0d5d96fcd88a is the documented
/// presentation duration key; Xenora uses the public blob layout.
pub(crate) const PD_DURATION: [u8; 16] = [
    0x33, 0x0d, 0x99, 0x6c, 0x8e, 0xbb, 0x7a, 0x47, 0x85, 0x98, 0x0d, 0x5d, 0x96, 0xfc, 0xd8, 0x8a,
];
pub(crate) const STREAM_VIDEO: u32 = 0;
pub(crate) const STREAM_AUDIO: u32 = 1;
pub(crate) const READER_FIRST_VIDEO: u32 = 0xffff_fffc;
pub(crate) const READER_FIRST_AUDIO: u32 = 0xffff_fffd;
pub(crate) const READER_ANY: u32 = 0xffff_fffe;
pub(crate) const READERF_ENDOFSTREAM: u32 = 2;
const READER_MEDIASOURCE: u32 = 0xffff_ffff;
const READERF_CURRENTMEDIATYPECHANGED: u32 = 0x20;
const READERF_STREAMTICK: u32 = 0x100;
const MF_E_NO_MORE_TYPES: u64 = 0xc00d_36b9;
const MF_E_BUFFERTOOSMALL: u64 = 0xc00d_36b1;
const MF_E_NO_SAMPLE_TIMESTAMP: u64 = 0xc00d_36c8;
const MF_E_NO_SAMPLE_DURATION: u64 = 0xc00d_36c9;
// The stream set is fixed at open. Type changes are reported on the next
// sample; timestamp discontinuities are reported as source stream ticks.

pub(crate) fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}

pub(crate) fn read_guid(m: &GuestMemory, ptr: u64) -> Result<[u8; 16], ExitReason> {
    let mut g = [0; 16];
    m.read_bytes(ptr, &mut g).map_err(fault)?;
    Ok(g)
}

/// Attribute value in a media type store.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum AttrValue {
    U32(u32),
    U64(u64),
    Guid([u8; 16]),
}

pub(crate) struct MediaTypeStore {
    pub items: BTreeMap<[u8; 16], AttrValue>,
}

/// Owned decoded data stays independent of the native decoder's thread.
#[derive(Clone)]
struct DecodedSample {
    bytes: Vec<u8>,
    presentation: u64,
    duration: u64,
    audio_timing: Option<NativeAudioTiming>,
}

pub(crate) struct ReaderCore {
    duration: u64,
    width: u64,
    height: u64,
    frame_rate: Option<(u32, u32)>,
    native_audio: Option<NativeAudioFormat>,
    rate: u32,
    channels: u32,
    video: Vec<DecodedSample>,
    audio: Vec<DecodedSample>,
    video_position: usize,
    audio_position: usize,
    audio_offset_frames: usize,
    video_next_time: Option<u64>,
    audio_next_time: Option<u64>,
    video_selected: bool,
    audio_selected: bool,
    video_subtype: [u8; 16],
    audio_subtype: [u8; 16],
    video_changed: bool,
    audio_changed: bool,
}

pub(crate) enum ObjectKind {
    Buffer {
        data: u64,
        max: u32,
        len: u32,
        locks: u32,
    },
    Sample {
        items: BTreeMap<[u8; 16], AttrValue>,
        buffers: Vec<u64>,
        time: Option<i64>,
        duration: Option<i64>,
    },
    MediaType(MediaTypeStore),
    ByteStream {
        bytes: Vec<u8>,
        position: u64,
        closed: bool,
    },
    Reader(Box<ReaderCore>),
}

pub(crate) struct MfObject {
    pub refs: u32,
    pub kind: ObjectKind,
}

#[derive(Default)]
pub(crate) struct MfState {
    pub objects: BTreeMap<u64, MfObject>,
    /// vtable method addresses per object type, filled at registration.
    pub tables: ObjectTables,
}

#[derive(Default)]
pub(crate) struct ObjectTables {
    pub buffer: Vec<u64>,
    pub sample: Vec<u64>,
    pub media_type: Vec<u64>,
    pub byte_stream: Vec<u64>,
    pub reader: Vec<u64>,
}

pub(crate) type Shared = Arc<Mutex<MfState>>;

pub(crate) fn alloc_object(m: &mut GuestMemory, methods: &[u64]) -> Result<u64, ExitReason> {
    let p = m
        .map_heap_allocation(PROCESS_HEAP, 8 + methods.len() * 8)
        .map_err(fault)?;
    let mut bytes = Vec::with_capacity(8 + methods.len() * 8);
    bytes.extend((p + 8).to_le_bytes());
    for method in methods {
        bytes.extend(method.to_le_bytes());
    }
    if let Err(e) = m.write_bytes(p, &bytes) {
        m.release_heap_allocation(PROCESS_HEAP, p);
        return Err(fault(e));
    }
    Ok(p)
}

pub(crate) fn insert_object(
    s: &mut MfState,
    m: &mut GuestMemory,
    table: &[u64],
    kind: ObjectKind,
) -> Result<u64, ExitReason> {
    if s.objects.len() >= 256 {
        return Err(LIMIT);
    }
    let p = alloc_object(m, table)?;
    s.objects.insert(p, MfObject { refs: 1, kind });
    Ok(p)
}

pub(crate) fn add_ref(s: &mut MfState, p: u64) -> Result<u64, ExitReason> {
    let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
    o.refs = o.refs.checked_add(1).ok_or(LIMIT)?;
    Ok(u64::from(o.refs))
}

fn drop_payload(s: &mut MfState, m: &mut GuestMemory, kind: ObjectKind) -> Result<(), ExitReason> {
    match kind {
        ObjectKind::Sample { buffers, .. } => {
            for buffer in buffers {
                release(s, m, buffer)?;
            }
        }
        ObjectKind::Buffer { data, .. } => {
            if !m.release_heap_allocation(PROCESS_HEAP, data) {
                return Err(LIMIT);
            }
        }
        ObjectKind::Reader(_) => {}
        ObjectKind::MediaType(_) | ObjectKind::ByteStream { .. } => {}
    }
    Ok(())
}

pub(crate) fn release(s: &mut MfState, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
    let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
    o.refs = o.refs.checked_sub(1).ok_or(LIMIT)?;
    let left = o.refs;
    if left == 0 {
        let o = s.objects.remove(&p).ok_or(LIMIT)?;
        drop_payload(s, m, o.kind)?;
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(LIMIT);
        }
    }
    Ok(u64::from(left))
}

pub(crate) fn query_interface(
    s: &mut MfState,
    m: &mut GuestMemory,
    p: u64,
    id: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    if out == 0 || id == 0 {
        return Ok(E_POINTER);
    }
    check(m, out, 8)?;
    m.write_u64(out, 0).map_err(fault)?;
    let id = read_guid(m, id)?;
    let expected: &[&[u8; 16]] = match &s.objects.get(&p).ok_or(LIMIT)?.kind {
        ObjectKind::Buffer { .. } => &[&IID_MEDIA_BUFFER],
        ObjectKind::Sample { .. } => &[&IID_SAMPLE, &IID_ATTRIBUTES],
        ObjectKind::MediaType(_) => &[&IID_MEDIA_TYPE, &IID_ATTRIBUTES],
        ObjectKind::ByteStream { .. } => &[&IID_BYTE_STREAM],
        ObjectKind::Reader(_) => &[&IID_SOURCE_READER],
    };
    if id != UNKNOWN && !expected.iter().any(|iface| **iface == id) {
        return Ok(E_NOINTERFACE);
    }
    add_ref(s, p)?;
    m.write_u64(out, p).map_err(fault)?;
    Ok(0)
}

pub(crate) fn check(m: &GuestMemory, p: u64, n: usize) -> Result<(), ExitReason> {
    m.validate_access(p, n, "write").map_err(fault)
}

pub(crate) fn w32(m: &mut GuestMemory, p: u64, v: u32) -> Result<(), ExitReason> {
    if p != 0 {
        m.write_u32(p, v).map_err(fault)?;
    }
    Ok(())
}

pub(crate) fn w64(m: &mut GuestMemory, p: u64, v: u64) -> Result<(), ExitReason> {
    if p != 0 {
        m.write_u64(p, v).map_err(fault)?;
    }
    Ok(())
}

/// Reads one NUL-terminated UTF-16 guest string, strictly validated.
pub(crate) fn wide_string(m: &GuestMemory, p: u64) -> Result<Option<Vec<u16>>, ExitReason> {
    if p == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for i in 0..4096u64 {
        let at = p.checked_add(i * 2).ok_or(LIMIT)?;
        let mut b = [0; 2];
        if m.read_bytes(at, &mut b).is_err() {
            return Err(LIMIT);
        }
        let unit = u16::from_le_bytes(b);
        if unit == 0 {
            return Ok(Some(units));
        }
        units.push(unit);
    }
    Err(LIMIT)
}

/// IMFMediaBuffer methods, slots 3..=7 after the IUnknown triple.
fn buffer_method(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
    slot: usize,
) -> Result<u64, ExitReason> {
    let ObjectKind::Buffer {
        data,
        max,
        len,
        locks,
    } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
    else {
        return Err(LIMIT);
    };
    match slot {
        3 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            check(m, a.rdx, 8)?;
            if a.r8 != 0 {
                check(m, a.r8, 4)?;
            }
            if a.r9 != 0 {
                check(m, a.r9, 4)?;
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
                return Ok(MF_E_INVALIDREQUEST);
            }
            *locks -= 1;
            Ok(0)
        }
        5 | 7 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            w32(m, a.rdx, if slot == 5 { *len } else { *max })?;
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
}

/// IMFSample methods at slots 33..=46 after IUnknown + IMFAttributes.
fn sample_method(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
    slot: usize,
) -> Result<u64, ExitReason> {
    if slot < 33 {
        if !matches!(
            s.objects.get(&a.rcx).map(|o| &o.kind),
            Some(ObjectKind::Sample { .. })
        ) {
            return Err(LIMIT);
        }
        return media_type_method(s, a, m, slot);
    }
    // Read the sample fields; buffer list cloned for operations that nest.
    let (mut buffers, time, duration) = match &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind {
        ObjectKind::Sample {
            buffers,
            time,
            duration,
            ..
        } => (buffers.clone(), *time, *duration),
        _ => return Err(LIMIT),
    };
    match slot {
        33 | 35 | 37 | 39 | 45 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            match slot {
                33 => w32(m, a.rdx, 0)?,
                35 => {
                    let Some(time) = time else {
                        return Ok(MF_E_NO_SAMPLE_TIMESTAMP);
                    };
                    w64(m, a.rdx, time as u64)?;
                }
                37 => {
                    let Some(duration) = duration else {
                        return Ok(MF_E_NO_SAMPLE_DURATION);
                    };
                    w64(m, a.rdx, duration as u64)?;
                }
                39 => w32(m, a.rdx, buffers.len() as u32)?,
                _ => {
                    let mut total = 0u32;
                    for b in &buffers {
                        let ObjectKind::Buffer { len, .. } = &s.objects.get(b).ok_or(LIMIT)?.kind
                        else {
                            return Err(LIMIT);
                        };
                        total = total.checked_add(*len).ok_or(LIMIT)?;
                    }
                    w32(m, a.rdx, total)?;
                }
            }
            Ok(0)
        }
        34 | 36 | 38 => {
            if let ObjectKind::Sample { time, duration, .. } =
                &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            {
                match slot {
                    // Public sample flags are reserved and must be zero.
                    34 if a.rdx as u32 != 0 => return Ok(E_INVALIDARG),
                    34 => {}
                    36 => *time = Some(a.rdx as i64),
                    _ => *duration = Some(a.rdx as i64),
                }
            }
            Ok(0)
        }
        40 => {
            // GetBufferByIndex(index, out)
            let index = a.rdx as u32 as usize;
            let out = a.r8;
            if out == 0 {
                return Ok(E_POINTER);
            }
            check(m, out, 8)?;
            m.write_u64(out, 0).map_err(fault)?;
            let Some(&b) = buffers.get(index) else {
                return Ok(E_INVALIDARG);
            };
            add_ref(s, b)?;
            m.write_u64(out, b).map_err(fault)?;
            Ok(0)
        }
        41 => {
            // ConvertToContiguousBuffer(out).
            let out = a.rdx;
            if out == 0 {
                return Ok(E_POINTER);
            }
            check(m, out, 8)?;
            m.write_u64(out, 0).map_err(fault)?;
            if buffers.is_empty() {
                return Ok(0x8000_ffff);
            }
            if buffers.len() > 1 {
                let Some(payload) = collect_buffers(s, m, &buffers, 64 * 1024 * 1024)? else {
                    return Ok(E_OUTOFMEMORY);
                };
                let b = allocate_buffer(s, m, &payload)?;
                let ObjectKind::Sample {
                    buffers: target, ..
                } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                else {
                    return Err(LIMIT);
                };
                let old = std::mem::replace(target, vec![b]);
                for previous in old {
                    release(s, m, previous)?;
                }
                buffers = vec![b];
            }
            let b = buffers[0];
            add_ref(s, b)?;
            m.write_u64(out, b).map_err(fault)?;
            Ok(0)
        }
        42 => {
            // AddBuffer(buffer)
            let b = a.rdx;
            if !matches!(
                s.objects.get(&b).map(|o| &o.kind),
                Some(ObjectKind::Buffer { .. })
            ) {
                return Ok(E_INVALIDARG);
            }
            if buffers.len() >= 16 {
                return Ok(E_OUTOFMEMORY);
            }
            add_ref(s, b)?;
            buffers.push(b);
            if let ObjectKind::Sample {
                buffers: target, ..
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            {
                *target = buffers;
            }
            Ok(0)
        }
        43 => {
            // RemoveBufferByIndex(index)
            let index = a.rdx as u32 as usize;
            if index >= buffers.len() {
                return Ok(E_INVALIDARG);
            }
            let b = buffers.remove(index);
            if let ObjectKind::Sample {
                buffers: target, ..
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            {
                *target = buffers;
            }
            release(s, m, b)?;
            Ok(0)
        }
        44 => {
            // RemoveAllBuffers
            if let ObjectKind::Sample {
                buffers: target, ..
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            {
                buffers = std::mem::take(target);
            }
            for b in buffers {
                release(s, m, b)?;
            }
            Ok(0)
        }
        46 => {
            // CopyToBuffer(buffer): concatenated payload must fit the target.
            let b = a.rdx;
            let (dest_data, dest_max) = match s.objects.get(&b).map(|o| &o.kind) {
                Some(ObjectKind::Buffer { data, max, .. }) => (*data, *max),
                _ => return Ok(E_INVALIDARG),
            };
            let Some(payload) = collect_buffers(s, m, &buffers, dest_max as usize)? else {
                return Ok(MF_E_BUFFERTOOSMALL);
            };
            m.write_bytes(dest_data, &payload).map_err(fault)?;
            if let ObjectKind::Buffer { len, .. } = &mut s.objects.get_mut(&b).ok_or(LIMIT)?.kind {
                *len = payload.len() as u32;
            }
            Ok(0)
        }
        _ => Ok(E_NOTIMPL),
    }
}

/// Snapshot every source buffer before modifying a destination, including when
/// the destination is itself one of the sources.
fn collect_buffers(
    s: &MfState,
    m: &GuestMemory,
    buffers: &[u64],
    limit: usize,
) -> Result<Option<Vec<u8>>, ExitReason> {
    let mut length = 0usize;
    for b in buffers {
        let ObjectKind::Buffer { len, .. } = &s.objects.get(b).ok_or(LIMIT)?.kind else {
            return Err(LIMIT);
        };
        length = length.checked_add(*len as usize).ok_or(LIMIT)?;
        if length > limit {
            return Ok(None);
        }
    }
    let mut payload = vec![0; length];
    let mut offset = 0;
    for b in buffers {
        let ObjectKind::Buffer { data, len, .. } = &s.objects.get(b).ok_or(LIMIT)?.kind else {
            return Err(LIMIT);
        };
        let end = offset + *len as usize;
        m.read_bytes(*data, &mut payload[offset..end])
            .map_err(fault)?;
        offset = end;
    }
    Ok(Some(payload))
}

fn allocate_buffer(
    s: &mut MfState,
    m: &mut GuestMemory,
    payload: &[u8],
) -> Result<u64, ExitReason> {
    let data = m
        .map_heap_allocation(PROCESS_HEAP, payload.len().max(1))
        .map_err(fault)?;
    if let Err(error) = m.write_bytes(data, payload) {
        m.release_heap_allocation(PROCESS_HEAP, data);
        return Err(fault(error));
    }
    let table = s.tables.buffer.clone();
    let len = payload.len() as u32;
    match insert_object(
        s,
        m,
        &table,
        ObjectKind::Buffer {
            data,
            max: len,
            len,
            locks: 0,
        },
    ) {
        Ok(p) => Ok(p),
        Err(error) => {
            m.release_heap_allocation(PROCESS_HEAP, data);
            Err(error)
        }
    }
}

fn media_store_items(s: &mut MfState, p: u64) -> Option<&mut BTreeMap<[u8; 16], AttrValue>> {
    match &mut s.objects.get_mut(&p)?.kind {
        ObjectKind::MediaType(store) => Some(&mut store.items),
        ObjectKind::Sample { items, .. } => Some(items),
        _ => None,
    }
}

/// IMFMediaType attribute accessors: GetUINT32/GetUINT64/GetGUID plus
/// SetUINT32/SetUINT64/SetGUID, store counts and item enumeration. Slot
/// layout follows the public IMFAttributes order.
fn media_type_method(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
    slot: usize,
) -> Result<u64, ExitReason> {
    match slot {
        4 => {
            if a.rdx == 0 || a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = read_guid(m, a.rdx)?;
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            let Some(value) = items.get(&key) else {
                return Ok(MF_E_NOT_FOUND);
            };
            let kind = match value {
                AttrValue::U32(_) => 19,
                AttrValue::U64(_) => 21,
                AttrValue::Guid(_) => 72,
            };
            w32(m, a.r8, kind)?;
            Ok(0)
        }
        32 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let source = media_store_items(s, a.rcx).ok_or(LIMIT)?.clone();
            let Some(target) = media_store_items(s, a.rdx) else {
                return Ok(E_NOTIMPL);
            };
            if target.len()
                + source
                    .keys()
                    .filter(|key| !target.contains_key(*key))
                    .count()
                > 256
            {
                return Ok(E_OUTOFMEMORY);
            }
            target.extend(source);
            Ok(0)
        }
        7 | 8 | 10 => {
            // getters: (key, out)
            if a.r8 == 0 || a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let key = read_guid(m, a.rdx)?;
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            let Some(v) = items.get(&key) else {
                return Ok(MF_E_NOT_FOUND);
            };
            let ok = match (slot, v) {
                (7, AttrValue::U32(x)) => m.write_u32(a.r8, *x).map_err(fault).map(|_| true)?,
                (8, AttrValue::U64(x)) => m.write_u64(a.r8, *x).map_err(fault).map(|_| true)?,
                (10, AttrValue::Guid(x)) => m.write_bytes(a.r8, x).map_err(fault).map(|_| true)?,
                _ => false,
            };
            Ok(if ok { 0 } else { MF_E_INVALIDTYPE })
        }
        21 | 22 | 24 => {
            // setters: (key, value-or-ptr)
            if a.rdx == 0 || (slot == 24 && a.r8 == 0) {
                return Ok(E_POINTER);
            }
            let key = read_guid(m, a.rdx)?;
            let value = match slot {
                21 => AttrValue::U32(a.r8 as u32),
                22 => AttrValue::U64(a.r8),
                _ => AttrValue::Guid(read_guid(m, a.r8)?),
            };
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            if !items.contains_key(&key) && items.len() >= 256 {
                return Ok(E_OUTOFMEMORY);
            }
            items.insert(key, value);
            Ok(0)
        }
        30 => {
            // GetCount(out)
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            w32(m, a.rdx, items.len() as u32)?;
            Ok(0)
        }
        31 => {
            // GetItemByIndex(index, key-out, propvariant): only key-only form.
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            if a.r9 != 0 {
                return Ok(E_NOTIMPL);
            }
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            let Some((key, _)) = items.iter().nth(a.rdx as u32 as usize) else {
                return Ok(E_INVALIDARG);
            };
            let key = *key;
            m.write_bytes(a.r8, &key).map_err(fault)?;
            Ok(0)
        }
        33 => {
            // GetMajorType(out)
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            let Some(AttrValue::Guid(major)) = items.get(&MT_MAJOR) else {
                return Ok(MF_E_NOT_FOUND);
            };
            let major = *major;
            m.write_bytes(a.rdx, &major).map_err(fault)?;
            Ok(0)
        }
        34 => {
            // IsCompressedFormat(out-bool32)
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            let compressed = matches!(items.get(&MT_SUBTYPE), Some(AttrValue::Guid(g)) if *g == VIDEO_H264 || *g == AUDIO_AAC);
            w32(m, a.rdx, u32::from(compressed))?;
            Ok(0)
        }
        20 => {
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            items.clear();
            Ok(0)
        }
        19 => {
            let key = read_guid(m, a.rdx)?;
            let items = media_store_items(s, a.rcx).ok_or(LIMIT)?;
            items.remove(&key);
            Ok(0)
        }
        _ => Ok(E_NOTIMPL),
    }
}

/// IMFByteStream methods over a bounded in-memory snapshot, slots 3..=17.
fn byte_stream_method(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
    slot: usize,
) -> Result<u64, ExitReason> {
    match slot {
        3 => {
            // GetCapabilities(out): a read-only, seekable file snapshot.
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            if !matches!(
                s.objects.get(&a.rcx).map(|o| &o.kind),
                Some(ObjectKind::ByteStream { closed: false, .. })
            ) {
                return Ok(MF_E_INVALIDREQUEST);
            }
            w32(m, a.rdx, 0x1 | 0x4)?;
            Ok(0)
        }
        4 | 6 | 8 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let ObjectKind::ByteStream {
                bytes,
                position,
                closed,
            } = &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind
            else {
                return Err(LIMIT);
            };
            if *closed {
                return Ok(MF_E_INVALIDREQUEST);
            }
            let v = match slot {
                4 => bytes.len() as u64,
                6 => *position,
                _ => u64::from(*position >= bytes.len() as u64),
            };
            if slot == 8 {
                w32(m, a.rdx, v as u32)?;
            } else {
                w64(m, a.rdx, v)?;
            }
            Ok(0)
        }
        5 | 7 => {
            // SetLength / SetCurrentPosition
            let ObjectKind::ByteStream {
                bytes,
                position,
                closed,
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            else {
                return Err(LIMIT);
            };
            if *closed {
                return Ok(MF_E_INVALIDREQUEST);
            }
            match slot {
                5 => return Ok(E_ACCESSDENIED),
                _ => {
                    if a.rdx > bytes.len() as u64 {
                        return Ok(E_INVALIDARG);
                    }
                    *position = a.rdx;
                }
            }
            Ok(0)
        }
        9 => {
            // Read(out, count, read-out)
            let out = a.rdx;
            let count = a.r8 as u32 as usize;
            let read_out = a.r9;
            if out == 0 || read_out == 0 {
                return Ok(E_POINTER);
            }
            check(m, read_out, 4)?;
            if count > 16 * 1024 * 1024 {
                return Ok(E_INVALIDARG);
            }
            check(m, out, count.max(1))?;
            let ObjectKind::ByteStream {
                bytes,
                position,
                closed,
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            else {
                return Err(LIMIT);
            };
            if *closed {
                return Ok(MF_E_INVALIDREQUEST);
            }
            let start = *position as usize;
            let available = bytes.len().saturating_sub(start);
            let amount = available.min(count);
            let chunk: Vec<u8> = bytes[start..start + amount].to_vec();
            m.write_bytes(out, &chunk).map_err(fault)?;
            *position += amount as u64;
            w32(m, read_out, amount as u32)?;
            Ok(0)
        }
        15 => {
            let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            if out != 0 {
                check(m, out, 8)?;
            }
            if a.r9 as u32 & !1 != 0 {
                return Ok(E_INVALIDARG);
            }
            let ObjectKind::ByteStream {
                bytes,
                position,
                closed,
            } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            else {
                return Err(LIMIT);
            };
            if *closed {
                return Ok(MF_E_INVALIDREQUEST);
            }
            let base = match a.rdx as u32 {
                0 => 0i128,
                1 => i128::from(*position),
                _ => return Ok(E_INVALIDARG),
            };
            let next = base + i128::from(a.r8 as i64);
            if next < 0 || next > bytes.len() as i128 {
                return Ok(E_INVALIDARG);
            }
            *position = next as u64;
            w64(m, out, *position)?;
            Ok(0)
        }
        16 | 17 => {
            let ObjectKind::ByteStream { closed, .. } =
                &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
            else {
                return Err(LIMIT);
            };
            if slot == 17 {
                *closed = true;
            } else if *closed {
                return Ok(MF_E_INVALIDREQUEST);
            }
            Ok(0)
        }
        12 => Ok(E_ACCESSDENIED),
        _ => Ok(E_NOTIMPL),
    }
}

fn stream_index(index: u32, core: &ReaderCore) -> Option<u32> {
    match index {
        STREAM_VIDEO => Some(STREAM_VIDEO),
        STREAM_AUDIO if !core.audio.is_empty() => Some(STREAM_AUDIO),
        READER_FIRST_VIDEO => Some(STREAM_VIDEO),
        READER_FIRST_AUDIO if !core.audio.is_empty() => Some(STREAM_AUDIO),
        _ => None,
    }
}

/// Builds the attribute items describing the current decoded output format
/// of one stream. Video output is 32-bit RGB (the decoded BGRA payload is the
/// MFVideoFormat_RGB32 memory layout), audio is interleaved PCM16.
pub(crate) fn stream_type_items(
    core: &ReaderCore,
    stream: u32,
    native: bool,
) -> BTreeMap<[u8; 16], AttrValue> {
    let mut items = BTreeMap::new();
    if stream == STREAM_VIDEO {
        items.insert(MT_MAJOR, AttrValue::Guid(MEDIA_VIDEO));
        items.insert(
            MT_SUBTYPE,
            AttrValue::Guid(if native {
                VIDEO_H264
            } else {
                core.video_subtype
            }),
        );
        items.insert(
            MT_FRAME_SIZE,
            AttrValue::U64((core.width << 32) | core.height),
        );
        if let Some((numerator, denominator)) = core.frame_rate {
            items.insert(
                MT_FRAME_RATE,
                AttrValue::U64((u64::from(numerator) << 32) | u64::from(denominator)),
            );
        }
        if !native {
            items.insert(MT_INDEPENDENT, AttrValue::U32(1));
        }
    } else {
        items.insert(MT_MAJOR, AttrValue::Guid(MEDIA_AUDIO));
        if native {
            match core.native_audio.as_ref() {
                Some(NativeAudioFormat::Aac) => {
                    items.insert(MT_SUBTYPE, AttrValue::Guid(AUDIO_AAC));
                }
                Some(NativeAudioFormat::Pcm {
                    bits_per_sample,
                    float,
                }) => {
                    let bits = *bits_per_sample;
                    let block = core.channels * bits.div_ceil(8);
                    items.insert(
                        MT_SUBTYPE,
                        AttrValue::Guid(if *float { AUDIO_FLOAT } else { AUDIO_PCM }),
                    );
                    items.insert(MT_BITS, AttrValue::U32(bits));
                    items.insert(MT_ALIGN, AttrValue::U32(block));
                    items.insert(MT_AVG, AttrValue::U32(core.rate * block));
                    items.insert(MT_INDEPENDENT, AttrValue::U32(1));
                }
                None => {}
            }
        } else {
            let bytes = if core.audio_subtype == AUDIO_FLOAT {
                4
            } else {
                2
            };
            items.insert(MT_SUBTYPE, AttrValue::Guid(core.audio_subtype));
            items.insert(MT_BITS, AttrValue::U32(bytes * 8));
            items.insert(MT_ALIGN, AttrValue::U32(core.channels * bytes));
            items.insert(MT_AVG, AttrValue::U32(core.rate * core.channels * bytes));
            items.insert(MT_INDEPENDENT, AttrValue::U32(1));
        }
        items.insert(MT_RATE, AttrValue::U32(core.rate));
        items.insert(MT_CHANNELS, AttrValue::U32(core.channels));
    }
    items
}

fn make_media_type(
    s: &mut MfState,
    m: &mut GuestMemory,
    items: BTreeMap<[u8; 16], AttrValue>,
) -> Result<u64, ExitReason> {
    let table = s.tables.media_type.clone();
    insert_object(
        s,
        m,
        &table,
        ObjectKind::MediaType(MediaTypeStore { items }),
    )
}

/// IMFSourceReader methods, slots 3..=12 after IUnknown.
fn reader_method(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
    slot: usize,
) -> Result<u64, ExitReason> {
    // Validate the object identity once.
    if !matches!(
        s.objects.get(&a.rcx).map(|o| &o.kind),
        Some(ObjectKind::Reader(_))
    ) {
        return Err(LIMIT);
    }
    let index = a.rdx as u32;
    match slot {
        3 => {
            // GetStreamSelection(index, out)
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let core = reader_core(s, a.rcx)?;
            let Some(stream) = stream_index(index, core) else {
                return Ok(MF_E_INVALIDSTREAMNUMBER);
            };
            let selected = if stream == STREAM_VIDEO {
                core.video_selected
            } else {
                core.audio_selected
            };
            w32(m, a.r8, u32::from(selected))?;
            Ok(0)
        }
        4 => {
            // SetStreamSelection(index, bool)
            let core = reader_core_mut(s, a.rcx)?;
            let value = a.r8 as u32 != 0;
            if index == READER_ANY {
                core.video_selected = value;
                core.audio_selected = value && !core.audio.is_empty();
                return Ok(0);
            }
            let Some(stream) = stream_index(index, core) else {
                return Ok(MF_E_INVALIDSTREAMNUMBER);
            };
            if stream == STREAM_VIDEO {
                core.video_selected = value;
            } else {
                core.audio_selected = value;
            }
            Ok(0)
        }
        5 => {
            // GetNativeMediaType(index, type-index, out)
            let out = a.r9;
            if out == 0 {
                return Ok(E_POINTER);
            }
            check(m, out, 8)?;
            m.write_u64(out, 0).map_err(fault)?;
            if a.r8 as u32 != 0 {
                return Ok(MF_E_NO_MORE_TYPES);
            }
            let items = {
                let core = reader_core(s, a.rcx)?;
                let Some(stream) = stream_index(index, core) else {
                    return Ok(MF_E_INVALIDSTREAMNUMBER);
                };
                if stream == STREAM_AUDIO && core.native_audio.is_none() {
                    return Ok(MF_E_INVALIDMEDIATYPE);
                }
                stream_type_items(core, stream, true)
            };
            let p = make_media_type(s, m, items)?;
            m.write_u64(out, p).map_err(fault)?;
            Ok(0)
        }
        6 => {
            // GetCurrentMediaType(index, out)
            let out = a.r8;
            if out == 0 {
                return Ok(E_POINTER);
            }
            check(m, out, 8)?;
            m.write_u64(out, 0).map_err(fault)?;
            let items = {
                let core = reader_core(s, a.rcx)?;
                let Some(stream) = stream_index(index, core) else {
                    return Ok(MF_E_INVALIDSTREAMNUMBER);
                };
                stream_type_items(core, stream, false)
            };
            let p = make_media_type(s, m, items)?;
            m.write_u64(out, p).map_err(fault)?;
            Ok(0)
        }
        7 => {
            if a.r8 != 0 {
                return Ok(E_INVALIDARG);
            }
            if a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let Some(MfObject {
                kind: ObjectKind::MediaType(store),
                ..
            }) = s.objects.get(&a.r9)
            else {
                return Ok(MF_E_INVALIDMEDIATYPE);
            };
            let items = store.items.clone();
            negotiate(s, a.rcx, index, &items)
        }
        8 => {
            // SetCurrentPosition(guid-format, propvariant)
            if a.rdx == 0 || a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let format = read_guid(m, a.rdx)?;
            // GUID_NULL is the all-zero time format: hundred-nanosecond units.
            if format != [0; 16] {
                return Ok(MF_E_INVALIDMEDIATYPE);
            }
            // PROPVARIANT: VT_I8 (20) at offset 0, 8-byte value at offset 8.
            let mut vt = [0; 2];
            m.read_bytes(a.r8, &mut vt).map_err(fault)?;
            if u16::from_le_bytes(vt) != 20 {
                return Ok(MF_E_INVALIDMEDIATYPE);
            }
            let target = m.read_u64(a.r8 + 8).map_err(fault)? as i64;
            if target < 0 {
                return Ok(E_INVALIDARG);
            }
            let target = target as u64;
            let core = reader_core_mut(s, a.rcx)?;
            if target > core.duration {
                return Ok(E_INVALIDARG);
            }
            core.video_position = core
                .video
                .partition_point(|sample| sample.presentation < target);
            // Find the first packet containing a PCM frame at or after target.
            // Frame indexing uses an exact rational conversion in 100ns units.
            core.audio_position = core.audio.len();
            core.audio_offset_frames = 0;
            core.video_next_time = None;
            core.audio_next_time = None;
            for (position, sample) in core.audio.iter().enumerate() {
                let offset = sample
                    .audio_timing
                    .expect("decoded PCM timing")
                    .frame_at_or_after(target);
                if offset < sample.bytes.len() / (core.channels as usize * 2) {
                    core.audio_position = position;
                    core.audio_offset_frames = offset;
                    break;
                }
            }
            Ok(0)
        }
        9 => read_sample(s, a, m),
        10 => {
            // Flush(index): bounded synchronous decode has no pending output.
            let core = reader_core(s, a.rcx)?;
            if stream_index(index, core).is_none() && index != READER_ANY {
                return Ok(MF_E_INVALIDSTREAMNUMBER);
            }
            Ok(0)
        }
        12 => {
            // GetPresentationAttribute(DWORD stream-index, key, out-propvariant)
            if a.r8 == 0 || a.r9 == 0 {
                return Ok(E_POINTER);
            }
            if index != READER_MEDIASOURCE {
                return Ok(MF_E_INVALIDSTREAMNUMBER);
            }
            let key = read_guid(m, a.r8)?;
            if key != PD_DURATION {
                return Ok(MF_E_NOT_FOUND);
            }
            check(m, a.r9, 24)?;
            let core = reader_core(s, a.rcx)?;
            let duration = core.duration;
            // PROPVARIANT VT_UI8 (21): type at 0, value at offset 8.
            m.write_u16(a.r9, 21).map_err(fault)?;
            m.write_bytes(a.r9 + 2, &[0; 6]).map_err(fault)?;
            m.write_u64(a.r9 + 8, duration).map_err(fault)?;
            m.write_bytes(a.r9 + 16, &[0; 8]).map_err(fault)?;
            Ok(0)
        }
        _ => Ok(E_NOTIMPL),
    }
}

fn reader_core(s: &MfState, p: u64) -> Result<&ReaderCore, ExitReason> {
    match &s.objects.get(&p).ok_or(LIMIT)?.kind {
        ObjectKind::Reader(core) => Ok(core),
        _ => Err(LIMIT),
    }
}

fn reader_core_mut(s: &mut MfState, p: u64) -> Result<&mut ReaderCore, ExitReason> {
    match &mut s.objects.get_mut(&p).ok_or(LIMIT)?.kind {
        ObjectKind::Reader(core) => Ok(core),
        _ => Err(LIMIT),
    }
}

fn audio_presentation(sample: &DecodedSample, offset: usize) -> u64 {
    sample
        .audio_timing
        .expect("decoded PCM timing")
        .time_at_frame(offset)
        .expect("validated bounded PCM timestamp")
}

/// Media timestamps truncate fractional 100ns units. A one-unit difference
/// at a contiguous sample boundary does not represent a source gap.
fn stream_event_time(presentation: u64, expected: Option<u64>) -> u64 {
    match expected {
        Some(end) if presentation > end.saturating_add(1) => end,
        _ => presentation,
    }
}

fn read_sample(
    s: &mut MfState,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let index = a.rdx as u32;
    let control = a.r8 as u32;
    let out_stream = a.r9;
    let flags_out = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let time_out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let sample_out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    if control != 0 {
        return Ok(E_NOTIMPL);
    }
    if flags_out == 0 || sample_out == 0 {
        return Ok(E_POINTER);
    }
    check(m, flags_out, 4)?;
    check(m, sample_out, 8)?;
    if out_stream != 0 {
        check(m, out_stream, 4)?;
    }
    if time_out != 0 {
        check(m, time_out, 8)?;
    }
    w32(m, out_stream, 0)?;
    w32(m, flags_out, 0)?;
    w64(m, time_out, 0)?;
    m.write_u64(sample_out, 0).map_err(fault)?;
    // ANY picks the earliest available presentation timestamp. Exhausted
    // tracks are excluded while another selected track can still deliver.
    let (stream, sample, changed, subtype, frame_offset, audio_rate, audio_channels, expected_time) = {
        let core = reader_core(s, a.rcx)?;
        let video = core
            .video
            .get(core.video_position)
            .filter(|_| core.video_selected);
        let audio = core
            .audio
            .get(core.audio_position)
            .filter(|_| core.audio_selected);
        let stream = if index == READER_ANY {
            match (video, audio) {
                (Some(v), Some(a))
                    if stream_event_time(
                        audio_presentation(a, core.audio_offset_frames),
                        core.audio_next_time,
                    ) < stream_event_time(v.presentation, core.video_next_time) =>
                {
                    STREAM_AUDIO
                }
                (Some(_), _) => STREAM_VIDEO,
                (_, Some(_)) => STREAM_AUDIO,
                _ if core.video_selected => STREAM_VIDEO,
                _ if core.audio_selected => STREAM_AUDIO,
                _ => return Ok(MF_E_INVALIDREQUEST),
            }
        } else {
            let Some(stream) = stream_index(index, core) else {
                return Ok(MF_E_INVALIDSTREAMNUMBER);
            };
            stream
        };
        match stream {
            STREAM_VIDEO if core.video_selected => (
                stream,
                video,
                core.video_changed,
                core.video_subtype,
                0,
                0,
                0,
                core.video_next_time,
            ),
            STREAM_AUDIO if core.audio_selected => (
                stream,
                audio,
                core.audio_changed,
                core.audio_subtype,
                core.audio_offset_frames,
                core.rate,
                core.channels,
                core.audio_next_time,
            ),
            _ => return Ok(MF_E_INVALIDREQUEST),
        }
    };
    let Some(sample) = sample else {
        w32(m, flags_out, READERF_ENDOFSTREAM)?;
        w32(m, out_stream, stream)?;
        return Ok(0);
    };
    let presentation = if stream == STREAM_AUDIO {
        audio_presentation(sample, frame_offset)
    } else {
        sample.presentation
    };
    let event_time = stream_event_time(presentation, expected_time);
    if event_time < presentation {
        let core = reader_core_mut(s, a.rcx)?;
        if stream == STREAM_VIDEO {
            core.video_next_time = Some(presentation);
        } else {
            core.audio_next_time = Some(presentation);
        }
        w32(m, out_stream, stream)?;
        w32(m, flags_out, READERF_STREAMTICK)?;
        w64(m, time_out, event_time)?;
        return Ok(0);
    }
    let duration = if stream == STREAM_AUDIO {
        let frames = sample.bytes.len() / (audio_channels as usize * 2) - frame_offset;
        frames as u64 * 10_000_000 / u64::from(audio_rate)
    } else {
        sample.duration
    };
    let end = presentation.checked_add(duration).ok_or(LIMIT)?;
    let mut payload = sample.bytes[frame_offset * audio_channels as usize * 2..].to_vec();
    let (time, duration) = match (i64::try_from(presentation), i64::try_from(duration)) {
        (Ok(time), Ok(duration)) => (time, duration),
        _ => return Ok(E_INVALIDARG),
    };
    if subtype == AUDIO_FLOAT {
        let mut floats = Vec::with_capacity(payload.len() * 2);
        for bytes in payload.as_chunks::<2>().0 {
            let value = f32::from(i16::from_le_bytes(*bytes)) / 32768.0;
            floats.extend(value.to_le_bytes());
        }
        payload = floats;
    } else if subtype == VIDEO_RGB32 || subtype == VIDEO_ARGB32 {
        // RGB32 has an unused fourth byte; ARGB32 describes the opaque alpha
        // channel in decoded H.264 content. Both use B/G/R byte order.
        for pixel in payload.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    if payload.len() > 64 * 1024 * 1024 {
        return Ok(E_OUTOFMEMORY);
    }
    let buffer = allocate_buffer(s, m, &payload)?;
    let table = s.tables.sample.clone();
    let sample = match insert_object(
        s,
        m,
        &table,
        ObjectKind::Sample {
            items: BTreeMap::new(),
            buffers: vec![buffer],
            time: Some(time),
            duration: Some(duration),
        },
    ) {
        Ok(p) => p,
        Err(e) => {
            release(s, m, buffer)?;
            return Err(e);
        }
    };
    // The original buffer reference is transferred to its owning sample.
    let core = reader_core_mut(s, a.rcx)?;
    if stream == STREAM_VIDEO {
        core.video_position += 1;
        core.video_next_time = Some(end);
        core.video_changed = false;
    } else {
        core.audio_position += 1;
        core.audio_offset_frames = 0;
        core.audio_next_time = Some(end);
        core.audio_changed = false;
    }
    w32(m, out_stream, stream)?;
    w32(
        m,
        flags_out,
        if changed {
            READERF_CURRENTMEDIATYPECHANGED
        } else {
            0
        },
    )?;
    w64(m, time_out, presentation)?;
    m.write_u64(sample_out, sample).map_err(fault)?;
    Ok(0)
}

/// Attribute queries used by both an owned media type and a foreign COM
/// media type. Major type and subtype are required; all remaining keys are
/// optional constraints on the decoded payload. No scaler or resampler exists.
#[derive(Clone, Copy)]
enum AttributeKind {
    Guid,
    U32,
    U64,
}

const NEGOTIATION_KEYS: [([u8; 16], AttributeKind); 10] = [
    (MT_MAJOR, AttributeKind::Guid),
    (MT_SUBTYPE, AttributeKind::Guid),
    (MT_FRAME_SIZE, AttributeKind::U64),
    (MT_FRAME_RATE, AttributeKind::U64),
    (MT_RATE, AttributeKind::U32),
    (MT_CHANNELS, AttributeKind::U32),
    (MT_BITS, AttributeKind::U32),
    (MT_ALIGN, AttributeKind::U32),
    (MT_AVG, AttributeKind::U32),
    (MT_INDEPENDENT, AttributeKind::U32),
];

fn equivalent_frame_rate(requested: u64, actual: u64) -> bool {
    let (rn, rd) = (requested >> 32, requested & u64::from(u32::MAX));
    let (an, ad) = (actual >> 32, actual & u64::from(u32::MAX));
    rn != 0 && rd != 0 && an != 0 && ad != 0 && rn * ad == an * rd
}

fn negotiate(
    s: &mut MfState,
    reader: u64,
    index: u32,
    requested: &BTreeMap<[u8; 16], AttrValue>,
) -> Result<u64, ExitReason> {
    let core = reader_core_mut(s, reader)?;
    let Some(stream) = stream_index(index, core) else {
        return Ok(MF_E_INVALIDSTREAMNUMBER);
    };
    let (Some(AttrValue::Guid(major)), Some(AttrValue::Guid(subtype))) =
        (requested.get(&MT_MAJOR), requested.get(&MT_SUBTYPE))
    else {
        return Ok(MF_E_INVALIDMEDIATYPE);
    };
    let supported = match stream {
        STREAM_VIDEO => *major == MEDIA_VIDEO && matches!(*subtype, VIDEO_RGB32 | VIDEO_ARGB32),
        STREAM_AUDIO => *major == MEDIA_AUDIO && matches!(*subtype, AUDIO_PCM | AUDIO_FLOAT),
        _ => false,
    };
    if !supported {
        return Ok(MF_E_INVALIDMEDIATYPE);
    }

    // Start with the decoded track's attributes and account for the requested
    // audio subtype before checking any optional constraints.
    let mut expected = stream_type_items(core, stream, false);
    if stream == STREAM_AUDIO {
        let bytes = if *subtype == AUDIO_FLOAT { 4 } else { 2 };
        expected.insert(MT_BITS, AttrValue::U32(bytes * 8));
        expected.insert(MT_ALIGN, AttrValue::U32(core.channels * bytes));
        expected.insert(MT_AVG, AttrValue::U32(core.rate * core.channels * bytes));
    }
    for (key, _) in &NEGOTIATION_KEYS[2..] {
        let Some(value) = requested.get(key) else {
            continue;
        };
        let compatible = match (key, value, expected.get(key)) {
            (&MT_FRAME_RATE, AttrValue::U64(requested), Some(AttrValue::U64(actual))) => {
                equivalent_frame_rate(*requested, *actual)
            }
            (_, requested, Some(actual)) => requested == actual,
            _ => false,
        };
        if !compatible {
            return Ok(MF_E_INVALIDMEDIATYPE);
        }
    }

    // Publish only after every requested constraint was validated.
    if stream == STREAM_VIDEO {
        core.video_changed |= core.video_subtype != *subtype;
        core.video_subtype = *subtype;
    } else {
        core.audio_changed |= core.audio_subtype != *subtype;
        core.audio_subtype = *subtype;
    }
    Ok(0)
}

/// Obtain the requested constraints from the caller's actual IMFMediaType
/// via the public IMFAttributes methods. The callback owns its scratch buffer
/// and never holds the reader registry lock while invoking a guest method.
struct MediaTypeNegotiation {
    state: Shared,
    reader: u64,
    media_type: u64,
    stream: u32,
    scratch: u64,
    getters: [u64; 3],
    query: usize,
    requested: BTreeMap<[u8; 16], AttrValue>,
}

impl MediaTypeNegotiation {
    fn getter(&self, kind: AttributeKind) -> u64 {
        self.getters[match kind {
            AttributeKind::Guid => 0,
            AttributeKind::U32 => 1,
            AttributeKind::U64 => 2,
        }]
    }

    fn rejected(&self, m: &mut GuestMemory) -> CallbackStep {
        m.release_heap_allocation(PROCESS_HEAP, self.scratch);
        CallbackStep::Return(MF_E_INVALIDMEDIATYPE)
    }
}

impl CallbackTask for MediaTypeNegotiation {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let (key, kind) = NEGOTIATION_KEYS[self.query];
        if result as u32 == 0 {
            let out = self.scratch + 16;
            let value = match kind {
                AttributeKind::Guid => read_guid(m, out).map(AttrValue::Guid),
                AttributeKind::U32 => m.read_u32(out).map(AttrValue::U32).map_err(fault),
                AttributeKind::U64 => m.read_u64(out).map(AttrValue::U64).map_err(fault),
            };
            match value {
                Ok(value) => {
                    self.requested.insert(key, value);
                }
                Err(error) => {
                    m.release_heap_allocation(PROCESS_HEAP, self.scratch);
                    return Err(error);
                }
            }
        } else if self.query < 2 || result as u32 != MF_E_NOT_FOUND as u32 {
            // MF_E_ATTRIBUTENOTFOUND is the only accepted missing-key status
            // for optional attributes. Wrong value types are invalid.
            return Ok(self.rejected(m));
        }

        self.query += 1;
        if self.query == NEGOTIATION_KEYS.len() {
            m.release_heap_allocation(PROCESS_HEAP, self.scratch);
            let hresult = negotiate(
                &mut self.state.lock().expect("MF objects"),
                self.reader,
                self.stream,
                &self.requested,
            )?;
            return Ok(CallbackStep::Return(hresult));
        }
        let (next_key, next_kind) = NEGOTIATION_KEYS[self.query];
        if let Err(error) = m.write_bytes(self.scratch, &next_key) {
            m.release_heap_allocation(PROCESS_HEAP, self.scratch);
            return Err(fault(error));
        }
        Ok(CallbackStep::Call {
            entry: self.getter(next_kind),
            args: [self.media_type, self.scratch, self.scratch + 16, 0],
        })
    }
}

fn start_negotiation(
    state: &Shared,
    a: &crate::imports::Win64Args,
    m: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    if a.r8 != 0 {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    if a.r9 == 0 {
        return Ok(CallbackStart::Return(E_POINTER));
    }
    {
        let mut s = state.lock().expect("MF objects");
        let core = reader_core(&s, a.rcx)?;
        if stream_index(a.rdx as u32, core).is_none() {
            return Ok(CallbackStart::Return(MF_E_INVALIDSTREAMNUMBER));
        }
        if s.objects.contains_key(&a.r9) {
            return reader_method(&mut s, a, m, 7).map(CallbackStart::Return);
        }
    }
    let Ok(table) = m.read_u64(a.r9) else {
        return Ok(CallbackStart::Return(MF_E_INVALIDMEDIATYPE));
    };
    // IMFAttributes GetGUID/GetUINT32/GetUINT64 are Win64 vtable slots 10/7/8.
    let mut getters = [0; 3];
    for (getter, slot) in getters.iter_mut().zip([10, 7, 8]) {
        let Some(address) = table.checked_add(slot * 8) else {
            return Ok(CallbackStart::Return(MF_E_INVALIDMEDIATYPE));
        };
        match m.read_u64(address) {
            Ok(entry) if entry != 0 => *getter = entry,
            _ => return Ok(CallbackStart::Return(MF_E_INVALIDMEDIATYPE)),
        }
    }
    let scratch = match m.map_heap_allocation(PROCESS_HEAP, 32) {
        Ok(address) => address,
        Err(_) => return Ok(CallbackStart::Return(E_OUTOFMEMORY)),
    };
    if let Err(error) = m.write_bytes(scratch, &MT_MAJOR) {
        m.release_heap_allocation(PROCESS_HEAP, scratch);
        return Err(fault(error));
    }
    Ok(CallbackStart::Call {
        task: Box::new(MediaTypeNegotiation {
            state: Arc::clone(state),
            reader: a.rcx,
            media_type: a.r9,
            stream: a.rdx as u32,
            scratch,
            getters,
            query: 0,
            requested: BTreeMap::new(),
        }),
        entry: getters[0],
        args: [a.r9, scratch, scratch + 16, 0],
    })
}

/// Registers one object's vtable methods as services and returns their
/// trampoline addresses in vtable order.
fn register_table(
    registry: &mut ImportRegistry,
    state: &Shared,
    service: &Arc<ServicesState>,
    names: &[&str],
    implement: impl Fn(
        &mut MfState,
        &crate::imports::Win64Args,
        &mut GuestMemory,
        usize,
    ) -> Result<u64, ExitReason>
    + Send
    + Sync
    + 'static,
) -> Vec<u64> {
    let implement = Arc::new(implement);
    for (slot, name) in names.iter().enumerate() {
        let s = Arc::clone(state);
        let implement = Arc::clone(&implement);
        if *name == "MfReaderSetCurrentMediaType" {
            let direct = Arc::clone(&s);
            registry.register_callback_task_with_handler(
                MOD,
                name,
                ServiceStatus::Partial,
                move |a, _, m| reader_method(&mut direct.lock().expect("MF objects"), a, m, slot),
                move |a, _, m, _| start_negotiation(&s, a, m),
            );
            continue;
        }
        registry.register_with_status(MOD, name, ServiceStatus::Partial, move |a, _, m| {
            if slot <= 2 {
                let mut s = s.lock().expect("MF objects");
                return match slot {
                    0 => query_interface(&mut s, m, a.rcx, a.rdx, a.r8),
                    1 => add_ref(&mut s, a.rcx),
                    _ => release(&mut s, m, a.rcx),
                };
            }
            let mut s = s.lock().expect("MF objects");
            implement(&mut s, a, m, slot)
        });
    }
    let _ = service;
    let tramp = registry.dynamic_trampolines();
    names
        .iter()
        .map(|name| {
            tramp.expose(
                registry
                    .service_index(MOD, name)
                    .expect("registered MF method"),
            )
        })
        .collect()
}

const BUFFER_NAMES: [&str; 8] = [
    "MfBufferQuery",
    "MfBufferAddRef",
    "MfBufferRelease",
    "MfBufferLock",
    "MfBufferUnlock",
    "MfBufferGetCurrentLength",
    "MfBufferSetCurrentLength",
    "MfBufferGetMaxLength",
];

/// IMFSample: IUnknown + 30 IMFAttributes slots + 14 sample slots.
fn sample_names() -> Vec<String> {
    let mut names = vec![
        "MfSampleQuery".to_owned(),
        "MfSampleAddRef".into(),
        "MfSampleRelease".into(),
    ];
    for i in 3..33 {
        names.push(format!("MfSampleAttribute{i}"));
    }
    for extra in [
        "GetSampleFlags",
        "SetSampleFlags",
        "GetSampleTime",
        "SetSampleTime",
        "GetSampleDuration",
        "SetSampleDuration",
        "GetBufferCount",
        "GetBufferByIndex",
        "ConvertToContiguousBuffer",
        "AddBuffer",
        "RemoveBufferByIndex",
        "RemoveAllBuffers",
        "GetTotalLength",
        "CopyToBuffer",
    ] {
        names.push(format!("MfSample{extra}"));
    }
    names
}

fn media_type_names() -> Vec<String> {
    let mut names = vec![
        "MfTypeQuery".to_owned(),
        "MfTypeAddRef".into(),
        "MfTypeRelease".into(),
    ];
    for i in 3..33 {
        names.push(format!("MfTypeAttribute{i}"));
    }
    for extra in [
        "GetMajorType",
        "IsCompressedFormat",
        "IsEqual",
        "GetRepresentation",
        "FreeRepresentation",
    ] {
        names.push(format!("MfType{extra}"));
    }
    names
}

const BYTE_STREAM_NAMES: [&str; 18] = [
    "MfStreamQuery",
    "MfStreamAddRef",
    "MfStreamRelease",
    "MfStreamGetCapabilities",
    "MfStreamGetLength",
    "MfStreamSetLength",
    "MfStreamGetCurrentPosition",
    "MfStreamSetCurrentPosition",
    "MfStreamIsEndOfStream",
    "MfStreamRead",
    "MfStreamBeginRead",
    "MfStreamEndRead",
    "MfStreamWrite",
    "MfStreamBeginWrite",
    "MfStreamEndWrite",
    "MfStreamSeek",
    "MfStreamFlush",
    "MfStreamClose",
];

const READER_NAMES: [&str; 13] = [
    "MfReaderQuery",
    "MfReaderAddRef",
    "MfReaderRelease",
    "MfReaderGetStreamSelection",
    "MfReaderSetStreamSelection",
    "MfReaderGetNativeMediaType",
    "MfReaderGetCurrentMediaType",
    "MfReaderSetCurrentMediaType",
    "MfReaderSetCurrentPosition",
    "MfReaderReadSample",
    "MfReaderFlush",
    "MfReaderGetServiceForStream",
    "MfReaderGetPresentationAttribute",
];

pub(super) fn register(registry: &mut ImportRegistry, service: &Arc<ServicesState>) {
    let state = Arc::clone(&service.mf_readwrite);

    let buffer = register_table(registry, &state, service, &BUFFER_NAMES, |s, a, m, slot| {
        buffer_method(s, a, m, slot)
    });
    let sample_refs: Vec<String> = sample_names();
    let sample_refs: Vec<&str> = sample_refs.iter().map(String::as_str).collect();
    let sample = register_table(registry, &state, service, &sample_refs, |s, a, m, slot| {
        sample_method(s, a, m, slot)
    });
    let type_refs: Vec<String> = media_type_names();
    let type_refs: Vec<&str> = type_refs.iter().map(String::as_str).collect();
    let media_type = register_table(registry, &state, service, &type_refs, |s, a, m, slot| {
        media_type_method(s, a, m, slot)
    });
    let byte_stream = register_table(
        registry,
        &state,
        service,
        &BYTE_STREAM_NAMES,
        byte_stream_method,
    );
    let reader = register_table(registry, &state, service, &READER_NAMES, |s, a, m, slot| {
        reader_method(s, a, m, slot)
    });
    {
        let mut s = state.lock().expect("MF objects");
        s.tables = ObjectTables {
            buffer,
            sample,
            media_type,
            byte_stream,
            reader,
        };
    }

    // A guest IStream vtable is foreign code this host cannot re-enter, so the
    // documented output is cleared and the call reports the explicit boundary
    // instead of a silent success with an unusable stream.
    registry.register_with_status(
        MFPLAT,
        "MFCreateMFByteStreamOnStream",
        ServiceStatus::Partial,
        |args, _, memory| {
            if args.rcx == 0 || args.rdx == 0 {
                return Ok(E_POINTER);
            }
            if memory.write_u64(args.rdx, 0).is_err() {
                return Ok(E_POINTER);
            }
            Ok(E_NOTIMPL)
        },
    );
}

/// Creates one memory buffer object with a zeroed guest heap payload.
fn create_memory_buffer(
    s: &mut MfState,
    m: &mut GuestMemory,
    max: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    if out == 0 {
        return Ok(E_POINTER);
    }
    m.write_u64(out, 0).map_err(fault)?;
    if max == 0 || max > 64 * 1024 * 1024 {
        return Ok(E_INVALIDARG);
    }
    let data = match m.map_heap_allocation(PROCESS_HEAP, max as usize) {
        Ok(p) => p,
        Err(_) => return Ok(E_OUTOFMEMORY),
    };
    let table = s.tables.buffer.clone();
    let result = insert_object(
        s,
        m,
        &table,
        ObjectKind::Buffer {
            data,
            max: max as u32,
            len: 0,
            locks: 0,
        },
    );
    match result {
        Ok(p) => {
            m.write_u64(out, p).map_err(fault)?;
            Ok(0)
        }
        Err(e) => {
            m.release_heap_allocation(PROCESS_HEAP, data);
            Err(e)
        }
    }
}

/// Resolves one guest URL string against the synthetic VFS and returns the
/// file bytes. Only `C:`/`P:` absolute paths without traversal are admitted.
fn vfs_file_bytes(
    service: &Arc<ServicesState>,
    units: &[u16],
) -> Result<std::result::Result<Vec<u8>, u64>, ExitReason> {
    let Ok(path) = String::from_utf16(units) else {
        return Ok(Err(E_INVALIDARG));
    };
    if path.contains("://") || path.contains("..") {
        return Ok(Err(E_ACCESSDENIED));
    }
    let lower = path.to_ascii_lowercase();
    if !(lower.starts_with("c:\\") || lower.starts_with("p:\\")) {
        return Ok(Err(ERROR_PATH_NOT_FOUND));
    }
    let objects = service.objects.lock().expect("guest object state");
    let Some(key) = objects.stream_path(path.as_bytes()) else {
        return Ok(Err(ERROR_PATH_NOT_FOUND));
    };
    if objects
        .drive_file_len(&key)
        .is_some_and(|len| len > 64 * 1024 * 1024)
    {
        return Ok(Err(E_OUTOFMEMORY));
    }
    match objects.drive_file_bytes(&key) {
        Some(bytes) if bytes.len() <= 64 * 1024 * 1024 => Ok(Ok(bytes)),
        Some(_) => Ok(Err(E_OUTOFMEMORY)),
        None => Ok(Err(ERROR_FILE_NOT_FOUND)),
    }
}

/// Private scratch directory removes every partial or completed media copy
/// when the factory finishes, before the owned samples enter guest state.
struct ScratchFile {
    directory: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

fn scratch_file(bytes: &[u8]) -> Result<ScratchFile, u64> {
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(E_OUTOFMEMORY);
    }
    let directory = std::env::temp_dir().join(format!(
        "xenora-mf-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|_| E_OUTOFMEMORY)?;
    let scratch = ScratchFile {
        path: directory.join("media.mp4"),
        directory,
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&scratch.path)
        .map_err(|_| E_OUTOFMEMORY)?;
    file.write_all(bytes).map_err(|_| E_OUTOFMEMORY)?;
    Ok(scratch)
}

const CACHE_LIMIT: usize = 128 * 1024 * 1024;

fn decode_reader(path: &std::path::Path, available: usize) -> Result<ReaderCore, u64> {
    let mut decoder = NativeAvDecoder::open(path).map_err(|_| MF_E_INVALIDMEDIATYPE)?;
    const SAMPLE_LIMIT: usize = 65536;
    let mut remaining = available;
    let mut video = Vec::new();
    while let Some(frame) = decoder.next_frame().map_err(|_| MF_E_INVALIDMEDIATYPE)? {
        let size = frame
            .width()
            .checked_mul(frame.height())
            .and_then(|n| n.checked_mul(4))
            .ok_or(E_OUTOFMEMORY)?;
        if video.len() >= SAMPLE_LIMIT || size > remaining || size > 64 * 1024 * 1024 {
            return Err(E_OUTOFMEMORY);
        }
        remaining -= size;
        let mut bytes = vec![0; size];
        frame
            .copy_pixels4(&mut bytes)
            .map_err(|_| MF_E_INVALIDMEDIATYPE)?;
        video.push(DecodedSample {
            bytes,
            presentation: frame.presentation_units(),
            duration: frame.duration_units(),
            audio_timing: None,
        });
    }
    if video.is_empty() {
        return Err(MF_E_INVALIDMEDIATYPE);
    }
    let mut audio = Vec::new();
    while let Some(chunk) = decoder.next_audio().map_err(|_| MF_E_INVALIDMEDIATYPE)? {
        if audio.len() >= SAMPLE_LIMIT
            || chunk.pcm.len() > remaining
            || chunk.pcm.len() > 32 * 1024 * 1024
        {
            return Err(E_OUTOFMEMORY);
        }
        let frame_bytes = usize::try_from(chunk.channels).map_err(|_| MF_E_INVALIDMEDIATYPE)? * 2;
        if frame_bytes == 0
            || chunk.sample_rate == 0
            || chunk.pcm.len() % frame_bytes != 0
            || chunk.channels != decoder.audio_channels()
            || chunk.sample_rate != decoder.audio_rate()
        {
            return Err(MF_E_INVALIDMEDIATYPE);
        }
        remaining -= chunk.pcm.len();
        let audio_timing = chunk.timing();
        audio.push(DecodedSample {
            bytes: chunk.pcm,
            presentation: chunk.presentation_units,
            duration: chunk.duration_units,
            audio_timing: Some(audio_timing),
        });
    }
    video.sort_by_key(|sample| sample.presentation);
    audio.sort_by_key(|sample| sample.presentation);
    let audio_selected = !audio.is_empty();
    Ok(ReaderCore {
        duration: decoder.duration_units(),
        width: decoder.width().max(0) as u64,
        height: decoder.height().max(0) as u64,
        frame_rate: decoder.video_frame_rate(),
        native_audio: decoder.audio_format(),
        rate: decoder.audio_rate(),
        channels: decoder.audio_channels(),
        video,
        audio,
        video_position: 0,
        audio_position: 0,
        audio_offset_frames: 0,
        video_next_time: Some(0),
        audio_next_time: Some(0),
        video_selected: true,
        audio_selected,
        video_subtype: VIDEO_RGB32,
        audio_subtype: AUDIO_PCM,
        video_changed: false,
        audio_changed: false,
    })
}

fn cached_media_bytes(s: &MfState) -> usize {
    s.objects
        .values()
        .filter_map(|object| match &object.kind {
            ObjectKind::ByteStream { bytes, .. } => Some(bytes.len()),
            ObjectKind::Reader(core) => Some(
                core.video
                    .iter()
                    .chain(&core.audio)
                    .map(|sample| sample.bytes.len())
                    .sum::<usize>(),
            ),
            _ => None,
        })
        .sum()
}

fn open_reader_on_bytes(
    s: &mut MfState,
    m: &mut GuestMemory,
    bytes: &[u8],
) -> Result<std::result::Result<u64, u64>, ExitReason> {
    let scratch = match scratch_file(bytes) {
        Ok(path) => path,
        Err(hresult) => return Ok(Err(hresult)),
    };
    // Decode within this call on its owning thread; only owned bytes and
    // metadata enter the registry. Cap the total decoded cache at 128 MiB.
    let held = cached_media_bytes(s);
    let result = decode_reader(&scratch.path, CACHE_LIMIT.saturating_sub(held));
    drop(scratch);
    let core = match result {
        Ok(core) => core,
        Err(hresult) => return Ok(Err(hresult)),
    };
    let table = s.tables.reader.clone();
    match insert_object(s, m, &table, ObjectKind::Reader(Box::new(core))) {
        Ok(p) => Ok(Ok(p)),
        Err(e) => Err(e),
    }
}

pub(crate) fn mf_create_memory_buffer(
    context: &mut ServiceContext<'_>,
    max_length: u32,
    out: u64,
) -> Result<u32, ExitReason> {
    mf_create_aligned_memory_buffer(context, max_length, 0, out)
}

pub(crate) fn mf_create_aligned_memory_buffer(
    context: &mut ServiceContext<'_>,
    max_length: u32,
    alignment_mask: u32,
    out: u64,
) -> Result<u32, ExitReason> {
    if out == 0 {
        return Ok(E_POINTER as u32);
    }
    check(context.memory, out, 8)?;
    context.memory.write_u64(out, 0).map_err(fault)?;
    // The guest heap allocation granularity exceeds documented 512-byte alignment.
    if alignment_mask > 511 || !(alignment_mask + 1).is_power_of_two() {
        return Ok(E_INVALIDARG as u32);
    }
    let mut s = context.state.mf_readwrite.lock().expect("MF objects");
    create_memory_buffer(&mut s, context.memory, u64::from(max_length), out)
        .map(|result| result as u32)
}

pub(crate) fn mf_create_sample(
    context: &mut ServiceContext<'_>,
    out: u64,
) -> Result<u32, ExitReason> {
    if out == 0 {
        return Ok(E_POINTER as u32);
    }
    let m = &mut *context.memory;
    check(m, out, 8)?;
    m.write_u64(out, 0).map_err(fault)?;
    let mut s = context.state.mf_readwrite.lock().expect("MF objects");
    let table = s.tables.sample.clone();
    let p = insert_object(
        &mut s,
        m,
        &table,
        ObjectKind::Sample {
            items: BTreeMap::new(),
            buffers: Vec::new(),
            time: None,
            duration: None,
        },
    )?;
    m.write_u64(out, p).map_err(fault)?;
    Ok(0)
}

pub(crate) fn mf_create_file(
    context: &mut ServiceContext<'_>,
    access: u32,
    open_mode: u32,
    flags: u32,
    path: u64,
    out: u64,
) -> Result<u32, ExitReason> {
    if out == 0 {
        return Ok(E_POINTER as u32);
    }
    let m = &mut *context.memory;
    check(m, out, 8)?;
    m.write_u64(out, 0).map_err(fault)?;
    if access != 1 || open_mode != 0 || flags != 0 {
        return Ok(E_NOTIMPL as u32);
    }
    let Some(units) = wide_string(m, path)? else {
        return Ok(E_POINTER as u32);
    };
    let bytes = match vfs_file_bytes(context.state, &units)? {
        Ok(bytes) => bytes,
        Err(hresult) => return Ok(hresult as u32),
    };
    let mut s = context.state.mf_readwrite.lock().expect("MF objects");
    if bytes.len() > CACHE_LIMIT.saturating_sub(cached_media_bytes(&s)) {
        return Ok(E_OUTOFMEMORY as u32);
    }
    let table = s.tables.byte_stream.clone();
    let p = insert_object(
        &mut s,
        m,
        &table,
        ObjectKind::ByteStream {
            bytes,
            position: 0,
            closed: false,
        },
    )?;
    m.write_u64(out, p).map_err(fault)?;
    Ok(0)
}

fn reader_factory_output(
    s: &mut MfState,
    m: &mut GuestMemory,
    bytes: &[u8],
    out: u64,
) -> Result<u64, ExitReason> {
    match open_reader_on_bytes(s, m, bytes)? {
        Err(hresult) => Ok(hresult),
        Ok(p) => {
            m.write_u64(out, p).map_err(fault)?;
            Ok(0)
        }
    }
}

const MF_E_PLATFORM_NOT_INITIALIZED: u32 = 0xc00d_36b0;

pub(crate) fn mf_create_source_reader_from_url(
    context: &mut ServiceContext<'_>,
    url: u64,
    attributes: u64,
    out: u64,
) -> Result<u32, ExitReason> {
    if out == 0 || url == 0 {
        return Ok(E_POINTER as u32);
    }
    let m = &mut *context.memory;
    check(m, out, 8)?;
    m.write_u64(out, 0).map_err(fault)?;
    if *context
        .state
        .mf_startup_count
        .lock()
        .expect("MF startup count")
        == 0
    {
        return Ok(MF_E_PLATFORM_NOT_INITIALIZED);
    }
    if attributes != 0 {
        return Ok(E_NOTIMPL as u32);
    }
    let Some(units) = wide_string(m, url)? else {
        return Ok(E_POINTER as u32);
    };
    let bytes = match vfs_file_bytes(context.state, &units)? {
        Ok(bytes) => bytes,
        Err(hresult) => return Ok(hresult as u32),
    };
    let mut s = context.state.mf_readwrite.lock().expect("MF objects");
    reader_factory_output(&mut s, m, &bytes, out).map(|result| result as u32)
}

pub(crate) fn mf_create_source_reader_from_byte_stream(
    context: &mut ServiceContext<'_>,
    stream: u64,
    attributes: u64,
    out: u64,
) -> Result<u32, ExitReason> {
    if out == 0 || stream == 0 {
        return Ok(E_POINTER as u32);
    }
    let m = &mut *context.memory;
    check(m, out, 8)?;
    m.write_u64(out, 0).map_err(fault)?;
    if *context
        .state
        .mf_startup_count
        .lock()
        .expect("MF startup count")
        == 0
    {
        return Ok(MF_E_PLATFORM_NOT_INITIALIZED);
    }
    if attributes != 0 {
        return Ok(E_NOTIMPL as u32);
    }
    let mut s = context.state.mf_readwrite.lock().expect("MF objects");
    let bytes = match s.objects.get(&stream).map(|o| &o.kind) {
        Some(ObjectKind::ByteStream {
            bytes,
            closed: false,
            ..
        }) => bytes.clone(),
        _ => return Ok(E_INVALIDARG as u32),
    };
    reader_factory_output(&mut s, m, &bytes, out).map(|result| result as u32)
}

#[cfg(test)]
mod tests {
    use super::stream_event_time;

    #[test]
    fn real_timestamp_gaps_are_distinct_from_fractional_unit_rounding() {
        assert_eq!(stream_event_time(1_000_000, Some(999_999)), 1_000_000);
        assert_eq!(stream_event_time(1_200_000, Some(1_000_000)), 1_000_000);
        assert_eq!(stream_event_time(1_200_000, Some(1_200_000)), 1_200_000);
        assert_eq!(stream_event_time(1_200_000, None), 1_200_000);
    }
}
