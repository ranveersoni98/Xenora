// SPDX-License-Identifier: GPL-3.0-or-later

//! HeapWalk through PE32+ imports, using the public PROCESS_HEAP_ENTRY layout.
//! Xenora reports live busy blocks in address order for its region-backed heaps.

mod support;

use support::{Guest, SCRATCH, SCRATCH_LEN};
use xenora_loader::memory::MemoryPermissions;

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapCreate"),
    (KERNEL32, "HeapAlloc"),
    (KERNEL32, "HeapReAlloc"),
    (KERNEL32, "HeapFree"),
    (KERNEL32, "HeapDestroy"),
    (KERNEL32, "HeapSize"),
    (KERNEL32, "HeapWalk"),
    (KERNEL32, "GetLastError"),
];

const ENTRY_SIZE: usize = 40;
const CURSOR: u64 = SCRATCH + 0x40;
const SECOND_CURSOR: u64 = SCRATCH + 0x80;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_NO_MORE_ITEMS: u64 = 259;
const ERROR_NOACCESS: u64 = 998;

fn bytes<const N: usize>(guest: &Guest, address: u64) -> [u8; N] {
    let mut result = [0; N];
    guest.memory.read_bytes(address, &mut result).unwrap();
    result
}

fn start_walk(guest: &mut Guest, cursor: u64) {
    // Only lpData must be initialized before the first call. Poison the rest,
    // including the adjacent bytes, to detect partial and oversized writes.
    guest.memory.write_bytes(cursor - 1, &[0xa5; 42]).unwrap();
    guest.memory.write_u64(cursor, 0).unwrap();
}

fn busy_entry(address: u64, size: u32) -> [u8; ENTRY_SIZE] {
    let mut entry = [0; ENTRY_SIZE];
    entry[..8].copy_from_slice(&address.to_le_bytes());
    entry[8..12].copy_from_slice(&size.to_le_bytes());
    // cbOverhead and iRegionIndex are zero. wFlags is PROCESS_HEAP_ENTRY_BUSY.
    // Both the Block and Region union storage occupy bytes 16 through 39.
    entry[14..16].copy_from_slice(&4u16.to_le_bytes());
    entry
}

fn assert_walk_failure(guest: &mut Guest, heap: u64, cursor: u64, error: u64) {
    let before = bytes::<ENTRY_SIZE>(guest, cursor);
    assert_eq!(guest.call("HeapWalk", &[heap, cursor]), 0);
    assert_eq!(guest.error(), error);
    assert_eq!(bytes::<ENTRY_SIZE>(guest, cursor), before);
}

fn assert_entry(guest: &Guest, cursor: u64, address: u64, size: u32) {
    assert_eq!(
        bytes::<ENTRY_SIZE>(guest, cursor),
        busy_entry(address, size)
    );
    assert_eq!(guest.memory.read_u8(cursor - 1).unwrap(), 0xa5);
    assert_eq!(guest.memory.read_u8(cursor + 40).unwrap(), 0xa5);
}

fn allocate(guest: &mut Guest, heap: u64, size: u32, marker: u8) -> u64 {
    let address = guest.call("HeapAlloc", &[heap, 0, u64::from(size)]);
    assert_ne!(address, 0);
    guest.memory.write_bytes(address, &[marker]).unwrap();
    assert_eq!(
        guest.call("HeapSize", &[heap, 0, address]),
        u64::from(size.max(1))
    );
    address
}

