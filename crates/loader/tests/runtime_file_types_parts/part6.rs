#[test]
fn wave19_gameinput_empty_device_lifetime() {
    const D: &str = "gameinput.dll";
    const P: &str = "xenora_gameinput_v0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "GameInputCreate"),
        (P, "InputQueryInterface"),
        (P, "InputAddRef"),
        (P, "InputRelease"),
        (P, "InputGetCurrentTimestamp"),
        (P, "InputGetCurrentReading"),
        (P, "InputFindDeviceFromId"),
        (P, "InputCreateAggregateDevice"),
        (P, "InputSetFocusPolicy"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let iid = out + 32;
    g.memory
        .write_bytes(
            iid,
            &[
                0x7e, 0x2a, 0xbe, 0x11, 0x54, 0x42, 0x5a, 0x44, 0x9c, 0x09, 0xff, 0xc4, 0x0f, 0,
                0x69, 0x18,
            ],
        )
        .unwrap();
    assert_eq!(g.call("GameInputCreate", &[0]), 0x80004003);
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    let p = g.u64_at(out);
    assert_ne!(p, 0);
    let table = g.u64_at(p);
    for i in 0..22 {
        assert_ne!(g.u64_at(table + 8 * i), 0);
    }
    assert_eq!(g.call("InputQueryInterface", &[p, iid, out]), 0);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(
        g.call("InputGetCurrentReading", &[p, 0x40000, 0, out]),
        0x838a0003
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("InputFindDeviceFromId", &[p, iid, out]), 0x838a0002);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(
        g.call("InputCreateAggregateDevice", &[p, 0x40000, out]),
        0x80004001
    );
    let first = g.call("InputGetCurrentTimestamp", &[p]);
    assert!(g.call("InputGetCurrentTimestamp", &[p]) >= first);
    assert_eq!(g.call("InputSetFocusPolicy", &[p, 1]), 0);
    assert_eq!(g.call("InputAddRef", &[p]), 3);
    for n in (0..3).rev() {
        assert_eq!(g.call("InputRelease", &[p]), n);
    }
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(g.call("InputRelease", &[p]), 0);
}

#[test]
fn wave19_gameinput_empty_callback_lifecycle() {
    const D: &str = "gameinput.dll";
    const P: &str = "xenora_gameinput_v0.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "GameInputCreate"),
        (P, "InputRegisterDeviceCallback"),
        (P, "InputStopCallback"),
        (P, "InputUnregisterCallback"),
        (P, "InputRelease"),
    ];
    let mut g = Guest::new(IMPORTS, &[vec![0xc3]]);
    let out = SCRATCH + 0x100;
    let token = out + 8;
    assert_eq!(g.call("GameInputCreate", &[out]), 0);
    let p = g.u64_at(out);
    assert_eq!(
        g.call(
            "InputRegisterDeviceCallback",
            &[p, 0, 0x40000, 1, 2, 0, support::routine(0), token]
        ),
        0
    );
    let t = g.u64_at(token);
    assert_ne!(t, 0);
    assert_eq!(g.call("InputStopCallback", &[p, t]), 0);
    assert_eq!(g.call("InputUnregisterCallback", &[p, t, 0]), 1);
    assert_eq!(g.call("InputUnregisterCallback", &[p, t, 0]), 0);
    assert_eq!(
        g.call(
            "InputRegisterDeviceCallback",
            &[p, 0, 0x40000, 1, 2, 0, 0, token]
        ),
        0x80070057
    );
    assert_eq!(g.u64_at(token), 0);
    assert_eq!(g.call("InputRelease", &[p]), 0);
}

