#[test]
fn wave24_fidelityfx_public_queries_and_unavailable_provider() {
    use support::{Guest, SCRATCH};
    const IMPORTS: &[(&str, &str)] = &[
        ("amd_fidelityfx_loader_xbox.dll", "ffxQuery"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxCreateContext"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxDestroyContext"),
        ("amd_fidelityfx_loader_xbox.dll", "ffxDispatch"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let d = SCRATCH;
    let out = d + 128;
    let ctx = d + 160;
    let usage = d + 256;
    // GET_VERSIONS (null context, upscale create type): the SDK no-provider
    // feature-detect answer is OK with count 0.
    g.memory.write_u64(d, 4).unwrap();
    g.memory.write_u64(d + 8, 0).unwrap();
    g.memory.write_u64(d + 16, 0x1_0000).unwrap();
    g.memory.write_u64(d + 32, out).unwrap();
    g.memory.write_u64(out, 12).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u64_at(out), 0);
    // A chained backend descriptor does not change that answer.
    g.memory.write_u64(d + 8, d + 64).unwrap();
    g.memory.write_u64(out, 9).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u64_at(out), 0);
    g.memory.write_u64(d + 8, 0).unwrap();
    // An invalid effect id is PARAM with the count still zeroed.
    g.memory.write_u64(d + 16, 0).unwrap();
    g.memory.write_u64(out, 9).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 6);
    assert_eq!(g.u64_at(out), 0);
    // A null count pointer with a valid effect id still answers OK.
    g.memory.write_u64(d + 16, 0x1_0000).unwrap();
    g.memory.write_u64(d + 32, 0).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    // Ratio has no local answer (UNKNOWN, output untouched); phase count
    // and jitter are computed locally per the reference implementation's
    // pure-math answers (no provider fabrication).
    g.memory.write_u64(d, 0x10002).unwrap();
    g.memory.write_u32(d + 16, 1).unwrap();
    g.memory.write_u64(d + 24, out).unwrap();
    g.memory.write_u32(out, 1.5f32.to_bits()).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 2);
    assert_eq!(g.u32_at(out), 1.5f32.to_bits());
    g.memory.write_u64(d, 0x10003).unwrap();
    g.memory.write_u32(d + 16, 3840).unwrap();
    g.memory.write_u32(d + 20, 2160).unwrap();
    g.memory.write_u32(d + 24, 1).unwrap();
    g.memory.write_u64(d + 32, out).unwrap();
    g.memory.write_u64(d + 40, out + 8).unwrap();
    g.memory.write_u32(out, 2560).unwrap();
    g.memory.write_u32(out + 8, 1440).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 4);
    assert_eq!(g.u32_at(out), 0);
    assert_eq!(g.u32_at(out + 8), 0);
    g.memory.write_u64(d + 40, 0x123).unwrap();
    g.memory.write_u32(out, 99).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 6);
    assert_eq!(g.u32_at(out), 99);
    g.memory.write_u64(d, 0x10004).unwrap();
    g.memory.write_u32(d + 16, 960).unwrap();
    g.memory.write_u32(d + 20, 1920).unwrap();
    g.memory.write_u64(d + 24, out).unwrap();
    g.memory.write_u32(out, 77).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u32_at(out), 32);
    g.memory.write_u64(d, 0x10005).unwrap();
    g.memory.write_u32(d + 16, 0).unwrap();
    g.memory.write_u32(d + 20, 8).unwrap();
    g.memory.write_u64(d + 24, out).unwrap();
    g.memory.write_u64(d + 32, out + 8).unwrap();
    g.memory.write_u32(out, 1.5f32.to_bits()).unwrap();
    g.memory.write_u32(out + 8, 1.5f32.to_bits()).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u32_at(out), 0.0f32.to_bits());
    let jitter_y = f32::from_bits(g.u32_at(out + 8));
    assert!((jitter_y - (-1.0f32 / 6.0)).abs() < 1e-6, "jitter Y={jitter_y}");
    // GPU-memory queries zero the usage pair and decline; V2 with a usage
    // pointer present takes the SDK fallback's no-support code (7).
    g.memory.write_u64(d, 0x10008).unwrap();
    g.memory.write_u64(d + 16, usage).unwrap();
    g.memory.write_u64(usage, 9).unwrap();
    g.memory.write_u64(usage + 8, 9).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 0);
    assert_eq!(g.u64_at(usage), 0);
    assert_eq!(g.u64_at(usage + 8), 0);
    g.memory.write_u64(d, 0x10009).unwrap();
    g.memory.write_u64(d + 48, usage).unwrap();
    g.memory.write_u64(usage, 9).unwrap();
    g.memory.write_u64(usage + 8, 9).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 7);
    assert_eq!(g.u64_at(usage), 0);
    assert_eq!(g.u64_at(usage + 8), 0);
    // Provider-version requires a context: null context declines.
    g.memory.write_u64(d, 6).unwrap();
    assert_eq!(g.call("ffxQuery", &[0, d]), 4);
    // With-context queries: a null slot is PARAM, a non-null slot has no
    // provider (Xenora made no context); outputs stay untouched.
    g.memory.write_u64(d, 0x10004).unwrap();
    g.memory.write_u64(d + 24, out).unwrap();
    g.memory.write_u64(ctx, 0).unwrap();
    g.memory.write_u32(out, 77).unwrap();
    assert_eq!(g.call("ffxQuery", &[ctx, d]), 6);
    assert_eq!(g.u32_at(out), 77);
    g.memory.write_u64(ctx, 0xdead_0000).unwrap();
    assert_eq!(g.call("ffxQuery", &[ctx, d]), 4);
    assert_eq!(g.u32_at(out), 77);
    g.memory.write_u64(d, 0x10000).unwrap();
    g.memory.write_u64(ctx, 0).unwrap();
    assert_eq!(g.call("ffxCreateContext", &[ctx, d, 0]), 4);
    assert_eq!(g.u64_at(ctx), 0);
    assert_eq!(g.call("ffxDestroyContext", &[ctx, 0]), 6);
    assert_eq!(g.call("ffxDispatch", &[ctx, d]), 6);
    assert_eq!(g.call("ffxQuery", &[0, 0]), 6);
}

