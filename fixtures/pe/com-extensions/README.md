# Synthetic COM extension guests

The three original freestanding C++20 programs use Windows x64 ABI declarations
and invoke the public COM-shaped interfaces through C++ virtual dispatch. Their
DLL import libraries are created from declarations in `build.sh`. Build them
with native ARM64 clang and lld (or rust-lld) from the repository root:

```sh
sh fixtures/pe/com-extensions/build.sh artifacts/com-extensions-fixtures
cargo test --locked -p xenora-loader --test guest_com_extensions
```

The builder verifies host tool architecture with `file`, `lipo` and `otool`.
The emitted PE32+ x86-64 files are guest inputs. They have no linked CRT or SDK
and do not execute on the host. The loader test sets up fresh runtime state for
each guest using `com_fixture::register_extensions` explicitly, runs scheduled
startup and checks the guest exit status. The fixture WinRT and Automation imports use private namespaces
and require opt-in. Standard runtime imports remain separate. Nonzero statuses identify the failed check number in each
source file.

## Guest API contract

The caller enables this extension with
`xenora_loader::services::com_fixture::register_extensions` after registering
the ordinary loader services. Each registration belongs to one guest session.
No Windows DLL or host COM server is loaded.

### COM class activation

`CoCreateInstance`, `CoGetClassObject` and `CoCreateInstanceEx` use the
session's explicitly registered synthetic class identifiers (CLSIDs).
Both classes support `IUnknown` and their factories support `IClassFactory`.

| CLSID | Additional object interface |
| --- | --- |
| `58713751-7490-414e-a058-636f6d000001` | None |
| `58713751-7490-414e-a058-636f6d000002` | `IValue`, IID `58713752-7490-414e-a058-636f6d000002` |

`IValue` appends `HRESULT GetValue(UINT32 *value)` to `IUnknown` and writes
42. `QueryInterface` preserves object identity and adds a reference for every
successful request. The final `Release` frees the checked guest allocation.
The two classes share a 256-live-object limit and the synthetic module's
server lock count. `DllCanUnloadNow` reports eligibility. Activation requires
COM initialization and an in-process class context. Each object and factory
belongs to its creating apartment generation. Multiple MTA members along with
independent STA generations are tracked until their last member exits or
uninitializes. Calls with an HRESULT on live interfaces refuse uninitialized
or wrong-apartment callers. Invalid AddRef and Release calls terminate guest
execution explicitly. An explicit final COM uninitialization reclaims abandoned allocations when the
owning apartment ends. Following guest thread exit, cleanup occurs on the next
classic COM fixture service. Aggregation and remote activation remain
unsupported. The registry currently contains these two
original classes, with no installed Windows classes, registry-based server
discovery or guest-provided class factory registration.

### Windows Runtime

`RoInitialize` and `RoUninitialize` share the base COM initialization calls.
The extension tracks its own balanced successful Windows Runtime initializations,
while object lifetime follows the shared COM apartment generation. A COM-only
MTA member can preserve that generation when a WinRT MTA member departs.
WinRT interface use and activation still require a successful `RoInitialize`
for the calling thread. The fixture preserves the underlying COM initialization
HRESULT, so its first Ro call after a matching Co-only initialization returns
`S_FALSE`. Public documentation does not establish that mixed API result
sequence. WinRT abandoned objects are reclaimed on the next WinRT service after
their underlying COM apartment ends.
`RoGetActivationFactory` and `RoActivateInstance` recognize the case-sensitive
runtime class name `Xenora.Runtime.Object`. Factories implement
`IUnknown`, `IInspectable` and `IActivationFactory`; instances implement
`IUnknown` and `IInspectable`. `GetIids` returns one additional IID for a
factory using the COM task allocator, or zero for an instance.
`GetRuntimeClassName` returns an owned HSTRING and `GetTrustLevel` returns
`BaseTrust`. The guest frees the IID allocation with `CoTaskMemFree` and the
class name with `WindowsDeleteString`.

