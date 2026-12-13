#[test]
fn wave40_bvh_fixture_bridge() {
    const N: &str = "XboxBvhBuilder.dll";
    const F: &str = "xenora_bvh_fixture.dll";
    const C: &str = "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z";
    const D: &str = "??1XboxBvhBuilder@@QEAA@XZ";
    const W: &str = "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z";
    let mut g = Guest::new(
        &[
            (N, C),
            (N, D),
            (N, W),
            (F, "Reserve"),
            (F, "Release"),
            (F, "Prebuild"),
            (F, "Build"),
            (F, "ValidateCopy"),
        ],
        &[],
    );
    let o = SCRATCH;
    let input = o + 64;
    let blob = o + 128;
    let copy = o + 256;
    assert_eq!(g.call("Reserve", &[o]), 0);
    let h = g.u64_at(o);
    assert_ne!(h, 0);
    assert_eq!(g.call(C, &[h, 0, 0]), h);
    assert_eq!(g.call("Release", &[h]), 0x800700aa);
    g.call(W, &[h, 1]);
    assert_eq!(g.call("Prebuild", &[1, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    assert_eq!(g.u64_at(o + 8), 44);
    let mut bytes = [0; 28];
    bytes[..4].copy_from_slice(&7u32.to_le_bytes());
    g.memory.write_bytes(input, &bytes).unwrap();
    assert_eq!(g.call("Build", &[h, input, 1, blob, 43]), 0x8007007a);
    assert_eq!(g.call("Build", &[h, input, 1, blob, 44]), 0);
    assert_eq!(g.u64_at(blob + 8), 1 | (1u64 << 32));
    assert_eq!(g.call("ValidateCopy", &[blob, 44, copy, 44]), 0);
    let mut a = [0; 44];
    let mut b = [0; 44];
    g.memory.read_bytes(blob, &mut a).unwrap();
    g.memory.read_bytes(copy, &mut b).unwrap();
    assert_eq!(a, b);
    assert_eq!(&a[..4], b"XBVH");
    g.call(D, &[h]);
    assert_eq!(g.call("Release", &[h]), 0);
}

#[test]
fn wave42_gameinput_ordinal_alias() {
    use std::sync::Arc;
    use xenora_loader::import_table::ImportName;
    use xenora_loader::imports::ImportRegistry;
    use xenora_loader::pe::ParsedPe;
    use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let named = r
        .resolve("gameinput.dll", &ImportName::Name("GameInputCreate".into()))
        .unwrap();
    let ordinal = r.resolve("GameInput.dll", &ImportName::Ordinal(1)).unwrap();
    assert!(std::ptr::eq(named, ordinal));
    let (bytes, slots) = support::build_ordinal_image(&[("GameInput.dll", 1)]);
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut m = pe.load_into_memory(&bytes).unwrap().memory;
    assert_eq!(
        r.bind_imports(&pe, &bytes, support::BASE, &mut m).unwrap(),
        1
    );
    assert_ne!(m.read_u64(support::BASE + u64::from(slots[0])).unwrap(), 0);
}

#[test]
fn wave42_d3d_device_fixture() {
    const D: &str = "d3d12_xs.dll";
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (D, "D3D12ConfigureVirtualMemoryX"),
            (D, "D3D12XboxCreateDevice"),
            (F, "GetGraphicsHandle"),
            (F, "GetLogicalVa"),
            (F, "Release"),
        ],
        &[],
    );
    let cfg = SCRATCH;
    let params = SCRATCH + 64;
    let iid = SCRATCH + 128;
    let out = SCRATCH + 192;
    let mut w = [0; 24];
    w[..4].copy_from_slice(&0x314d5658u32.to_le_bytes());
    w[8..16].copy_from_slice(&0x10000000u64.to_le_bytes());
    w[16..24].copy_from_slice(&65536u64.to_le_bytes());
    g.memory.write_bytes(cfg, &w).unwrap();
    g.memory.write_u32(params, 0x31445658).unwrap();
    g.memory
        .write_bytes(iid, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46])
        .unwrap();
    assert_eq!(g.call("D3D12ConfigureVirtualMemoryX", &[cfg]), 0);
    assert_eq!(g.call("D3D12XboxCreateDevice", &[0, params, iid, out]), 0);
    let object = g.u64_at(out);
    assert_ne!(object, 0);
    assert_eq!(g.u64_at(object), object + 8);
    assert_eq!(g.call("GetGraphicsHandle", &[object, out]), 0);
    assert_ne!(g.u64_at(out), 0);
    assert_eq!(g.call("GetLogicalVa", &[object, out]), 0);
    assert_eq!(g.u64_at(out), 0x10000000);
    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid, out]),
        0x8007000e
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("Release", &[object]), 0);
    assert_eq!(g.call("D3D12XboxCreateDevice", &[0, params, iid, out]), 0);
    let second = g.u64_at(out);
    assert_eq!(g.call("Release", &[second]), 0);
    g.memory.write_u32(params, 0).unwrap();
    assert_eq!(
        g.call("D3D12XboxCreateDevice", &[0, params, iid, out]),
        0x80004001
    );
    g.memory.write_u32(cfg, 0).unwrap();
    assert_eq!(g.call("D3D12ConfigureVirtualMemoryX", &[cfg]), 0x80004001);
}