#[test]
fn wave20_desktop_signature_blob_lifetime() {
    const D: &str = "d3d12.dll";
    const P: &str = "xenora_d3d_blob.dll";
    const S: &str = "D3D12SerializeVersionedRootSignature";
    const IMPORTS: &[(&str, &str)] = &[
        (D, S),
        (P, "BlobQueryInterface"),
        (P, "BlobAddRef"),
        (P, "BlobRelease"),
        (P, "BlobGetBufferPointer"),
        (P, "BlobGetBufferSize"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let desc = SCRATCH + 0x100;
    let out = desc + 64;
    let err = out + 8;
    let iid = out + 32;
    g.memory.write_bytes(desc, &[0; 48]).unwrap();
    g.memory.write_u32(desc, 1).unwrap();
    assert_eq!(g.call(S, &[desc, out, err]), 0);
    let blob = g.u64_at(out);
    assert_ne!(blob, 0);
    assert_eq!(g.u64_at(err), 0);
    assert_eq!(g.call("BlobGetBufferSize", &[blob]), 68);
    let data = g.call("BlobGetBufferPointer", &[blob]);
    assert_eq!(g.u32_at(data), 0x43425844);
    assert_eq!(g.u32_at(data + 36), 0x30535452);
    g.memory
        .write_bytes(
            iid,
            &[
                0x08, 0xfb, 0xa5, 0x8b, 0x95, 0x51, 0xe2, 0x40, 0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a,
                0x01, 0x02,
            ],
        )
        .unwrap();
    assert_eq!(g.call("BlobQueryInterface", &[blob, iid, out]), 0);
    assert_eq!(g.u64_at(out), blob);
    assert_eq!(g.call("BlobRelease", &[blob]), 1);
    assert_eq!(g.call("BlobRelease", &[blob]), 0);
    g.memory.write_u32(desc, 99).unwrap();
    assert_eq!(g.call(S, &[desc, out, err]), 0x80070057);
    assert_eq!(g.u64_at(out), 0);
    let e = g.u64_at(err);
    assert_ne!(e, 0);
    assert!(g.call("BlobGetBufferSize", &[e]) > 1);
    assert_eq!(g.call("BlobRelease", &[e]), 0);
}

#[test]
fn wave32_native_xg_linear_and_aliasing() {
    let mut g = Guest::new(&[("xg_xs.dll", "XGSuggestSwizzleMode")], &[]);
    let p = SCRATCH;
    let mut bytes = [0u8; 56];
    bytes[0..4].copy_from_slice(&2u32.to_le_bytes());
    bytes[16..24].copy_from_slice(&256u64.to_le_bytes());
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes[28..30].copy_from_slice(&1u16.to_le_bytes());
    bytes[30..32].copy_from_slice(&1u16.to_le_bytes());
    bytes[32..36].copy_from_slice(&28u32.to_le_bytes());
    bytes[36..40].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(p, &bytes).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0x100);
    g.memory.write_u32(p, 3).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0x100);
    // A 2D resource with unspecified layout still cannot be selected.
    g.memory.write_u32(p + 44, 0).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[p, 0, p + 44]), 0x80004001);
    assert_eq!(g.memory.read_u32(p + 44).unwrap(), 0);
    assert_eq!(g.call("XGSuggestSwizzleMode", &[0, 0, p + 44]), 0x80004003);
}

