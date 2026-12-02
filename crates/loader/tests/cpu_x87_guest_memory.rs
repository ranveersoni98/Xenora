// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-memory x87 known answers from the public Intel SDM Vol. 1,
//! Tables 4-3 and 4-7, and Vol. 2, FLD, FILD, FST/FSTP, FLDCW,
//! FSTCW/FNSTCW, FSTSW/FNSTSW and WAIT/FWAIT.
//! https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! Fault atomicity and suppressed-store address checks exercise the synthetic
//! guest memory boundary. No x86 or Xbox hardware comparison was performed.

use xenora_loader::cpu::ExitReason;
use xenora_loader::cpu::x87_stack::{
    X87GuestError as Error, X87GuestOutcome as Outcome, X87MemoryLoad as Load,
};
use xenora_loader::cpu::xstate::ExtendedState;
use xenora_loader::{GuestMemory, MemoryError, MemoryPermissions as P};

const BASE: u64 = 0x40000;
const BOUNDARY: u64 = BASE + 0x1000;
const IE: u16 = 0x0001;
const DE: u16 = 0x0002;
const SF: u16 = 0x0040;
const ES: u16 = 0x0080;
const C1: u16 = 0x0200;
const BUSY: u16 = 0x8000;
const TOP: u16 = 0x3800;

fn pages(below: P, above: Option<P>) -> GuestMemory {
    let mut mem = GuestMemory::new();
    mem.map_region_with_data(BASE, 0x1000, below, &[0xa5; 0x1000])
        .unwrap();
    if let Some(above) = above {
        mem.map_region_with_data(BOUNDARY, 0x1000, above, &[0x5a; 0x1000])
            .unwrap();
    }
    mem
}

fn access_error(address: u64, required: &'static str) -> Error {
    Error::Access(ExitReason::MemoryFault(MemoryError::PermissionViolation {
        address,
        required,
    }))
}

fn unmapped(address: u64) -> Error {
    Error::Access(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
        address,
    )))
}

fn bytes<const N: usize>(mem: &GuestMemory, address: u64) -> [u8; N] {
    let mut value = [0; N];
    mem.read_bytes(address, &mut value).unwrap();
    value
}

#[test]
fn memory_loads_are_exact_and_signed_at_every_width() {
    // Operand bytes and m80fp results are literal encodings. FILD converts
    // exactly even under the 24-bit arithmetic precision setting.
    let cases: &[(Load, &[u8], [u8; 10], u16)] = &[
        (
            Load::Float32,
            &[0, 0, 0x20, 0xc0],
            [0, 0, 0, 0, 0, 0, 0, 0xa0, 0, 0xc0],
            0x3fff,
        ),
        (
            Load::Float64,
            &[1, 0, 0, 0, 0, 0, 0xf0, 0x3f],
            [0, 8, 0, 0, 0, 0, 0, 0x80, 0xff, 0x3f],
            0x3fff,
        ),
        (
            Load::Int16,
            &[0, 0x80],
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0x0e, 0xc0],
            0x3fff,
        ),
        (
            Load::Int32,
            &[0xff, 0xff, 0xff, 0x7f],
            [0, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff, 0x1d, 0x40],
            0x3fff,
        ),
        (
            Load::Int32,
            &[0, 0, 0, 0x80],
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0x1e, 0xc0],
            0x3fff,
        ),
        (
            Load::Int64,
            &[1, 0, 0, 0, 0, 0, 0x20, 0],
            [0, 4, 0, 0, 0, 0, 0, 0x80, 0x34, 0x40],
            0x3fff,
        ),
        (
            Load::Int64,
            &[0, 0, 0, 0, 0, 0, 0, 0x80],
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0x3e, 0xc0],
            0x3fff,
        ),
        (Load::Int16, &[0, 0], [0; 10], 0x7fff),
        (
            Load::Float64,
            &[0, 0, 0, 0, 0, 0, 0xf0, 0x7f],
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x7f],
            0xbfff,
        ),
    ];
    let mut mem = pages(P::READ_WRITE, Some(P::READ_WRITE));
    for &(format, source, payload, tag) in cases {
        let mut state = ExtendedState::default();
        state.x87.control &= !0x0300;
        // Every source crosses a page boundary by one byte; the address is
        // deliberately misaligned for every width.
        let address = BOUNDARY - 1;
        mem.write_bytes(address, source).unwrap();
        assert_eq!(
            state.x87_load_guest(&mem, address, format),
            Ok(Outcome::Completed)
        );
        assert_eq!(state.x87.status, TOP);
        assert_eq!(state.x87.tag, tag);
        assert_eq!(state.st_payload(0), Some(payload));
        let destination = BOUNDARY - 5;
        assert_eq!(
            state.fstp80_guest(&mut mem, destination),
            Ok(Outcome::Completed)
        );
        assert_eq!(bytes::<10>(&mem, destination), payload);
        assert_eq!(state.x87.status, 0);
        assert_eq!(state.x87.tag, 0xffff);
    }
}

