# PE32+ resource inspection

The loader crate exposes `pe::resources::ResourceTable::parse` to inspect
original executable and dynamic-link library (DLL) images before guest
execution. A resource index records the type, name, language identifier,
relative virtual address (RVA), length, code page and file offset of each
resource. The parser follows the resource data directory (index 2), including
when its root is not at the start of a section named `.rsrc`.

The directory and leaf metadata use root-relative offsets. Resource payload
addresses use image-relative RVAs. `ResourceData::payload` borrows the
payload bytes from the original immutable file. A missing data directory
returns `None`, while an invalid one returns an error. The lookup function
matches an exact type, name and language and leaves fallback policy to the
guest services.

## Validation and limits

- The directory and each payload must lie in a readable, file-backed section
  inside the declared image size. A zero-length payload still requires a
  backed start. Xenora admits a contiguous extent in one section per range.
  Resource data may reside outside the directory itself.
- A resource tree has the Windows type/name/language structure, with
  length-prefixed UTF-16 names and numeric identifiers. Named entries precede
  numeric ones, with strictly increasing identifiers in each group.
  Language IDs must fit a Windows 16-bit language identifier.
- All metadata must fit the declared directory, with appropriate alignment
  and reserved fields zeroed. Overlapping metadata, reused directory nodes
  and payloads overlapping metadata in RVA space are rejected. Exact reuse
  of name and data descriptors and shared payloads are allowed. The PE
  parser's existing file-section backing rules apply.
- The reader validates UTF-16 names without lossy substitution. The index
  retains the original code units and numeric IDs (up to 31 bits). Win32
  pointer/16-bit integer ID interpretation belongs to the service layer.
- The declared resource directory is limited to 64 MiB. The tree has a
  cumulative cap of 65,536 directory entries and 1,048,576 UTF-16 name
  units. Section spans are indexed once for bounded leaf lookups.

For individual resource payloads, `strings::string_slot` validates a
sixteen-slot counted UTF-16 string table and returns its selected code
units and payload-relative byte offset. It preserves the original units,
including embedded NULs. `version::VersionInfo` reads the bounded
`VS_VERSION_INFO` structure and resolves the fixed file information,
translation array and localized description strings to byte ranges within
the caller's original resource. UTF-16 string lengths include the
terminator. The supported version tree uses the documented container and
four-byte alignment rules.

`manifest::read_manifest` reads identity-only XML application manifests up
to 1 MiB from UTF-8 or byte-order-marked UTF-16. It checks the assembly
namespace/version, the assembly identity fields and the supported XML
structure. Optional language values are preserved as metadata. External
assemblies, entity references, DTDs, prefixed elements and other
side-by-side directives are explicitly unsupported.

## Local evidence and integration

The original [EXE and DLL fixtures](../../fixtures/pe/resources/README.md)
contain named and numeric resources, English and French leaves, strings,
version information and an embedded manifest. A guest helper reads a
resource DWORD through the ARM64 dynamic binary translator (DBT) after
normal PE mapping of the EXE and preparation of the provisioned, rebased
DLL, with native dispatch and zero interpreter fallbacks. The parser is
exercised by malformed-directory and payload controls with exact
source-derived expectations.

On the local ARM64 macOS host, eight integration tests and ten focused
unit tests passed. The test executable was confirmed as Mach-O ARM64. The
format expectations come from public Microsoft specifications (class B);
the native synthetic guest readback is local class A evidence. Independent
static reviews informed the test controls and validation rules. Full
independent acceptance remains pending.

Run from the repository root:

```sh
python3 fixtures/pe/resources/generate.py --check
cargo test --locked -p xenora-loader --lib pe::resources --target aarch64-apple-darwin
cargo test --locked -p xenora-loader --test pe_resources --target aarch64-apple-darwin
```

## Guest resource services

`pe::resources::guest::ResourceRuntime` provides the dedicated Win32
handlers. The host supplies each immutable image snapshot with its logical
name and actual guest load base through `mount_image`. It calls
`retire_image` before releasing the corresponding guest mapping and
`retire_thread` when a guest thread's TEB is retired. The registry hook
`ResourceRuntime::register` installs the following canonical named imports:

