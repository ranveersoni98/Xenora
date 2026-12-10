#[test]
fn wave6_offline_http_request_contract() {
    const DLL: &str = "libHttpClient.GDK.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (DLL, "HCInitialize"),
        (DLL, "HCHttpCallCreate"),
        (DLL, "HCHttpCallDuplicateHandle"),
        (DLL, "HCHttpCallCloseHandle"),
        (DLL, "HCHttpCallRequestGetRetryAllowed"),
        (DLL, "HCHttpCallRequestSetRetryAllowed"),
        (DLL, "HCHttpCallRequestGetRetryCacheId"),
        (DLL, "HCHttpCallRequestSetRetryCacheId"),
        (DLL, "HCHttpCallRequestGetRetryDelay"),
        (DLL, "HCHttpCallRequestSetRetryDelay"),
        (DLL, "HCHttpCallRequestGetTimeout"),
        (DLL, "HCHttpCallRequestSetTimeout"),
        (DLL, "HCHttpCallRequestGetTimeoutWindow"),
        (DLL, "HCHttpCallRequestSetTimeoutWindow"),
        (DLL, "HCHttpCallRequestSetUrl"),
        (DLL, "HCHttpCallGetRequestUrl"),
        (DLL, "HCHttpCallRequestGetUrl"),
        (DLL, "HCHttpCallRequestSetRequestBodyBytes"),
        (DLL, "HCHttpCallRequestSetRequestBodyString"),
        (DLL, "HCHttpCallRequestGetRequestBodyBytes"),
        (DLL, "HCHttpCallRequestSetHeader"),
        (DLL, "HCHttpCallRequestGetNumHeaders"),
        (DLL, "HCHttpCallRequestGetHeaderAtIndex"),
        (DLL, "HCHttpCallRequestGetHeader"),
        (DLL, "HCHttpCallSetTracing"),
        (DLL, "HCSettingsGetTraceLevel"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let aux = SCRATCH + 0x110;
    let method = SCRATCH + 0x200;
    let url = SCRATCH + 0x240;
    let name = SCRATCH + 0x300;
    let value = SCRATCH + 0x340;
    let body = SCRATCH + 0x400;
    const INVALID: u64 = 0x80070057;
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0x80004005);
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0);
    let h = g.memory.read_u64(out).unwrap();
    assert_ne!(h, 0);
    assert_eq!(g.call("HCHttpCallDuplicateHandle", &[h]), h);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    for (i, get, set, default, new) in [
        (
            0,
            "HCHttpCallRequestGetRetryAllowed",
            "HCHttpCallRequestSetRetryAllowed",
            1,
            0,
        ),
        (
            1,
            "HCHttpCallRequestGetRetryCacheId",
            "HCHttpCallRequestSetRetryCacheId",
            0,
            42,
        ),
        (
            2,
            "HCHttpCallRequestGetRetryDelay",
            "HCHttpCallRequestSetRetryDelay",
            2,
            5,
        ),
        (
            3,
            "HCHttpCallRequestGetTimeout",
            "HCHttpCallRequestSetTimeout",
            30,
            55,
        ),
        (
            4,
            "HCHttpCallRequestGetTimeoutWindow",
            "HCHttpCallRequestSetTimeoutWindow",
            20,
            66,
        ),
    ] {
        g.memory.write_u32(out, 0xaabbccdd).unwrap();
        assert_eq!(g.call(get, &[h, out]), 0);
        let read = if i == 0 {
            u32::from(g.memory.read_u8(out).unwrap())
        } else {
            g.memory.read_u32(out).unwrap()
        };
        assert_eq!(read, default);
        if i == 0 {
            assert_eq!(g.memory.read_u8(out + 1).unwrap(), 0xcc);
        }
        assert_eq!(g.call(set, &[h, u64::from(new)]), 0);
        assert_eq!(g.call(get, &[h, out]), 0);
        let read = if i == 0 {
            u32::from(g.memory.read_u8(out).unwrap())
        } else {
            g.memory.read_u32(out).unwrap()
        };
        assert_eq!(read, new);
    }
    assert_eq!(g.call("HCHttpCallRequestSetTimeout", &[0, 99]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[out]), 0);
    let h2 = g.memory.read_u64(out).unwrap();
    assert_ne!(h, h2);
    assert_eq!(g.call("HCHttpCallRequestGetTimeout", &[h2, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 99);
    assert_eq!(g.call("HCHttpCallRequestGetTimeout", &[h, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 55);
    g.memory.write_bytes(method, b"POST\0").unwrap();
    g.memory
        .write_bytes(url, b"https://example.invalid/test\0")
        .unwrap();
    assert_eq!(g.call("HCHttpCallRequestSetUrl", &[h, method, url]), 0);
    g.memory.write_u8(url, b'X').unwrap();
    assert_eq!(g.call("HCHttpCallRequestGetUrl", &[h, out, aux]), 0);
    let mp = g.memory.read_u64(out).unwrap();
    let up = g.memory.read_u64(aux).unwrap();
    assert_eq!(g.memory.read_u8(mp).unwrap(), b'P');
    assert_eq!(g.memory.read_u8(up).unwrap(), b'h');
    assert_eq!(g.call("HCHttpCallGetRequestUrl", &[h, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), up);
    g.memory.write_bytes(body, &[1, 0, 3]).unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetRequestBodyBytes", &[h, body, 3]),
        0
    );
    g.memory.write_u8(body, 9).unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestGetRequestBodyBytes", &[h, out, aux]),
        0
    );
    let bp = g.memory.read_u64(out).unwrap();
    assert_eq!(g.memory.read_u32(aux).unwrap(), 3);
    assert_eq!(g.memory.read_u8(bp).unwrap(), 1);
    assert_eq!(g.memory.read_u8(bp + 1).unwrap(), 0);
    g.memory.write_bytes(body, b"hi\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetRequestBodyString", &[h, body]),
        0
    );
    assert_eq!(
        g.call("HCHttpCallRequestGetRequestBodyBytes", &[h, out, aux]),
        0
    );
    assert_eq!(g.memory.read_u32(aux).unwrap(), 2);
    let bp = g.memory.read_u64(out).unwrap();
    assert_eq!(g.memory.read_u8(bp + 1).unwrap(), b'i');
    g.memory.write_bytes(name, b"X-Test\0").unwrap();
    g.memory.write_bytes(value, b"one\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetHeader", &[h, name, value, 0]),
        0
    );
    g.memory.write_bytes(name, b"x-test\0").unwrap();
    g.memory.write_bytes(value, b"two\0").unwrap();
    assert_eq!(
        g.call("HCHttpCallRequestSetHeader", &[h, name, value, 0]),
        0
    );
    assert_eq!(g.call("HCHttpCallRequestGetNumHeaders", &[h, out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 1);
    assert_eq!(
        g.call("HCHttpCallRequestGetHeaderAtIndex", &[h, 0, out, aux]),
        0
    );
    let vp = g.memory.read_u64(aux).unwrap();
    assert_eq!(g.memory.read_u8(vp).unwrap(), b't');
    assert_eq!(g.call("HCHttpCallRequestGetHeader", &[h, name, out]), 0);
    assert_eq!(g.memory.read_u64(out).unwrap(), vp);
    assert_eq!(
        g.call("HCHttpCallRequestGetHeaderAtIndex", &[h, 1, out, aux]),
        INVALID
    );
    assert_eq!(g.call("HCHttpCallSetTracing", &[h, 0]), 0);
    assert_eq!(g.call("HCSettingsGetTraceLevel", &[out]), 0);
    assert_eq!(g.memory.read_u32(out).unwrap(), 0);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), 0);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h]), INVALID);
    assert_eq!(g.call("HCHttpCallGetRequestUrl", &[h, out]), INVALID);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[h2]), 0);
}

