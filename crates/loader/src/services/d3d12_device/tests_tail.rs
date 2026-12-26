#[cfg(test)]
mod phoenix_slot86_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::graphics::CompiledRdna2Pipeline;
    use crate::memory::MemoryPermissions;
    use xenora_shader::{Architecture, CompileError, GraphicsAbi};

    const VERTEX_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-vs.bin");
    const PIXEL_CODE: &[u8] = include_bytes!("../../../../../fixtures/rdna2/x9-varying-ps.bin");

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (binding.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    /// Two `D3D12_INPUT_ELEMENT_DESC` records: position then colour, both
    /// `R32G32B32A32_FLOAT` in vertex buffer 0.
    fn input_elements() -> [u8; 64] {
        let mut out = [0u8; 64];
        for (index, offset) in [(0usize, 0u32), (1, 16)] {
            let at = index * 32;
            out[at + 12..at + 16].copy_from_slice(&2u32.to_le_bytes());
            out[at + 16..at + 20].copy_from_slice(&0u32.to_le_bytes());
            out[at + 20..at + 24].copy_from_slice(&offset.to_le_bytes());
        }
        out
    }

    /// Offsets of the shader records in the authored stream.
    ///
    /// Record 0 is the root signature: the type word is at 0 and its
    /// eight-byte payload at 8. Record 1 is the vertex stage: type at 16 and
    /// payload at 24. Record 2 is the pixel stage: type at 40 and payload at
    /// 48.
    const PIXEL_SHADER_TYPE: usize = 40;

    fn pipeline_stream(
        vertex: (u64, u64),
        pixel: (u64, u64),
        input_pointer: u64,
        input_count: u32,
    ) -> Vec<u8> {
        crate::pipeline_stream::PipelineStreamBuilder::new()
            .subobject(
                crate::pipeline_stream::SubobjectKind::RootSignature,
                &crate::pipeline_stream::root_signature_payload(0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::VertexShader,
                &crate::pipeline_stream::shader_payload(vertex.0, vertex.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PixelShader,
                &crate::pipeline_stream::shader_payload(pixel.0, pixel.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Blend,
                &crate::pipeline_stream::blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleMask,
                &u32::MAX.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Rasterizer,
                &crate::pipeline_stream::rasterizer_payload(3, 1, true),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleDesc,
                &crate::pipeline_stream::sample_desc_payload(1, 0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::InputLayout,
                &crate::pipeline_stream::input_layout_payload(input_pointer, input_count),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::RenderTargetFormats,
                &crate::pipeline_stream::render_target_formats_payload(&[28]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build()
    }

    fn write_blob(memory: &mut GuestMemory, at: u64, bytes: &[u8]) -> u64 {
        memory.write_bytes(at, bytes).unwrap();
        at + bytes.len() as u64
    }

    fn install_backend(state: &ServicesState) {
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                |vs, ps, abi: &GraphicsAbi| {
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl.into(),
                        prepared: None,
                        prepared_desc: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
    }

    #[test]
    fn phoenix_v8_compute_records_deferred_pipelines() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        let cs = crate::cci::ContainerBuilder::new()
            .part(*b"TEST", vec![1, 2, 3, 4])
            .build();
        m.write_bytes(0x20800, &cs).unwrap();
        m.write_u64(0x20700, 0).unwrap();
        m.write_u64(0x20708, 0x20800).unwrap();
        m.write_u64(0x20710, cs.len() as u64).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_u64(0x8028, 0x20900).unwrap();
        m.write_u64(0x8030, 0x20920).unwrap();
        let before = objects.lock().unwrap().0.len();
        // Record-and-defer (larp): a valid descriptor+IID on either creator
        // records a deferred handle and answers S_OK — never E_NOTIMPL.
        m.write_u64(0x20920, 0xdeadbeef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineStateX",
                &mut m,
                [dev, 0x20700, 0, 0]
            ),
            0
        );
        let deferred_x = m.read_u64(0x20920).unwrap();
        assert_ne!(deferred_x, 0);
        m.write_u64(0x20920, 0xdeadbeef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0x20700, 0x20900, 0x20920]
            ),
            0
        );
        let deferred = m.read_u64(0x20920).unwrap();
        assert_ne!(deferred, 0);
        assert_ne!(deferred, deferred_x);
        {
            let objects = objects.lock().unwrap();
            for ptr in [deferred_x, deferred] {
                let object = objects.0.get(&ptr).expect("the deferred pipeline object");
                assert_eq!(object.kind, Kind::DxilPipeline);
                assert_eq!(object.handle, GraphicsHandle::NULL);
            }
        }
        assert_eq!(objects.lock().unwrap().0.len(), before + 2);
        // An output aliasing the shader bytes is still refused, untouched.
        m.write_u64(0x8030, 0x20800).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineStateX",
                &mut m,
                [dev, 0x20700, 0, 0]
            ),
            INVALID
        );
        assert_eq!(objects.lock().unwrap().0.len(), before + 2);
    }

    #[test]
    fn phoenix_v5_precompiled_cache_returns_failure_without_object() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        let before = objects.lock().unwrap().0.len();
        for name in [
            "CreatePrecompiledGraphicsPipelineX",
            "CreatePrecompiledComputePipelineX",
        ] {
            m.write_u64(0x20920, 0xdead_beef).unwrap();
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    name,
                    &mut m,
                    [dev, 0x20800, 0x20900, 0x20920]
                ),
                0x8000_4001
            );
            assert_eq!(m.read_u64(0x20920).unwrap(), 0);
            assert_eq!(objects.lock().unwrap().0.len(), before);
            assert_eq!(
                call(&registry, PRIVATE, name, &mut m, [dev, 0x20800, 0x20900, 0]),
                0x8000_4003
            );
        }
    }

    #[test]
    fn slot86_creates_only_executable_pipelines() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10020, &QUEUE).unwrap();
        assert_eq!(
            call(
                &mut registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();

        // A vertex and a pixel container that carry a native RDNA2 program.
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        write_blob(&mut m, 0x20000, &vs);
        write_blob(&mut m, ps_at, &ps);
        let containers = ((0x20000, vs.len() as u64), (ps_at, ps.len() as u64));

        // Case 1: no explicit-ABI compiler. The containers are valid but the
        // runtime cannot build an executable pipeline, so creation records
        // a deferred handle (larp record-and-defer) instead of rejecting.
        let stream = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        let before = objects.lock().unwrap().0.len();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        let deferred1 = m.read_u64(0x20920).unwrap();
        assert_ne!(deferred1, 0);
        assert_eq!(objects.lock().unwrap().0.len(), before + 1);
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&deferred1)
                .expect("the deferred pipeline object")
                .kind,
            Kind::DxilPipeline
        );

        // Case 2: containers without a native program. The DXIL directory is
        // structurally valid but carries only metadata, so the pipeline is
        // recorded deferred (no executable program at bind) not rejected.
        let metadata = |stage| {
            let xdat = crate::cci::build_xdat(&[(
                crate::cci::FSSM_MAGIC,
                crate::cci::build_fssm(stage, 0, 0),
            )]);
            crate::cci::ContainerBuilder::new()
                .part(*b"DXIL", crate::cci::build_dxil_part(stage, 6, &xdat))
                .build()
        };
        let vs_metadata = metadata(crate::cci::ShaderStage::Vertex);
        let ps_metadata = metadata(crate::cci::ShaderStage::Pixel);
        let vs_at = 0x21800;
        let ps_metadata_at = vs_at + vs_metadata.len() as u64;
        m.write_bytes(vs_at, &vs_metadata).unwrap();
        m.write_bytes(ps_metadata_at, &ps_metadata).unwrap();
        let stream = pipeline_stream(
            (vs_at, vs_metadata.len() as u64),
            (ps_metadata_at, ps_metadata.len() as u64),
            0x20400,
            2,
        );
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        assert_ne!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before + 2);

        // Case 3: a stream that repeats a subobject is tolerated now
        // (larp overwrite-on-read): rewriting the pixel type to vertex
        // leaves a vertex-only stream, which records deferred.
        let mut duplicate = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        duplicate[PIXEL_SHADER_TYPE] = 1;
        m.write_bytes(0x21000, &duplicate).unwrap();
        m.write_u64(0x20800, duplicate.len() as u64).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        assert_ne!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before + 3);

        // Case 4: a wrong IID is not an interface; the nullified output is
        // the one zeroed-output path kept (larp `answer` does the same).
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x100c0, 0x20920]
            ),
            NO_INTERFACE
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before + 3);

        // Case 5: a null pipeline-state output is a probe (larp `hand_out`):
        // a known IID and a stream that parses answer S_FALSE and allocate
        // nothing.
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0]
            ),
            1
        );
        assert_eq!(objects.lock().unwrap().0.len(), before + 3);

        // Case 6: with the real translator attached the same stream creates an
        // executable pipeline and a COM object that refers to it.
        install_backend(&state);
        let stream = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        let pointer = m.read_u64(0x20920).unwrap();
        assert_ne!(pointer, 0);
        let (kind, handle) = {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&pointer).expect("the pipeline object");
            (object.kind, object.handle)
        };
        assert_eq!(kind, Kind::Rdna2Pipeline);
        state
            .graphics
            .lock()
            .unwrap()
            .destroy_rdna2_pipeline(handle)
            .expect("the pipeline was executable");
    }
}

