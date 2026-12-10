#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    const E_INVALIDARG_HRESULT: u64 = 0x8007_0057;
    const E_ACCESSDENIED_HRESULT: u64 = 0x8007_0005;

    const VERTEX_ADDRESS: u64 = 0x0001_0000;
    const READBACK_ADDRESS: u64 = 0x0002_0000;
    const HANDLE_SLOT: u64 = 0x0003_0000;
    const READ_ONLY_ADDRESS: u64 = 0x0004_0000;
    const UNMAPPED_ADDRESS: u64 = 0x0009_0000;
    /// The guest stack the arguments beyond the fourth are written to.
    const STACK_ADDRESS: u64 = 0x0006_0000;
    /// The guest memory the texture of the textured round trip lives in.
    const TEXTURE_ADDRESS: u64 = 0x0007_0000;

    fn state() -> Arc<ServicesState> {
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0))))
    }

    fn memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(VERTEX_ADDRESS, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("vertex region");
        memory
            .map_region(READBACK_ADDRESS, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("readback region");
        memory
            .map_region(HANDLE_SLOT, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("handle slot region");
        memory
            .map_region(READ_ONLY_ADDRESS, 0x1000, MemoryPermissions::READ_ONLY)
            .expect("read-only region");
        memory
            .map_region(STACK_ADDRESS, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("stack region");
        memory
            .map_region(TEXTURE_ADDRESS, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("texture region");
        memory
    }

    /// The arguments of a call, with the arguments beyond the fourth written
    /// on the guest stack.
    fn call_args(
        memory: &mut GuestMemory,
        rcx: u64,
        rdx: u64,
        r8: u64,
        r9: u64,
        stack: &[u64],
    ) -> Win64Args {
        for (index, value) in stack.iter().enumerate() {
            let at = STACK_ADDRESS + 40 + 8 * index as u64;
            memory.write_u64(at, *value).expect("stack argument");
        }
        Win64Args {
            rcx,
            rdx,
            r8,
            r9,
            rsp: STACK_ADDRESS,
        }
    }

    fn call(
        state: &Arc<ServicesState>,
        rcx: u64,
        rdx: u64,
        r8: u64,
        r9: u64,
        memory: &mut GuestMemory,
    ) -> u64 {
        let args = Win64Args {
            rcx,
            rdx,
            r8,
            r9,
            rsp: 0,
        };
        xenora_create_device(state, &args, memory).expect("service call succeeds")
    }

    /// The three vertex positions of a triangle that covers a 4 by 3 viewport.
    fn covering_vertices() -> Vec<u8> {
        let positions: [[f32; 4]; 3] = [
            [-3.0, 11.0 / 3.0, 0.0, 1.0],
            [-3.0, -7.0, 0.0, 1.0],
            [5.0, 11.0 / 3.0, 0.0, 1.0],
        ];
        let mut bytes = Vec::new();
        for position in positions {
            for value in position {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        bytes
    }

    #[test]
    fn invalid_device_handle_is_rejected() {
        let state = state();
        let mut memory = memory();
        let invalid = 0xDEAD_BEEF_u64;
        let result = {
            let args = Win64Args {
                rcx: invalid,
                rdx: 0,
                r8: HANDLE_SLOT,
                r9: 0,
                rsp: 0,
            };
            xenora_create_command_queue(&state, &args, &mut memory).expect("service call succeeds")
        };
        assert_eq!(result, E_INVALIDARG_HRESULT);
    }

    #[test]
    fn zero_out_pointer_is_rejected() {
        let state = state();
        let mut memory = memory();
        let args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let result =
            xenora_create_device(&state, &args, &mut memory).expect("service call succeeds");
        assert_eq!(result, E_INVALIDARG_HRESULT);
    }

    fn live_objects(state: &Arc<ServicesState>) -> [usize; 5] {
        let graphics = state.graphics.lock().expect("graphics state");
        graphics.live_counts()
    }

    fn create_device_handle(state: &Arc<ServicesState>, memory: &mut GuestMemory) -> u64 {
        let args = Win64Args {
            rcx: HANDLE_SLOT,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_device(state, &args, memory).expect("service call succeeds"),
            ok()
        );
        memory.read_u64(HANDLE_SLOT).expect("handle slot")
    }

    #[test]
    fn create_services_reject_unwritable_out_pointers_without_allocating() {
        let state = state();
        let mut memory = memory();
        let before = live_objects(&state);
        // Unmapped, read-only, and a slot that starts inside the region but
        // crosses its end. Each must be refused before a device exists.
        for out in [
            UNMAPPED_ADDRESS,
            READ_ONLY_ADDRESS,
            HANDLE_SLOT + 0x1000 - 4,
        ] {
            let args = Win64Args {
                rcx: out,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            assert_eq!(
                xenora_create_device(&state, &args, &mut memory).expect("service call succeeds"),
                E_INVALIDARG_HRESULT,
                "out pointer {out:#x} was accepted"
            );
            assert_eq!(
                live_objects(&state),
                before,
                "out pointer {out:#x} allocated"
            );
        }
    }

    #[test]
    fn a_buffer_with_an_unwritable_out_pointer_allocates_nothing() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let before = live_objects(&state);
        for out in [
            UNMAPPED_ADDRESS,
            READ_ONLY_ADDRESS,
            HANDLE_SLOT + 0x1000 - 4,
        ] {
            let args = Win64Args {
                rcx: device,
                rdx: VERTEX_ADDRESS,
                r8: 16,
                r9: out,
                rsp: 0,
            };
            assert_eq!(
                xenora_create_buffer(&state, &args, &mut memory).expect("service call succeeds"),
                E_INVALIDARG_HRESULT,
                "out pointer {out:#x} was accepted"
            );
            assert_eq!(
                live_objects(&state),
                before,
                "out pointer {out:#x} allocated"
            );
        }
    }

    #[test]
    fn texture_creation_with_unwritable_handle_outputs_is_transactional() {
        check_binding_creator_outputs(|state, device, out, memory| {
            let args = call_args(
                memory,
                device,
                2,
                2,
                u64::from(DXGI_FORMAT_R8G8B8A8_UNORM),
                &[TEXTURE_ADDRESS, out],
            );
            xenora_create_texture2d(state, &args, memory)
        });
    }

    #[test]
    fn heap_creation_with_unwritable_handle_outputs_is_transactional() {
        check_binding_creator_outputs(|state, device, out, memory| {
            let args = call_args(
                memory,
                device,
                u64::from(HEAP_TYPE_CBV_SRV_UAV),
                1,
                out,
                &[],
            );
            xenora_create_descriptor_heap(state, &args, memory)
        });
    }

    fn textured_rts0_payload() -> Vec<u8> {
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let table = |kind| Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Range {
                kind,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        };
        RootSignature {
            static_samplers: vec![], version: 1,
            flags: 0,
            parameters: vec![table(0), table(3)],
        }
        .encode_rts0()
        .expect("valid test RTS0 payload")
    }

    #[test]
    fn rts0_root_signature_creation_validates_payload_and_reaches_runtime() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let payload = textured_rts0_payload();
        let payload_address = HANDLE_SLOT + 0x200;
        memory
            .write_bytes(payload_address, &payload)
            .expect("payload bytes");
        let out = HANDLE_SLOT + 0x40;
        let args = Win64Args {
            rcx: device,
            rdx: payload_address,
            r8: payload.len() as u64,
            r9: out,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_root_signature_rts0(&state, &args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        assert_ne!(memory.read_u64(out).expect("root signature handle"), 0);

        let before = live_objects(&state);
        for (address, length) in [
            (payload_address + 1, payload.len() as u64),
            (payload_address, 20),
            (payload_address, payload.len() as u64 + 4),
        ] {
            let args = Win64Args {
                rcx: device,
                rdx: address,
                r8: length,
                r9: out,
                rsp: 0,
            };
            assert_eq!(
                xenora_create_root_signature_rts0(&state, &args, &mut memory)
                    .expect("service call succeeds"),
                E_INVALIDARG_HRESULT,
                "address {address:#x}, length {length}"
            );
        }

        use crate::root_signature_codec::{Binding, Parameter, RootSignature};
        let constants = RootSignature {
            static_samplers: vec![], version: 1,
            flags: 0,
            parameters: vec![Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 0,
                    space: 0,
                    count: 1,
                },
            }],
        }
        .encode_rts0()
        .expect("valid constants RTS0 payload");
        memory
            .write_bytes(payload_address, &constants)
            .expect("constants payload bytes");
        let args = Win64Args {
            rcx: device,
            rdx: payload_address,
            r8: constants.len() as u64,
            r9: out,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_root_signature_rts0(&state, &args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
        assert_eq!(live_objects(&state), before, "rejections allocated objects");
    }

    #[test]
    fn rts0_creation_admits_bounded_generalized_tables_and_rejects_overflow() {
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let payload_address = HANDLE_SLOT + 0x200;
        let out = HANDLE_SLOT + 0x40;
        let create = |memory: &mut GuestMemory, payload: &[u8]| {
            memory
                .write_bytes(payload_address, payload)
                .expect("RTS0 payload bytes");
            let args = Win64Args {
                rcx: device,
                rdx: payload_address,
                r8: payload.len() as u64,
                r9: out,
                rsp: 0,
            };
            xenora_create_root_signature_rts0(&state, &args, memory).expect("service call succeeds")
        };
        let range = |kind, count, register, offset| Range {
            kind,
            count,
            register,
            space: 0,
            flags: 0,
            offset,
        };

        // An unused vertex-stage table is admitted. The executable pixel `t0`
        // binding sits in the second, appended range of a multi-range table,
        // and visibility ALL makes the sampler visible to the pixel stage.
        let generalized = RootSignature {
            static_samplers: vec![], version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 1,
                    binding: Binding::Table(vec![range(0, 1, 0, 0)]),
                },
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![range(0, 1, 5, 0), range(0, 1, 0, u32::MAX)]),
                },
                Parameter {
                    visibility: 0,
                    binding: Binding::Table(vec![range(3, 1, 0, 0)]),
                },
            ],
        }
        .encode_rts0()
        .expect("valid generalized RTS0 payload");
        assert_eq!(create(&mut memory, &generalized), ok());
        assert_ne!(memory.read_u64(out).expect("root signature handle"), 0);

        // The RTS0 codec itself permits this sparse range, but the bounded
        // runtime heap capacity is 64 descriptors: offset 63 plus two
        // descriptors crosses that boundary and must not allocate a handle.
        let before = live_objects(&state);
        let overflowing = RootSignature {
            static_samplers: vec![], version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![range(0, 2, 0, 63)]),
                },
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![range(3, 1, 0, 0)]),
                },
            ],
        }
        .encode_rts0()
        .expect("structurally valid overflowing RTS0 payload");
        assert_eq!(create(&mut memory, &overflowing), E_INVALIDARG_HRESULT);
        assert_eq!(live_objects(&state), before, "rejection allocated objects");
    }

    #[test]
    fn root_signature_creation_with_unwritable_handle_outputs_is_transactional() {
        check_binding_creator_outputs(|state, device, out, memory| {
            let args = call_args(memory, device, 0, 1, out, &[]);
            xenora_create_root_signature(state, &args, memory)
        });
    }

    #[test]
    fn fence_creation_with_unwritable_handle_outputs_is_transactional() {
        check_binding_creator_outputs(|state, device, out, memory| {
            let args = call_args(memory, device, 0x1_0000_0003, out, 0, &[]);
            xenora_create_fence(state, &args, memory)
        });
    }

    fn check_binding_creator_outputs(
        create: impl Fn(&Arc<ServicesState>, u64, u64, &mut GuestMemory) -> Result<u64, ExitReason>,
    ) {
        let state = state();
        let mut memory = memory();
        memory
            .map_region(
                READ_ONLY_ADDRESS - 0x1000,
                0x1000,
                MemoryPermissions::READ_WRITE,
            )
            .expect("writable page adjacent to the read-only page");
        let partial_outputs = [HANDLE_SLOT + 0x1000 - 4, READ_ONLY_ADDRESS - 4];
        let marker = 0x1234_5678;
        for out in partial_outputs {
            memory.write_u32(out, marker).expect("writable prefix");
        }

        for out in [0, READ_ONLY_ADDRESS, UNMAPPED_ADDRESS, u64::MAX - 3]
            .into_iter()
            .chain(partial_outputs)
        {
            let device = create_device_handle(&state, &mut memory);
            assert_eq!(
                create(&state, device, out, &mut memory).expect("service call succeeds"),
                E_INVALIDARG_HRESULT,
                "out pointer {out:#x}"
            );
            if partial_outputs.contains(&out) {
                assert_eq!(memory.read_u32(out).expect("writable prefix"), marker);
            }
            let args = call_args(&mut memory, device, 0, 0, 0, &[]);
            assert_eq!(
                xenora_destroy_device(&state, &args, &mut memory).expect("service call succeeds"),
                ok(),
                "rejected out pointer {out:#x} left a live child"
            );
        }

        memory
            .map_region(HANDLE_SLOT + 0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("second writable handle page");
        let out = partial_outputs[0];
        let device = create_device_handle(&state, &mut memory);
        memory
            .write_u64(out, u64::MAX)
            .expect("split writable output");
        assert_eq!(
            create(&state, device, out, &mut memory).expect("service call succeeds"),
            ok()
        );
        let handle = memory.read_u64(out).expect("published graphics handle");
        assert_ne!(handle, 0);
        assert_ne!(handle, u64::MAX);
    }

    #[test]
    fn repeated_device_creation_and_destruction_leaves_no_objects() {
        let state = state();
        let mut memory = memory();
        let empty = [0; 5];
        for _ in 0..3 {
            let device = create_device_handle(&state, &mut memory);
            assert_eq!(live_objects(&state), [1, 0, 0, 0, 0]);
            let args = Win64Args {
                rcx: device,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0,
            };
            assert_eq!(
                xenora_destroy_device(&state, &args, &mut memory).expect("service call succeeds"),
                ok()
            );
            assert_eq!(live_objects(&state), empty);
        }
    }

    #[test]
    fn a_queue_belongs_to_its_own_device() {
        let state = state();
        let mut memory = memory();
        let first = create_device_handle(&state, &mut memory);
        // The handle slot is reused, so keep the first device before making
        // the second one.
        let slot = 0x0005_0000;
        memory
            .map_region(slot, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("second handle slot");
        let args = Win64Args {
            rcx: slot,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_device(&state, &args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let second = memory.read_u64(slot).expect("handle slot");
        assert_ne!(first, second);

        let queue_args = Win64Args {
            rcx: first,
            rdx: 0,
            r8: HANDLE_SLOT,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_queue(&state, &queue_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let queue = memory.read_u64(HANDLE_SLOT).expect("handle slot");

        // Destroying the other device must not touch the first device's queue.
        let destroy = Win64Args {
            rcx: second,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_device(&state, &destroy, &mut memory).expect("service call succeeds"),
            ok()
        );
        let destroy_queue = Win64Args {
            rcx: queue,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_command_queue(&state, &destroy_queue, &mut memory)
                .expect("service call succeeds"),
            ok(),
            "the queue still belongs to the first device"
        );
    }

    #[test]
    fn zero_viewport_width_is_rejected() {
        let state = state();
        let mut memory = memory();
        let args = Win64Args {
            rcx: 1,
            rdx: 0,
            r8: 3,
            r9: 0,
            rsp: 0,
        };
        let result =
            xenora_set_viewport(&state, &args, &mut memory).expect("service call succeeds");
        assert_eq!(result, E_INVALIDARG_HRESULT);
    }

    #[test]
    fn device_outlives_its_queue() {
        let state = state();
        let mut memory = memory();
        let args = Win64Args {
            rcx: HANDLE_SLOT,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_device(&state, &args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let device = memory.read_u64(HANDLE_SLOT).expect("device handle");
        let queue_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: HANDLE_SLOT + 8,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_queue(&state, &queue_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let queue = memory.read_u64(HANDLE_SLOT + 8).expect("queue handle");

        let destroy_device_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_device(&state, &destroy_device_args, &mut memory)
                .expect("service call succeeds"),
            E_ACCESSDENIED_HRESULT
        );

        let destroy_queue_args = Win64Args {
            rcx: queue,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_command_queue(&state, &destroy_queue_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        assert_eq!(
            xenora_destroy_device(&state, &destroy_device_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
    }

    /// Run one guest draw through the software reference backend and return
    /// the service state, the guest memory and the render target handle.
    fn executed_draw(instance_count: u32) -> (Arc<ServicesState>, GuestMemory, u64) {
        let state = state();
        let mut memory = memory();
        memory
            .write_bytes(VERTEX_ADDRESS, &covering_vertices())
            .expect("vertex data");

        // Device.
        let args = Win64Args {
            rcx: HANDLE_SLOT,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_device(&state, &args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let device = memory.read_u64(HANDLE_SLOT).expect("device handle");

        // Command queue and allocator.
        let queue_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: HANDLE_SLOT + 8,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_queue(&state, &queue_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let queue = memory.read_u64(HANDLE_SLOT + 8).expect("queue handle");
        let allocator_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: HANDLE_SLOT + 16,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_allocator(&state, &allocator_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let allocator = memory.read_u64(HANDLE_SLOT + 16).expect("allocator handle");

        // Command list.
        let list_args = Win64Args {
            rcx: device,
            rdx: allocator,
            r8: 0,
            r9: HANDLE_SLOT + 24,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_list(&state, &list_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let list = memory.read_u64(HANDLE_SLOT + 24).expect("list handle");

        // A 4 by 3 render target and a vertex buffer over the guest data.
        let target_args = Win64Args {
            rcx: device,
            rdx: 4,
            r8: 3,
            r9: HANDLE_SLOT + 32,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_render_target(&state, &target_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let target = memory.read_u64(HANDLE_SLOT + 32).expect("target handle");
        let buffer_args = Win64Args {
            rcx: device,
            rdx: VERTEX_ADDRESS,
            r8: 48,
            r9: HANDLE_SLOT + 40,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_buffer(&state, &buffer_args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let buffer = memory.read_u64(HANDLE_SLOT + 40).expect("buffer handle");

        // Record the draw.
        let set_target_args = Win64Args {
            rcx: list,
            rdx: target,
            r8: 0xFF00_0000,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_render_target(&state, &set_target_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let viewport_args = Win64Args {
            rcx: list,
            rdx: 4,
            r8: 3,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_viewport(&state, &viewport_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let vertex_args = call_args(&mut memory, list, 0, buffer, 0, &[16]);
        assert_eq!(
            xenora_set_vertex_buffer(&state, &vertex_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let draw_args = Win64Args {
            rcx: list,
            rdx: 3,
            r8: u64::from(instance_count),
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_draw(&state, &draw_args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let close_args = Win64Args {
            rcx: list,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_close_command_list(&state, &close_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );

        // Execute.
        let execute_args = Win64Args {
            rcx: queue,
            rdx: list,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_execute_command_lists(&state, &execute_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        (state, memory, target)
    }

    #[test]
    fn software_reference_round_trip() {
        for count in [1, 3, u32::MAX] {
            let (state, mut memory, target) = executed_draw(count);
            let readback_args = Win64Args {
                rcx: target,
                rdx: READBACK_ADDRESS,
                r8: 48,
                r9: 0,
                rsp: 0,
            };
            assert_eq!(
                xenora_readback_resource(&state, &readback_args, &mut memory)
                    .expect("service call succeeds"),
                ok()
            );
            let mut pixels = [0u8; 48];
            memory
                .read_bytes(READBACK_ADDRESS, &mut pixels)
                .expect("readback bytes");
            assert_eq!(pixels.len(), 4 * 3 * 4);
            for pixel in pixels.as_chunks::<4>().0 {
                assert_eq!(*pixel, [255u8, 0, 0, 255]);
            }
        }
    }

    #[test]
    fn last_frame_info_reports_the_executed_draw() {
        let (state, mut memory, _target) = executed_draw(1);
        let info_args = Win64Args {
            rcx: HANDLE_SLOT + 48,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_get_last_frame_info(&state, &info_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let mut info = [0u8; 16];
        memory
            .read_bytes(HANDLE_SLOT + 48, &mut info)
            .expect("frame info");
        assert_eq!(
            u32::from_le_bytes(info[0..4].try_into().expect("backend")),
            0
        );
        assert_eq!(u32::from_le_bytes(info[4..8].try_into().expect("width")), 4);
        assert_eq!(
            u32::from_le_bytes(info[8..12].try_into().expect("height")),
            3
        );
        assert_eq!(
            u32::from_le_bytes(info[12..16].try_into().expect("draw count")),
            1
        );
    }

    #[test]
    fn service_calls_report_their_hresult() {
        let state = state();
        let mut memory = memory();
        // A call that only exercises the argument plumbing still returns a
        // status rather than faulting the guest.
        assert_eq!(call(&state, 0, 0, 0, 0, &mut memory), E_INVALIDARG_HRESULT);
    }

    /// The pixels of the 2 by 2 texture of the textured round trip: column 0
    /// is red, column 1 is blue.
    fn texture_pixels() -> Vec<u8> {
        vec![
            255, 0, 0, 255, 0, 0, 255, 255, 255, 0, 0, 255, 0, 0, 255, 255,
        ]
    }

    /// The vertices of a triangle that covers the whole viewport: a float4
    /// position and a float4 texture coordinate each.
    fn textured_vertices() -> Vec<u8> {
        let positions: [[f32; 4]; 3] = [
            [-1.0, -1.0, 0.0, 1.0],
            [3.0, -1.0, 0.0, 1.0],
            [-1.0, 3.0, 0.0, 1.0],
        ];
        let texcoords: [[f32; 4]; 3] = [
            [0.25, 0.5, 0.0, 0.0],
            [0.25, 0.5, 0.0, 0.0],
            [0.25, 0.5, 0.0, 0.0],
        ];
        let mut bytes = Vec::new();
        for (position, texcoord) in positions.iter().zip(&texcoords) {
            for value in position.iter().chain(texcoord.iter()) {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        bytes
    }

    #[test]
    fn descriptor_heap_with_an_unsupported_type_is_rejected() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let args = Win64Args {
            rcx: device,
            rdx: 2,
            r8: 1,
            r9: HANDLE_SLOT + 64,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
    }

    #[test]
    fn guest_sampler_descriptor_checks_fields_pointer_and_heap() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let out = HANDLE_SLOT + 80;
        let args = Win64Args {
            rcx: device,
            rdx: u64::from(HEAP_TYPE_SAMPLER),
            r8: 1,
            r9: out,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &args, &mut memory).unwrap(),
            ok()
        );
        let heap = memory.read_u64(out).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: heap,
            r8: 0,
            r9: TEXTURE_ADDRESS,
            rsp: 0,
        };
        let valid = [0u32, 1, 4, 3, 0, 1, 1, 0, 0, 0, 0, 0, 1.0f32.to_bits()];
        for (field, value) in [
            (0, 0x15),
            (1, 0),
            (2, 6),
            (3, 2),
            (4, 1.0f32.to_bits()),
            (5, 2),
            (6, 2),
            (7, 0.5f32.to_bits()),
            (11, 1.0f32.to_bits()),
            (12, f32::NAN.to_bits()),
            (12, f32::INFINITY.to_bits()),
            (12, (-1.0f32).to_bits()),
        ] {
            let mut words = valid;
            words[field] = value;
            memory
                .write_bytes(
                    TEXTURE_ADDRESS,
                    &words
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect::<Vec<_>>(),
                )
                .unwrap();
            assert_eq!(
                xenora_create_sampler_from_desc(&state, &args, &mut memory).unwrap(),
                invalid_arg(),
                "field {field}"
            );
        }
        memory
            .write_bytes(
                TEXTURE_ADDRESS,
                &valid
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        assert_eq!(
            xenora_create_sampler_from_desc(&state, &args, &mut memory).unwrap(),
            ok()
        );
        for pointer in [
            0,
            TEXTURE_ADDRESS + 1,
            UNMAPPED_ADDRESS,
            TEXTURE_ADDRESS + 0x1000 - 48,
        ] {
            let bad = Win64Args {
                r9: pointer,
                ..args
            };
            assert_eq!(
                xenora_create_sampler_from_desc(&state, &bad, &mut memory).unwrap(),
                invalid_arg()
            );
        }
        let bad_slot = Win64Args { r8: 1, ..args };
        assert_eq!(
            xenora_create_sampler_from_desc(&state, &bad_slot, &mut memory).unwrap(),
            invalid_arg()
        );
    }

    #[test]
    fn guest_point_sampler_keeps_legacy_clamp_and_rejects_unsupported_axes() {
        assert_eq!(
            guest_address_mode(1),
            Some(D3D12_TEXTURE_ADDRESS_MODE_CLAMP)
        );
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let out = HANDLE_SLOT + 80;
        let heap_args = Win64Args {
            rcx: device,
            rdx: u64::from(HEAP_TYPE_SAMPLER),
            r8: 1,
            r9: out,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &heap_args, &mut memory).unwrap(),
            ok()
        );
        let heap = memory.read_u64(out).unwrap();
        for (filter, modes, expected) in [
            (0, [2, 5, 3], ok()),
            (0, [5, 2, 1], ok()),
            (0, [1, 1, 1], ok()),
            (0, [2, 5, 2], invalid_arg()),
            (0, [2, 5, 5], invalid_arg()),
            (0, [4, 3, 3], invalid_arg()),
            (0, [3, 99, 3], invalid_arg()),
            (1, [2, 5, 3], invalid_arg()),
        ] {
            let args = call_args(&mut memory, device, heap, 0, filter, &modes);
            assert_eq!(
                xenora_create_sampler(&state, &args, &mut memory).unwrap(),
                expected,
                "{filter} {modes:?}"
            );
        }
    }

    #[test]
    fn invalid_guest_texture_format_or_bc1_extent_preserves_the_output_handle() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let out = HANDLE_SLOT + 64;
        for (width, height, format) in [(3, 4, 71), (4, 5, 71), (68, 4, 71), (4, 4, 72)] {
            memory.write_u64(out, 0xface).unwrap();
            let args = call_args(
                &mut memory,
                device,
                width,
                height,
                format,
                &[TEXTURE_ADDRESS, out],
            );
            assert_eq!(
                xenora_create_texture2d(&state, &args, &mut memory).unwrap(),
                E_INVALIDARG_HRESULT
            );
            assert_eq!(memory.read_u64(out).unwrap(), 0xface);
        }
    }

    #[test]
    fn shader_resource_view_with_a_different_format_is_rejected() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        memory
            .write_bytes(TEXTURE_ADDRESS, &texture_pixels())
            .expect("texture data");
        let texture_args = call_args(
            &mut memory,
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM as u64,
            &[TEXTURE_ADDRESS, HANDLE_SLOT + 64],
        );
        assert_eq!(
            xenora_create_texture2d(&state, &texture_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let texture = memory.read_u64(HANDLE_SLOT + 64).expect("texture handle");
        let heap_args = Win64Args {
            rcx: device,
            rdx: HEAP_TYPE_CBV_SRV_UAV as u64,
            r8: 1,
            r9: HANDLE_SLOT + 72,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &heap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let heap = memory.read_u64(HANDLE_SLOT + 72).expect("heap handle");
        // The view's format differs from the resource's.
        let view_args = call_args(&mut memory, device, heap, 0, texture, &[71u64]);
        assert_eq!(
            xenora_create_shader_resource_view(&state, &view_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
    }

    #[test]
    fn descriptor_slot_beyond_the_heap_is_rejected() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        memory
            .write_bytes(TEXTURE_ADDRESS, &texture_pixels())
            .expect("texture data");
        let texture_args = call_args(
            &mut memory,
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM as u64,
            &[TEXTURE_ADDRESS, HANDLE_SLOT + 64],
        );
        assert_eq!(
            xenora_create_texture2d(&state, &texture_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let texture = memory.read_u64(HANDLE_SLOT + 64).expect("texture handle");
        let srv_heap_args = Win64Args {
            rcx: device,
            rdx: HEAP_TYPE_CBV_SRV_UAV as u64,
            r8: 1,
            r9: HANDLE_SLOT + 72,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &srv_heap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let srv_heap = memory.read_u64(HANDLE_SLOT + 72).expect("heap handle");
        let sampler_heap_args = Win64Args {
            rcx: device,
            rdx: HEAP_TYPE_SAMPLER as u64,
            r8: 1,
            r9: HANDLE_SLOT + 80,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &sampler_heap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let sampler_heap = memory
            .read_u64(HANDLE_SLOT + 80)
            .expect("sampler heap handle");

        // The heap holds one descriptor, so slot 1 is beyond it.
        let view_args = call_args(&mut memory, device, srv_heap, 1, texture, &[28u64]);
        assert_eq!(
            xenora_create_shader_resource_view(&state, &view_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
        let sampler_args = call_args(
            &mut memory,
            device,
            sampler_heap,
            1,
            D3D12_FILTER_MIN_MAG_MIP_POINT as u64,
            &[
                SAMPLER_ADDRESS_CLAMP as u64,
                SAMPLER_ADDRESS_CLAMP as u64,
                SAMPLER_ADDRESS_CLAMP as u64,
            ],
        );
        assert_eq!(
            xenora_create_sampler(&state, &sampler_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
        // The descriptor table of root parameter 0 names slot 1 of the same
        // heap.
        let table_args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: srv_heap,
            r9: 1,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_graphics_root_descriptor_table(&state, &table_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
    }

    #[test]
    fn root_signature_with_equal_parameters_is_rejected() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0,
            r9: HANDLE_SLOT + 64,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_root_signature(&state, &args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
    }

    #[test]
    fn textured_draw_samples_the_guest_texture() {
        let state = state();
        let mut memory = memory();
        memory
            .write_bytes(TEXTURE_ADDRESS, &texture_pixels())
            .expect("texture data");
        memory
            .write_bytes(VERTEX_ADDRESS, &textured_vertices())
            .expect("vertex data");

        // Device, queue, allocator and command list.
        let device = create_device_handle(&state, &mut memory);
        let queue_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: HANDLE_SLOT + 8,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_queue(&state, &queue_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let queue = memory.read_u64(HANDLE_SLOT + 8).expect("queue handle");
        let allocator_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: HANDLE_SLOT + 16,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_allocator(&state, &allocator_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let allocator = memory.read_u64(HANDLE_SLOT + 16).expect("allocator handle");
        let list_args = Win64Args {
            rcx: device,
            rdx: allocator,
            r8: 0,
            r9: HANDLE_SLOT + 24,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_command_list(&state, &list_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let list = memory.read_u64(HANDLE_SLOT + 24).expect("list handle");

        // The texture, the vertex buffer and the render target.
        let texture_args = call_args(
            &mut memory,
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM as u64,
            &[TEXTURE_ADDRESS, HANDLE_SLOT + 32],
        );
        assert_eq!(
            xenora_create_texture2d(&state, &texture_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let texture = memory.read_u64(HANDLE_SLOT + 32).expect("texture handle");
        let buffer_args = Win64Args {
            rcx: device,
            rdx: VERTEX_ADDRESS,
            r8: 96,
            r9: HANDLE_SLOT + 40,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_buffer(&state, &buffer_args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let buffer = memory.read_u64(HANDLE_SLOT + 40).expect("buffer handle");
        let target_args = Win64Args {
            rcx: device,
            rdx: 2,
            r8: 2,
            r9: HANDLE_SLOT + 48,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_render_target(&state, &target_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let target = memory.read_u64(HANDLE_SLOT + 48).expect("target handle");

        // One descriptor in each heap.
        let srv_heap_args = Win64Args {
            rcx: device,
            rdx: HEAP_TYPE_CBV_SRV_UAV as u64,
            r8: 1,
            r9: HANDLE_SLOT + 56,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &srv_heap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let srv_heap = memory.read_u64(HANDLE_SLOT + 56).expect("heap handle");
        let sampler_heap_args = Win64Args {
            rcx: device,
            rdx: HEAP_TYPE_SAMPLER as u64,
            r8: 1,
            r9: HANDLE_SLOT + 64,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_descriptor_heap(&state, &sampler_heap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let sampler_heap = memory
            .read_u64(HANDLE_SLOT + 64)
            .expect("sampler heap handle");

        // The view, the sampler and the root signature.
        let view_args = call_args(&mut memory, device, srv_heap, 0, texture, &[28u64]);
        assert_eq!(
            xenora_create_shader_resource_view(&state, &view_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let sampler_args = call_args(
            &mut memory,
            device,
            sampler_heap,
            0,
            D3D12_FILTER_MIN_MAG_MIP_POINT as u64,
            &[
                SAMPLER_ADDRESS_CLAMP as u64,
                SAMPLER_ADDRESS_CLAMP as u64,
                SAMPLER_ADDRESS_CLAMP as u64,
            ],
        );
        assert_eq!(
            xenora_create_sampler(&state, &sampler_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let rts0 = textured_rts0_payload();
        let rts0_address = HANDLE_SLOT + 0x200;
        memory
            .write_bytes(rts0_address, &rts0)
            .expect("RTS0 payload bytes");
        let root_args = Win64Args {
            rcx: device,
            rdx: rts0_address,
            r8: rts0.len() as u64,
            r9: HANDLE_SLOT + 72,
            rsp: 0,
        };
        assert_eq!(
            xenora_create_root_signature_rts0(&state, &root_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let root_signature = memory
            .read_u64(HANDLE_SLOT + 72)
            .expect("root signature handle");

        // Bind the heaps, the root signature and the two tables.
        let heaps_args = Win64Args {
            rcx: list,
            rdx: srv_heap,
            r8: sampler_heap,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_descriptor_heaps(&state, &heaps_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let root_args = Win64Args {
            rcx: list,
            rdx: root_signature,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_graphics_root_signature(&state, &root_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let srv_table_args = Win64Args {
            rcx: list,
            rdx: 0,
            r8: srv_heap,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_graphics_root_descriptor_table(&state, &srv_table_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let sampler_table_args = Win64Args {
            rcx: list,
            rdx: 1,
            r8: sampler_heap,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_graphics_root_descriptor_table(&state, &sampler_table_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );

        // The render target, the viewport and the draw.
        let set_target_args = Win64Args {
            rcx: list,
            rdx: target,
            r8: 0xFF00_0000,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_render_target(&state, &set_target_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let viewport_args = Win64Args {
            rcx: list,
            rdx: 2,
            r8: 2,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_set_viewport(&state, &viewport_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let vertex_args = call_args(&mut memory, list, 0, buffer, 0, &[32]);
        assert_eq!(
            xenora_set_vertex_buffer(&state, &vertex_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let draw_args = Win64Args {
            rcx: list,
            rdx: 3,
            r8: 1,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_draw(&state, &draw_args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let close_args = Win64Args {
            rcx: list,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_close_command_list(&state, &close_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let execute_args = Win64Args {
            rcx: queue,
            rdx: list,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_execute_command_lists(&state, &execute_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );

        // The frame is the colour of the texture's red column.
        let readback_args = Win64Args {
            rcx: target,
            rdx: READBACK_ADDRESS,
            r8: 16,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_readback_resource(&state, &readback_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let mut pixels = [0u8; 16];
        memory
            .read_bytes(READBACK_ADDRESS, &mut pixels)
            .expect("readback bytes");
        assert_eq!(pixels.len(), 2 * 2 * 4);
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [255u8, 0, 0, 255]);
        }

        // The software reference backend drew the frame.
        let info_args = Win64Args {
            rcx: HANDLE_SLOT + 88,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_get_last_frame_info(&state, &info_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let mut info = [0u8; 16];
        memory
            .read_bytes(HANDLE_SLOT + 88, &mut info)
            .expect("frame info");
        assert_eq!(
            u32::from_le_bytes(info[0..4].try_into().expect("backend")),
            0
        );
        assert_eq!(u32::from_le_bytes(info[4..8].try_into().expect("width")), 2);
        assert_eq!(
            u32::from_le_bytes(info[8..12].try_into().expect("height")),
            2
        );
        assert_eq!(
            u32::from_le_bytes(info[12..16].try_into().expect("draw count")),
            1
        );
    }

    #[test]
    fn gpu_address_exports_reserve_map_translate_and_release() {
        let state = state();
        let mut memory = memory();
        let device = create_device_handle(&state, &mut memory);
        let buffer_args = call_args(
            &mut memory,
            device,
            VERTEX_ADDRESS,
            64,
            HANDLE_SLOT + 8,
            &[],
        );
        assert_eq!(
            xenora_create_buffer(&state, &buffer_args, &mut memory).expect("service call succeeds"),
            ok()
        );
        let resource = memory.read_u64(HANDLE_SLOT + 8).expect("buffer handle");
        let base = 0x2_0000_0000u64;

        let reserve_args = Win64Args {
            rcx: device,
            rdx: base,
            r8: 64,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_reserve_gpu_address(&state, &reserve_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        assert_eq!(
            xenora_reserve_gpu_address(&state, &reserve_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );

        let map_args = call_args(&mut memory, device, base, 64, resource, &[0]);
        assert_eq!(
            xenora_map_gpu_address(&state, &map_args, &mut memory).expect("service call succeeds"),
            ok()
        );

        // A mapped resource cannot be destroyed through the guest ABI.
        let destroy_args = Win64Args {
            rcx: resource,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_resource(&state, &destroy_args, &mut memory)
                .expect("service call succeeds"),
            E_ACCESSDENIED_HRESULT
        );

        let out_resource = HANDLE_SLOT + 16;
        let out_offset = HANDLE_SLOT + 24;
        let translate_args = call_args(
            &mut memory,
            device,
            base + 0x20,
            4,
            out_resource,
            &[out_offset],
        );
        assert_eq!(
            xenora_translate_gpu_address(&state, &translate_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        assert_eq!(
            memory.read_u64(out_resource).expect("translated resource"),
            resource
        );
        assert_eq!(
            memory.read_u64(out_offset).expect("translated offset"),
            0x20
        );

        // An unwritable output pointer is rejected before the translation.
        let bad_args = call_args(
            &mut memory,
            device,
            base,
            4,
            UNMAPPED_ADDRESS,
            &[out_offset],
        );
        assert_eq!(
            xenora_translate_gpu_address(&state, &bad_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );

        let unmap_args = Win64Args {
            rcx: device,
            rdx: base,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_unmap_gpu_address(&state, &unmap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        assert_eq!(
            xenora_translate_gpu_address(&state, &translate_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
        assert_eq!(
            xenora_release_gpu_address(&state, &unmap_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        // The range is gone, so releasing it again is an invalid argument.
        assert_eq!(
            xenora_release_gpu_address(&state, &unmap_args, &mut memory)
                .expect("service call succeeds"),
            E_INVALIDARG_HRESULT
        );
        assert_eq!(
            xenora_destroy_resource(&state, &destroy_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
        let destroy_device_args = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            xenora_destroy_device(&state, &destroy_device_args, &mut memory)
                .expect("service call succeeds"),
            ok()
        );
    }
}
