# Frozen probe gap classification (#2040)

This page classifies the 176 distinct unresolved import keys in the frozen
static capture `artifacts/probe-20261130-175635/`. It is a snapshot triage, not
a statement that the captured executable runs, nor a compatibility percentage.

The live registry state was re-derived at local revision `5aa47b23` (current
`origin/main` when this page was written). That registry contains nine bindings
for names in the frozen set; the other 167 are still missing there. Every
nine-bound name is `Partial`, not `Implemented`.

| Disposition | Frozen keys | Live status at `5aa47b23` | Meaning |
| --- | ---: | --- | --- |
| Already bound through merged aliases and data imports | 9 | 9 partial | Exact DLL/symbol spelling now resolves to an existing bounded handler or data cell. No new handler was added by this triage. |
| Public CRT and Microsoft C++ contracts | 57 | 57 missing | Public or well-documented ABI names. Some have open implementation work; none is treated as working in this snapshot. |
| Public Windows contracts | 5 | 5 missing | Three RTL unwind names have an exact alias issue; two named-pipe names have no exact handler or claimed slice in this triage. |
| Proprietary or undocumented console/middleware contracts | 105 | 105 missing | The static table establishes names only. Signatures, calling convention and observable behavior remain unknown or explicitly unsupported. |

The frozen capture itself reported all 176 as unresolved. That does not conflict
with the nine current bindings: the frozen file, its static report and the live
registry are different revisions and different kinds of evidence.

## Evidence boundary

- The DLL, symbol, ordinal and IAT RVA facts come from static PE inspection of
  the user-supplied candidate. The candidate was never executed here.
- The status counts come from constructing the standard live `ImportRegistry`
  offline through `crates/loader/examples/runtime_inventory.rs`. No guest
  instruction ran and no service handler was called.
- A registered `Partial` service is limited Xenora behavior. It is not agreement
  with Windows, Xbox hardware or the captured executable's expectations.
- Issue and pull-request links are work trackers, not evidence that a contract
  is implemented, reviewed or accepted.
- No proprietary SDK, restricted console documentation, copied emulator source
  or game-specific patch was used.

Reproduce the offline view; the frozen artifacts are ignored user-supplied data
and are not part of the repository:

```sh
cargo run --locked --quiet -p xenora-loader --example runtime_inventory \
  > artifacts/compat/issue2040.registry.json

python3 scripts/audit/runtime_inventory.py \
  --wanted artifacts/probe-20261130-175635/missing_imports.csv \
  --output-dir artifacts/compat/issue2040-reprobe
```

See the [gap triage](gap-triage.md), the [re-probe tool](reprobe.md), the
[live inventory](../../runtime/inventory.md) and the
[middleware coverage](../../middleware/coverage.md) for the surrounding rules.

## Already bound at `5aa47b23`

These nine names were unresolved in the frozen capture but resolve in the live
registry. They add no new behavior in this change:

| Import | Bound through |
| --- | --- |
| `api-ms-win-crt-string-l1-1-0.dll!_stricmp` | CRT string API-set alias to `ucrtbase.dll` |
| `api-ms-win-crt-string-l1-1-0.dll!_strnicmp` | CRT string API-set alias to `ucrtbase.dll` |
| `api-ms-win-crt-string-l1-1-0.dll!strcspn` | CRT string API-set alias to `ucrtbase.dll` |
| `api-ms-win-crt-string-l1-1-0.dll!strpbrk` | CRT string API-set alias to `ucrtbase.dll` |
| `api-ms-win-crt-string-l1-1-0.dll!strtok` | CRT string API-set alias to `ucrtbase.dll` |
| `api-ms-win-core-string-obsolete-l1-1-0.dll!lstrcmpW` | Obsolete core-string API-set alias to the existing `kernel32.dll!lstrcmpW` handler |
| `MSVCP140.dll!??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@` | Narrow `basic_ios` virtual-table data import |
| `MSVCP140.dll!??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@` | Wide `basic_ios` virtual-table data import |
| `MSVCP140.dll!??_7ios_base@std@@6B@` | `ios_base` virtual-table data import |

## Public CRT and Microsoft C++ contracts still missing

These 57 names are public ABI spellings. They are grouped by the module that
supplies them; the notes point to existing work rather than assigning it. This
triage does not take those slices.

### `MSVCP140.dll` — 40

- Locale, facet and character-conversion surface:
  `?_Getcat@?$codecvt@DDU_Mbstatet@@@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z`,
  `?_Getcat@?$ctype@_W@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z`,
  `?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ`,
  `?_Id_cnt@id@locale@std@@0HA`,
  `?_Init@locale@std@@CAPEAV_Locimp@12@_N@Z`,
  `?_Makeloc@_Locimp@locale@std@@CAPEAV123@AEBV_Locinfo@3@HPEAV123@PEBV23@@Z`,
  `?_New_Locimp@_Locimp@locale@std@@CAPEAV123@_N@Z`,
  `?getloc@ios_base@std@@QEBA?AVlocale@2@XZ`,
  `?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A`,
  `?id@?$ctype@_W@std@@2V0locale@2@A`,
  `?always_noconv@codecvt_base@std@@QEBA_NXZ`,
  `?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z`,
  `?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z`,
  `?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z`,
  `?widen@?$ctype@_W@std@@QEBA_WD@Z`.
  Related open work includes #1383, #1439, #1891, #1899, #1901, #1966 and #1974.