#[test]
fn wave45_bvh_batch_bridge() {
    const N: &str = "XboxBvhBuilder.dll";
    const F: &str = "xenora_bvh_fixture.dll";
    const C: &str = "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z";
    const D: &str = "??1XboxBvhBuilder@@QEAA@XZ";
    const B: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
    const P: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";
    const K: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z";
    const R: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z";
    const TAG: u64 = 0x5842_5648_3435_0001;
    let mut g = Guest::new(
        &[
            (N, C),
            (N, D),
            (N, B),
            (N, P),
            (N, K),
            (N, R),
            (F, "Reserve"),
            (F, "Release"),
        ],
        &[],
    );
    let o = SCRATCH;
    let input = o + 64;
    let desc = o + 128;
    let dst = o + 256;
    let dst2 = o + 320;
    let copy = o + 384;
    let restored = o + 448;
    assert_eq!(g.call("Reserve", &[o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call(C, &[h, 0, 0]), h);
    g.memory.write_u64(o + 16, 1).unwrap();
    g.call(P, &[h, o + 16, TAG, o + 24]);
    assert_eq!(g.u64_at(o + 24), 1);
    assert_eq!(g.u64_at(o + 32), 44);
    let mut primitive = [0; 28];
    primitive[..4].copy_from_slice(&5u32.to_le_bytes());
    g.memory.write_bytes(input, &primitive).unwrap();
    let rec = |src: u64, n: u64, d: u64, cap: u64| {
        [src, n, d, cap]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect::<Vec<u8>>()
    };
    g.memory.write_bytes(desc, &rec(input, 1, dst, 44)).unwrap();
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst2, 43))
        .unwrap();
    // A bad second record must not write the first result.
    g.fails(B, &[h, TAG, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst, 44))
        .unwrap();
    g.fails(B, &[h, TAG, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.memory
        .write_bytes(desc + 32, &rec(input, 1, dst2, 44))
        .unwrap();
    g.fails(B, &[h, 0, 2, desc]);
    assert_eq!(g.u64_at(dst), 0);
    g.call(B, &[h, TAG, 2, desc]);
    g.call(K, &[h, TAG, copy, dst, 0x5842_3435]);
    g.memory
        .write_bytes(desc, &rec(copy, 44, restored, 44))
        .unwrap();
    assert_eq!(g.call(R, &[h, TAG, 1, desc, 0]), 0);
    let mut expected = [0; 44];
    g.memory.read_bytes(dst, &mut expected).unwrap();
    assert_eq!(&expected[..4], b"XBVH");
    for p in [dst2, copy, restored] {
        let mut actual = [0; 44];
        g.memory.read_bytes(p, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }
    g.memory.write_bytes(copy, b"BAD!").unwrap();
    assert_eq!(g.call(R, &[h, TAG, 1, desc, 0]), 0x80070057);
    let mut actual = [0; 44];
    g.memory.read_bytes(restored, &mut actual).unwrap();
    assert_eq!(actual, expected);
    g.call(D, &[h]);
    assert_eq!(g.call("Release", &[h]), 0);
}

#[test]
fn wave91_sparse_memory_fixture_contract() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "ReserveSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
            (F, "FillGuestMemoryFixture"),
        ],
        &[],
    );

    assert_ne!(g.call("ConfigureSparseFixture", &[0, 4]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);

    let a = g.call("ReserveSparseFixture", &[0, 65536]);
    let b = g.call("CommitSparseFixture", &[8 << 20]);

    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert!(g.memory.read_u8(a).is_err());
    assert_eq!(g.u64_at(b), 0);

    g.memory.write_u64(b + 4093, 0x123456789abcdef0).unwrap();
    assert_eq!(g.u64_at(b + 4093), 0x123456789abcdef0);

    assert_eq!(g.call("FillGuestMemoryFixture", &[b, 8 << 20, 0]), 0);
    assert_eq!(g.u64_at(b + 4093), 0);

    assert_eq!(g.call("ReleaseSparseReservation", &[b + 1]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[b]), 1);
    assert!(g.memory.read_u8(b).is_err());

    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 0);
}

