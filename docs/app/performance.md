# Performance telemetry

The Guest Presentation window records performance telemetry only when the
presentation path supplies a measurement or the operating system reports one.
There is no analytics collection and no hidden upload.

## Measured values

The optional overlay can show:

- verified guest frame count and cadence, measured from the guest presentation
  timestamps;
- presented-frame rate, derived only from timestamps and the transport's
  measured shown-frame counter;
- display latency measured by the frame transport;
- GPU time reported by the completed Metal command buffer;
- process resident memory and process CPU time deltas from Darwin;
- upload texture and MetalFX output allocation sizes;
- input and output dimensions plus the scaling path that actually ran;
- the operating system's thermal state.

Presentation reports already arrive at most four times per second, so sampling
them does not invalidate SwiftUI every frame. History is bounded to 240 samples.
The first process CPU sample has no CPU percentage because a percentage needs
two measured CPU-time values.

## Explicitly unavailable values

The current session contract does not measure generated frames, guest CPU frame
time, retired guest instructions or shader-cache statistics. The telemetry
sample names those measurements as unavailable rather than inventing numbers.
When the frame-interpolation and pipeline-cache work lands, their real counters
must replace those entries; they must not merely be renamed.

## Export

Export Metrics… writes the bounded history as JSON, or as CSV when that format
is selected in the save panel. Both formats are deterministic field sets for
the samples that were actually recorded. Empty optional fields mean unavailable
or not yet measured, never zero.

## Instruments signposts

The app emits structured `os_signpost` points in the Points of Interest
category for session startup and startup failure, cancellation requests, frame
receipt, command encoding, MetalFX execution, GPU completion and drawable
presentation. They are intended for Instruments analysis of the real session
path; they are not telemetry counters.
