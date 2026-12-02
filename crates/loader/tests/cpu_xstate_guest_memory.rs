// SPDX-License-Identifier: GPL-3.0-or-later

// Intel SDM Vol. 2, FXSAVE, FXRSTOR and XRSTOR instruction descriptions;
// Vol. 1 §§13.4–13.8 for extended-state components and standard layout.
// Sparse ranges and transactional errors exercise Xenora's synthetic memory
// policy; the tests do not infer the access footprint or exception ordering
// of physical x86 hardware from it.
use xenora_loader::cpu::xstate::{ExtendedState, PointerFormat};
use xenora_loader::cpu::{ExitReason, Mxcsr};
use xenora_loader::{GuestMemory, MemoryError, MemoryPermissions as P};

const BASE: u64 = 0x4000;
const WRITE_ONLY: P = P {
    read: false,
    write: true,
    execute: false,
};
const FULL_FORMAT: PointerFormat = PointerFormat::Pointer64;
const LEGACY_FORMAT: PointerFormat = PointerFormat::Legacy32;
const XMM: u128 = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdef;
const YMM: u128 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
const ST7: [u8; 10] = [1, 2, 3, 4, 5, 6, 7, 128, 0xff, 0x3f];

fn state() -> ExtendedState {
    let mut state = ExtendedState::default();
    state.x87.control = 0x077f;
    state.x87.status = 0x3800; // TOP=7.
    state.x87.tag = 0x3fff; // Only physical R7 is nonempty (valid).
    state.st[7] = ST7;
    state.fip = 0x1122_3344_5566_7788;
    state.fdp = 0x99aa_bbcc_ddee_ff00;
    state.fop = 0x321;
    state.fcs = 0x1234;
    state.fds = 0x5678;
    state.mxcsr = Mxcsr(0x3f80);
    state.xmm[15] = XMM;
    state.ymm_high[15] = YMM;
    state
}

// Authored from the standard legacy layout, with TOP=7 and FTW bit 7.
fn legacy_image(format: PointerFormat) -> [u8; 416] {
    let mut bytes = [0; 416];
    bytes[..8].copy_from_slice(&[0x7f, 0x07, 0, 0x38, 0x80, 0, 0x21, 0x03]);
    match format {
        PointerFormat::Legacy32 => {
            bytes[8..16].copy_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x34, 0x12, 0, 0]);
            bytes[16..24].copy_from_slice(&[0, 0xff, 0xee, 0xdd, 0x78, 0x56, 0, 0]);
        }
        PointerFormat::Pointer64 => {
            bytes[8..16].copy_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
            bytes[16..24].copy_from_slice(&[0, 0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99]);
        }
    }
    bytes[24..32].copy_from_slice(&[0x80, 0x3f, 0, 0, 0xff, 0xff, 0, 0]);
    bytes[32..42].copy_from_slice(&ST7);
    bytes[400..416].copy_from_slice(&XMM.to_le_bytes());
    bytes
}

fn map_at(memory: &mut GuestMemory, offset: u64, bytes: &[u8], permissions: P) {
    memory
        .map_region_with_data(BASE + offset, bytes.len(), permissions, bytes)
        .unwrap();
}

fn header(memory: &mut GuestMemory, present: u64, compact: u64, reserved: u64) {
    let mut fields = [0; 24];
    fields[..8].copy_from_slice(&present.to_le_bytes());
    fields[8..16].copy_from_slice(&compact.to_le_bytes());
    fields[16..24].copy_from_slice(&reserved.to_le_bytes());
    map_at(memory, 512, &fields, P::READ_ONLY);
}

fn unmapped(offset: u64) -> ExitReason {
    ExitReason::MemoryFault(MemoryError::UnmappedAddress(BASE + offset))
}

fn denied(offset: u64, required: &'static str) -> ExitReason {
    ExitReason::MemoryFault(MemoryError::PermissionViolation {
        address: BASE + offset,
        required,
    })
}