// Independently authored software-memory contracts; no native Xbox ABI claim.
#[test]
fn wave92_sparse_crt_memset_contract() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
            ("ucrtbase.dll", "memset"),
        ],
        &[],
    );
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let size = 32u64 << 20;
    let p = g.call("CommitSparseFixture", &[size]);
    assert_ne!(p, 0);
    assert_eq!(g.call("memset", &[p + 4093, 0x1ab, 10]), p + 4093);
    assert_eq!(g.memory.read_u8(p + 4092), Ok(0));
    assert_eq!(g.memory.read_u8(p + 4093), Ok(0xab));
    assert_eq!(g.memory.read_u8(p + 4102), Ok(0xab));
    assert_eq!(g.memory.read_u8(p + 4103), Ok(0));
    g.memory.write_u8(p + size - 1, 0x22).unwrap();
    assert_eq!(g.call("memset", &[p, 0, size]), p);
    assert_eq!(g.memory.read_u8(p + 4093), Ok(0));
    assert_eq!(g.memory.read_u8(p + size - 1), Ok(0));
    assert_eq!(g.call("memset", &[0, 0, 0]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}

#[test]
fn wave92_sparse_large_reservation_and_reuse() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "ReserveSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
        ],
        &[],
    );
    let size = 24u64 << 30;
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let a = g.call("ReserveSparseFixture", &[0, size]);
    let b = g.call("ReserveSparseFixture", &[0, size]);
    assert_ne!(a, 0);
    assert_eq!(b, a + size);
    assert!(g.memory.read_u8(a).is_err());
    assert!(g.memory.read_u8(b).is_err());
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a + 65536]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert_eq!(g.call("ReserveSparseFixture", &[0, size]), a);
    let c = g.call("CommitSparseFixture", &[65536]);
    assert_ne!(c, 0);
    assert!(c >= b + size);
    assert_eq!(g.u64_at(c), 0);
    assert!(g.memory.fetch_instruction_byte(c).is_err());
    for p in [a, b, c] {
        assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
    }
}

#[test]
fn wave92_sparse_commit_isolation_and_reclaim() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "ConfigureSparseFixture"),
            (F, "CommitSparseFixture"),
            (F, "ReleaseSparseReservation"),
        ],
        &[],
    );
    assert_eq!(g.call("CommitSparseFixture", &[65536]), 0);
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    assert_eq!(g.call("CommitSparseFixture", &[0]), 0);
    assert_eq!(g.call("CommitSparseFixture", &[65535]), 0);
    let a = g.call("CommitSparseFixture", &[20 << 20]);
    let b = g.call("CommitSparseFixture", &[65536]);
    assert_ne!(a, 0);
    assert_ne!(b, 0);
    assert!(b >= a + (20 << 20) || b + 65536 <= a);
    g.memory.write_u64(a + 4093, 0x1234567890abcdef).unwrap();
    assert_eq!(g.u64_at(a + 4093), 0x1234567890abcdef);
    assert_eq!(g.u64_at(b), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[a]), 1);
    assert!(g.memory.read_u8(a).is_err());
    let again = g.call("CommitSparseFixture", &[20 << 20]);
    assert_eq!(again, a);
    assert_eq!(g.u64_at(again + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[again]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[b]), 1);
}

