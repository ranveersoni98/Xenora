# Historical runtime recovery manifest

Comparison: `wave63-boot` against main `3dbe95d28`; this is an inventory of changed files, not a claim that every difference is a regression. Statuses marked pending have not been fully audited. Historical inventory labels and trap lists do not prove runtime behavior.

The selected PE reached relocation before an unresolved import stopped startup. The complete live registry comparison at that checkpoint found 140 missing keys and one stub among 587 distinct imports. Synthetic fixture namespaces are not evidence of console execution.

After the class-throw, RTTI, Bink, audio, graphics and named-pipe recovery, the generated live inventory reports 1849 canonical services: 298 implemented, 1472 partial and 79 stub. A partial status means the registered handler implements only its documented subset; it is not a claim of complete library compatibility.

| File | Status, scope and verification |
| --- | --- |
| `crates/loader/src/arm64.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/bvh_reference.rs` | Recovered the original CPU BVH reference builder, batched build/rehydrate, bounds and query helpers from public acceleration-structure definitions. Not a GPU or Xbox layout. Tests: module units and runtime_file_types wave40/45. |
| `crates/loader/src/cpu.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/cpu/x87_stack.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/cpu/xstate.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/dbt.rs` | Pending semantic audit; preserve newer dynamic binary translation changes. |
| `crates/loader/src/exceptions.rs` | Registers the recovered standard class-throw module alongside the existing EH3 and FH4 personalities. |
| `crates/loader/src/exceptions/msvc_class_throw.rs` | Recovered `_Throw_C_error`, `_Throw_Cpp_error` and the six `_X...` helpers with a private exception arena, reference catches, `what()` dispatch and bounded retirement; guest copy/destructor calls, by-value standard-exception catches and nested class throws remain unsupported. Tests: exceptions::msvc_class_throw::tests and guest_msvc_class_throw. |
| `crates/loader/src/exceptions/msvc_eh3.rs` | Added private standard-exception identification, host-side hierarchy matching, reference-only binding and retirement through existing catch records. Scalar behavior is unchanged. Tests: exceptions::msvc_eh3::tests and guest_msvc_class_throw. |
| `crates/loader/src/exceptions/msvc_eh3_metadata.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/exceptions/msvc_eh4.rs` | Partially recovered action-free FH4 parsing and continue-search behavior. Active cleanup and catch handling remain unsupported. Tests: exceptions::msvc_eh4::tests. |
| `crates/loader/src/graphics.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/imports.rs` | Added context-service registration for captured per-registry handlers; existing function-pointer registration and dispatcher behavior are unchanged. |
| `crates/loader/src/jit.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/lib.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/memory.rs` | Added the private standard-exception object map used by the recovered class-throw and EH3 paths. |
| `crates/loader/src/module_iat.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/module_runtime.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/module_store.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/module_tls.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/package.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/parallel/dispatch.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/parallel/shared_memory.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/parallel/translation_cache.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/guest.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/guest/activation.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/guest/enumeration.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/guest/version.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/manifest.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/strings.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/pe/resources/version.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/root_signature_codec.rs` | Recovered the bounded D3D12 root-signature model and RTS0 payload codec from public DirectX- and LLVM-documented formats. Not a signed DXBC container. Tests: module units and runtime_file_types wave20/34. |
| `crates/loader/src/runtime_table.rs` | Regenerated from typed service declarations; MSVC ios destructor and wide state spellings recovered. Tests: runtime_file_types recovered_ cases. |
| `crates/loader/src/scheduler.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services.rs` | Partially integrated historical service registrations and reuse of newer typed handlers. Adds the bounded local named-pipe server instance, `WaitNamedPipeW` and `SetNamedPipeHandleState` handlers over the existing pipe object table. Tests: runtime_file_types wave and recovered_ cases plus runtime_pipes. Remaining registration differences require review. |
| `crates/loader/src/services/advapi.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/advapi/bcrypt.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/apu_memory.rs` | Recovered APU heap allocation/free, address translation and SHAPE context allocation/release with bounded ownership. Real APU hardware and XDsp execution remain unsupported. Tests: services::apu_memory::tests and runtime_file_types wave39/44. |
| `crates/loader/src/services/audio_hal_fixture.rs` | Recovered the synthetic audio fixture heap, SHAPE and queue/DSP paths. Fixture-only; no host audio device. Tests: services::audio_hal_fixture::tests and runtime_file_types wave26. |
| `crates/loader/src/services/bvh_fixture_bridge.rs` | Recovered the seven `XboxBvhBuilder` methods including batched build and rehydration, with bounded descriptors and pre-write validation. Console BVH hardware remains unsupported. Tests: module units and runtime_file_types wave40/45. |
| `crates/loader/src/services/chad_dsp.rs` | Recovered bounded chad.dll stream activation, connection limits, submit and disconnect commands. Test: services::chad_dsp::tests and runtime_file_types wave43. |
| `crates/loader/src/services/com.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/console.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/crt.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/crt_callbacks.rs` | Recovered EXE TLS cleanup registration and ordering for _cexit and exit. Tests: runtime_file_types wave12_exe_tls_cleanup_order_and_once_only and recovered_exe_tls_callback_runs_before_normal_exit. Other callback differences remain pending. |
| `crates/loader/src/services/crt_legacy.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/crt_math.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/crt_probe_strings.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/crt_scan.rs` | Recovered bounded wide scanning. Test: runtime_file_types wave4_wide_numeric_scan. |
| `crates/loader/src/services/crt_streams.rs` | Recovered bounded Fiopen, wide formatting and wide stat. Tests: runtime_file_types wave3, wave4 and wave5. |
| `crates/loader/src/services/d3d12_xs_fixture.rs` | Recovered `D3D12XboxCreateDevice` and `D3D12ConfigureVirtualMemoryX` over the existing graphics device table. Physical GPU execution and console memory mapping remain unsupported. Tests: module units and runtime_file_types wave42. |
| `crates/loader/src/services/d3d_root_blob.rs` | Recovered versioned root-signature serialization and a bounded `ID3DBlob` subset. Invalid descriptors return the documented error blob; full DXBC signing is unsupported. Tests: module units and runtime_file_types wave20/34. |
| `crates/loader/src/services/bink_allocator.rs` | Recovered the guest allocator callbacks and owned-allocation bounds. Test: runtime_file_types wave36_bink_allocator_callbacks. |
| `crates/loader/src/services/bink_container.rs` | Recovered bounded Bink container parsing, keyframe lookup and packet cursors from public format documentation. No decoder, GPU resource or DRM behavior. Test: services::bink_container::tests. |
| `crates/loader/src/services/bink_playback_fixture.rs` | Recovered the 23-name Bink2Scarlett playback surface, frame-buffer registration and guest file callbacks. Only handles issued by the explicit in-memory fixture are admitted; real `HBINK` layouts and media decode remain unsupported. Tests: services::bink_playback_fixture::tests and runtime_file_types wave28/37/38/46/47. |
| `crates/loader/src/services/bink_workers.rs` | Recovered the multi-worker start/stop/join lifecycle and global teardown. Test: runtime_file_types wave35 and wave36. |
| `crates/loader/src/services/dstorage.rs` | Replaced the bounded factory-identity skeleton with the public memory-destination DirectStorage COM adapter over `xenora-streaming`; the authentic Xbox `IDStorage*X` interfaces remain unsupported and `xcrdapi.dll!DStorageGetFactory` is an explicit stub. Tests: dstorage_com and runtime_file_types wave17_storage_factory_identity. |
| `crates/loader/src/services/environment.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/errors.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/events.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/ffx_loader_public.rs` | Recovered bounded loader queries and explicit no-provider failures. Test: runtime_file_types wave24_fidelityfx_public_queries_and_unavailable_provider. |
| `crates/loader/src/services/file_mapping.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/files.rs` | Recovered named-pipe read/wait mode fields on `PipeState` for `SetNamedPipeHandleState`; file content behavior is unchanged. Tests: runtime_pipes::named_pipe_server_instance_and_modes. |
| `crates/loader/src/services/gameinput_v0.rs` | Recovered the GameInput v0 interface with an empty device set, callback registration, dispatcher objects and the documented ordinal-1 `GameInputCreate` alias. Real devices and host input interception remain unsupported. Tests: module units and runtime_file_types wave19/42. |
| `crates/loader/src/services/gaming_runtime.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/gdk_queue.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/graphics.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/heap.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/http_request.rs` | Recovered bounded offline request and response objects; actual network transport is unsupported and completion reports network unreachable. Tests: runtime_file_types wave6 and wave14. |
| `crates/loader/src/services/iocp.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/mapped_section.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/media_foundation.rs` | Recovered lite startup accounting and system-time query. Full platform startup and media objects remain unsupported by this module. Test: runtime_file_types wave5c_media_platform_lite_and_clock. |
| `crates/loader/src/services/mf_attributes.rs` | Recovered bounded attributes, media type, and synthetic PCM source-reader objects. Unsupported methods return not implemented and retain stub status. Tests: runtime_file_types wave12 and wave15. |
| `crates/loader/src/services/modules.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/msvc_condition.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/msvc_exception_data.rs` | Restored bounded exception data and pure-call services. Test: runtime_file_types wave8. |
| `crates/loader/src/services/msvc_exception_query.rs` | Restored idle exception queries; active exception state is refused. Test: runtime_file_types wave13. |
| `crates/loader/src/services/msvc_ios_lifecycle.rs` | Newer typed implementation retained; historical ios_base destructor spelling restored through the existing handler. Test: runtime_file_types recovered_ios_base_dtor_binding. |
| `crates/loader/src/services/msvc_locale.rs` | Partially recovered: category queries, locale copies and bounded ownership; facet construction remains unsupported. Tests: runtime_file_types wave5c, wave10 and wave24; msvc_locale_lifetime. |
| `crates/loader/src/services/msvc_ostream_insert.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/msvc_rtti.rs` | Recovered `__RTtypeid`, `__RTCastToVoid` and non-virtual, public, non-ambiguous `__RTDynamicCast` with base adjustment; virtual bases, private or ambiguous paths and `bad_cast`/`bad_typeid` construction are refused. Tests: services::msvc_rtti::tests, runtime_file_types wave14 and guest_msvc_rtti_boundary. |
| `crates/loader/src/services/msvc_stl.rs` | Partially recovered: locale data, codecvt guest virtual dispatch, stream prefix/read/sentry, seek/tell and wide flush callbacks, random-device and bounded error mapping. Tests: runtime_file_types wave2, wave5b, wave9, wave10 and wave11. |
| `crates/loader/src/services/msvc_streambuf.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/msvc_yarn.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/platform_fixture.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/pointer.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/process.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/registry.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/static_cxx.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/synch.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/sysinfo.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/task_fixture.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/texture_layout_fixture.rs` | Restored synthetic fixture only, not a console graphics ABI. Test: texture_layout_fixture unit tests. |
| `crates/loader/src/services/threads.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/wasapi.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/winsock.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xapu_queue.rs` | Recovered the tagged xapu.dll command/result FIFO with transactional enqueue and bounded counts. Test: services::xapu_queue::tests and runtime_file_types wave41. |
| `crates/loader/src/services/xasync.rs` | Recovered offline native completion against current queue signaling. Test: runtime_file_types wave14; broader async changes still require review. |
| `crates/loader/src/services/xaudio2.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xaudio2_audio.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xaudio2_engine.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xaudio2_source.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xaudio2_voice.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/services/xg_linear.rs` | Recovered single-sample 1D linear layout suggestion; tiled layouts remain unsupported. Tests: services::xg_linear::tests. |
| `crates/loader/src/services/xg_linear_computer.rs` | Recovered `XGCreateTextureComputer` and its bounded single-mip, single-layer linear layout subset. Tiled formats, arbitrary resources and GPU simulation remain unsupported. Tests: module units and runtime_file_types wave34. |
| `crates/loader/src/services/xnetworking.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/startup.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/tls.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/trap_hits.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/trap_stubs.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/virtual_reservations.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/x86_avx.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/x86_decode.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/x86_exec.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/x86_simd.rs` | Pending source and contract review; no recovery or verification claim. |
| `crates/loader/src/x86_table.rs` | Pending source and contract review; no recovery or verification claim. |
