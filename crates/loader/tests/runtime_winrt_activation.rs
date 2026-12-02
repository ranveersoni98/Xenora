// SPDX-License-Identifier: GPL-3.0-or-later

//! WinRT activation and restricted-error integration tests.

mod support;

use support::{Guest, SCRATCH, routine};

const COM: &str = "combase.dll";
const WINRT: &str = "combase.dll";
const OLE: &str = "oleaut32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (COM, "WindowsCreateString"),
    (COM, "WindowsDeleteString"),
    (COM, "WindowsGetStringLen"),
    (COM, "CoTaskMemFree"),
    (COM, "RoGetAgileReference"),
    (COM, "CoGetInterfaceAndReleaseStream"),
    (COM, "CoMarshalInterface"),
    (COM, "CreateStreamOnHGlobal"),
    (COM, "CoInitializeEx"),
    (COM, "CoUninitialize"),
    (WINRT, "RoInitialize"),
    (WINRT, "RoUninitialize"),
    (WINRT, "RoActivateInstance"),
    (WINRT, "RoGetActivationFactory"),
    ("wintypes.dll", "RoGetBufferMarshaler"),
    (WINRT, "GetRestrictedErrorInfo"),
    (WINRT, "SetRestrictedErrorInfo"),
    (WINRT, "RoOriginateError"),
    (WINRT, "RoOriginateErrorW"),
    (WINRT, "RoTransformError"),
    (WINRT, "IsErrorPropagationEnabled"),
    (WINRT, "RoGetMatchingRestrictedErrorInfo"),
    (WINRT, "RoReportFailedDelegate"),
    (OLE, "SysFreeString"),
    (OLE, "SysStringLen"),
    (OLE, "SysStringByteLen"),
];
const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_INVALIDARG: u64 = 0x8007_0057;
const REGDB_E_CLASSNOTREG: u64 = 0x8004_0154;
const CO_E_NOTINITIALIZED: u64 = 0x8004_01f0;
const E_FAIL: u64 = 0x8000_4005;
const E_NOTIMPL: u64 = 0x8000_4001;
const OUT: u64 = SCRATCH;
const ARG1: u64 = SCRATCH + 8;
const ARG2: u64 = SCRATCH + 0x10;
const ARG3: u64 = SCRATCH + 0x18;
const ARG4: u64 = SCRATCH + 0x20;
const TEXT: u64 = SCRATCH + 0x80;

fn wide(guest: &mut Guest, text: &str) -> u64 {
    let units: Vec<_> = text.encode_utf16().collect();
    for (i, unit) in units.iter().enumerate() {
        guest.memory.write_u16(TEXT + 2 * i as u64, *unit).unwrap();
    }
    guest
        .memory
        .write_u16(TEXT + 2 * units.len() as u64, 0)
        .unwrap();
    assert_eq!(
        guest.call("WindowsCreateString", &[TEXT, units.len() as u64, OUT]),
        0
    );
    guest.u64_at(OUT)
}

