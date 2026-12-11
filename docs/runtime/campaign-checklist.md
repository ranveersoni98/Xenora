# Runtime catalogue campaign checklist

Baseline: `origin/main` at `2aaa5642a` after the Wave 0 hygiene change.
This file is an ordered work list, not a compatibility claim. Refresh it from
`docs/runtime/inventory.json` after each wave.

| Measure | Baseline | Campaign target | Current |
| --- | --- | --- | --- |
| Canonical services | 6114 | unchanged unless a service is added | 6114 |
| Manual registrations | 3979 | at most 398 (90% typed) | 3979 |
| Typed registrations | 2135 | at least 3581 | 2135 |
| `implemented` | 554 | grows wave by wave with a PE witness | 554 |
| `partial` | 5470 | shrinks as critical services are promoted | 5560 |
| `stub` | 90 | 0 | 0 (reached) |
| Implicit status | 0 | 0 (reached) | 0 |
| Structural findings | 0 | 0 (reached) | 0 |

## Wave 1 - remove the 90 stubs (reached)

All 90 stub entries are resolved in one change. Every item ends in one of two
states, recorded in the inventory and in the service metadata: a bounded
implementation whose documented arguments, limits and error codes are tested,
or a validated explicit boundary that names why the console profile cannot
provide the behaviour. The operating-system entries validate their handles,
flags and pointers before the boundary. The synthetic Media Foundation fixture
implements the attribute store (doubles, strings, blobs, comparison, locking),
sample attribute inheritance and the sample buffer list, and the freestanding
`fixtures/pe/media-foundation` witness exercises `SetCurrentPosition`,
`GetPresentationAttribute`, `SetDouble` through XMM2, strings, blobs,
comparison, locking and the source/reader paths end to end; its
remaining methods are boundaries with a stated reason, covered by the group
tests. The two manual exports clear their documented outputs before their
boundary. The wave 1 tests are
`runtime_acm::driver_queries_validate_their_arguments`,
`runtime_snapshot::cross_process_machinery_is_honestly_unsupported`,
`runtime_console_input::the_input_buffer_is_empty_and_countable`,
`runtime_console_input::code_pages_are_utf8_and_control_handlers_are_inert`,
`runtime_probe220445::unhandled_exception_filter_continues_the_search`,
`runtime_file_types::wave1_attribute_values_compare_and_boundaries` and
`runtime_file_types::wave1_manual_media_boundaries_clear_their_outputs`.

### Batch 1 - operating-system stubs (17 services)

- [x] `kernel32.dll!CreateRemoteThread` (typed)
- [x] `kernel32.dll!GenerateConsoleCtrlEvent` (typed)
- [x] `kernel32.dll!ReadConsoleInputA` (typed)
- [x] `kernel32.dll!ReadConsoleInputW` (typed)
- [x] `kernel32.dll!ReadDirectoryChangesW` (typed)
- [x] `kernel32.dll!UnhandledExceptionFilter` (typed)
- [x] `msacm32.dll!acmDriverAdd` (typed)
- [x] `msacm32.dll!acmDriverDetails` (typed)
- [x] `msacm32.dll!acmDriverPriority` (typed)
- [x] `msacm32.dll!acmDriverRemove` (typed)
- [x] `msacm32.dll!acmFilterDetails` (typed)
- [x] `msacm32.dll!acmFilterEnum` (typed)
- [x] `msacm32.dll!acmFormatDetails` (typed)
- [x] `msacm32.dll!acmFormatTagEnum` (typed)
- [x] `mfplat.dll!MFCreateMFByteStreamOnStream` (manual)
- [x] `ncrypt.dll!NCryptTranslateHandle` (typed)
- [x] `xcrdapi.dll!DStorageGetFactory` (manual)

### Batch 2 - media-foundation attribute fixture (22 services)

