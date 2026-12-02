// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};
const IMPORTS: &[(&str, &str)] = &[
    ("combase.dll", "CreateStreamOnHGlobal"),
    ("advapi32.dll", "EventRegister"),
    ("advapi32.dll", "EventUnregister"),
    ("advapi32.dll", "EventWrite"),
    ("advapi32.dll", "EventWriteString"),
    ("advapi32.dll", "EventWriteTransfer"),
    ("advapi32.dll", "EventActivityIdControl"),
    ("advapi32.dll", "EventSetInformation"),
    ("rpcrt4.dll", "UuidCreate"),
    ("oleaut32.dll", "SysAllocString"),
    ("oleaut32.dll", "SysAllocStringLen"),
    ("oleaut32.dll", "SysAllocStringByteLen"),
    ("oleaut32.dll", "SysFreeString"),
    ("oleaut32.dll", "SysStringLen"),
    ("oleaut32.dll", "SysStringByteLen"),
    ("oleaut32.dll", "SysAddRefString"),
    ("oleaut32.dll", "SysReAllocString"),
    ("oleaut32.dll", "SysReleaseString"),
    ("oleaut32.dll", "VariantInit"),
    ("oleaut32.dll", "VariantClear"),
    ("oleaut32.dll", "VariantCopy"),
    ("oleaut32.dll", "VariantCopyInd"),
];
const OUT: u64 = SCRATCH;
fn wide(g: &mut Guest, address: u64, text: &str) {
    for (i, u) in text.encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(address + 2 * i as u64, u).unwrap();
    }
}