#[test]
fn wave11_anonymous_pipe_mode_and_missing_server() {
    const API: &str = "api-ms-win-core-namedpipe-l1-1-0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        ("kernel32.dll", "CreatePipe"),
        ("kernel32.dll", "GetLastError"),
        (API, "SetNamedPipeHandleState"),
        (API, "WaitNamedPipeW"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let r = SCRATCH + 0x100;
    let w = r + 8;
    let mode = r + 16;
    let name = r + 32;
    assert_eq!(g.call("CreatePipe", &[r, w, 0, 0]), 1);
    let handle = g.u64_at(r);
    g.memory.write_u32(mode, 0).unwrap();
    assert_eq!(g.call("SetNamedPipeHandleState", &[handle, mode, 0, 0]), 1);
    g.memory.write_u32(mode, 2).unwrap();
    assert_eq!(g.call("SetNamedPipeHandleState", &[handle, mode, 0, 0]), 0);
    assert_eq!(g.error(), 50);
    let mut units: Vec<u16> = r"\\.\pipe\xenora-test".encode_utf16().collect();
    units.push(0);
    for (i, u) in units.into_iter().enumerate() {
        g.memory.write_u16(name + 2 * i as u64, u).unwrap();
    }
    assert_eq!(g.call("WaitNamedPipeW", &[name, 0xffff_ffff]), 0);
    assert_eq!(g.error(), 2);
    assert_eq!(g.call("SetNamedPipeHandleState", &[0, 0, 0, 0]), 0);
    assert_eq!(g.error(), 6);
}

#[test]
fn wave13_trace_level_filter_and_literal_boundary() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCSettingsGetTraceLevel"),
        ("libHttpClient.GDK.dll", "HCSettingsSetTraceLevel"),
        ("libHttpClient.GDK.dll", "HCTraceSetEtwEnabled"),
        ("libHttpClient.GDK.dll", "HCTraceImplMessage"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let area = SCRATCH + 0x200;
    let name = SCRATCH + 0x300;
    let format = SCRATCH + 0x400;
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.u32_at(out), 0);
    assert_eq!(g.call("HCTraceImplMessage", &[0, 4, 0]), 0);
    assert_eq!(g.call("HCSettingsSetTraceLevel", &[6]), 0x80070057);
    assert_eq!(g.call("HCSettingsSetTraceLevel", &[4]), 0);
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.u32_at(out), 4);
    g.memory.write_bytes(name, b"Fixture\0").unwrap();
    g.memory.write_u64(area, name).unwrap();
    g.memory.write_u32(area + 8, 4).unwrap();
    g.memory.write_bytes(format, b"literal 100%%\0").unwrap();
    assert_eq!(g.call("HCTraceImplMessage", &[area, 4, format]), 0);
    g.memory.write_bytes(format, b"unsupported %d\0").unwrap();
    assert_eq!(g.call("HCTraceImplMessage", &[area, 5, format]), 0);
    assert_eq!(
        g.fails("HCTraceImplMessage", &[area, 4, format]),
        support::RUNTIME_LIMIT
    );
    assert_eq!(g.call("HCTraceSetEtwEnabled", &[0]), 0);
    // Enabling is accepted (recorded toggle, no host ETW emission):
    // real titles enable ETW tracing during logging init at startup.
    assert_eq!(g.call("HCTraceSetEtwEnabled", &[1]), 0);
}

