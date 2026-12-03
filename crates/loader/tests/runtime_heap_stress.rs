// SPDX-License-Identifier: GPL-3.0-or-later

//! Private heap churn through translated guest calls to the standard registry.
//! The public Win32 contracts are documented at
//! https://learn.microsoft.com/windows/win32/api/heapapi/.
//! HeapSize is checked against the requested size. Wrong-owner, stale and
//! destroyed-handle rejections follow Xenora's bounded guest heap contract.
//! The workload permits freed addresses to be reused.

mod support;

use std::collections::VecDeque;
use support::Guest;

const IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "GetProcessHeap"),
    ("kernel32.dll", "HeapCreate"),
    ("kernel32.dll", "HeapAlloc"),
    ("kernel32.dll", "HeapSize"),
    ("kernel32.dll", "HeapValidate"),
    ("kernel32.dll", "HeapFree"),
    ("kernel32.dll", "HeapDestroy"),
];

const HEAP_ZERO_MEMORY: u64 = 8;
const HEAP_COUNT: usize = 4;
const LIVE_LIMIT: usize = 64;
const MAX_SIZE: usize = 8192;

struct Block {
    owner: u64,
    address: u64,
    size: usize,
    marker: u8,
}

fn release(guest: &mut Guest, heaps: &[u64], block: Block, scratch: &mut [u8]) {
    assert_eq!(
        guest.call("HeapSize", &[block.owner, 0, block.address]),
        block.size as u64
    );
    for &heap in heaps {
        assert_eq!(
            guest.call("HeapValidate", &[heap, 0, block.address]),
            u64::from(heap == block.owner)
        );
    }

    let bytes = &mut scratch[..block.size];
    bytes.fill(0);
    guest.memory.read_bytes(block.address, bytes).unwrap();
    assert!(
        bytes.iter().all(|&byte| byte == block.marker),
        "payload changed at address {:#x}",
        block.address
    );
    assert_eq!(guest.call("HeapFree", &[block.owner, 0, block.address]), 1);
    // Check while the address is stale, before allocation can reuse it.
    assert_eq!(
        guest.call("HeapValidate", &[block.owner, 0, block.address]),
        0
    );
}

fn churn(allocation_count: usize) -> usize {
    let mut guest = Guest::new(IMPORTS, &[]);
    let process = guest.call("GetProcessHeap", &[]);
    assert_ne!(process, 0);
    let control = Block {
        owner: process,
        address: guest.call("HeapAlloc", &[process, HEAP_ZERO_MEMORY, 32]),
        size: 32,
        marker: 0xff,
    };
    assert_ne!(control.address, 0);
    assert_eq!(control.address % 16, 0);
    let mut control_bytes = [0xff; 32];
    guest
        .memory
        .read_bytes(control.address, &mut control_bytes)
        .unwrap();
    assert_eq!(control_bytes, [0; 32]);
    control_bytes.fill(control.marker);
    guest
        .memory
        .write_bytes(control.address, &control_bytes)
        .unwrap();

    let mut heaps = Vec::with_capacity(HEAP_COUNT);
    for _ in 0..HEAP_COUNT {
        let heap = guest.call("HeapCreate", &[0, 0, 0]);
        assert_ne!(heap, 0);
        assert_ne!(heap, process);
        assert!(!heaps.contains(&heap));
        assert_eq!(guest.call("HeapValidate", &[heap, 0, 0]), 1);
        heaps.push(heap);
    }

    let mut live: VecDeque<Block> = VecDeque::with_capacity(LIVE_LIMIT);
    let mut scratch = [0u8; MAX_SIZE];
    let mut completed = 0;
    for index in 0..allocation_count {
        if live.len() == LIVE_LIMIT {
            release(&mut guest, &heaps, live.pop_front().unwrap(), &mut scratch);
            completed += 1;
        }

        // Rotate owners between turns of the ring, and vary requested sizes
        // across page boundaries independently of the selected heap.
        let owner = heaps[(index + index / LIVE_LIMIT) % HEAP_COUNT];
        let size = 1 + (index * 73) % MAX_SIZE;
        let flags = if index.is_multiple_of(3) {
            HEAP_ZERO_MEMORY
        } else {
            0
        };
        let address = guest.call("HeapAlloc", &[owner, flags, size as u64]);
        assert_ne!(address, 0, "allocation {index}");
        assert_eq!(address % 16, 0, "allocation {index}");
        let end = address.checked_add(size as u64).unwrap();
        assert!(
            live.iter().chain(std::iter::once(&control)).all(|block| {
                end <= block.address || block.address + block.size as u64 <= address
            }),
            "allocation {index} overlaps a live block"
        );
        assert_eq!(guest.call("HeapSize", &[owner, 0, address]), size as u64);
        assert_eq!(guest.call("HeapValidate", &[owner, 0, address]), 1);
        assert_eq!(guest.call("HeapValidate", &[process, 0, address]), 0);

        let bytes = &mut scratch[..size];
        if flags == HEAP_ZERO_MEMORY {
            // Poison the readback buffer so an incomplete copy cannot pass.
            bytes.fill(0xff);
            guest.memory.read_bytes(address, bytes).unwrap();
            assert!(bytes.iter().all(|&byte| byte == 0), "allocation {index}");
        }

        // Consecutive live blocks have distinct nonzero byte patterns. Fill
        // the whole requested span to catch corruption anywhere in a block.
        let marker = (1 + index % 254) as u8;
        bytes.fill(marker);
        guest.memory.write_bytes(address, bytes).unwrap();
        live.push_back(Block {
            owner,
            address,
            size,
            marker,
        });
    }

    while let Some(block) = live.pop_front() {
        release(&mut guest, &heaps, block, &mut scratch);
        completed += 1;
    }
    assert_eq!(completed, allocation_count);

    for heap in heaps {
        assert_eq!(guest.call("HeapValidate", &[heap, 0, control.address]), 0);
        assert_eq!(guest.call("HeapValidate", &[heap, 0, 0]), 1);
        assert_eq!(guest.call("HeapDestroy", &[heap]), 1);
        assert_eq!(guest.call("HeapValidate", &[heap, 0, 0]), 0);
        assert_eq!(guest.call("HeapAlloc", &[heap, 0, 1]), 0);
    }

    // The process heap's allocation survives every private heap destruction.
    release(&mut guest, &[process], control, &mut scratch);
    assert_eq!(guest.call("HeapValidate", &[process, 0, 0]), 1);

    completed
}

#[test]
fn private_heap_churn_smoke() {
    assert_eq!(churn(256), 256);
}

#[test]
#[ignore = "opt-in release timing; run with --release -- --ignored --nocapture"]
fn private_heap_churn_51200() {
    #[cfg(debug_assertions)]
    panic!("run this timing sample with --release");

    #[cfg(not(debug_assertions))]
    {
        let start = std::time::Instant::now();
        let completed = churn(51_200);
        println!(
            "{completed} completed private-heap allocation/free cycles in {:?}",
            start.elapsed()
        );
    }
}
