// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local COM apartments, in-proc marshaling and host-backed COM objects.
//!
//! This is a bounded implementation of the documented in-process cases. It
//! does not implement COM/RPC wire marshaling, cross-process activation or
//! proxy/stub generation; those requests fail explicitly.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use crate::runtime::ServiceContext;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MODULE: &str = "xenora_com_objects.dll";
const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const CO_E_NOTINITIALIZED: i32 = 0x8004_01f0u32 as i32;
const CO_E_NOT_SUPPORTED: i32 = 0x8000_4021u32 as i32;
const STG_E_INVALIDFUNCTION: i32 = 0x8003_0001u32 as i32;
const STG_E_INVALIDPOINTER: i32 = 0x8003_0009u32 as i32;
const RPC_S_CALLPENDING: i32 = 0x8001_0115u32 as i32;
const RPC_E_NO_SYNC: i32 = 0x8001_0102u32 as i32;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = u32::MAX;
const MSHCTX_INPROC: u32 = 3;
const MSHLFLAGS_NORMAL: u32 = 0;
const MARSHAL_MAGIC: &[u8; 8] = b"XENOMAGI";
const MARSHAL_LEN: usize = 8 + 8 + 16;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let mut out = [0; 16];
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    out[0] = a[0];
    out[1] = a[1];
    out[2] = a[2];
    out[3] = a[3];
    out[4] = b[0];
    out[5] = b[1];
    out[6] = c[0];
    out[7] = c[1];
    let mut i = 0;
    while i < 8 {
        out[8 + i] = d4[i];
        i += 1;
    }
    out
}
const IID_UNKNOWN: [u8; 16] = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_STREAM: [u8; 16] = guid(0x0c, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
// Public ISequentialStream IID (objidl.h); IStream inherits its vtable prefix.
const IID_SEQUENTIAL_STREAM: [u8; 16] = guid(
    0x0c733a30,
    0x2a1c,
    0x11ce,
    [0xad, 0xe5, 0, 0xaa, 0, 0x44, 0x77, 0x3d],
);
const IID_AGILE_OBJECT: [u8; 16] = guid(
    0x94ea2b94,
    0xe9cc,
    0x49e0,
    [0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90],
);
const IID_AGILE_REFERENCE: [u8; 16] = guid(
    0xc03f6a43,
    0x65a4,
    0x9818,
    [0x98, 0x7e, 0xe0, 0xb8, 0x10, 0xd2, 0xa6, 0xf2],
);
const IID_MARSHAL: [u8; 16] = guid(0x03, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub(super) const IID_ACTIVATION_FACTORY: [u8; 16] =
    guid(0x35, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub(super) const IID_RESTRICTED_ERROR_INFO: [u8; 16] = guid(
    0x82ba7092,
    0x4c88,
    0x427d,
    [0xa7, 0xbc, 0x16, 0xdd, 0x93, 0xfe, 0xb6, 0x7e],
);
pub(super) const IID_BUFFER: [u8; 16] = guid(
    0x905a0fe1,
    0xbc53,
    0x11df,
    [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
);
pub(super) const IID_BUFFER_FACTORY: [u8; 16] = guid(
    0x905a0fe0,
    0xbc53,
    0x11df,
    [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
);
pub(super) const IID_BUFFER_BYTE_ACCESS: [u8; 16] = guid(
    0x905a0fef,
    0xbc53,
    0x11df,
    [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
);
pub(super) const IID_INSPECTABLE: [u8; 16] = guid(
    0xaf86e2e0,
    0xb12d,
    0x4c6a,
    [0x9c, 0x5a, 0xd7, 0xaa, 0x65, 0x10, 0x1e, 0x90],
);

#[derive(Clone)]
pub(super) enum Data {
    Stream {
        base: u64,
        capacity: usize,
        size: u64,
        position: u64,
        release_memory: bool,
    },
    FreeThreadedMarshaler {
        _outer: u64,
    },
    AgileReference {
        target: u64,
        iid: [u8; 16],
    },
    RestrictedError(RestrictedErrorData),
    ActivationFactory,
    Buffer {
        base: u64,
        length: u32,
        capacity: u32,
    },
    BufferMarshaler,
    InterfaceView,
}
#[derive(Clone)]
pub(super) struct RestrictedErrorData {
    pub error: i32,
    pub description: Vec<u16>,
    pub capability_sid: Vec<u16>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Stream,
    FreeThreadedMarshaler,
    AgileReference,
    RestrictedError,
    ActivationFactory,
    Buffer,
    BufferFactory,
    BufferByteAccess,
    BufferMarshaler,
}
struct Object {
    kind: Kind,
    references: u32,
    data: Data,
    owner: Option<u64>,
}

#[derive(Default)]
pub(crate) struct ComExt {
    readonly202: std::collections::BTreeSet<u64>,
    methods: Option<BTreeMap<&'static str, u64>>,
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    aliases: BTreeMap<u64, BTreeSet<u64>>,
}

fn ext(state: &ServicesState) -> std::sync::MutexGuard<'_, ComExt> {
    state.com_ext.lock().expect("COM extension state")
}

fn supported(kind: Kind, iid: &[u8; 16]) -> bool {
    *iid == IID_UNKNOWN
        || match kind {
            Kind::Stream => *iid == IID_STREAM || *iid == IID_SEQUENTIAL_STREAM,
            Kind::FreeThreadedMarshaler => *iid == IID_MARSHAL,
            Kind::AgileReference => *iid == IID_AGILE_REFERENCE || *iid == IID_AGILE_OBJECT,
            Kind::RestrictedError => *iid == IID_RESTRICTED_ERROR_INFO,
            Kind::ActivationFactory => {
                *iid == IID_ACTIVATION_FACTORY
                    || *iid == IID_INSPECTABLE
                    || *iid == IID_AGILE_OBJECT
            }
            Kind::Buffer | Kind::BufferByteAccess => {
                *iid == IID_BUFFER
                    || *iid == IID_BUFFER_BYTE_ACCESS
                    || *iid == IID_INSPECTABLE
                    || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferFactory => {
                *iid == IID_BUFFER_FACTORY || *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferMarshaler => *iid == IID_MARSHAL,
        }
}

fn read_guid(memory: &GuestMemory, address: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(address, &mut guid).map_err(fault)?;
    Ok(guid)
}

include!("com_ext_parts/objects.rs");
include!("com_ext_parts/streams.rs");
include!("com_ext_parts/com_api.rs");
include!("com_ext_parts/registration.rs");
#[cfg(test)]
mod phoenix_com_v2_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn invalid_wait_output_does_not_consume_auto_reset_event() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let teb = 0x300010000;
        // CREATE_EVENT_INITIAL_SET, without CREATE_EVENT_MANUAL_RESET.
        let handle =
            super::super::events::create_event_ex_typed(&state, teb, 0, 0, 2, 0x001f0003).unwrap();
        assert_ne!(handle, 0);
        memory.write_u64(0x10000, handle).unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb,
            memory: &mut memory,
        };
        let result = co_wait_for_multiple_handles(&mut context, 0, 0, 1, 0x10000, 0x20000);
        assert!(matches!(result, Err(ExitReason::MemoryFault(_))));
        assert!(matches!(
            co_wait_for_multiple_handles(&mut context, 0, 0, 1, 0x10000, 0x10008,),
            Ok(S_OK)
        ));
        assert_eq!(context.memory.read_u32(0x10008).unwrap(), 0);
        assert!(matches!(
            co_wait_for_multiple_handles(&mut context, 0, 0, 1, 0x10000, 0x10008,),
            Ok(RPC_S_CALLPENDING)
        ));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch03_tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn setup() -> (Arc<ServicesState>, ImportRegistry, GuestMemory, u64) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(
            create_stream_on_hglobal(&mut ctx, 0, true, 0x10000),
            Ok(S_OK)
        );
        let stream = memory.read_u64(0x10000).unwrap();
        (state, registry, memory, stream)
    }

    fn call(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        name: &str,
        stream: u64,
        arg: u64,
        origin: u64,
        out: u64,
    ) -> Result<u64, ExitReason> {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, stream);
        cpu.set(Register::Rdx, arg);
        cpu.set(Register::R8, origin);
        cpu.set(Register::R9, out);
        let service = registry
            .resolve(MODULE, &ImportName::Name(name.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
    }

    #[test]
    fn phoenix_xvii_batch03_size_preserves_position() {
        let (state, registry, mut memory, stream) = setup();
        assert_eq!(
            call(&registry, &mut memory, "StreamSeek", stream, 9, 0, 0),
            Ok(0)
        );
        assert_eq!(
            call(&registry, &mut memory, "StreamSetSize", stream, 2, 0, 0),
            Ok(0)
        );
        assert_eq!(stream_position(&state, stream), Some(9));
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "StreamSetSize",
                stream,
                u64::MAX,
                0,
                0
            ),
            Ok(E_OUTOFMEMORY as u32 as u64)
        );
        assert_eq!(stream_position(&state, stream), Some(9));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch03_seek_fault_preserves_position() {
        let (state, registry, mut memory, stream) = setup();
        assert_eq!(
            call(&registry, &mut memory, "StreamSeek", stream, 5, 0, 0),
            Ok(0)
        );
        assert!(call(&registry, &mut memory, "StreamSeek", stream, 9, 0, 0x20000).is_err());
        assert_eq!(stream_position(&state, stream), Some(5));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch03_unmarshal_fault_releases_stream() {
        let (state, _, mut memory, stream) = setup();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert!(co_get_interface_and_release_stream(&mut ctx, stream, 0x10010, 0x20000).is_err());
        assert!(object_data(&state, stream).is_none());
    }

    #[test]
    fn phoenix_xvii_batch03_stream_write_growth_does_not_overflow() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, i64::MAX as u64);
        assert_eq!(
            stream_write_bytes(&state, &mut memory, stream, &[1, 2]),
            E_OUTOFMEMORY
        );
        assert_eq!(
            call(&registry, &mut memory, "StreamWrite", stream, 0x10020, 2, 0),
            Ok(E_OUTOFMEMORY as u32 as u64)
        );
        assert_eq!(stream_position(&state, stream), Some(i64::MAX as u64));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_empty_write_keeps_stream_size() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, 4096);
        assert_eq!(
            call(&registry, &mut memory, "StreamWrite", stream, 0, 0, 0x10020),
            Ok(0)
        );
        assert_eq!(memory.read_u32(0x10020), Ok(0));
        assert_eq!(stream_position(&state, stream), Some(4096));
        let (_, data) = object_data(&state, stream).unwrap();
        assert!(matches!(data, Data::Stream { size: 0, .. }));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_stream_transfer_fault_is_nonmutating() {
        let (state, registry, mut memory, stream) = setup();
        memory.write_bytes(0x10020, b"abc").unwrap();
        assert!(
            call(
                &registry,
                &mut memory,
                "StreamWrite",
                stream,
                0x10020,
                3,
                0x20000
            )
            .is_err()
        );
        assert_eq!(stream_position(&state, stream), Some(0));
        let (_, data) = object_data(&state, stream).unwrap();
        assert!(matches!(data, Data::Stream { size: 0, .. }));
        assert_eq!(
            call(&registry, &mut memory, "StreamWrite", stream, 0x20000, 3, 0),
            Ok(STG_E_INVALIDPOINTER as u32 as u64)
        );
        assert_eq!(stream_position(&state, stream), Some(0));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_read_past_end_does_not_access_backing() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, 4096);
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "StreamRead",
                stream,
                0x10020,
                3,
                0x10030
            ),
            Ok(0)
        );
        assert_eq!(memory.read_u32(0x10030), Ok(0));
        assert_eq!(stream_position(&state, stream), Some(4096));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_sequential_stream_identity() {
        let (state, registry, mut memory, stream) = setup();
        memory.write_bytes(0x10020, &IID_SEQUENTIAL_STREAM).unwrap();
        assert_eq!(
            call(
                &registry,
                &mut memory,
                "QueryInterface",
                stream,
                0x10020,
                0x10040,
                0
            ),
            Ok(0)
        );
        assert_eq!(memory.read_u64(0x10040), Ok(stream));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(1));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_copy_to_exact_bytes() {
        let (state, registry, mut memory, source) = setup();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(
            create_stream_on_hglobal(&mut ctx, 0, true, 0x10008),
            Ok(S_OK)
        );
        let destination = memory.read_u64(0x10008).unwrap();
        assert_eq!(
            stream_write_bytes(&state, &mut memory, source, b"abcdef"),
            S_OK
        );
        assert_eq!(
            stream_write_bytes(&state, &mut memory, destination, b"xy"),
            S_OK
        );
        stream_set_position(&state, source, 2);
        // Exercise the real hidden Win64 vtable method, including fifth argument.
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, source);
        cpu.set(Register::Rdx, destination);
        cpu.set(Register::R8, 99);
        cpu.set(Register::R9, 0x10040);
        cpu.set(Register::Rsp, 0x10800);
        memory.write_u64(0x10828, 0x10048).unwrap();
        let service = registry
            .resolve(MODULE, &ImportName::Name("StreamCopyTo".to_owned()))
            .unwrap();
        assert_eq!(
            (service.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory),
            Ok(0)
        );
        assert_eq!(memory.read_u64(0x10040), Ok(4));
        assert_eq!(memory.read_u64(0x10048), Ok(4));
        assert_eq!(stream_position(&state, source), Some(6));
        assert_eq!(stream_position(&state, destination), Some(6));
        assert_eq!(
            stream_read_bytes(&state, &mut memory, destination, 0, 6).unwrap(),
            b"xycdef".to_vec()
        );
        assert_eq!(release_object(&state, &mut memory, source), Ok(0));
        assert_eq!(release_object(&state, &mut memory, destination), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_copy_refuses_bad_output_and_shared_backing() {
        let (state, _, mut memory, source) = setup();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(
            create_stream_on_hglobal(&mut ctx, 0, true, 0x10008),
            Ok(S_OK)
        );
        let destination = memory.read_u64(0x10008).unwrap();
        assert_eq!(
            stream_write_bytes(&state, &mut memory, source, b"abc"),
            S_OK
        );
        stream_set_position(&state, source, 0);
        assert!(copy_stream_to(&state, &mut memory, source, destination, 3, 0x20000, 0).is_err());
        assert_eq!(
            copy_stream_to(&state, &mut memory, source, source, 3, 0, 0),
            Ok(STG_E_INVALIDFUNCTION)
        );
        assert_eq!(stream_position(&state, source), Some(0));
        assert_eq!(stream_position(&state, destination), Some(0));
        assert_eq!(
            copy_stream_to(
                &state,
                &mut memory,
                source,
                destination,
                0,
                0x10040,
                0x10048
            ),
            Ok(S_OK)
        );
        assert_eq!(memory.read_u64(0x10040), Ok(0));
        assert_eq!(memory.read_u64(0x10048), Ok(0));
        assert_eq!(release_object(&state, &mut memory, source), Ok(0));
        assert_eq!(release_object(&state, &mut memory, destination), Ok(0));
    }
}
