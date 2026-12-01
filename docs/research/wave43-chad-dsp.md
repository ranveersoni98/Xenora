# Wave 43: experimental tagged DSP bridge

All five chad.dll native-name registrations are partial, reachable only through
an original Xenora fixture protocol. This is NOT a verified Xbox ABI, and
normal native connection requests are rejected before outputs are touched.

Fixture signatures (Win64 registers, all return HRESULT):
- XDspConnectWithMaximumStreamLimit(tag=0x3150534441524f4e, limit, out_client, reserved=0)
- XDspActivate(client, signed i16 Q15 taps pointer, tap count, out_stream)
- XDspSubmitCommand(stream, signed i16 PCM input, signed i16 PCM output, sample count)
- XDspDeactivate(stream)
- XDspDisconnect(client)

Eight clients, 32 aggregate streams, 32 taps, 4096 samples per submission.
Each stream maintains independent mono FIR state. Signed accumulation is i64;
output truncates toward zero and saturates to i16. Calls are synchronous and
support in-place PCM. Invalid buffers or counts do not advance history. Handles
are opaque and monotonically assigned within this registry. Disconnect refuses
active streams. The documented XDSP_E_NOT_ALL_HANDLES_DEACTIVATED error is
0x8ac810a4 (Microsoft GDK error codes):
https://learn.microsoft.com/en-us/xbox/gdk/docs/reference/errorcodes

This does not model native command descriptors, async completions, hardware
convolution, Xbox stream/status structure layout, or proprietary DSP formats.
Registry presence is not proof of successful native import use or game startup.
