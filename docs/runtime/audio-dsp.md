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

All processors validate finite input, sample rates, channel counts, parameter
ranges and whole interleaved frames. Processing calls are frame-count bounded,
perform no allocation after construction, keep independent channel state and
flush tiny recursive state to avoid denormal-heavy tails. Recursive state that
would become non-finite is reset to zero rather than allowed to propagate NaN.

## Public algorithm references

- Robert Bristow-Johnson, [Audio EQ Cookbook](https://webaudio.github.io/Audio-EQ-Cookbook/audio-eq-cookbook.html).
- Microsoft Learn, [`XAUDIO2_FILTER_PARAMETERS`](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_filter_parameters).
- Giannoulis, Massberg and Reiss, [Digital Dynamic Range Compressor Design](https://joshreiss.github.io/documents/2012/GiannoulisMassbergReiss-dynamicrangecompression-JAES2012.pdf).
- Julius O. Smith, [Schroeder Reverberators](https://ccrma.stanford.edu/~jos/pasp/Schroeder_Reverberators.html).

## Verification

The independent regression suite uses Python-derived golden vectors rather
than expectations produced by the Rust implementation. It covers impulse
responses, stereo state isolation, coefficient updates and reset, attack and
release behavior, soft-knee static curves, limiter channel linking, fractional
delay positions, reverb finiteness over long runs and malformed-input refusal.

```sh
cargo test --locked -j 4 -p xenora-audio-dsp
cargo clippy -p xenora-audio-dsp --all-targets -- -D warnings
cargo run --release -p xenora-audio-dsp --example resonance_bench
```

On an Apple M1 Max running macOS 27.2.1, one local release-mode measurement
for a 480-frame stereo quantum produced median/P95 times of 7,375/7,875 ns
for the state-variable filter, 6,334/6,709 ns for one biquad, 9,416/11,041 ns
for the compressor and 9,417/9,792 ns for the reverb. These are synthetic
single-thread results without guest scheduling or device output; they are not
latency guarantees and cannot be extrapolated to commercial games.

## Remaining limits

XAudio2 one-pole filters, voice/output filter integration, effect chains,
APOs, environmental audio compatibility, XMA/WMA decoding, spatial audio and
commercial-game execution remain unsupported. No Microsoft implementation,
Xbox hardware or proprietary reference output was used.