- File, stream and guard surface:
  `?_Fiopen@std@@YAPEAU_iobuf@@PEBDHH@Z`,
  `?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z`,
  `?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z`,
  `?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ`,
  `?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ`,
  `?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ`,
  `?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z`,
  `?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z`,
  `?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z`,
  `?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ`,
  `?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ`,
  `?imbue@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAA?AVlocale@2@AEBV32@@Z`,
  `?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z`.
  Related open work includes #1519, #1958, #1982 and #2029.
- Diagnostic and utility surface:
  `?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z`,
  `?_Random_device@std@@YAIXZ`,
  `?_Syserror_map@std@@YAPEBDH@Z`,
  `?_Throw_C_error@std@@YAXH@Z`,
  `?_Winerror_map@std@@YAHH@Z`,
  `?_Xbad_alloc@std@@YAXXZ`,
  `?_Xbad_function_call@std@@YAXXZ`,
  `?_Xinvalid_argument@std@@YAXPEBD@Z`,
  `?_Xlength_error@std@@YAXPEBD@Z`,
  `?_Xout_of_range@std@@YAXPEBD@Z`,
  `?_Xruntime_error@std@@YAXPEBD@Z`,
  `?uncaught_exception@std@@YA_NXZ`.
  No exact open issue was found by exact-name search; these require a separate
  public-contract slice before implementation.

### `VCRUNTIME140.dll` — 9 and `VCRUNTIME140_1.dll` — 1

- RTTI: `__RTDynamicCast`, `__std_type_info_compare` — tracked by #1454.
- Exception state and termination: `__current_exception`,
  `__current_exception_context`, `__std_exception_copy`,
  `__std_exception_destroy`, `__std_terminate` — related to #1739 and #1836.
- Pure-virtual failure: `_purecall`, `_set_purecall_handler` — tracked by #1435.
- Frame handler: `VCRUNTIME140_1.dll!__CxxFrameHandler4` — related to #1836.

### UCRT API sets — 7

- `api-ms-win-crt-stdio-l1-1-0.dll`: `__stdio_common_vfwprintf`,
  `__stdio_common_vsnwprintf_s`, `__stdio_common_vswprintf_s`,
  `__stdio_common_vswscanf`, `_set_fmode`.
  `_set_fmode` is claimed in #2041. The four common-formatted I/O entries have
  no exact open issue found by exact-name search.
- `api-ms-win-crt-runtime-l1-1-0.dll!_register_thread_local_exe_atexit_callback`
  and `api-ms-win-crt-filesystem-l1-1-0.dll!_wstat64` have no exact open issue
  found by exact-name search.

## Public Windows contracts still missing

- `api-ms-win-core-rtlsupport-l1-1-0.dll!RtlCaptureContext`,
  `RtlLookupFunctionEntry` and `RtlVirtualUnwind`: three public Win64 unwind
  spellings with existing canonical kernel32 implementations under other names;
  exact API-set binding is the scope of #1706. They are not taken here.
- `api-ms-win-core-namedpipe-l1-1-0.dll!SetNamedPipeHandleState` and
  `WaitNamedPipeW`: public Win32 named-pipe spellings. No exact handler or
  claimed slice was found in this triage; a future implementation must derive
  the bounded contract from public documentation and add an original witness.

## Proprietary or undocumented contracts: explicitly unsupported

These 105 keys are a census of imported names, not an implementation backlog.
The frozen table does not establish signatures, calling conventions or behavior.
The existing [middleware coverage](../../middleware/coverage.md) marks the
relevant Bink and console graphics surfaces unsupported; the rest remain
research-only until authoritative public contracts exist. No handler is added,
and no zero-return or silent-success stub is acceptable.

### `libHttpClient.GDK.dll` — 38