#[test]
fn wave17_storage_factory_identity() {
    const D: &str = "xcrdapi.dll";
    const P: &str = "xenora_dstorage_identity.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (D, "DStorageGetFactory"),
        (P, "StorageQueryInterface"),
        (P, "StorageAddRef"),
        (P, "StorageRelease"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let iid = SCRATCH + 0x100;
    let out = iid + 32;
    let unsupported = iid + 48;
    g.memory
        .write_bytes(iid, &[0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46])
        .unwrap();
    g.memory.write_bytes(unsupported, &[0x12; 16]).unwrap();
    assert_eq!(
        g.call("DStorageGetFactory", &[unsupported, out]),
        0x80004002
    );
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    let f = g.u64_at(out);
    assert_ne!(f, 0);
    let table = g.u64_at(f);
    assert_ne!(g.u64_at(table), 0);
    assert_ne!(g.u64_at(table + 16), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageQueryInterface", &[f, iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageAddRef", &[f]), 4);
    assert_eq!(
        g.call("StorageQueryInterface", &[f, unsupported, out]),
        0x80004002
    );
    assert_eq!(g.u64_at(out), 0);
    for expected in (0..4).rev() {
        assert_eq!(g.call("StorageRelease", &[f]), expected);
    }
    assert_eq!(g.call("DStorageGetFactory", &[iid, out]), 0);
    assert_eq!(g.u64_at(out), f);
    assert_eq!(g.call("StorageRelease", &[f]), 0);
    assert_eq!(g.call("DStorageGetFactory", &[iid, 0]), 0x80004003);
}
#[test]
fn wave28_bink_fixture_packet_lifecycle() {
    static IMPORTS: &[(&str, &str)] = &[
        ("xenora_bink_fixture.dll", "OpenMemory"),
        ("xenora_bink_fixture.dll", "Close"),
        ("xenora_bink_fixture.dll", "InspectFrame"),
        ("xenora_bink_fixture.dll", "RegisterPacketBuffer"),
        ("xenora_bink_fixture.dll", "CopyVideoPacket"),
        ("xenora_bink_fixture.dll", "NextFrame"),
        ("xenora_bink_fixture.dll", "Goto"),
        ("xenora_bink_fixture.dll", "FreeGlobals"),
        ("xenora_bink_fixture.dll", "StartWorker"),
        ("xenora_bink_fixture.dll", "SubmitPacketJob"),
        ("xenora_bink_fixture.dll", "WaitPacketJob"),
        ("xenora_bink_fixture.dll", "RequestStopWorkers"),
        ("xenora_bink_fixture.dll", "JoinWorkers"),
    ];
    let mut g = support::Guest::new(IMPORTS, &[]);
    let p = support::SCRATCH;
    let o = p + 128;
    let dst = p + 256;
    let workers = p + 512;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 72, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("FreeGlobals", &[]), 0x800700aa);
    assert_eq!(g.call("RegisterPacketBuffer", &[h, dst, 8]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0x80070103);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0);
    assert_eq!(g.u64_at(o), 4);
    assert_eq!(g.u32_at(dst), 0x04030201);
    assert_eq!(g.call("NextFrame", &[h, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    g.memory.write_u32(workers, 3).unwrap();
    assert_eq!(g.call("StartWorker", &[3]), 0);
    assert_eq!(g.call("SubmitPacketJob", &[h, workers, 1]), 0);
    assert_eq!(g.call("Close", &[h]), 0x800700aa);
    assert_eq!(g.call("RequestStopWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0x800700aa);
    assert_eq!(g.call("WaitPacketJob", &[h]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0);
    assert_eq!(g.u32_at(dst), 0x08070605);
    assert_eq!(g.call("Goto", &[h, 0, o]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, o]), 0x80070103);
    assert_eq!(g.call("Close", &[h]), 0);
    assert_eq!(g.call("FreeGlobals", &[]), 0);
}

#[test]
fn wave35_native_bink_worker_lifecycle() {
    const DLL: &str = "Bink2Scarlett.dll";
    let mut g = Guest::new(
        &[
            (DLL, "BinkStartAsyncThread"),
            (DLL, "BinkRequestStopAsyncThread"),
            (DLL, "BinkWaitStopAsyncThread"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[],
    );
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 0);
    assert_eq!(g.call("BinkStartAsyncThread", &[3, 1]), 1);
    assert_eq!(g.call("BinkWaitStopAsyncThread", &[2]), 0);
    assert_eq!(g.call("BinkRequestStopAsyncThread", &[2]), 1);
    assert_eq!(g.call("BinkWaitStopAsyncThread", &[2]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
}

#[test]
fn wave36_bink_multi_workers() {
    const DLL: &str = "Bink2Scarlett.dll";
    let mut g = Guest::new(
        &[
            (DLL, "BinkStartAsyncThread"),
            (DLL, "BinkRequestStopAsyncThreadsMulti"),
            (DLL, "BinkWaitStopAsyncThreadsMulti"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[],
    );
    let p = SCRATCH;
    assert_eq!(g.call("BinkStartAsyncThread", &[1, 0]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[2, 0]), 1);
    g.memory.write_u32(p, 1).unwrap();
    g.memory.write_u32(p + 4, 1).unwrap();
    assert_eq!(g.call("BinkRequestStopAsyncThreadsMulti", &[p, 2]), 0);
    g.memory.write_u32(p + 4, 2).unwrap();
    assert_eq!(g.call("BinkWaitStopAsyncThreadsMulti", &[p, 2]), 0);
    assert_eq!(g.call("BinkRequestStopAsyncThreadsMulti", &[p, 2]), 1);
    assert_eq!(g.call("BinkWaitStopAsyncThreadsMulti", &[p, 2]), 1);
    assert_eq!(g.call("BinkStartAsyncThread", &[1, 0]), 1);
    g.call("BinkFreeGlobals", &[]);
}

#[test]
fn wave36_bink_allocator_callbacks() {
    const DLL: &str = "Bink2Scarlett.dll";
    let p = SCRATCH + 0x100;
    let mut alloc = vec![0x48, 0xb8];
    alloc.extend_from_slice(&p.to_le_bytes());
    alloc.push(0xc3);
    let free = vec![0xc6, 0x01, 0x5a, 0xc3];
    let mut g = Guest::new(
        &[
            (DLL, "BinkSetMemory"),
            (DLL, "BinkUtilMalloc"),
            (DLL, "BinkUtilFree"),
            (DLL, "BinkFreeGlobals"),
        ],
        &[alloc, free],
    );
    let default = g.call("BinkUtilMalloc", &[64]);
    assert_ne!(default, 0);
    g.call("BinkUtilFree", &[default]);
    g.call("BinkSetMemory", &[support::routine(0), support::routine(1)]);
    assert_eq!(g.call("BinkUtilMalloc", &[16]), p);
    g.call("BinkUtilFree", &[p]);
    assert_eq!(g.u32_at(p) & 255, 0x5a);
    g.call("BinkFreeGlobals", &[]);
    let default = g.call("BinkUtilMalloc", &[64]);
    assert_ne!(default, 0);
    assert_ne!(default, p);
    g.call("BinkUtilFree", &[default]);
}

#[test]
fn wave37_bink_control_exports() {
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "OpenMemory"),
            (F, "InspectFrame"),
            (F, "MovieInfo"),
            (N, "BinkClose"),
            (N, "BinkGetKeyFrame"),
            (N, "BinkNextFrame"),
            (N, "BinkPause"),
            (N, "BinkSetWillLoop"),
            (N, "BinkWait"),
            (N, "BinkShouldSkip"),
        ],
        &[],
    );
    let p = SCRATCH;
    let o = p + 128;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 72, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("BinkGetKeyFrame", &[h, 2, 0]), 1);
    assert_eq!(g.call("BinkGetKeyFrame", &[h, 2, 1]), 3);
    assert_eq!(g.call("BinkSetWillLoop", &[h, 1]), 0);
    assert_eq!(g.call("BinkPause", &[h, 1]), 0);
    assert_eq!(g.call("BinkWait", &[h]), 1);
    assert_eq!(g.call("BinkShouldSkip", &[h]), 0);
    assert_eq!(g.call("BinkPause", &[h, 0]), 1);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    g.call("BinkNextFrame", &[h]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 1);
    g.call("BinkClose", &[h]);
}

#[test]
fn wave38_bink_seek_and_volume_exports() {
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (F, "OpenMemory"),
            (F, "MovieInfo"),
            (F, "InspectFrame"),
            (F, "GetVolume"),
            (N, "BinkGoto"),
            (N, "BinkSetVolume"),
            (N, "BinkPause"),
            (N, "BinkWait"),
            (N, "BinkClose"),
        ],
        &[],
    );
    let p = SCRATCH;
    let o = p + 256;
    let mut b = vec![0; 108];
    b[..4].copy_from_slice(b"KB2f");
    for (pos, v) in [
        (4, 100u32),
        (8, 3),
        (12, 12),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (40, 1),
        (44, 16),
        (52, 7),
        (56, 73),
        (60, 84),
        (64, 97),
        (68, 108),
    ] {
        b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[48..50].copy_from_slice(&8000u16.to_le_bytes());
    for i in 0..3 {
        let pos = 72 + 12 * i;
        b[pos..pos + 4].copy_from_slice(&6u32.to_le_bytes());
        b[pos + 4..pos + 8].copy_from_slice(&8u32.to_le_bytes());
        b[pos + 8..pos + 12].copy_from_slice(&[8, 9, i as u8, 42]);
    }
    g.memory.write_bytes(p, &b).unwrap();
    assert_eq!(g.call("OpenMemory", &[p, 108, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("GetVolume", &[h, 7, o]), 0);
    assert_eq!(g.u64_at(o), 32768);
    g.call("BinkSetVolume", &[h, 7, 8192]);
    assert_eq!(g.call("GetVolume", &[h, 7, o]), 0);
    assert_eq!(g.u64_at(o), 8192);
    assert_eq!(g.call("InspectFrame", &[h]), 0);
    g.call("BinkPause", &[h, 1]);
    g.call("BinkGoto", &[h, 3, 0]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 2);
    assert_eq!(g.call("BinkWait", &[h]), 1);
    g.call("BinkPause", &[h, 0]);
    g.call("BinkGoto", &[h, 1, 0]);
    assert_eq!(g.call("MovieInfo", &[h, o]), 0);
    assert_eq!(g.u64_at(o + 40), 0);
    g.call("BinkClose", &[h]);
}

#[test]
fn wave46_bink_packet_bridge() {
    use support::{Guest, SCRATCH};
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    let mut g = Guest::new(
        &[
            (N, "BinkOpenWithOptions"),
            (N, "BinkStartAsyncThread"),
            (N, "BinkDoFrame"),
            (N, "BinkDoFrameAsyncMulti"),
            (N, "BinkDoFrameAsyncWait"),
            (N, "BinkGetPlatformInfo"),
            (N, "BinkNextFrame"),
            (N, "BinkClose"),
            (F, "StartWorker"),
            (F, "RequestStopWorkers"),
            (F, "JoinWorkers"),
            (F, "PacketInfo"),
            (F, "RegisterPacketBuffer"),
            (F, "CopyVideoPacket"),
        ],
        &[],
    );
    let src = SCRATCH;
    let opt = src + 128;
    let info = src + 192;
    let workers = src + 256;
    let packet = src + 320;
    let len = src + 384;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (p, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    g.memory.write_bytes(src, &b).unwrap();
    g.memory.write_u32(opt, 0x5842_3436).unwrap();
    g.memory.write_u32(opt + 4, 1).unwrap();
    g.memory.write_u64(opt + 8, 72).unwrap();
    assert_eq!(g.call("BinkOpenWithOptions", &[src, opt, 0]), 0);
    g.memory.write_u32(opt + 4, 2).unwrap();
    assert_eq!(g.call("BinkOpenWithOptions", &[src, opt, 0x5842_3436]), 0);
    g.memory.write_u32(opt + 4, 1).unwrap();
    let h = g.call("BinkOpenWithOptions", &[src, opt, 0x5842_3436]);
    assert_ne!(h, 0);
    assert_eq!(g.call("BinkGetPlatformInfo", &[0, info]), 0);
    assert_eq!(g.call("BinkGetPlatformInfo", &[0x5842_5049, info]), 1);
    assert_eq!(g.u64_at(info + 32), 0); // decoder unavailable
    assert_eq!(g.call("RegisterPacketBuffer", &[h, packet, 16]), 0);
    g.fails("BinkDoFrame", &[0]);
    assert_eq!(g.call("BinkDoFrame", &[h]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, len]), 0);
    assert_eq!(g.u64_at(len), 4);
    assert_eq!(g.u32_at(packet), 0x0403_0201);
    g.call("BinkNextFrame", &[h]);
    g.memory.write_u32(workers, 1).unwrap();
    // Native sequence a real guest runs: start the async thread through
    // `BinkStartAsyncThread` (never the synthetic `StartWorker`, whose
    // worker map the native submit does not consult), then submit.
    assert_eq!(g.call("BinkStartAsyncThread", &[1, 0]), 1);
    assert_eq!(g.call("BinkDoFrameAsyncMulti", &[h, workers, 1]), 1);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, 0]), 0);
    g.fails("BinkDoFrame", &[h]);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, u32::MAX as u64]), 1);
    assert_eq!(g.call("PacketInfo", &[h, info]), 0);
    assert_eq!(g.call("CopyVideoPacket", &[h, len]), 0);
    assert_eq!(g.u32_at(packet), 0x0807_0605);
    assert_eq!(g.call("RequestStopWorkers", &[workers, 1]), 0);
    assert_eq!(g.call("JoinWorkers", &[workers, 1]), 0);
    g.call("BinkClose", &[h]);
    assert_eq!(g.call("BinkDoFrameAsyncWait", &[h, 0]), 0);
}