The supported HSTRING APIs are `WindowsCreateString`,
`WindowsDuplicateString`, `WindowsDeleteString`, `WindowsGetStringLen`,
`WindowsGetStringRawBuffer`, `WindowsIsStringEmpty` and
`WindowsCompareStringOrdinal`. They preserve embedded NULs and explicit
UTF-16 lengths. The zero handle denotes the empty string. The raw buffer is
guest-readable with a trailing NUL and is immutable by contract. A nonempty
string is freed at its final delete, and a released token is never reused.
Borrowed string references and buffer-promotion APIs remain unsupported.
The fixture module is `xenora_winrt_fixture.dll`. Standard WinRT and
API-set imports resolve to their separate production runtime services.

### OLE Automation

The `xenora_automation_fixture.dll` registrations cover `SysAllocString`, `SysAllocStringLen`,
`SysFreeString`, `SysStringLen`, `SysStringByteLen`, `VariantInit`,
`VariantClear`, `VariantCopy`, `VariantChangeType`, `SafeArrayCreate`,
`SafeArrayCreateVector`, `SafeArrayDestroy`, `SafeArrayAccessData`,
`SafeArrayUnaccessData`, `SafeArrayGetDim`, `SafeArrayGetLBound`,
`SafeArrayGetUBound`, `SafeArrayGetElement` and `SafeArrayPutElement`.

BSTRs use the Win64 length-prefix and UTF-16 data layout. VARIANT values use
the 24-byte Win64 descriptor, with deep copy and destruction of owned BSTR
and supported SAFEARRAY allocations. SAFEARRAY descriptors cover one dimension
with an explicit signed lower bound, lock count and data pointer. Supported
element types are `VT_I1`, `VT_UI1`, `VT_I2`, `VT_UI2`, `VT_I4`, `VT_UI4`,
`VT_I8`, `VT_UI8`, `VT_INT`, `VT_UINT`, `VT_R4`, `VT_R8` and `VT_BOOL`.
`VariantChangeType` supports flags zero, bounded decimal string and integer
conversions, Boolean handling, and finite `VT_R4`/`VT_R8` coercion between
floating-point and integer or Boolean values and between floating widths.
The fixture rounds fractional values to the nearest integer, choosing the even
integer at a tie. Overflow is reported explicitly, preserving the destination
under its transactional replacement policy. The public OLE conversion function
reference establishes the conversion and overflow API; the public VBA language
specification informs the fixture's ties-to-even rule. OLE-specific floating edge
behavior remains unverified. Conversions between BSTR and floating values,
nonfinite floating coercion and Boolean-to-unsigned conversion remain outside
the subset. Same-type raw floating copy is supported. Owned storage is released
only through checked guest allocations. Unsupported types and invalid ownership
claims result in explicit refusals.

## Validation witnesses

- `com.cpp` activates the original synthetic COM class and a second synthetic
  class with a private `GetValue` interface. It checks factory activation,
  interface identity, reference lifetime, unsupported IIDs, unregistered classes,
  and initialization of a main STA and worker MTA at two scheduler quanta. It
  also shares one retained reference to the immutable, host-dispatched `Value`
  object between threads in the same MTA, checks HRESULT refusals from
  uninitialized and wrong-apartment workers, and verifies reclamation of 256
  objects left by a retired STA worker. General proxy marshaling remains
  unsupported. The separately
  compiled `stale.exe` probes immediately freed object storage and must terminate
  with a memory fault. Addresses may be reused by later allocations. The test
  also attempts to start without fixture opt-in.