#[test]
fn wave23_six_noreturn_stl_helpers() {
    use support::{Guest, SCRATCH};
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", "?_Xbad_alloc@std@@YAXXZ"),
        ("msvcp140.dll", "?_Xbad_function_call@std@@YAXXZ"),
        ("msvcp140.dll", "?_Xinvalid_argument@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xlength_error@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xout_of_range@std@@YAXPEBD@Z"),
        ("msvcp140.dll", "?_Xruntime_error@std@@YAXPEBD@Z"),
    ];
    for &(_, symbol) in IMPORTS {
        let mut g = Guest::new(IMPORTS, &[]);
        g.memory
            .write_bytes(SCRATCH, b"wave23 original test\0")
            .unwrap();
        let _ = g.fails(symbol, &[SCRATCH]);
    }
}

#[test]
fn wave25_system_error_helpers_are_noreturn() {
    use support::Guest;
    const C: &str = "?_Throw_C_error@std@@YAXH@Z";
    const CPP: &str = "?_Throw_Cpp_error@std@@YAXH@Z";
    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", C), ("msvcp140.dll", CPP)];
    for (symbol, code) in [(C, 1), (C, 2), (C, 3), (C, 4), (CPP, 0), (CPP, 6)] {
        let mut g = Guest::new(IMPORTS, &[]);
        let _ = g.fails(symbol, &[code]);
    }
    let mut g = Guest::new(IMPORTS, &[]);
    assert_eq!(g.fails(C, &[0]), xenora_loader::ExitReason::ProcessExit(3));
}

#[test]
fn wave29_texture_upload_fixture_roundtrip() {
    const IMPORTS: &[(&str, &str)] = &[
        ("xenora_texture_layout_fixture.dll", "TextureLayoutInfo"),
        (
            "xenora_texture_layout_fixture.dll",
            "TextureSubresourceInfo",
        ),
        ("xenora_texture_layout_fixture.dll", "PackTexture"),
        ("xenora_texture_layout_fixture.dll", "UnpackTexture"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = support::SCRATCH;
    for (i, v) in [61u32, 3, 2, 1, 1].iter().enumerate() {
        g.memory.write_u32(d + i as u64 * 4, *v).unwrap();
    }
    let info = d + 64;
    let src = d + 160;
    let pad = d + 256;
    let out = d + 1024;
    g.memory.write_bytes(src, &[1, 2, 3, 4, 5, 6]).unwrap();
    assert_eq!(g.call("TextureLayoutInfo", &[d, info]), 0);
    assert_eq!(
        [g.u64_at(info), g.u64_at(info + 8), g.u64_at(info + 16)],
        [1, 6, 512]
    );
    assert_eq!(g.call("TextureSubresourceInfo", &[d, 0, info]), 0);
    assert_eq!(g.u64_at(info + 32), 256);
    assert_eq!(g.call("PackTexture", &[d, src, 6, pad, 511]), 0x8007007a);
    assert_eq!(g.call("PackTexture", &[d, src, 6, pad, 512]), 0);
    assert_eq!(g.call("UnpackTexture", &[d, pad, 512, out, 6]), 0);
    let mut b = [0; 6];
    g.memory.read_bytes(out, &mut b).unwrap();
    assert_eq!(b, [1, 2, 3, 4, 5, 6]);
    assert_eq!(g.call("TextureSubresourceInfo", &[d, 1, info]), 0x80070057);
}

#[test]
fn wave2_file_mode_updates_guest_state() {
    const IMPORTS: &[(&str, &str)] = &[
        ("ucrtbase.dll", "__p__fmode"),
        ("api-ms-win-crt-stdio-l1-1-0.dll", "_set_fmode"),
    ];

    let mut guest = Guest::new(IMPORTS, &[]);
    let cell = guest.call("__p__fmode", &[]);

    assert_eq!(guest.call("_set_fmode", &[0x8000]), 0);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x8000);

    assert_eq!(guest.call("_set_fmode", &[0x4000]), 0);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x4000);

    assert_eq!(guest.call("_set_fmode", &[123]), 22);
    assert_eq!(guest.memory.read_u32(cell).unwrap(), 0x4000);
}