fn load_args() -> Vec<u8> {
    let mut code = Vec::new();
    for (reg, slot) in [(0x0cu8, 0u64), (0x14, 8), (0x04, 0x10), (0x0c, 0x18)] {
        if slot >= 0x10 {
            code.extend_from_slice(&[0x4c, 0x8b, reg, 0x25])
        } else {
            code.extend_from_slice(&[0x48, 0x8b, reg, 0x25])
        }
        code.extend_from_slice(&(SCRATCH + slot).to_le_bytes()[..4].to_vec());
    }
    code.extend_from_slice(&[0x48, 0x8b, 0x01]); // mov rax,[rcx]
    code
}
fn vtable_routine(offset: u8, five_args: bool) -> Vec<u8> {
    let mut code = Vec::new();
    if five_args {
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20]);
        code.extend_from_slice(&(ARG4 as u32).to_le_bytes());
    }
    code.extend(load_args());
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
        vtable_routine(16, false),
        vtable_routine(24, false),
        vtable_routine(32, false),
        vtable_routine(48, false),
        vtable_routine(56, false),
        vtable_routine(64, false),
        vtable_routine(24, true),
        vtable_routine(0, false),
        vtable_routine(8, false),
        vtable_routine(40, false),
    ]
}
const RELEASE: usize = 0;
const SLOT3: usize = 1;
const CLASSNAME: usize = 2;
const CAPACITY: usize = 3;
const LENGTH: usize = 4;
const PUTLENGTH: usize = 5;
const ERRORDETAILS: usize = 6;
const QUERYINTERFACE: usize = 7;
const ADDREF: usize = 8;
const STREAM_SEEK: usize = 9;
fn invoke(guest: &mut Guest, index: usize, object: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> u64 {
    for (address, value) in [
        (OUT, object),
        (ARG1, a1),
        (ARG2, a2),
        (ARG3, a3),
        (ARG4, a4),
    ] {
        guest.memory.write_u64(address, value).unwrap();
    }
    let (cpu, exit) = guest.execute(routine(index), 1000);
    assert_eq!(exit, xenora_loader::cpu::ExitReason::Halt);
    cpu.get(xenora_loader::cpu::Register::Rax)
}
fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let mut out = [0; 16];
    out[..4].copy_from_slice(&d1.to_le_bytes());
    out[4..6].copy_from_slice(&d2.to_le_bytes());
    out[6..8].copy_from_slice(&d3.to_le_bytes());
    out[8..].copy_from_slice(&d4);
    out
}

fn buffer_factory_iid() -> [u8; 16] {
    guid(
        0x905a0fe0,
        0xbc53,
        0x11df,
        [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
    )
}
fn buffer_byte_access_iid() -> [u8; 16] {
    guid(
        0x905a0fef,
        0xbc53,
        0x11df,
        [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
    )
}
fn unknown_iid() -> [u8; 16] {
    guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46])
}

