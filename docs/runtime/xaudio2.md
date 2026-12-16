# Guest audio runtime

Xenora's original audio implementation combines the safe Rust XAudio2 model
(`crates/xaudio2`), the guest ABI and memory controller (`crates/loader`), and a
native Apple Silicon PCM output crate (`crates/audio`). The scheduled guest
runtime renders audio independently of voice state queries. It produces signed
float stereo at 48 kHz from validated original guest buffers. XAudio2 and the
bounded Windows Audio Session API (WASAPI) render client share the output.

Native Core Audio output is the automatic default on supported macOS hosts:
when a scheduled guest first needs audio and no override is set, Xenora opens
the default output device and delivers the same mixed PCM to it. An automatic
device-open failure falls back to the bounded offline capture and is recorded
in `GuestAudioDiagnostics::coreaudio_fallback` (with the failure counted) —
playback is never reported as delivered when it was not. The output always
keeps the most recent two seconds of interleaved stereo PCM, accessible to
the harness through `ServicesState::take_guest_audio_samples`.
`XENORA_AUDIO_OUTPUT=coreaudio` remains available as an explicit request (an
open failure is then an error, not a fallback), and
`XENORA_AUDIO_OUTPUT=offline` selects deterministic headless capture for
tests. Any other value is an invalid-argument error. Set
`XENORA_AUDIO_INTERPOLATION=cubic` to select bounded four-point
interpolation for source samples. The default is linear. An invalid
interpolation selection is reported as an error.
XTRE hosts can select a monotonic clock with either session type's
`new_with_system_clock` constructor before running a scheduled guest.

This is a bounded Windows API research implementation. No comparison with
Windows or Xbox hardware or compatibility with commercial games is claimed.

## Guest ABI

