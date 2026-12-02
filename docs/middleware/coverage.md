# Middleware compatibility coverage

This inventory distinguishes what Xenora does today from what public-interface
research merely makes possible. “Implemented” means guest- or host-visible code
exists now. “Locally verified” means the project has tests or probe evidence on
native Apple Silicon; it does not mean independent acceptance, Windows comparison,
Xbox hardware agreement or game compatibility.

## Networking and HTTP

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Winsock loopback | Implemented, partial | TCP loopback streams, datagram primitives, synchronous non-overlapped `WSASend`/`WSARecv` gather/scatter forms and datagram-addressed `WSASendTo`/`WSARecvFrom` forms, select, shutdown, limited options, localhost-only name forms, forward/reverse standard service lookup and WSA byte-order conversion functions and both bounded `WSASocket` width forms and synchronous `WSAConnect`, `WSAAccept` and both address-string and string-to-address width forms exist, together with bounded Winsock event objects and non-alertable event waits. AMD64 ordinal aliases now cover the stable legacy slots 1-23 whose named implementations exist, plus stable service lookup/error/cleanup rows; the higher WSA gather/scatter ordinals are not claimed because their published desktop assignments vary by Windows version. External routing, DNS truth, TLS, overlapped socket I/O and Internet reachability do not. See the Winsock entries in `CHANGELOG.md` and the service inventory. |
| WinHTTP synchronous cleartext transport | Implemented, partial | One direct HTTP/1.1 exchange with `Connection: close`, bounded synchronous streaming of declared fixed-length and manually framed chunked request bodies, bounded response parsing, bounded automatic redirect following with verb rewriting and exact body replay, selected header queries, textual and SYSTEMTIME forms of the Date, Expires and Last-Modified query levels, custom named-header lookup (`WINHTTP_QUERY_CUSTOM`), exact raw response-head capture (`WINHTTP_QUERY_RAW_HEADERS_CRLF`), canonical URL cracking and composition, body reads, chunked response decoding and timeout handling exist. TLS, reuse, authentication, proxying, callbacks, cancellation, redirect-disabling options and policies, transport-generated chunk framing and most transfer-coding combinations remain unsupported. Evidence is controlled loopback testing on Apple Silicon only. |
| WinHTTP object layer | Implemented, partial | Session, connection, request and close-handle ownership exist with bounded UTF-16 copying and honest refusal of unsupported async/proxy/transport flags. This layer alone does not perform HTTP. |
| WinHTTP date utilities | Implemented, partial | `WinHttpTimeToSystemTime` parses the exact RFC 2616 RFC1123, RFC850 and asctime forms case-sensitively and validates Gregorian calendar ranges; RFC850 years use a year-granularity rolling fifty-year window evaluated against the service clock. `WinHttpTimeFromSystemTime` validates the input calendar fields and generates the RFC1123 form with a computed weekday. Windows-specific permissive parsing quirks, locale variants, leap seconds and years above 9999 are not claimed. Evidence is direct service testing on Apple Silicon only. |
| XNetworking connectivity, statistics, configuration and preferred-port queries | Implemented, very narrow | `XNetworkingGetConnectivityHint` honestly reports process-local loopback capability with no external route. `XNetworkingQueryStatistics` and `XNetworkingQueryConfigurationSetting` report zero kernel-mode TCP queued-buffer counters and limits because Xenora has no such allocator. `XNetworkingQueryPreferredLocalUdpMultiplayerPort` reports UDP 3074 as the fixed preference of Xenora's loopback machine, without UPnP, NAT or external-reachability meaning. None must be read as endpoint reachability or Xbox network compatibility. |
| libcurl-compatible interfaces | Unsupported | No libcurl guest ABI or compatibility shim is implemented. Public concepts may inform design, but no surface is counted as present. |

## Upscaling and frame generation

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| AMD FidelityFX public SDK research | Research only | `docs/research/fidelityfx-metal.md` records a pinned public-revision license and Metal-equivalence reading. No AMD implementation source, shader or asset was copied. |
| MetalFX spatial upscaling in the Guest Presentation window | Implemented, presentation-only | Optional and off by default. Apple's MetalFX spatial scaler enlarges guest frames for display, with capability checks and visible fallback to bilinear filtering. It does not reduce guest rendering work. Native Metal tests passed locally on Apple M1 Max with API and GPU validation. See `docs/app/metalfx-presentation.md`. |
| MetalFX temporal upscaling, frame interpolation and denoising | Detected, not used | The app detects device support through MetalFX's own queries. No Xenora renderer supplies the depth, motion and jitter inputs these require. |
| FidelityFX temporal upscaling or frame generation | Unsupported | No Xenora implementation exists. The default binary-only SDK license and exact-file MIT-list requirements mean every future use requires file-level license review before copying or adaptation. |

