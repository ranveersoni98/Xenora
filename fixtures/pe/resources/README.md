# Original PE32+ resource fixtures

These two original AMD64 guest images are for resource inspection and loader
validation. `resources.exe` has a minimal entry point returning zero, and
`resources.dll` has no entry point. Neither imports an API. A separate helper at RVA 0x1010 reads a
DWORD through RCX and halts, so the loader test can verify a resource payload
read through the native ARM64 dynamic binary translator. The resources are authored here and contain no third-party data.

Regenerate from the repository root with
`python3 fixtures/pe/resources/generate.py`. Verify byte-for-byte reproduction
with `python3 fixtures/pe/resources/generate.py --check`. No cross-compiler or
Windows environment is required.

The resource directory begins at RVA `0x2040`, 64 bytes into `.rdata`; the
section name deliberately differs from `.rsrc`. Each image has a base
relocation entry for an otherwise unused absolute address. Preferred image
bases are `0x140000000` (EXE) and `0x180000000` (DLL).

## Expected contents

`LABEL` below means `EXE` for the executable and `DLL` for the library.

| Type | Name | Language | Payload |
| --- | --- | --- | --- |
| `CUSTOM` | `Résumé` | `0x0409` | ASCII `LABEL named English` |
| `CUSTOM` | `Résumé` | `0x040c` | ASCII `LABEL named French` |
| `CUSTOM` | 17 | `0x0409` | ASCII `LABEL mixed ID` |
| 6 (`RT_STRING`) | 2 | `0x0409` | Sixteen counted UTF-16 strings |
| 10 (`RT_RCDATA`) | `BLOB` | `0x0409` | ASCII `LABEL mixed name` |
| 10 (`RT_RCDATA`) | 101 | `0x0409` | `LABEL\x00English\xff` |
| 10 (`RT_RCDATA`) | 101 | `0x040c` | `LABEL\x00French\xfe` |
| 16 (`RT_VERSION`) | 1 | `0x0409` | Version information described below |
| 24 (`RT_MANIFEST`) | 1 (EXE) or 2 (DLL) | `0x0409` | UTF-8 XML manifest |

The string block covers IDs 16 through 31. ID 16 is `LABEL greeting`, ID 18 is
`Café 🌿` (including a supplementary Unicode character), and ID 31 is
`LABEL final`. All other entries are empty. Version information contains file
version 1.2.3.4, product version 5.6.7.8, file type 1 (EXE) or 2 (DLL), and
translation `(0x0409, 1200)`. Its string table `040904B0` contains
`FileDescription = Xenora LABEL resource fixture`, `FileVersion = 1.2.3.4`,
and `ProductName = Xenora Resources`. The XML identity is
`Xenora.Resources.LABEL` version `1.2.3.4`, architecture `amd64` and type
`win32`.

Format sources are public Microsoft documentation for the
[PE format](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#the-rsrc-section),
[version resource](https://learn.microsoft.com/en-us/windows/win32/menurc/vs-versioninfo),
[version strings](https://learn.microsoft.com/en-us/windows/win32/menurc/stringfileinfo),
and [translation values](https://learn.microsoft.com/en-us/windows/win32/menurc/var-str).