#[test]
fn wave14_http_async_offline_and_cleanup() {
    const IMPORTS: &[(&str, &str)] = &[
        ("libHttpClient.GDK.dll", "HCInitialize"),
        ("libHttpClient.GDK.dll", "HCIsInitialized"),
        ("libHttpClient.GDK.dll", "HCHttpCallCreate"),
        ("libHttpClient.GDK.dll", "HCHttpCallRequestSetUrl"),
        ("libHttpClient.GDK.dll", "HCHttpCallPerformAsync"),
        (
            "libHttpClient.GDK.dll",
            "HCHttpCallResponseGetNetworkErrorCode",
        ),
        ("libHttpClient.GDK.dll", "HCHttpCallCloseHandle"),
        ("libHttpClient.GDK.dll", "HCCleanupAsync"),
        ("xgameruntime.dll", "XTaskQueueCreate"),
        ("xgameruntime.dll", "XTaskQueueDispatch"),
        ("xgameruntime.dll", "XAsyncGetStatus"),
    ];
    // Completion callback writes one to the caller-owned counter, then returns.
    let callback = vec![0x48, 0x8b, 0x41, 0x08, 0xc7, 0x00, 1, 0, 0, 0, 0xc3];
    let mut g = Guest::new(IMPORTS, &[callback]);
    let queue_out = SCRATCH + 0x10;
    let handle_out = SCRATCH + 0x20;
    let block = SCRATCH + 0x100;
    let cleanup = SCRATCH + 0x180;
    let flag = SCRATCH + 0x200;
    let method = SCRATCH + 0x300;
    let url = SCRATCH + 0x400;
    assert_eq!(g.call("XTaskQueueCreate", &[0, 0, queue_out]), 0);
    let q = g.u64_at(queue_out);
    for b in [block, cleanup] {
        g.memory.write_bytes(b, &[0; 56]).unwrap();
        g.memory.write_u64(b, q).unwrap();
    }
    g.memory.write_u64(block + 8, flag).unwrap();
    g.memory.write_u64(block + 16, support::routine(0)).unwrap();
    g.memory.write_bytes(method, b"GET\0").unwrap();
    g.memory
        .write_bytes(url, b"https://example.invalid/fixture\0")
        .unwrap();
    assert_eq!(g.call("HCInitialize", &[0]), 0);
    assert_eq!(g.call("HCHttpCallCreate", &[handle_out]), 0);
    let call = g.u64_at(handle_out);
    assert_eq!(g.call("HCHttpCallRequestSetUrl", &[call, method, url]), 0);
    assert_eq!(g.call("HCCleanupAsync", &[cleanup]), 0x80004005);
    assert_eq!(g.call("HCHttpCallPerformAsync", &[call, block]), 0);
    assert_eq!(g.call("XAsyncGetStatus", &[block, 0]), 0x800704cf);
    assert_eq!(g.u32_at(flag), 0);
    assert_eq!(g.call("XTaskQueueDispatch", &[q, 1, 0]), 1);
    assert_eq!(g.u32_at(flag), 1);
    assert_eq!(
        g.call(
            "HCHttpCallResponseGetNetworkErrorCode",
            &[call, flag + 8, flag + 12]
        ),
        0
    );
    assert_eq!(g.u32_at(flag + 8), 0x800704cf);
    assert_eq!(g.call("HCHttpCallPerformAsync", &[call, block]), 0x80070057);
    assert_eq!(g.call("HCHttpCallCloseHandle", &[call]), 0);
    assert_eq!(g.call("HCCleanupAsync", &[cleanup]), 0);
    assert_eq!(g.call("XAsyncGetStatus", &[cleanup, 0]), 0);
    assert_eq!(g.call("HCIsInitialized", &[]), 0);
}