#[test]
fn wave47_bink_framebuffer_and_callbacks() {
    use support::{Guest, SCRATCH, routine};
    const N: &str = "Bink2Scarlett.dll";
    const F: &str = "xenora_bink_fixture.dll";
    // Guest file callback supplies the missing magic and records invocation.
    let file = vec![
        0xc7, 0x02, 0x4b, 0x42, 0x32, 0x66, 0xc7, 0x01, 0x2a, 0, 0, 0, 0x4c, 0x89, 0xc0, 0xc3,
    ];
    // Guest PCM sink copies first two PCM16 samples to context, returns frames.
    let pcm = vec![0x8b, 0x02, 0x89, 0x01, 0x4c, 0x89, 0xc0, 0xc3];
    let mut g = Guest::new(
        &[
            (N, "BinkSetOSFileCallbacks"),
            (N, "BinkSetSoundSystem"),
            (N, "BinkGetFrameBuffersInfo"),
            (N, "BinkRegisterFrameBuffers"),
            (N, "BinkDoFrame"),
            (N, "BinkClose"),
            (F, "OpenCallbackMemory"),
            (F, "SubmitExternalRgba"),
            (F, "SubmitExternalPcm"),
            (F, "FreeGlobals"),
        ],
        &[file, pcm],
    );
    let src = SCRATCH;
    let marker = src + 80;
    let info = src + 96;
    let desc = src + 160;
    let raw = src + 256;
    let dst = src + 1536;
    let samples = src + 3000;
    let mut b = vec![0; 72];
    b[..4].copy_from_slice(b"KB2f");
    for (p, v) in [
        (4, 64u32),
        (8, 3),
        (12, 4),
        (16, 3),
        (20, 16),
        (24, 16),
        (28, 25),
        (32, 1),
        (44, 61),
        (48, 64),
        (52, 69),
        (56, 72),
    ] {
        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    b[..4].fill(0); // callback must supply valid magic before parsing
    g.memory.write_bytes(src, &b).unwrap();
    assert_eq!(g.call("OpenCallbackMemory", &[src, 72]), 0);
    g.fails("BinkSetOSFileCallbacks", &[0, routine(0), marker]);
    g.call("BinkSetOSFileCallbacks", &[0x58424931, routine(0), marker]);
    g.call("BinkSetSoundSystem", &[0x58425331, routine(1), marker + 4]);
    let h = g.call("OpenCallbackMemory", &[src, 72]);
    assert_ne!(h, 0);
    assert_eq!(g.u32_at(marker), 42);
    g.fails("BinkGetFrameBuffersInfo", &[h, info, 0]);
    g.call("BinkGetFrameBuffersInfo", &[h, info, 0x58424631]);
    assert_eq!(g.u64_at(info + 16), 16);
    assert_eq!(g.u64_at(info + 32), 64);
    assert_eq!(g.u64_at(info + 40), 1024);
    for (i, v) in [0x58424631u64, dst, 68, 1083].into_iter().enumerate() {
        g.memory.write_u64(desc + i as u64 * 8, v).unwrap();
    }
    g.fails("BinkRegisterFrameBuffers", &[h, desc, 0x58424631]);
    g.memory.write_u64(desc + 24, 1084).unwrap();
    g.call("BinkRegisterFrameBuffers", &[h, desc, 0x58424631]);
    let mut rgba = vec![0; 1024];
    rgba[..4].copy_from_slice(&[1, 2, 3, 4]);
    rgba[64..68].copy_from_slice(&[5, 6, 7, 8]);
    g.memory.write_bytes(raw, &rgba).unwrap();
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1024]), 0x80070103);
    g.call("BinkDoFrame", &[h]);
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1023]), 0x80070057);
    assert_eq!(g.call("SubmitExternalRgba", &[h, dst, 1024]), 0x80070057);
    g.memory.write_u32(dst + 64, 0xdeadbeef).unwrap();
    assert_eq!(g.call("SubmitExternalRgba", &[h, raw, 1024]), 0);
    assert_eq!(g.u32_at(dst), 0x04030201);
    assert_eq!(g.u32_at(dst + 68), 0x08070605);
    assert_eq!(g.u32_at(dst + 64), 0xdeadbeef);
    g.memory.write_u32(samples, 0x12345678).unwrap();
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 3, 48000]), 0);
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 2, 48000]), 1);
    assert_eq!(g.u32_at(marker + 4), 0x12345678);
    g.fails("BinkSetSoundSystem", &[0x58425331, 0, 0]);
    g.call("BinkClose", &[h]);
    assert_eq!(g.call("FreeGlobals", &[]), 0);
    assert_eq!(g.call("SubmitExternalPcm", &[samples, 1, 2, 48000]), 0);
    assert_eq!(g.call("OpenCallbackMemory", &[src, 72]), 0);
}
#[test]
fn wave26_audio_fixture_heap_and_shape() {
    use support::{Guest, SCRATCH};
    const D: &str = "xenora_audio_fixture.dll";
    const I: &[(&str, &str)] = &[
        (D, "HeapCreate"),
        (D, "HeapDestroy"),
        (D, "ApuAlloc"),
        (D, "ApuFree"),
        (D, "MapVirtual"),
        (D, "MapApu"),
        (D, "IsValid"),
        (D, "ShapeAlloc"),
        (D, "ShapeFree"),
    ];
    let mut g = Guest::new(I, &[]);
    let o = SCRATCH + 64;
    assert_eq!(g.call("HeapCreate", &[4096, o]), 0);
    let h = g.u64_at(o);
    assert_eq!(g.call("ApuAlloc", &[h, 128, 64, o]), 0);
    let p = g.u64_at(o);
    assert_eq!(p % 64, 0);
    assert_eq!(g.call("IsValid", &[h, p + 127, 1]), 1);
    assert_eq!(g.call("IsValid", &[h, p + 127, 2]), 0);
    assert_eq!(g.call("MapVirtual", &[h, p + 8, 16, o]), 0);
    let off = g.u64_at(o);
    assert_eq!(g.call("MapApu", &[h, off, 16, o]), 0);
    assert_eq!(g.u64_at(o), p + 8);
    assert_eq!(g.call("ShapeAlloc", &[h, 2, o]), 0);
    let shape = g.u64_at(o);
    assert_ne!(p, shape);
    assert_eq!(g.call("ApuFree", &[h, shape]), 0x80070057);
    assert_eq!(g.call("HeapDestroy", &[h]), 0x800700aa);
    assert_eq!(g.call("ShapeFree", &[h, shape]), 0);
    assert_eq!(g.call("ApuFree", &[h, p]), 0);
    assert_eq!(g.call("IsValid", &[h, p, 1]), 0);
    assert_eq!(g.call("HeapDestroy", &[h]), 0);
}