#[test]
fn walks_live_blocks_in_order_with_independent_cursors_and_heap_ownership() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let process = guest.call("GetProcessHeap", &[]);
    let private = guest.call("HeapCreate", &[0, 0, 0]);
    assert_ne!(process, 0);
    assert_ne!(private, 0);
    assert_ne!(private, process);

    let private_first = allocate(&mut guest, private, 13, 0x31);
    let process_first = allocate(&mut guest, process, 23, 0x41);
    let private_second = allocate(&mut guest, private, 0, 0x32);
    let process_second = allocate(&mut guest, process, 39, 0x42);
    let private_third = allocate(&mut guest, private, 57, 0x33);
    let mut private_blocks = [
        (private_first, 13, 0x31),
        (private_second, 1, 0x32),
        (private_third, 57, 0x33),
    ];
    private_blocks.sort_unstable_by_key(|block| block.0);
    assert!(private_blocks.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let process_blocks = [(process_first, 23, 0x41), (process_second, 39, 0x42)];
    assert_ne!(process_blocks[0].0, process_blocks[1].0);

    start_walk(&mut guest, CURSOR);
    start_walk(&mut guest, SECOND_CURSOR);
    // A second walk starts from the same first entry even while the first walk
    // has already advanced. Both continue from their own caller-owned entry.
    for (address, size, marker) in private_blocks {
        for cursor in [CURSOR, SECOND_CURSOR] {
            assert_eq!(guest.call("HeapWalk", &[private, cursor]), 1);
            assert_entry(&guest, cursor, address, size);
        }
        assert_eq!(guest.memory.read_u8(address).unwrap(), marker);
        assert_eq!(
            guest.call("HeapSize", &[private, 0, address]),
            u64::from(size)
        );
        assert_eq!(guest.call("HeapSize", &[process, 0, address]), u64::MAX);
    }
    for cursor in [CURSOR, SECOND_CURSOR] {
        assert_walk_failure(&mut guest, private, cursor, ERROR_NO_MORE_ITEMS);
        assert_walk_failure(&mut guest, private, cursor, ERROR_NO_MORE_ITEMS);
    }

    // The process heap can have additional runtime-owned allocations. Require
    // the exact known entries and reject any duplicate or foreign address.
    start_walk(&mut guest, CURSOR);
    let mut previous = 0;
    let mut seen = [false; 2];
    for _ in 0..256 {
        let before = bytes::<ENTRY_SIZE>(&guest, CURSOR);
        let result = guest.call("HeapWalk", &[process, CURSOR]);
        if result == 0 {
            assert_eq!(guest.error(), ERROR_NO_MORE_ITEMS);
            assert_eq!(bytes::<ENTRY_SIZE>(&guest, CURSOR), before);
            assert_eq!(seen, [true, true]);
            return;
        }
        assert_eq!(result, 1);
        let address = guest.u64_at(CURSOR);
        let size = guest.u32_at(CURSOR + 8);
        assert!(address > previous);
        assert_entry(&guest, CURSOR, address, size);
        assert_eq!(
            guest.call("HeapSize", &[process, 0, address]),
            u64::from(size)
        );
        assert_eq!(guest.call("HeapSize", &[private, 0, address]), u64::MAX);
        previous = address;
        for (index, (known_address, known_size, marker)) in process_blocks.into_iter().enumerate() {
            if address == known_address {
                assert!(!seen[index]);
                assert_eq!(size, known_size);
                assert_eq!(guest.memory.read_u8(address).unwrap(), marker);
                seen[index] = true;
            }
        }
    }
    panic!("process heap walk did not exhaust within the test bound");
}

#[test]
fn walks_follow_reallocation_free_and_destroy_without_disturbing_other_heaps() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let heap = guest.call("HeapCreate", &[0, 0, 0]);
    let control = guest.call("HeapCreate", &[0, 0, 0]);
    assert_ne!(heap, 0);
    assert_ne!(control, 0);
    assert_ne!(heap, control);

    start_walk(&mut guest, CURSOR);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_NO_MORE_ITEMS);
    let block = allocate(&mut guest, heap, 8, 0x51);
    let untouched = allocate(&mut guest, control, 18, 0x52);
    assert_eq!(guest.call("HeapWalk", &[heap, CURSOR]), 1);
    assert_entry(&guest, CURSOR, block, 8);
    start_walk(&mut guest, SECOND_CURSOR);
    assert_eq!(guest.call("HeapWalk", &[control, SECOND_CURSOR]), 1);
    assert_entry(&guest, SECOND_CURSOR, untouched, 18);

    let resized = guest.call("HeapReAlloc", &[heap, 0, block, 8193]);
    assert_ne!(resized, 0);
    assert_eq!(guest.memory.read_u8(resized).unwrap(), 0x51);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_INVALID_PARAMETER);
    start_walk(&mut guest, CURSOR);
    assert_eq!(guest.call("HeapWalk", &[heap, CURSOR]), 1);
    assert_entry(&guest, CURSOR, resized, 8193);
    assert_eq!(guest.call("HeapSize", &[heap, 0, resized]), 8193);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_NO_MORE_ITEMS);

    // Grow beyond the next control allocation: its live address prevents
    // extending in place, so the old entry must become an invalid cursor.
    assert_eq!(resized, block);
    assert!(untouched > resized);
    let moved_size = u32::try_from(untouched - resized + 1).unwrap();
    assert!(moved_size > 8193);
    let moved = guest.call("HeapReAlloc", &[heap, 0, resized, u64::from(moved_size)]);
    assert_ne!(moved, 0);
    assert_ne!(moved, resized);
    assert_eq!(guest.memory.read_u8(moved).unwrap(), 0x51);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_INVALID_PARAMETER);
    start_walk(&mut guest, CURSOR);
    assert_eq!(guest.call("HeapWalk", &[heap, CURSOR]), 1);
    assert_entry(&guest, CURSOR, moved, moved_size);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_NO_MORE_ITEMS);
    assert_eq!(guest.call("HeapFree", &[heap, 0, moved]), 1);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_INVALID_PARAMETER);
    start_walk(&mut guest, CURSOR);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_NO_MORE_ITEMS);
    let live = allocate(&mut guest, heap, 31, 0x53);
    assert_eq!(guest.call("HeapWalk", &[heap, CURSOR]), 1);
    assert_entry(&guest, CURSOR, live, 31);
    assert_eq!(guest.call("HeapDestroy", &[heap]), 1);
    assert_walk_failure(&mut guest, heap, CURSOR, ERROR_INVALID_HANDLE);
    assert!(guest.memory.read_u8(live).is_err());

    assert_walk_failure(&mut guest, control, SECOND_CURSOR, ERROR_NO_MORE_ITEMS);
    start_walk(&mut guest, SECOND_CURSOR);
    assert_eq!(guest.call("HeapWalk", &[control, SECOND_CURSOR]), 1);
    assert_entry(&guest, SECOND_CURSOR, untouched, 18);
    assert_eq!(guest.memory.read_u8(untouched).unwrap(), 0x52);
    assert_eq!(guest.call("HeapSize", &[control, 0, untouched]), 18);
    assert_eq!(guest.call("HeapDestroy", &[control]), 1);
}

