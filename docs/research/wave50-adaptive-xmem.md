# Wave 50 — configurable XMem software backing

This experimental CPU-memory model accepts a second observed reserve/commit
flag tuple (0x20003000, 0x283, 0x2404). It does not establish actual Xbox
cache modes, hardware page sizes, physical aliases or Metal synchronization.
Unknown flag tuples still refuse. Guest commitment lengths may now be 64 KiB
multiples; bases remain 2 MiB aligned. Existing aperture and overlap checks
still apply. This is a model choice, not a verified native alignment rule.

The default logical commitment cap is 16 GiB, regardless of host memory size.
`XENORA_XMEM_LOGICAL_MIB` accepts 64–65536 MiB, constrained by available aperture.
The resident page-payload default on macOS is one quarter of physical RAM,
clamped to 256 MiB–8 GiB; other platforms default to 1 GiB.
`XENORA_XMEM_RESIDENT_MIB` accepts 16–32768 MiB, capped by logical commitment.
Invalid values use defaults. Limits are sampled once per address space. These
are not total process RSS limits: dense allocations, allocator metadata,
clones, other processes and GPU allocations are additional. No swap or
live memory-pressure reclamation is implemented. Zero writes avoid creating
pages; complete zero pages reclaim payload storage. Preflight checks reject a
write that would exceed the resident page budget before copying any bytes;
page reclamation within that same write is conservatively not credited.
`XENORA_MEMORY_TRACE=1` reports logical and resident payload bytes after each
supported commit request. Regressions use original synthetic guests and direct
memory model tests. No commercial-title compatibility is established.
