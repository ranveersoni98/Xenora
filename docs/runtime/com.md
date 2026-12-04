# COM base services

Xenora's Component Object Model (COM) compatibility is partial. Import
resolution does not mean a COM class or interface is implemented. The normal
runtime supports local activation of `MMDeviceEnumerator` for the bounded
[WASAPI render client](xaudio2.md#wasapi-shared-render-client). An opt-in
fixture registry supplies two original synthetic classes with class-specific
interfaces and factories. The same opt-in extension supplies bounded Windows
Runtime and OLE Automation fixtures in private import namespaces. General guest class registration, system
class discovery, general proxy marshaling and remote activation remain unsupported.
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

An explicitly admitted authored local value server can also use the bounded
Unix socket transport. The host registers one original class, interface and
proxy/stub class identifier before guest execution. Activation checks the
process-local proxy/stub mapping and creates a guest-backed proxy with an
`IUnknown` identity, `IClassFactory` methods and an original
`Invoke(UINT32, UINT32*)` method. Invocation transfers typed scalar values
through Xenora's wire codec and returns the server's HRESULT. The proxy checks
its apartment, counts local references, releases its remote object at zero or
after the owning apartment's final uninitialization or final MTA usage-cookie
release, and returns a
disconnection error after server shutdown. A bounded caller timeout
is configurable. The original x86-64 test program calls `Invoke` through the
guest vtable using the Win64 calling convention. This is a deliberately narrow
authored interface, not an implementation of Microsoft ORPC, NDR, arbitrary
COM interfaces, class discovery or the observed Gaming Services classes.

`CoGetCurrentProcess` returns Xenora's stable guest thread identity. Xenora
never reuses thread IDs, so the value satisfies the API's no-reuse purpose
without modelling RPCSS; it is not a process-wide or cross-machine identity.

`CoSwitchCallContext` stores a borrowed per-membership call-context pointer
without adding a reference, as documented for custom marshalers, and returns
the previous pointer. Xenora deliberately validates a non-null replacement as
either a typed host object or executable guest `IUnknown` implementation; that
validation is a Xenora safety policy, not proof of authentication. The state
is discarded with the apartment membership. `CoGetCallContext` writes null
before querying the current context. Typed host objects use Xenora's interface
lookup and reference rules, while guest-owned objects enter their real guest
`QueryInterface` implementation through the callback task machinery. Xenora
provides no default COM+ security call context, no DCOM authentication or
impersonation token, and no outbound remote call context.

The process-local object extension implements bounded normal in-process
marshal records for Xenora-owned objects. Those records are not Microsoft
OBJREF, ORPC or NDR data and do not create remote-process connections.
`CoDisconnectObject` requires an initialized COM thread, a zero reserved value
and a recognized Xenora-owned object. Because the current implementation has no
remote-process connections at all, deleting that empty connection set is a
vacuously successful no-op and returns `S_OK`; it does not invalidate in-process
marshal records, invoke a custom or standard `IMarshal`, or claim that any
remote client was disconnected. Foreign or provider-owned objects are rejected
because Xenora cannot inspect their private IPC state. This service must be
revisited when real remote object connections exist.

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

## Unresolved Gaming Services activation evidence

Two activations remain research questions rather than implemented contracts. The
first requests CLSID `42A916AC-911D-47DB-8676-8862EC17CC54` with IID
`EF8615E3-B070-48DE-B115-302FF9A8A1B8` in context `CLSCTX_LOCAL_SERVER` (`0x4`).
The second requests CLSID `834366DA-2D43-4FE3-8DCD-42FF2274BD0D` with IID
`D8ADEEB3-9E06-4568-A634-D5E8DD1843EE`; public traces show context `0x5`.
In a manually supplied Phoenix XXVII startup trace, both requests return
`REGDB_E_CLASSNOTREG` (`0x80040154`). After the last request, the guest raises
`INT3` at `0x155a91c21`; its structured exception path ends with guest exit
`0x80000003` after 186,305,565 instructions, the same count as the prior
checkpoint. This is a local trace observation, not proof that either COM result
caused the breakpoint or that initialization succeeded. The opt-in
`XENORA_FAULT_TRACE` diagnostic now records general registers, tracked flags
and four checked stack words at a fault without changing exception dispatch.
Public traces from Minecraft and Forza running under Proton show the same
class-registration failures. Public DCOM reports associate the second class with
the `GamingServices` service, and a public behavioral capture shows Gaming
Services registering COM metadata. Those observations corroborate the provider
identity but are not interface contracts.

The public `Microsoft.GDK.Windows 2610.0.9661` NuGet package contains all four
GUIDs in both x64 and ARM64 `xgameruntime.dll` binaries. The inspected x64 DLL
has SHA-256 `7852dfd8dae0d74d82419a9740af7996725dd8cc2aee0d32ba7e145e8dcb0ac3`
and size 4,671,944 bytes. Its debug directory names `xgameruntime.pdb` with PDB
GUID `{DC25A044-ABBA-32F6-CA0D-BEBD5AF03EAA}` and age 1, the age used in the
public symbol-server key. The PDB container's separate MSF header reports age 3.
The matching PDB was publicly available from Microsoft's public symbol server;
the inspected copy has SHA-256 `172fbaee243c44ea81905661a85f3dc4033de1d01fa60c2ae629ced97b4a33bb`
and size 12,734,464 bytes. That PDB is stripped: public/global symbols remain,
but the type records needed to reconstruct interface inheritance, vtables,
method parameters or ownership are absent. The facts below therefore come only
from public symbols, exact x64 unwind-table function boundaries, exact
import-table entries and direct call-site behavior in this one public x64 build.

### Telemetry activation evidence

For the second pair, the PDB contains the public symbol

`?MakeAndInitializeTelemetryService@@YAJPEAPEAUIGameCoreTelemetryService_V1@@@Z`,

which demangles to `long __cdecl MakeAndInitializeTelemetryService(struct
IGameCoreTelemetryService_V1 **)`. In the x64 DLL this function passes the
second CLSID constant, a null outer object, the hard-coded context
`CLSCTX_LOCAL_SERVER` (`0x4`) and the second IID constant to the exact import
slot for `CoCreateInstance`. This is direct evidence that this build requests
the second IID for an object the client factory exposes as
`IGameCoreTelemetryService_V1`. The factory zeroes its output before
activation. On success it performs one `AddRef`/`Release` pair around the
transfer so the caller receives the same activated object with a net owned
reference; it does not cache the object in this build.

The function exactly identified by the public symbol `QueryApiService` compares
a caller-supplied class GUID with the second CLSID, invokes this factory into a
stack-local object pointer, and then invokes vtable slot zero (`QueryInterface`)
on the created object with the caller-requested IID and output pointer. The
local factory reference is released after the query. This path therefore creates
a new activated telemetry object for each such request rather than returning a
process-global singleton. Neither fact reveals the interface's non-`IUnknown`
methods.

A separate public symbol demangles to `public: static long __cdecl
GRTSTelemetry::IsWinExtSupported(unsigned char, unsigned char *)`. The unwind
table confirms that this exact function passes the same second CLSID/IID pair
to `CoCreateInstance` with context `0x5`, matching the externally observed
context. Before that activation it acquires the exact `CoIncrementMTAUsage`
import, and its normal cleanup releases the returned cookie through
`CoDecrementMTAUsage`; this is a different COM initialization mechanism from
the GameWnf helper's direct `CoInitializeEx` call. On successful activation it
invokes the first non-`IUnknown` vtable slot (offset `0x18`) with one output
pointer whose value is subsequently read as a byte, then releases the activated
object. This directly establishes the shape of that call path and strongly
associates it with the wrapper's capability query. The function also contains
process-global byte/tick-count state using `GetTickCount64`, so activation is
not necessarily repeated for every wrapper call, but this record does not
interpret that larger cache state machine as a contract. The public PDB does
not establish the COM method's own name.

The neighboring public symbol `public: static long __cdecl
GRTSTelemetry::IsOptionalTelemetryConsented(unsigned char, unsigned char *)`
uses different CLSID/IID constants (`D529741A-1BF1-4D1E-9976-35089622E758` and
`0B505C36-F289-43C1-8739-2D9E89B05533` in this build). It must not be confused
with the critical unresolved activation pair.

### GameWnf activation evidence

For the first pair, the PDB contains public symbols or template instantiations
named `RegisterWnfClient`, `TerminateWnfClient`, `GameWnfState`,
`IGameWnfClient` and `IGameWnfServer`. Embedded object paths place them in the
GameWnf static-library sources. The x64 unwind table confirms that
`InitializeApiServiceSingletons` is the exact containing function which passes
the first CLSID constant to `RegisterWnfClient`. `RegisterWnfClient` is a
process-wide one-shot registration in this build: under a critical section it
requires the stored class GUID still to be `GUID_NULL`; any nonzero stored GUID
produces `0x800704DA` without first comparing that stored GUID with the new
request, so the evidence does not distinguish a repeated registration from a
different one. A caller-supplied `GUID_NULL` is rejected with `E_INVALIDARG`.
After successful initialization the requested CLSID is copied into that global
state.

The activation helper calls the exact `CoInitializeEx` import with a null
reserved pointer and `dwCoInit` zero (`COINIT_MULTITHREADED`)
before requesting the caller-supplied class with context `CLSCTX_LOCAL_SERVER` (`0x4`) and the first
IID constant through the exact `CoCreateInstance` import. It explicitly accepts
`RPC_E_CHANGED_MODE` as usable for the activation attempt. The normal cleanup
path tests the value retained from initialization and calls `CoUninitialize` only when that
value is non-negative; consequently the negative `RPC_E_CHANGED_MODE` result is
not balanced there. This is direct behavior of this client
build, not a public initialization contract for callers.

On successful activation, the helper calls the first non-`IUnknown` vtable slot
of the activated object with one output pointer, producing a second object or
interface pointer. It calls the first non-`IUnknown` slot of that second object
with another output pointer. The second output is passed as the first argument
to `WindowsGetStringRawBuffer` with a null length output, treating it as an
HSTRING in this build. The resulting buffer is the name argument to
`OpenEventW` with `SYNCHRONIZE` access and a false inherit-handle flag. The
helper then creates a threadpool wait with the internal callback at x64 VA
`0x18001aee0` and registers the opened event through `SetThreadpoolWait`. This
is direct evidence that the first activation participates in a GameWnf client
notification/synchronization path. It does not prove which of `IGameWnfServer`
or `IGameWnfClient` is the first IID, nor the names or full signatures of either
vtable method.

The unwind table also identifies `TerminateWnfClient` exactly. Its only visible
direct caller in this DLL is inside the exact unwind range of
`UninitializeApiServiceSingletons`. Termination first replaces any existing
threadpool wait registration with `SetThreadpoolWait(wait, NULL, NULL)`, waits
for callbacks with `WaitForThreadpoolWaitCallbacks(wait, TRUE)` and closes the
wait object. It closes the stored event handle with `CloseHandle`; both cleanup
paths preserve and restore the last-error value. If a subsequent internal
cleanup helper reports success, the stored class GUID is reset to `GUID_NULL`
and the function returns true; otherwise it returns false. These are observable
client lifetime behaviors, not evidence of any server interface method.

### Remaining unknowns

No public GDK headers or public `microsoft/GDK` repository source inspected for
this record contain these four critical GUIDs, interface declarations,
inheritance, method signatures, parameter ownership, marshaling rules or
runtime-version requirements. The stripped PDB confirms several internal names
and the call shapes above, but does not provide enough type information to build
a compatible interface or proxy/stub. Xenora must therefore keep both
activations unimplemented rather than register a dummy provider, fabricate
entitlement, telemetry or notification behavior, or invent method contracts.
Further research requires licensed development materials or other legitimately
accessible primary metadata.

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
[object disconnection](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-codisconnectobject),
[unload eligibility](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-dllcanunloadnow),
and [variant clearing](https://learn.microsoft.com/en-us/windows/win32/api/propidl/nf-propidl-propvariantclear).
See the [generated service table](services.md) for registered aliases and
individual limits.
