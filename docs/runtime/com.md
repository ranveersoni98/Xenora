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

`CoRegisterPSClsid` records an explicit IID-to-proxy/stub-CLSID mapping in the
current guest process state. The table is bounded to 1,024 distinct IIDs and is
independent of apartment initialization. Microsoft documentation does not
describe repeated registration; Xenora deterministically replaces the prior
mapping for the same IID. There is no proxy/stub revocation API in the public
contract, and the table is dropped with the session. `CoGetPSClsid` answers
only from this explicit process-local table. It returns `REGDB_E_IIDNOTREG`
and a zero CLSID when no mapping exists. Host-registry and type-library lookup
remain unsupported, and registering a mapping does not by itself implement
cross-apartment, cross-process or wire marshaling.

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

## Xenora wire value codec

`crates/loader/src/com_wire.rs` defines version 1 of a bounded value codec for
future local COM remoting. It encodes an ordered sequence of directional
parameters containing HRESULT bit patterns, signed and unsigned 32/64-bit
integers, raw 16-byte GUID representations, byte arrays, integer arrays and
Unicode strings as UTF-16LE. One structured call record may contain at most 64 parameters; the
encoded record is limited to 1 MiB, arrays to 64 KiB each and strings to
64 KiB of UTF-16 data. Direction bytes distinguish input, output and
input/output parameters. An output-only request carries the interface-defined
zero or empty placeholder of the same type.

The codec validates magic, version, reserved fields, fixed scalar widths,
array element alignment, UTF-16 correctness, parameter count, dynamic lengths
and trailing input before allocating or copying a bounded payload. Raw host
pointers, object references and interface references have no representation in
its value types. This prevents them from entering wire data by construction;
it does not by itself enforce the correctness of a future interface schema.

This format is Xenora-defined. It is not Microsoft NDR and does not encode
OBJREF, ORPC, COM object identity or interface pointers. It is also separate
from the branch's bounded integer-only `NdrClientCall3` path, which interprets
a narrow public NDR32 metadata subset for explicitly provisioned local fixture
endpoints. The wire value codec does not replace that Microsoft-format work.
No COM method dispatcher, proxy/stub, apartment integration or Gaming Runtime
contract uses it yet.

## Local remoting transport core

`crates/loader/src/com_rpc.rs` is an internal host transport foundation for
future COM remoting. It frames requests, responses, cancellation and shutdown
over explicitly established Unix-domain stream pairs. Version-1 frames carry a
frame kind, call identifier, random 128-bit session identifier and bounded
payload length. The default payload bound is 64 KiB; a configuration may raise
it only to 1 MiB. Server admission, queued plus executing calls and worker
threads are bounded. Client timeouts transmit cooperative cancellation, while
server shutdown marks active calls cancelled and then sends an explicit
shutdown frame.

Malformed versions, flags, frame kinds, session identifiers, reserved or
duplicate call identifiers, and oversized frames terminate the affected local
connection. The implementation does not open a TCP listener or any other
network listener. It is not Microsoft RPC and does not parse or produce
OBJREF, ORPC or NDR data. No COM activation path, apartment dispatcher,
proxy/stub implementation or Gaming Runtime interface uses this transport yet.

Public contracts: [COM apartments](https://learn.microsoft.com/en-us/windows/win32/com/processes--threads--and-apartments),
[COM initialization](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex),
[class activation](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cocreateinstance),
[GUID parsing](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-clsidfromstring),
[server locking](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nf-unknwn-iclassfactory-lockserver),
[unload eligibility](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-dllcanunloadnow),
and [variant clearing](https://learn.microsoft.com/en-us/windows/win32/api/propidl/nf-propidl-propvariantclear).
See the [generated service table](services.md) for registered aliases and
individual limits.
