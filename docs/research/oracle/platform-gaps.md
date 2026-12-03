# Platform Services, Audio & Input Compatibility Gaps

**Target Branch:** `fix/wave101-109-recovery` (`0b3db00`)  
**Audited Xenora Modules:** [xnetworking.rs](../../../crates/loader/src/services/xnetworking.rs), [http_request.rs](../../../crates/loader/src/services/http_request.rs), [platform_fixture.rs](../../../crates/loader/src/services/platform_fixture.rs), [crates/profile/src/lib.rs](../../../crates/profile/src/lib.rs), [gameinput_v0.rs](../../../crates/loader/src/services/gameinput_v0.rs), [xinput.rs](../../../crates/loader/src/services/xinput.rs), [xaudio2.rs](../../../crates/loader/src/services/xaudio2.rs), [apu_memory.rs](../../../crates/loader/src/services/apu_memory.rs), [xapu_queue.rs](../../../crates/loader/src/services/xapu_queue.rs), [chad_dsp.rs](../../../crates/loader/src/services/chad_dsp.rs), [crates/gameinput/src/lib.rs](../../../crates/gameinput/src/lib.rs)

---

## 1. Platform Services Coverage Matrix

Almost all Xbox GDK platform services (`xgameruntime.dll`) currently sit **100% unregistered** in `crates/loader`, despite existing clean-room host crates (`crates/profile`, `crates/save`, `crates/package-vfs`, `crates/xtre`):

| Subsystem (`xgameruntime.dll`) | Public Functions in `docs.xbox.com` | Xenora Guest ABI Status | Notable Contract Details & Implementation Path | Priority |
| --- | ---: | --- | --- | --- |
| **XUser** (`XUser.h`) | **61** (58 funcs + 3 callbacks) | **0 registered** (host model in `crates/profile`) | `XUserAddAsync(AddDefaultUserSilently)` + `XUserGetId` / `XUserGetLocalId` / `XUserGetGamertag` / `XUserCheckPrivilege` are immediate startup calls for most GDK titles. Must expose refcounted handles tracked against `XGameRuntimeUninitialize` (`0x89240105` leak check). | **P0** |
| **XGameSave** (`XGameSave.h`) | **29** | **0 registered** (host model in `crates/save`) | Atomic multi-blob update transactions (`CreateUpdate -> SubmitBlobWrite -> SubmitUpdateAsync`), `16 MiB` blob/update bounds, `256 B` container/blob names. | **P0** |
| **XPackage** (`XPackage.h`) | **31+** | **0 registered** (host VFS in `crates/package-vfs`) | Requires `MicrosoftGame.config` v0/v1 identity/chunk table; `XPackageGetCurrentProcessPackageIdentifier`, `XPackageEnumeratePackages`, `XPackageMountWithUiAsync`. | **P1** |
| **XGame** (`XGame.h`) | **3** | **0 registered** | `XGameGetXboxTitleId(uint32_t*)` parses 8-hex-digit `<TitleId>` from `MicrosoftGame.config` (already parsed by `scripts/xbox-launch-preflight.py`). | **P1** |
| **XDisplay** (`XDisplay.h`) | **3** | **0 registered** | `XDisplayTryEnableHdrMode` (`PreferHdr=0`, `PreferRefreshRate=1` -> `XDisplayHdrModeInfo` min/max/full luminance) maps cleanly to macOS `NSScreen` EDR; `XDisplayAcquireTimeoutDeferral` maps to `IOPMAssertion`. | **P1** |
| **XGameUI** (`XGameUI.h`) | **42+** | **0 registered** | Async dialog/keyboard/picker APIs (`XGameUIShowMessageDialogAsync`, `ShowTextEntryAsync`, `ShowPlayerPickerAsync`, `ShowAchievementsAsync`). Need headless configured default responses or macOS native sheets. | **P1** |
| **XPersistentLocalStorage** | **6** | **0 registered** | `XPersistentLocalStorageGetPath`, `GetSpaceInfo` (4x `uint64_t`: free/total/used). Per-title writable cache directory inside Xenora's isolated storage scope. | **P1** |
| **XAccessibility** | **9+** | **0 registered** | Closed captions (`XClosedCaptionGetProperties`/`SetEnabled`), High Contrast (`XHighContrastGetMode` -> macOS `NSWorkspace` accessibility API), Speech-to-Text (`XSpeechToTextSendString`). | **P2** |
| **XStore** (`XStore.h`) | **77+** | **0 registered** | Store license/DLC queries; must fail closed (`unowned` / explicit test fixture entitlement) and never fabricate store purchases or signed tokens. | **P2** |
| **XGameActivation / Invite / Protocol / Event / Streaming / Launcher / SpeechSynthesizer** | **80+** across 7 headers | **0 registered** | `XGameStreamingIsStreaming()` returns `false` synchronously when not cloud-streaming; `XSpeechSynthesizer` maps cleanly to `AVSpeechSynthesizer`; `XGameActivationRegisterForEvent` delivers initial launch URI/protocol args. | **P2–P3** |
| **XNetworking** (`XNetworking.h`) | **20** | **4 implemented (`xnetworking.rs`)** | `GetConnectivityHint` (`16 B`: Level=None, Cost=Unknown, IANA=24 Loopback, initialized=1), `QueryStatistics` (`40 B` zeros), `QueryConfigurationSetting` (0), `QueryPreferredLocalUdpMultiplayerPort` (`3074`). Missing: all `*Async`, `*Register*Changed` callbacks, `SetConfigurationSetting`, and SSL/cert APIs (`QuerySecurityInformationForUrlAsync`, `VerifyServerCertificate`). | **P2** |
| **libHttpClient** (`httpClient.h`) | **85+** | **58 offline symbols (`http_request.rs`)** | Bounded offline request/response builder + `HCMock*` table matches GDK HTTP signatures cleanly (`libHttpClient.GDK.dll`). Missing: `HCWebSocket*` (Connect/Send/Close/Headers/Fragments), request body read callbacks, gzip response flags, and optional sandboxed loopback/host transport. | **P2** |
| **XCurl** (`XCurl.dll`) | **3** GDK extensions + curl | **0 registered** | `xcurl_global_init_mem`, `xcurl_global_suspend`, `xcurl_global_resume`. | **P3** |

