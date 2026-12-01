# Wave 42: GameInput ordinal and D3D12 device fixture

GameInput ordinal 1 aliases the existing named factory and shares its state.
Windows public export inventories identify ordinal 1 as GameInputCreate:
https://strontic.github.io/xcyclopedia/library/GameInput.dll-5EEEAFB2E68864EDD6A5EA974F73FD13.html
The Xbox mapping is an experimental compatibility assumption, not a verified
console export table. The existing empty-device v0 implementation is unchanged.

Microsoft's public GDK sample demonstrates the four-argument device factory:
https://github.com/microsoft/Xbox-GDK-Samples/blob/main/Samples/Live/InGameStore/DeviceResources.cpp
The actual console virtual-memory and device layouts are not established.
Both new native-name registrations therefore require original fixture tags.
XVM1 is a 24-byte little-endian descriptor: u32 tag, u32 zero, u64 aligned
base, u64 aligned length. Each fixture device reserves one 64 KiB logical VA
slot; this is bookkeeping only, not a mapped hardware GPU address. XVD1 is
an 8-byte descriptor: u32 tag, u32 zero. Only null adapter and IUnknown are
accepted. Device objects own real Xenora graphics-runtime handles and expose
an IUnknown vtable plus explicit private GetGraphicsHandle and GetLogicalVa
queries. No ID3D12Device or Xbox vtable is advertised. Callers must destroy
any graphics child objects before final Release. Untagged native requests
return E_NOTIMPL. Do not count these partial registrations as console execution
compatibility. No GPU submission or hardware VM configuration is claimed.