#[test]
fn wave9_stream_read_prefix_and_epilogue() {
    const READ: &str = "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z";
    const PREFIX: &str = "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z";
    const NARROW: &str = "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ";
    const WIDE: &str = "?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ";
    const FACET: &str = "?always_noconv@codecvt_base@std@@QEBA_NXZ";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", READ),
        ("msvcp140.dll", PREFIX),
        ("msvcp140.dll", NARROW),
        ("msvcp140.dll", WIDE),
        ("msvcp140.dll", FACET),
    ];
    // Independently authored guest callbacks: no-op lock/unlock, a read
    // that writes one byte, sync failure, and true facet query.
    let routines = [
        vec![0x31, 0xc0, 0xc3],
        vec![0xc6, 0x02, 0x41, 0xb8, 1, 0, 0, 0, 0xc3],
        vec![0xb8, 0xff, 0xff, 0xff, 0xff, 0xc3],
        vec![0xb8, 1, 0, 0, 0, 0xc3],
    ];
    let mut guest = Guest::new(IMPORTS, &routines);
    let stream = SCRATCH + 0x100;
    let ios = stream + 0x20;
    let vb = SCRATCH + 0x200;
    let buffer = SCRATCH + 0x300;
    let table = SCRATCH + 0x400;
    let output = SCRATCH + 0x600;
    guest.memory.write_u64(stream, vb).unwrap();
    guest.memory.write_u32(vb + 4, 0x20).unwrap();
    guest.memory.write_u64(ios + 72, buffer).unwrap();
    guest.memory.write_u64(buffer, table).unwrap();
    for (slot, routine) in [(1, 0), (2, 0), (3, 3), (8, 1), (13, 2)] {
        guest
            .memory
            .write_u64(table + slot * 8, support::routine(routine))
            .unwrap();
    }
    assert_eq!(guest.call(PREFIX, &[stream, 1]), 1);
    assert_eq!(guest.call(READ, &[stream, output, 1]), stream);
    assert_eq!(guest.u64_at(stream + 8), 1);
    assert_eq!(guest.memory.read_u8(output).unwrap(), b'A');
    assert_eq!(guest.u32_at(ios + 16), 0);
    assert_eq!(guest.call(READ, &[stream, output, 2]), stream);
    assert_eq!(guest.u64_at(stream + 8), 1);
    assert_eq!(guest.u32_at(ios + 16), 3);
    assert_eq!(guest.call(PREFIX, &[stream, 1]), 0);
    for symbol in [NARROW, WIDE] {
        guest.memory.write_u32(ios + 16, 0).unwrap();
        guest.memory.write_u32(ios + 24, 0).unwrap();
        guest.call(symbol, &[stream]);
        assert_eq!(guest.u32_at(ios + 16), 0);
        guest.memory.write_u32(ios + 24, 2).unwrap();
        guest.call(symbol, &[stream]);
        assert_eq!(guest.u32_at(ios + 16), 4);
    }
    assert_eq!(guest.call(FACET, &[buffer]), 1);
    guest
        .memory
        .write_u64(table + 3 * 8, support::routine(0))
        .unwrap();
    assert_eq!(guest.call(FACET, &[buffer]), 0);
}

