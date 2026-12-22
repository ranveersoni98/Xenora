//! Loader-level reference for the opt-in fastmem radix hint.
//!
//! `memory_parts/access.rs` integrates the 40-bit two-level page layout of
//! the former `standalone/fastmem` prototype behind `XENORA_FASTMEM=1`. The
//! in-crate `radix_mutating_loader_oracle` already checks hint indices under
//! randomized map/release/resize/protect with real heap regions. This file
//! ports the parts of the prototype's own suite that the oracle did not
//! cover through the public API: addresses at and above the 40-bit window
//! (the exact-search fallback), partial pages, holes and permission faults,
//! and parallel readers sharing one address space (each thread gets its own
//! radix table).

use std::sync::Mutex;
use xenora_loader::{GuestMemory, MemoryError, MemoryPermissions};

const PAGE: u64 = 4096;
const WINDOW: u64 = 1 << 40;

/// One mapped region of the reference model.
struct Region {
    base: u64,
    bytes: Vec<u8>,
    readable: bool,
    writable: bool,
}

impl Region {
    fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }
}

/// The loader's resolution rules for a flat, non-overlapping table: the
/// first region at or below each byte supplies it, a span may continue into
/// the adjacent region, and the first unmapped or forbidden byte is the
/// fault. Guard regions cannot be created through the public API, so they
/// are absent here.
fn pieces(
    regions: &[Region],
    address: u64,
    len: usize,
    write: bool,
) -> Result<Vec<(usize, usize)>, MemoryError> {
    let end = address
        .checked_add(len as u64)
        .ok_or(MemoryError::Overflow)?;
    let mut out = Vec::new();
    let mut cursor = address;
    while cursor < end {
        let Some((index, region)) = regions
            .iter()
            .enumerate()
            .find(|(_, region)| region.base <= cursor && cursor < region.end())
        else {
            return Err(MemoryError::UnmappedAddress(cursor));
        };
        let allowed = if write {
            region.writable
        } else {
            region.readable
        };
        if !allowed {
            return Err(MemoryError::PermissionViolation {
                address: cursor,
                required: if write { "write" } else { "read" },
            });
        }
        let take = (region.end().min(end) - cursor) as usize;
        for step in 0..take {
            out.push((index, (cursor - region.base) as usize + step));
        }
        cursor += take as u64;
    }
    Ok(out)
}

fn read_model(regions: &[Region], address: u64) -> Result<u64, MemoryError> {
    let resolved = pieces(regions, address, 8, false)?;
    let bytes: [u8; 8] = resolved
        .iter()
        .map(|&(index, offset)| regions[index].bytes[offset])
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    Ok(u64::from_le_bytes(bytes))
}

fn write_model(regions: &mut [Region], address: u64, value: u64) -> Result<(), MemoryError> {
    let resolved = pieces(regions, address, 8, true)?;
    for (&(index, offset), byte) in resolved.iter().zip(value.to_le_bytes()) {
        regions[index].bytes[offset] = byte;
    }
    Ok(())
}

/// Map one region with a position-dependent pattern and extend the model.
fn map(
    memory: &mut GuestMemory,
    regions: &mut Vec<Region>,
    base: u64,
    size: usize,
    permissions: MemoryPermissions,
) {
    let bytes: Vec<u8> = (0..size)
        .map(|i| (base.wrapping_add(i as u64) as u8) ^ 0x5a)
        .collect();
    memory
        .map_region_with_data(base, size, permissions, &bytes)
        .unwrap();
    regions.push(Region {
        base,
        bytes,
        readable: permissions.read,
        writable: permissions.write,
    });
    regions.sort_by_key(|region| region.base);
}

fn probe(memory: &mut GuestMemory, regions: &mut [Region], address: u64, value: u64) {
    assert_eq!(
        memory.read_u64(address),
        read_model(regions, address),
        "read {address:#x}"
    );
    assert_eq!(
        memory.write_u64(address, value),
        write_model(regions, address, value),
        "write {address:#x}"
    );
    assert_eq!(
        memory.read_u64(address),
        read_model(regions, address),
        "read back {address:#x}"
    );
}

/// Latch the opt-in radix path for this process. This binary has one test,
/// which holds the lock, so no other thread observes the environment change.
fn enable_radix() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    let guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: the single test in this integration binary holds SERIAL, and
    // the radix flag is read once, after this store, when the test first
    // touches guest memory.
    unsafe { std::env::set_var("XENORA_FASTMEM", "1") };
    guard
}

#[test]
fn fastmem_radix_reference() {
    let _serial = enable_radix();
    let mut memory = GuestMemory::new();
    let mut regions = Vec::new();
    // More than the four-region front scan, so lookups reach the radix path.
    map(
        &mut memory,
        &mut regions,
        0x10_0000,
        3 * PAGE as usize,
        MemoryPermissions::READ_WRITE,
    );
    map(
        &mut memory,
        &mut regions,
        0x20_0000,
        PAGE as usize + 100,
        MemoryPermissions::READ_WRITE,
    );
    map(
        &mut memory,
        &mut regions,
        0x21_0000,
        2 * PAGE as usize,
        MemoryPermissions::READ_ONLY,
    );
    map(
        &mut memory,
        &mut regions,
        0x30_0000,
        PAGE as usize,
        MemoryPermissions::NO_ACCESS,
    );
    map(
        &mut memory,
        &mut regions,
        0x40_0000,
        PAGE as usize,
        MemoryPermissions::READ_WRITE,
    );
    // At and above the 40-bit window: radix_search must defer to exact search.
    map(
        &mut memory,
        &mut regions,
        WINDOW,
        PAGE as usize,
        MemoryPermissions::READ_WRITE,
    );
    map(
        &mut memory,
        &mut regions,
        WINDOW + PAGE,
        2 * PAGE as usize,
        MemoryPermissions::READ_WRITE,
    );

    let mut addresses = vec![
        0,
        0xf_ffff,
        WINDOW - 1,
        WINDOW,
        WINDOW + 1,
        u64::MAX,
        u64::MAX - 8,
    ];
    for region in &regions {
        for delta in [
            0,
            1,
            PAGE - 1,
            PAGE,
            region.bytes.len() as u64 - 1,
            region.bytes.len() as u64,
        ] {
            addresses.push(region.base.wrapping_add(delta));
        }
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..2048 {
        addresses.push(next() % (1 << 41));
    }
    for (round, &address) in addresses.iter().enumerate() {
        probe(&mut memory, &mut regions, address, next() ^ round as u64);
    }

    // Every worker thread starts with an empty radix table, so concurrent
    // readers cover independent per-thread fills over the same table.
    let mut shared = GuestMemory::new();
    let mut layout = Vec::new();
    for i in 0..8 {
        map(
            &mut shared,
            &mut layout,
            0x100_0000 + i * PAGE,
            PAGE as usize,
            MemoryPermissions::READ_WRITE,
        );
    }
    map(
        &mut shared,
        &mut layout,
        WINDOW,
        PAGE as usize,
        MemoryPermissions::READ_WRITE,
    );
    let mut trace = Vec::new();
    for region in &layout {
        for word in (0..region.bytes.len() as u64 - 7).step_by(8) {
            let address = region.base + word;
            trace.push((address, read_model(&layout, address).unwrap()));
        }
    }
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..4 {
                    for &(address, expected) in &trace {
                        assert_eq!(shared.read_u64(address), Ok(expected), "{address:#x}");
                    }
                }
            });
        }
    });
}
