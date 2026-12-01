// SPDX-License-Identifier: GPL-3.0-or-later

//! Original metadata tests for the isolated virtual reservation candidate.
//! Expectations follow the public Win32 VirtualAlloc, VirtualFree,
//! VirtualProtect, VirtualQuery and guard-page contracts. No guest byte
//! backing is provided by this candidate.

#[path = "../src/virtual_reservations.rs"]
mod virtual_reservations;

use virtual_reservations::{
    AddressRequirements, Error, Limits, Protection, Query, Reservations, State,
};

const START: u64 = 0x3_0000_0000;
const END: u64 = START + (1 << 36);
const PAGE: u64 = 4096;
const READ: Protection = Protection::ReadOnly;
const WRITE: Protection = Protection::ReadWrite;

fn model(commitment_pages: u64) -> Reservations {
    Reservations::new(
        START,
        END,
        Limits {
            committed_bytes: commitment_pages * PAGE,
            reservations: 64,
        },
    )
    .unwrap()
}

fn check(
    model: &Reservations,
    address: u64,
    size: u64,
    allocation: Option<(u64, Protection)>,
    state: State,
    protection: Option<Protection>,
) {
    assert_eq!(
        model.query(address).unwrap(),
        Query {
            base: address & !(PAGE - 1),
            size,
            allocation_base: allocation.map(|(base, _)| base),
            allocation_protection: allocation.map(|(_, protection)| protection),
            state,
            protection,
        }
    );
}

