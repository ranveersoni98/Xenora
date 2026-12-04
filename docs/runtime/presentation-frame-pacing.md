# Native Metal presentation frame pacing

`MetalPresenter` now records submission, completion-observation and display
timing as separate measurements. These counters do not establish guest rendering
rate: re-presenting one guest frame still produces a new submitted command
buffer, GPU completion and potentially a displayed frame.

Measured fields include:

- CPU presentation encode time, counted per submitted frame;
- CPU finish/present/commit cost;
- intervals between successive frame submissions;
- command-buffer GPU execution time when Metal exposes valid `GPUStartTime` and
  `GPUEndTime` values;
- host completion-observation time when Xenora retires a command buffer;
- CoreAnimation drawable acquisition cost for layer-backed presentation;
- display timing when `CAMetalDrawable`/`MTLDrawable` reports a valid
  `presentedTime`.

`PresentationStats::rate_snapshot` returns optional submitted, observed-complete
and displayed rates. A rate is absent until at least two usable timestamps exist.
Headless presentation has no display rate. Completion rate is a host retirement
observation and may lag the exact GPU completion instant; it is intentionally
not represented as exact display or guest-render timing.

The CLI's native presentation trace prints these counters beside texture reuse
information. They are diagnostic evidence for synthetic fixtures, not commercial
game performance claims.
