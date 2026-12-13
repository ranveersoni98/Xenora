# Runtime DLL thread notifications

This fixture builds an original x86-64 PE32+ executable and DLL with an ARM64
Clang/LLVM toolchain. The DLL has an explicit PE thread-local storage (TLS)
directory, compiler-emitted static TLS and two notification entry points.
Both entry points record the reason code, current guest thread ID and current
static TLS value. The executable verifies those records against its own
thread handles and expected TLS values.

The executable creates a suspended worker before LoadLibrary; that worker
still receives thread attach (snapshot taken when it first runs, after
resume) and thread detach on a normal return.
Later workers receive attach before their routines and detach on explicit
ExitThread or return. Another worker receives attach, then is terminated,
so no thread detach may occur. The unload happens while a worker is still
suspended. An environment marker from DllMain verifies that process detach
followed only the expected TLS callback, with no individual thread detach at
unload. The callbacks also exercise the refusal of reentrant LoadLibraryA,
LoadLibraryExA and FreeLibrary. In a separate initial-thread run, ExitThread
must deliver detach even though the main thread received process attach.

The loader integration drives the same guest file through the scheduled
native translator and a manually mapped interpreter entry context, for
quanta of 1, 7, 64 and 1,024 instructions. The interpreter setup supplies the
TLS-free executable's initial stack, TEB and TLS array before import binding.
The DLL itself is loaded through the runtime service in both cases.

Public contract: [Microsoft DllMain reference](https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain);
[Terminating a Thread](https://learn.microsoft.com/en-us/windows/win32/procthread/terminating-a-thread).

Build with `sh build.sh OUTPUT_DIRECTORY`. Output is synthetic x86-64 guest
code, never a host executable. No Xbox execution or Windows comparison is implied.
