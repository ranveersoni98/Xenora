// SPDX-License-Identifier: GPL-3.0-or-later

//! Tests for the isolated virtual-reservation write-tracking metadata model.
//! Microsoft's public VirtualAlloc, GetWriteWatch and ResetWriteWatch contracts
//! establish opt-in reservation lifetime, committed-page tracking and ranged
//! query/reset:
//! https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc
//! https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-getwritewatch
//! https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-resetwritewatch
//!
//! Sorted results, byte-range rounding, explicit errors, failure atomicity and
//! clearing dirty pages on decommit are candidate policies awaiting native
//! Windows comparison. Writes are explicit metadata notifications. These tests
//! exercise neither guest backing bytes nor the production service registry.

#[allow(dead_code)] // Other candidate methods are exercised by virtual_reservations.rs.
#[path = "../src/virtual_reservations.rs"]
mod virtual_reservations;

use virtual_reservations::{Error, Limits, Protection, Reservations};

const START: u64 = 0x3_0000_0000;
const END: u64 = START + (1 << 36);
const PAGE: u64 = 4096;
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

#[test]
fn sparse_watch_reservation_tracks_only_notified_committed_pages() {
    let mut memory = model(2);
    let size = 1 << 34;
    let base = memory.reserve_write_watch(0, size, WRITE, false).unwrap();
    assert_eq!(base, START);
    assert_eq!(memory.reservation_count(), 1);
    assert_eq!(memory.committed_bytes(), 0);
    assert_eq!(memory.committed_run_count(), 0);
    assert!(
        memory
            .get_write_watch(base, size, 0, false)
            .unwrap()
            .is_empty()
    );
    let last = base + size - PAGE;
    memory.commit(base, PAGE, WRITE).unwrap();
    memory.commit(last, PAGE, WRITE).unwrap();
    assert_eq!(memory.committed_bytes(), 2 * PAGE);
    assert!(
        memory
            .get_write_watch(base, size, 2, false)
            .unwrap()
            .is_empty()
    );
    memory.mark_written(last + PAGE - 1, 1).unwrap();
    memory.mark_written(base, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, size, 2, false).unwrap(),
        vec![base, last]
    );
}

#[test]
fn byte_ranges_report_sorted_unique_page_bases() {
    let mut memory = model(6);
    let base = memory
        .reserve_write_watch(0, 6 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base + 4 * PAGE + 9, 11).unwrap();
    memory.mark_written(base + PAGE - 1, PAGE + 2).unwrap();
    memory.mark_written(base + PAGE + 9, 1).unwrap();
    let expected = vec![base, base + PAGE, base + 2 * PAGE, base + 4 * PAGE];
    assert_eq!(
        memory.get_write_watch(base, 6 * PAGE, 4, false).unwrap(),
        expected
    );
    assert_eq!(
        memory.get_write_watch(base, 6 * PAGE, 6, false).unwrap(),
        expected
    );
    assert_eq!(
        memory
            .get_write_watch(base + PAGE - 1, 2, 2, false)
            .unwrap(),
        vec![base, base + PAGE]
    );
}