#[test]
fn wave5b_wide_stream_state() {
    const SET: &str = "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", SET)];

    let mut guest = Guest::new(IMPORTS, &[]);
    let ios = SCRATCH + 0x100;

    guest.memory.write_u32(ios + 16, 1).unwrap();
    guest.memory.write_u32(ios + 20, 0).unwrap();
    guest.memory.write_u64(ios + 72, SCRATCH + 0x500).unwrap();

    guest.call(SET, &[ios, 2, 0]);

    assert_eq!(guest.memory.read_u32(ios + 16).unwrap(), 3);

    guest.memory.write_u64(ios + 72, 0).unwrap();

    guest.call(SET, &[ios, 0, 0]);

    assert_eq!(guest.memory.read_u32(ios + 16).unwrap(), 7);

    guest.memory.write_u32(ios + 20, 4).unwrap();

    guest.fails(SET, &[ios, 4, 0]);
}

#[test]
fn wave5c_locale_copy_and_destructor() {
    const INIT: &str = "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z";
    const GET: &str = "?getloc@ios_base@std@@QEBA?AVlocale@2@XZ";
    const DTOR: &str = "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", INIT),
        ("msvcp140.dll", GET),
        ("msvcp140.dll", DTOR),
    ];
    let mut guest = Guest::new(IMPORTS, &[]);
    let ios = SCRATCH + 0x100;
    let result = SCRATCH + 0x300;
    guest.call(INIT, &[ios, 0, 0]);
    let wrapper = guest.memory.read_u64(ios + 64).unwrap();
    let imp = guest.memory.read_u64(wrapper).unwrap();
    let refs = guest.memory.read_u32(imp + 8).unwrap();
    assert_eq!(guest.call(GET, &[ios, result]), result);
    assert_eq!(guest.memory.read_u64(result).unwrap(), imp);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs + 1);
    guest.fails(GET, &[ios, wrapper]);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs + 1);
    guest.call(DTOR, &[ios]);
    assert_eq!(guest.memory.read_u32(imp + 8).unwrap(), refs);
    assert_eq!(guest.memory.read_u64(result).unwrap(), imp);
}