The guest imports `XAudio2Create` or `XAudio2CreateWithVersionInfo` from
`xaudio2_9.dll`. The loader creates objects and their vtables in the guest
address space, resolves the handles with generation checks, and retains
voice tombstones until the engine is released. The public export list's
ordinal 1 is also bound to `XAudio2Create`: a guest DLL that imports
`xaudio2_9.dll` by ordinal only (as the title's Bink movie DLL does)
binds its import slot to the same handler through the ordinary
service-resolution key. Creation entries are traced (`[xaudio2] … entry`,
first 16 per method) and counted (`Diagnostics::creates` /
`voice_creates`, with refusals under their named counters), so a run log
distinguishes "sound-system open never reached XAudio2" from "reached
and refused with an HRESULT". `IUnknown` methods belong
only to the engine. The public vtable sizes are 13 entries for `IXAudio2`,
19 for `IXAudio2Voice` and `IXAudio2SubmixVoice`, 29 for
`IXAudio2SourceVoice`, and 20 for `IXAudio2MasteringVoice`.

`WAVEFORMATEX` uses an 18-byte header. A PCM voice also accepts the 16-byte
`PCMWAVEFORMAT` prefix at the end of a readable guest mapping. Compressed and
extensible formats require the exact supported extension length.

Microsoft specifies tight packing for the XAudio2 structures. The loader
reads these Windows x64 layouts with checked guest-memory accesses.

| XAUDIO2_BUFFER field | Offset | Size |
| --- | ---: | ---: |
| Flags | 0 | 4 |
| AudioBytes | 4 | 4 |
| pAudioData | 8 | 8 |
| PlayBegin | 16 | 4 |
| PlayLength | 20 | 4 |
| LoopBegin | 24 | 4 |
| LoopLength | 28 | 4 |
| LoopCount | 32 | 4 |
| pContext | 36 | 8 |

| XAUDIO2_VOICE_STATE field | Offset | Size |
| --- | ---: | ---: |
| pCurrentBufferContext | 0 | 8 |
| BuffersQueued | 8 | 4 |
| SamplesPlayed | 12 | 8 |

`XAUDIO2_VOICE_SENDS` and `XAUDIO2_SEND_DESCRIPTOR` are each 12 bytes, with a
32-bit count or flag followed by an 8-byte guest pointer. A null send list
selects the mastering voice and an empty list disconnects output. Descriptors,
matrices and channel gains are copied only after pointer and count validation.

Public sources: [buffer layout](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_buffer),
[voice state](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_voice_state),
[send list](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_voice_sends),
[voice interfaces](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nn-xaudio2-ixaudio2voice),
[boundary flags](https://learn.microsoft.com/en-us/windows/win32/xaudio2/xaudio2-boundary-values-and-flags).

## Voices and deferred operations

An engine has one mastering voice and supports bounded source and submix
voice tables. Mastering and submix formats accept any channel count up to
the documented 64-channel maximum and any rate in the documented range; a
mastering request with zero channels or a zero rate maps to stereo at
48 kHz. Engine, mastering and submix creation flags (Xbox and non-Xbox
alike) and effect chains are recorded no-ops, as the reference
implementations ignore them. Xenora bounds an engine to 256 sources, 64
submixes and 32 sends per voice. Sources can send to submixes or the
mastering voice. Submix sends must point to a later processing stage or
the mastering voice. All destinations of a voice must belong to its engine
and have the same input sample rate. Active sends keep their destination
alive. No effect or filter is modelled, but the effect-chain and
effect/filter setters answer `S_OK` as no-ops on a live voice with a
readable record, again as the reference implementations do. Source voices
accept the documented `XAUDIO2_VOICE_NOPITCH`, `XAUDIO2_VOICE_NOSRC` and
`XAUDIO2_VOICE_USEFILTER` creation flags, record them, and report them
through `GetVoiceDetails`; the mixer still sample-rate-converts a `NOSRC`
voice and applies no filter, so those flags change no audible routing
here. `XAUDIO2_VOICE_MUSIC` creation remains an explicit refusal. A voice callback
object is checked for a readable object and vtable at creation; event slots
the guest leaves unfilled are skipped at dispatch instead of refusing the
voice, so a refill-only streaming callback (the movie-sound shape) plays.

Xenora validates the finite global gain, channel gain and destination-major
matrix coefficients against the documented amplitude bounds. Each matrix
maps source channel S to destination channel D at index `source_channels * D + S`.
Mastering voices have a global gain. `SetChannelVolumes` and
`SetOutputMatrix` apply to source and submix voices. A null matrix destination
is valid when the voice has exactly one send.

`Start`, `Stop`, `ExitLoop`, `SetVolume`, `SetFrequencyRatio`,
`SetChannelVolumes` and `SetOutputMatrix` support deferred operation sets.
`CommitChanges` selects the set in submission order as one atomic change.
Commit zero selects all pending sets. Ordinary calls during an audio pass take
effect at the next pass boundary. Immediate callback gain and pitch adjustments
can affect the active buffer, while start, stop and loop-exit remain deferred
until the next pass. A stopped engine applies new commands immediately and
stopping it commits pending sets. Getters return recently requested values
even before commitment, while the renderer uses committed values. Xenora
limits pending and committed-next-pass operations together to 4,096 per
engine and refuses rerouting while an output-matrix command is pending for
that voice. Destruction removes pending commands referencing the destroyed
voice.

Public sources: [operation sets](https://learn.microsoft.com/en-us/windows/win32/xaudio2/xaudio2-operation-sets),
[submix creation](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2-createsubmixvoice),
[output voices](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voice-setoutputvoices),
[channel gains](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voice-setchannelvolumes),
[matrix indexing](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voice-setoutputmatrix),
[default channel mapping](https://learn.microsoft.com/en-us/windows/win32/xaudio2/xaudio2-default-channel-mapping).

## Formats and queued buffers

The supported linear formats are PCM8, PCM16, packed PCM24, PCM32 and finite
IEEE float32 at any channel count up to the documented 64-channel maximum,
at source rates from 1,000 to 200,000 Hz. The frame stride is derived from
the channel count and bit depth; a guest block alignment or average byte
rate that disagrees with the derived values is ignored, as the reference
implementations ignore them. WAVEFORMATEXTENSIBLE PCM and float forms are
accepted at their container bit width; the valid-bit count and speaker
mask are ignored. The Microsoft RIFF
ADPCM subset supports mono and stereo blocks with the seven standard
predictors and 32–512 samples per block. A terminal partial block must include
its complete per-channel header. The decoder reads only submitted bytes,
decodes complete payload bytes and pads the remaining decoded frames with
silence. Compressed play and loop lengths still select whole decoded blocks.
The decoder checks predictor indexes, delta, block and sample counts before
producing finite normalized PCM. Custom coefficients, WMA and other codecs
are outside this implementation. XMA1 is unsupported. The XMA2 extension is read only at its fixed public size and
checked for structural allocation and range bounds before explicit refusal.
No XMA codec or proprietary DSP is implemented.

The model checks buffer lengths, alignment, offset overflow, play/loop
regions, flags and the 64-buffer queue limit (a submission past the limit
is refused with `XAUDIO2_E_INVALID_CALL`, counted and logged at the loader
boundary). A zero-byte buffer is accepted: it enqueues, completes when the
voice reaches it, and reports a stream end when its end-of-stream flag is
set. A play length of zero plays from `PlayBegin` to the end of the
buffer. Loop fields on a buffer with a zero loop count are ignored.
Compressed-buffer regions are translated from aligned blocks to decoded
frame positions. The guest owns
audio payload bytes until the buffer completes or the voice stops or is
destroyed. The loader validates the entire readable range on submission;
the mixer obtains the required bytes through `GuestMemory` during rendering.
The model stores guest addresses and lengths. Malformed or stale bytes
produce explicit faults and source callback errors. A failed source does
not commit its failed render segment.

A completed play region releases the buffer. `Discontinuity` applies the
end-of-stream flag retroactively to the last queued buffer, as Microsoft
documents, so its completion reports a stream end and resets the sample
counter; on an empty queue it is an accepted no-op. Finite and infinite loops
retain exact frame cursors and issue loop events at the boundary. `ExitLoop`
ends the current loop pass. A stopped voice resumes from its retained cursor;
a stopped flush removes all queued buffers. A started flush preserves its
current buffer. A flush which empties the queue discards fractional resampler
progress. End-of-stream resets the stream sample counter.

Public sources: [WAVEFORMATEX](https://learn.microsoft.com/en-us/windows/win32/api/mmreg/ns-mmreg-waveformatex),
[WAVEFORMATEXTENSIBLE](https://learn.microsoft.com/en-us/windows/win32/api/mmreg/ns-mmreg-waveformatextensible),
[ADPCM overview](https://learn.microsoft.com/en-us/windows/win32/xaudio2/adpcm-overview),
[Microsoft RIFF multimedia data standards](https://www.mmsp.ece.mcgill.ca/Documents/AudioFormats/WAVE/Docs/RIFFNEW.pdf),
[public wave-format layout notes](https://github.com/microsoft/DirectXTK/wiki/Wave-Formats),
[buffer ownership](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2sourcevoice-submitsourcebuffer).

## PCM mixing and output

The renderer reads bounded spans of guest PCM or compressed blocks, tracks
fractional source progress using fixed integer phase arithmetic, and applies
frequency ratio conversion. The source and submix graph is rendered in
processing-stage order at the receiving buses' input rates. Linear
or bounded cubic source interpolation retains the logical loop-neighbor history
across quanta. Submix and mastering rate conversion uses causal linear
interpolation, with a one-input-frame delay for unequal rates. The interpolators
do not include a band-limited anti-alias filter. The device mix is
stereo at 48 kHz. Xenora's default 5.1 fold-down preserves left and right,
folds center and surrounds with `1/sqrt(2)` gain, and omits LFE. Custom send
matrices override voice-level mappings. Same-rate routing borrows its input
and per-source routing accumulates directly without a second PCM allocation.
The mixer accumulates in finite wide precision across engines and WASAPI
streams, preserving opposing gains until the final device mix is clipped.

One quantum contains 480 stereo frames. The cooperative guest scheduler
uses the monotonic ten-millisecond deadline to schedule a guest-owned
processing worker. It also considers that deadline when guest threads are
waiting. After a host stall, the scheduler advances to the next deadline
on the original timeline and records the skipped periods in `missed_quanta`.
This bounds catch-up work and avoids a burst of overdue renders. The worker dispatches callbacks through the existing Windows x64
callback task ABI. The CoreAudio pull callback touches only the lock-free
PCM ring. It never executes guest code or accesses guest memory. For older
unscheduled test entry points, a valid `GetState` renders one quantum; in a
scheduled guest it reads state without causing playback to advance.

When a callback is registered, source playback is segmented at buffer and
loop boundaries. `OnBufferStart` runs before the source bytes are read,
`OnBufferEnd` before the next buffer is read, and `OnLoopEnd`, `OnStreamEnd`
and processing-pass start/end are sequenced on the guest worker. A pass-start
callback can supply queued audio; a buffer-end callback can submit the next
buffer within the same quantum. The worker indexes callback pointers by live
voice generation and checks the guest callback vtable before each invocation. It blocks another guest thread's
voice destruction or final engine release while a callback is executing.
Creation and destruction from inside a voice callback are refused.
Callback-enabled destinations above 48 kHz are explicitly unsupported.

An engine callback recorded with `RegisterForCallbacks` is delivered by the
same worker: `OnProcessingPassStart` runs once per engine just before a
rendered pass begins, before that engine's voice events, and
`OnProcessingPassEnd` once per engine just after the pass ends, after the
voice pass-end events. Registration is refused from inside any callback, an
unfilled engine slot is skipped at dispatch, and an engine callback in flight
blocks final engine release like a voice callback does. When opening the
output or rendering a pass fails with a device-invalidated error, each
affected engine instead receives `OnCriticalError` carrying that HRESULT
after its voices' terminal errors; other render failures end the pass
normally. Passes are not manufactured for an idle engine with no started
voice and no WASAPI stream, so a silent engine produces no engine callbacks.

The native driver owns a macOS DefaultOutput AudioUnit on a separate thread.
It configures interleaved float PCM at 48 kHz and uses a fixed-capacity
single-producer, single-consumer ring with atomic frame slots. Output is
prefilled before start when possible. The callback writes its requested PCM
directly into the device buffer and initializes every underrun frame. The device callback allocates no
memory, takes no lock, and fills a shortage with silence while counting
underrun frames. Over-capacity producer submissions count rejected frames.
Stop, uninitialize and component disposal are performed on the native owner
thread. The scheduler lets queued frames drain before pausing an idle unit for reuse.
Final guest teardown requests a graceful, asynchronous drain and disposal on
the device owner thread. A one-second host-monotonic liveness/drain deadline
bounds an unresponsive output. Initial device negotiation has a five-second
response deadline, and subsequent control operations have two seconds. A failed native session refuses further native starts;
it does not silently fall back to offline playback.
The guest completion callbacks report mixer consumption, which can precede
physical device playback by the bounded ring depth. Stop and reset prevent
further synthesis or queue consumption. Already mixed frames can still reach
the device before the ring drains.

Public sources: [sample-rate conversions](https://learn.microsoft.com/en-us/windows/win32/xaudio2/xaudio2-sample-rate-conversions),
[buffer start callback](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voicecallback-onbufferstart),
[buffer end callback](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voicecallback-onbufferend),
[engine callback](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nn-xaudio2-ixaudio2enginecallback),
[voice destruction](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/nf-xaudio2-ixaudio2voice-destroyvoice),
[AudioUnit render callback](https://developer.apple.com/documentation/audiotoolbox/aurendercallback),
[Apple Audio Unit programming guide](https://developer.apple.com/library/archive/documentation/MusicAudio/Conceptual/AudioUnitProgrammingGuide/TheAudioUnit/TheAudioUnit.html).

## WASAPI shared render client

`CoCreateInstance` accepts local activation of `MMDeviceEnumerator` after
COM apartment initialization. The enumerator returns the synthetic default
render endpoint for the console, multimedia and communications roles.
`IMMDevice::Activate` supplies `IAudioClient`. The supported shared-mode
format is 48 kHz mono or stereo PCM16 or float32, including corresponding
extensible descriptions. The client allocates a bounded render buffer,
reports padding and buffer size, and exposes `IAudioRenderClient` through
`GetService`. `GetBuffer` and `ReleaseBuffer` validate the packet range,
frame count, outstanding request and calling guest thread. Thread retirement
reclaims an outstanding uncommitted packet and its zero-frame ownership before
the guest thread environment block may be reused; committed frames remain queued. Silence packets
are supported. `Start`, `Stop` and `Reset` control queued consumption.

The WASAPI endpoint feeds the same 48 kHz stereo mixer and scheduled output
as XAudio2. The implementation does not enumerate physical devices or
support capture, exclusive mode, event-driven WASAPI, session controls,
endpoint properties, or cross-apartment marshaling. See [COM services](com.md)
for the wider activation boundary.

Public sources: [shared initialization](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient-initialize),
[mix format](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient-getmixformat),
[render buffer](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiorenderclient-getbuffer),
[release buffer](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiorenderclient-releasebuffer).

## Verification and limits

The local CPU tests check hand-derived PCM vectors, deferred operations, graph
matrix orientation, mono/stereo/5.1 routing, fractional progress, sample-rate
conversion, loop seams, clipping and inaccessible guest-memory boundaries.
The guest integration tests compile original PE32+ code and exercise the
runtime through the ARM64 dynamic binary translation scheduler. The native
AudioUnit tests are explicit opt-ins separate from the headless suite. On an
Apple M1 Max running macOS 27.2.1, the scheduled guest test compared nonzero
PCM from the original callback fixture and confirmed that the CoreAudio
callback consumed frames from the native ring (class A,
CLAIM-AUDIO-M1-NATIVE-PULL). The original C++ fixture exercised 24 combined
XAudio2 and WASAPI quanta with exact PCM readback (class A,
CLAIM-GUEST-AUDIO-M1-SCHEDULED). With the native device and monotonic clock,
the combined test also verified all source frames, exact permitted sample
pairs, overlapping output and native ring consumption (class A,
CLAIM-GUEST-AUDIO-M1-NATIVE-COMBINED). A separate native test filled a paused
queue with 1,024 stereo frames, requested asynchronous finish, verified that
submission closed and all frames were consumed, and joined the disposed
AudioUnit owner (class A, CLAIM-AUDIO-M1-NATIVE-DRAIN). These are local
results and independent acceptance remains pending.

Reproduce the focused tests with:

```sh
cargo test --locked -j 4 -p xenora-xaudio2 -p xenora-audio
cargo test --locked -j 4 -p xenora-loader --test guest_xaudio2 --test guest_xaudio2_callbacks --test guest_xaudio2_fractional_clock --test guest_xaudio2_pcm_prefix --test xaudio2_services --test guest_wasapi --test wasapi_services --test guest_audio_stream
cargo test --locked -j 4 -p xenora-loader --test guest_xaudio2_callbacks guest_xaudio2_samples_reach_native_output -- --ignored
cargo test --locked -j 4 -p xenora-loader --test guest_audio_stream guest_sustains_both_audio_apis_on_native_output -- --ignored
cargo test --locked -j 2 -p xenora-xtre --test native_audio -- --ignored --test-threads=1
XENORA_AUDIO_OUTPUT=offline cargo test --locked -j 4 -p xenora-loader --test guest_audio_stream
cargo test --locked -j 4 -p xenora-audio --test output native_finish_drains_a_paused_queue_and_disposes_the_owner -- --ignored
```

Engine flags, effects, filters, WMA, XMA decoding,
spatial audio, capture and commercial Xbox execution remain unsupported.
Engine callbacks (`RegisterForCallbacks`) are recorded and delivered for the
passes the worker renders, as described above; no idle-pass callbacks are
manufactured for a silent engine.
The real-time path has bounded processing and buffering, and the reported
underrun and reject counters describe the actual output. No general latency
or zero-xrun guarantee is made.