- [x] `xenora_mf_attributes.dll!Compare` (manual)
- [x] `xenora_mf_attributes.dll!CompareItem` (manual)
- [x] `xenora_mf_attributes.dll!FreeRepresentation` (manual)
- [x] `xenora_mf_attributes.dll!GetAllocatedBlob` (manual)
- [x] `xenora_mf_attributes.dll!GetAllocatedString` (manual)
- [x] `xenora_mf_attributes.dll!GetBlob` (manual)
- [x] `xenora_mf_attributes.dll!GetBlobSize` (manual)
- [x] `xenora_mf_attributes.dll!GetDouble` (manual)
- [x] `xenora_mf_attributes.dll!GetItem` (manual)
- [x] `xenora_mf_attributes.dll!GetRepresentation` (manual)
- [x] `xenora_mf_attributes.dll!GetString` (manual)
- [x] `xenora_mf_attributes.dll!GetStringLength` (manual)
- [x] `xenora_mf_attributes.dll!GetUnknown` (manual)
- [x] `xenora_mf_attributes.dll!IsCompressedFormat` (manual)
- [x] `xenora_mf_attributes.dll!IsEqual` (manual)
- [x] `xenora_mf_attributes.dll!LockStore` (manual)
- [x] `xenora_mf_attributes.dll!SetBlob` (manual)
- [x] `xenora_mf_attributes.dll!SetDouble` (manual)
- [x] `xenora_mf_attributes.dll!SetItem` (manual)
- [x] `xenora_mf_attributes.dll!SetString` (manual)
- [x] `xenora_mf_attributes.dll!SetUnknown` (manual)
- [x] `xenora_mf_attributes.dll!UnlockStore` (manual)

### Batch 3 - media-foundation PCM fixture, reader/resolver/source (17 services)

- [x] `xenora_mf_pcm.dll!ReaderPresentation` (manual)
- [x] `xenora_mf_pcm.dll!ReaderService` (manual)
- [x] `xenora_mf_pcm.dll!ResolverBeginStream` (manual)
- [x] `xenora_mf_pcm.dll!ResolverBeginURL` (manual)
- [x] `xenora_mf_pcm.dll!ResolverCancel` (manual)
- [x] `xenora_mf_pcm.dll!ResolverEndStream` (manual)
- [x] `xenora_mf_pcm.dll!ResolverEndURL` (manual)
- [x] `xenora_mf_pcm.dll!ResolverFromByteStream` (manual)
- [x] `xenora_mf_pcm.dll!SetCurrentPosition` (manual)
- [x] `xenora_mf_pcm.dll!SourceBeginEvent` (manual)
- [x] `xenora_mf_pcm.dll!SourceEndEvent` (manual)
- [x] `xenora_mf_pcm.dll!SourceGetEvent` (manual)
- [x] `xenora_mf_pcm.dll!SourcePause` (manual)
- [x] `xenora_mf_pcm.dll!SourcePresentation` (manual)
- [x] `xenora_mf_pcm.dll!SourceQueueEvent` (manual)
- [x] `xenora_mf_pcm.dll!SourceStart` (manual)
- [x] `xenora_mf_pcm.dll!SourceStop` (manual)

### Batch 4 - media-foundation PCM fixture, sample queue (34 services)