---

## 2. Audio Subsystem Gaps (`XAudio2`, `AcpHal`, `APU`, `XAPU`, `CHAD`, `XDSP`)

### Critical Bug: Wrong Function Signatures on `AcpHal.dll`

In [apu_memory.rs](../../../crates/loader/src/services/apu_memory.rs#L205-L286), Xenora registers synthetic 3–4 argument fixture functions under the **official Microsoft `AcpHal.dll` export names**:

| Export (`AcpHal.dll`) | Official GDK Contract (`acphal.h`) | Current Xenora Signature (`apu_memory.rs`) | Impact |
| --- | --- | --- | --- |
| `AcpHalCreate` | `HRESULT AcpHalCreate(IAcpHal** acp)` (**1 arg**) | `shape_create(tag=XNOSHAP1, limit, out, reserved)` (**4 args**) | Any genuine GDK caller passing `&pHal` in `RCX` gets rejected (`UNSUPPORTED` because `RCX != 0x31504148534f4e58`) and `R9 != 0` faults/fails. |
| `AcpHalAllocateShapeContexts` | `HRESULT AcpHalAllocateShapeContexts(SHAPE_CONTEXTS* contextArrays)` (**1 arg**) | `shape_alloc(handle, count, out)` (**3 args**) | Reads `RDX`/`R8` garbage from caller registers as `count`/`out`. |
| `AcpHalReleaseShapeContexts` | `HRESULT AcpHalReleaseShapeContexts()` (**0 args**) | `shape_release(handle, ptr, count)` (**3 args**) | Corrupts caller expectation and rejects cleanup with `E_INVALIDARG`. |

In addition:
- **`IAcpHal` COM Interface (`Connect`, `Disconnect`, `GetNumMessages`, `PopMessage`, `SubmitCommand`)** and **`ApuHeapGetState`** (`apu.h`) are **Missing**.
- **`ApuAlloc` (`apu.h`)** returns `E_NOTIMPL` (`0x80004001`) whenever a caller supplies a non-null `APU_ADDRESS* physicalAddress` out-pointer (`apu_memory.rs:147`), and **`ApuFree`** traps with `IllegalInstruction(0xFE)` on unrecognized pointers.
- **`XAudio2` (`xaudio2_9.dll`):** Core vtables (`IXAudio2` 13 slots, `Voice` 19, `SourceVoice` 29, `MasteringVoice` 20) exist in [xaudio2.rs](../../../crates/loader/src/services/xaudio2.rs), **but** missing Xbox `XAudio2CreateWithSharedContexts(ppXAudio2, Flags, Processor, PXAUDIO2_SHARED_SHAPE_CONTEXTS)`, `FXLOUDNESS_PARAMETERS` / XAPO effects chain, audio capture, and Xbox Media Audio (**XMA2 `0x0166`**) packet decoding in `crates/decoder`.
- **`XApu` (`xapu.dll`) & `CHAD` (`chad.dll`):** [xapu_queue.rs](../../../crates/loader/src/services/xapu_queue.rs) (`TAG = XAP1`) and [chad_dsp.rs](../../../crates/loader/src/services/chad_dsp.rs) (`TAG = RONADSP1`) only run synthetic tagged queues with zero decoded audio payload (`XApuGetUtilization` missing; Opus/PCM hardware offload structs `XApuDecodeConvertCommand` unimplemented).
- **`XDSP` (`xdsp.h`):** All 15 SIMD FFT/interleave/polar functions (`ButterflyDIT4_*`, `DSP::FFT*`) are **inline header helpers** compiled into guest code — no DLL import needed once ARM64 DBT accurately lowers SSE/AVX intrinsics.

---

## 3. Input Subsystem Gaps (`GameInput` & `XInputOnGameInput`)

1. **GameInput Version & Vtable Divergence ([gameinput_v0.rs](../../../crates/loader/src/services/gameinput_v0.rs)):**
   - Xenora registers `GameInputCreate` (+ ordinal `#1`) on `gameinput.dll` returning a 22-slot **v0** COM object (`xenora_gameinput_v0.dll`) derived from early `microsoftconnect/GameInput` (`include/v0/GameInput.h`), including `GetTemporalReading` (slot 7), `RegisterGuideButtonCallback` (slot 10), `RegisterKeyboardLayoutCallback` (slot 11), `StopCallback` (slot 12), `FindDeviceFromObject`/`PlatformHandle` (slots 17–18), and `EnableOemDeviceSupport` (slot 20).
   - Current public `docs.xbox.com` `GameInput.h` (GDK v1/v2 `IGameInput`) documents **16 vtable slots** (3 `IUnknown` + 13 `IGameInput`), deprecating/removing those v0 slots (`deprecated/` subfolder in docs), adding `EnableBackgroundInput` and `DisableAggregateDevice`, replacing `RegisterGuideButtonCallback` with `RegisterSystemButtonCallback`, and introducing `GameInputInitialize`.
   - Supporting **both** v0 and v1/v2 `IID_IGameInput` GUIDs via `QueryInterface` tear-off vtables prevents silent vtable offset jumps across SDK eras.
2. **Disconnected Host Input Pipeline:** `gameinput_v0.rs` always returns `GAMEINPUT_E_READING_NOT_FOUND` (`0x838A0003`) / `DISCONNECTED` (`0x838A0001`) / `DEVICE_NOT_FOUND` (`0x838A0002`) with an empty device set and never fires `RegisterReadingCallback`/`RegisterDeviceCallback`. Meanwhile, `crates/gameinput` implements a working host device/reading router completely unwired from `gameinput_v0.rs`.
3. **`XInputOnGameInput` Console Extensions:** [xinput.rs](../../../crates/loader/src/services/xinput.rs) faithfully implements `xinput1_3`/`1_4`/`9_1_0`/`xinputuap` snapshots, **but** misses the GDK `XInputOnGameInput` exports in `xgameruntime.dll`: `XInputGetStateWithToken` (`framePipelineToken`), `XInputSetStateEx` (`XINPUT_VIBRATION_EX` left/right impulse trigger motors!), `XInputGetDeviceId` (`APP_LOCAL_DEVICE_ID`), `XInputGetAudioDeviceIds`, and `XInputOnGameInputInitialize`/`Uninitialize`.
