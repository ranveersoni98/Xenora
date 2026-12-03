// SPDX-License-Identifier: GPL-3.0-or-later

//! PE-bound checks for Xenora's bounded in-process COM infrastructure.

mod support;

use support::{Guest, SCRATCH, routine};

const COM: &str = "combase.dll";
const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (COM, "CoInitializeEx"),
    (COM, "CoUninitialize"),
    (COM, "CoGetApartmentType"),
    (COM, "CoCreateInstance"),
    (COM, "CoGetMalloc"),
    (COM, "CoIncrementMTAUsage"),
    (COM, "CoDecrementMTAUsage"),
    (COM, "CoWaitForMultipleHandles"),
    (COM, "CreateStreamOnHGlobal"),
    (COM, "CoCreateFreeThreadedMarshaler"),
    (COM, "CoMarshalInterface"),
    (COM, "CoGetMarshalSizeMax"),
    (COM, "CoReleaseMarshalData"),
    (COM, "CoMarshalInterThreadInterfaceInStream"),
    (COM, "CoUnmarshalInterface"),
    (COM, "CoGetInterfaceAndReleaseStream"),
    (COM, "CoReleaseMarshalData"),
    (COM, "RoGetAgileReference"),
    (KERNEL32, "CreateEventW"),
    (KERNEL32, "CloseHandle"),
];

const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_NOINTERFACE: u64 = 0x8000_4002;
const CO_E_NOTINITIALIZED: u64 = 0x8004_01f0;
const CO_E_NOT_SUPPORTED: u64 = 0x8000_4021;
const RPC_S_CALLPENDING: u64 = 0x8001_0115;
const OBJECT: u64 = SCRATCH;
const ARG1: u64 = SCRATCH + 8;
const ARG2: u64 = SCRATCH + 0x10;
const ARG3: u64 = SCRATCH + 0x18;
const OUT: u64 = SCRATCH + 0x40;
const IID: u64 = SCRATCH + 0x60;
const BUFFER: u64 = SCRATCH + 0x100;

fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let mut out = [0; 16];
    out[..4].copy_from_slice(&d1.to_le_bytes());
    out[4..6].copy_from_slice(&d2.to_le_bytes());
    out[6..8].copy_from_slice(&d3.to_le_bytes());
    out[8..].copy_from_slice(&d4);
    out
}
fn iid_stream() -> [u8; 16] {
    guid(0x0c, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46])
}
fn iid_malloc() -> [u8; 16] {
    guid(0x02, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46])
}
fn iid_agile() -> [u8; 16] {
    guid(
        0xc03f6a43,
        0x65a4,
        0x9818,
        [0x98, 0x7e, 0xe0, 0xb8, 0x10, 0xd2, 0xa6, 0xf2],
    )
}

fn load_args() -> Vec<u8> {
    let mut code = Vec::new();
    for (reg, slot) in [(0x0cu8, 0u64), (0x14, 8), (0x04, 0x10), (0x0c, 0x18)] {
        if slot >= 0x10 {
            code.extend_from_slice(&[0x4c, 0x8b, reg, 0x25])
        } else {
            code.extend_from_slice(&[0x48, 0x8b, reg, 0x25])
        }
        code.extend_from_slice(&(SCRATCH + slot).to_le_bytes()[..4]);
    }
    code.extend_from_slice(&[0x48, 0x8b, 0x01]); // mov rax,[rcx] (vtable)
    code
}
fn vtable_routine(offset: u8) -> Vec<u8> {
    let mut code = load_args();
    if offset == 0 {
        code.extend_from_slice(&[0xff, 0x10])
    } else {
        code.extend_from_slice(&[0xff, 0x50, offset])
    }
    code.push(0xf4);
    code
}
fn routines() -> Vec<Vec<u8>> {
    vec![
        vtable_routine(0),
        vtable_routine(8),
        vtable_routine(16),
        vtable_routine(24),
        vtable_routine(32),
        vtable_routine(40),
        vtable_routine(96),
        vtable_routine(48),
        vtable_routine(56),
        vtable_routine(64),
    ]
}
const QI: usize = 0;
const ADDREF: usize = 1;
const RELEASE: usize = 2;
const READ: usize = 3;
const WRITE: usize = 4;
const SEEK: usize = 5;
const STAT: usize = 6;
const MALLOC_GETSIZE: usize = 7;
const MALLOC_DIDALLOC: usize = 8;
const MALLOC_HEAPMINIMIZE: usize = 9;