#[test]
fn loads_do_not_require_bytes_beyond_the_encoded_operand() {
    for (format, width) in [
        (Load::Float32, 4),
        (Load::Float64, 8),
        (Load::Int16, 2),
        (Load::Int32, 4),
        (Load::Int64, 8),
    ] {
        let mut mem = GuestMemory::new();
        mem.map_region_with_data(BASE + 1, width, P::READ_ONLY, &[0; 8][..width])
            .unwrap();
        let mut state = ExtendedState::default();
        assert_eq!(
            state.x87_load_guest(&mem, BASE + 1, format),
            Ok(Outcome::Completed)
        );
        assert_eq!(state.st_payload(0), Some([0; 10]));
        assert_eq!(state.x87.status, TOP);
        assert_eq!(state.x87.tag, 0x7fff);
    }
}

#[test]
fn denormal_and_signaling_nan_obey_masks_and_defer_delivery() {
    let cases: &[(Load, &[u8], u16, [u8; 10])] = &[
        (
            Load::Float32,
            &[1, 0, 0, 0],
            DE,
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0x6a, 0x3f],
        ),
        (
            Load::Float64,
            &[1, 0, 0, 0, 0, 0, 0, 0],
            DE,
            [0, 0, 0, 0, 0, 0, 0, 0x80, 0xcd, 0x3b],
        ),
        (
            Load::Float32,
            &[1, 0, 0x80, 0x7f],
            IE,
            [0, 0, 0, 0, 0, 1, 0, 0xc0, 0xff, 0x7f],
        ),
        (
            Load::Float64,
            &[1, 0, 0, 0, 0, 0, 0xf0, 0xff],
            IE,
            [0, 8, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff],
        ),
    ];
    let mut mem = pages(P::READ_WRITE, Some(P::READ_WRITE));
    for &(format, source, flag, payload) in cases {
        let address = BOUNDARY - 1;
        mem.write_bytes(address, source).unwrap();
        let mut masked = ExtendedState::default();
        assert_eq!(
            masked.x87_load_guest(&mem, address, format),
            Ok(Outcome::Completed)
        );
        assert_eq!(masked.st_payload(0), Some(payload));
        assert_eq!(masked.x87.status, TOP | flag);
        assert_eq!(masked.x87.tag, if flag == IE { 0xbfff } else { 0x3fff });
        assert_eq!(masked.fwait_guest(), Ok(()));

        let mut unmasked = ExtendedState::default();
        unmasked.x87.control &= !flag;
        assert_eq!(
            unmasked.x87_load_guest(&mem, address, format),
            Ok(Outcome::DeferredException(flag))
        );
        // FLD denormal completes the push (SDM Vol. 2, FLD); the
        // unmasked signaling NaN invalid operation suppresses it.
        if flag == DE {
            assert_eq!(unmasked.st_payload(0), Some(payload));
            assert_eq!(unmasked.x87.tag, 0x3fff);
            assert_eq!(unmasked.x87.status, TOP | DE | ES | BUSY);
        } else {
            assert_eq!(unmasked.st_payload(0), None);
            assert_eq!(unmasked.x87.tag, 0xffff);
            assert_eq!(unmasked.x87.status, IE | ES | BUSY);
        }
        assert_eq!(unmasked.fwait_guest(), Err(Error::PendingException));
    }
}