- `winrt.cpp` exercises owned HSTRING strings, including embedded NUL, duplication,
  explicit UTF-16 lengths, ordinal comparison, WinRT apartment initialization,
  synthetic activation and `IInspectable` methods for `Xenora.Runtime.Object`.
  A worker STA initializes independently of the main MTA. The main thread checks
  nested initialization and transfers one retained reference to an MTA worker.
  It also consumes a reference transferred from a worker that leaves the MTA
  and verifies that abandoned STA worker objects do not exhaust the runtime.
  It also preserves a transferred object through a COM-only MTA member until
  that member initializes WinRT. The WinRT model uses the shared COM apartment
  generation, including COM-only members. Interface calls require successful
  `RoInitialize` and the owning generation. General proxy marshaling, system
  class activation and metadata discovery remain
  unsupported. The fixture supports at most 256 active strings and 256 active
  interface objects, and 4096 UTF-16 code units per HSTRING.
- `automation.cpp` exercises BSTR embedded NUL and byte length, deep copying and
  clearing BSTR variants, conversion between signed integer, decimal BSTR and
  Boolean values, finite floating-point coercion with signed ties, overflow and
  width conversion, and a one-dimensional signed integer SAFEARRAY with a negative
  lower bound, direct data access, lock-protected destruction and element bounds.
  Automation supports 4096 UTF-16 code units per BSTR and 4096 elements per array,
  with a total limit of 256 allocated objects per registration. Its conversion
  subset covers integral, Boolean, decimal BSTR and finite floating-point types.
  Arrays are one-dimensional and scalar. BYREF, interface-valued variants and
  non-scalar arrays are outside the contract. Variant copy and conversion prepare
  a replacement before releasing the existing value, preserving the destination
  on preparation failure. This is the fixture's transactional behavior, which
  can differ from native Automation.

The fixtures exercise a bounded public Windows API subset plus original synthetic
class identities. Local guest ABI verification covers the synthetic ARM64 DBT
path. Independent source reviews checked public API expectations; maintainer
acceptance and comparison against Windows or Xbox hardware remain pending.
General runtime registration and cross-apartment COM dispatch are tracked in
[#2385](https://github.com/ranveersoni98/Xenora/issues/2385).

Public ABI references:

- [IUnknown](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nn-unknwn-iunknown)
- [IClassFactory](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nn-unknwn-iclassfactory)
- [CoCreateInstanceEx](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cocreateinstanceex)
- [COM apartments](https://learn.microsoft.com/en-us/windows/win32/com/processes--threads--and-apartments)
- [RoInitialize](https://learn.microsoft.com/en-us/windows/win32/api/roapi/nf-roapi-roinitialize)
- [RoActivateInstance](https://learn.microsoft.com/en-us/windows/win32/api/roapi/nf-roapi-roactivateinstance)
- [RoGetActivationFactory](https://learn.microsoft.com/en-us/windows/win32/api/roapi/nf-roapi-rogetactivationfactory)
- [IInspectable](https://learn.microsoft.com/en-us/windows/win32/api/inspectable/nn-inspectable-iinspectable)
- [IActivationFactory](https://learn.microsoft.com/en-us/windows/win32/api/activation/nn-activation-iactivationfactory)
- [Windows Runtime string functions](https://learn.microsoft.com/en-us/windows/win32/winrt/hstring)
- [VARIANT](https://learn.microsoft.com/en-us/windows/win32/api/oaidl/ns-oaidl-variant)
- [SAFEARRAY](https://learn.microsoft.com/en-us/windows/win32/api/oaidl/ns-oaidl-safearray)
- [VariantChangeType](https://learn.microsoft.com/en-us/windows/win32/api/oleauto/nf-oleauto-variantchangetype)
- [OLE Automation data type conversion functions](https://learn.microsoft.com/en-us/previous-versions/windows/desktop/automat/data-type-conversion-functions)
- [VBA floating-to-integral conversion rule](https://learn.microsoft.com/en-us/openspecs/microsoft_general_purpose_programming_languages/ms-vbal/56fb78c3-a0ea-4bf0-8ee4-eb5f89bda4f7)
- [SafeArrayCreateVector](https://learn.microsoft.com/en-us/windows/win32/api/oleauto/nf-oleauto-safearraycreatevector)