#[test]
fn wave11_stream_position_callbacks() {
    const SEEK: &str = "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z";
    const POS: &str =
        "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z";
    const G: &str =
        "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ";
    const P: &str =
        "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ";
    const IMPORTS: &[(&str, &str)] = &[
        ("msvcp140.dll", SEEK),
        ("msvcp140.dll", POS),
        ("msvcp140.dll", G),
        ("msvcp140.dll", P),
    ];
    // seekoff records the fifth argument into fpos; seekpos returns its
    // incoming position. Both callbacks write the hidden result object.
    let off = vec![
        0x48, 0x8b, 0x44, 0x24, 0x28, 0x48, 0x89, 0x02, 0x31, 0xc0, 0x48, 0x89, 0x42, 8, 0x48,
        0x89, 0x42, 16, 0x48, 0x89, 0xd0, 0xc3,
    ];
    let pos = vec![
        0x49, 0x8b, 0x00, 0x48, 0x89, 0x02, 0x31, 0xc0, 0x48, 0x89, 0x42, 8, 0x48, 0x89, 0x42, 16,
        0x48, 0x89, 0xd0, 0xc3,
    ];
    let mut g = Guest::new(IMPORTS, &[vec![0xc3], off, pos]);
    let stream = SCRATCH + 0x100;
    let ios = stream + 16;
    let vb = SCRATCH + 0x200;
    let buf = SCRATCH + 0x300;
    let table = SCRATCH + 0x400;
    let result = SCRATCH + 0x600;
    g.memory.write_u64(stream, vb).unwrap();
    g.memory.write_u32(vb + 4, 16).unwrap();
    g.memory.write_u64(ios + 72, buf).unwrap();
    g.memory.write_u64(buf, table).unwrap();
    for slot in [1, 2] {
        g.memory
            .write_u64(table + slot * 8, support::routine(0))
            .unwrap();
    }
    g.memory
        .write_u64(table + 10 * 8, support::routine(1))
        .unwrap();
    g.memory
        .write_u64(table + 11 * 8, support::routine(2))
        .unwrap();
    assert_eq!(g.call(G, &[stream, result]), result);
    assert_eq!(g.u64_at(result), 1);
    assert_eq!(g.call(P, &[stream, result]), result);
    assert_eq!(g.u64_at(result), 2);
    g.memory.write_u32(ios + 16, 1).unwrap();
    assert_eq!(g.call(SEEK, &[stream, 12, 0]), stream);
    assert_eq!(g.u32_at(ios + 16), 0);
    g.memory.write_u64(result, u64::MAX).unwrap();
    assert_eq!(g.call(POS, &[stream, result]), stream);
    assert_eq!(g.u32_at(ios + 16), 2);
    assert_eq!(g.call(G, &[stream, result]), result);
    assert_eq!(g.u64_at(result), u64::MAX);
}