fn invoke(guest: &mut Guest, index: usize, object: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    for (address, value) in [(OBJECT, object), (ARG1, a1), (ARG2, a2), (ARG3, a3)] {
        guest.memory.write_u64(address, value).unwrap();
    }
    let (cpu, exit) = guest.execute(routine(index), 1000);
    assert_eq!(exit, xenora_loader::cpu::ExitReason::Halt);
    cpu.get(xenora_loader::cpu::Register::Rax)
}

fn create_stream(guest: &mut Guest) -> u64 {
    assert_eq!(guest.call("CreateStreamOnHGlobal", &[0, 1, OUT]), S_OK);
    let stream = guest.u64_at(OUT);
    assert_ne!(stream, 0);
    let vtable = guest.memory.read_u64(stream).unwrap();
    assert_ne!(vtable, 0, "object has a guest vtable");
    assert_ne!(guest.memory.read_u64(vtable).unwrap(), 0);
    assert_eq!(invoke(guest, STAT, stream, SCRATCH + 0x200, 0, 0), 0);
    assert_eq!(
        guest.u64_at(SCRATCH + 0x210),
        0,
        "newly allocated empty streams have zero logical size"
    );
    stream
}

#[test]
fn get_malloc_exposes_task_allocator_vtable() {
    let mut guest = Guest::new(IMPORTS, &routines());
    assert_eq!(guest.call("CoGetMalloc", &[0, OUT]), E_INVALIDARG);
    assert_eq!(guest.u64_at(OUT), 0);
    assert_eq!(guest.call("CoGetMalloc", &[1, 0]), E_INVALIDARG);
    assert_eq!(guest.call("CoGetMalloc", &[1, OUT]), S_OK);
    let malloc = guest.u64_at(OUT);
    assert_ne!(malloc, 0);
    assert_eq!(guest.call("CoGetMalloc", &[1, OUT]), S_OK);
    assert_eq!(
        guest.u64_at(OUT),
        malloc,
        "task allocator is a process singleton"
    );
    assert_eq!(invoke(&mut guest, RELEASE, malloc, 0, 0, 0), 2);
    guest.memory.write_bytes(IID, &iid_malloc()).unwrap();
    assert_eq!(invoke(&mut guest, QI, malloc, IID, OUT + 8, 0), S_OK);
    assert_eq!(guest.u64_at(OUT + 8), malloc);
    assert_eq!(invoke(&mut guest, RELEASE, malloc, 0, 0, 0), 2);
    guest.memory.write_bytes(IID, &iid_stream()).unwrap();
    assert_eq!(
        invoke(&mut guest, QI, malloc, IID, OUT + 16, 0),
        E_NOINTERFACE
    );
    assert_eq!(guest.u64_at(OUT + 16), 0);

    // Alloc/Realloc/Free occupy the same vtable offsets exercised by the
    // generic stream routines at slots 3/4/5.
    let block = invoke(&mut guest, READ, malloc, 32, 0, 0);
    assert_ne!(block, 0);
    assert_eq!(invoke(&mut guest, MALLOC_GETSIZE, malloc, block, 0, 0), 32);
    assert_eq!(invoke(&mut guest, MALLOC_DIDALLOC, malloc, block, 0, 0), 1);
    guest.memory.write_u8(block + 31, 0xa5).unwrap();
    let grown = invoke(&mut guest, WRITE, malloc, block, 64, 0);
    assert_ne!(grown, 0);
    assert_eq!(invoke(&mut guest, MALLOC_GETSIZE, malloc, grown, 0, 0), 64);
    assert_eq!(guest.memory.read_u8(grown + 31), Ok(0xa5));
    guest.memory.write_u8(grown + 63, 0x5a).unwrap();
    assert_eq!(invoke(&mut guest, MALLOC_HEAPMINIMIZE, malloc, 0, 0, 0), 0);
    assert_eq!(
        invoke(&mut guest, MALLOC_GETSIZE, malloc, 0, 0, 0),
        u64::MAX
    );
    assert_eq!(
        invoke(&mut guest, MALLOC_DIDALLOC, malloc, 0, 0, 0),
        u64::from(u32::MAX)
    );
    assert_eq!(invoke(&mut guest, SEEK, malloc, grown, 0, 0), 0);
    assert_eq!(
        invoke(&mut guest, MALLOC_GETSIZE, malloc, grown, 0, 0),
        u64::MAX
    );
    assert_eq!(invoke(&mut guest, MALLOC_DIDALLOC, malloc, grown, 0, 0), 0);
    assert_eq!(invoke(&mut guest, RELEASE, malloc, 0, 0, 0), 1);
}