#[test]
fn multi_gib_reservation_has_no_commitment_and_reuses_a_gap() {
    let mut memory = model(4);
    let size = 1 << 34;
    let base = memory.reserve(0, size, WRITE).unwrap();
    assert_eq!(base, START);
    assert_eq!(
        (memory.committed_bytes(), memory.committed_run_count()),
        (0, 0)
    );
    assert_eq!(memory.reservation_count(), 1);
    check(
        &memory,
        base + 3 * PAGE + 21,
        size - 3 * PAGE,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    let next = memory.reserve(0, PAGE, WRITE).unwrap();
    assert_eq!(next, START + size);
    assert_eq!(
        memory.reserve(base + 0x10000, PAGE, READ),
        Err(Error::AddressUnavailable)
    );
    assert_eq!(memory.release(base + PAGE, 0), Err(Error::NotReserved));
    assert_eq!(memory.release(base, PAGE), Err(Error::InvalidRange));
    memory.release(base, 0).unwrap();
    check(
        &memory,
        base + 2 * PAGE,
        size - 2 * PAGE,
        None,
        State::Free,
        None,
    );
    assert_eq!(memory.reserve(0, PAGE, READ).unwrap(), START);
    check(
        &memory,
        next,
        PAGE,
        Some((next, WRITE)),
        State::Reserved,
        None,
    );
}

#[test]
fn explicit_reservation_and_commit_round_the_touched_byte_ranges() {
    let mut memory = model(32);
    let base = START + 0x10000;
    let requested = base + 0x2fff;
    assert_eq!(memory.reserve(requested, 2, WRITE).unwrap(), base);
    check(
        &memory,
        base,
        0x4000,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    assert_eq!(memory.commit(requested, 2, READ).unwrap(), base + 0x2000);
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    check(
        &memory,
        base,
        0x2000,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    check(
        &memory,
        requested,
        0x2000,
        Some((base, WRITE)),
        State::Committed,
        Some(READ),
    );
    check(
        &memory,
        base + 0x3001,
        PAGE,
        Some((base, WRITE)),
        State::Committed,
        Some(READ),
    );
    check(
        &memory,
        base + 0x4000,
        END - base - 0x4000,
        None,
        State::Free,
        None,
    );
    assert_eq!(
        memory.commit(base + 0x3fff, 2, WRITE),
        Err(Error::NotReserved)
    );
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
}

#[test]
fn first_fit_skips_short_gaps_and_handles_the_address_ceiling() {
    let mut memory = model(4);
    let first = memory.reserve(0, PAGE, WRITE).unwrap();
    let second = memory.reserve(0, 2 * PAGE, WRITE).unwrap();
    assert_eq!(second, START + 0x10000);
    assert_eq!(memory.reserve(0, PAGE, WRITE).unwrap(), START + 0x20000);
    memory.release(first, 0).unwrap();
    assert_eq!(
        memory.reserve(0, 0x10000 + PAGE, READ).unwrap(),
        START + 0x30000
    );
    assert_eq!(memory.reserve(0, 0x10000, READ).unwrap(), START);

    let highest_page_boundary = u64::MAX & !(PAGE - 1);
    let highest_granularity = highest_page_boundary & !0xffff;
    let mut top = Reservations::new(
        highest_granularity,
        highest_page_boundary,
        Limits {
            committed_bytes: 2 * PAGE,
            reservations: 2,
        },
    )
    .unwrap();
    assert_eq!(
        top.reserve(highest_page_boundary - 1, 1, READ).unwrap(),
        highest_granularity
    );
    assert_eq!(
        top.commit(highest_page_boundary - 1, 1, READ).unwrap(),
        highest_page_boundary - PAGE
    );
    assert_eq!(
        top.commit(highest_page_boundary - 1, 2, READ),
        Err(Error::InvalidRange)
    );
    assert_eq!(top.query(highest_page_boundary), Err(Error::InvalidRange));
    check(
        &top,
        highest_page_boundary - 1,
        PAGE,
        Some((highest_granularity, READ)),
        State::Committed,
        Some(READ),
    );
    assert_eq!(top.reserve(0, PAGE, READ), Err(Error::AddressUnavailable));
}

#[test]
fn virtualalloc2_candidate_selects_aligned_addresses_within_inclusive_bounds() {
    let mut memory = model(8);
    let occupied = START + 0x40000;
    assert_eq!(memory.reserve(occupied, PAGE, WRITE).unwrap(), occupied);
    let requirements = AddressRequirements {
        lowest: START + 0x10000,
        highest: START + 0xbffff,
        alignment: 0x40000,
    };
    let base = memory
        .reserve_with_requirements(0, 2 * PAGE, READ, requirements, true)
        .unwrap();
    assert_eq!(base, START + 0x80000);
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    assert_eq!(
        memory.reserve_with_requirements(0, PAGE, WRITE, requirements, false),
        Err(Error::AddressUnavailable)
    );
    memory.release(occupied, 0).unwrap();
    assert_eq!(
        memory
            .reserve_with_requirements(0, 0x40000, WRITE, requirements, false)
            .unwrap(),
        occupied
    );
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
}

#[test]
fn virtualalloc2_candidate_respects_the_last_page_and_rollback() {
    let mut memory = model(2);
    let requirements = AddressRequirements {
        lowest: START + 0x20000,
        highest: START + 0x2ffff,
        alignment: 0x10000,
    };
    assert_eq!(
        memory.reserve_with_requirements(0, 0x10000 + PAGE, WRITE, requirements, false),
        Err(Error::AddressUnavailable)
    );
    assert_eq!(
        memory.reserve_with_requirements(0, 3 * PAGE, WRITE, requirements, true),
        Err(Error::CommitmentLimit)
    );
    assert_eq!(memory.reservation_count(), 0);
    assert_eq!(
        memory
            .reserve_with_requirements(0, 0x10000, READ, requirements, false)
            .unwrap(),
        START + 0x20000
    );
    let mut high = Reservations::new(
        0x8000_0000_0001_0000,
        0x8000_0000_0002_0000,
        Limits {
            committed_bytes: PAGE,
            reservations: 1,
        },
    )
    .unwrap();
    assert_eq!(
        high.reserve_with_requirements(
            0,
            PAGE,
            WRITE,
            AddressRequirements {
                alignment: 1 << 63,
                ..AddressRequirements::default()
            },
            false
        ),
        Err(Error::AddressUnavailable)
    );
    assert_eq!(high.reservation_count(), 0);
}

#[test]
fn virtualalloc2_candidate_rejects_invalid_requirements_without_mutation() {
    let mut memory = model(2);
    let defaults = AddressRequirements::default();
    for requirements in [
        AddressRequirements {
            lowest: START + 1,
            ..defaults
        },
        AddressRequirements {
            highest: START + 0x10000,
            ..defaults
        },
        AddressRequirements {
            alignment: PAGE,
            ..defaults
        },
        AddressRequirements {
            alignment: 0x30000,
            ..defaults
        },
        AddressRequirements {
            highest: u64::MAX,
            ..defaults
        },
    ] {
        assert_eq!(
            memory.reserve_with_requirements(0, PAGE, WRITE, requirements, false),
            Err(Error::InvalidRange)
        );
    }
    assert_eq!(
        memory.reserve_with_requirements(START + PAGE, PAGE, WRITE, defaults, false),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        memory.reserve_with_requirements(
            START,
            PAGE,
            WRITE,
            AddressRequirements {
                alignment: 0x10000,
                ..defaults
            },
            false
        ),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        memory.reserve_with_requirements(START, PAGE + 1, WRITE, defaults, false),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        memory.reserve_with_requirements(
            0,
            PAGE,
            WRITE,
            AddressRequirements {
                lowest: START + 0x20000,
                highest: START + 0x1ffff,
                ..defaults
            },
            false
        ),
        Err(Error::AddressUnavailable)
    );
    assert_eq!(memory.reservation_count(), 0);
    assert_eq!(memory.committed_bytes(), 0);
    assert_eq!(
        memory
            .reserve_with_requirements(START, 2 * PAGE, WRITE, defaults, true)
            .unwrap(),
        START
    );
}

#[test]
fn combined_unaligned_request_commits_the_rounded_candidate_range() {
    // Candidate policy awaiting native Windows comparison for the prefix.
    let mut memory = model(4);
    let address = START + 0x2fff;
    assert_eq!(memory.reserve_and_commit(address, 2, WRITE).unwrap(), START);
    assert_eq!(memory.committed_bytes(), 4 * PAGE);
    check(
        &memory,
        START,
        4 * PAGE,
        Some((START, WRITE)),
        State::Committed,
        Some(WRITE),
    );
}

#[test]
fn overlapping_commit_fills_holes_and_retains_existing_protection() {
    let mut memory = model(10);
    let base = memory.reserve(0, 8 * PAGE, WRITE).unwrap();
    memory.commit(base + PAGE, 2 * PAGE, READ).unwrap();
    memory.commit(base + 5 * PAGE, PAGE, READ).unwrap();
    memory.commit(base, 7 * PAGE, WRITE).unwrap();
    assert_eq!(memory.committed_bytes(), 7 * PAGE);
    assert_eq!(memory.committed_run_count(), 5);
    for (page, pages, protection) in [
        (0, 1, WRITE),
        (1, 2, READ),
        (2, 1, READ),
        (3, 2, WRITE),
        (4, 1, WRITE),
        (5, 1, READ),
        (6, 1, WRITE),
    ] {
        check(
            &memory,
            base + page * PAGE,
            pages * PAGE,
            Some((base, WRITE)),
            State::Committed,
            Some(protection),
        );
    }
    memory
        .commit(base + PAGE, PAGE, Protection::NoAccess)
        .unwrap();
    assert_eq!(memory.committed_bytes(), 7 * PAGE);
    check(
        &memory,
        base + PAGE,
        2 * PAGE,
        Some((base, WRITE)),
        State::Committed,
        Some(READ),
    );
    memory.protect(base + PAGE, 6 * PAGE, WRITE).unwrap();
    assert_eq!(memory.committed_run_count(), 1);
    check(
        &memory,
        base,
        7 * PAGE,
        Some((base, WRITE)),
        State::Committed,
        Some(WRITE),
    );
}

#[test]
fn decommit_splits_runs_and_recovers_commitment_without_releasing_identity() {
    let mut memory = model(4);
    let base = memory.reserve(0, 16 * PAGE, WRITE).unwrap();
    memory.commit(base, 3 * PAGE, WRITE).unwrap();
    memory.commit(base + 15 * PAGE, PAGE, READ).unwrap();
    assert_eq!(
        memory.commit(base + 4 * PAGE, PAGE, READ),
        Err(Error::CommitmentLimit)
    );
    check(
        &memory,
        base + 4 * PAGE,
        11 * PAGE,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    memory.decommit(base + PAGE + 12, PAGE).unwrap();
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    check(
        &memory,
        base,
        PAGE,
        Some((base, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    check(
        &memory,
        base + PAGE,
        14 * PAGE,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    memory.commit(base + 4 * PAGE, 2 * PAGE, READ).unwrap();
    assert_eq!(memory.committed_bytes(), 4 * PAGE);
    memory.decommit(base + 2 * PAGE, 8 * PAGE).unwrap();
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    assert_eq!(memory.decommit(base + PAGE, 0), Err(Error::NotReserved));
    memory.decommit(base, 0).unwrap();
    assert_eq!(memory.committed_bytes(), 0);
    check(
        &memory,
        base,
        16 * PAGE,
        Some((base, WRITE)),
        State::Reserved,
        None,
    );
    memory.release(base, 0).unwrap();
    assert_eq!(memory.reservation_count(), 0);
}

#[test]
fn protection_and_guard_metadata_are_page_local_and_atomic() {
    let mut memory = model(20);
    let first = memory.reserve_and_commit(0, 16 * PAGE, WRITE).unwrap();
    let second = memory.reserve_and_commit(0, 2 * PAGE, WRITE).unwrap();
    assert_eq!(second, first + 16 * PAGE);
    assert_eq!(memory.protect(second - 1, 2, READ), Err(Error::NotReserved));
    check(
        &memory,
        first + 15 * PAGE,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    check(
        &memory,
        second,
        2 * PAGE,
        Some((second, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    memory.decommit(first + 4 * PAGE, PAGE).unwrap();
    assert_eq!(
        memory.protect(first + 3 * PAGE, 2 * PAGE, READ),
        Err(Error::NotCommitted)
    );
    check(
        &memory,
        first + 3 * PAGE,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    assert_eq!(
        memory.protect(first + 1, 3 * PAGE - 1, Protection::GuardReadWrite),
        Ok(WRITE)
    );
    assert_eq!(memory.consume_guard(first + PAGE + 7), Ok(true));
    assert_eq!(memory.consume_guard(first + PAGE + 7), Ok(false));
    check(
        &memory,
        first,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(Protection::GuardReadWrite),
    );
    check(
        &memory,
        first + PAGE,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    check(
        &memory,
        first + 2 * PAGE,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(Protection::GuardReadWrite),
    );
    assert_eq!(
        memory.protect(first + 2 * PAGE, PAGE, Protection::GuardReadOnly),
        Ok(Protection::GuardReadWrite)
    );
    assert_eq!(memory.consume_guard(first + 2 * PAGE), Ok(true));
    check(
        &memory,
        first + 2 * PAGE,
        PAGE,
        Some((first, WRITE)),
        State::Committed,
        Some(READ),
    );
    assert_eq!(
        memory.consume_guard(first + 4 * PAGE),
        Err(Error::NotCommitted)
    );
}

#[test]
fn guard_and_decommit_splits_remain_possible_at_full_commitment() {
    let mut memory = model(3);
    let base = memory
        .reserve_and_commit(0, 3 * PAGE, Protection::GuardReadWrite)
        .unwrap();
    assert_eq!(memory.consume_guard(base + PAGE), Ok(true));
    assert_eq!(memory.committed_run_count(), 3);
    memory.decommit(base + PAGE, PAGE).unwrap();
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    assert_eq!(memory.committed_run_count(), 2);
    memory
        .commit(base + PAGE, PAGE, Protection::GuardReadWrite)
        .unwrap();
    assert_eq!(memory.committed_run_count(), 1);
    memory.decommit(base, 0).unwrap();
    assert_eq!(
        (memory.committed_bytes(), memory.committed_run_count()),
        (0, 0)
    );
}

#[test]
fn limits_and_overflow_fail_without_changing_existing_metadata() {
    let mut memory = Reservations::new(
        START,
        END,
        Limits {
            committed_bytes: 4 * PAGE,
            reservations: 2,
        },
    )
    .unwrap();
    let base = memory.reserve(0, 16 * PAGE, WRITE).unwrap();
    memory.commit(base, PAGE, WRITE).unwrap();
    memory.commit(base + 2 * PAGE, PAGE, READ).unwrap();
    memory.commit(base + 4 * PAGE, PAGE, WRITE).unwrap();
    assert_eq!(
        memory.reserve_and_commit(0, 3 * PAGE, READ),
        Err(Error::CommitmentLimit)
    );
    assert_eq!(memory.reservation_count(), 1);
    assert_eq!(memory.committed_bytes(), 3 * PAGE);
    assert_eq!(memory.committed_run_count(), 3);
    let second = memory.reserve(0, PAGE, READ).unwrap();
    assert_eq!(second, base + 16 * PAGE);
    assert_eq!(memory.reserve(0, PAGE, READ), Err(Error::MetadataLimit));
    memory.release(second, 0).unwrap();
    assert_eq!(
        memory.reserve(u64::MAX - 1, 2, WRITE),
        Err(Error::InvalidRange)
    );
    assert_eq!(memory.reserve(0, u64::MAX, WRITE), Err(Error::InvalidRange));
    assert_eq!(
        memory.commit(base, u64::MAX, WRITE),
        Err(Error::InvalidRange)
    );
    assert_eq!(memory.decommit(base, u64::MAX), Err(Error::InvalidRange));
    assert_eq!(memory.query(END), Err(Error::InvalidRange));
    assert_eq!(memory.query(START - 1), Err(Error::InvalidRange));
    check(
        &memory,
        base,
        PAGE,
        Some((base, WRITE)),
        State::Committed,
        Some(WRITE),
    );
    memory.release(base, 0).unwrap();
    assert_eq!(memory.reserve_and_commit(0, 4 * PAGE, READ).unwrap(), START);
    assert_eq!(memory.committed_bytes(), 4 * PAGE);
    assert_eq!(memory.committed_run_count(), 1);
}

#[test]
fn interval_updates_match_an_independent_small_page_table() {
    let mut memory = model(32);
    let base = memory.reserve(0, 32 * PAGE, WRITE).unwrap();
    let mut oracle = [None; 32];
    let mut rng = 0x8f33_497au32;
    let next = |rng: &mut u32| {
        *rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        *rng >> 16
    };
    for _ in 0..1000 {
        let start = (next(&mut rng) % 32) as usize;
        let count = 1 + next(&mut rng) as usize % (32 - start);
        let end = start + count;
        let address = base + start as u64 * PAGE;
        let length = count as u64 * PAGE;
        let protection = if next(&mut rng) % 2 == 0 { READ } else { WRITE };
        match next(&mut rng) % 3 {
            0 => {
                memory.commit(address, length, protection).unwrap();
                for page in &mut oracle[start..end] {
                    if page.is_none() {
                        *page = Some(protection);
                    }
                }
            }
            1 => {
                memory.decommit(address, length).unwrap();
                oracle[start..end].fill(None);
            }
            _ => {
                let old = oracle[start];
                if oracle[start..end].iter().all(Option::is_some) {
                    assert_eq!(
                        memory.protect(address, length, protection),
                        Ok(old.unwrap())
                    );
                    oracle[start..end].fill(Some(protection));
                } else {
                    assert_eq!(
                        memory.protect(address, length, protection),
                        Err(Error::NotCommitted)
                    );
                }
            }
        }
        assert_eq!(
            memory.committed_bytes(),
            oracle.iter().filter(|page| page.is_some()).count() as u64 * PAGE
        );
        let expected_runs = oracle
            .iter()
            .enumerate()
            .filter(|(index, page)| page.is_some() && (*index == 0 || oracle[*index - 1] != **page))
            .count();
        assert_eq!(memory.committed_run_count(), expected_runs);
        for (index, &protection) in oracle.iter().enumerate() {
            let count = oracle[index..]
                .iter()
                .take_while(|&&p| p == protection)
                .count();
            let state = if protection.is_some() {
                State::Committed
            } else {
                State::Reserved
            };
            check(
                &memory,
                base + index as u64 * PAGE,
                count as u64 * PAGE,
                Some((base, WRITE)),
                state,
                protection,
            );
        }
    }
}

#[test]
fn serialized_host_callers_share_the_commitment_limit() {
    use std::sync::{Barrier, Mutex};
    let mut memory = model(4);
    let base = memory.reserve(0, 16 * PAGE, WRITE).unwrap();
    let memory = Mutex::new(memory);
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|index| {
                let memory = &memory;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    memory
                        .lock()
                        .unwrap()
                        .commit(base + index * PAGE, PAGE, WRITE)
                })
            })
            .collect();
        let mut successes = 0;
        for worker in workers {
            match worker.join().unwrap() {
                Ok(_) => successes += 1,
                Err(error) => assert_eq!(error, Error::CommitmentLimit),
            }
        }
        assert_eq!(successes, 4);
    });
    let mut memory = memory.into_inner().unwrap();
    assert_eq!(memory.committed_bytes(), 4 * PAGE);
    memory.decommit(base, 0).unwrap();
    assert_eq!(
        memory.commit(base + 15 * PAGE, PAGE, WRITE),
        Ok(base + 15 * PAGE)
    );
    assert_eq!(memory.committed_bytes(), PAGE);
}

#[cfg(target_os = "macos")]
mod support;

#[cfg(target_os = "macos")]
mod measurements {
    use super::*;
    use std::mem::MaybeUninit;

    fn footprint() -> u64 {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: the libproc API writes one RUSAGE_INFO_V4 into this buffer.
        let result = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V4,
                usage.as_mut_ptr().cast(),
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: libproc reported success and filled the requested structure.
        unsafe { usage.assume_init() }.ri_phys_footprint
    }

    // Use the ordinary runtime imports for a current-main baseline. The
    // reserve-only result is reported, then a separate bounded combined
    // allocation is touched and released. There is no candidate byte backing
    // to make an equal-workload physical footprint comparison yet.
    #[test]
    #[ignore = "native process-footprint measurement, run separately"]
    fn runtime_baseline_footprint() {
        use super::support::Guest;
        const IMPORTS: &[(&str, &str)] = &[
            ("kernel32.dll", "VirtualAlloc"),
            ("kernel32.dll", "VirtualFree"),
            ("kernel32.dll", "GetLastError"),
        ];
        const SIZE: u64 = 32 * 1024 * 1024;
        let mut guest = Guest::new(IMPORTS, &[]);
        let before = footprint();
        let reservation = guest.call("VirtualAlloc", &[0, 1 << 30, 0x2000, 4]);
        let reserve_error = if reservation == 0 { guest.error() } else { 0 };
        if reservation != 0 {
            assert_eq!(guest.call("VirtualFree", &[reservation, 0, 0x8000]), 1);
        }
        let allocated = guest.call("VirtualAlloc", &[0, SIZE, 0x3000, 4]);
        assert_ne!(allocated, 0);
        let after_alloc = footprint();
        for page in (0..SIZE).step_by(PAGE as usize) {
            assert_eq!(guest.memory.read_u8(allocated + page).unwrap(), 0);
            guest.memory.write_u8(allocated + page, 0x57).unwrap();
        }
        let touched = footprint();
        for page in (0..SIZE).step_by(PAGE as usize) {
            assert_eq!(guest.memory.read_u8(allocated + page).unwrap(), 0x57);
        }
        assert_eq!(guest.call("VirtualFree", &[allocated, 0, 0x8000]), 1);
        assert!(guest.memory.read_u8(allocated).is_err());
        let released = footprint();
        println!(
            "runtime: reserve-only result={reservation:#x}, error={reserve_error}; 32 MiB combined allocation, physical footprint bytes before={before}, allocated={after_alloc}, touched={touched}, released={released}"
        );
    }

    // Run alone with --ignored --exact measurements::sparse_footprint --nocapture.
    // Physical footprint is an observation, while the model counters are an
    // exact structural assertion. No committed guest bytes are allocated here.
    #[test]
    #[ignore = "native process-footprint measurement, run separately"]
    fn sparse_footprint() {
        let mut memory = model(128);
        let before = footprint();
        let bases: Vec<_> = (0..32)
            .map(|_| memory.reserve(0, 1 << 30, WRITE).unwrap())
            .collect();
        let reserved = footprint();
        assert_eq!(memory.reservation_count(), 32);
        assert_eq!(memory.committed_bytes(), 0);
        for &base in &bases {
            memory.commit(base, PAGE, WRITE).unwrap();
            memory.commit(base + (1 << 30) - PAGE, PAGE, READ).unwrap();
        }
        let committed = footprint();
        assert_eq!(memory.committed_bytes(), 64 * PAGE);
        assert_eq!(memory.committed_run_count(), 64);
        for base in bases {
            memory.release(base, 0).unwrap();
        }
        let released = footprint();
        assert_eq!(memory.committed_bytes(), 0);
        assert_eq!(memory.reservation_count(), 0);
        assert_eq!(memory.committed_run_count(), 0);
        println!(
            "metadata: 32 GiB reserved, 256 KiB logical commitment, physical footprint bytes before={before}, reserved={reserved}, committed={committed}, released={released}"
        );
    }
}
