# Runtime DLL process shutdown

The original source-built PE fixture loads two independent roots sharing one
provider. Load order differs from file-name order, and the provider is pinned
while the second load of one root gives it an extra reference. The provider
uses a static TLS callback and verifies that its reserved argument is null
while `DllMain` receives a nonnull termination argument. It also checks live
module visibility and refusal of new owning references during detach.
The host checks the complete environment log for explicit normal exit, an
entry point return, worker-initiated shutdown, a recursive exit preserving the
first status, exit from a partial attachment, abrupt self-termination and an
unhandled exception that leaves normal shutdown incomplete. These are synthetic
guest programs. Reverse completion order, TLS-before-`DllMain` order and
rejection of recursive owning loads are Xenora policies. The Win32 termination contracts
come from Microsoft's [ExitProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-exitprocess),
[TerminateProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-terminateprocess)
and [DllMain](https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain) contracts.
The [PE format](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#tls-callback-functions)
specifies a zero reserved argument for TLS callbacks.
