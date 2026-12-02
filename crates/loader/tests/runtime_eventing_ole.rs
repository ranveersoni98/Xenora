// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH, routine as guest_routine};
const IMPORTS: &[(&str, &str)] = &[
    ("combase.dll", "CreateStreamOnHGlobal"),
    ("advapi32.dll", "EventEnabled"),
    ("advapi32.dll", "EventProviderEnabled"),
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
    ("oleaut32.dll", "VariantChangeType"),
    ("oleaut32.dll", "VariantChangeTypeEx"),
    ("oleaut32.dll", "SystemTimeToVariantTime"),
    ("oleaut32.dll", "VariantTimeToSystemTime"),
    ("oleaut32.dll", "VariantCopyInd"),
    ("oleaut32.dll", "DosDateTimeToVariantTime"),
    ("oleaut32.dll", "VariantTimeToDosDateTime"),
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
    assert_eq!(g.call("EventEnabled", &[provider, OUT + 0x20]), 0);
    assert_eq!(g.call("EventProviderEnabled", &[provider, 4, 0x20]), 0);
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

fn variant_u32(g: &mut Guest, address: u64, vt: u16, value: u32) {
    g.memory.write_bytes(address, &[0; 24]).unwrap();
    g.memory.write_u16(address, vt).unwrap();
    g.memory.write_u32(address + 8, value).unwrap();
}

fn variant_u64(g: &mut Guest, address: u64, vt: u16, value: u64) {
    g.memory.write_bytes(address, &[0; 24]).unwrap();
    g.memory.write_u16(address, vt).unwrap();
    g.memory.write_u64(address + 8, value).unwrap();
}

#[test]
fn variant_change_type_numeric_boolean_and_inplace_semantics() {
    let mut g = Guest::new(IMPORTS, &[]);
    const TYPEMISMATCH: u64 = 0x8002_0005;
    const OVERFLOW: u64 = 0x8002_000a;
    const BADVARTYPE: u64 = 0x8002_0008;

    // Widening and exact narrowing integer conversions succeed.
    variant_u32(&mut g, OUT, 3, 1234); // VT_I4
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 2]), 0);
    assert_eq!(g.u16_at(OUT + 0x40), 2);
    assert_eq!(g.u16_at(OUT + 0x48), 1234);
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 21]), 0);
    assert_eq!(g.u64_at(OUT + 0x48), 1234);

    // Signed-to-unsigned and out-of-range integer conversions overflow.
    variant_u32(&mut g, OUT, 3, -1i32 as u32);
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 19]),
        OVERFLOW
    );
    variant_u32(&mut g, OUT, 19, 4_000_000_000);
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]),
        OVERFLOW
    );
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 18]),
        OVERFLOW
    );

    // Floating-point to integer conversion uses documented round-half-even
    // (Dutch) behavior: 2.5 -> 2, 3.5 -> 4 and -2.5 -> -2.
    variant_u64(&mut g, OUT, 5, 2.5f64.to_bits());
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]), 0);
    assert_eq!(g.u32_at(OUT + 0x48) as i32, 2);
    variant_u64(&mut g, OUT, 5, 3.5f64.to_bits());
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]), 0);
    assert_eq!(g.u32_at(OUT + 0x48) as i32, 4);
    variant_u64(&mut g, OUT, 5, (-2.5f64).to_bits());
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]), 0);
    assert_eq!(g.u32_at(OUT + 0x48) as i32, -2);
    variant_u64(&mut g, OUT, 5, 129.5f64.to_bits());
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 16]),
        OVERFLOW,
        "129.5 rounds to 130 and cannot fit VT_I1"
    );
    variant_u64(&mut g, OUT, 5, f64::NAN.to_bits());
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]),
        OVERFLOW
    );

    // Numeric truth conversion normalizes VARIANT_TRUE to -1.
    variant_u32(&mut g, OUT, 3, 0);
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 11]), 0);
    assert_eq!(g.u16_at(OUT + 0x48), 0);
    variant_u32(&mut g, OUT, 3, 42);
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 11]), 0);
    assert_eq!(g.u16_at(OUT + 0x48), 0xffff);

    // Boolean-to-signed numeric conversion preserves VARIANT_TRUE as -1.
    g.memory.write_bytes(OUT, &[0; 24]).unwrap();
    g.memory.write_u16(OUT, 11).unwrap();
    g.memory.write_u16(OUT + 8, 0xffff).unwrap();
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 3]), 0);
    assert_eq!(g.u32_at(OUT + 0x48) as i32, -1);
    // The public contract does not establish whether true converts to unsigned
    // types as 1 or as a sign-extended bit pattern; reject that boundary.
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 19]),
        TYPEMISMATCH
    );

    // Boolean-to-string supports the documented invariant numeric form and
    // VARIANT_ALPHABOOL. Localized boolean text is not fabricated.
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 0, 8]), 0);
    assert_eq!(g.u16_at(OUT + 0x40), 8);
    let numeric_text = g.u64_at(OUT + 0x48);
    assert_eq!(g.call("SysStringLen", &[numeric_text]), 2);
    assert_eq!(g.u16_at(numeric_text), '-' as u16);
    assert_eq!(g.u16_at(numeric_text + 2), '1' as u16);
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0);
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 2, 8]), 0);
    let alpha_text = g.u64_at(OUT + 0x48);
    assert_eq!(g.call("SysStringLen", &[alpha_text]), 4);
    assert_eq!(g.u16_at(alpha_text), 'T' as u16);
    assert_eq!(g.u16_at(alpha_text + 2), 'r' as u16);
    assert_eq!(g.u16_at(alpha_text + 4), 'u' as u16);
    assert_eq!(g.u16_at(alpha_text + 6), 'e' as u16);
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0);
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT, 0x10, 8]),
        TYPEMISMATCH
    );

    // In-place scalar conversion preserves the source value before clearing.
    variant_u32(&mut g, OUT + 0x80, 3, 77);
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x80, OUT + 0x80, 0, 2]),
        0
    );
    assert_eq!(g.u16_at(OUT + 0x80), 2);
    assert_eq!(g.u16_at(OUT + 0x88), 77);

    // Existing destination ownership is released only after conversion storage
    // has been produced, including when producing a new owned BSTR.
    wide(&mut g, OUT + 0x200, "old destination");
    let old = g.call("SysAllocString", &[OUT + 0x200]);
    g.memory.write_bytes(OUT + 0x40, &[0; 24]).unwrap();
    g.memory.write_u16(OUT + 0x40, 8).unwrap();
    g.memory.write_u64(OUT + 0x48, old).unwrap();
    assert_eq!(g.call("VariantChangeType", &[OUT + 0x40, OUT, 2, 8]), 0);
    let new_text = g.u64_at(OUT + 0x48);
    assert_ne!(new_text, old);
    assert!(g.memory.read_u64(old - 4).is_err());
    assert_eq!(g.call("SysStringLen", &[new_text]), 4);
    assert_eq!(g.call("VariantClear", &[OUT + 0x40]), 0);

    // The Ex form accepts the invariant locale for supported scalar conversion
    // and rejects fabricated user-locale behavior.
    variant_u32(&mut g, OUT + 0x80, 3, 42);
    assert_eq!(
        g.call("VariantChangeTypeEx", &[OUT + 0x40, OUT + 0x80, 0x7f, 0, 2]),
        0
    );
    assert_eq!(g.u16_at(OUT + 0x48), 42);
    assert_eq!(
        g.call(
            "VariantChangeTypeEx",
            &[OUT + 0x40, OUT + 0x80, 0x409, 0, 2]
        ),
        TYPEMISMATCH
    );
    // Numeric-to-string conversion beyond the boolean special case, invalid
    // target flags/forms and object coercion are explicit unsupported failures.
    variant_u32(&mut g, OUT + 0x80, 3, 42);
    assert_eq!(
        g.call("VariantChangeType", &[OUT + 0x40, OUT + 0x80, 0, 8]),
        TYPEMISMATCH
    );
    assert_eq!(
        g.call(
            "VariantChangeType",
            &[OUT + 0x40, OUT + 0x80, 0, 0x4000 | 3]
        ),
        BADVARTYPE
    );
}