#[test]
fn wave26_audio_fixture_queue_and_dsp() {
    use support::{Guest, SCRATCH};
    const D: &str = "xenora_audio_fixture.dll";
    const I: &[(&str, &str)] = &[
        (D, "QueueConnect"),
        (D, "QueueEnqueue"),
        (D, "QueueResultCount"),
        (D, "QueueDequeue"),
        (D, "QueueDisconnect"),
        (D, "DspConnect"),
        (D, "DspActivate"),
        (D, "DspSubmit"),
        (D, "DspDeactivate"),
        (D, "DspDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);
    let o = SCRATCH + 64;
    let p = SCRATCH + 128;
    let dst = SCRATCH + 256;
    g.memory.write_bytes(p, &[0xe8, 3, 0xb8, 11]).unwrap(); // 1000, 3000
    assert_eq!(g.call("QueueConnect", &[1, o]), 0);
    let q = g.u64_at(o);
    assert_eq!(g.call("QueueEnqueue", &[q, p, 2, 16384]), 0);
    assert_eq!(g.call("QueueEnqueue", &[q, p, 2, 16384]), 0x800700aa);
    assert_eq!(g.call("QueueResultCount", &[q, o]), 0);
    assert_eq!(g.u64_at(o), 1);
    assert_eq!(g.call("QueueDequeue", &[q, dst, 1, o]), 0x8007007a);
    assert_eq!(g.call("QueueDequeue", &[q, dst, 2, o]), 0);
    assert_eq!(g.u64_at(o), 2);
    assert_eq!(g.u16_at(dst), 500);
    assert_eq!(g.u16_at(dst + 2), 1500);
    assert_eq!(g.call("QueueDisconnect", &[q]), 0);
    assert_eq!(g.call("DspConnect", &[1, o]), 0);
    let c = g.u64_at(o);
    assert_eq!(g.call("DspActivate", &[c, 1, o]), 0);
    let s = g.u64_at(o);
    assert_eq!(g.call("DspActivate", &[c, 1, o]), 0x800700aa);
    assert_eq!(g.call("DspSubmit", &[s, p, 2, 32768]), 0);
    assert_eq!(g.u16_at(p), 500);
    assert_eq!(g.u16_at(p + 2), 2000);
    assert_eq!(g.call("DspDisconnect", &[c]), 0x800700aa);
    assert_eq!(g.call("DspDeactivate", &[s]), 0);
    assert_eq!(g.call("DspDisconnect", &[c]), 0);
}

#[test]
fn wave39_native_apu_memory() {
    const D: &str = "AcpHal.dll";
    let mut g = Guest::new(
        &[
            (D, "ApuCreateHeap"),
            (D, "ApuAlloc"),
            (D, "ApuFree"),
            (D, "ApuMapVirtualAddress"),
            (D, "ApuMapApuAddress"),
            (D, "ApuIsVirtualAddressValid"),
        ],
        &[],
    );
    let out = SCRATCH + 64;
    assert_eq!(g.call("ApuCreateHeap", &[4096, 256]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 128, 64]), 0);
    let p = g.u64_at(out);
    assert_ne!(p, 0);
    assert_eq!(p % 64, 0);
    assert_eq!(g.u64_at(p), 0);
    g.memory.write_bytes(p + 8, &[1, 2, 3, 4]).unwrap();
    let dev = g.call("ApuMapVirtualAddress", &[p]);
    assert_ne!(dev, 0);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p + 8]), dev + 8);
    assert_eq!(g.call("ApuMapApuAddress", &[dev + 8]), p + 8);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p + 8, 4]), 1);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p + 2, 4]), 0);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p, 6]), 0);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p + 128]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[dev + 128]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 4096, 64]), 0x8007000e);
    assert_eq!(g.u64_at(out), p);
    assert_eq!(g.call("ApuAlloc", &[out + 16, out + 8, 8, 4, 1]), 0);
    let extra = g.u64_at(out + 16);
    assert_eq!(g.call("ApuMapVirtualAddress", &[extra]), g.u64_at(out + 8));
    g.call("ApuFree", &[extra]);
    assert_eq!(g.u64_at(out), p);
    g.call("ApuFree", &[p]);
    assert_eq!(g.call("ApuMapVirtualAddress", &[p]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[dev]), 0);
    assert_eq!(g.call("ApuIsVirtualAddressValid", &[p, 4]), 0);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 128, 64]), 0);
    let second = g.u64_at(out);
    assert_ne!(g.call("ApuMapVirtualAddress", &[second]), dev);
    g.call("ApuFree", &[second]);
}