#[test]
fn com_apartment_type_and_mta_cookies_follow_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    assert_eq!(
        guest.call("CoGetApartmentType", &[OUT, OUT + 8]),
        CO_E_NOTINITIALIZED
    );
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), S_OK); // MTA
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), S_OK);
    assert_eq!(guest.u32_at(OUT), 1);
    assert_eq!(guest.u32_at(OUT + 8), 0);
    assert_eq!(guest.call("CoIncrementMTAUsage", &[OUT + 0x10]), S_OK);
    let cookie = guest.u64_at(OUT + 0x10);
    assert_ne!(cookie, 0);
    assert_eq!(guest.call("CoDecrementMTAUsage", &[cookie]), S_OK);
    assert_eq!(guest.call("CoDecrementMTAUsage", &[cookie]), E_INVALIDARG);
    guest.call("CoUninitialize", &[]);
}

#[test]
fn com_wait_for_multiple_handles_reports_signaled_index_and_timeout() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let event = guest.call("CreateEventW", &[0, 0, 1, 0]);
    assert_ne!(event, 0);
    guest.memory.write_u64(SCRATCH + 0x80, event).unwrap();
    assert_eq!(
        guest.call("CoWaitForMultipleHandles", &[0, 0, 1, SCRATCH + 0x80, OUT]),
        S_OK
    );
    assert_eq!(guest.u32_at(OUT), 0);
    let unsignaled = guest.call("CreateEventW", &[0, 0, 0, 0]);
    guest.memory.write_u64(SCRATCH + 0x80, unsignaled).unwrap();
    assert_eq!(
        guest.call("CoWaitForMultipleHandles", &[0, 0, 1, SCRATCH + 0x80, OUT]),
        RPC_S_CALLPENDING
    );
    assert_eq!(
        guest.call("CoWaitForMultipleHandles", &[0, 0, 0, SCRATCH + 0x80, OUT]),
        0x8001_0102
    );
    assert_eq!(guest.call("CloseHandle", &[event]), 1);
    assert_eq!(guest.call("CloseHandle", &[unsignaled]), 1);
}

#[test]
fn memory_stream_vtable_read_write_seek_stat_and_cleanup() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let stream = create_stream(&mut guest);
    guest.memory.write_bytes(BUFFER, b"abcdef").unwrap();
    assert_eq!(invoke(&mut guest, WRITE, stream, BUFFER, 3, 0), 0);
    assert_eq!(invoke(&mut guest, SEEK, stream, 0, 0, OUT + 8), 0);
    assert_eq!(guest.u64_at(OUT + 8), 0);
    guest.memory.write_bytes(BUFFER + 0x20, &[0; 8]).unwrap();
    assert_eq!(
        invoke(&mut guest, READ, stream, BUFFER + 0x20, 6, OUT + 0x10),
        0
    );
    assert_eq!(guest.u32_at(OUT + 0x10), 3);
    assert_eq!(&read(&guest, BUFFER + 0x20, 3), b"abc");
    assert_eq!(invoke(&mut guest, ADDREF, stream, 0, 0, 0), 2);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);
    assert!(
        guest.memory.read_u64(stream).is_err(),
        "final release unmaps object memory"
    );
}

fn read(guest: &Guest, address: u64, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    guest.memory.read_bytes(address, &mut bytes).unwrap();
    bytes
}

