# COM base services

Xenora's Component Object Model (COM) compatibility is partial. Import
resolution does not mean a COM class or interface is implemented. The normal
runtime supports local activation of `MMDeviceEnumerator` for the bounded
[WASAPI render client](xaudio2.md#wasapi-shared-render-client). A general class
registry, cross-apartment marshaling, remote activation and Windows Runtime
activation remain unsupported. An explicitly
opt-in synthetic fixture provides one host-backed object and class factory for
testing; it is not a Windows class. No Xbox or Windows behavior has been
independently verified by this change.

`CoInitialize` and `CoInitializeEx` record a calling thread's selected apartment
model and count successful initializations; `CoUninitialize` balances them.
The scheduler discards that state on thread retirement. For WASAPI, it also
releases an outstanding render packet owned by the retiring thread. Message
dispatch, general object teardown and other apartment effects are not modeled.

`CoCreateInstance` activates the bounded WASAPI endpoint enumerator or returns the uninitialized-thread or class-not-registered error as applicable. Local `CoGetClassObject` remains bounded to its existing fixture support. `CoCreateInstanceEx`
accepts at most 64 local `MULTI_QI` entries and also reports an unregistered
class. Xenora rejects nonzero server information and larger requests as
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
This work adds no `oleaut32.dll` automation exports or
`api-ms-win-core-winrt-*` activation exports; those imports remain unsupported.

Original C fixtures exercise the partial services, thread retirement and the
opt-in host factory through translated guest code. The synthetic factory
supports `IUnknown` and `IClassFactory` query, reference counts and creation.
`IClassFactory::LockServer` counts nested locks separately from interface
references. An unmatched unlock returns `E_UNEXPECTED` in this fixture.
The synthetic module's `DllCanUnloadNow` returns `S_OK` after the last
lock and the last live factory or object are gone. While either is present it
returns `S_FALSE`. The query only reports eligibility. The fixture remains
opt-in, and it performs no DLL unloading.
A fresh guest session starts with no locks or live objects. A C++ fixture
exercises virtual calls and reference counts within guest code. The tests use
original synthetic programs on ARM64. Independent review remains pending.
Rebuild or compare the compiled fixtures with the four `build-com-*.sh` scripts
in `fixtures/pe`; run `cargo test --locked -p xenora-loader --test guest_com`
to execute them. The factory build accepts `LLD_LINK` to select another
ARM64 `lld-link`, such as the wrapper bundled with Rust.

Public contracts: [COM initialization](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex),
[class activation](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cocreateinstance),
[GUID parsing](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-clsidfromstring),
[server locking](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nf-unknwn-iclassfactory-lockserver),
[unload eligibility](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-dllcanunloadnow),
and [variant clearing](https://learn.microsoft.com/en-us/windows/win32/api/propidl/nf-propidl-propvariantclear).
See the [generated service table](services.md) for registered aliases and
individual limits.