#[test]
fn buffer_factory_views_and_byte_access_share_object_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let class = wide(&mut guest, "Windows.Storage.Streams.Buffer");
    assert_eq!(guest.call("RoInitialize", &[1]), 0);
    let activation_iid = guid(0x35, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    guest.memory.write_bytes(TEXT, &activation_iid).unwrap();
    assert_eq!(
        guest.call("RoGetActivationFactory", &[class, TEXT, OUT + 0x48]),
        0
    );
    let factory = guest.u64_at(OUT + 0x48);
    assert_ne!(factory, 0);

    // The factory object does not implement the buffer instance interface.
    guest
        .memory
        .write_bytes(TEXT, &buffer_byte_access_iid())
        .unwrap();
    assert_eq!(
        invoke(&mut guest, QUERYINTERFACE, factory, TEXT, OUT + 0x58, 0, 0),
        0x8000_4002
    );
    assert_eq!(guest.u64_at(OUT + 0x58), 0);

    // IActivationFactory and IBufferFactory are distinct views of one object.
    guest
        .memory
        .write_bytes(TEXT, &buffer_factory_iid())
        .unwrap();
    assert_eq!(
        invoke(&mut guest, QUERYINTERFACE, factory, TEXT, OUT + 0x58, 0, 0),
        0
    );
    let factory_view = guest.u64_at(OUT + 0x58);
    assert_ne!(factory_view, 0);
    assert_ne!(factory_view, factory);

    guest.memory.write_bytes(TEXT, &unknown_iid()).unwrap();
    assert_eq!(
        invoke(
            &mut guest,
            QUERYINTERFACE,
            factory_view,
            TEXT,
            OUT + 0x60,
            0,
            0
        ),
        0
    );
    assert_eq!(guest.u64_at(OUT + 0x60), factory);
    let returned_factory = guest.u64_at(OUT + 0x60);
    assert_eq!(invoke(&mut guest, RELEASE, returned_factory, 0, 0, 0, 0), 2);
    guest.memory.write_bytes(TEXT, &activation_iid).unwrap();
    assert_eq!(
        invoke(
            &mut guest,
            QUERYINTERFACE,
            factory_view,
            TEXT,
            OUT + 0x60,
            0,
            0
        ),
        0
    );
    assert_eq!(guest.u64_at(OUT + 0x60), factory);
    let returned_factory = guest.u64_at(OUT + 0x60);
    assert_eq!(invoke(&mut guest, RELEASE, returned_factory, 0, 0, 0, 0), 2);

    assert_eq!(
        invoke(&mut guest, CAPACITY, factory_view, 16, OUT + 0x50, 0, 0),
        0
    );
    let buffer = guest.u64_at(OUT + 0x50);
    assert_ne!(buffer, 0);
    guest
        .memory
        .write_bytes(TEXT, &buffer_byte_access_iid())
        .unwrap();
    assert_eq!(
        invoke(&mut guest, QUERYINTERFACE, buffer, TEXT, OUT + 0x68, 0, 0),
        0
    );
    let access = guest.u64_at(OUT + 0x68);
    assert_ne!(access, 0);
    assert_ne!(access, buffer);

    // In-process marshal records and agile references preserve the canonical
    // object while resolving back to the existing byte-access interface view.
    assert_eq!(guest.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(guest.call("CreateStreamOnHGlobal", &[0, 1, OUT + 0x30]), 0);
    let marshal_stream = guest.u64_at(OUT + 0x30);
    assert_eq!(
        guest.call(
            "CoMarshalInterface",
            &[marshal_stream, TEXT, access, 3, 0, 0]
        ),
        0
    );
    assert_eq!(
        invoke(&mut guest, STREAM_SEEK, marshal_stream, 0, 0, 0, 0),
        S_OK
    );
    assert_eq!(
        guest.call(
            "CoGetInterfaceAndReleaseStream",
            &[marshal_stream, TEXT, OUT + 0x38]
        ),
        0
    );
    assert_eq!(guest.u64_at(OUT + 0x38), access);
    let unmarshaled = guest.u64_at(OUT + 0x38);
    assert_eq!(invoke(&mut guest, RELEASE, unmarshaled, 0, 0, 0, 0), 2);

    assert_eq!(
        guest.call("RoGetAgileReference", &[0, TEXT, access, OUT + 0x30]),
        0
    );
    let agile = guest.u64_at(OUT + 0x30);
    assert_ne!(agile, 0);
    assert_eq!(invoke(&mut guest, SLOT3, agile, TEXT, OUT + 0x38, 0, 0), 0);
    assert_eq!(guest.u64_at(OUT + 0x38), access);
    let resolved = guest.u64_at(OUT + 0x38);
    assert_eq!(invoke(&mut guest, RELEASE, resolved, 0, 0, 0, 0), 3);
    assert_eq!(invoke(&mut guest, RELEASE, agile, 0, 0, 0, 0), 0);

    // Querying back to IBuffer returns the canonical buffer interface, and all
    // interface views share one object reference count.
    guest
        .memory
        .write_bytes(TEXT, &buffer_factory_iid())
        .unwrap();
    assert_eq!(
        invoke(&mut guest, QUERYINTERFACE, access, TEXT, OUT + 0x70, 0, 0),
        0x8000_4002,
        "IBufferFactory is not implemented by buffer instances"
    );
    let buffer_iid = guid(
        0x905a0fe1,
        0xbc53,
        0x11df,
        [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
    );
    guest.memory.write_bytes(TEXT, &buffer_iid).unwrap();
    assert_eq!(
        invoke(&mut guest, QUERYINTERFACE, access, TEXT, OUT + 0x70, 0, 0),
        0
    );
    assert_eq!(guest.u64_at(OUT + 0x70), buffer);
    let returned_buffer = guest.u64_at(OUT + 0x70);
    assert_eq!(invoke(&mut guest, RELEASE, returned_buffer, 0, 0, 0, 0), 2);
    assert_eq!(invoke(&mut guest, ADDREF, access, 0, 0, 0, 0), 3);
    assert_eq!(invoke(&mut guest, RELEASE, access, 0, 0, 0, 0), 2);

    // IBufferByteAccess::Buffer is slot 3 and exposes the backing allocation.
    assert_eq!(invoke(&mut guest, SLOT3, access, OUT + 0x78, 0, 0, 0), 0);
    let backing = guest.u64_at(OUT + 0x78);
    assert_ne!(backing, 0);
    assert_eq!(invoke(&mut guest, PUTLENGTH, buffer, 0, 0, 0, 0), 0);
    guest.memory.write_u8(backing, 1).unwrap();
    guest.memory.write_u8(backing + 10, 10).unwrap();
    assert_eq!(invoke(&mut guest, PUTLENGTH, buffer, 1, 0, 0, 0), 0);
    assert_eq!(guest.memory.read_u8(backing).unwrap(), 1);
    assert_eq!(guest.memory.read_u8(backing + 10).unwrap(), 10);

    // Releasing the IBuffer view does not invalidate the byte-access view;
    // both views share the same object lifetime.
    assert_eq!(invoke(&mut guest, RELEASE, buffer, 0, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, SLOT3, access, OUT + 0x78, 0, 0, 0), 0);
    assert_eq!(guest.u64_at(OUT + 0x78), backing);
    assert_eq!(invoke(&mut guest, RELEASE, access, 0, 0, 0, 0), 0);

    // Capacity zero is valid and still returns a non-null byte-access base.
    assert_eq!(
        invoke(&mut guest, CAPACITY, factory_view, 0, OUT + 0x50, 0, 0),
        0
    );
    let zero_buffer = guest.u64_at(OUT + 0x50);
    guest
        .memory
        .write_bytes(TEXT, &buffer_byte_access_iid())
        .unwrap();
    assert_eq!(
        invoke(
            &mut guest,
            QUERYINTERFACE,
            zero_buffer,
            TEXT,
            OUT + 0x68,
            0,
            0
        ),
        0
    );
    let zero_access = guest.u64_at(OUT + 0x68);
    assert_eq!(
        invoke(&mut guest, SLOT3, zero_access, OUT + 0x78, 0, 0, 0),
        0
    );
    assert_ne!(guest.u64_at(OUT + 0x78), 0);
    assert_eq!(invoke(&mut guest, RELEASE, zero_buffer, 0, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, zero_access, 0, 0, 0, 0), 0);

    assert_eq!(invoke(&mut guest, RELEASE, factory_view, 0, 0, 0, 0), 1);
    assert_eq!(invoke(&mut guest, RELEASE, factory, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("WindowsDeleteString", &[class]), 0);
    guest.call("CoUninitialize", &[]);
    guest.call("RoUninitialize", &[]);
}

#[test]
fn winrt_activation_registers_buffer_class_and_lifetime() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let class = wide(&mut guest, "Windows.Storage.Streams.Buffer");
    assert_eq!(
        guest.call("RoActivateInstance", &[class, OUT + 0x30]),
        CO_E_NOTINITIALIZED
    );
    assert_eq!(guest.call("RoInitialize", &[1]), 0);
    // Buffer is activatable only through IBufferFactory::Create(capacity);
    // default activation is an explicit E_NOTIMPL result, not a fabricated object.
    assert_eq!(
        guest.call("RoActivateInstance", &[class, OUT + 0x30]),
        E_NOTIMPL
    );
    assert_eq!(guest.u64_at(OUT + 0x30), 0);

    let activation_iid = guid(0x35, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    guest.memory.write_bytes(TEXT, &activation_iid).unwrap();
    assert_eq!(
        guest.call("RoGetActivationFactory", &[class, TEXT, OUT + 0x48]),
        0
    );
    let factory = guest.u64_at(OUT + 0x48);
    assert_ne!(factory, 0);
    // WinRT IInspectable methods occupy slots 3-5. GetIids returns a
    // CoTaskMem-owned interface array containing IActivationFactory.
    assert_eq!(
        invoke(&mut guest, SLOT3, factory, OUT + 0x58, OUT + 0x60, 0, 0),
        0
    );
    assert_eq!(guest.u32_at(OUT + 0x58), 2);
    let iids = guest.u64_at(OUT + 0x60);
    let mut returned = [0; 16];
    guest.memory.read_bytes(iids, &mut returned).unwrap();
    assert_eq!(returned, activation_iid);
    guest.memory.read_bytes(iids + 16, &mut returned).unwrap();
    assert_eq!(returned, buffer_factory_iid());
    guest.call("CoTaskMemFree", &[iids]);
    assert_eq!(
        invoke(&mut guest, CLASSNAME, factory, OUT + 0x40, 0, 0, 0),
        0
    );
    let name = guest.u64_at(OUT + 0x40);
    assert_eq!(guest.call("WindowsGetStringLen", &[name]), 30);
    assert_eq!(guest.call("WindowsDeleteString", &[name]), 0);
    // IActivationFactory::ActivateInstance is slot 6 (x64 offset 0x30).
    assert_eq!(
        invoke(&mut guest, CAPACITY, factory, OUT + 0x50, 0, 0, 0),
        E_NOTIMPL
    );
    assert_eq!(invoke(&mut guest, RELEASE, factory, 0, 0, 0, 0), 0);

    // Requesting IBufferFactory directly returns the parameterized factory.
    let buffer_factory_iid = guid(
        0x905a0fe0,
        0xbc53,
        0x11df,
        [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
    );
    guest.memory.write_bytes(TEXT, &buffer_factory_iid).unwrap();
    assert_eq!(
        guest.call("RoGetActivationFactory", &[class, TEXT, OUT + 0x48]),
        0
    );
    let factory = guest.u64_at(OUT + 0x48);
    assert_ne!(factory, 0);
    assert_eq!(
        invoke(&mut guest, CAPACITY, factory, 32, OUT + 0x50, 0, 0),
        0
    );
    let buffer = guest.u64_at(OUT + 0x50);
    assert_ne!(buffer, 0);
    assert_eq!(invoke(&mut guest, CAPACITY, buffer, OUT + 0x38, 0, 0, 0), 0);
    assert_eq!(guest.u32_at(OUT + 0x38), 32);
    assert_eq!(invoke(&mut guest, LENGTH, buffer, OUT + 0x38, 0, 0, 0), 0);
    assert_eq!(guest.u32_at(OUT + 0x38), 0);
    assert_eq!(invoke(&mut guest, PUTLENGTH, buffer, 17, 0, 0, 0), 0);
    assert_eq!(invoke(&mut guest, LENGTH, buffer, OUT + 0x38, 0, 0, 0), 0);
    assert_eq!(guest.u32_at(OUT + 0x38), 17);
    assert_eq!(
        invoke(&mut guest, PUTLENGTH, buffer, 33, 0, 0, 0),
        E_INVALIDARG
    );
    assert_eq!(
        invoke(&mut guest, CLASSNAME, buffer, OUT + 0x40, 0, 0, 0),
        0
    );
    let name = guest.u64_at(OUT + 0x40);
    assert_eq!(guest.call("WindowsGetStringLen", &[name]), 30);
    assert_eq!(guest.call("WindowsDeleteString", &[name]), 0);
    assert_eq!(invoke(&mut guest, RELEASE, buffer, 0, 0, 0, 0), 0);
    assert_eq!(invoke(&mut guest, RELEASE, factory, 0, 0, 0, 0), 0);

    let bad = wide(&mut guest, "Contoso.DoesNotExist");
    assert_eq!(
        guest.call("RoActivateInstance", &[bad, OUT + 0x30]),
        REGDB_E_CLASSNOTREG
    );
    assert_eq!(guest.call("WindowsDeleteString", &[bad]), 0);
    assert_eq!(guest.call("WindowsDeleteString", &[class]), 0);
    guest.call("RoUninitialize", &[]);
}

#[test]
fn buffer_marshaler_is_a_real_owned_object_with_explicit_unsupported_methods() {
    let mut guest = Guest::new(IMPORTS, &routines());
    assert_eq!(guest.call("RoGetBufferMarshaler", &[OUT]), 0);
    let marshaler = guest.u64_at(OUT);
    assert_ne!(marshaler, 0);
    assert_ne!(
        invoke(&mut guest, SLOT3, marshaler, 0, 0, 0, 0),
        0,
        "IMarshal wire methods fail explicitly"
    );
    assert_eq!(invoke(&mut guest, RELEASE, marshaler, 0, 0, 0, 0), 0);
}

#[test]
fn restricted_error_objects_round_trip_details_and_thread_state() {
    let mut guest = Guest::new(IMPORTS, &routines());
    let message = wide(&mut guest, "bad input");
    assert_eq!(guest.call("IsErrorPropagationEnabled", &[]), 1);
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_FALSE);
    assert_eq!(
        guest.call("RoOriginateError", &[E_FAIL as u32 as u64, message]),
        1
    );
    assert_eq!(
        guest.call(
            "RoGetMatchingRestrictedErrorInfo",
            &[E_FAIL as u32 as u64, OUT + 0x28]
        ),
        S_OK
    );
    let matching = guest.u64_at(OUT + 0x28);
    assert_ne!(matching, 0);
    assert_eq!(invoke(&mut guest, RELEASE, matching, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_OK);
    let info = guest.u64_at(OUT + 0x30);
    assert_ne!(info, 0);
    assert_eq!(
        invoke(
            &mut guest,
            ERRORDETAILS,
            info,
            OUT + 0x38,
            OUT + 0x40,
            OUT + 0x48,
            OUT + 0x50
        ),
        0
    );
    let description = guest.u64_at(OUT + 0x38);
    assert_eq!(guest.u32_at(OUT + 0x40), E_FAIL as u32);
    assert_eq!(guest.call("SysStringLen", &[description]), 9);
    assert_eq!(guest.call("SysStringByteLen", &[description]), 18);
    guest.call("SysFreeString", &[description]);
    guest.call("SysFreeString", &[guest.u64_at(OUT + 0x48)]);
    assert_eq!(guest.call("RoReportFailedDelegate", &[0, info]), 0);
    assert_eq!(guest.call("SetRestrictedErrorInfo", &[info]), 0);
    assert_eq!(invoke(&mut guest, RELEASE, info, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_OK);
    let object = guest.u64_at(OUT + 0x30);
    assert_eq!(invoke(&mut guest, RELEASE, object, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_FALSE);
    assert_eq!(
        guest.call(
            "RoTransformError",
            &[E_FAIL as u32 as u64, E_FAIL as u32 as u64, message]
        ),
        0
    );
    assert_eq!(
        guest.call(
            "RoTransformError",
            &[E_FAIL as u32 as u64, E_INVALIDARG as u32 as u64, message]
        ),
        1
    );
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_OK);
    let object = guest.u64_at(OUT + 0x30);
    assert_eq!(invoke(&mut guest, RELEASE, object, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("WindowsDeleteString", &[message]), 0);
}

#[test]
fn originate_error_w_bounds_and_truncates_messages() {
    let mut guest = Guest::new(IMPORTS, &routines());
    for (i, unit) in "abcdef".encode_utf16().chain([0]).enumerate() {
        guest.memory.write_u16(TEXT + 2 * i as u64, unit).unwrap();
    }
    assert_eq!(
        guest.call("RoOriginateErrorW", &[E_FAIL as u32 as u64, 0, TEXT]),
        1
    );
    assert_eq!(guest.call("GetRestrictedErrorInfo", &[OUT + 0x30]), S_OK);
    let info = guest.u64_at(OUT + 0x30);
    assert_eq!(
        invoke(
            &mut guest,
            ERRORDETAILS,
            info,
            OUT + 0x38,
            OUT + 0x40,
            OUT + 0x48,
            OUT + 0x50
        ),
        0
    );
    assert_eq!(guest.call("SysStringLen", &[guest.u64_at(OUT + 0x38)]), 6);
    guest.call("SysFreeString", &[guest.u64_at(OUT + 0x38)]);
    guest.call("SysFreeString", &[guest.u64_at(OUT + 0x48)]);
    assert_eq!(invoke(&mut guest, RELEASE, info, 0, 0, 0, 0), 0);
    assert_eq!(guest.call("RoOriginateErrorW", &[0, 3, TEXT]), 0);
    assert_eq!(
        guest.call(
            "RoGetMatchingRestrictedErrorInfo",
            &[E_FAIL as u32 as u64, OUT + 0x30]
        ),
        S_FALSE
    );
}
