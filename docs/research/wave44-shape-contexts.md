# Wave 44: SHAPE context fixture lifecycle

The AcpHal documentation is authorization restricted:
https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/audio/acphal/functions/acphalreleaseshapecontexts

The three native-name registrations are partial and intentionally reachable only
through an original, tagged fixture protocol. No native SDK layout or signature
is claimed. All fixture calls return HRESULT; ordinary native create requests
fail before output writes. The existing Wave 39 allocator is shared unchanged
at its external ABI; its internal allocate helper now returns the allocated base.

- AcpHalCreate(tag=0x31504148534f4e58, maximum_contexts, out_handle, reserved=0)
- AcpHalAllocateShapeContexts(handle, count, out_virtual_pointer)
- AcpHalReleaseShapeContexts(handle, virtual_pointer, exact_count)
- xenora_shape_fixture.dll!DestroyShapeHal(handle)

Configure Wave 39's APU heap first. At most eight HALs, each with at most 128
live contexts. Each fixture context occupies 64 bytes, aligned to 64; this is
an original fixture layout, not a claim about real SHAPE records. Allocations
share the cached heap quota, 32 MiB live cap, device address mapping and block
limit. Releases require the matching owner, base and count. Generic ApuFree
rejects shape-owned allocations. Destroy refuses live allocations. The private
cleanup export is explicitly not a claimed Xbox export. Failed operations do
not publish successful handles or update context ownership.

No XMA decoder, hardware SHAPE processing, native HAL vtable, device submission,
or retail ABI conformance. Registry coverage is not guest execution evidence.