#[test]
fn wave7_response_provider_roundtrip() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCInitialize"),
        ("libHttpClient.GDK.dll", "HCHttpCallCreate"),
        ("libHttpClient.GDK.dll", "HCHttpCallCloseHandle"),
        ("libHttpClient.GDK.dll", "HCIsInitialized"),
        ("libHttpClient.GDK.dll", "HCHttpCallGetId"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseSetStatusCode"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetNetworkErrorCode",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetNetworkErrorCode",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetStatusCode"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetNumHeaders"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetPlatformNetworkErrorMessage",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseSetResponseBodyBytes",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseString",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetPlatformNetworkErrorMessage",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseBodyBytesSize",
        ),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetResponseBodyBytes",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseSetHeader"),
        ("libHttpClient.GDK.dll", "HCHttpCallResponseGetHeader"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetHeaderAtIndex",
        ),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let a = SCRATCH + 0x100;
    let b = SCRATCH + 0x110;
    let text = SCRATCH + 0x200;
    let value = SCRATCH + 0x300;
    let dest = SCRATCH + 0x400;
    assert_eq!(g.call("HCIsInitialized", &[]), 0);
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCIsInitialized", &[]), 1);
    assert_eq!(g.call("HCHttpCallCreate", &[a]), 0);
    let h = g.memory.read_u64(a).unwrap();
    assert_ne!(g.call("HCHttpCallGetId", &[h]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetStatusCode", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 0);
    assert_eq!(g.call("HCHttpCallResponseSetStatusCode", &[h, 418]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetStatusCode", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 418);
    assert_eq!(
        g.call(
            "HCHttpCallResponseSetNetworkErrorCode",
            &[h, 0x80004005, 99]
        ),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetNetworkErrorCode", &[h, a, b]),
        0
    );
    assert_eq!(g.memory.read_u32(a).unwrap(), 0x80004005);
    assert_eq!(g.memory.read_u32(b).unwrap(), 99);
    g.memory.write_bytes(text, b"fixture error\0").unwrap();
    assert_eq!(
        g.call(
            "HCHttpCallResponseSetPlatformNetworkErrorMessage",
            &[h, text]
        ),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetPlatformNetworkErrorMessage", &[h, a]),
        0
    );
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p).unwrap(), b'f');
    g.memory.write_bytes(text, b"a\0b").unwrap();
    assert_eq!(
        g.call("HCHttpCallResponseSetResponseBodyBytes", &[h, text, 3]),
        0
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytesSize", &[h, a]),
        0
    );
    assert_eq!(g.memory.read_u64(a).unwrap(), 3);
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytes", &[h, 2, dest, b]),
        0x80070057
    );
    assert_eq!(
        g.call("HCHttpCallResponseGetResponseBodyBytes", &[h, 3, dest, b]),
        0
    );
    assert_eq!(g.memory.read_u64(b).unwrap(), 3);
    let mut bytes = [0; 3];
    g.memory.read_bytes(dest, &mut bytes).unwrap();
    assert_eq!(&bytes, b"a\0b");
    assert_eq!(g.call("HCHttpCallResponseGetResponseString", &[h, a]), 0);
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p + 3).unwrap(), 0);
    g.memory.write_bytes(text, b"X-Test\0").unwrap();
    g.memory.write_bytes(value, b"yes\0").unwrap();
    assert_eq!(g.call("HCHttpCallResponseSetHeader", &[h, text, value]), 0);
    assert_eq!(g.call("HCHttpCallResponseGetNumHeaders", &[h, a]), 0);
    assert_eq!(g.memory.read_u32(a).unwrap(), 1);
    g.memory.write_bytes(text, b"x-test\0").unwrap();
    assert_eq!(g.call("HCHttpCallResponseGetHeader", &[h, text, a]), 0);
    let p = g.memory.read_u64(a).unwrap();
    assert_eq!(g.memory.read_u8(p).unwrap(), b'y');
    assert_eq!(
        g.call("HCHttpCallResponseGetHeaderAtIndex", &[h, 0, a, b]),
        0
    );
    assert_eq!(g.memory.read_u64(b).unwrap(), p);
    assert_eq!(
        g.call("HCHttpCallResponseGetHeaderAtIndex", &[h, 1, a, b]),
        0x80070057
    );
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    assert_eq!(
        g.call("HCHttpCallResponseGetStatusCode", &[h, a]),
        0x80070057
    );
}

#[test]
fn wave98_unknown_native_vm_descriptor_is_unchanged() {
    let mut g = Guest::new(&[("d3d12_xs.dll", "D3D12ConfigureVirtualMemoryX")], &[]);
    let mut bytes = [0u8; 32];
    bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
    bytes[16..].fill(0x5a);
    g.memory.write_bytes(SCRATCH, &bytes).unwrap();
    assert_eq!(
        g.call("D3D12ConfigureVirtualMemoryX", &[SCRATCH]),
        0x80004001
    );
    let mut after = [0u8; 32];
    g.memory.read_bytes(SCRATCH, &mut after).unwrap();
    assert_eq!(after, bytes);
}


// Independently authored sparse-memory fixture, not a native Xbox ABI.
#[test]
fn wave101_reserved_sparse_guest_lifecycle() {
    use support::Guest;
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseFixture"),
        (F, "ReserveSparseFixture"),
        (F, "CommitReservedSparseFixture"),
        (F, "ReleaseSparseReservation"),
        ("ucrtbase.dll", "memset"),
    ], &[]);
    let size = 2u64 << 20;
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let base = g.call("ReserveSparseFixture", &[0, size]);
    assert_ne!(base, 0);
    assert!(g.memory.read_u8(base).is_err());
    assert_eq!(g.call("CommitReservedSparseFixture", &[base + 65536]), 0);
    assert_eq!(g.call("ReserveSparseFixture", &[base, size]), 0);
    assert_eq!(g.call("CommitReservedSparseFixture", &[base]), base);
    assert_eq!(g.call("CommitReservedSparseFixture", &[base]), 0);
    assert_eq!(g.u64_at(base + 4093), 0);
    assert_eq!(g.call("memset", &[base + 4093, 0x5a, 8]), base + 4093);
    assert_eq!(g.u64_at(base + 4093), 0x5a5a5a5a5a5a5a5a);
    assert_eq!(g.call("memset", &[base, 0, size]), base);
    assert_eq!(g.u64_at(base + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[base + 1]), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[base]), 1);
    assert!(g.memory.read_u8(base).is_err());
    assert_eq!(g.call("ReserveSparseFixture", &[base, size]), base);
    assert_eq!(g.call("ReleaseSparseReservation", &[base]), 1);
}


