# Native audio DSP utilities

`crates/audio-dsp` contains original, host-native DSP building blocks for
future Xenora audio effects. They are utilities only. The crate does not
implement XAudio2 effect chains, XAPO interfaces, per-send output filters,
Xbox DSP behavior or commercial-game compatibility.

## Implemented primitives

- Biquad filters using the public Audio EQ Cookbook bilinear-transform
  coefficient formulae: low-pass, high-pass, constant-peak band-pass, notch
  and parametric peaking.
- A multichannel double-precision state-variable filter using the public
  XAudio2 normalized-frequency and reciprocal-Q domain. This is available as
  a Xenora utility; this document does not claim bit-exact Microsoft DSP
  behavior.
- A channel-linked feed-forward compressor with attack/release envelope
  smoothing, hard or soft knee and makeup gain, plus a zero-lookahead limiter
  with a hard output ceiling.
- A bounded fractional delay line with feedback and wet/dry mixing.
- An original Schroeder-style environmental reverberator using parallel
  normalized feedback combs followed by series allpass diffusion.
- A streaming multichannel band-limited resampler using an original finite
  Blackman-windowed sinc implementation. Balanced, High and Studio quality
  modes use 16, 32 or 64 nominal sinc zero crossings on each side of the
  kernel. Output times are tracked as exact rational input-frame positions;
  downsampling dilates the kernel so its passband remains below the
  destination Nyquist frequency. Input/output rate ratios are bounded to
  `1/8..=8`, covering the common 24, 32, 44.1, 48, 88.2 and 96 kHz rates.

All processors validate finite input, sample rates, channel counts, parameter
ranges and whole interleaved frames. Processing calls are frame-count bounded,
perform no allocation after construction or after streaming buffers have
reached their steady capacity, keep independent channel state and flush tiny
recursive state to avoid denormal-heavy tails. Recursive state that would
become non-finite is reset to zero rather than allowed to propagate NaN.

The resampler is a stream primitive rather than a voice graph: callers supply
interleaved input and output slices and receive exact consumed/produced frame
accounting. If output space fills, unaccepted input can be presented again
after draining output. Marking input complete flushes the finite-filter tail
with zero padding outside the stream. For `N` input frames the final output
count is exactly `ceil(N * output_rate / input_rate)` under that explicit
contract. Coefficient phases are precomputed when the reduced rational rate
has a practical table size; unusually large denominators fall back to direct
bounded evaluation. The causal algorithmic filter latency is exposed in input
frames, but source-loop stitching, guest sample accounting and mixer/device
latency remain integration responsibilities outside this crate.

## Public algorithm references

- Robert Bristow-Johnson, [Audio EQ Cookbook](https://webaudio.github.io/Audio-EQ-Cookbook/audio-eq-cookbook.html).
- Microsoft Learn, [`XAUDIO2_FILTER_PARAMETERS`](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_filter_parameters).
- Giannoulis, Massberg and Reiss, [Digital Dynamic Range Compressor Design](https://joshreiss.github.io/documents/2012/GiannoulisMassbergReiss-dynamicrangecompression-JAES2012.pdf).
- Julius O. Smith, [Schroeder Reverberators](https://ccrma.stanford.edu/~jos/pasp/Schroeder_Reverberators.html).
- Julius O. Smith, [Windowed Sinc Interpolation](https://ccrma.stanford.edu/~jos/smithbook/Windowed_Sinc_Interpolation.html).

## Verification

The independent regression suite uses Python-derived golden vectors rather
than expectations produced by the Rust implementation. It covers impulse
responses, stereo state isolation, coefficient updates and reset, attack and
release behavior, soft-knee static curves, limiter channel linking, fractional
delay positions and reverb finiteness over long runs. Resampler coverage adds
an independently generated impulse vector, exact rational output counts,
transparent equal-rate conversion, stable interior gain, anti-alias rejection
above destination Nyquist, chunk/output-splitting invariance, reset identity,
extreme finite-input safety, malformed-input refusal and the uncached
large-denominator evaluation path.

```sh
cargo test --locked -j 4 -p xenora-audio-dsp
cargo clippy -p xenora-audio-dsp --all-targets -- -D warnings
cargo run --release -p xenora-audio-dsp --example resonance_bench
```

On an Apple M1 Max running macOS 27.2.1, one local release-mode measurement
for a 480-frame stereo quantum produced median/P95 times of 7,375/7,875 ns
for the state-variable filter, 6,334/6,709 ns for one biquad, 9,416/11,041 ns
for the compressor and 9,417/9,792 ns for the reverb. A follow-up local
measurement for the resampler produced 29,125/32,833 ns for Balanced
44.1-to-48 kHz stereo, 51,959/64,833 ns for High 44.1-to-48 kHz stereo and
105,666/130,542 ns for High 96-to-48 kHz stereo per 480-frame output quantum.
These are synthetic single-thread results without guest scheduling or device
output; they are not latency guarantees and cannot be extrapolated to
commercial games.

## Remaining limits

XAudio2 one-pole filters, voice/output filter integration, source-loop-aware
rate conversion, effect chains, APOs, environmental audio compatibility,
XMA/WMA decoding, spatial audio and commercial-game execution remain
unsupported. The resampler utility is not yet connected to the separately
owned PCM mixer or XAudio2 runtime. No Microsoft implementation, Xbox
hardware or proprietary reference output was used.
