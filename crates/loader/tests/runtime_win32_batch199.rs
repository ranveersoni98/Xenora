// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::{
    ImportRegistry,
    imports::ServiceStatus,
    services::{MockClock, ServicesState, register_standard_services},
};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
const C: &str = "api-ms-win-eventing-classicprovider-l1-1-0.dll";
const GDI: &str = "gdiplus.dll";
const CALLS: &[(&str, &str)] = &[
    ("ntdll.dll", "RtlDllShutdownInProgress"),
    ("rpcrt4.dll", "I_RpcExceptionFilter"),
    ("api-ms-win-security-base-l1-1-0.dll", "CreateWellKnownSid"),
    (COM, "CoEnableCallCancellation"),
    (COM, "CoDisableCallCancellation"),
    (COM, "CoCancelCall"),
    (COM, "CoGetCallContext"),
    (C, "RegisterTraceGuidsW"),
    (C, "UnregisterTraceGuids"),
    (C, "GetTraceLoggerHandle"),
    (C, "GetTraceEnableFlags"),
    (C, "GetTraceEnableLevel"),
    ("api-ms-win-eventing-provider-l1-1-0.dll", "EventWriteEx"),
    (
        "api-ms-win-crt-stdio-l1-1-0.dll",
        "__stdio_common_vsnprintf_s",
    ),
    (GDI, "GdipLoadImageFromFile"),
    (GDI, "GdipGetImageWidth"),
    (GDI, "GdipGetImageHeight"),
    (GDI, "GdipCloneImage"),
    (GDI, "GdipDisposeImage"),
    (GDI, "GdiplusStartup"),
    (GDI, "GdiplusShutdown"),
    ("ole32.dll", "CoInitializeEx"),
    ("ole32.dll", "CoUninitialize"),
    ("kernel32.dll", "GetLastError"),
];
#[test]
fn bindings() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    for &(m, s) in &CALLS[..19] {
        assert!(
            r.binding(m, s)
                .is_some_and(|d| d.status != ServiceStatus::Stub),
            "{m}!{s}"
        );
    }
}
#[test]
fn sid_and_rpc() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_u32(p, 0).unwrap();
    assert_eq!(g.call("CreateWellKnownSid", &[1, 0, 0, p]), 0);
    assert_eq!(g.u32_at(p), 12);
    assert_eq!(g.error(), 122);
    assert_eq!(g.call("CreateWellKnownSid", &[1, 0, p + 32, p]), 1);
    assert_eq!(g.u16_at(p + 32), 0x0101);
    assert_eq!(g.call("I_RpcExceptionFilter", &[0xc0000005]), 0);
    assert_eq!(g.call("I_RpcExceptionFilter", &[1722]), 1);
    assert_eq!(g.call("RtlDllShutdownInProgress", &[]), 0);
}
#[test]
fn trace_settings() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert!(g.state.provision_classic_trace(77, 8));
    assert!(g.state.configure_classic_trace199(77, 0x1234, 5));
    g.memory.write_u32(p, 48).unwrap();
    g.memory.write_u64(p + 8, 77).unwrap();
    assert_eq!(g.call("GetTraceLoggerHandle", &[p]), 77);
    assert_eq!(g.call("GetTraceEnableFlags", &[77]), 0x1234);
    assert_eq!(g.call("GetTraceEnableLevel", &[77]), 5);
    assert_eq!(g.call("GetTraceEnableLevel", &[999]), 0);
    assert_eq!(g.error(), 6);
    assert_eq!(g.call("EventWriteEx", &[0, 0, 0, 0, 0, 0, 0, 0]), 6);
}
#[test]
fn classic_registration() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_u32(p, 1).unwrap();
    assert_eq!(
        g.call("RegisterTraceGuidsW", &[0, 0, p, 0, 0, 0, 0, p + 32]),
        0
    );
    let h = g.u64_at(p + 32);
    assert_ne!(h, 0);
    assert_eq!(g.call("UnregisterTraceGuids", &[h]), 0);
    assert_eq!(g.call("UnregisterTraceGuids", &[h]), 6);
}
#[test]
fn com_no_transport() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    assert_eq!(g.call("CoInitializeEx", &[0, 0]), 0);
    assert_eq!(g.call("CoEnableCallCancellation", &[0]), 0);
    assert_eq!(g.call("CoEnableCallCancellation", &[0]), 0);
    assert_eq!(g.call("CoDisableCallCancellation", &[0]), 0);
    assert_eq!(g.call("CoCancelCall", &[0, 0]), 0x80004002);
    assert_eq!(g.call("CoDisableCallCancellation", &[0]), 0);
    assert_eq!(g.call("CoCancelCall", &[0, 0]), 0x80010140);
    assert_eq!(g.call("CoGetCallContext", &[p, p + 32]), 0x80004002);
    assert_eq!(g.u64_at(p + 32), 0);
    g.call("CoUninitialize", &[]);
}
#[test]
fn bmp_lifetime() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let mut b = vec![0u8; 62];
    b[..2].copy_from_slice(b"BM");
    b[2..6].copy_from_slice(&62u32.to_le_bytes());
    b[10..14].copy_from_slice(&54u32.to_le_bytes());
    b[14..18].copy_from_slice(&40u32.to_le_bytes());
    b[18..22].copy_from_slice(&2u32.to_le_bytes());
    b[22..26].copy_from_slice(&1u32.to_le_bytes());
    b[26..28].copy_from_slice(&1u16.to_le_bytes());
    b[28..30].copy_from_slice(&24u16.to_le_bytes());
    g.state.set_spawn_image("c:\\fixture.bmp", &b);
    let s: Vec<u8> = "c:\\fixture.bmp"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p + 64, &s).unwrap();
    g.memory.write_u32(p + 32, 1).unwrap();
    assert_eq!(g.call("GdiplusStartup", &[p, p + 32, 0]), 0);
    let token = g.u64_at(p);
    assert_eq!(g.call("GdipLoadImageFromFile", &[p + 64, p + 128]), 0);
    let img = g.u64_at(p + 128);
    assert_eq!(g.call("GdipGetImageWidth", &[img, p + 144]), 0);
    assert_eq!(g.u32_at(p + 144), 2);
    assert_eq!(g.call("GdipGetImageHeight", &[img, p + 144]), 0);
    assert_eq!(g.u32_at(p + 144), 1);
    assert_eq!(g.call("GdipCloneImage", &[img, p + 152]), 0);
    let clone = g.u64_at(p + 152);
    assert_ne!(img, clone);
    assert_eq!(g.call("GdipDisposeImage", &[img]), 0);
    assert_eq!(g.call("GdipDisposeImage", &[img]), 2);
    assert_eq!(g.call("GdipDisposeImage", &[clone]), 0);
    g.call("GdiplusShutdown", &[token]);
}
#[test]
fn secure_format() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_bytes(p, b"%d\0").unwrap();
    g.memory.write_u64(p + 32, 42).unwrap();
    assert_eq!(
        g.call(
            "__stdio_common_vsnprintf_s",
            &[0, p + 64, 16, 15, p, 0, p + 32]
        ),
        2
    );
    let mut b = [0; 3];
    g.memory.read_bytes(p + 64, &mut b).unwrap();
    assert_eq!(&b, b"42\0");
}