fn write_system_time(g: &mut Guest, address: u64, parts: [u16; 8]) {
    for (index, value) in parts.iter().enumerate() {
        g.memory
            .write_u16(address + 2 * index as u64, *value)
            .unwrap();
    }
}

fn read_system_time(g: &Guest, address: u64) -> [u16; 8] {
    let mut out = [0; 8];
    for (index, value) in out.iter_mut().enumerate() {
        *value = g.u16_at(address + 2 * index as u64);
    }
    out
}

fn variant_time_invocation() -> Vec<u8> {
    let index = IMPORTS
        .iter()
        .position(|(_, name)| *name == "VariantTimeToSystemTime")
        .unwrap() as u64;
    let target = support::BASE + u64::from(support::CODE_RVA) + 16 * index;
    let mut code = vec![0x48, 0xa1];
    code.extend_from_slice(&(OUT + 0x60).to_le_bytes()); // mov rax,[bits]
    code.extend_from_slice(&[0x66, 0x48, 0x0f, 0x6e, 0xc0]); // movq xmm0,rax
    code.extend_from_slice(&[0x48, 0xba]);
    code.extend_from_slice(&(OUT + 0x40).to_le_bytes()); // mov rdx,output
    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&target.to_le_bytes()); // mov rax,import stub
    code.extend_from_slice(&[0xff, 0xd0, 0xf4]); // call rax; hlt
    code
}