#[test]
fn free_threaded_marshaler_has_guest_vtable_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    assert_eq!(guest.call("CoCreateFreeThreadedMarshaler", &[0, OUT]), S_OK);
    let marshaler = guest.u64_at(OUT);
    assert_ne!(marshaler, 0);
    assert_eq!(invoke(&mut guest, ADDREF, marshaler, 0, 0, 0), 2);
    assert_eq!(invoke(&mut guest, RELEASE, marshaler, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, marshaler, 0, 0, 0), 0);
}

#[test]
fn inproc_marshaling_round_trips_host_objects_and_releases_streams() {
    let mut guest = Guest::new(IMPORTS, &routines());
    guest.memory.write_bytes(IID, &iid_stream()).unwrap();
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), S_OK);
    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoGetMarshalSizeMax", &[OUT, IID, stream, 3, 0, 0]),
        S_OK
    );
    assert_eq!(guest.u32_at(OUT), 32);
    assert_eq!(
        guest.call("CoGetMarshalSizeMax", &[OUT, IID, stream, 0, 0, 0]),
        CO_E_NOT_SUPPORTED
    );
    assert_eq!(
        guest.call("CoGetMarshalSizeMax", &[OUT, IID, 0xdead_beef, 3, 0, 0]),
        E_INVALIDARG
    );

    assert_eq!(
        guest.call("CoMarshalInterface", &[stream, IID, stream, 3, 0, 0]),
        S_OK
    );
    assert_eq!(invoke(&mut guest, SEEK, stream, 0, 0, 0), S_OK);
    assert_eq!(
        guest.call("CoGetInterfaceAndReleaseStream", &[stream, IID, OUT]),
        S_OK
    );
    assert_eq!(guest.u64_at(OUT), stream);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);
    assert!(guest.memory.read_u64(stream).is_err());

    // CoUnmarshalInterface consumes the normal marshal reference but leaves the
    // stream object itself under the caller's ownership.
    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoMarshalInterface", &[stream, IID, stream, 3, 0, 0]),
        S_OK
    );
    assert_eq!(invoke(&mut guest, SEEK, stream, 0, 0, 0), S_OK);
    assert_eq!(
        guest.call("CoUnmarshalInterface", &[stream, IID, OUT]),
        S_OK
    );
    assert_eq!(guest.u64_at(OUT), stream);
    // Normal marshal data is one-shot. A second unmarshal must fail rather
    // than manufacturing another reference to the same object.
    assert_eq!(
        guest.call("CoUnmarshalInterface", &[stream, IID, OUT]),
        E_INVALIDARG
    );
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);

    // Explicitly releasing normal marshal data consumes the serialized
    // reference and invalidates the record against later unmarshaling.
    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoMarshalInterface", &[stream, IID, stream, 3, 0, 0]),
        S_OK
    );
    assert_eq!(invoke(&mut guest, SEEK, stream, 0, 0, 0), S_OK);
    assert_eq!(guest.call("CoReleaseMarshalData", &[stream]), S_OK);
    assert_eq!(
        guest.call("CoUnmarshalInterface", &[stream, IID, OUT]),
        E_INVALIDARG
    );
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);

    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoMarshalInterface", &[stream, IID, stream, 0, 0, 0]),
        CO_E_NOT_SUPPORTED
    );
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);
    guest.call("CoUninitialize", &[]);
}

#[test]
fn interthread_marshal_helper_creates_rewound_stream() {
    let mut guest = Guest::new(IMPORTS, &routines());
    guest.memory.write_bytes(IID, &iid_stream()).unwrap();
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), S_OK);
    let object = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoMarshalInterThreadInterfaceInStream", &[IID, object, OUT]),
        S_OK
    );
    let marshal_stream = guest.u64_at(OUT);
    assert_ne!(marshal_stream, 0);
    assert_ne!(marshal_stream, object);
    // The helper rewinds the stream, so the unmarshal helper can consume the
    // record immediately and then releases only the marshal stream object.
    assert_eq!(
        guest.call(
            "CoGetInterfaceAndReleaseStream",
            &[marshal_stream, IID, OUT]
        ),
        S_OK
    );
    assert_eq!(guest.u64_at(OUT), object);
    assert!(guest.memory.read_u64(marshal_stream).is_err());
    assert_eq!(invoke(&mut guest, RELEASE, object, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, object, 0, 0, 0), 0);
    guest.call("CoUninitialize", &[]);
}