#[test]
fn wave41_xapu_pcm_queue() {
    const D: &str = "xapu.dll";
    const I: &[(&str, &str)] = &[
        (D, "XApuConnect"),
        ("kernel32.dll", "WaitForSingleObject"),
        (D, "XApuEnqueueCommand"),
        (D, "XApuGetResultCount"),
        (D, "XApuDequeueResult"),
        (D, "XApuDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);
    let input = SCRATCH;
    let output = SCRATCH + 64;
    let handle = SCRATCH + 96;
    let cmd = SCRATCH + 128;
    let result = SCRATCH + 256;
    let count = SCRATCH + 384;
    let cfg: Vec<u8> = [3u32, 2, 1, 4096, 256, 8]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    g.memory.write_bytes(input, &cfg).unwrap();
    assert_eq!(g.call("XApuConnect", &[input, output, handle]), 0);
    let h = g.u64_at(handle);
    let memory = g.u64_at(output);
    assert_ne!(h, 0);
    assert_ne!(memory, 0);
    let event = g.u64_at(output + 8);
    assert_ne!(event, 0);
    assert_eq!(g.call("WaitForSingleObject", &[event, 0]), 258);
    assert_eq!(g.u64_at(memory), 0);
    let mut bytes = [0; 64];
    bytes[12] = 1;
    bytes[24] = 1;
    bytes[40..44].copy_from_slice(&1f32.to_le_bytes());
    bytes[..4].copy_from_slice(&1u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&42u32.to_le_bytes());
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, count]), 0);
    assert_eq!(g.u16_at(count), 1);
    assert_eq!(g.call("XApuGetResultCount", &[h, count]), 1);
    assert_eq!(g.u16_at(count), 0);
    assert_eq!(g.call("WaitForSingleObject", &[event, 0]), 0);
    assert_eq!(g.call("WaitForSingleObject", &[event, 0]), 258);
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0x8ac81000);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0);
    assert_eq!(g.u16_at(result), 1);
    assert_eq!(g.u16_at(result + 8), 42);
    assert_eq!(g.call("XApuGetResultCount", &[h, count]), 0);
    assert_eq!(g.u16_at(count), 1);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0x8ac81001);

    bytes[0] = 9;
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0x8ac81002);
    bytes[0] = 3;
    bytes[4] = 2;
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0x8ac81003);
    bytes[4] = 0;
    bytes[24] = 0;
    bytes[28..32].copy_from_slice(&1f32.to_le_bytes());
    bytes[40..44].copy_from_slice(&1028u32.to_le_bytes());
    bytes[44..52].copy_from_slice(&memory.to_le_bytes());
    bytes[52..56].copy_from_slice(&1024u32.to_le_bytes());
    bytes[56..64].copy_from_slice(&(memory + 2048).to_le_bytes());
    g.memory.write_u32(memory + 4, 0.75f32.to_bits()).unwrap();
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0);
    assert_eq!(g.memory.read_u32(memory + 2052).unwrap(), 0.75f32.to_bits());
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0);
    assert_eq!(g.u16_at(result + 24), 3);
    assert_eq!(g.u16_at(result + 48), 256);
    bytes[..4].copy_from_slice(&2u32.to_le_bytes());
    g.memory.write_bytes(cmd, &bytes).unwrap();
    assert_eq!(g.call("XApuEnqueueCommand", &[h, cmd, 0]), 0);
    assert_eq!(g.call("XApuDequeueResult", &[h, result]), 0);
    assert_eq!(g.u16_at(result), 2);
    assert_eq!(g.call("XApuDisconnect", &[h, 0]), 0);
    assert_eq!(g.call("XApuDisconnect", &[h, 0]), 0x80070057);
}

