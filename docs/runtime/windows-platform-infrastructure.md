# Windows platform infrastructure

Xenora has a bounded Rust implementation of several Windows Runtime, COM, CNG,
networking, eventing and OLE Automation infrastructure families. These services
implement their documented guest ABI in the synthetic process. They do not make
Windows itself, Xbox OS services, external network routes, ETW controller
sessions or arbitrary platform classes available.

## WinRT HSTRINGs

The HSTRING surface covers creation, fast-pass references, deletion,
duplication, length and raw-buffer queries, emptiness and embedded-NUL checks,
ordinal comparison, concatenation, suffix/ranged substrings, exact-sequence
replacement, preallocated buffers, promotion and both trim operations. Strings and buffers live in guest memory owned by Xenora.
NULL represents the empty string, fast-pass references do not take ownership,
and promotion enforces the contracted terminator and length. Regression tests
cover embedded NULs, reference lifetime, malformed buffers, failed promotion
cleanup and deterministic deletion.

## COM object infrastructure

`CreateStreamOnHGlobal` returns a real guest-callable COM object with a vtable,
reference counting, read/write/seek/stat behavior and deterministic backing-store
release. Xenora can marshal supported in-process objects by writing a bounded
in-process record to the stream, reports that record's size through
`CoGetMarshalSizeMax`, and can unmarshal the record only while the
target object remains valid. Agile references use the documented
`IAgileReference` interface identity and hold and release their target.
The free-threaded marshaler is a real object, but cross-apartment and wire
marshaling remain unsupported. `CoWaitForMultipleHandles` currently handles
the same object families as Xenora's wait service and returns documented
HRESULT/index results rather than the kernel32 last-error contract.

The implementation deliberately rejects foreign object pointers instead of
inventing ownership or marshaling behavior for them.

## WinRT activation and restricted errors

WinRT initialization tracks per-thread single-threaded and multithreaded model
selection. Xenora explicitly registers only `Windows.Storage.Streams.Buffer`;
other class names fail with class-not-registered rather than fabricated
activation. Buffer has no zero-argument constructor, so `RoActivateInstance`
and `IActivationFactory::ActivateInstance` return `E_NOTIMPL`. Requesting
`IBufferFactory` yields a parameterized factory whose `Create(capacity)` method
constructs a real buffer with backing memory, capacity and length behavior.
Factories and buffers implement the correct WinRT vtable layout with
IInspectable slots 3-5. Interface-ID arrays use COM task memory. Factory
objects expose distinct `IActivationFactory` and `IBufferFactory` interface
views with a shared object lifetime, stable IUnknown identity and cross-interface
QueryInterface behavior. Buffers likewise expose a distinct `IBufferByteAccess`
view whose `Buffer` method returns the backing bytes, including for capacity zero.
Agile objects expose the correct marker IID, and agile references use the
distinct documented `IAgileReference` IID. `RoGetBufferMarshaler` returns an
owned object whose IMarshal methods explicitly fail because wire marshaling is
outside the current machine model.

Restricted error origination stores bounded UTF-16 diagnostic text per thread.
`GetRestrictedErrorInfo` transfers and clears it as a real COM object whose
`GetErrorDetails` returns owned BSTRs. `SetRestrictedErrorInfo` accepts only
Xenora's system error objects. Matching lookup is limited to the current
thread; cross-thread logical-context lookup and global error-handler delivery
are absent.

## CNG hashing

CNG algorithm-provider and hash handles cover MD5, SHA1, SHA256, SHA384 and
SHA512 through established RustCrypto digest implementations. Providers opened
with the documented HMAC flag implement RFC 2104 keyed hashing over the same
algorithms. Hashing supports incremental input, object memory supplied by the
caller or runtime, reusable hash semantics, exact digest/block/object-size
properties, independent duplication of live hash state and the documented one-shot `BCryptHash` convenience operation. Tests use
independent published known-answer vectors. Symmetric encryption, asymmetric
keys, secret agreement and CNG persistence are not implemented.

## Loopback networking and IP Helper data

IPv4, IPv6 and EUI-48 dash-notation conversion parse and format network-order addresses and ports, including documented IPv6 prefix terminators and RFC 5952 mixed notation and extended IPv4 port formatting and IPv6 scope/port forms. Winsock `inet_pton`/`inet_ntop` and the Unicode `InetPtonW`/`InetNtopW` forms support strict IPv4 and IPv6 presentation conversion without requiring Winsock initialization. Legacy classful `inet_addr` decimal, octal, hexadecimal and shortened forms are implemented separately.
`GetAddrInfoW` accepts numeric IPv4 and `localhost` and serializes x64
`addrinfoW`/socket address memory owned by the returned allocation; symbolic
DNS and service-name lookup are intentionally absent, while numeric IPv6
socket forms are supported. `GetNameInfoW` is numeric-only. Xenora exposes one software loopback adapter, stable synthetic
interface LUID/GUID forward/reverse LUID/GUID/name/alias conversion plus RFC 2553 index/name helpers and IPv4 prefix-mask conversion, loopback-only best-interface selection and legacy adapter-index queries and documented unicast-row initialization and an honestly empty ARP neighbor table, one loopback IPv4 table row, a one-row MIB-II interface table and a process-local UDP
owner-PID table. `GetAdaptersAddresses` currently omits DNS
substructures. No external route or network hardware is claimed.

## Eventing, UUIDs and OLE Automation

ETW provider registration validates provider GUIDs and handles. `EventWrite`, `EventWriteString` and
`EventWriteTransfer` validate event descriptors, strings and payload descriptors,
including the documented x64 `EVENT_DATA_DESCRIPTOR` layout. Xenora has no ETW controller session or listener model, so
validated events are discarded rather than represented as collected traces.
Thread activity-ID get/set/create operations are implemented. `UuidCreate`
writes locally generated RFC-compatible version/variant identifiers.

OLE Automation BSTRs are guest allocations with byte-count prefixes, exact
length semantics, embedded-NUL storage, byte-oriented binary allocation,
reallocation and deterministic free.
`VariantInit`, `VariantClear`, `VariantCopy` and `VariantCopyInd` support scalar
layouts and deep-copy BSTR payloads; `VariantCopyInd` recursively removes
supported VT_BYREF indirection. Xenora-owned interface-valued variants use COM reference counting; foreign
interface values, arrays, vectors and by-reference variants return explicit
bad-type failures because Xenora cannot prove their ownership.
`VariantChangeType` implements bounded scalar numeric and boolean coercion,
including range validation, round-half-even floating-point conversion, in-place
conversion and invariant boolean strings. OLE date conversion implements Gregorian calendar arithmetic, documented day repair, negative-date fractional semantics and second-resolution round trips. MS-DOS packed date/time conversion supports the documented 1980-2099 range, day repair and two-second granularity. Locale-sensitive string, date,
currency, decimal, object-value and array coercions remain explicit unsupported
failures rather than fabricated locale behavior.

## Verification boundary

All evidence is from independently authored synthetic guest-memory and PE-bound
integration tests on the local Apple Silicon host. No behavior has been
independently accepted, compared against Windows execution, or demonstrated on
Xbox hardware.