#[test]
fn malformed_cursors_and_invalid_arguments_fail_without_writing() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let heap = guest.call("HeapCreate", &[0, 0, 0]);
    let other = guest.call("HeapCreate", &[0, 0, 0]);
    let block = allocate(&mut guest, heap, 27, 0x61);
    let foreign = allocate(&mut guest, other, 27, 0x62);
    start_walk(&mut guest, CURSOR);
    assert_walk_failure(&mut guest, 0, CURSOR, ERROR_INVALID_HANDLE);
    assert_walk_failure(&mut guest, 0xdead, CURSOR, ERROR_INVALID_HANDLE);
    assert_eq!(guest.call("HeapWalk", &[heap, 0]), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);

    // The prefix is writable, but the complete 40-byte output is unmapped.
    let partial = SCRATCH + SCRATCH_LEN - 16;
    guest.memory.write_bytes(partial, &[0xa5; 16]).unwrap();
    guest.memory.write_u64(partial, 0).unwrap();
    let before = bytes::<16>(&guest, partial);
    assert_eq!(guest.call("HeapWalk", &[heap, partial]), 0);
    assert_eq!(guest.error(), ERROR_NOACCESS);
    assert_eq!(bytes::<16>(&guest, partial), before);

    let read_only = SCRATCH + SCRATCH_LEN * 2;
    let mut record = [0xa5; ENTRY_SIZE];
    record[..8].fill(0);
    guest
        .memory
        .map_region_with_data(read_only, ENTRY_SIZE, MemoryPermissions::READ_ONLY, &record)
        .unwrap();
    assert_walk_failure(&mut guest, heap, read_only, ERROR_NOACCESS);

    for invalid in [
        busy_entry(foreign, 27),
        busy_entry(block + 1, 27),
        busy_entry(block, 26),
        {
            let mut entry = busy_entry(block, 27);
            entry[14..16].copy_from_slice(&0u16.to_le_bytes());
            entry
        },
    ] {
        guest.memory.write_bytes(CURSOR, &invalid).unwrap();
        assert_walk_failure(&mut guest, heap, CURSOR, ERROR_INVALID_PARAMETER);
    }
    start_walk(&mut guest, CURSOR);
    assert_eq!(guest.call("HeapWalk", &[heap, CURSOR]), 1);
    assert_entry(&guest, CURSOR, block, 27);
    assert_eq!(guest.memory.read_u8(block).unwrap(), 0x61);
    assert_eq!(guest.memory.read_u8(foreign).unwrap(), 0x62);
    assert_eq!(guest.call("HeapSize", &[heap, 0, block]), 27);
    assert_eq!(guest.call("HeapSize", &[other, 0, foreign]), 27);
}
