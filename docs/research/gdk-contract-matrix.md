# Public GDK contract matrix

This matrix records public contracts, local implementation, and evidence limits as of 2026-12-03. The public [Xbox documentation MCP endpoint](https://docs.xbox.com/mcp) was queried for runtime initialization and version structure pages; Microsoft Learn supplied the linked API and error-code references. All layouts below are Win64 guest layouts inferred from the published C declarations; they are not observations on Xbox hardware. A public declaration does not establish that Xenora can execute a game.

| Startup rank | API or contract | Public source | Win64 ABI and layout | Errors and lifetime | Xenora location and tests | Status |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | Dynamic `xgameruntime.dll` lookup | [Microsoft runtime init](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitialize?view=gdk-2610) | PE32+ DLL load, `LoadLibraryExW` system search observed in local trace | Missing provisioned image returns Win32 126; no synthetic image handle | `services/modules.rs`, `module_runtime.rs`; `load_library_ex` | Trace reached lookup, no image initialization |
| 2 | `XGameRuntimeInitialize` | [Microsoft Learn](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitialize?view=gdk-2610) | No arguments, `HRESULT` in EAX | `S_OK`, DLL missing `0x89240101`; library init idempotent | `services/gaming_runtime.rs`; lifecycle unit and Scarlett fixture | Opt-in synthetic only |
| 3 | `XGameRuntimeInitializeWithOptions` | [Function](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeinitializewithoptions?view=gdk-2610), [options](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/structures/xgameruntimeoptions?view=gdk-2604), [source enum](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/enumerations/xgameruntimegameconfigsource?view=gdk-2604) | RCX points to 16 bytes: `uint32_t` source at 0, padding at 4, `char*` at 8; sources Default=0, Inline=1, File=2 | Options must agree across linked libraries; mismatch `0x89240109`; package incompatibility `0x8924010A`; default requires null string | `services/gaming_runtime.rs`; `default_options_use_guest_layout_and_reject_unmodeled_config` | Opt-in default-only synthetic path; inline/file refused |
| 4 | `XGameRuntimeUninitialize` | [Microsoft Learn](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xgameruntimeinit/functions/xgameruntimeuninitialize?view=gdk-2604), [error codes](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/errorcodes?view=gdk-2604) | No arguments, void | DLL references are counted across libraries; active objects can make failure terminal (`0x89240105`); stale handles `0x8924010C` | `services/gaming_runtime.rs`; lifecycle tests | Single-library synthetic model only |
| 5 | `XSystemGetRuntimeInfo` | [Function](https://docs.xbox.com/reference/system/xsystem/functions/xsystemgetruntimeinfo), [structure](https://docs.xbox.com/reference/system/xsystem/structs/xsystemruntimeinfo), [XVersion](https://docs.xbox.com/reference/system/xgameruntimetypes/structs/xversion) | Returns a 16-byte structure by value: two 8-byte `XVersion` values; native ARM64 Clang targeting MSVC x64 passes a hidden output pointer in RCX and reads the two fields from that pointer | Callable before initialization; `runtimeVersion` is zero if unavailable or error; available version has distinct PC meaning | `services/xsystem_runtime.rs`; authored PE and direct guest-memory tests | Opt-in synthetic, zero versions only |
| 6 | `XAsyncBlock` and XAsync | [Microsoft async model](https://learn.microsoft.com/en-us/gaming/gdk/docs/features/common/async/async-programming-model?view=gdk-2604) | 56 bytes on Win64: queue, context, callback pointers and 32-byte internal area | Caller retains block through operation; null queue uses process queue; no queue can return `E_NO_TASK_QUEUE` | `services/xasync.rs`; existing XAsync fixtures | Partial |
| 7 | `XTaskQueueCreate` | [Microsoft Learn](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xtaskqueue/functions/xtaskqueuecreate?view=gdk-2604) | Two 32-bit dispatch modes and output handle pointer | Reference-counted queue, work and completion ports; close handle releases reference | `services/gdk_queue.rs`; queue fixtures | Partial |
| 8 | D3D12 queues and fences | [Microsoft D3D12](https://learn.microsoft.com/en-us/windows/win32/direct3d12/executing-and-synchronizing-command-lists) | COM interfaces and resource contracts require separate ABI mapping | Queue submission and fence signal/wait order matter | `crates/graphics`; graphics tests | Synthetic graphics ABI, no public D3D12 guest ABI claim |

Evidence classes: **public specification** for Microsoft contracts; **local synthetic test** for Xenora results; **local trace observation** for the checkpoint. There is no Xbox hardware verification or demonstrated game execution.

The public lifecycle and runtime-info declarations above have guest ABI
implementations in the synthetic backend. That backend also exposes a module
handle and those documented exports to dynamic lookup. An authorized runtime
image is instead loaded through the existing PE loader, retaining its own
exports, initialization and module lifetime. Host-side interface providers
require explicit exact name and version support; they do not create private
guest ABI exports. No reliable public contract was found for the private
`InitializeApiImplEx2` negotiation ABI, so lookup fails with Win32 127 instead
of returning a fabricated interface. The authored image fixture checks this
failure and public lifecycle calls in both import modes.

The same boundary applies to `QueryApiImpl`, `InitializeApiImpl`,
`InitializeApiImplEx`, `XErrorReport` and `UninitializeApiImpl`. Public pages
describe the documented lifecycle and mention `XErrorReport` as an internal
reporting action, but do not publish callable signatures for these six exports.
`XENORA_MODULE_TRACE=1` identifies whether a lookup misses a synthetic
provider or the supplied image's export table. A provisioned image can provide
its own implementation and receives no synthetic replacement.
