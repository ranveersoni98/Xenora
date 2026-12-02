# Integrated PE loader fixture

The host provisions two original DLLs alongside a freestanding C++ executable. A worker loads
`xenora_integrated_root.dll`, which contains compiler-emitted static TLS and
linker-generated named and ordinal delay imports from the second DLL. The
root supplies its own bounded delay helper using the public PE descriptor and
helper calling contract. Source compilation requires no Windows SDK or CRT.

The guest checks a refused process attachment followed by a successful retry,
independent values in the initial and pre-existing/new worker threads, actual
TLS and DllMain thread notifications, first-use delay import resolution and
slot caching, independent data-file/image-resource views, and repeated provider
and root release/reload. The last cycle retains a resource view and executable
modules until normal process exit. The shutdown witness records guest callback
completion; an accompanying loader unit test checks reclamation of data views.

This fixture exercises Xenora's bounded cooperative notification policy, with
TLS callbacks before DllMain and module detach in reverse completed order.
It runs on the native ARM64 DBT and the actual interpreted scheduler at quanta
1, 7, 64 and 1024. The interpreted test prepares the TLS-free executable's
checked initial mapping using public loader primitives, then uses the same
import registry and scheduler. The tests are synthetic Apple Silicon evidence.

## Reproduce

```sh
sh fixtures/pe/integrated-loader/build.sh /tmp/xenora-integrated-fixture
CARGO_BUILD_JOBS=2 cargo test --locked --target aarch64-apple-darwin -p xenora-loader --test integrated_loader_fixture
```

The build uses native ARM64 LLVM and the repository's COFF linker discovery.
The relevant public contracts are Microsoft's [PE format], [delay helper],
[DllMain], [LoadLibraryEx] and [ExitProcess] documentation.

[PE format]: https://learn.microsoft.com/en-us/windows/win32/debug/pe-format
[delay helper]: https://learn.microsoft.com/en-us/cpp/build/reference/understanding-the-helper-function
[DllMain]: https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain
[LoadLibraryEx]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibraryexa
[ExitProcess]: https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-exitprocess