| DLL | Imports |
| --- | --- |
| kernel32.dll | FindResourceA/W, FindResourceExA/W, LoadResource, LockResource, SizeofResource, EnumResourceTypesA/W, EnumResourceNamesA/W, EnumResourceLanguagesA/W |
| user32.dll | LoadStringA/W |
| version.dll | GetFileVersionInfoSizeA/W, GetFileVersionInfoA/W, VerQueryValueA/W |
| kernel32.dll | CreateActCtxA/W, ActivateActCtx, DeactivateActCtx, AddRefActCtx, ReleaseActCtx, GetCurrentActCtx |

The standard registry, automatic image admission and thread/module teardown
still need to call these hooks ([#2372](https://github.com/ranveersoni98/Xenora/issues/2372)).
The dedicated guest test explicitly registers the handlers with the normal
import registry and supplies actual mapped image lifetimes. Other APIs and
API-set aliases remain outside this slice.

### Resource lookup, handles and strings

`FindResourceA/W` takes name then type; `FindResourceExA/W` takes type then
name and a 16-bit language. Integer identifiers use the low 16 bits
(`MAKEINTRESOURCE`) or a decimal string prefixed with `#`. Named lookup
matches exact UTF-16 units. Xenora's ANSI code page is UTF-8. Null module
selects the admitted main executable. Explicit nonzero language IDs are
exact matches. Automatic and neutral selection tries synthetic en-US,
neutral, and then the first stored language.

Resource handles are process-local, stable for a leaf while its module is
mounted, and distinct from loaded-resource handles. `LoadResource`
validates the resource belongs to the specified image. `LockResource`
returns a checked address in its mapped guest image. `SizeofResource`
returns payload bytes. Retiring an image invalidates both handle kinds,
even if the same base is reused. Aggregate limits cap retained indexes at
262,144 entries and 4,194,304 name units, in addition to the provisioned
image byte budget and the 65,536 live resource-handle limit.

`LoadStringW` copies UTF-16 units with room for a terminating NUL, or
returns a pointer to the counted mapped string when the buffer limit is
zero. Borrowed pointer mode requires a read-only resource mapping.
`LoadStringA` requires a positive limit and converts to UTF-8, truncating
at a complete scalar boundary. Empty strings, invalid pointers and missing
resources have explicit results.

### Enumeration

Callbacks receive the module, resource identifiers and pointer-sized
caller context according to the three-, four- and five-argument Win64
signatures. UTF-16 and UTF-8 name copies are immutable guest allocations
owned by their module, with a 16 MiB total storage cap. Named entries with
embedded NULs or numeric IDs exceeding Win32's integer identifier range
are refused for enumeration. Names and languages follow the validated PE
directory order. A zero 32-bit callback return aborts with
`ERROR_RESOURCE_ENUM_USER_STOP`.

The language enumeration handler uses the existing task-owned stack scratch
at callback RSP+40 for the fifth `LONG_PTR` argument. It refreshes the
full-width argument before each callback, including after the guest has
overwritten its previous argument. The existing task dispatcher continues
to preserve nonvolatile registers. A dispatcher refactor must preserve
this tested frame contract or expose the fifth-argument slot explicitly.

### File version queries

Version APIs accept the synthetic logical file names of mounted or
provisioned images. The reader selects RT_VERSION name 1 and the bounded
resource language policy. No host files, external paths or MUI merging
are used. The size APIs include the raw declared version block plus
deterministic NUL-terminated UTF-8 copies of localized values. Info copies
the requested prefix into caller memory, and a positive short buffer is
truncated. Query returns binary byte lengths, UTF-16 unit counts or UTF-8
byte counts including the respective string terminator. Returned pointers
are inside the caller's complete version buffer. Since VerQueryValue
has no buffer-length argument, callers must obtain and allocate the full
reported size. Query validates the declared bounded root and, for ANSI
strings, verifies the appended value before returning its pointer.

### Activation contexts

The supported `ACTCTXA/W` layout is 56 bytes on x64. Creation selects
an embedded identity-only manifest through a logical provisioned file or
an explicit mounted module handle, optionally specifying resource name
and language. For manifests, the requested language (including explicit
neutral) precedes the synthetic en-US user's specific and primary
language and neutral fallback. Other flags, external manifest files,
shared signed assemblies, incompatible architecture declarations and
side-by-side assembly resolution are unsupported.

Create returns an opaque referenced handle or `INVALID_HANDLE_VALUE`.
Activate pushes a context (including an explicit null context) on the
calling TEB's stack and returns a unique cookie. Deactivate with zero flags
removes the top cookie; force-early deactivation may remove through a
lower matching cookie. Unsupported Windows exception paths, such as a
non-top cookie with zero flags, return explicit failures. AddRef/Release and
GetCurrent maintain the external reference count while activations hold
their own references. TEB retirement releases active references; bounded
state limits 1,024 live contexts and 4,096 active stack frames. Thread
inheritance and actual side-by-side binding/assembly redirection remain
outside this subset.

### Guest evidence

`crates/loader/tests/guest_pe_resources.rs` uses the original EXE and DLL
fixtures with the checked package preparation and real import trampoline
binding. Source-authored x64 call sites and callbacks execute through the
native ARM64 DBT. Tests check exact payload and string bytes, A/W versions,
binary and text query lengths, named and numerical lookup, stale handles,
module retirement, callback enumeration and activation references/cookies.
The language callback reads the actual fifth stack argument at RSP+40,
uses a context address above 4 GiB, records every other argument and
overwrites its fifth slot before returning. Both language leaves reach the
callback with the full restored context. Every call checks native DBT
dispatch with zero interpreter fallback instructions.

The independently compiled [resource API package](../../fixtures/pe/resources/api/README.md)
adds real PE imports, an exported DLL function returning its relocated
image base, and resource compiler output. The normal package startup path
binds the executable's resource and version APIs and that DLL export.
Both images are rebased, with one applied DIR64 relocation each. The
compiled guest exits zero after 19 numbered checks. Changing the final
byte of its DLL's French payload reaches exit code 9, rather than an import
or loader refusal. On the local native ARM64 run, the successful compiled
guest retired 1,080 instructions (114 interpreter fallbacks, 298 native
DBT dispatches), and the negative control retired 724 instructions
(78 fallbacks, 199 native dispatches). These counts describe the measured
synthetic runs. The explicit ABI witnesses retain their zero-fallback
checks. Both package tests still supply the resource lifecycle hooks
explicitly.


```sh
fixtures/pe/resources/api/build.sh --check
cargo test --locked -p xenora-loader --test guest_pe_resources --target aarch64-apple-darwin
```

This is local synthetic CPU/loader evidence, with exact public-specification
expectations and independent static review. It does not establish Xbox
hardware or commercial game execution. Formal independent acceptance
and automatic standard-registry/lifecycle integration remain pending.

Sources: [FindResourceExW](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-findresourceexw),
[LoadResource](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadresource),
[LockResource](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-lockresource),
[EnumResLangProcW](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nc-libloaderapi-enumreslangprocw),
[Win64 calling convention](https://learn.microsoft.com/en-us/cpp/build/x64-calling-convention),
[VerQueryValueW](https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-verqueryvaluew),
[GetFileVersionInfoW](https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-getfileversioninfow),
[ACTCTXW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-actctxw),
[reference counting activation contexts](https://learn.microsoft.com/en-us/windows/win32/sbscs/reference-counting-activation-contexts).

## Public format references

- [Microsoft PE format, .rsrc section](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#the-rsrc-section)
- [FindResourceW](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-findresourcew)
- [LoadStringW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-loadstringw) and [The format of string resources](https://devblogs.microsoft.com/oldnewthing/20040130-00/?p=40813)
- [VS_VERSIONINFO](https://learn.microsoft.com/en-us/windows/win32/menurc/vs-versioninfo), [StringFileInfo](https://learn.microsoft.com/en-us/windows/win32/menurc/stringfileinfo), [Var](https://learn.microsoft.com/en-us/windows/win32/menurc/var-str)
- [Application manifests](https://learn.microsoft.com/en-us/windows/win32/sbscs/application-manifests)