`HCCleanupAsync`, `HCHttpCallCloseHandle`, `HCHttpCallCreate`,
`HCHttpCallDuplicateHandle`, `HCHttpCallGetRequestUrl`,
`HCHttpCallPerformAsync`, `HCHttpCallRequestGetHeaderAtIndex`,
`HCHttpCallRequestGetNumHeaders`, `HCHttpCallRequestGetRequestBodyBytes`,
`HCHttpCallRequestGetRetryAllowed`, `HCHttpCallRequestGetRetryCacheId`,
`HCHttpCallRequestGetRetryDelay`, `HCHttpCallRequestGetTimeout`,
`HCHttpCallRequestGetTimeoutWindow`, `HCHttpCallRequestGetUrl`,
`HCHttpCallRequestSetHeader`, `HCHttpCallRequestSetRequestBodyBytes`,
`HCHttpCallRequestSetRequestBodyString`,
`HCHttpCallRequestSetRetryAllowed`, `HCHttpCallRequestSetRetryCacheId`,
`HCHttpCallRequestSetRetryDelay`, `HCHttpCallRequestSetTimeout`,
`HCHttpCallRequestSetTimeoutWindow`, `HCHttpCallRequestSetUrl`,
`HCHttpCallResponseGetHeader`, `HCHttpCallResponseGetHeaderAtIndex`,
`HCHttpCallResponseGetNetworkErrorCode`, `HCHttpCallResponseGetNumHeaders`,
`HCHttpCallResponseGetPlatformNetworkErrorMessage`,
`HCHttpCallResponseGetResponseBodyBytes`,
`HCHttpCallResponseGetResponseBodyBytesSize`,
`HCHttpCallResponseGetResponseString`, `HCHttpCallResponseGetStatusCode`,
`HCHttpCallSetTracing`, `HCInitialize`, `HCSettingsGetTraceLevel`,
`HCTraceImplMessage`, `HCTraceSetEtwEnabled`.

Public handle and URL research exists in #1467, but that does not bind or
implement this console HTTP ABI.

### `Bink2Scarlett.dll` — 23

`BinkClose`, `BinkDoFrame`, `BinkDoFrameAsyncMulti`, `BinkDoFrameAsyncWait`,
`BinkFreeGlobals`, `BinkGetFrameBuffersInfo`, `BinkGetKeyFrame`,
`BinkGetPlatformInfo`, `BinkGoto`, `BinkNextFrame`, `BinkOpenWithOptions`,
`BinkPause`, `BinkRegisterFrameBuffers`,
`BinkRequestStopAsyncThreadsMulti`, `BinkSetMemory`, `BinkSetOSFileCallbacks`,
`BinkSetSoundSystem`, `BinkSetVolume`, `BinkSetWillLoop`, `BinkShouldSkip`,
`BinkStartAsyncThread`, `BinkWait`, `BinkWaitStopAsyncThreadsMulti`.

Bink and console video ABI compatibility are explicitly unsupported.

### Xbox audio and hardware DSP — 19

- `AcpHal.dll` — 9: `AcpHalAllocateShapeContexts`, `AcpHalCreate`,
  `AcpHalReleaseShapeContexts`, `ApuAlloc`, `ApuCreateHeap`, `ApuFree`,
  `ApuIsVirtualAddressValid`, `ApuMapApuAddress`, `ApuMapVirtualAddress`.
- `chad.dll` — 5: `XDspActivate`, `XDspConnectWithMaximumStreamLimit`,
  `XDspDeactivate`, `XDspDisconnect`, `XDspSubmitCommand`.
- `xapu.dll` — 5: `XApuConnect`, `XApuDequeueResult`, `XApuDisconnect`,
  `XApuEnqueueCommand`, `XApuGetResultCount`.

### Xbox graphics and compute — 16

- `XboxBvhBuilder.dll` — 7:
  `??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z`,
  `??1XboxBvhBuilder@@QEAA@XZ`,
  `?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z`,
  `?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z`,
  `?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z`,
  `?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z`,
  `?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z`.
- `amd_fidelityfx_loader_xbox.dll` — 4: `ffxCreateContext`,
  `ffxDestroyContext`, `ffxDispatch`, `ffxQuery`.
- `d3d12_xs.dll` — 3: `D3D12ConfigureVirtualMemoryX`,
  `D3D12SerializeVersionedRootSignature`, `D3D12XboxCreateDevice`.
- `xg_xs.dll` — 2: `XGCreateTextureComputer`, `XGSuggestSwizzleMode`.

### Media Foundation — 7

- `MFPlat.DLL` — 6: `MFCreateAttributes`, `MFCreateMediaType`,
  `MFCreateSourceResolver`, `MFGetSystemTime`, `MFShutdown`, `MFStartup`.
- `MFReadWrite.dll` — 1: `MFCreateSourceReaderFromMediaSource`.

Issue #1419 covers a narrow Media Foundation clock and attribute store, not a
complete Media Foundation ABI or these exact imports.

### Other console-specific imports — 2

- `GameInput.dll!Ordinal#1`: an ordinal import whose exact console-family
  contract is not established by the static table.
- `XCRDAPI.dll!DStorageGetFactory`: no public in-repo contract for this console
  factory.

The proprietary totals are 38 + 23 + 19 + 16 + 7 + 2 = 105.

## Definition of done for any future slice

1. Derive current binding status from a fresh live registry snapshot.
2. Cover the exact DLL spelling, symbol or ordinal, including API-set aliases.
3. Derive semantics from public documentation or an explicitly synthetic
   contract; refuse unsupported paths instead of silently succeeding.
4. Add an original guest witness and focused test, then update the generated
   inventory and changelog in the same change.
5. State the evidence boundary. A bound static slot is not Windows agreement,
   Xbox hardware evidence, game compatibility or independent acceptance.