fn call_variant_time_to_system_time(g: &mut Guest, value: f64) -> u64 {
    g.memory.write_u64(OUT + 0x60, value.to_bits()).unwrap();
    let (cpu, exit) = g.execute(guest_routine(0), 1000);
    assert_eq!(exit, xenora_loader::cpu::ExitReason::Halt);
    cpu.get(xenora_loader::cpu::Register::Rax)
}

fn dos_time_invocation() -> Vec<u8> {
    let index = IMPORTS
        .iter()
        .position(|(_, name)| *name == "VariantTimeToDosDateTime")
        .unwrap() as u64;
    let target = support::BASE + u64::from(support::CODE_RVA) + 16 * index;
    let mut code = vec![0x48, 0xa1];
    code.extend_from_slice(&(OUT + 0x60).to_le_bytes()); // mov rax,[bits]
    code.extend_from_slice(&[0x66, 0x48, 0x0f, 0x6e, 0xc0]); // movq xmm0,rax
    code.extend_from_slice(&[0x48, 0xba]);
    code.extend_from_slice(&(OUT + 0x70).to_le_bytes()); // mov rdx,dos_date
    code.extend_from_slice(&[0x49, 0xb8]);
    code.extend_from_slice(&(OUT + 0x72).to_le_bytes()); // mov r8,dos_time
    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&target.to_le_bytes()); // mov rax,import stub
    code.extend_from_slice(&[0xff, 0xd0, 0xf4]); // call rax; hlt
    code
}

fn call_variant_time_to_dos(g: &mut Guest, value: f64) -> u64 {
    g.memory.write_u64(OUT + 0x60, value.to_bits()).unwrap();
    let (cpu, exit) = g.execute(guest_routine(1), 1000);
    assert_eq!(exit, xenora_loader::cpu::ExitReason::Halt);
    cpu.get(xenora_loader::cpu::Register::Rax)
}