#[test]
fn wave2_random_device_returns_host_entropy() {
    const SYMBOL: &str = "?_Random_device@std@@YAIXZ";
    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", SYMBOL)];

    let mut guest = Guest::new(IMPORTS, &[]);
    let mut values = std::collections::BTreeSet::new();

    for _ in 0..16 {
        let value = guest.call(SYMBOL, &[]);
        assert!(value <= u32::MAX as u64);
        values.insert(value);
    }

    assert!(values.len() > 1);
}

#[test]
fn wave5b_error_mapping() {
    const WIN: &str = "?_Winerror_map@std@@YAHH@Z";
    const SYS: &str = "?_Syserror_map@std@@YAPEBDH@Z";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", WIN), ("msvcp140.dll", SYS)];

    let mut guest = Guest::new(IMPORTS, &[]);

    for (input, expected) in [(0, 0), (2, 2), (3, 2), (4, 24), (5, 13), (6, 22)] {
        assert_eq!(guest.call(WIN, &[input]), expected);
    }

    let first = guest.call(SYS, &[13]);
    let second = guest.call(SYS, &[13]);
    let other = guest.call(SYS, &[22]);

    assert_ne!(first, 0);
    assert_eq!(first, second);
    assert_ne!(first, other);

    for (i, byte) in b"permission denied\0".iter().enumerate() {
        assert_eq!(guest.memory.read_u8(first + i as u64).unwrap(), *byte);
    }

    guest.fails(WIN, &[0x7FFF]);
    guest.fails(SYS, &[0x7FFF]);
}

#[test]
fn wave5b_wide_flush_empty_buffer() {
    const FLUSH: &str = "?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ";

    const IMPORTS: &[(&str, &str)] = &[("msvcp140.dll", FLUSH)];

    let mut guest = Guest::new(IMPORTS, &[]);

    let stream = SCRATCH + 0x100;
    let vbtable = SCRATCH + 0x300;
    let ios = stream + 16;

    guest.memory.write_u64(stream, vbtable).unwrap();
    guest.memory.write_u32(vbtable + 4, 16).unwrap();
    guest.memory.write_u64(ios + 72, 0).unwrap();

    assert_eq!(guest.call(FLUSH, &[stream]), stream);
}

#[test]
fn wave5c_media_platform_lite_and_clock() {
    use std::sync::Arc;
    use xenora_loader::services::{MockClock, ServicesState};
    const IMPORTS: &[(&str, &str)] = &[
        ("mfplat.dll", "MFStartup"),
        ("mfplat.dll", "MFShutdown"),
        ("mfplat.dll", "MFGetSystemTime"),
    ];
    let clock = Arc::new(MockClock::new(0));
    let mut guest = Guest::with_state(IMPORTS, &[], ServicesState::new(clock.clone()));
    assert_eq!(guest.call("MFStartup", &[0, 1]) as u32, 0xC00D_36E3);
    assert_eq!(
        guest.call("MFStartup", &[0x0002_0070, 2]) as u32,
        0x8007_0057
    );
    guest.fails("MFStartup", &[0x0002_0070, 0]);
    assert_eq!(guest.call("MFStartup", &[0x0002_0070, 1]), 0);
    assert_eq!(guest.call("MFStartup", &[0x0002_0070, 1]), 0);
    let before = guest.call("MFGetSystemTime", &[]);
    clock.advance(1234);
    assert_eq!(guest.call("MFGetSystemTime", &[]), before + 1234);
    assert_eq!(guest.call("MFShutdown", &[]), 0);
    assert_eq!(guest.call("MFShutdown", &[]), 0);
    guest.fails("MFShutdown", &[]);
}