#[test]
fn fxsave_writes_prefix_without_read_permission_and_preserves_tail() {
    for format in [FULL_FORMAT, LEGACY_FORMAT] {
        for mapped_tail in [false, true] {
            let source = state();
            let mut memory = GuestMemory::new();
            map_at(&mut memory, 0, &[0xa5; 416], WRITE_ONLY);
            if mapped_tail {
                map_at(&mut memory, 416, &[0x5a; 96], P::READ_ONLY);
            }
            source.fxsave_guest(&mut memory, BASE, format).unwrap();
            let expected = legacy_image(format);
            for offset in (0..416).step_by(8) {
                assert_eq!(
                    memory.read_u64_bypass(BASE + offset as u64).unwrap(),
                    u64::from_le_bytes(expected[offset..offset + 8].try_into().unwrap()),
                    "save image offset {offset}"
                );
            }
            if mapped_tail {
                let mut tail = [0; 96];
                memory.read_bytes(BASE + 416, &mut tail).unwrap();
                assert_eq!(tail, [0x5a; 96]);
            }
            assert_eq!(source, state());
        }
    }
}

#[test]
fn fxrstor_reads_legacy_state_without_write_permission_or_tail() {
    for format in [FULL_FORMAT, LEGACY_FORMAT] {
        let mut memory = GuestMemory::new();
        map_at(&mut memory, 0, &legacy_image(format), P::READ_ONLY);
        let mut destination = ExtendedState {
            ymm_high: [u128::MAX; 16],
            ..ExtendedState::default()
        };
        destination.fxrstor_guest(&memory, BASE, format).unwrap();
        let mut expected = state();
        expected.ymm_high = [u128::MAX; 16];
        if format == FULL_FORMAT {
            expected.fcs = 0;
            expected.fds = 0;
        } else {
            expected.fip = 0x5566_7788;
            expected.fdp = 0xddee_ff00;
        }
        assert_eq!(destination, expected);
    }
}

#[test]
fn legacy_guest_memory_errors_have_exact_addresses_and_permissions() {
    let source = state();
    for (permissions, expected) in [
        (None, unmapped(408)),
        (Some(P::READ_ONLY), denied(408, "write")),
    ] {
        let mut memory = GuestMemory::new();
        map_at(&mut memory, 0, &[0xab; 408], P::READ_WRITE);
        if let Some(permissions) = permissions {
            map_at(&mut memory, 408, &[0xcd; 8], permissions);
        }
        assert_eq!(
            source.fxsave_guest(&mut memory, BASE, FULL_FORMAT),
            Err(expected)
        );
        assert_eq!(memory.read_u64(BASE).unwrap(), 0xabab_abab_abab_abab);
    }
    for (permissions, expected) in [
        (None, unmapped(408)),
        (Some(WRITE_ONLY), denied(408, "read")),
    ] {
        let image = legacy_image(FULL_FORMAT);
        let mut memory = GuestMemory::new();
        map_at(&mut memory, 0, &image[..408], P::READ_ONLY);
        if let Some(permissions) = permissions {
            map_at(&mut memory, 408, &image[408..], permissions);
        }
        let mut destination = ExtendedState::default();
        let before = destination.clone();
        assert_eq!(
            destination.fxrstor_guest(&memory, BASE, FULL_FORMAT),
            Err(expected)
        );
        assert_eq!(destination, before);
    }
}

#[test]
fn legacy_image_transfers_across_adjacent_permitted_regions() {
    let mut memory = GuestMemory::new();
    map_at(&mut memory, 0, &[0x11; 200], P::READ_WRITE);
    map_at(&mut memory, 200, &[0x22; 216], P::READ_WRITE);
    let source = state();
    source.fxsave_guest(&mut memory, BASE, FULL_FORMAT).unwrap();
    let mut actual = [0; 416];
    memory.read_bytes(BASE, &mut actual).unwrap();
    assert_eq!(actual, legacy_image(FULL_FORMAT));
    let mut destination = ExtendedState::default();
    destination
        .fxrstor_guest(&memory, BASE, FULL_FORMAT)
        .unwrap();
    let mut expected = source;
    expected.fcs = 0;
    expected.fds = 0;
    expected.ymm_high = [0; 16];
    assert_eq!(destination, expected);
}