#[test]
fn event_registration_activity_transfer_and_uuid_lifecycle() {
    let mut g = Guest::new(IMPORTS, &[]);
    let guid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    g.memory.write_bytes(OUT, &guid).unwrap();
    assert_eq!(g.call("EventRegister", &[OUT, 0, 0, OUT + 0x10]), 0);
    let provider = g.u64_at(OUT + 0x10);
    assert_ne!(provider, 0);
    // WriteTransfer validates descriptor and two payload descriptors.
    g.memory
        .write_bytes(
            OUT + 0x20,
            &[1, 0, 42, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        )
        .unwrap();
    g.memory.write_bytes(OUT + 0x80, b"abcdef").unwrap();
    // x64 EVENT_DATA_DESCRIPTOR is Ptr at offset zero and Size at offset eight.
    g.memory.write_u64(OUT + 0x100, OUT + 0x80).unwrap();
    g.memory.write_u32(OUT + 0x108, 6).unwrap();
    g.memory.write_u64(OUT + 0x110, 0).unwrap();
    g.memory.write_u32(OUT + 0x118, 0).unwrap();
    assert_eq!(
        g.call("EventWrite", &[provider, OUT + 0x20, 2, OUT + 0x100]),
        0
    );
    assert_eq!(
        g.call(
            "EventWriteTransfer",
            &[provider, OUT + 0x20, 0, 0, 2, OUT + 0x100]
        ),
        0
    );
    wide(&mut g, OUT + 0x180, "event text");
    assert_eq!(
        g.call("EventWriteString", &[provider, 4, 0x20, OUT + 0x180]),
        0
    );
    assert_eq!(g.call("EventWriteString", &[provider, 4, 0x20, 0]), 87);
    assert_eq!(
        g.call("EventWriteString", &[0xdead, 4, 0x20, OUT + 0x180]),
        6
    );
    assert_eq!(
        g.call("EventWriteTransfer", &[0xdead, OUT + 0x20, 0, 0, 0, 0]),
        6
    );
    assert_eq!(g.call("EventSetInformation", &[provider, 0, 0, 0]), 50);
    assert_eq!(g.call("EventActivityIdControl", &[3, OUT + 0x40]), 0);
    let first = (0..16)
        .map(|i| g.memory.read_u8(OUT + 0x40 + i).unwrap())
        .collect::<Vec<_>>();
    assert_ne!(first, vec![0; 16]);
    assert_eq!(g.call("EventActivityIdControl", &[2, OUT + 0x40]), 0);
    assert_eq!(g.call("EventActivityIdControl", &[5, OUT + 0x60]), 0);
    assert_eq!(
        (0..16)
            .map(|i| g.memory.read_u8(OUT + 0x60 + i).unwrap())
            .collect::<Vec<_>>(),
        first
    );
    assert_eq!(g.call("EventUnregister", &[provider]), 0);
    assert_eq!(g.call("EventUnregister", &[provider]), 6);
    assert_eq!(g.call("UuidCreate", &[OUT + 0x90]), 0);
    assert_ne!(
        (0..16)
            .map(|i| g.memory.read_u8(OUT + 0x90 + i).unwrap())
            .collect::<Vec<_>>(),
        vec![0; 16]
    );
    assert_eq!(g.memory.read_u8(OUT + 0x96).unwrap() & 0xf0, 0x40);
    assert_eq!(g.memory.read_u8(OUT + 0x98).unwrap() & 0xc0, 0x80);
}

#[test]
fn oleautomation_bstr_variant_copy_clear_lifecycle() {
    let mut g = Guest::new(IMPORTS, &[]);
    wide(&mut g, OUT, "owned");
    let bstr = g.call("SysAllocString", &[OUT]);
    assert_ne!(bstr, 0);
    assert_eq!(g.call("SysStringLen", &[bstr]), 5);
    let uninitialized = g.call("SysAllocStringLen", &[0, 7]);
    assert_ne!(uninitialized, 0);
    assert_eq!(g.call("SysStringLen", &[uninitialized]), 7);
    assert_eq!(
        g.u16_at(uninitialized + 14),
        0,
        "allocator appends the terminator"
    );
    g.call("SysFreeString", &[uninitialized]);

    g.memory.write_bytes(OUT + 0x180, b"a\0bcd").unwrap();
    let binary = g.call("SysAllocStringByteLen", &[OUT + 0x180, 5]);
    assert_ne!(binary, 0);
    assert_eq!(g.call("SysStringByteLen", &[binary]), 5);
    let mut copied = [0; 7];
    g.memory.read_bytes(binary, &mut copied).unwrap();
    assert_eq!(&copied[..5], b"a\0bcd");
    assert_eq!(&copied[5..], &[0, 0], "byte strings are NUL-terminated");
    g.call("SysFreeString", &[binary]);
    let odd = g.call("SysAllocStringByteLen", &[0, 3]);
    assert_ne!(odd, 0);
    assert_eq!(g.call("SysStringByteLen", &[odd]), 3);
    assert_eq!(g.u16_at(odd + 3), 0, "terminator follows odd byte payloads");
    g.call("SysFreeString", &[odd]);
    assert_eq!(g.call("SysAddRefString", &[bstr]), 0);
    // Reallocate through a pointer, then use it as a deep-copied VARIANT payload.
    wide(&mut g, OUT, "replacement");
    g.memory.write_u64(OUT + 0x20, bstr).unwrap();
    assert_eq!(g.call("SysReAllocString", &[OUT + 0x20, OUT]), 1);
    let replacement = g.u64_at(OUT + 0x20);
    assert_ne!(replacement, bstr);
    assert_eq!(g.call("SysStringLen", &[replacement]), 11);
    g.call("VariantInit", &[OUT + 0x40]);
    g.memory.write_u16(OUT + 0x40, 8).unwrap();
    g.memory.write_u64(OUT + 0x48, replacement).unwrap();
    assert_eq!(g.call("VariantCopy", &[OUT + 0x60, OUT + 0x40]), 0);
    let copy = g.u64_at(OUT + 0x68);
    assert_ne!(copy, 0);
    assert_ne!(copy, replacement);
    assert_eq!(g.call("SysStringLen", &[copy]), 11);
    assert_eq!(g.call("VariantClear", &[OUT + 0x60]), 0);
    assert_eq!(g.u16_at(OUT + 0x60), 0);
    assert!(
        g.memory.read_u64(copy - 4).is_err(),
        "VariantClear releases the copied BSTR"
    );
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0);
    assert!(g.memory.read_u64(replacement - 4).is_err());
    // VariantCopyInd removes scalar and nested VT_BYREF indirection.
    g.memory.write_u32(OUT + 0x100, 1234).unwrap();
    g.memory.write_u16(OUT + 0x80, 0x4000 | 3).unwrap();
    g.memory.write_u64(OUT + 0x88, OUT + 0x100).unwrap();
    g.call("VariantInit", &[OUT + 0xa0]);
    assert_eq!(g.call("VariantCopyInd", &[OUT + 0xa0, OUT + 0x80]), 0);
    assert_eq!(g.u16_at(OUT + 0xa0), 3);
    assert_eq!(g.u32_at(OUT + 0xa8), 1234);

    g.memory.write_u16(OUT + 0x120, 3).unwrap();
    g.memory.write_u32(OUT + 0x128, 456).unwrap();
    g.memory.write_u16(OUT + 0x140, 0x4000 | 12).unwrap();
    g.memory.write_u64(OUT + 0x148, OUT + 0x120).unwrap();
    g.memory.write_u16(OUT + 0x160, 0x4000 | 12).unwrap();
    g.memory.write_u64(OUT + 0x168, OUT + 0x140).unwrap();
    assert_eq!(g.call("VariantCopyInd", &[OUT + 0xa0, OUT + 0x160]), 0);
    assert_eq!(g.u16_at(OUT + 0xa0), 3);
    assert_eq!(g.u32_at(OUT + 0xa8), 456);

    wide(&mut g, OUT, "indirect");
    let indirect_bstr = g.call("SysAllocString", &[OUT]);
    g.memory.write_u64(OUT + 0x100, indirect_bstr).unwrap();
    g.memory.write_u16(OUT + 0x80, 0x4000 | 8).unwrap();
    g.memory.write_u64(OUT + 0x88, OUT + 0x100).unwrap();
    assert_eq!(g.call("VariantCopyInd", &[OUT + 0xa0, OUT + 0x80]), 0);
    assert_eq!(g.u16_at(OUT + 0xa0), 8);
    let copied_indirect = g.u64_at(OUT + 0xa8);
    assert_ne!(copied_indirect, indirect_bstr);
    assert_eq!(g.call("SysStringLen", &[copied_indirect]), 8);
    assert_eq!(g.call("VariantClear", &[OUT + 0xa0]), 0);

    // In-place indirection copies duplicate the owned string before clearing it.
    g.memory.write_bytes(OUT + 0xa0, &[0; 24]).unwrap();
    g.memory.write_u16(OUT + 0xa0, 0x4000 | 8).unwrap();
    g.memory.write_u64(OUT + 0xa8, OUT + 0x100).unwrap();
    assert_eq!(g.call("VariantCopyInd", &[OUT + 0xa0, OUT + 0xa0]), 0);
    assert_eq!(g.u16_at(OUT + 0xa0), 8);
    assert_ne!(g.u64_at(OUT + 0xa8), indirect_bstr);
    assert_eq!(g.call("SysStringLen", &[g.u64_at(OUT + 0xa8)]), 8);
    assert_eq!(g.call("VariantClear", &[OUT + 0xa0]), 0);
    g.call("SysFreeString", &[indirect_bstr]);

    // Xenora-owned interface variants use normal COM reference lifetime.
    assert_eq!(g.call("CreateStreamOnHGlobal", &[0, 1, OUT + 0x20]), 0);
    let stream = g.u64_at(OUT + 0x20);
    g.memory.write_bytes(OUT + 0x40, &[0; 24]).unwrap();
    g.memory.write_u16(OUT + 0x40, 13).unwrap();
    g.memory.write_u64(OUT + 0x48, stream).unwrap();
    assert_eq!(g.call("VariantCopy", &[OUT + 0x60, OUT + 0x40]), 0);
    assert_eq!(g.u16_at(OUT + 0x60), 13);
    assert_eq!(g.u64_at(OUT + 0x68), stream);
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0);
    assert!(
        g.memory.read_u64(stream).is_ok(),
        "copied interface retains object"
    );
    assert_eq!(g.call("VariantClear", &[OUT + 0x60]), 0);
    assert!(
        g.memory.read_u64(stream).is_err(),
        "final interface release destroys object"
    );
    g.memory.write_u16(OUT + 0x40, 13).unwrap();
    g.memory.write_u64(OUT + 0x48, 0xdead_beef).unwrap();
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0x8002_0008);

    // Unsupported array/byref forms fail explicitly rather than fabricating ownership.
    g.memory.write_u16(OUT + 0x80, 0x2000 | 3).unwrap();
    assert_eq!(g.call("VariantClear", &[OUT + 0x80]), 0x8002_0008);
}
