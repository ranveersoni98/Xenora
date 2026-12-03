# Live guest presentation

The **Guest Presentation** window in `Xenora.app` displays the frames an
authored PE guest produces while it runs, as it produces them. The guest itself
executes in the `xenora-pe-session` child process, so guest execution never
occupies the app's UI thread; the window only transports, verifies and draws the
result.

This page describes the live path, its wire format, its input model and its
honest limits. It does not claim commercial game support: a guest must link the
[Xenora session ABI](authored-pe-session.md#guest-contract) to be shown here.

## What "live" means for this ABI

The authored-session ABI is request/response. The guest calls
`XenoraSessionNextInput`, renders exactly one supported frame in response, calls
`XenoraSessionPresent`, and returns to its next input boundary. A session
accepts up to 64 inputs and frames of at most 256×256 pixels.

Live presentation therefore means: every genuine guest frame appears in a
window as soon as the guest has finished rendering it. It is not a free-running
60 Hz loop, and Xenora never fabricates a frame to keep the window busy. When the
guest has nothing new to show, the window keeps the last verified frame and says
so.

Because the guest renders only in response to input, the host drives the
display: it sends one input word at a time and waits for the corresponding
frame. That pacing also bounds buffering. There is never more than one frame in
flight, so no frame has to be dropped to stay in sync.

## Architecture

```
 authored PE guest                 xenora-pe-session                 Xenora.app
 ─────────────────                 ─────────────────                 ──────────
 NextInput ──► render ──► Present ──► XPF1 frames ──► pipe ──► LiveGuestStreamDecoder
                                                                      │
                                                     LiveGuestSessionModel (MainActor)
                                                                      │
                                                          MetalGuestSurface (MTKView)
```

| Piece | Location | Responsibility |
| --- | --- | --- |
| Binary framing | `crates/cli/src/bin/xenora-pe-session/present.rs` | Bounded message encoding and decoding for `--present`. |
| Supervisor output | `crates/cli/src/bin/xenora-pe-session/host_output.rs`, `supervisor.rs` | Chooses binary output, stamps each frame with monotonic presentation time. |
| Process driver | `app/Sources/Xenora/LiveGuestSession.swift` | Launches the child, reads the stream and diagnostics, coordinates shutdown. |
| Decoder and types | `app/Sources/Xenora/LiveGuestPresentation.swift` | Verifies magic, sequence, dimensions and SHA-256; input word; statistics; resource policy. |
| Session model | `app/Sources/Xenora/LiveGuestDisplayModel.swift` | Phase machine, input pacing, pause/resume/stop, controller polling, diagnostics. |
| Frame transport | `app/Sources/Xenora/GuestFrameTransport.swift` | Frame validation, the three-texture upload ring, frame counts and display timing. |
| Surface | `app/Sources/Xenora/MetalGuestSurface.swift` | Uploads the newest frame, draws it and records when the system showed it. |
| Window | `app/Sources/Xenora/LiveGuestDisplayView.swift`, `main.swift` | Controls, statistics, waiting state, fullscreen. |

The line-protocol behavior of `xenora-pe-session` is unchanged. `--present`
adds the binary framing described below and is mutually exclusive with
`--pixels` and `--worker`.

## Wire format

The supervisor writes the four ASCII bytes `XPF1` once, before its first
message. Every message is:

| Field | Size | Meaning |
| --- | --- | --- |
| tag | 1 byte | `R` ready, `F` frame, `D` done |
| length | 4 bytes, little-endian `u32` | Payload size |
| payload | `length` bytes | Tag-specific body |

* `R` has an empty payload and is written once, after guest startup.
* `F` carries `sequence: u64`, `width: u32`, `height: u32`,
  `presented_ns: u64`, a 32-byte SHA-256 of the pixels, then
  `width × height × 4` RGBA8 bytes. `sequence` starts at 1 and increases by one
  per frame. `presented_ns` is the supervisor's monotonic time when it accepted
  the frame.
* `D` carries `frames: u64`, the number of frames the supervisor delivered, and
  is written once after clean guest completion.

The largest legal payload is `56 + 256 × 256 × 4` bytes. A message with a
larger declared length is a protocol error, not a reason to allocate.

## Decoding and verification

`LiveGuestStreamDecoder` walks the stream incrementally, retains partial input,
and hands over only complete messages. Before a frame is exposed to the UI it
must:

1. follow the `XPF1` magic and a `R` message;
2. carry the next expected sequence number;
3. declare width and height in `1...256`;
4. contain exactly `width × height × 4` pixel bytes;
5. match its own SHA-256.

A violation stops the session with a specific message; the frame is never drawn.
The terminal `D` count must also equal the number of frames presented.

`XPF1` is a host-internal transport between two Xenora components. It is not a
guest-visible format, not a screenshot format, and carries no colour conversion:
the bytes are the RGBA8 pixels the guest's session presentation produced.

## Input

The session ABI forwards one unsigned 32-bit word per input.

| Bit | Meaning |
| --- | --- |
| 0–5 | `XENORA_INPUT_RIGHT`, `LEFT`, `UP`, `DOWN`, `ACTION_A`, `ACTION_B` |
| 6 | Primary mouse button |
| 7 | Secondary mouse button |

Keyboard and controller sources combine into that word, so pressing an arrow key
and a controller direction at the same time does not cancel either. Pointer
position is tracked for the window's own display but is **not** forwarded: the
current ABI has no field for mouse motion. Do not assume a guest sees cursor
movement.

The window forwards input only while the guest is at its input boundary. A new
input word is sent when it differs from the previous one or when the session
starts; identical repeated input does not generate frames. Keyboard mappings:

| Key | Bit |
| --- | --- |
| Left/Right/Up/Down arrows | Direction bits |
| `A` or Space | Action A |
| `S` or Return | Action B |
| Left/Right mouse button | Mouse bits 6 and 7 |

## Statistics

The statistics bar reports:

* **Frames** — verified frames presented.
* **Guest cadence** — frames per second over the guest's last second of
  `presented_ns`. This measures how fast the guest produced frames; it is not a
  display refresh rate.
* **Last frame**, **Average** — intervals between accepted frames on the
  supervisor's clock.
* **Transferred** — RGBA bytes received.
* **Shown** — frames the window uploaded and drew at least once.
* **Display latency** — median and 95th percentile over the last 120 frames,
  from the window receiving a frame to the system reporting it on screen (see
  [Frame transport and display timing](#frame-transport-and-display-timing)).
  It does not include the guest's rendering time or the pipe transfer.

A line under the statistics appears when frames were replaced before they
were drawn, when a frame was rejected, or when the system reported a drawable
as never shown. Frame counts and latency restart with each session.

The window keeps at most one frame waiting to be drawn and at most three upload
textures, so memory use is bounded for a given guest resolution regardless of
how long the session runs. A resolution change reallocates only the textures
that frames at the new size are written into. The surface letterboxes or
pillarboxes to preserve square guest pixels. When MetalFX upscaling is
selected and in use, the window also holds one MetalFX scaler and one private
output texture at the on-screen size. See
[MetalFX upscaling in the Guest Presentation window](../app/metalfx-presentation.md).

## Frame transport and display timing

Guest frames arrive as bytes in app memory and are copied into a shared Metal
texture with `MTLTexture.replace`. That copy happens on the CPU immediately.
Metal does not order it against command buffers already submitted, so
overwriting a texture that an earlier command buffer still samples can change
what that command buffer draws. Before this change the window used a single
texture and had that hazard.

The window now uploads into a ring of three textures
(`GuestFrameUploadRing`). Each texture records the command buffers that
sample it. A frame is written only into a texture whose command buffers have
all completed or failed, and never into the texture currently on screen. If
no such texture exists, the frame waits and the window draws the previous
frame again; the wait is counted. Nothing blocks the main thread.

* **Newest frame wins.** When a frame arrives while another is still waiting,
  the newer frame replaces it and the older one is counted as superseded. The
  window never builds a queue. The guest itself still has at most one frame in
  flight; supersession happens only when the window draws less often than
  frames arrive.
* **Repeated frames are ignored.** A frame with the same sequence number,
  presentation time and SHA-256 digest as the last accepted one is not
  uploaded again. Sequence numbers restart with each session, so the
  presentation time keeps frames of different sessions distinct.
* **Malformed frames are rejected.** The stream decoder already verifies each
  frame, but the surface checks again that both sides are 1 to 16,384 pixels
  and that the byte count is exactly width × height × 4 before copying. A
  rejected frame is counted, its reason is shown, and the previous frame stays
  on screen.
* **Drawing is on demand.** The view draws when a new frame arrives, when the
  window changes, or when a waiting frame can be uploaded after earlier GPU
  work finishes. Frames come from a request/response session rather than a
  continuous render loop, so the window does not use a display-link loop or a
  frame-rate limit.

Display latency is measured with `MTLDrawable.addPresentedHandler`. The
window notes `CACurrentMediaTime()` when it accepts a frame, and the handler
reports the drawable's `presentedTime` on the same host clock. A
`presentedTime` of zero means the system never showed that drawable, for
example because the window was hidden; those draws are counted, not timed.
Negative or non-finite intervals are discarded instead of clamped. The window
updates its statistics at most every 250 ms, with a final update once activity
stops.

## Pause, resume, stop and shutdown

* **Pause** stops sending input. The guest waits at its input boundary; any
  input raised while paused is retained and sent on resume.
* **Resume** returns to the boundary and continues from the current input word.
* **Stop** closes the session input. The supervisor turns that into a guest
  Stop, the guest releases its resources and calls `XenoraSessionFinish`, and the
  launcher reports `done` and exits.
* Closing the window cancels an active session: the output pipe is disconnected
  first, then the input, so the supervisor abandons the session instead of
  publishing a result.
* **Restart** is serialized. The old process is cancelled and reaped before
  the replacement starts, so one window cannot run overlapping guests. Every
  start attempt receives a fresh session identity and resets frame transport
  statistics. Cancelling the window while a restart is waiting abandons that
  restart rather than launching a hidden replacement.

The window waits for the launcher to exit and reports its status. If the
launcher does not exit within the shutdown grace, the app escalates to `SIGTERM`
and then `SIGKILL` and says that it had to.

## Window controls, information and capture

The session information disclosure shows the selected executable, backend,
session identity, bounded input count, current frame hash and controller. The
aspect control offers the default aspect-preserving fit or an explicitly
labelled stretch-to-window mode; stretch may distort the image and says so by
its name. An optional performance overlay reports measured guest cadence,
display latency and the scaling path; it does not estimate unmeasured
performance.

Screenshot saves the exact unscaled guest RGBA frame as a PNG in
`Pictures/Xenora`. It is not a host window capture and contains no overlay,
scaling, chrome or composited desktop pixels.

## Waiting for the first frame

After `R`, the window shows **Waiting for the guest's first frame** until a
verified frame arrives. It sends the resting input word once so a guest that
waits for input renders its first genuine frame. The window never displays a
placeholder image, a synthetic gradient or a mock frame in place of guest
output.

## Failure reporting

Errors keep their origin:

* a launcher that cannot start, or a missing bundled helper, fails before any
  guest runs;
* a guest that violates the ABI (for example, requesting a second input before
  presenting) surfaces the supervisor's diagnostics verbatim;
* a malformed, out-of-order, undersized or digest-mismatched frame fails the
  session instead of being drawn;
* a non-zero launcher exit shows the launcher's standard-error text in the
  **Launcher diagnostics** disclosure.

## Resource policy

Apple Silicon has unified memory, so the surface writes directly into a shared
`rgba8Unorm` texture; the app does not copy through a discrete-memory staging
buffer. The window retains at most one waiting frame and three upload
textures, plus the MetalFX output texture while MetalFX upscaling is in use. At launch it reads the
Metal device's recommended working-set size and refuses to start if the largest
frame the ABI permits would not fit that budget, rather than failing mid-frame.

## Running it

From the repository root:

```sh
sh fixtures/pe/authored-session/build-authored-session.sh artifacts/authored-session
cargo build --locked -p xenora --bin xenora-pe-session
printf '0\n' | ./target/debug/xenora-pe-session --experimental \
    --pe artifacts/authored-session/authored-session.exe \
    --graphics-backend metal --present --deterministic-clock | xxd | head
```

Then open **File ▸ Open Guest Presentation** (`⇧⌘G`), choose an authored
executable, and press **Start**. **Start** launches the bundled
`xenora-pe-session`; `XENORA_PE_SESSION` overrides its path for development.
Set `XENORA_LIVE_DEBUG=1` to trace transport events to standard error.

## Verification boundary

Local Apple Silicon checks as of this change:

* Rust unit tests for the `XPF1` encoder/decoder and CLI integration tests that
  read real 4×3 and 64×64 fixture streams, verify sequences, dimensions, SHA-256,
  monotonic presentation time and clean completion.
* Swift tests for the decoder (partial input, sequence gaps, digest mismatch,
  oversized messages, resolution changes), input composition, statistics,
  resource policy, aspect-fit/stretch maths and PNG encoding.
* Swift session tests that launch the real authored-session fixtures, check the
  first frame's digest, forward a button press and confirm the guest's clean
  `done` and exit.
* Swift session tests that the 64×64 fixture transfers a 16 KiB frame and that a
  guest violating the ABI fails with the launcher's diagnostics.
* Swift Metal tests (`GuestFrameTransportTests`) that run on the GPU with Metal
  API and shader validation. They encode one frame, deliver a second before
  either command buffer runs, and check each target shows its own frame. They
  also cover the wait when all three textures are in use, newest-frame
  replacement, ignored repeats, rejected frames, texture reuse and
  reallocation, and statistics reset. CPU tests cover frame validation and the
  latency percentiles. With the ring reduced to one texture, the first test
  fails because the earlier command buffer draws the later frame.
* An opt-in Metal run (`XENORA_PE_SESSION_TEST_METAL=1`) that renders the same
  guest through both backends and compares the transported pixels byte for byte.
  It passed locally on Apple Silicon; it is not part of the default gate because
  it needs a GPU.

Not verified here: any commercial game, any original Xbox executable, Windows
behavior, or Xbox hardware. The SwiftUI window's own drawing is covered by its
aspect/stretch tests and by the app build; continuous GPU presentation on every
Apple Silicon generation is not claimed.