#[test]
fn variant_time_system_time_round_trip_and_validation() {
    let mut g = Guest::new(IMPORTS, &[variant_time_invocation(), dos_time_invocation()]);
    // 1970-01-01 00:00:00 is OLE DATE day 25569. Thursday is weekday 4.
    write_system_time(&mut g, OUT, [1970, 1, 0, 1, 0, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    assert_eq!(f64::from_bits(g.u64_at(OUT + 0x20)), 25569.0);
    assert_eq!(call_variant_time_to_system_time(&mut g, 25569.0), 1);
    assert_eq!(
        read_system_time(&g, OUT + 0x40),
        [1970, 1, 4, 1, 0, 0, 0, 0]
    );

    // Negative OLE dates keep the fractional time magnitude separate from the
    // signed whole-day component: -1.25 is 06:00 on day -1 (1899-12-29).
    assert_eq!(call_variant_time_to_system_time(&mut g, -1.25), 1);
    assert_eq!(
        read_system_time(&g, OUT + 0x40),
        [1899, 12, 5, 29, 6, 0, 0, 0]
    );
    write_system_time(&mut g, OUT, [1899, 12, 0, 29, 6, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    assert_eq!(f64::from_bits(g.u64_at(OUT + 0x20)), -1.25);

    // Input milliseconds are ignored because variant time resolves to seconds.
    write_system_time(&mut g, OUT, [2024, 2, 0, 29, 23, 59, 58, 987]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    let roundtrip = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(call_variant_time_to_system_time(&mut g, roundtrip), 1);
    let parts = read_system_time(&g, OUT + 0x40);
    assert_eq!(&parts[..2], &[2024, 2]);
    assert_eq!(&parts[3..], &[29, 23, 59, 58, 0]);
    // Documented day repair rolls day overflow and day zero across month
    // boundaries, while invalid months, days over 31 and invalid times fail.
    write_system_time(&mut g, OUT, [2001, 2, 0, 29, 0, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    let repaired_overflow = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(
        call_variant_time_to_system_time(&mut g, repaired_overflow),
        1
    );
    assert_eq!(read_system_time(&g, OUT + 0x40)[..4], [2001, 3, 4, 1]);
    write_system_time(&mut g, OUT, [2001, 2, 0, 0, 0, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    let repaired_zero = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(call_variant_time_to_system_time(&mut g, repaired_zero), 1);
    assert_eq!(read_system_time(&g, OUT + 0x40)[..4], [2001, 1, 3, 31]);
    write_system_time(&mut g, OUT, [2001, 13, 0, 1, 0, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 0);
    write_system_time(&mut g, OUT, [2001, 1, 0, 32, 0, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 0);
    write_system_time(&mut g, OUT, [2001, 1, 0, 1, 24, 0, 0, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 0);

    // Inverse conversion rounds fractional time to the nearest whole second
    // and always reports zero milliseconds.
    assert_eq!(
        call_variant_time_to_system_time(&mut g, 25569.0 + 0.6 / 86_400.0),
        1
    );
    assert_eq!(
        read_system_time(&g, OUT + 0x40),
        [1970, 1, 4, 1, 0, 0, 1, 0]
    );
    // Packed MS-DOS date/time round trips at its documented two-second
    // granularity. 0x585d is 2024-02-29 and 0xbf7d is 23:59:58.
    assert_eq!(
        g.call("DosDateTimeToVariantTime", &[0x585d, 0xbf7d, OUT + 0x20]),
        1
    );
    let dos_serial = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(dos_serial.to_bits(), roundtrip.to_bits());
    assert_eq!(call_variant_time_to_dos(&mut g, dos_serial), 1);
    assert_eq!(g.u16_at(OUT + 0x70), 0x585d);
    assert_eq!(g.u16_at(OUT + 0x72), 0xbf7d);

    // DOS conversion shares documented day repair. 2001-02-29 resolves to
    // 2001-03-01 before conversion to an OLE DATE.
    let dos_repaired = ((2001 - 1980) << 9) | (2 << 5) | 29;
    assert_eq!(
        g.call("DosDateTimeToVariantTime", &[dos_repaired, 0, OUT + 0x20]),
        1
    );
    let repaired_dos_serial = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(
        call_variant_time_to_system_time(&mut g, repaired_dos_serial),
        1
    );
    assert_eq!(read_system_time(&g, OUT + 0x40)[..4], [2001, 3, 4, 1]);

    // Odd seconds are truncated to the DOS format's two-second granularity.
    write_system_time(&mut g, OUT, [2024, 2, 0, 29, 23, 59, 59, 0]);
    assert_eq!(g.call("SystemTimeToVariantTime", &[OUT, OUT + 0x20]), 1);
    let odd_second = f64::from_bits(g.u64_at(OUT + 0x20));
    assert_eq!(call_variant_time_to_dos(&mut g, odd_second), 1);
    assert_eq!(g.u16_at(OUT + 0x72), 0xbf7d);

    assert_eq!(
        g.call("DosDateTimeToVariantTime", &[1 << 5, 0, OUT + 0x20]),
        0,
        "January day zero in 1980 would repair outside the MS-DOS date range"
    );

    // Bit fields outside the representable DOS date/time ranges fail rather
    // than being masked into a different timestamp.
    assert_eq!(
        g.call(
            "DosDateTimeToVariantTime",
            &[120 << 9 | 1 << 5 | 1, 0, OUT + 0x20]
        ),
        0
    );
    assert_eq!(
        g.call("DosDateTimeToVariantTime", &[0x585d, 30, OUT + 0x20]),
        0
    );
    assert_eq!(call_variant_time_to_dos(&mut g, 25569.0), 0);
    assert_eq!(call_variant_time_to_system_time(&mut g, f64::NAN), 0);
}