#[test]
fn agile_reference_resolves_host_objects_with_reference_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    guest.memory.write_bytes(IID, &iid_stream()).unwrap();
    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("RoGetAgileReference", &[0, IID, stream, OUT]),
        S_OK
    );
    let agile = guest.u64_at(OUT);
    assert_ne!(agile, 0);
    guest.memory.write_bytes(IID + 0x20, &iid_stream()).unwrap();
    assert_eq!(invoke(&mut guest, READ, agile, IID + 0x20, OUT + 8, 0), 0); // Resolve is slot 3, same vtable offset as Read.
    assert_eq!(guest.u64_at(OUT + 8), stream);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 2); // initial + agile-held reference remain
    assert_eq!(invoke(&mut guest, RELEASE, agile, 0, 0, 0), 0);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);

    guest.memory.write_bytes(IID + 0x20, &iid_agile()).unwrap();
    assert_eq!(
        guest.call("RoGetAgileReference", &[9, IID + 0x20, 0xdead, OUT]),
        E_INVALIDARG
    );
}

#[test]
fn com_extension_rejects_foreign_objects_without_fabricating_marshaling() {
    let mut guest = Guest::new(IMPORTS, &routines());
    guest.memory.write_bytes(IID, &iid_stream()).unwrap();
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), S_OK);
    let stream = create_stream(&mut guest);
    assert_eq!(
        guest.call("CoMarshalInterface", &[stream, IID, 0xdead_beef, 3, 0, 0]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("RoGetAgileReference", &[0, IID, 0xdead_beef, OUT]),
        E_INVALIDARG
    );
    assert_eq!(invoke(&mut guest, QI, stream, IID, OUT + 0x10, 0), 0);
    assert_eq!(guest.u64_at(OUT + 0x10), stream);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, stream, 0, 0, 0), 0);
    guest.call("CoUninitialize", &[]);
}


#[test]
fn phoenix216_implicit_mta_activation_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let class = SCRATCH + 0x300;
    let iid = SCRATCH + 0x320;
    let object = OUT + 0x28;
    let args = [class, 0, 1, iid, object];
    guest.memory.write_bytes(class, &[0x7b; 16]).unwrap();
    guest.memory.write_bytes(iid, &guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46])).unwrap();
    assert_eq!(guest.call("CoCreateInstance", &args), CO_E_NOTINITIALIZED);
    assert_eq!(guest.call("CoIncrementMTAUsage", &[OUT + 0x10]), S_OK);
    let first = guest.u64_at(OUT + 0x10);
    assert_eq!(guest.call("CoIncrementMTAUsage", &[OUT + 0x18]), S_OK);
    let second = guest.u64_at(OUT + 0x18);
    assert_ne!(first, second);
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), S_OK);
    assert_eq!((guest.u32_at(OUT), guest.u32_at(OUT + 8)), (1, 1));
    // Cookie participation never registers an unknown class or grants trust.
    guest.memory.write_u64(object, 0x1234).unwrap();
    assert_eq!(guest.call("CoCreateInstance", &args), 0x8004_0154);
    assert_eq!(guest.u64_at(object), 0);
    guest.call("CoUninitialize", &[]); // no explicit reference to release
    assert_eq!(guest.call("CoDecrementMTAUsage", &[first]), S_OK);
    assert_eq!(guest.call("CoDecrementMTAUsage", &[first]), E_INVALIDARG);
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), S_OK);
    // Joining explicitly shares the live MTA and reports no implicit qualifier.
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), S_OK);
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), S_OK);
    assert_eq!(guest.u32_at(OUT + 8), 0);
    guest.call("CoUninitialize", &[]);
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), S_OK);
    assert_eq!(guest.u32_at(OUT + 8), 1);
    assert_eq!(guest.call("CoDecrementMTAUsage", &[second]), S_OK);
    assert_eq!(guest.call("CoGetApartmentType", &[OUT, OUT + 8]), CO_E_NOTINITIALIZED);
    assert_eq!(guest.call("CoCreateInstance", &args), CO_E_NOTINITIALIZED);
}