#[test]
fn ranged_reset_and_combined_read_reset_preserve_other_pages() {
    let mut memory = model(6);
    let base = memory
        .reserve_write_watch(0, 6 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base, 6 * PAGE).unwrap();
    memory.reset_write_watch(base + 2 * PAGE + 31, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 6 * PAGE, 6, false).unwrap(),
        vec![
            base,
            base + PAGE,
            base + 3 * PAGE,
            base + 4 * PAGE,
            base + 5 * PAGE
        ]
    );
    assert_eq!(
        memory
            .get_write_watch(base + 3 * PAGE - 1, PAGE + 2, 2, true)
            .unwrap(),
        vec![base + 3 * PAGE, base + 4 * PAGE]
    );
    assert_eq!(
        memory.get_write_watch(base, 6 * PAGE, 3, false).unwrap(),
        vec![base, base + PAGE, base + 5 * PAGE]
    );
    memory.mark_written(base + 4 * PAGE, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 6 * PAGE, 4, true).unwrap(),
        vec![base, base + PAGE, base + 4 * PAGE, base + 5 * PAGE]
    );
    assert!(
        memory
            .get_write_watch(base, 6 * PAGE, 0, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(memory.committed_bytes(), 6 * PAGE);
}

#[test]
fn insufficient_capacity_leaves_dirty_pages_for_retry() {
    let mut memory = model(4);
    let base = memory
        .reserve_write_watch(0, 4 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base, 3 * PAGE).unwrap();
    for reset in [false, true] {
        for capacity in [0, 2] {
            assert_eq!(
                memory.get_write_watch(base, 4 * PAGE, capacity, reset),
                Err(Error::InsufficientCapacity { required: 3 })
            );
        }
    }
    assert_eq!(
        memory.get_write_watch(base, 4 * PAGE, 3, true).unwrap(),
        vec![base, base + PAGE, base + 2 * PAGE]
    );
    assert!(
        memory
            .get_write_watch(base, 4 * PAGE, 0, true)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn failed_notifications_do_not_mark_otherwise_writable_pages() {
    let mut memory = model(17);
    let base = memory
        .reserve_write_watch(0, 16 * PAGE, WRITE, true)
        .unwrap();
    let next = memory.reserve_write_watch(0, PAGE, WRITE, false).unwrap();
    assert_eq!(next, base + 16 * PAGE);
    memory.commit(next, PAGE, WRITE).unwrap();
    memory
        .protect(base + PAGE, PAGE, Protection::ReadOnly)
        .unwrap();
    memory
        .protect(base + 3 * PAGE, PAGE, Protection::GuardReadWrite)
        .unwrap();
    memory.decommit(base + 5 * PAGE, PAGE).unwrap();
    memory.mark_written(base + 7 * PAGE, 1).unwrap();
    assert_eq!(
        memory.mark_written(base + PAGE - 1, 2),
        Err(Error::NotWritable)
    );
    assert_eq!(
        memory.mark_written(base + 3 * PAGE - 1, 2),
        Err(Error::NotWritable)
    );
    assert_eq!(
        memory.mark_written(base + 5 * PAGE - 1, 2),
        Err(Error::NotCommitted)
    );
    assert_eq!(memory.mark_written(next - 1, 2), Err(Error::NotReserved));
    assert_eq!(memory.mark_written(base, 0), Err(Error::InvalidRange));
    assert_eq!(
        memory.mark_written(base, u64::MAX),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        memory.get_write_watch(base, 16 * PAGE, 16, false).unwrap(),
        vec![base + 7 * PAGE]
    );
    assert!(
        memory
            .get_write_watch(next, PAGE, 0, false)
            .unwrap()
            .is_empty()
    );
    // A rejected notification must not consume the guard marker.
    assert!(memory.consume_guard(base + 3 * PAGE).unwrap());
    memory.mark_written(base + 3 * PAGE, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 16 * PAGE, 16, false).unwrap(),
        vec![base + 3 * PAGE, base + 7 * PAGE]
    );
}

#[test]
fn invalid_query_and_reset_do_not_clear_dirty_pages() {
    let mut memory = model(17);
    let base = memory
        .reserve_write_watch(0, 16 * PAGE, WRITE, true)
        .unwrap();
    let next = memory.reserve_and_commit(0, PAGE, WRITE).unwrap();
    assert_eq!(next, base + 16 * PAGE);
    let last = next - PAGE;
    memory.mark_written(last, 1).unwrap();
    assert_eq!(memory.mark_written(next, 1), Err(Error::NotWriteWatch));
    for (address, size, error) in [
        (next, PAGE, Error::NotWriteWatch),
        (next - 1, 2, Error::NotReserved),
        (last, 0, Error::InvalidRange),
        (last, u64::MAX, Error::InvalidRange),
    ] {
        assert_eq!(memory.get_write_watch(address, size, 2, true), Err(error));
        assert_eq!(memory.reset_write_watch(address, size), Err(error));
    }
    assert_eq!(
        memory.get_write_watch(base, 16 * PAGE, 1, false).unwrap(),
        vec![last]
    );
}

#[test]
fn decommit_forgets_only_affected_dirty_pages_and_watch_survives() {
    let mut memory = model(5);
    let base = memory
        .reserve_write_watch(0, 5 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base, 5 * PAGE).unwrap();
    memory.decommit(base + PAGE + 20, PAGE).unwrap();
    assert_eq!(memory.committed_bytes(), 3 * PAGE);
    let expected = vec![base, base + 3 * PAGE, base + 4 * PAGE];
    assert_eq!(
        memory.get_write_watch(base, 5 * PAGE, 5, false).unwrap(),
        expected
    );
    memory.commit(base + PAGE, 2 * PAGE, WRITE).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 5 * PAGE, 5, false).unwrap(),
        expected
    );
    memory.mark_written(base + PAGE, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 5 * PAGE, 5, false).unwrap(),
        vec![base, base + PAGE, base + 3 * PAGE, base + 4 * PAGE]
    );
    memory.decommit(base, 0).unwrap();
    assert!(
        memory
            .get_write_watch(base, 5 * PAGE, 0, false)
            .unwrap()
            .is_empty()
    );
    memory.commit(base, PAGE, WRITE).unwrap();
    memory.mark_written(base, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 5 * PAGE, 1, false).unwrap(),
        vec![base]
    );
}