#[test]
fn invalid_addresses_and_mxcsr_leave_state_unchanged() {
    let mut memory = GuestMemory::new();
    let mut destination = state();
    let before = destination.clone();
    for address in [BASE + 8, 0x0000_8000_0000_0000] {
        memory.map_region(address, 512, P::READ_WRITE).unwrap();
        assert_eq!(
            before.fxsave_guest(&mut memory, address, FULL_FORMAT),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(
            destination.fxrstor_guest(&memory, address, FULL_FORMAT),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(destination, before);
        assert_eq!(memory.read_u64(address).unwrap(), 0);
    }
    let mut memory = GuestMemory::new();
    let mut invalid = legacy_image(FULL_FORMAT);
    invalid[24..28].copy_from_slice(&0x8000_1f80_u32.to_le_bytes());
    invalid[28..32].fill(0xff); // The saved mask cannot authorize reserved bits.
    map_at(&mut memory, 0, &invalid, P::READ_ONLY);
    assert_eq!(
        destination.fxrstor_guest(&memory, BASE, FULL_FORMAT),
        Err(ExitReason::GeneralProtection)
    );
    assert_eq!(destination, before);
}

#[test]
fn canonical_base_does_not_authorize_a_noncanonical_span() {
    let mut memory = GuestMemory::new();
    let mut destination = state();
    let before = destination.clone();
    let legacy_base = 0x0000_7fff_ffff_ff00;
    let extended_base = 0x0000_7fff_ffff_fe00;
    // The legacy data span crosses the 48-bit canonical boundary. For the
    // extended format, even the mandatory header begins beyond that boundary.
    assert_eq!(
        destination.fxsave_guest(&mut memory, legacy_base, FULL_FORMAT),
        Err(ExitReason::GeneralProtection)
    );
    assert_eq!(
        destination.fxrstor_guest(&memory, legacy_base, FULL_FORMAT),
        Err(ExitReason::GeneralProtection)
    );
    assert_eq!(
        destination.xrstor_guest(&memory, extended_base, FULL_FORMAT, 7, 0),
        Err(ExitReason::GeneralProtection)
    );
    assert_eq!(destination, before);
}

#[test]
fn address_overflow_uses_the_guest_memory_error() {
    let mut memory = GuestMemory::new();
    let mut destination = state();
    let before = destination.clone();
    let address = 0xffff_ffff_ffff_ffc0;
    let overflow = Err(ExitReason::MemoryFault(MemoryError::Overflow));
    assert_eq!(
        destination.fxsave_guest(&mut memory, address, FULL_FORMAT),
        overflow
    );
    assert_eq!(
        destination.fxrstor_guest(&memory, address, FULL_FORMAT),
        overflow
    );
    assert_eq!(
        destination.xrstor_guest(&memory, address, FULL_FORMAT, 7, 0),
        overflow
    );
    assert_eq!(destination, before);
}

#[test]
fn xrstor_requires_and_validates_header_even_when_mask_is_zero() {
    let mut destination = state();
    let original = destination.clone();
    let mut memory = GuestMemory::new();
    assert_eq!(
        destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 0),
        Err(unmapped(512))
    );
    map_at(&mut memory, 512, &[0; 16], P::READ_ONLY);
    map_at(&mut memory, 528, &[0; 8], P::NO_ACCESS);
    assert_eq!(
        destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 0),
        Err(denied(528, "read"))
    );
    assert_eq!(destination, original);

    for (present, compact, reserved) in [(8, 0, 0), (0, 1 << 63, 0), (0, 1, 0), (0, 0, 1)] {
        let mut memory = GuestMemory::new();
        header(&mut memory, present, compact, reserved);
        assert_eq!(
            destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 0),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(destination, original);
    }

    let mut memory = GuestMemory::new();
    header(&mut memory, 7, 0, 0);
    destination
        .xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 0)
        .unwrap();
    assert_eq!(destination, original);
    let mut memory = GuestMemory::new();
    header(&mut memory, 3, 0, 0);
    // XCR0 disables AVX. Requesting its bit alone selects no component and
    // must not access MXCSR or vector payloads.
    destination
        .xrstor_guest(&memory, BASE, FULL_FORMAT, 3, 4)
        .unwrap();
    assert_eq!(destination, original);
    for address in [BASE + 16, 0x0000_8000_0000_0000] {
        assert_eq!(
            destination.xrstor_guest(&memory, address, FULL_FORMAT, 7, 0),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(destination, original);
    }
}