#[test]
fn control_and_status_transfers_are_little_endian_with_pending_exceptions() {
    let mut mem = pages(P::READ_WRITE, Some(P::READ_WRITE));
    let mut state = ExtendedState::default();
    let address = BOUNDARY - 1;
    // DM=0, otherwise default control word.
    mem.write_bytes(address, &[0x7d, 0x03]).unwrap();
    assert_eq!(state.fldcw_guest(&mem, address), Ok(()));
    assert_eq!(state.x87.control, 0x037d);
    mem.write_bytes(BASE, &[1, 0, 0, 0]).unwrap();
    assert_eq!(
        state.x87_load_guest(&mem, BASE, Load::Float32),
        Ok(Outcome::DeferredException(DE))
    );
    let pending = state.clone();
    assert_eq!(
        state.fldcw_guest(&mem, BASE - 1),
        Err(Error::PendingException)
    );
    assert_eq!(
        state.x87_load_guest(&mem, BASE - 1, Load::Int64),
        Err(Error::PendingException)
    );
    assert_eq!(
        state.fstp80_guest(&mut mem, BASE - 1),
        Err(Error::PendingException)
    );
    assert_eq!(state.fwait_guest(), Err(Error::PendingException));
    assert_eq!(state, pending);

    assert_eq!(state.fnstcw_guest(&mut mem, address), Ok(()));
    assert_eq!(bytes::<2>(&mem, address), [0x7d, 0x03]);
    assert_eq!(state.fnstsw_guest(&mut mem, address), Ok(()));
    assert_eq!(bytes::<2>(&mem, address), [0x82, 0xb8]);
    assert_eq!(
        state.fnstcw_guest(&mut mem, BASE - 1),
        Err(unmapped(BASE - 1))
    );
    assert_eq!(
        state.fnstsw_guest(&mut mem, BASE - 1),
        Err(unmapped(BASE - 1))
    );
    assert_eq!(state, pending);
    state.fnclex();
    assert_eq!(state.fwait_guest(), Ok(()));
    assert_eq!(state.fnstsw_guest(&mut mem, address), Ok(()));
    assert_eq!(bytes::<2>(&mem, address), [0, 0x38]);
}

#[test]
fn fldcw_unmasking_a_sticky_flag_makes_the_next_waiting_instruction_fault() {
    let mut mem = pages(P::READ_WRITE, None);
    let mut state = ExtendedState::default();
    mem.write_bytes(BASE, &[1, 0, 0, 0]).unwrap();
    mem.write_bytes(BASE + 5, &[0x7d, 0x03]).unwrap();
    assert_eq!(
        state.x87_load_guest(&mem, BASE, Load::Float32),
        Ok(Outcome::Completed)
    );
    assert_eq!(state.fwait_guest(), Ok(()));
    assert_eq!(state.fldcw_guest(&mem, BASE + 5), Ok(()));
    assert_eq!(state.x87.control, 0x037d);
    // ES and B reflect the newly unmasked sticky DE before a waiting
    // instruction actually delivers the exception (Intel SDM Vol. 1, 8.1.3.3).
    assert_eq!(state.x87.status, TOP | DE | ES | BUSY);
    assert_eq!(state.fnstsw_guest(&mut mem, BASE + 9), Ok(()));
    assert_eq!(bytes::<2>(&mem, BASE + 9), [0x82, 0xb8]);
    assert_eq!(state.fwait_guest(), Err(Error::PendingException));
    assert_eq!(state.fnstcw_guest(&mut mem, BASE + 7), Ok(()));
    assert_eq!(bytes::<2>(&mem, BASE + 7), [0x7d, 0x03]);
    assert_eq!(
        state.fldcw_guest(&mem, BASE + 5),
        Err(Error::PendingException)
    );
}

#[test]
fn load_and_control_word_faults_preserve_all_state_and_report_first_bad_byte() {
    for above in [None, Some(P::NO_ACCESS)] {
        let mem = pages(P::READ_ONLY, above);
        let mut state = ExtendedState::default();
        state.fild(3).unwrap();
        state.x87.status |= C1;
        let before = state.clone();
        let expected = if above.is_some() {
            access_error(BOUNDARY, "read")
        } else {
            unmapped(BOUNDARY)
        };
        for format in [
            Load::Float32,
            Load::Float64,
            Load::Int16,
            Load::Int32,
            Load::Int64,
        ] {
            assert_eq!(
                state.x87_load_guest(&mem, BOUNDARY - 1, format),
                Err(expected)
            );
            assert_eq!(state, before);
        }
        assert_eq!(state.fldcw_guest(&mem, BOUNDARY - 1), Err(expected));
        assert_eq!(state, before);
    }
}