#[test]
fn wave43_chad_dsp_completion() {
    const D: &str = "chad.dll";
    const I: &[(&str, &str)] = &[
        (D, "XDspConnectWithMaximumStreamLimit"),
        (D, "XDspActivate"),
        (D, "XDspSubmitCommand"),
        (D, "XDspDeactivate"),
        (D, "XDspDisconnect"),
    ];
    let mut g = Guest::new(I, &[]);

    let co = SCRATCH;
    let so = co + 8;
    let status = co + 16;
    let desc = co + 32;
    let cmd = co + 64;
    let buffer = co + 256;
    assert_eq!(
        g.call(
            "XDspConnectWithMaximumStreamLimit",
            &[0, 65536, 1, 1, 1, co]
        ),
        0x80070057
    );
    assert_eq!(
        g.call(
            "XDspConnectWithMaximumStreamLimit",
            &[buffer, 65536, 1, 1, 1, co]
        ),
        0
    );
    let client = g.u64_at(co);
    for (i, v) in [1, 0, 512, 1, 0].into_iter().enumerate() {
        g.memory.write_u32(desc + i as u64 * 4, v).unwrap();
    }
    assert_eq!(g.call("XDspActivate", &[client, desc, status, so]), 0);
    let stream = g.u64_at(so);
    let st = g.u64_at(status);
    assert_eq!(
        g.call("XDspActivate", &[client, desc, status, so]),
        0x8007000e
    );
    g.memory.write_u32(cmd + 4, 1f32.to_bits()).unwrap();
    g.memory.write_u64(cmd + 8, buffer).unwrap();
    g.memory.write_u64(cmd + 16, buffer).unwrap();
    g.memory.write_u32(buffer + 1024, 0.5f32.to_bits()).unwrap();
    assert_eq!(g.call("XDspSubmitCommand", &[stream, cmd, co + 128]), 0);
    assert_eq!(g.memory.read_u32(buffer + 1024).unwrap(), 0.25f32.to_bits());
    assert_eq!(g.u64_at(st), 0x100000001);
    assert_eq!(g.u64_at(st + 8), 0);
    assert_eq!(g.u16_at(co + 128), 1);
    assert_eq!(g.call("XDspSubmitCommand", &[stream, cmd, 0]), 0);
    assert_eq!(g.u64_at(st), 0x200000002);
    assert_eq!(g.call("XDspDisconnect", &[client]), 0x8ac810a4);
    assert_eq!(g.call("XDspDeactivate", &[stream]), 0);
    assert_eq!(g.call("XDspSubmitCommand", &[stream, cmd, 0]), 0x80070057);
    assert_eq!(g.call("XDspDisconnect", &[client]), 0);
}