#[test]
fn wave12_media_attributes_integer_guid_and_lifetime() {
    const MF: &str = "mfplat.dll";
    const OBJ: &str = "xenora_mf_attributes.dll";
    const IMPORTS: &[(&str, &str)] = &[
        (MF, "MFCreateAttributes"),
        (MF, "MFCreateMediaType"),
        (OBJ, "SetUINT32"),
        (OBJ, "GetUINT32"),
        (OBJ, "GetUINT64"),
        (OBJ, "GetItemType"),
        (OBJ, "SetGUID"),
        (OBJ, "GetGUID"),
        (OBJ, "GetCount"),
        (OBJ, "DeleteItem"),
        (OBJ, "QueryInterface"),
        (OBJ, "Release"),
        (OBJ, "CopyAllItems"),
    ];
    let mut g = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let key = out + 32;
    let key2 = out + 48;
    let value = out + 64;
    let result = out + 96;
    g.memory.write_bytes(key, &[1; 16]).unwrap();
    g.memory.write_bytes(key2, &[2; 16]).unwrap();
    g.memory.write_bytes(value, &[3; 16]).unwrap();
    assert_eq!(g.call("MFCreateAttributes", &[out, 4]), 0);
    let a = g.u64_at(out);
    assert_eq!(g.call("MFCreateMediaType", &[out]), 0);
    let b = g.u64_at(out);
    let table = g.u64_at(a);
    assert_ne!(table, 0);
    assert_ne!(g.u64_at(table + 21 * 8), 0);
    assert_eq!(g.call("SetUINT32", &[a, key, 42]), 0);
    assert_eq!(g.call("GetUINT32", &[a, key, result]), 0);
    assert_eq!(g.u32_at(result), 42);
    assert_eq!(g.call("GetItemType", &[a, key, result]), 0);
    assert_eq!(g.u32_at(result), 19);
    assert_eq!(g.call("GetUINT64", &[a, key, result]), 0xc00d36bd);
    assert_eq!(g.call("SetGUID", &[a, key2, value]), 0);
    assert_eq!(g.call("CopyAllItems", &[a, b]), 0);
    assert_eq!(g.call("GetCount", &[b, result]), 0);
    assert_eq!(g.u32_at(result), 2);
    assert_eq!(g.call("GetGUID", &[b, key2, result]), 0);
    assert_eq!(g.u64_at(result), 0x0303030303030303);
    assert_eq!(g.call("DeleteItem", &[b, key]), 0);
    assert_eq!(g.call("GetUINT32", &[b, key, result]), 0xc00d36e6);
    g.memory
        .write_bytes(
            value,
            &[
                0xa8, 0x0f, 0xae, 0x44, 0x31, 0xea, 0x09, 0x41, 0x8d, 0x2e, 0x4c, 0xae, 0x49, 0x97,
                0xc5, 0x55,
            ],
        )
        .unwrap();
    assert_eq!(g.call("QueryInterface", &[a, value, out]), 0x80004002);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.call("QueryInterface", &[b, value, out]), 0);
    assert_eq!(g.u64_at(out), b);
    assert_eq!(g.call("Release", &[b]), 1);
    assert_eq!(g.call("Release", &[b]), 0);
    assert_eq!(g.call("Release", &[a]), 0);
}

