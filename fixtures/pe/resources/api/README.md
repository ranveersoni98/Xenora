# Compiled resource API guest package

The original freestanding Win64 EXE and DLL are a package exercising resource
APIs through normal PE imports. They contain no external code, assets, runtime
library or Windows SDK material. `resource-api.exe` has preferred base
`0x150000000`; `resource-api.dll` has preferred base `0x150100000`. Both have a
DIR64 relocation. The executable imports the DLL's `ResourceModuleBase`
function, which returns the actual mapped DLL address via the PE linker's
`__ImageBase` symbol. The DLL has no initialization entry point.

From the repository root, regenerate the checked-in binaries using
`fixtures/pe/resources/api/build.sh` and verify with
`fixtures/pe/resources/api/build.sh --check`. The build uses native ARM64
Clang, LLVM's resource compiler and native `lld-link` or `rust-lld` to create
AMD64 guest binaries. It requires no running Windows environment. Tool paths
can be overridden using `CLANG`, `LLVM_RC`, and `LLD_LINK`. The script validates
architecture and reports dynamic dependencies before executing these tools.

The EXE has RCDATA (type 10, ID 101) in US English (`0x0409`) and French
(`0x040c`): `SELF\0English\xff` and `SELF\0French\xfe`. Its string ID 16 is
`API guest`. The DLL contains the analogous `DLL\0English\xff` and
`DLL\0French\xfe` payloads, version resource 1 with file version 1.2.3.4,
file type 2, and the `040904B0` description `Xenora DLL resource fixture`.
Manifest resource 2 has an identity-only `amd64` assembly. The sources use
public Win32 call signatures for [FindResourceExW](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-findresourceexw),
[EnumResourceLanguagesW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-enumresourcelanguagesw),
[LoadStringW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-loadstringw),
[VerQueryValueW](https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-verqueryvaluew),
and [CreateActCtxW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createactctxw).

The guest calls `ExitProcess(0)` only after every check succeeds. Nonzero
codes identify a failed expectation.

| Exit code | Check |
| --- | --- |
| 1 | Relocated EXE absolute address |
| 2, 3 | EXE resource payloads and sizes |
| 4 | EXE language callback order and full Win64 arguments |
| 5, 6 | Copying and borrowed-pointer string forms |
| 7 | DLL exported image address |
| 8, 9 | DLL resource payloads and sizes |
| 10 | DLL language callback order and full Win64 arguments |
| 11, 12 | DLL version information size and retrieval |
| 13, 14 | Fixed version pointer, length, signature and version numbers |
| 15 | Localized version description |
| 16 | Embedded DLL manifest activation-context creation |
| 17, 18 | Activation and current context reference |
| 19 | Deactivation |
