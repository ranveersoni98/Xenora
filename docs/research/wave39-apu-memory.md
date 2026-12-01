# Wave 39: experimental AcpHal memory subset

Six partial native-name registrations, backed by guest memory, not host pointer exposure.
Public Microsoft DirectXTK12 Audio/SoundEffect.cpp, WaveBankReader.cpp and
SoundStreamInstance.cpp show HRESULT ApuAlloc(out, nullptr, bytes, alignment)
and ApuFree(pointer). The other four signatures are working hypotheses based
on public compatibility-project reports, not verified Xbox ABI contracts.

The two-size ApuCreateHeap model records logical limits; only the first (cached)
budget is usable. Committed live allocations are capped at 32 MiB and 256 blocks.
The device address space is synthetic, monotonic and bounded to 32 bits. Address
queries preserve interior offsets and reject freed or out-of-range allocations.
No physical-output ABI, noncached allocations, flags, SHAPE layout, actual APU
or native hardware/audio output is supported. The public four-argument caller
is the tested subset; additional arguments are not interpreted. No claim of
commercial executable boot or full native conformance. No proprietary artifacts.

Evidence:
- https://github.com/microsoft/DirectXTK12/blob/main/Audio/SoundEffect.cpp
- https://github.com/microsoft/DirectXTK12/blob/main/Audio/WaveBankReader.cpp
- https://github.com/xcl-dev/xcl/issues/260 (third-party two-size heap report)
- https://gf.openbay.app/R0Y00/Xbox2Windows/issues/864 (third-party address hypotheses)

AcpHalCreate, AcpHalAllocateShapeContexts and AcpHalReleaseShapeContexts remain
unregistered until object and buffer contracts are established.
