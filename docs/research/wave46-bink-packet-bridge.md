# Wave 46: Bink compressed-packet bridge

Extends the existing Wave 28/37/38 fixture playback state. Five native-name
registrations are partial, not verified native Bink2Scarlett implementations.
No compressed video or audio is decoded; no decoded frame is presented.

Private contracts (not vendor SDK layouts):
- BinkOpenWithOptions(bytes, options, 0x58423436): options is a 16-byte LE
  record {u32 tag=0x58423436, u32 version=1, u64 length}. Returns a fixture
  handle or zero. File paths and other flags are not supported.
- BinkDoFrame(handle): validates the current compressed packet, returns zero on
  success, halts on invalid state. Only fixture-issued handles are accepted.
- BinkDoFrameAsyncMulti(handle, worker_ids, count): schedules a fixture packet
  job; IDs must be unique and started using xenora_bink_fixture.dll!StartWorker.
- BinkDoFrameAsyncWait(handle, timeout): deterministic fixture polling; zero
  does not advance the job; positive values or -1 complete the job. No real
  host-time wait or parallel decoding. Returns 1 for a ready packet, else 0.
- BinkGetPlatformInfo(0x58425049, output): five u64 values (version, max file
  bytes, max movies, max fixture workers, decoder availability=0). Unknown
  selectors return zero. This is not an Xbox platform information layout.

The native worker pool and fixture packet worker registry are still separate.
Do not confuse BinkStartAsyncThread with StartWorker. Existing fixture packet
buffer methods continue to copy compressed bytes only.

Four exports intentionally remain missing: BinkGetFrameBuffersInfo,
BinkRegisterFrameBuffers, BinkSetOSFileCallbacks, BinkSetSoundSystem. A real
framebuffer decoder/plane allocation contract and verified callback ABI are
required; registering no-op success for these would misrepresent compatibility.

Tests cover synthetic container open, unsupported flags/version, invalid
handles, packet bytes, async poll/completion and lifecycle. No commercial
media or proprietary SDK is required. Inventory registration is not a boot test.