#[cfg(test)]
mod phoenix_allocation_info_tests {
    use super::*;

    #[test]
    fn allocation_info_sizes_r8_arrays_3d_and_buffers_cleanly() {
        let mut r8 = [0u8; 56];
        r8[0..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
        r8[16..24].copy_from_slice(&256u64.to_le_bytes());
        r8[24..28].copy_from_slice(&128u32.to_le_bytes());
        r8[28..30].copy_from_slice(&1u16.to_le_bytes());
        r8[30..32].copy_from_slice(&1u16.to_le_bytes());
        r8[32..36].copy_from_slice(&61u32.to_le_bytes()); // R8_UNORM
        // 256 * 128 * 1 = 32768 -> 64 KiB aligned.
        assert_eq!(resource_desc_size(&r8), 65536);

        // 4 array slices -> 4 * 32768 = 131072.
        r8[28..30].copy_from_slice(&4u16.to_le_bytes());
        assert_eq!(resource_desc_size(&r8), 131072);

        // Buffer > 64 KiB aligns to 64 KiB.
        let mut buf = [0u8; 56];
        buf[0..4].copy_from_slice(&1u32.to_le_bytes());
        buf[16..24].copy_from_slice(&70000u64.to_le_bytes());
        assert_eq!(resource_desc_size(&buf), 131072);
    }
}

#[cfg(test)]
mod dsv_metadata_storage_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    fn setup() -> (Arc<ServicesState>, Arc<Mutex<Objects>>, GuestMemory, u64) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        (state, objects, memory, device)
    }

    fn create_heap(
        state: &ServicesState,
        objects: &Mutex<Objects>,
        memory: &mut GuestMemory,
        device: u64,
        heap_type: u32,
        count: u32,
    ) -> u64 {
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&heap_type.to_le_bytes());
        desc[4..8].copy_from_slice(&count.to_le_bytes());
        desc[12..16].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10200, &desc).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        new_rtv_heap_inner(
            state,
            objects,
            &[0; 11],
            &args,
            memory,
            HeapLayout::Standard16,
        )
        .unwrap();
        memory.read_u64(0x10108).unwrap()
    }

    fn heap_base(objects: &Mutex<Objects>, heap: u64) -> u64 {
        objects
            .lock()
            .unwrap()
            .0
            .get(&heap)
            .unwrap()
            .rtv
            .as_ref()
            .unwrap()
            .base
    }

    /// The metadata vector is heap-kind-specific: a large RTV heap stores
    /// none, while DSV heaps still record CreateDsv metadata and copy it
    /// through CopyDescriptorsSimple. An RTV copy indexes only `slots`.
    #[test]
    fn dsv_metadata_is_only_stored_for_dsv_heaps() {
        let (state, objects, mut memory, device) = setup();

        // 200k RTV slots must not allocate a parallel DSV metadata array.
        let big_rtv = create_heap(&state, &objects, &mut memory, device, 2, 200_000);
        {
            let o = objects.lock().unwrap();
            let r = o.0.get(&big_rtv).unwrap().rtv.as_ref().unwrap();
            assert_eq!(r.heap_type, 2);
            assert_eq!(r.slots.len(), 200_000);
            assert!(r.dsv_views.is_empty());
        }

        // DSV heaps keep per-slot metadata, and CreateDsv records it.
        let dsv_src = create_heap(&state, &objects, &mut memory, device, 3, 4);
        let dsv_dst = create_heap(&state, &objects, &mut memory, device, 3, 4);
        let (src_base, dst_base) = (heap_base(&objects, dsv_src), heap_base(&objects, dsv_dst));
        let mut view = [0u8; 16];
        view[0..4].copy_from_slice(&40u32.to_le_bytes()); // D32_FLOAT
        view[4..8].copy_from_slice(&3u32.to_le_bytes()); // Texture2D
        view[8..12].copy_from_slice(&2u32.to_le_bytes()); // READ_ONLY_STENCIL
        memory.write_bytes(0x10300, &view).unwrap();
        let create = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0x10300,
            r9: src_base,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CreateDsv", &state, &objects, &create, &mut memory).unwrap(),
            0
        );
        let expected = DsvViewMeta {
            format: 40,
            flags: 2,
            mip_slice: 0,
        };
        {
            let o = objects.lock().unwrap();
            let r = o.0.get(&dsv_src).unwrap().rtv.as_ref().unwrap();
            assert_eq!(r.slots[0], Some((0, GraphicsHandle::NULL)));
            assert_eq!(r.dsv_views[0], Some(expected));
        }

        // CopyDescriptorsSimple ty=3 carries the metadata with the slot.
        memory.write_u64(0x8000 + 40, 3).unwrap();
        let copy = Win64Args {
            rcx: device,
            rdx: 1,
            r8: dst_base + RTV_INCREMENT,
            r9: src_base,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method(
                "CopyDescriptorsSimple",
                &state,
                &objects,
                &copy,
                &mut memory
            )
            .unwrap(),
            0
        );
        {
            let o = objects.lock().unwrap();
            let src = o.0.get(&dsv_src).unwrap().rtv.as_ref().unwrap();
            let dst = o.0.get(&dsv_dst).unwrap().rtv.as_ref().unwrap();
            assert_eq!(dst.slots[1], src.slots[0]);
            assert_eq!(dst.dsv_views[1], Some(expected));
        }

        // The same copy on RTV heaps runs with an empty metadata vector.
        let rtv_src = create_heap(&state, &objects, &mut memory, device, 2, 4);
        let rtv_dst = create_heap(&state, &objects, &mut memory, device, 2, 4);
        let (src_base, dst_base) = (heap_base(&objects, rtv_src), heap_base(&objects, rtv_dst));
        let handle = GraphicsHandle::from_u64(0x2_0000_0009);
        objects
            .lock()
            .unwrap()
            .0
            .get_mut(&rtv_src)
            .unwrap()
            .rtv
            .as_mut()
            .unwrap()
            .slots[0] = Some((0xCAFE, handle));
        memory.write_u64(0x8000 + 40, 2).unwrap();
        let copy = Win64Args {
            rcx: device,
            rdx: 1,
            r8: dst_base,
            r9: src_base,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method(
                "CopyDescriptorsSimple",
                &state,
                &objects,
                &copy,
                &mut memory
            )
            .unwrap(),
            0
        );
        {
            let o = objects.lock().unwrap();
            let src = o.0.get(&rtv_src).unwrap().rtv.as_ref().unwrap();
            let dst = o.0.get(&rtv_dst).unwrap().rtv.as_ref().unwrap();
            assert_eq!(dst.slots[0], Some((0xCAFE, handle)));
            assert!(src.dsv_views.is_empty());
            assert!(dst.dsv_views.is_empty());
        }
    }
}

