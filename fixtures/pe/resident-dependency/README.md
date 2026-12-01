# Shared resident dependency

The original no-CRT C++ consumer dynamically loads two provisioned DLL roots
that import from a common provider. The provider counts its process attaches
and records its detach through a pointer to the consumer's evidence variable.
The consumer checks that both roots see the same provider, that the provider
initializes once, that a refused second root does not detach the provider,
and that each possible order of root release leaves the other root callable.
The last release must detach the provider exactly once, permitting a fresh
load in the next cycle. The fixture also exercises a forwarding DLL with a
fresh or preloaded terminal provider. An importer retains both while it is
resident. Negative controls attempt an acquiring load during initialization
and teardown. Xenora explicitly refuses those transitions; Microsoft warns
against nested loader calls from [DllMain]. A final control pins a shared provider through GetModuleHandleExA and checks its lifetime after the importing root unloads.

The module ownership expectations follow the public [LoadLibrary] and
[FreeLibrary] contracts. This is synthetic Apple Silicon execution.

[LoadLibrary]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibrarya
[FreeLibrary]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-freelibrary
[DllMain]: https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain

Build with `sh fixtures/pe/resident-dependency/build.sh <output-directory>`.
Run `cargo test --locked -p xenora-loader --test resident_dependency_fixture`.