#[test]
fn releasing_and_reusing_an_address_does_not_inherit_watch_state() {
    let mut memory = model(2);
    let base = memory
        .reserve_write_watch(0, 2 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base + PAGE, 1).unwrap();
    memory.release(base, 0).unwrap();
    assert_eq!(memory.reservation_count(), 0);
    assert_eq!(memory.committed_bytes(), 0);
    assert_eq!(memory.reserve_and_commit(0, 2 * PAGE, WRITE).unwrap(), base);
    assert_eq!(
        memory.get_write_watch(base, 2 * PAGE, 2, false),
        Err(Error::NotWriteWatch)
    );
    memory.release(base, 0).unwrap();
    assert_eq!(
        memory
            .reserve_write_watch(0, 2 * PAGE, WRITE, true)
            .unwrap(),
        base
    );
    assert!(
        memory
            .get_write_watch(base, 2 * PAGE, 0, false)
            .unwrap()
            .is_empty()
    );
    memory.mark_written(base, 1).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 2 * PAGE, 1, false).unwrap(),
        vec![base]
    );
}

#[test]
fn failed_watch_reservation_and_repeated_commit_preserve_existing_identity() {
    let mut memory = model(2);
    let base = memory
        .reserve_write_watch(0, 2 * PAGE, WRITE, false)
        .unwrap();
    memory.commit(base, PAGE, WRITE).unwrap();
    memory.mark_written(base, PAGE).unwrap();
    assert_eq!(
        memory.reserve_write_watch(0, 2 * PAGE, WRITE, true),
        Err(Error::CommitmentLimit)
    );
    assert_eq!(memory.reservation_count(), 1);
    assert_eq!(memory.committed_bytes(), PAGE);
    memory.commit(base, 2 * PAGE, WRITE).unwrap();
    memory.protect(base, PAGE, Protection::ReadOnly).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 2 * PAGE, 1, false).unwrap(),
        vec![base]
    );
    memory.reset_write_watch(base, 2 * PAGE).unwrap();
    assert!(
        memory
            .get_write_watch(base, 2 * PAGE, 0, false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn overlapping_write_merges_dirty_middle_page_without_losing_suffix() {
    let mut memory = model(8);
    let base = memory
        .reserve_write_watch(0, 8 * PAGE, WRITE, true)
        .unwrap();
    memory.mark_written(base + 7 * PAGE, 1).unwrap();
    memory.mark_written(base + 2 * PAGE, 1).unwrap();
    memory.mark_written(base + 6 * PAGE, 1).unwrap();
    memory.mark_written(base, 1).unwrap();

    // Pages one through four overlap the existing dirty page two.
    memory.mark_written(base + PAGE, 4 * PAGE).unwrap();
    assert_eq!(
        memory.get_write_watch(base, 8 * PAGE, 7, false).unwrap(),
        vec![
            base,
            base + PAGE,
            base + 2 * PAGE,
            base + 3 * PAGE,
            base + 4 * PAGE,
            base + 6 * PAGE,
            base + 7 * PAGE,
        ]
    );
}
