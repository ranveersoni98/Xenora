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

This inspection API is currently explicit. Connecting it to image admission,
module lifetime, guest-visible resource handles and standard Win32 imports,
including version.dll and activation contexts, is tracked separately in
[#2372](https://github.com/ranveersoni98/Xenora/issues/2372). Callback-based
language enumeration requires a five-argument Win64 callback seam. Version
ANSI conversion and language fallback also belong to that integration. The
fixtures test original PE bytes and guest reads on Apple Silicon. This
provides no Xbox hardware or commercial game execution evidence.

## Public contracts for the pending guest services

The implementation ticket uses these documented contracts for the next
acceptance guest. The existing resource reader supplies payload data and
offsets for them.

- `FindResourceA/W` takes name then type; `FindResourceExA/W` takes type
  then name and a 16-bit language. Integer identifiers can be encoded with
  `MAKEINTRESOURCE` or a decimal string prefixed with `#`. A null module
  selects the main executable. The documented neutral-language selection
  depends on the calling thread, so resource-tree decoding leaves language
  policy separate from exact lookup.
- `LoadResource` supplies a handle for the selected resource, and
  `LockResource` supplies the guest address of its first byte. That
  address is valid within the lifetime of the owning module.
  `SizeofResource` returns the byte count. Handles need module ownership
  and must become invalid when the module is unloaded.
- Type, name and language enumeration invokes a guest callback with three,
  four and five arguments respectively. The language callback's
  pointer-sized context occupies the fifth Win64 argument slot, so
  the dispatcher must support a stack argument as well as RCX, RDX, R8
  and R9. A callback returning zero stops enumeration.
- `LoadStringW` either copies a truncated terminated string or, with
  a zero buffer limit, writes a pointer to the counted, potentially
  unterminated resource string. `LoadStringA` needs ANSI conversion to
  Xenora's documented UTF-8 ANSI code page and a positive buffer limit.
- `GetFileVersionInfoSizeA/W` reports a buffer size, and
  `GetFileVersionInfoA/W` copies version data into a guest buffer.
  `VerQueryValueW` returns pointers into that caller buffer, with binary
  lengths in bytes and string lengths in UTF-16 units including the
  terminating NUL. ANSI queries need guest-buffer space for converted
  strings. The supported file namespace and any localized resource merge
  policy still need integration with the provisioned-image model.
- A bounded activation context can select an embedded manifest by module,
  resource name and language. `CreateActCtx` returns a context handle or
  `INVALID_HANDLE_VALUE`. `ActivateActCtx` pushes a referenced context on
  the current thread's stack and issues a cookie. `DeactivateActCtx` with
  zero flags removes the top cookie's activation and releases its reference.
  Explicit handle release and thread teardown are part of the lifetime
  contract. The initial model can use the identity-only manifest reader
  without assembly redirection, external manifests or dependency resolution.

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
