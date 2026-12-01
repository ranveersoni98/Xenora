# Wave 48: experimental guest GPU virtual address reservation

## Evidence and scope

The public reports below describe a 32-byte configuration argument, a DWORD
sample at offset 4 and two large uncommitted reservation calls. They are
community observations, not an official console SDK contract. No proprietary
headers, code, binaries or media are included or required.

- https://github.com/R0Y00/Xbox2Windows/issues/874 (observed call shapes and
  unresolved mapping semantics)
- https://victory.alxr.eu/git/levraipumba/victory-launcher/src/commit/f593600d8508eadf722279a441818bff8ae9cd64/victory/crates/victory-gpu/src/device.rs
  (independently reported output field offsets)

## Xenora policy

Preserve the Wave 42 XVM1 fixture contract unchanged. For an untagged 32-byte
configuration, accept zero flags and preserved-memory input and count 3 or 4.
Ignore C-struct padding. Return inclusive bounds of a Xenora-defined guest-only
64 GiB aperture at [64 GiB,128 GiB). Record configuration in GuestMemory,
reject a different count after configuration and leave input fields untouched.
Count limits per reservation to 16 or 24 GiB respectively; this is a bounded
policy based on observed sizes, not an interpretation of hardware page tables.

XMemVirtualAlloc supports null requested address, reserve-only observed type
0x20402000 and the opaque attribute pairs (0x21,4) or (3,0x801). Other forms
still refuse. The logical reservation must be aligned to 64 KiB, nonempty,
within the aperture, and collision-free. Allocation failure returns null.
There are at most 32 reservations. Reserve operations allocate only interval
metadata, and reads/writes in uncommitted spans remain faults. Ordinary
allocation placement, heap growth and module placement respect sparse spans.
The private ReleaseSparseReservation fixture export releases exact reservation
bases; native release ABI is not inferred.

No physical pages, shared CPU/GPU aliases, Metal resources, native GPU page
tables, native device creation or console device vtables are implemented here.
This is a software reservation model, not proof of commercial compatibility.
The subsequent physical page pool and Metal resource mapping need their own
verified contracts. Do not advertise this aperture as a real GPU VA range.

Tests: independent unit tests for allocation limits and collision/cleanup,
plus an original guest import regression including output canary and exhaustion.
