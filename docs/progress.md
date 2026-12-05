# Engineering progress

Xenora is an experimental research project. Verified work is restricted to
independently authored synthetic programs and shaders; commercial game
execution and authentic Xbox startup are unsupported. Progress is measured by
reproducible tests, not by estimated game compatibility percentages.

## Reading the progress graphic

- **Decoded forms** counts rows marked decoded in the [status registry](status.toml), out of all rows in that reviewed gfx1030 instruction inventory.
- **Accepted Metal forms** counts rows with accepted native fixture readback, over the same inventory. See the [form-by-form results](shaders/instruction-coverage.md) and [implementation checkpoint](testing/phase-02-baseline.md#implementation-checkpoint) for class A evidence from Apple M5.

## Feature status

<!-- status:features:start -->
| Feature | Target | Implementation | Correctness | Hardware | Evidence | Limits |
| --- | --- | --- | --- | --- | --- | --- |
| native-compute | arm64 macOS | implemented | initial-native-suite-passed | verified on Apple M5 | A | Trusted MSL with bounded word buffers and an original native offscreen rendering test on Apple M5. |
| synthetic-gfx1030 | gfx1030 Wave32 | three-fixture-demo-implemented | three-way-output-passed | verified on Apple M5 | A, B | Synthetic memory contract, statically resolved forward control flow, exact positive normal FP32 only. |
| guest-graphics-path | arm64 macOS | implemented | guest-frame-readback-passed | verified on Apple M4 and Apple M1 Max | A | One instance per textured or indexed draw (a flat non-indexed draw of any positive instance count draws the image of one instance; zero instances draw nothing), a float4 position per vertex at the bound stride plus an optional float4 texture coordinate for a textured draw, R8G8B8A8 render targets and textures of at most 512 by 512 pixels, a point sampler with clamp addressing, and synchronous draw execution and readback. Flat, textured and indexed draws are triangle lists. A bounded translated-RDNA2 pipeline path also supports one root b0 constant buffer, one complete indexed multi-triangle draw per command list with D32 depth test/write, and exact 512 by 512 software-reference and native-Metal validation; scissor composition, stencil, upload/readback heaps and render target views remain outside this command path. |
| guest-frame-pipeline | arm64 macOS | implemented | guest-scene-readback-passed | verified on Apple M1 Max | A | A synthetic ABI, not Direct3D 12, with three authored programs instead of translated console shaders; triangle lists, one colour target, a bounded stencil subset, D24S8 depth kept as float, targets up to 1920 by 1080, textures up to 2048 by 2048, 128 MiB per context and eight pending submissions. No game or Xbox execution. |
| guest-cpp-path | arm64 macOS | implemented | guest-cpp-program-passed | not-applicable | A | The hosted program uses the Itanium C++ ABI guard services for thread-safe function-local statics. That program itself is built with -fno-exceptions and -fno-rtti; Microsoft FH4 exception witnesses are covered separately and remain bounded. One worker thread, one guest at a time under the deterministic cooperative scheduler, and a bounded command-line and file environment. |
| guest-audio-path | arm64 macOS | implemented | native-guest-audio-suite-passed | verified on Apple M1 Max | A | Bounded Windows audio interfaces and codecs. Voice and send filters and a built-in volume meter and reverb are covered by local CPU tests only, outside the native claims of this row, and were not compared with Windows or Xbox audio. No XAPOs implemented by a guest, capture, XMA decoding, physical waveform measurement or Xbox execution. Independent acceptance remains pending. |
| host-streaming | arm64 macOS | implemented | native-gpu-batch-suite-passed | verified on Apple M1 Max | A | Host middleware. The separate guest-dstorage-com row covers the memory-destination COM adapter; this row does not claim an authentic Xbox ABI, GPU-private or texture destination, LZ4-frame/GDeflate GPU decoding, recall of dispatched GPU work or commercial-title evidence. Independent acceptance remains pending. |
| guest-dstorage-com | arm64 macOS | implemented | local-dbt-and-interpreter-witness-passed | not-applicable |  | Public Windows DirectStorage layouts and identifiers only; memory destinations; source types memory and synthetic-VFS file; uncompressed, zlib and raw LZ4 block plus LZ4 frame through Xenora custom-format slots; no GPU/texture destination, GDeflate, Zstandard, authentic Xbox IDStorage*X ABI, asynchronous worker scheduling, real title assets or commercial-title compatibility. xcrdapi.dll!DStorageGetFactory is an explicit E_NOTIMPL stub. Independent acceptance remains pending. |
| host-media-av | arm64 macOS | implemented | native-hardware-av-sync-passed | verified on Apple M1 Max | A | Host-only original MOV/MP4/M4V and WAV fixtures. One H.264 video track, one frame per compressed sample, no independent pixel-value comparison, compressed audio, AAC, embedded MOV audio, seek, network input, Media Foundation ABI, guest registration, renderer integration, real-time guarantee, protected content, Windows or Xbox behavior. Independent acceptance remains pending. |
| xbox-execution | Xbox Series X\|S | unsupported | untested | unverified | U | Game execution, proprietary guest containers and full guest execution-mask divergence are unsupported. The console launch ABI is unknown. |
<!-- status:features:end -->

## Guest USER32 windows and messages

The deterministic USER32 model now covers Unicode classes and windows, the
`WM_NCCREATE`/`WM_CREATE` `CREATESTRUCT` handoff, `GWLP_USERDATA` and
`GWLP_WNDPROC`, bounded `cbWndExtra`, synthetic geometry and monitor queries,
same-thread `SendMessage`, a blocking `GetMessage` loop with `PostQuitMessage`,
and clock-driven `SetTimer`/`KillTimer` records including `TIMERPROC`
dispatch. It remains a headless synthetic model with no host surface,
painting, input, z-order or menu, and it has not been compared with Windows
or Xbox. An original PE witness passes locally on Apple Silicon through both
the ARM64 DBT and the x86-64 interpreter; independent acceptance is pending.
See [USER32 windows, messages and timers](runtime/thread-messages.md).

## Reproduce

Run on native Apple Silicon with Rust 1.100.0, Xcode 27.2, Python 3.11 or later and LLVM 23.1.6. The verified host was Apple M5 with macOS 27.3. Metal's safe and precise compile options must be available. Use up to four Cargo jobs total across at most two builds, one GPU workload and one fuzz or mutation campaign at a time. The final checkpoint used two Cargo jobs.

```sh
export CARGO_BUILD_JOBS=2
scripts/bootstrap.sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
scripts/assemble-fixture.sh --check
LLVM_BIN="$(brew --prefix llvm)/bin" cargo test --locked -p xenora-decoder --test gfx1030 -- --include-ignored --nocapture
scripts/test-gpu.sh
scripts/demo.sh
scripts/audit/native.sh
scripts/audit/claims.sh
scripts/audit/dependencies.sh
```

The independent CPU validation tests are part of the workspace. The native suite and optional LLVM oracle run separately so CPU-only CI can report them accurately. Final local logs are under ignored `artifacts/`. Keep the historical lab and candidate logs separate.


## GameInput v0 input path

The guest GameInput v0 COM subset is implemented over the deterministic
`xenora-gameinput` host model: current, next, previous and temporal readings
for synthetic gamepad, keyboard and mouse devices; device metadata and
app-local-id lookup; reference-counted reading/device objects; and explicit
scheduler-reentrant dispatcher callbacks with stop/unregister behavior. An
original freestanding PE32+ fixture checks exact public layouts, connection
enumeration, callback payloads and negative results under both the interpreter
and the ARM64 dynamic binary translator. The XInput slots mirror into the same
host model, and the session input publish path mirrors keyboard and mouse
state. This is synthetic host-input plumbing only: no physical HID
interception, Windows comparison, keyboard-layout translation, raw HID report,
haptic playback, force-feedback effect or commercial-title behavior is claimed.

## Synthetic frame pipeline

The [guest frame pipeline](runtime/guest-frame.md) is a second, synthetic guest
graphics interface beside the translated command path: heaps, views, mipmapped
textures, depth, instancing, multi-pass rendering and asynchronous submission
with fences, on a software reference and native Metal. Its shaders are authored
for Xenora; it translates no console shader and shows nothing about Xbox
hardware.

## Local XUser and XGameSave persistence

Original compiled x86-64 witnesses now exercise the documented local offline
subset of `XUser` and `XGameSave` through both the ARM64 dynamic translator and
the interpreter entry path. One run writes two blobs atomically and a fresh
guest instance on the same explicit save root rereads them byte-for-byte;
negative witnesses cover callback cancellation, short buffers, invalid names,
failed-update rollback, deletion and expired handles. This is local storage
only: no Xbox Live authentication, cloud synchronization, service UI, real
XUIDs, authentic console container format or commercial-title compatibility is
implemented or claimed.

## Guest DirectStorage COM

The bounded `xenora-streaming` host model now has a guest COM adapter for the
public Windows memory-destination subset. An original freestanding PE32+
witness creates the factory without the Xbox console stub, opens a
memory-source queue and a file-source queue, transfers uncompressed, zlib and
raw LZ4 payloads from memory and from synthetic-drive files into guest buffers,
completes status entries, signals real guest events, cancels tagged requests,
retrieves error records, exercises a full queue and a released-object call, and
checks that an absolute traversal path cannot leave the guest drive. The same
image runs on both the ARM64 DBT and the x86-64 interpreter. This is synthetic
local evidence: no authentic Xbox `IDStorage*X` ABI, GPU/texture destination,
GDeflate/Zstandard decoding, application-defined decompression queue,
asynchronous worker scheduling or commercial-title compatibility is claimed.

## Metal ray tracing foundation

`xenora_metal::raytracing` detects `MTLDevice.supportsRaytracing`, builds
bounded triangle and instance acceleration structures and traces ray batches
from compute. On one Apple M1 Max with Metal API and shader validation, eight
native tests matched an independently written CPU reference within the
[documented tolerance](interfaces.md#native-metal-ray-tracing-xenora_metalraytracing).
It is a host interface for authored geometry: no guest or loader path uses it,
no other GPU was tested, nothing here shows dedicated ray tracing hardware or
Xbox behaviour, and independent acceptance is pending (#2868).

## Remaining work

- Native parallel guest execution is present only as an experimental opt-in
  integration (`Scheduler::run_parallel`, `--parallel-workers`). It uses
  worker-local DBT arenas and a conservative process-wide checked-memory
  boundary; pure register-only translated work can overlap, but memory,
  atomics, translation probes and service calls serialize. Correctness
  witnesses now pass with one, two, four and eight workers, while local release
  medians on one Apple M1 Max show the memory-writing fixed workload slowing
  from about 22-23 ms cooperatively to about 36/66/65 ms with 2/4/8 native
  workers. Before it can be treated as a production multicore runtime it still
  needs a realtime in-block executable-memory mutation retirement gate, a
  page-granular memory model, audio integration, package startup support,
  priority/affinity modeling and independent validation.

See the [current limitations](../README.md#current-limitations) for the outstanding items. The active research steps are: finish the remaining RDNA2 wave execution and mesh stages, translated texture sampling, broader resource binding and synchronization. Close independent claims, status, history and review findings against the current candidates, and verify the [runtime redistribution blockers](licenses.md#runtime-redistribution-review) before closing the redistribution gate (G11).