#[test]
fn stores_are_all_or_nothing_and_faults_never_pop() {
    for above in [None, Some(P::READ_ONLY)] {
        let mut mem = pages(P::READ_WRITE, above);
        let address = BOUNDARY - 5;
        let mut state = ExtendedState::default();
        state.fild(-7).unwrap();
        state.x87.status |= C1;
        let before = state.clone();
        let expected = if above.is_some() {
            access_error(BOUNDARY, "write")
        } else {
            unmapped(BOUNDARY)
        };
        assert_eq!(state.fstp80_guest(&mut mem, address), Err(expected));
        assert_eq!(state, before);
        assert_eq!(bytes::<5>(&mem, address), [0xa5; 5]);
        assert_eq!(state.fnstcw_guest(&mut mem, BOUNDARY - 1), Err(expected));
        assert_eq!(state.fnstsw_guest(&mut mem, BOUNDARY - 1), Err(expected));
        assert_eq!(state, before);
        assert_eq!(bytes::<5>(&mem, address), [0xa5; 5]);
        if above.is_some() {
            assert_eq!(bytes::<5>(&mem, BOUNDARY), [0x5a; 5]);
        }

        // Masked stack underflow would set IE/SF and pop only after
        // writing the indefinite value. The failing store commits neither.
        let mut empty = ExtendedState::default();
        let before = empty.clone();
        assert!(empty.fstp80_guest(&mut mem, address).is_err());
        assert_eq!(empty, before);
        assert_eq!(bytes::<5>(&mem, address), [0xa5; 5]);
    }
}

#[test]
fn no_wait_words_and_extended_store_do_not_read_the_destination() {
    let mut mem = GuestMemory::new();
    let write_only = P {
        read: false,
        write: true,
        execute: false,
    };
    mem.map_region_with_data(BASE, 16, write_only, &[0xa5; 16])
        .unwrap();
    let mut state = ExtendedState::default();
    state.fild(-2).unwrap();
    state.fnstcw_guest(&mut mem, BASE + 1).unwrap();
    state.fnstsw_guest(&mut mem, BASE + 3).unwrap();
    assert_eq!(
        state.fstp80_guest(&mut mem, BASE + 5),
        Ok(Outcome::Completed)
    );
    let mut image = [0; 16];
    image[..8].copy_from_slice(&mem.read_u64_bypass(BASE).unwrap().to_le_bytes());
    image[8..].copy_from_slice(&mem.read_u64_bypass(BASE + 8).unwrap().to_le_bytes());
    assert_eq!(
        image,
        [
            0xa5, 0x7f, 0x03, 0, 0x38, 0, 0, 0, 0, 0, 0, 0, 0x80, 0, 0xc0, 0xa5
        ]
    );
    assert_eq!(state.x87.status, 0);
    assert_eq!(state.x87.tag, 0xffff);
}

#[test]
fn raw_extended_store_does_not_quiet_a_signaling_nan() {
    let mut mem = GuestMemory::new();
    mem.map_region(BASE, 10, P::READ_WRITE).unwrap();
    let raw = [1, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x7f];
    let mut state = ExtendedState::default();
    state.x87.tag = 0xfffe;
    state.x87.control &= !IE;
    state.st[0] = raw;
    assert_eq!(state.fstp80_guest(&mut mem, BASE), Ok(Outcome::Completed));
    assert_eq!(bytes::<10>(&mem, BASE), raw);
    assert_eq!(state.x87.status, 0x0800);
    assert_eq!(state.x87.tag, 0xffff);
}