#[test]
fn wave103_sparse_decommit_and_usage_fixture() {
    use support::{Guest, SCRATCH};
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseFixture"), (F, "CommitSparseFixture"),
        (F, "CommitReservedSparseFixture"), (F, "DecommitSparseFixture"),
        (F, "QuerySparseUsageFixture"), (F, "ReleaseSparseReservation"),
    ], &[]);
    let out = SCRATCH + 128;
    let size = 2u64 << 20;
    assert_eq!(g.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    let p = g.call("CommitSparseFixture", &[size]);
    assert_ne!(p, 0);
    g.memory.write_u64(p + 4093, u64::MAX).unwrap();
    assert_eq!(g.call("QuerySparseUsageFixture", &[out]), 0);
    assert_eq!((g.u64_at(out), g.u64_at(out + 8)), (size, 8192));
    assert_eq!(g.call("QuerySparseUsageFixture", &[0]), 0x80070057);
    assert_eq!(g.call("DecommitSparseFixture", &[p + 1]), 0);
    assert_eq!(g.u64_at(p + 4093), u64::MAX);
    assert_eq!(g.call("DecommitSparseFixture", &[p]), 1);
    assert!(g.memory.read_u8(p).is_err());
    assert_eq!(g.call("QuerySparseUsageFixture", &[out]), 0);
    assert_eq!((g.u64_at(out), g.u64_at(out + 8)), (0, 0));
    assert_eq!(g.call("CommitReservedSparseFixture", &[p]), p);
    assert_eq!(g.u64_at(p + 4093), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}


#[test]
fn wave107_sparse_bounds_transaction() {
    use support::{Guest, SCRATCH};
    const F: &str = "xenora_d3d12_xs_fixture.dll";
    let mut g = Guest::new(&[
        (F, "ConfigureSparseBoundsFixture"),
        (F, "ReserveSparseFixture"),
        (F, "CommitSparseFixture"),
        (F, "ReleaseSparseReservation"),
    ], &[]);
    let out = SCRATCH + 128;
    let tag = 0x314d5658;
    g.memory.write_bytes(out - 8, &[0xa5; 32]).unwrap();
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[tag, 3, 0]), 0);
    assert_eq!(g.call("ReserveSparseFixture", &[0, 65536]), 0);
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[0, 3, out]), 0);
    assert_ne!(g.call("ConfigureSparseBoundsFixture", &[tag, 5, out]), 0);
    assert_eq!(g.u64_at(out), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.u64_at(out + 8), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.call("ConfigureSparseBoundsFixture", &[tag, 4, out]), 0);
    let low = g.u64_at(out);
    let high = g.u64_at(out + 8);
    assert_eq!((low, high), (0x10_0000_0000, 0x20_0000_0000 - 1));
    assert_eq!(g.u64_at(out - 8), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.u64_at(out + 16), 0xa5a5a5a5a5a5a5a5);
    assert_eq!(g.call("ConfigureSparseBoundsFixture", &[tag, 3, out]), 0x800700aa);
    assert_eq!((g.u64_at(out), g.u64_at(out+8)), (low, high));
    let p = g.call("ReserveSparseFixture", &[low, 65536]);
    assert_eq!(p, low);
    assert!(g.memory.read_u8(p).is_err());
    let q = g.call("CommitSparseFixture", &[65536]);
    assert!(q >= low + 65536 && q <= high);
    assert_eq!(g.u64_at(q), 0);
    assert_eq!(g.call("ReleaseSparseReservation", &[q]), 1);
    assert_eq!(g.call("ReleaseSparseReservation", &[p]), 1);
}
