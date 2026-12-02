# Host audio/video synchronization core

`xenora-media` is an original host-side middleware core for deterministic
timestamp synchronization. It uses an audio sample clock as the master clock
and makes bounded decisions for decoded video frames supplied in presentation
order. The crate is safe Rust, has no external dependencies and forbids unsafe
code.

This is not a Media Foundation implementation. It has no guest ABI, COM object,
source reader, byte stream, codec, container parser, AVFoundation or
VideoToolbox integration, protected-content path or Xbox compatibility claim.
Its purpose is to provide a testable synchronization primitive that a future,
separately coordinated media integration may use.

## Time and master clock

Media timestamps use 100-nanosecond integer units. A stream duration may be
zero, which explicitly models a zero-duration stream. Nonzero streams are
bounded to twenty-four hours. The audio sample rate must be between 8,000 and
384,000 Hz.

The master position is computed from the total sample count with exact integer
arithmetic. A single-sample position is truncated to whole 100-nanosecond
units, but the truncation is recomputed from the total count rather than added
to the previous position. Rounding therefore does not accumulate. One call may
advance at most ten minutes of samples at the configured rate. The clock clamps
at the declared stream duration instead of running past it or overflowing.
Pausing makes clock advancement a no-op; resuming continues from the same
position.

## Timestamped frame queue

A caller supplies opaque frame identifiers, presentation timestamps and positive
frame durations. The bounded queue accepts at most 32 frames by default; a
smaller capacity may be configured. Validation rejects:

- zero-duration frames;
- frame durations above sixty seconds;
- timestamp arithmetic overflow;
- frames extending beyond the stream duration;
- regressed or overlapping presentation timestamps;
- frames queued after input was finished;
- frames in a zero-duration stream;
- a full queue.

Gaps between frames are permitted because real video streams may be sparse.
The caller owns compressed-bitstream parsing and decode ordering and must feed
frames in presentation order.

## Decisions

`AvSynchronizer::evaluate` is deterministic and stateful. It returns one of:

- `WaitingForFrame` when input is unfinished and no frame is queued;
- `Paused` while playback is paused;
- `Hold` when the next frame is in the future, or after the final presented
  frame until its duration expires;
- `Present` when the frame is due, including lateness up to the configured
  tolerance;
- `Drop` when the master clock is beyond the frame end plus that tolerance;
- `LoopRestarted` after end of input when a finite or infinite loop remains;
- `EndOfStream` when input is finished, the queue is empty, the final frame
  duration has expired and no loop remains.

`Present` and `Drop` consume one frame. `Hold` does not. While a presented
frame remains inside its duration, an empty queue still reports `Hold` for that
frame; `WaitingForFrame` means there is no active frame either. The default
lateness tolerance is 20 ms and may be configured up to ten seconds. A stale
frame is dropped when a queued newer frame is already due, even if the stale
frame is inside that tolerance. This is a host-side scheduling policy, not a
real-time guarantee and not a Windows Media Foundation compatibility claim.

## Seek, pause and looping

`seek_units` accepts positions inside the declared stream duration, clears
not-yet-presented frames, forgets the finished-input state and moves the master
clock to that position. The caller is responsible for replacing its decoder or
reader and feeding replacement frames after the seek. Out-of-range seeks fail
without changing state.

`LoopMode::Count(n)` means `n` additional passes after the first pass.
`LoopMode::Forever` repeats indefinitely. At a loop restart the clock returns
to zero and the input-finished state is cleared so the caller can queue the
same presentation timestamps for the new pass. Zero-duration streams cannot
loop because they would never make progress.

## Lifecycle and concurrency

The synchronizer is internally synchronized and may be cloned or shared between
producer and clock threads. `close` expires subsequent operations. A poisoned
lock is reported rather than hidden. The core performs bounded work per call;
it does not spawn threads, sleep or block a UI or render thread.

## Verification

The crate tests cover exact non-accumulating clock conversion, hold, present,
late-present and drop boundaries, malformed timestamps, stream-duration bounds,
queue capacity, EOF after the final frame duration, pause/resume, seek reset
and rejection, finite looping, zero-duration behavior, close expiry, concurrent
producer/clock use, and 10,000 sequential frame-decision cycles. A deterministic
512-case adversarial timestamp corpus compares acceptance with an independent
validation predicate across overflow, overlap, stream-end, queue-capacity and
extreme-duration inputs. The concurrency regression also bounds producer waits
and yields in the consumer loop so scheduler starvation fails explicitly instead
of hanging the test.

Local verification command:

```text
cargo test --locked -p xenora-media
```

Evidence is original synthetic timestamp input on Apple Silicon only. It does
not establish decoder correctness, Windows behavior, Xbox behavior or
commercial-title media compatibility.