## Ray tracing support technology

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Metal acceleration-structure research | Research only | `docs/research/metal-acceleration-structures.md` documents public descriptor, sizing, scratch ownership and ordering constraints. |
| Host acceleration-structure probe | Implemented, very narrow | A local probe can detect runtime support and repeatedly build one original single-triangle primitive acceleration structure through public classic Metal APIs. It does not perform intersections, rendering, refit/compaction, performance validation or console translation. |
| Xbox ray-tracing ABI compatibility | Unsupported | No console-specific acceleration-structure ABI or game-facing translation exists. |

## Video and media

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Native video playback foundation | Implemented, partial | `docs/video-playback.md` documents AVFoundation-backed single-track decode, lifecycle state, serialized seek/reader replacement, timestamps and terminal cleanup, with local generated H.264 evidence. |
| Metal texture video upload | Partial foundation | A bounded copy-based upload path exists for decoded 32-bit BGRA buffers into shader-read Metal textures. Zero-copy import, presentation, color conversion and real-time scheduling remain unsupported. |
| Bink or console video ABI | Unsupported | No Bink decoder, RAD Game Tools integration, console-specific video ABI, DRM handling or game video compatibility exists. |
| Audio/video synchronization | Implemented, very narrow host primitive | `xenora-media` provides an original bounded timestamp synchronization core: exact integer conversion from an audio sample clock, bounded decoded-frame queues, hold/present/drop decisions, pause/resume, seek reset, EOF and looping. It has no guest Media Foundation ABI, container parser, decoder, AVFoundation integration, real-time guarantee or compatibility claim. See `docs/runtime/media-sync.md`. |

## Input

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Host GameInput-style input model | Implemented, host-only partial | `docs/runtime/gameinput-host.md` documents deterministic synthetic keyboard/mouse/gamepad devices, immutable timestamped snapshots, bounded history, lifecycle callback dispatch and churn/concurrency tests. It is not a COM or guest ABI surface and does not capture physical HID. |
| Loader GameInput v0 surface | Implemented, very narrow empty-device boundary | The runtime service inventory describes the separate loader-side ordinal/factory and empty device set. Real devices, host interception and input readings remain unsupported there. |
| XInput shaping, rumble and physical controller bridge | Unsupported in this slice | Existing input work is tracked separately. No deadzone, motor, impulse-trigger, macOS HID or commercial-title compatibility is claimed here. |

## Save persistence

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Host save provider/container/blob model | Implemented, partial | `xenora-save` provides original safe-Rust local persistence, strict documented container-name validation, deferred container publication, atomic multi-blob update replacement, blob enumeration and reads, payload quota accounting, corruption fail-closed behavior, lifecycle expiry and serialized concurrent commits. Fourteen integration tests pass locally on Apple Silicon. |
| Guest XGameSave or Connected Storage ABI | Unsupported | No runtime registration, guest COM/ABI adapters, Xbox Live identity, cloud synchronization or authentic console save format exists. The host implementation uses an original snapshot format and additional Xenora bounds. |

## User profiles

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Deterministic local profile fixtures | Implemented, partial | `xenora-profile` provides original safe-Rust host fixtures, deterministic session-local IDs, bounded gamertag/locale/region metadata, exact UTF-8 buffer-size behavior, duplicate-handle comparison, lifecycle expiry, bounded handles and race-free concurrent queries. Nine integration tests pass locally on Apple Silicon. |
| Guest XUser ABI and Xbox Live identity | Unsupported | No runtime registration, real account, network authentication, UI, token, privilege elevation or XUID exists. Fixture keys are synthetic and must not be represented as Xbox services identity. |

## Package virtualization

| Area | Current status | Evidence and limits |
| --- | --- | --- |
| Read-only multi-package VFS mounts | Implemented, partial | `xenora-package-vfs` provides original safe-Rust immutable host mounts, Windows-style drive parsing, case-insensitive in-root lookup, traversal/symlink refusal, bounded regular-file handles, lifecycle expiry, a pending-read memory budget and race-free concurrent reads. Nine integration tests pass locally on Apple Silicon. |
| Guest package file ABI or writable package VFS | Unsupported | No Win32 loader/file-service registration, write operations, authentic Xbox package format, compression, encryption, signature validation or cross-process mutation protection exists. |

## Licensing and clean-room boundaries

- Use only public documentation, public SDK text with verified file-level licenses,
  and authorized materials.
- Do not copy AMD FidelityFX implementation files unless the exact file license
  permits it and the provenance record names the repository revision and file.
- Do not use leaked console SDKs, restricted console tools, proprietary game
  binaries, shader collections, firmware, keys or confidential documentation.
- Public API compatibility research is not permission to copy implementation
  code. Xenora's emulator implementation remains original.
- A loopback, synthetic or host-probe result is local evidence only. It is not
  independent acceptance, Windows comparison, Xbox hardware evidence or game
  compatibility.

## Immediate documentation rule

When any middleware surface changes, update the detailed interface document, the
changelog and the relevant row here in the same change. Do not add placeholder
APIs to this inventory as if they were verified coverage.
