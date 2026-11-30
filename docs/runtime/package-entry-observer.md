# Observing package process entry

Use `xenora_loader::package::run_package_startup_with_entry_observer` when
a host integration needs to enable services only during the root executable's
entry attempt. It accepts the same arguments as `run_package_startup` plus a
callback.

`PackageEntryEvent::Entering` supplies the root image index, mapped entry
address and actual main guest TEB. The loader has already completed the
required TLS callbacks and DLL attach. If initialization refuses the package
or ends the process before entry, the observer receives neither event.

`PackageEntryEvent::Leaving` ends the entry attempt before detach callbacks
run. A scheduler refusal still delivers Leaving before the startup error
returns. The main TEB can also appear in DLL callbacks, so check the TEB and
the active entry phase before accepting entry-only host requests.

## Reading the result

`PackageStartupResult.execution.exit_reason` gives the execution outcome.
Use the observer events to identify runs that reached root entry, since a
callback can request process exit during initialization. Inspect
`PackageStartupResult.diagnostics.shutdown` before reporting a clean package
run. Each shutdown record identifies the module and callback phase. A TLS
callback can report `Completed`, a DLL detach can report `Returned(value)`,
and either can report `Fault(reason)` or `ProcessExit(status)`. A fault or
process exit ends that module's remaining TLS callback sequence. A shutdown
setup failure can return `PackageStartupError::Initialization` with the
diagnostics collected so far.

The one-shot `xenora run --package` command reports an execution failure
when it finds a recorded detach fault after a process exit. For a run that
entered and left root entry, the report retains `entry_returned` and includes
the original status in the diagnostic. The worker exits with code 125 before
copying any selected guest file. A callback-requested exit
has its own recorded outcome. Its interpretation in Xenora Title Runtime
Environment (XTRE) sessions is tracked in the
[XTRE shutdown handoff](https://github.com/ranveersoni98/Xenora/issues/923#issuecomment-7259151878).

## Loading boundary

An explicit `--package` supplies the images for startup attachment and
shutdown. `--module <name>=<path>` supplies immutable snapshots to the
provisioned store during admission. Loader-level preparation is available
separately through `prepare_runtime_load`. The guest-driven initialization,
publication and unload contract remains open
under [LoadLibrary integration](https://github.com/ranveersoni98/Xenora/issues/923).

## Reproducing the supported path

From a native ARM64 checkout, run the existing tests. They build original PE
fixtures. The observer suite covers event order and refusal before entry.
The detach suite checks retained callback records. The CLI suite checks
exact exports after clean shutdown and an execution failure with no export
after a recorded detach fault.

```sh
cargo test --locked --target aarch64-apple-darwin -p xenora-loader \
  --test package_entry_observer --test guest_package_tls_detach_failure
cargo test --locked --target aarch64-apple-darwin -p xenora \
  --test package_shutdown_report
```