#[test]
fn wave106_all_missing_slots_reported_without_iat_writes() {
    use xenora_loader::{ImportRegistry, ParsedPe};
    let (bytes, slots) = support::build_image(
        &[
            ("first-fixture.dll", "MissingFirst"),
            ("second-fixture.dll", "MissingSecond"),
            ("known-fixture.dll", "Known"),
        ],
        &[],
    );
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut memory = pe.load_into_memory(&bytes).unwrap().memory;
    let base = pe.image_base;
    let before: Vec<_> = slots
        .iter()
        .map(|rva| memory.read_u64(base + u64::from(*rva)).unwrap())
        .collect();
    let mut registry = ImportRegistry::new();
    registry.register("known-fixture.dll", "Known", |_, _, _| Ok(7));
    let error = registry.bind_imports(&pe, &bytes, base, &mut memory).unwrap_err();
    assert!(error.to_string().contains("MissingFirst"), "{error}");
    // All missing slots are reported, but no IAT slot is written.
    let missing = registry.diagnostics();
    assert_eq!(missing.len(), 2, "{missing:?}");
    assert_eq!(missing[0].symbol, "MissingFirst");
    assert_eq!(missing[1].symbol, "MissingSecond");
    let after: Vec<_> = slots
        .iter()
        .map(|rva| memory.read_u64(base + u64::from(*rva)).unwrap())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn wave34_xg_computer_lifetime() {
    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (X, "XGCreateTextureComputer"),
        (P, "AddRef"),
        (P, "Release"),
        (P, "GetSize"),
        (P, "GetAlignment"),
        (P, "GetMipOffset"),
        (P, "GetTexelOffset"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let mut b = [0; 56];
    b[..4].copy_from_slice(&2u32.to_le_bytes());
    b[16..24].copy_from_slice(&65u64.to_le_bytes());
    b[24..28].copy_from_slice(&1u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[32..36].copy_from_slice(&28u32.to_le_bytes());
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    b[44..48].copy_from_slice(&0x100u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let object = g.u64_at(out);
    assert_ne!(object, 0);
    assert_eq!(g.u64_at(object), object + 8);
    assert_eq!(g.call("GetSize", &[object]), 512);
    assert_eq!(g.call("GetAlignment", &[object]), 256);
    assert_eq!(g.call("GetMipOffset", &[object, 0, 0]), 0);
    assert_eq!(
        g.call("GetTexelOffset", &[object, 0, 0, 64, 0, 0, 0, 0]),
        256
    );
    assert_eq!(g.call("AddRef", &[object]), 2);
    assert_eq!(g.call("Release", &[object]), 1);
    assert_eq!(g.call("Release", &[object]), 0);
    g.memory.write_u32(d + 44, 0x105).unwrap();
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0x80004001);
    assert_eq!(g.u64_at(out), 0);
}

#[test]
#[ignore = "experimental XG policy"]
fn phoenix_xg_experimental_service_integration() {
    assert_eq!(
        std::env::var("XENORA_EXPERIMENTAL_XG_FLAGS").as_deref(),
        Ok("1"),
        "Run this experimental test explicitly with the opt-in flag"
    );

    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";

    let mut g = Guest::new(
        &[
            (X, "XGSuggestSwizzleMode"),
            (X, "XGCreateTextureComputer"),
            (P, "GetResourceLayout"),
            (P, "GetSize"),
            (P, "GetAlignment"),
            (P, "GetTexelOffset"),
            (P, "Release"),
        ],
        &[],
    );

    let d = SCRATCH + 0x100;
    let out = d + 64;
    let metadata = 0x40000000u64;

    g.memory.map_region(
        metadata,
        0x4000,
        xenora_loader::memory::MemoryPermissions::READ_WRITE,
    ).unwrap();

    let mut b = [0u8; 56];

    b[0..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[32..36].copy_from_slice(&61u32.to_le_bytes());
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    b[48..52].copy_from_slice(&0x300000u32.to_le_bytes());

    g.memory.write_bytes(d, &b).unwrap();

    assert_eq!(
        g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]),
        0
    );

    assert_eq!(g.u32_at(d + 44), 0x105);
    assert_eq!(g.u32_at(d + 48), 0x300000);

    assert_eq!(
        g.call("XGCreateTextureComputer", &[d, out]),
        0
    );

    let c = g.u64_at(out);

    assert_ne!(c, 0);
    assert_eq!(g.call("GetSize", &[c]), 32768);
    assert_eq!(g.call("GetAlignment", &[c]), 4096);

    assert_eq!(
        g.call("GetTexelOffset", &[c,0,0,255,127,0,0,0]),
        32767
    );

    assert_eq!(
        g.call("GetResourceLayout", &[c, metadata]),
        0
    );

    assert_eq!(g.u64_at(metadata), 32768);
    assert_eq!(g.u64_at(metadata + 8), 4096);
    assert_eq!(g.u32_at(metadata + 0x98), 5);

    assert_eq!(g.call("Release", &[c]), 0);

    println!("[FIRST-LIGHT-XG] service integration passed");
}

#[test]
fn wave34_xg_suggest_then_create_and_aliasing_guard() {
    const X: &str = "xg_xs.dll";
    const P: &str = "xenora_xg_linear_computer.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (X, "XGSuggestSwizzleMode"),
        (X, "XGCreateTextureComputer"),
        (P, "GetResourceLayout"),
        (P, "GetSize"),
        (P, "GetAlignment"),
        (P, "GetMipOffset"),
        (P, "GetTexelOffset"),
        (P, "Release"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let layout_buf = 0x4000_0000u64;
    g.memory
        .map_region(
            layout_buf,
            0x4000,
            xenora_loader::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
    let mut b = [0u8; 56];
    b[..4].copy_from_slice(&2u32.to_le_bytes()); // TEXTURE1D
    b[16..24].copy_from_slice(&128u64.to_le_bytes()); // width = 128
    b[24..28].copy_from_slice(&1u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&2u16.to_le_bytes()); // mips = 2
    b[32..36].copy_from_slice(&61u32.to_le_bytes()); // R8_UNORM (1 bpp)
    b[36..40].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();

    // Automatic selection into &desc.Layout (aliased output) succeeds for 1D.
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0x100);

    // Feed suggested descriptor into XGCreateTextureComputer and query layout.
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let computer = g.u64_at(out);
    assert_ne!(computer, 0);
    // mip 0: 128 * 1 -> aligned 256; mip 1: 64 * 1 -> aligned 256 => total 512.
    assert_eq!(g.call("GetSize", &[computer]), 512);
    assert_eq!(g.call("GetAlignment", &[computer]), 256);
    assert_eq!(g.call("GetMipOffset", &[computer, 0, 1]), 256);
    assert_eq!(g.call("GetTexelOffset", &[computer, 0, 1, 5, 0, 0, 0, 0]), 261);
    assert_eq!(g.call("GetResourceLayout", &[computer, layout_buf]), 0);
    assert_eq!(g.u64_at(layout_buf), 512);
    assert_eq!(g.call("Release", &[computer]), 0);

    // Independently authored explicit-linear 2D: no Scarlett flag assumption.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&64u64.to_le_bytes());
    b[24..28].copy_from_slice(&4u32.to_le_bytes());
    b[28..30].copy_from_slice(&2u16.to_le_bytes());
    b[44..48].copy_from_slice(&1u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0x100);
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);
    let computer = g.u64_at(out);
    assert_ne!(computer, 0);
    // R8: 256-byte row pitch, 4+2 rows per layer, two layers.
    assert_eq!(g.call("GetSize", &[computer]), 3072);
    assert_eq!(g.call("GetMipOffset", &[computer, 0, 1]), 1024);
    assert_eq!(g.call("GetTexelOffset", &[computer, 0, 1, 5, 1, 1, 0, 0]), 2821);
    assert_eq!(g.call("Release", &[computer]), 0);
    b[28..30].copy_from_slice(&1u16.to_le_bytes());

    // Explicit experimental standard layouts.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[28..30].copy_from_slice(&1u16.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());

    for (mode, size, align, x16, last) in [
        (0x101u32, 32768, 256, 256, 32767),
        (0x105u32, 32768, 4096, 512, 32767),
        (0x109u32, 65536, 65536, 512, 49151),
    ] {
        b[44..48].copy_from_slice(&mode.to_le_bytes());
        b[48..52].copy_from_slice(&0u32.to_le_bytes());
        g.memory.write_bytes(d, &b).unwrap();

        assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d+44]), 0);
        assert_eq!(g.memory.read_u32(d+44).unwrap(), mode);
        assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0);

        let c = g.u64_at(out);
        assert_ne!(c, 0);
        assert_eq!(g.call("GetSize", &[c]), size);
        assert_eq!(g.call("GetAlignment", &[c]), align);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,0,1,0,0,0]), 16);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,16,0,0,0,0]), x16);
        assert_eq!(g.call("GetTexelOffset", &[c,0,0,255,127,0,0,0]), last);
        assert_eq!(g.call("Release", &[c]), 0);
    }

    // Observed 2D UNKNOWN + res_flags=0x300000 remains E_NOTIMPL without altering aliased Layout.
    b[..4].copy_from_slice(&3u32.to_le_bytes());
    b[16..24].copy_from_slice(&256u64.to_le_bytes());
    b[24..28].copy_from_slice(&128u32.to_le_bytes());
    b[30..32].copy_from_slice(&1u16.to_le_bytes());
    b[44..48].copy_from_slice(&0u32.to_le_bytes());
    b[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
    g.memory.write_bytes(d, &b).unwrap();
    assert_eq!(g.call("XGSuggestSwizzleMode", &[d, 0, d + 44]), 0x80004001);
    assert_eq!(g.memory.read_u32(d + 44).unwrap(), 0);
    assert_eq!(g.call("XGCreateTextureComputer", &[d, out]), 0x80004001);
    assert_eq!(g.u64_at(out), 0);
}

