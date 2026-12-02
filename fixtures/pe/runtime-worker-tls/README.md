# Runtime-loaded static TLS on scheduled workers

This original freestanding C++ fixture links a DLL with compiler-emitted
static thread-local storage and a separate executable using only public
thread and module services. The executable has no static TLS of its own.
Two workers exist before the first module load, one suspended and one doing
the load. The main thread, both pre-existing workers and a later created
worker read distinct initialized copies and mutate them independently.
The executable first refuses one process attachment, then unloads and reloads the same provisioned DLL through three complete cycles. Another suspended worker survives the refusal and one unload before reading its fresh template on the next load.
The DLL uses the repository's existing original TLS directory source.

The public contract is the [PE TLS section][pe] and the documented
[LoadLibrary][load] and [FreeLibrary][free] services. The test is synthetic
Apple Silicon execution, without Windows or Xbox comparison.

[pe]: https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#the-tls-section
[load]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibrarya
[free]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-freelibrary

Run `cargo test --locked -p xenora-loader --test runtime_worker_static_tls`.
