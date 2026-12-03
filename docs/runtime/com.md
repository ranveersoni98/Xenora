# COM base services

Xenora's Component Object Model (COM) compatibility is partial. Import
resolution does not mean a COM class or interface is implemented. The normal
runtime supports local activation of `MMDeviceEnumerator` for the bounded
[WASAPI render client](xaudio2.md#wasapi-shared-render-client). An opt-in
fixture registry supplies two original synthetic classes with class-specific
interfaces and factories. The same opt-in extension supplies bounded Windows
Runtime and OLE Automation fixtures in private import namespaces. General guest class registration, system
class discovery, proxy marshaling and remote activation remain unsupported.
See the [COM extension contract](../../fixtures/pe/com-extensions/README.md)
for the explicit session registration and supported limits. No Xbox or Windows
hardware behavior has been independently verified.

`CoInitialize` and `CoInitializeEx` record a calling thread's selected apartment
model and count successful initializations. `CoUninitialize` balances them.
Each STA has a distinct generation, while initialized MTA members share one
generation until the last member leaves. A newly admitted thread receives a
unique membership token even when rejoining a live MTA. The scheduler discards
thread membership on retirement. For WASAPI, it also releases an outstanding
render packet owned by the retiring thread.

Opt-in COM objects and factories use the caller's apartment identity. An
uninitialized caller of a live synthetic object's HRESULT method receives
`CO_E_NOTINITIALIZED`, and a direct call from another apartment receives
`RPC_E_WRONG_THREAD`. Reference-count methods without an HRESULT refuse invalid
calls. The fixture releases abandoned objects on explicit final uninitialization
of their apartment, or on the next fixture call following thread retirement.
WinRT
shares the underlying COM apartment identity and also tracks successful
`RoInitialize` calls on each member. A balanced COM-only MTA member can keep
that apartment alive, while WinRT calls require a successful Ro initialization.
The fixture preserves the underlying COM HRESULT for mixed initialization;
public documentation does not establish the exact first Ro result after a
matching Co-only initialization. These are bounded guest lifetime policies. General STA message dispatch and
proxy marshaling remain separate work.

`CoCreateInstance` activates the bounded WASAPI endpoint enumerator or an
explicitly enabled synthetic class, and reports uninitialized-thread or
class-not-registered errors as applicable. Local `CoGetClassObject` supports the
synthetic class factories. `CoCreateInstanceEx` accepts at most 64 local
`MULTI_QI` entries for the opt-in classes and reports an unregistered class. Xenora rejects nonzero server information and larger requests as
unsupported. Its choice to leave the result array unchanged after class lookup
fails is a Xenora policy: Windows behavior for that case is not established.

`CoCreateGuid` produces a random version-4 GUID. `StringFromGUID2`,
`CLSIDFromString` and `IIDFromString` support GUID text and null input as
specified in their service entries. Programmatic identifier (ProgID) lookup is
not supported. The task allocator uses a separate bounded guest heap.
`PropVariantClear` handles value types and task-allocated narrow and wide
strings, GUIDs (`VT_CLSID`), and binary blobs (`VT_BLOB`). It releases the
owned task allocation and zeros the Win64 descriptor. Xenora rejects a
descriptor that overlaps its own allocation with `E_INVALIDARG`, before
changing either. Arrays, vectors, by-reference values, BSTRs and interface
references remain unsupported.
The ordinary registry supplies bounded WinRT activation, HSTRING, BSTR and
scalar VARIANT operations as described in [Windows platform infrastructure](windows-platform-infrastructure.md).
The explicit fixture registration supplies independent synthetic implementations
including one-dimensional SAFEARRAY operations. General COM cross-apartment
dispatch remains tracked in #2385.

Original C fixtures exercise the partial services, thread retirement and the
opt-in host factory through translated guest code. The synthetic factory
supports `IUnknown` and `IClassFactory` query, reference counts and creation.
`IClassFactory::LockServer` counts nested locks separately from interface
references. An unmatched unlock returns `E_UNEXPECTED` in this fixture.
The synthetic module's `DllCanUnloadNow` returns `S_OK` after the last
lock and the last live factory or object are gone. While either is present it
returns `S_FALSE`. The query only reports eligibility. The fixture remains
opt-in, and it performs no DLL unloading.
A fresh guest session starts with no locks or live objects. Original C++ fixtures
exercise virtual calls and reference counts, independent STA lifetimes, same-MTA
reference transfer, direct wrong-apartment refusal, and shared COM/WinRT MTA
membership through the scheduled ARM64 guest path. Maintainer acceptance and
comparison with Windows hardware remain pending.
Rebuild or compare the compiled fixtures with the four `build-com-*.sh` scripts
in `fixtures/pe`; run `cargo test --locked -p xenora-loader --test guest_com`
to execute them. Run `cargo test --locked -p xenora-loader --test guest_com_extensions`
for the extended original C++ programs. The factory build accepts `LLD_LINK` to select another
ARM64 `lld-link`, such as the wrapper bundled with Rust.

## Unresolved Gaming Services activation evidence

Two activations remain research questions rather than implemented contracts. The
first requests CLSID `42A916AC-911D-47DB-8676-8862EC17CC54` with IID
`EF8615E3-B070-48DE-B115-302FF9A8A1B8` in context `CLSCTX_LOCAL_SERVER` (`0x4`).
The second requests CLSID `834366DA-2D43-4FE3-8DCD-42FF2274BD0D` with IID
`D8ADEEB3-9E06-4568-A634-D5E8DD1843EE` in context `0x5`. Public traces from
Minecraft and Forza running under Proton show the same class-registration
failures. Public DCOM reports associate the second class with the
`GamingServices` service, and a public behavioral capture shows Gaming Services
registering COM metadata. Those observations corroborate the provider identity
but are not interface contracts.

The public `Microsoft.GDK.Windows 2610.0.9661` NuGet package contains all four
GUIDs in both x64 and ARM64 `xgameruntime.dll` binaries. The second CLSID/IID
pair also appears contiguously in the public `Microsoft.GDK.Core`
`xgamesaveutil.exe`. Nearby embedded source paths in `xgameruntime.dll` include
`gamecore/grts/runtime/shared/grtstelemetry/lib/grtstelemetry.cpp` and
`telemetryservice.cpp`; telemetry-related strings include
`GetTokenForExternalTelemetry` and
`Microsoft.Gaming.GRTS.InitTelemetryUploaderDetector`. This is binary-metadata
evidence consistent with a private GRTS telemetry activation. It is not a public
API contract. The first IID appears near a `gamewnf.cpp` path, which is only a
weak proximity hint.

No public GDK headers or public `microsoft/GDK` repository source inspected for
this record contain these four GUIDs, interface names, inheritance, method
signatures, parameter ownership, marshaling rules or runtime-version requirements.
Xenora must therefore keep both activations unimplemented rather than register a
dummy provider, fabricate entitlement or telemetry behavior, or invent method
contracts. Further research requires licensed development materials or other
legitimately accessible primary metadata.

Public contracts: [COM apartments](https://learn.microsoft.com/en-us/windows/win32/com/processes--threads--and-apartments),
[COM initialization](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex),
[class activation](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cocreateinstance),
[GUID parsing](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-clsidfromstring),
[server locking](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nf-unknwn-iclassfactory-lockserver),
[unload eligibility](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-dllcanunloadnow),
and [variant clearing](https://learn.microsoft.com/en-us/windows/win32/api/propidl/nf-propidl-propvariantclear).
See the [generated service table](services.md) for registered aliases and
individual limits.