#[test]
fn wave34_console_root_blob_common_subset() {
    const S: &str = "D3D12SerializeVersionedRootSignature";
    const P: &str = "xenora_d3d_blob.dll";
    let mut g = Guest::new(
        &[
            ("d3d12_xs.dll", S),
            (P, "BlobGetBufferSize"),
            (P, "BlobGetBufferPointer"),
            (P, "BlobRelease"),
        ],
        &[],
    );
    let d = SCRATCH + 0x100;
    let out = d + 64;
    let err = out + 8;
    g.memory.write_bytes(d, &[0; 48]).unwrap();
    g.memory.write_u32(d, 1).unwrap();
    assert_eq!(g.call(S, &[d, out, err]), 0);
    let obj = g.u64_at(out);
    assert_eq!(g.u64_at(err), 0);
    assert_eq!(g.call("BlobGetBufferSize", &[obj]), 68);
    let data = g.call("BlobGetBufferPointer", &[obj]);
    assert_eq!(g.u32_at(data), 0x43425844);
    assert_eq!(g.call("BlobRelease", &[obj]), 0);
    g.memory.write_u32(d + 40, 0x03000000).unwrap();
    assert_eq!(g.call(S, &[d, out, err]), 0x80070057);
    assert_eq!(g.u64_at(out), 0);
    let error = g.u64_at(err);
    if error != 0 {
        assert_eq!(g.call("BlobRelease", &[error]), 0);
    }
}