- [x] `xenora_mf_pcm.dll!SampleAddBuffer` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute10` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute11` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute12` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute13` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute14` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute15` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute16` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute17` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute18` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute19` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute20` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute21` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute22` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute23` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute24` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute25` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute26` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute27` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute28` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute29` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute3` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute30` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute31` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute32` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute4` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute5` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute6` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute7` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute8` (manual)
- [x] `xenora_mf_pcm.dll!SampleAttribute9` (manual)
- [x] `xenora_mf_pcm.dll!SampleCopyToBuffer` (manual)
- [x] `xenora_mf_pcm.dll!SampleRemoveAll` (manual)
- [x] `xenora_mf_pcm.dll!SampleRemoveBuffer` (manual)

Stub total: 90; 0 remain after the wave 1 change.

## Wave 2 - typed-catalogue migration order

73 DLLs still carry manual registrations. The order is by manual count, then
by name. A DLL marked *fixture object surface* holds COM/vtable or internal
fixture objects; decide first whether the typed catalogue can express them, or
whether they are an explicit boundary. A DLL marked *mixed* already has typed
entries and is a straightforward migration candidate.

| Order | DLL | Total | Manual | Typed | Implemented | Partial | Stub | Surface |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | `xenora_d3d12_internal.dll` | 633 | 633 | 0 | 0 | 633 | 0 | fixture object surface |
| 2 | `xenora_d3d9_internal.dll` | 420 | 420 | 0 | 0 | 420 | 0 | fixture object surface |
| 3 | `xenora_d3d11_internal.dll` | 363 | 363 | 0 | 0 | 363 | 0 | fixture object surface |
| 4 | `xenora_winrt_system.dll` | 349 | 349 | 0 | 0 | 349 | 0 | fixture object surface |
| 5 | `xenora_dsound.dll` | 182 | 182 | 0 | 0 | 182 | 0 | fixture object surface |
| 6 | `xenora_wic_internal.dll` | 182 | 182 | 0 | 0 | 182 | 0 | fixture object surface |
| 7 | `xenora_d2d1_internal.dll` | 137 | 137 | 0 | 0 | 137 | 0 | fixture object surface |
| 8 | `xenora_dwrite_internal.dll` | 131 | 131 | 0 | 0 | 131 | 0 | fixture object surface |
| 9 | `xenora_mfreadwrite.dll` | 124 | 124 | 0 | 0 | 124 | 0 | fixture object surface |
| 10 | `xenora_graphics.dll` | 121 | 121 | 0 | 121 | 0 | 0 | fixture object surface |
| 11 | `msvcp140.dll` | 309 | 92 | 217 | 51 | 258 | 0 | mixed |
| 12 | `xenora_mf_pcm.dll` | 91 | 91 | 0 | 0 | 40 | 51 | fixture object surface |
| 13 | `xenora_dxgi_internal.dll` | 82 | 82 | 0 | 0 | 82 | 0 | fixture object surface |
| 14 | `kernel32.dll` | 611 | 79 | 532 | 36 | 569 | 6 | mixed |
| 15 | `xenora_gameinput_v0.dll` | 74 | 74 | 0 | 0 | 74 | 0 | fixture object surface |
| 16 | `ws2_32.dll` | 71 | 63 | 8 | 7 | 64 | 0 | mixed |
| 17 | `libhttpclient.gdk.dll` | 58 | 58 | 0 | 0 | 58 | 0 | fixture surface |
| 18 | `xenora_dinput8.dll` | 56 | 56 | 0 | 0 | 56 | 0 | fixture object surface |
| 19 | `user32.dll` | 69 | 50 | 19 | 0 | 69 | 0 | mixed |
| 20 | `xenora_wasapi.dll` | 47 | 47 | 0 | 0 | 47 | 0 | fixture object surface |
| 21 | `xenora_xaudio2.dll` | 47 | 47 | 0 | 0 | 47 | 0 | fixture object surface |
| 22 | `xenora_d3dcompiler_internal.dll` | 45 | 45 | 0 | 0 | 45 | 0 | fixture object surface |
| 23 | `xgameruntime.dll` | 56 | 45 | 11 | 7 | 49 | 0 | mixed |
| 24 | `xenora_ole32_objects.dll` | 40 | 40 | 0 | 0 | 40 | 0 | fixture object surface |
| 25 | `xenora_mf_attributes.dll` | 38 | 38 | 0 | 0 | 16 | 22 | fixture object surface |
| 26 | `dbghelp.dll` | 33 | 33 | 0 | 0 | 33 | 0 | system surface |
| 27 | `xenora_dstorage_internal.dll` | 31 | 31 | 0 | 0 | 31 | 0 | fixture object surface |
| 28 | `ucrtbase.dll` | 361 | 30 | 331 | 119 | 242 | 0 | mixed |
| 29 | `xenora_bink_fixture.dll` | 28 | 28 | 0 | 0 | 28 | 0 | fixture object surface |
| 30 | `bink2scarlett.dll` | 27 | 27 | 0 | 0 | 27 | 0 | fixture surface |
| 31 | `winhttp.dll` | 26 | 26 | 0 | 0 | 26 | 0 | system surface |
| 32 | `xenora_com_objects.dll` | 25 | 25 | 0 | 0 | 25 | 0 | fixture object surface |
| 33 | `xenora_audio_fixture.dll` | 19 | 19 | 0 | 0 | 19 | 0 | fixture object surface |
| 34 | `vcruntime140.dll` | 17 | 16 | 1 | 0 | 17 | 0 | mixed |
| 35 | `xenora_propsys_objects.dll` | 16 | 16 | 0 | 0 | 16 | 0 | fixture object surface |
| 36 | `libstdc++-6.dll` | 18 | 15 | 3 | 15 | 3 | 0 | mixed |
| 37 | `xenora_xg_linear_computer.dll` | 12 | 12 | 0 | 0 | 12 | 0 | fixture object surface |
| 38 | `xmem.dll` | 12 | 12 | 0 | 0 | 12 | 0 | system surface |
| 39 | `msvcp140_2.dll` | 12 | 10 | 2 | 2 | 10 | 0 | mixed |
| 40 | `xenora_d3d12_xs_fixture.dll` | 10 | 10 | 0 | 0 | 10 | 0 | fixture object surface |
| 41 | `xenora_d3d_blob.dll` | 10 | 10 | 0 | 0 | 10 | 0 | fixture object surface |
| 42 | `xenora_msvcp140_vtables.dll` | 10 | 10 | 0 | 0 | 10 | 0 | fixture object surface |
| 43 | `acphal.dll` | 9 | 9 | 0 | 0 | 9 | 0 | fixture surface |
| 44 | `msvcrt.dll` | 39 | 9 | 30 | 7 | 32 | 0 | mixed |
| 45 | `xboxbvhbuilder.dll` | 7 | 7 | 0 | 0 | 7 | 0 | fixture surface |
| 46 | `version.dll` | 6 | 6 | 0 | 0 | 6 | 0 | system surface |
| 47 | `xenora_msvc_error_category.dll` | 6 | 6 | 0 | 0 | 6 | 0 | fixture object surface |
| 48 | `chad.dll` | 5 | 5 | 0 | 0 | 5 | 0 | fixture surface |
| 49 | `xapu.dll` | 5 | 5 | 0 | 0 | 5 | 0 | fixture surface |
| 50 | `xenora_bvh_fixture.dll` | 5 | 5 | 0 | 0 | 5 | 0 | fixture object surface |
| 51 | `amd_fidelityfx_loader_xbox.dll` | 4 | 4 | 0 | 0 | 4 | 0 | fixture surface |
| 52 | `mfplat.dll` | 11 | 4 | 7 | 0 | 10 | 1 | mixed |
| 53 | `ntdll.dll` | 51 | 4 | 47 | 16 | 35 | 0 | mixed |
| 54 | `twinapi.appcore.dll` | 4 | 4 | 0 | 0 | 4 | 0 | system surface |
| 55 | `xenora_texture_layout_fixture.dll` | 4 | 4 | 0 | 4 | 0 | 0 | fixture object surface |
| 56 | `dxgi.dll` | 3 | 3 | 0 | 0 | 3 | 0 | system surface |
| 57 | `xenora_winsock_extensions.dll` | 3 | 3 | 0 | 0 | 3 | 0 | fixture object surface |
| 58 | `d3d12.dll` | 4 | 2 | 2 | 0 | 4 | 0 | mixed |
| 59 | `d3d12_xs.dll` | 2 | 2 | 0 | 0 | 2 | 0 | system surface |
| 60 | `dstorage.dll` | 2 | 2 | 0 | 0 | 2 | 0 | system surface |
| 61 | `xenora_fixture.dll` | 23 | 2 | 21 | 22 | 1 | 0 | fixture object surface |
| 62 | `xenora_msvc_class_exception.dll` | 2 | 2 | 0 | 0 | 2 | 0 | fixture object surface |
| 63 | `xg_xs.dll` | 2 | 2 | 0 | 0 | 2 | 0 | system surface |
| 64 | `gameinput.dll` | 1 | 1 | 0 | 0 | 1 | 0 | system surface |
| 65 | `libgcc_s_seh-1.dll` | 1 | 1 | 0 | 1 | 0 | 0 | system surface |
| 66 | `libwinpthread-1.dll` | 8 | 1 | 7 | 4 | 4 | 0 | mixed |
| 67 | `mfreadwrite.dll` | 3 | 1 | 2 | 0 | 3 | 0 | mixed |
| 68 | `vcruntime140_1.dll` | 1 | 1 | 0 | 0 | 1 | 0 | system surface |
| 69 | `xcrdapi.dll` | 1 | 1 | 0 | 0 | 0 | 1 | system surface |
| 70 | `xenora_shape_fixture.dll` | 1 | 1 | 0 | 0 | 1 | 0 | fixture object surface |
| 71 | `xenora_winmm.dll` | 1 | 1 | 0 | 0 | 1 | 0 | fixture object surface |
| 72 | `xinput1_3.dll` | 8 | 1 | 7 | 0 | 8 | 0 | mixed |
| 73 | `xinput1_4.dll` | 8 | 1 | 7 | 0 | 8 | 0 | mixed |

## Per-batch exit criteria

- `python3 scripts/audit/runtime_inventory.py` regenerates both reports without a diff.
- `python3 scripts/audit/runtime_inventory.py --check` and `cargo test -p xenora-loader` pass.
- No new implicit status and no new structural finding.
- Every promotion to `implemented` names an original witness under `fixtures/pe/`, its limit tests and its error codes.
- Every boundary names the console-profile reason and the documented failure value.