#[test]
fn stack_overflow_and_underflow_have_deferred_or_masked_effects() {
    let mut mem = pages(P::READ_WRITE, Some(P::READ_WRITE));
    let address = BASE + 1;
    mem.write_bytes(address, &[1, 0]).unwrap();
    let mut full = ExtendedState::default();
    for _ in 0..8 {
        assert_eq!(
            full.x87_load_guest(&mem, address, Load::Int16),
            Ok(Outcome::Completed)
        );
    }
    assert_eq!(full.x87.status, 0);
    assert_eq!(full.x87.tag, 0);
    let indefinite = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];
    let mut masked = full.clone();
    assert_eq!(
        masked.x87_load_guest(&mem, address, Load::Int16),
        Ok(Outcome::Completed)
    );
    assert_eq!(masked.x87.status, TOP | C1 | IE | SF);
    assert_eq!(masked.x87.tag, 0x8000);
    assert_eq!(masked.st_payload(0), Some(indefinite));
    full.x87.control &= !IE;
    let old_stack = full.st;
    assert_eq!(
        full.x87_load_guest(&mem, address, Load::Int16),
        Ok(Outcome::DeferredException(IE))
    );
    assert_eq!(full.x87.status, C1 | IE | SF | ES | BUSY);
    assert_eq!(full.x87.tag, 0);
    assert_eq!(full.st, old_stack);

    let mut empty = ExtendedState::default();
    let destination = BOUNDARY - 3;
    assert_eq!(
        empty.fstp80_guest(&mut mem, destination),
        Ok(Outcome::Completed)
    );
    assert_eq!(bytes::<10>(&mem, destination), indefinite);
    assert_eq!(empty.x87.status, 0x0800 | IE | SF);
    assert_eq!(empty.x87.tag, 0xffff);
    let mut empty = ExtendedState::default();
    empty.x87.control &= !IE;
    mem.write_bytes(destination, &[0x33; 10]).unwrap();
    assert_eq!(
        empty.fstp80_guest(&mut mem, destination),
        Ok(Outcome::DeferredException(IE))
    );
    assert_eq!(empty.x87.status, IE | SF | ES | BUSY);
    assert_eq!(empty.x87.tag, 0xffff);
    assert_eq!(bytes::<10>(&mem, destination), [0x33; 10]);

    // The synthetic boundary intentionally skips address validation and
    // mapping checks when the unmasked invalid operation suppresses the store.
    let mut empty = ExtendedState::default();
    empty.x87.control &= !IE;
    assert_eq!(
        empty.fstp80_guest(&mut mem, BASE - 1),
        Ok(Outcome::DeferredException(IE))
    );
    let mut empty = ExtendedState::default();
    empty.x87.control &= !IE;
    assert_eq!(
        empty.fstp80_guest(&mut mem, 0x0000_8000_0000_0000),
        Ok(Outcome::DeferredException(IE))
    );
}

#[test]
fn full_stack_fault_precedes_loaded_denormal_or_signaling_nan() {
    let mut mem = pages(P::READ_WRITE, None);
    let mut full = ExtendedState::default();
    for _ in 0..8 {
        full.fild(1).unwrap();
    }
    let indefinite = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];
    for bits in [1_u32, 0x7f80_0001] {
        mem.write_bytes(BASE, &bits.to_le_bytes()).unwrap();
        let mut masked = full.clone();
        masked.x87.control &= !DE;
        assert_eq!(
            masked.x87_load_guest(&mem, BASE, Load::Float32),
            Ok(Outcome::Completed)
        );
        assert_eq!(masked.x87.status, TOP | C1 | IE | SF);
        assert_eq!(masked.st_payload(0), Some(indefinite));
        let mut unmasked = full.clone();
        unmasked.x87.control &= !(IE | DE);
        assert_eq!(
            unmasked.x87_load_guest(&mem, BASE, Load::Float32),
            Ok(Outcome::DeferredException(IE))
        );
        assert_eq!(unmasked.x87.status, C1 | IE | SF | ES | BUSY);
        assert_eq!(unmasked.st, full.st);
        assert_eq!(unmasked.x87.tag, full.x87.tag);
    }
}

#[test]
fn canonicality_covers_full_operands_before_guest_memory_access() {
    let mut mem = GuestMemory::new();
    let mut state = ExtendedState::default();
    state.fild(1).unwrap();
    let before = state.clone();
    for (address, reason) in [
        (0x0000_8000_0000_0000, ExitReason::GeneralProtection),
        (0x0000_7fff_ffff_ffff, ExitReason::GeneralProtection),
        // A canonical start whose byte range overflows is reported by
        // the shared guest-memory boundary as address arithmetic overflow.
        (u64::MAX, ExitReason::MemoryFault(MemoryError::Overflow)),
    ] {
        let fault = Error::Access(reason);
        assert_eq!(state.x87_load_guest(&mem, address, Load::Int64), Err(fault));
        assert_eq!(state.fstp80_guest(&mut mem, address), Err(fault));
        assert_eq!(state.fldcw_guest(&mem, address), Err(fault));
        assert_eq!(state.fnstcw_guest(&mut mem, address), Err(fault));
        assert_eq!(state.fnstsw_guest(&mut mem, address), Err(fault));
        assert_eq!(state, before);
    }
}