#[test]
fn wave15_pcm_source_reader_and_sample_lifetime() {
    const MF: &str = "mfplat.dll";
    const P: &str = "xenora_mf_pcm.dll";
    const A: &str = "xenora_mf_attributes.dll";
    const I: &[(&str, &str)] = &[
        (MF, "MFCreateSourceResolver"),
        ("mfreadwrite.dll", "MFCreateSourceReaderFromMediaSource"),
        (P, "CreateObjectFromURL"),
        (P, "GetNativeMediaType"),
        (P, "ReadSample"),
        (P, "SampleContiguous"),
        (P, "BufferLock"),
        (P, "BufferUnlock"),
        (P, "BufferRelease"),
        (P, "SampleRelease"),
        (P, "ReaderRelease"),
        (P, "SourceRelease"),
        (P, "ResolverRelease"),
        (P, "GetStreamSelection"),
        (A, "GetUINT32"),
        (A, "Release"),
        ("kernel32.dll", "CreateFileW"),
        ("kernel32.dll", "WriteFile"),
        ("kernel32.dll", "CloseHandle"),
    ];
    let mut g = Guest::new(I, &[]);
    let path = SCRATCH + 0x100;
    let data = SCRATCH + 0x200;
    let out = SCRATCH + 0x400;
    let key = out + 0x100;
    let wide: Vec<u8> = "C:\\fixture.wav"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(path, &wide).unwrap();
    let mut wav = b"RIFF".to_vec();
    wav.extend(40u32.to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(8000u32.to_le_bytes());
    wav.extend(16000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(4u32.to_le_bytes());
    wav.extend([1, 2, 3, 4]);
    g.memory.write_bytes(data, &wav).unwrap();
    let h = g.call("CreateFileW", &[path, 0xc0000000, 0, 0, 2, 0, 0]);
    assert_ne!(h, u64::MAX);
    assert_eq!(g.call("WriteFile", &[h, data, wav.len() as u64, out, 0]), 1);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
    assert_eq!(g.call("MFCreateSourceResolver", &[out]), 0);
    let resolver = g.u64_at(out);
    assert_eq!(
        g.call(
            "CreateObjectFromURL",
            &[resolver, path, 1, 0, out + 8, out + 16]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 8), 0);
    let src = g.u64_at(out + 16);
    assert_eq!(
        g.call("MFCreateSourceReaderFromMediaSource", &[src, 0, out]),
        0
    );
    let reader = g.u64_at(out);
    assert_eq!(g.call("GetStreamSelection", &[reader, 0, out + 8]), 0);
    assert_eq!(g.u32_at(out + 8), 1);
    assert_eq!(g.call("GetNativeMediaType", &[reader, 0, 0, out + 16]), 0);
    let mt = g.u64_at(out + 16);
    g.memory
        .write_bytes(
            key,
            &[
                0xe7, 0xea, 0xae, 0x5f, 0x90, 0x02, 0x31, 0x4c, 0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d,
                0x9d, 0xba,
            ],
        )
        .unwrap();
    assert_eq!(g.call("GetUINT32", &[mt, key, out + 24]), 0);
    assert_eq!(g.u32_at(out + 24), 8000);
    assert_eq!(g.call("Release", &[mt]), 0);
    assert_eq!(
        g.call(
            "ReadSample",
            &[reader, 0, 0, out + 8, out + 16, out + 24, out + 32]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 16), 0);
    let sample = g.u64_at(out + 32);
    assert_ne!(sample, 0);
    assert_eq!(g.call("SampleContiguous", &[sample, out + 40]), 0);
    let buffer = g.u64_at(out + 40);
    assert_eq!(
        g.call("BufferLock", &[buffer, out + 48, out + 56, out + 60]),
        0
    );
    assert_eq!(g.u32_at(out + 60), 4);
    let payload = g.u64_at(out + 48);
    assert_eq!(g.u32_at(payload), 0x04030201);
    assert_eq!(g.call("BufferUnlock", &[buffer]), 0);
    assert_eq!(g.call("BufferRelease", &[buffer]), 1);
    assert_eq!(g.call("SampleRelease", &[sample]), 0);
    assert_eq!(
        g.call(
            "ReadSample",
            &[reader, 0, 0, out + 8, out + 16, out + 24, out + 32]
        ),
        0
    );
    assert_eq!(g.u32_at(out + 16), 2);
    assert_eq!(g.u64_at(out + 32), 0);
    assert_eq!(g.u64_at(out + 24), 2500);
    assert_eq!(g.call("ReaderRelease", &[reader]), 0);
    assert_eq!(g.call("SourceRelease", &[src]), 0);
    assert_eq!(g.call("ResolverRelease", &[resolver]), 0);
}

#[test]
fn wave12_exe_tls_cleanup_order_and_once_only() {
    const API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    const IMPORTS: &[(&str, &str)] = &[(API, REG), (API, "atexit"), (API, "_cexit")];
    let out = SCRATCH + 0x100;
    // TLS callback records RCX, RDX, R8, then sets an ordering marker.
    let mut tls = vec![0x48, 0xb8];
    tls.extend(out.to_le_bytes());
    tls.extend([
        0x48, 0x89, 0x08, 0x48, 0x89, 0x50, 8, 0x4c, 0x89, 0x40, 16, 0xc7, 0x40, 24, 1, 0, 0, 0,
        0xc3,
    ]);
    // Ordinary cleanup copies the ordering marker and increments its count.
    let mut ordinary = vec![0x48, 0xb8];
    ordinary.extend(out.to_le_bytes());
    ordinary.extend([0x8b, 0x48, 24, 0x89, 0x48, 28, 0xff, 0x40, 32, 0xc3]);
    let mut g = Guest::new(IMPORTS, &[tls, ordinary]);
    g.call(REG, &[support::routine(0)]);
    assert_eq!(g.call("atexit", &[support::routine(1)]), 0);
    g.call("_cexit", &[]);
    assert_eq!(g.u64_at(out), 0);
    assert_eq!(g.u64_at(out + 8), 0); // DLL_PROCESS_DETACH
    assert_eq!(g.u64_at(out + 16), 0);
    assert_eq!(g.u32_at(out + 24), 1);
    assert_eq!(g.u32_at(out + 28), 1);
    assert_eq!(g.u32_at(out + 32), 1);
    g.memory.write_u32(out + 24, 0).unwrap();
    g.call("_cexit", &[]);
    assert_eq!(g.u32_at(out + 24), 0);
    assert_eq!(g.u32_at(out + 32), 1);
}

#[test]
fn recovered_exe_tls_callback_runs_before_normal_exit() {
    const DLL: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    let out = SCRATCH + 0x900;
    let mut callback = vec![0x48, 0xb8];
    callback.extend(out.to_le_bytes());
    callback.extend([0xc7, 0x00, 0x2a, 0, 0, 0, 0xc3]);
    let mut guest = Guest::new(&[(DLL, REG), (DLL, "exit")], &[callback]);
    guest.call(REG, &[support::routine(0)]);
    assert_eq!(
        guest.run("exit", &[17]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(17)
    );
    assert_eq!(guest.memory.read_u32(out).unwrap(), 42);
}

#[test]
fn wave12_normal_exit_runs_tls_and_quick_exit_does_not() {
    const API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    const REG: &str = "_register_thread_local_exe_atexit_callback";
    const IMPORTS: &[(&str, &str)] = &[
        (API, REG),
        (API, "exit"),
        (API, "_c_exit"),
        ("vcruntime140.dll", "__std_terminate"),
    ];
    let out = SCRATCH + 0x100;
    let mut code = vec![0x48, 0xb8];
    code.extend(out.to_le_bytes());
    code.extend([0xc7, 0x00, 1, 0, 0, 0, 0xc3]);
    let mut g = Guest::new(IMPORTS, &[code.clone()]);
    g.call(REG, &[support::routine(0)]);
    g.call("_c_exit", &[]);
    assert_eq!(g.u32_at(out), 0);
    assert_eq!(
        g.run("exit", &[17]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(17)
    );
    assert_eq!(g.u32_at(out), 1);
    let mut g = Guest::new(IMPORTS, &[code]);
    g.call(REG, &[support::routine(0)]);
    assert_eq!(
        g.run("__std_terminate", &[]).1,
        xenora_loader::cpu::ExitReason::ProcessExit(3)
    );
    assert_eq!(g.u32_at(out), 0);
}

