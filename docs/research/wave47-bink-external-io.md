# Wave 47: Bink external framebuffer and callback fixtures

Four native-name partial registrations, with deliberately private tags and
record layouts. This completes *registry* coverage of the recorded 587 keys
if preceding waves are present. It does not complete Bink2Scarlett.

- BinkGetFrameBuffersInfo(handle, out, 0x58424631): seven LE u64 values:
  tag, version=1, width, height, minimum pitch, minimum byte span, format=1
  (RGBA8). This is an external decoded-frame fixture, not native Bink planes.
- BinkRegisterFrameBuffers(handle, descriptor, 0x58424631): four LE u64:
  tag, writable guest address, row pitch, capacity. A zero address/pitch/
  capacity unregisters. `SubmitExternalRgba(handle, source, length)` in
  xenora_bink_fixture.dll copies externally supplied packed RGBA8 for the
  current inspected packet into the registered pitched buffer, preserving
  padding. The caller supplies pixels; no Bink decoder is present.
- BinkSetOSFileCallbacks(0x58424931, entry, context): configures one private
  guest read-all callback. `OpenCallbackMemory(dst, length)` invokes
  entry(context, dst, length, offset=0) and requires the exact byte count;
  validates the result as a standalone Bink container and returns a fixture
  movie handle or zero. No native open/seek/close ABI is inferred.
- BinkSetSoundSystem(0x58425331, entry, context): configures one private guest
  PCM sink. `SubmitExternalPcm(samples, frames, channels, rate)` invokes
  entry(context, samples, frames, (rate<<32)|channels). The sink returns
  consumed frames (bounded by the submitted count). PCM16, 1 or 2 channels,
  8-192 kHz, <=1 MiB per submission. The caller supplies PCM; no audio is
  decoded, mixed or played by the host.

Configuration is only allowed without live movies or outstanding callbacks.
Zero entry/context clears a callback. Callback tasks drop their busy guard
on failure; no service mutex is held while guest code runs. The private
FreeGlobals clears fixture callback state, unlike the separate native
worker/allocator BinkFreeGlobals registration. Native callback signatures,
framebuffer layout, actual Bink decode and guest commercial execution remain
unverified. Unsupported native inputs halt rather than pretending success.

Tests use original synthetic media and guest x86-64 callbacks. No vendor
SDK, game binaries or proprietary media payloads are required.