#[test]
fn wave44_shape_shared_apu_lifecycle() {
    const D: &str = "AcpHal.dll";
    let mut g = Guest::new(
        &[
            (D, "ApuCreateHeap"),
            (D, "ApuHeapGetState"),
            (D, "ApuMapVirtualAddress"),
            (D, "ApuMapApuAddress"),
            (D, "AcpHalAllocateShapeContexts"),
            (D, "AcpHalReleaseShapeContexts"),
            (D, "ApuAlloc"),
            (D, "ApuFree"),
        ],
        &[],
    );
    let p = SCRATCH;
    let out = p + 128;
    assert_eq!(g.call("ApuCreateHeap", &[512, 0]), 0);
    g.memory.write_u32(p, 4).unwrap();
    g.memory.write_u32(p + 4, 2).unwrap();
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[p]), 0x8007000e);
    g.memory.write_u32(p + 4, 1).unwrap();
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[p]), 0);
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[p]), 0x80004005);
    let ptr = g.u64_at(p + 24);
    assert_ne!(ptr, 0);
    assert_eq!(ptr % 256, 0);
    let addr = g.memory.read_u32(p + 72).unwrap() as u64;
    assert_eq!(g.call("ApuMapVirtualAddress", &[ptr + 64]), addr + 64);
    assert_eq!(g.call("ApuMapApuAddress", &[addr + 64]), ptr + 64);
    assert_eq!(g.call("ApuHeapGetState", &[out, 1]), 0);
    assert_eq!(g.u16_at(out), 128);
    assert_eq!(g.u16_at(out + 4), 384);
    assert_eq!(g.u16_at(out + 16), 2);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 129, 64, 1]), 0x8007000e);
    assert_eq!(g.call("AcpHalReleaseShapeContexts", &[]), 0);
    assert_eq!(g.call("ApuMapApuAddress", &[addr]), 0);
    assert_eq!(g.call("AcpHalReleaseShapeContexts", &[]), 0x80004005);
    assert_eq!(g.call("ApuAlloc", &[out, 0, 512, 64, 1]), 0);
    let regular = g.u64_at(out);
    assert_eq!(g.call("ApuFree", &[regular]), 0);
}

#[test]
fn wave44_shape_reject_generic_free() {
    const D: &str = "AcpHal.dll";
    let mut g = Guest::new(
        &[
            (D, "ApuCreateHeap"),
            (D, "AcpHalCreate"),
            (D, "AcpHalAllocateShapeContexts"),
            (D, "ApuFree"),
        ],
        &[],
    );
    let o = SCRATCH + 64;
    assert_eq!(g.call("ApuCreateHeap", &[4096, 0]), 0);
    g.memory.write_u32(o, 1).unwrap();
    assert_eq!(g.call("AcpHalAllocateShapeContexts", &[o]), 0);
    let p = g.u64_at(o + 24);
    assert_eq!(g.fails("ApuFree", &[p]), support::RUNTIME_LIMIT);
}
