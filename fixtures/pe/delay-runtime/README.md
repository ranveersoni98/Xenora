# Compiler-linked delay imports

This original, freestanding PE32+ consumer uses the COFF linker's
`/delayload` option and an independently written in-image delay-load helper.
The native LLVM tools compile x86-64 guest images from the included C
sources. No Windows SDK, CRT, third-party helper or game binary is used.

The primary DLL exports `DelayNamed` by name and another function solely
as ordinal 7. Its process-attach entry point writes a marker that the
functions incorporate into their results. The consumer checks that the
module begins unloaded, calls each function twice, and checks that the
helper ran once per import slot and requested the DLL only once.
A second delay import from `xenora_unused_delay.dll` has an import library
at link time but no provider is created or provisioned at run time.

The PE descriptor layout, name and ordinal table entries, and the helper
calling contract come from public Microsoft documentation.

- [PE format, delay-load import tables](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#delay-load-import-tables-image-only)
- [Delay-load helper parameters and return type](https://learn.microsoft.com/en-us/cpp/build/reference/calling-conventions-parameters-and-return-type)
- [Linker support for delay-loaded DLLs](https://learn.microsoft.com/en-us/cpp/build/reference/linker-support-for-delay-loaded-dlls)

The custom helper assumes the fixture's trusted, RVA-based descriptor and
unbound imports. It calls the standard guest loader services, caches the
module handle, updates the passed import address table slot and returns the
same address. It reports failure using an explicit guest exit status. Stock
Microsoft delay helper compatibility, hooks, structured exception handling,
delay unload, concurrent first access and Windows or Xbox execution are
outside this fixture's evidence.

## Reproduce

Run on native Apple Silicon with the repository's LLVM and Rust toolchain.

```sh
fixtures/pe/delay-runtime/build.sh
CARGO_BUILD_JOBS=2 cargo test --locked --target aarch64-apple-darwin -p xenora --test delay_runtime_fixture
```

An optional output directory argument to the build script supports repeat
builds for byte comparison. The CLI and scheduled DBT run use the normal rebased startup path. The interpreted scheduler test uses the public checked mapping/import primitives for this TLS-free consumer, with the same rebased guest layout and provider admission controls. The executable has ordinary imports only from
kernel32.dll and two DLLs in its delay import directory. Inspect those
tables independently using `llvm-readobj --coff-imports --sections`.

| Admission and guest arguments | Expected guest status |
| --- | --- |
| Provision `xenora_delay.dll` | 70 (both imports resolve, cache and call correctly) |
| No modules, argument `skip` | 10 (no delay import invoked) |
| No modules | 21 (first load fails with error 126) |
| Provision `xenora_delay_missing.dll` as `xenora_delay.dll` | 22 (named calls succeed, ordinal resolution fails with error 127) |

Other exit values identify a failed guest check.