#[test]
fn xrstor_reads_only_selected_present_vector_ranges_and_mxcsr() {
    let initial = state();
    // All components reported present, but only AVX requested.
    let mut memory = GuestMemory::new();
    header(&mut memory, 7, 0, 0);
    map_at(&mut memory, 24, &0x1f80_u32.to_le_bytes(), P::READ_ONLY);
    let mut avx = [0; 256];
    avx[240..256].copy_from_slice(&u128::MAX.to_le_bytes());
    map_at(&mut memory, 576, &avx, P::READ_ONLY);
    let mut destination = initial.clone();
    destination
        .xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 4)
        .unwrap();
    let mut expected = initial.clone();
    expected.mxcsr = Mxcsr(0x1f80);
    expected.ymm_high = [0; 16];
    expected.ymm_high[15] = u128::MAX;
    assert_eq!(destination, expected);

    let mut memory = GuestMemory::new();
    header(&mut memory, 7, 0, 0);
    map_at(&mut memory, 24, &0x5f80_u32.to_le_bytes(), P::READ_ONLY);
    let mut sse = [0; 256];
    sse[..16].copy_from_slice(&u128::MAX.to_le_bytes());
    map_at(&mut memory, 160, &sse, P::READ_ONLY);
    destination = initial.clone();
    destination
        .xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 2)
        .unwrap();
    expected = initial;
    expected.xmm = [0; 16];
    expected.xmm[0] = u128::MAX;
    expected.mxcsr = Mxcsr(0x5f80);
    assert_eq!(destination, expected);
}

#[test]
fn xrstor_reads_x87_without_mxcsr_or_vectors_when_only_x87_selected() {
    let mut memory = GuestMemory::new();
    let image = legacy_image(LEGACY_FORMAT);
    header(&mut memory, 7, 0, 0);
    map_at(&mut memory, 0, &image[..24], P::READ_ONLY);
    map_at(&mut memory, 32, &image[32..160], P::READ_ONLY);
    let mut destination = ExtendedState {
        xmm: [17; 16],
        ymm_high: [42; 16],
        mxcsr: Mxcsr(0x1f80),
        ..ExtendedState::default()
    };
    destination
        .xrstor_guest(&memory, BASE, LEGACY_FORMAT, 7, 1)
        .unwrap();
    let mut expected = state();
    expected.fip = 0x5566_7788;
    expected.fdp = 0xddee_ff00;
    expected.xmm = [17; 16];
    expected.ymm_high = [42; 16];
    expected.mxcsr = Mxcsr(0x1f80);
    assert_eq!(destination, expected);
}

#[test]
fn xrstor_initializes_absent_components_without_reading_their_payloads() {
    let mut memory = GuestMemory::new();
    header(&mut memory, 0, 0, 0);
    map_at(&mut memory, 24, &0x3f81_u32.to_le_bytes(), P::READ_ONLY);
    let mut destination = state();
    destination
        .xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 7)
        .unwrap();
    let expected = ExtendedState {
        mxcsr: Mxcsr(0x3f81),
        ..ExtendedState::default()
    };
    assert_eq!(destination, expected);

    let mut memory = GuestMemory::new();
    header(&mut memory, 0, 0, 0);
    let mut destination = state();
    let before = destination.clone();
    assert_eq!(
        destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 4),
        Err(unmapped(24))
    );
    assert_eq!(destination, before);
    map_at(
        &mut memory,
        24,
        &0x8000_1f80_u32.to_le_bytes(),
        P::READ_ONLY,
    );
    assert_eq!(
        destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 4),
        Err(ExitReason::GeneralProtection)
    );
    assert_eq!(destination, before);
}

#[test]
fn xrstor_late_avx_read_error_leaves_every_component_unchanged() {
    let mut memory = GuestMemory::new();
    header(&mut memory, 7, 0, 0);
    map_at(&mut memory, 0, &legacy_image(FULL_FORMAT), P::READ_ONLY);
    map_at(&mut memory, 576, &[0x55; 248], P::READ_ONLY);
    map_at(&mut memory, 824, &[0x55; 8], WRITE_ONLY);
    let mut destination = ExtendedState::default();
    let original = destination.clone();
    assert_eq!(
        destination.xrstor_guest(&memory, BASE, FULL_FORMAT, 7, 7),
        Err(denied(824, "read"))
    );
    assert_eq!(destination, original);

    let memory = GuestMemory::new();
    for invalid_xcr0 in [0, 2, 5, 8] {
        assert_eq!(
            destination.xrstor_guest(&memory, BASE, FULL_FORMAT, invalid_xcr0, 0),
            Err(ExitReason::GeneralProtection)
        );
        assert_eq!(destination, original);
    }
}
