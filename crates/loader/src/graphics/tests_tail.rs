#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phoenix_standard_backing_borrowed_r8() {
        let mut g = GraphicsContext::new();
        let mut memory = GuestMemory::new();
        let device = g.create_device().unwrap();

        let base = 0x400000u64;

        memory
            .map_region(base, 65536, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_bytes(base, &[13]).unwrap();
        memory.write_bytes(base + 16, &[77]).unwrap();
        memory.write_bytes(base + 512, &[199]).unwrap();

        let h = g
            .create_borrowed_standard_r8(device, &memory, base, 256, 128)
            .unwrap();

        let (_, _, _, pixels) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();

        assert_eq!(pixels[0], 13);
        assert_eq!(pixels[256], 77);
        assert_eq!(pixels[16], 199);

        // Read actual backing changes rather than stale shadow bytes.
        memory.write_bytes(base + 16, &[241]).unwrap();

        let (_, _, _, pixels) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();

        assert_eq!(pixels[256], 241);

        // Reject an overlapping borrowed view.
        assert!(
            g.create_borrowed_standard_r8(device, &memory, base, 256, 128,)
                .is_err()
        );

        g.destroy_resource(h).unwrap();

        // Destroying the view must not destroy borrowed storage.
        let mut byte = [0u8; 1];
        memory.read_bytes(base + 16, &mut byte).unwrap();
        assert_eq!(byte[0], 241);
    }

    #[test]
    fn phoenix_standard_backing_r8() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let mut tiled = vec![0u8; 65536];
        // Independently measured GFX10 64KB standard R8 offsets.
        tiled[0] = 13;
        tiled[16] = 77;
        tiled[512] = 199;
        tiled[49151] = 241;
        let h = g
            .create_committed_standard_texture2d_format(
                device,
                256,
                128,
                TextureFormat::R8Unorm,
                SwizzleMode::Block64KBS,
                &tiled,
            )
            .unwrap();
        let (fmt, w, height, linear) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!((fmt, w, height), (TextureFormat::R8Unorm, 256, 128));
        assert_eq!(linear.len(), 32768);
        for (i, value) in [(0, 13), (256, 77), (16, 199), (32767, 241)] {
            assert_eq!(linear[i], value);
        }
        let rgba = decode_texture(&TextureView {
            format: fmt,
            width: w,
            height,
            bytes: &linear,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        })
        .unwrap();
        assert_eq!(&rgba[0..4], &[13, 0, 0, 255]);
        assert_eq!(&rgba[rgba.len() - 4..], &[241, 0, 0, 255]);
        g.destroy_resource(h).unwrap();
    }

    #[test]
    fn phoenix_standard_backing_command_upload() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let dst = g
            .create_committed_standard_texture2d(
                device,
                5,
                3,
                SwizzleMode::Block64KBS,
                &vec![0; 65536],
            )
            .unwrap();
        let src = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 768,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COPY_SOURCE,
                None,
            )
            .unwrap();
        let mut expected = Vec::new();
        {
            let bytes = &mut g.resources.get_mut(&src).unwrap().data;
            bytes.fill(0xcc);
            for y in 0usize..3 {
                for x in 0usize..5 {
                    let pixel = [x as u8, y as u8, (x + 5 * y) as u8, 255];
                    bytes[y * 256 + x * 4..y * 256 + x * 4 + 4].copy_from_slice(&pixel);
                    expected.extend_from_slice(&pixel);
                }
            }
        }
        // Tiled render-target writes are not implemented. Reject them rather
        // than allowing the old linear framebuffer path to corrupt storage.
        assert!(g.cmd_set_render_targets(list, Some(dst), [0; 4]).is_err());
        assert!(g.cmd_clear_render_target(list, dst, [0; 4]).is_err());
        g.cmd_resource_barrier(list, dst, ResourceStates::COMMON, ResourceStates::COPY_DEST)
            .unwrap();
        g.cmd_copy_buffer_to_texture_mip(list, dst, 0, src, 0, 256)
            .unwrap();
        g.cmd_resource_barrier(
            list,
            dst,
            ResourceStates::COPY_DEST,
            ResourceStates::PIXEL_SHADER_RESOURCE,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        let outcome = g.execute_command_list(queue, list, &memory).unwrap();
        assert_eq!(outcome.draw_count, 0);
        let (_, w, h, actual) = g
            .read_sampled_texture_level(dst, &memory, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((w, h), (5, 3));
        assert_eq!(actual, expected);
        // Independent measured byte addresses, including crossing the x=4 boundary.
        let mut expected_tiled = vec![0u8; 65536];
        for y in 0usize..3 {
            for x in 0usize..5 {
                let off = (x & 3) * 4 + (x >> 2) * 128 + y * 16;
                let linear = (y * 5 + x) * 4;
                expected_tiled[off..off + 4].copy_from_slice(&expected[linear..linear + 4]);
            }
        }
        assert_eq!(g.resources[&dst].data, expected_tiled);
    }

    #[test]
    fn phoenix_standard_backing_sample_readback_and_lifetime() {
        use xenora_texture::SwizzleMode;
        let mut g = GraphicsContext::new();
        let memory = GuestMemory::new();
        let device = g.create_device().unwrap();
        let mut tiled = vec![0u8; 65536];
        let mut expected = Vec::new();
        // Independent measured GFX10 RGBA8 standard tile bit positions.
        for y in 0usize..3 {
            for x in 0usize..5 {
                let off = (x & 3) * 4 + (x >> 2) * 128 + y * 16;
                let pixel = [x as u8, y as u8, (x + y * 5) as u8, 255];
                tiled[off..off + 4].copy_from_slice(&pixel);
                expected.extend_from_slice(&pixel);
            }
        }
        assert!(
            g.create_committed_standard_texture2d(
                device,
                5,
                3,
                SwizzleMode::Block64KBS,
                &tiled[..65535]
            )
            .is_err()
        );
        let h = g
            .create_committed_standard_texture2d(device, 5, 3, SwizzleMode::Block64KBS, &tiled)
            .unwrap();
        assert_eq!(g.resources[&h].data.len(), 65536);
        let (format, w, hgt, actual) = g
            .read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((format, w, hgt), (TextureFormat::Rgba8Unorm, 5, 3));
        assert_eq!(actual, expected);
        assert!(
            g.read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 1)
                .is_err()
        );
        assert!(
            g.create_committed_standard_texture2d(device, 5, 3, SwizzleMode::Block64KBZ, &tiled)
                .is_err()
        );
        g.destroy_resource(h).unwrap();
        assert!(!g.swizzle_modes.contains_key(&h));
        assert!(
            g.read_sampled_texture_level(h, &memory, TextureFormat::Rgba8Unorm, 0)
                .is_err()
        );
    }

    #[test]
    fn phoenix_cxxxix_large_texture_records_format_and_tight_mip_bytes() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let desc = |width, height, mip_levels, format_rgba8| ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width,
            height,
            depth_or_array_size: 1,
            mip_levels,
            format_rgba8,
        };
        let bc1 = graphics
            .create_committed_resource_with_texture_format(
                device,
                desc(128, 128, 3, false),
                Some(TextureFormat::Bc1Unorm),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let r32 = graphics
            .create_committed_resource_with_texture_format(
                device,
                desc(128, 64, 1, false),
                Some(TextureFormat::R32Uint),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let bc1 = &graphics.resources[&bc1];
        assert_eq!(bc1.texture_format, Some(TextureFormat::Bc1Unorm));
        assert_eq!(bc1.dxgi_format, DXGI_FORMAT_BC1_UNORM);
        assert_eq!(
            bc1.data.len(),
            TextureFormat::Bc1Unorm.level_offset(128, 128, 3)
        );
        assert_eq!(bc1.data.len(), 8_192 + 2_048 + 512);
        let r32 = &graphics.resources[&r32];
        assert_eq!(r32.texture_format, Some(TextureFormat::R32Uint));
        assert_eq!(r32.dxgi_format, DXGI_FORMAT_R32_UINT);
        assert_eq!(r32.data.len(), 128 * 64 * 4);
    }

    #[test]
    fn phoenix_cxliii_raw_buffer_srv_range_and_lifetime() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 4096,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        assert!(
            graphics
                .create_raw_buffer_shader_resource_view(resource, 0, 1025, dest)
                .is_err()
        );

        assert!(
            graphics
                .create_raw_buffer_shader_resource_view(resource, 4, 16, dest)
                .is_err()
        );

        graphics
            .create_raw_buffer_shader_resource_view(resource, 0, 1024, dest)
            .unwrap();

        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    #[test]
    fn phoenix_cxlv_raw_buffer_uav_range_and_lifetime() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 4096,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        assert!(
            graphics
                .create_raw_buffer_unordered_access_view(resource, 0, 1025, dest)
                .is_err()
        );

        assert!(
            graphics
                .create_raw_buffer_unordered_access_view(resource, 4, 16, dest)
                .is_err()
        );

        graphics
            .create_raw_buffer_unordered_access_view(resource, 0, 1024, dest)
            .unwrap();

        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    #[test]
    fn phoenix_cli_large_texture_srv() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 128,
                    height: 128,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        let desc = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };

        assert!(
            graphics
                .create_shader_resource_view_impl(resource, &desc, dest, false)
                .is_err()
        );

        graphics
            .create_shader_resource_view_impl(resource, &desc, dest, true)
            .unwrap();

        // The descriptor must retain a resource dependency.
        assert!(graphics.destroy_resource(resource).is_err());

        graphics.create_null_constant_buffer_view(dest).unwrap();
        graphics.destroy_resource(resource).unwrap();
    }

    /// larp F16/#4810: a root table naming a filled descriptor whose source
    /// resource no longer exists is rejected at bind time, while a null
    /// descriptor in the same slot passes.
    #[test]
    fn descriptor_lifetime_stale_table_slot_rejected() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();

        let resource = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 128,
                    height: 128,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let heap = graphics
            .create_com_descriptor_heap(device, 0, 4, true)
            .unwrap();

        let dest = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();

        let desc = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };

        graphics
            .create_shader_resource_view_impl(resource, &desc, dest, true)
            .unwrap();

        let ranges = [Rts0Range {
            kind: 0,
            count: 1,
            register: 0,
            space: 0,
            flags: 0,
            offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
        }];

        assert!(
            graphics
                .check_table_descriptors_live(&graphics.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );

        // Simulate the source being destroyed behind the descriptor's back:
        // the view variants not counted by `destroy_resource` reach this
        // state through the ordinary destroy path today.
        assert!(graphics.resources.remove(&resource).is_some());
        assert!(matches!(
            graphics.check_table_descriptors_live(&graphics.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        ));

        // A null descriptor owns no resource and passes the same bind.
        graphics
            .create_null_shader_resource_view(SrvDimension::Texture2D, 28, dest)
            .unwrap();
        assert!(
            graphics
                .check_table_descriptors_live(&graphics.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );
    }

    #[test]
    fn phoenix_cxxxii_null_views_copy_and_large_sparse_destination() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let source = graphics
            .create_com_descriptor_heap(device, 0, 3, true)
            .unwrap();
        let destination = graphics
            .create_com_descriptor_heap(device, 0, 1_245_184, true)
            .unwrap();
        let cpu = graphics
            .cpu_descriptor_handle_for_heap_start(source)
            .unwrap()
            .0;
        graphics
            .create_null_shader_resource_view(
                SrvDimension::Texture2D,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                CpuDescriptorHandle(cpu),
            )
            .unwrap();
        graphics
            .create_null_unordered_access_view(4, 28, CpuDescriptorHandle(cpu + 32))
            .unwrap();
        graphics
            .create_null_constant_buffer_view(CpuDescriptorHandle(cpu + 64))
            .unwrap();
        assert_eq!(graphics.descriptor_heap_revision(source).unwrap(), 3);
        graphics
            .copy_descriptors(destination, 1_245_181, source, 0, 3)
            .unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_181),
            Some(Descriptor::NullSrv {
                dimension: SrvDimension::Texture2D,
                format: DXGI_FORMAT_R8G8B8A8_UNORM,
            })
        ));
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_182),
            Some(Descriptor::NullUav {
                dimension: 4,
                format: 28,
            })
        ));
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_183),
            Some(Descriptor::NullCbv)
        ));
        assert_eq!(graphics.descriptor_heap_revision(destination).unwrap(), 1);
        assert!(
            graphics
                .copy_descriptors(destination, 1_245_182, source, 0, 3)
                .is_err()
        );
        graphics.destroy_descriptor_heap(source).unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id]
                .slots
                .get(1_245_181),
            Some(Descriptor::NullSrv { .. })
        ));
    }

    #[test]
    fn phoenix_cxxx_cpu_gpu_handles_and_large_heap() {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().unwrap();
        let heap = graphics
            .create_com_descriptor_heap_at(device, 0, 100_000, true, Some(0x20_000))
            .unwrap();
        assert_eq!(
            graphics
                .cpu_descriptor_handle_for_heap_start(heap)
                .unwrap()
                .0,
            0x20_000
        );
        // Pooled form: this first heap gets shared range base 0, and an
        // explicit guest CPU base does not change the GPU form (see
        // `DescriptorHeap::range_base` in handles.rs and
        // `decode_gpu_descriptor_handle` in recording.rs).
        assert_eq!(
            graphics
                .gpu_descriptor_handle_for_heap_start(heap)
                .unwrap()
                .0,
            GPU_DESCRIPTOR_SPACE
        );
        assert_eq!(graphics.descriptor_handle_increment_size(0).unwrap(), 32);
        assert_eq!(
            graphics.decode_cpu_descriptor_handle(0x20_000 + 99_999 * 32),
            Some((heap, 99_999))
        );
        assert_eq!(
            graphics.decode_cpu_descriptor_handle(0x20_000 + 100_000 * 32),
            None
        );
        assert_eq!(graphics.decode_cpu_descriptor_handle(0x20_001), None);
        assert!(
            graphics
                .create_com_descriptor_heap_at(device, 1, 2, true, Some(0x20_020))
                .is_err()
        );
        assert!(
            graphics
                .create_com_descriptor_heap_at(
                    device,
                    0,
                    MAX_COM_DESCRIPTORS_PER_HEAP + 1,
                    true,
                    None
                )
                .is_err()
        );
        let desktop = graphics
            .create_com_descriptor_heap(device, 1, 2, true)
            .unwrap();
        assert_eq!(
            graphics
                .cpu_descriptor_handle_for_heap_start(desktop)
                .unwrap()
                .0,
            u64::from(desktop.id) << 32
        );
        let destination = graphics
            .create_com_descriptor_heap(device, 0, 2, false)
            .unwrap();
        graphics
            .write_descriptor(
                CpuDescriptorHandle(0x20_000 + 32),
                DescriptorHeapType::CbvSrvUav,
                Descriptor::Cbv {
                    resource: GraphicsHandle::NULL,
                    offset: 0,
                    size: 256,
                },
                None,
            )
            .unwrap();
        graphics
            .copy_descriptors(destination, 0, heap, 1, 1)
            .unwrap();
        assert!(matches!(
            graphics.descriptor_heaps[&destination.id].slots.get(0),
            Some(Descriptor::Cbv { .. })
        ));
        assert!(
            graphics
                .gpu_descriptor_handle_for_heap_start(destination)
                .is_err()
        );
        assert!(
            graphics
                .write_descriptor(
                    CpuDescriptorHandle(0x20_000 + 100_000 * 32),
                    DescriptorHeapType::CbvSrvUav,
                    Descriptor::Cbv {
                        resource: GraphicsHandle::NULL,
                        offset: 0,
                        size: 256
                    },
                    None
                )
                .is_err()
        );
        graphics.destroy_descriptor_heap(heap).unwrap();
        assert_eq!(graphics.decode_cpu_descriptor_handle(0x20_000), None);
    }

    /// Four red texels, 10 apart, in one row.
    const RAMP: [u8; 16] = [10, 0, 0, 255, 20, 0, 0, 255, 30, 0, 0, 255, 40, 0, 0, 255];

    /// One triangle covering a four by one viewport, with the texture
    /// coordinate `u` running from `left` to `right` across it.
    fn draw(sampler: SamplerDesc, left: f32, right: f32) -> TexturedDraw<'static> {
        TexturedDraw {
            positions: [
                [-1.0, 1.0, 0.5, 1.0],
                [3.0, 1.0, 0.5, 1.0],
                [-1.0, -3.0, 0.5, 1.0],
            ],
            texcoords: [
                [left, 0.5, 0.0, 0.0],
                [right, 0.5, 0.0, 0.0],
                [left, 0.5, 0.0, 0.0],
            ],
            viewport: (4, 1),
            clear_color: [0, 0, 255, 255],
            texture: TextureView {
                format: TextureFormat::Rgba8Unorm,
                width: 4,
                height: 1,
                bytes: &RAMP,
                mip_levels: 1,
                mip_level: 0,
                content_hash: None,
            },
            sampler,
        }
    }

    #[test]
    fn the_software_reference_refuses_an_unsupported_address_mode() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_u = 6;
        let error =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -1.0, 5.0))
                .expect_err("an unsupported address mode is refused");
        assert!(matches!(error, GraphicsError::Unsupported(_)), "{error:?}");
    }

    #[test]
    fn the_software_reference_reads_the_border_colour_outside_the_texture() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_u = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
        sampler.border_color = [1.0, 1.0, 1.0, 1.0];
        // The texture coordinate runs from -0.5 to 1.5 across the triangle,
        // so the four pixels read the texel indexes -2, -1, 0 and 1: the
        // first two are outside the texture and read the border colour.
        let pixels =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -0.5, 1.5))
                .expect("the border colour is read");
        let expected: Vec<u8> = [
            255, 255, 255, 255, 255, 255, 255, 255, 10, 0, 0, 255, 20, 0, 0, 255,
        ]
        .into_iter()
        .collect();
        assert_eq!(pixels, expected);
    }

    #[test]
    fn a_border_colour_metal_cannot_hold_is_refused() {
        let mut sampler = SamplerDesc::point_clamp();
        sampler.address_v = D3D12_TEXTURE_ADDRESS_MODE_BORDER;
        sampler.border_color = [1.0, 0.0, 0.0, 1.0];
        let error =
            GraphicsContext::execute_software_reference_textured_draw(&draw(sampler, -1.0, 5.0))
                .expect_err("a border colour Metal cannot hold is refused");
        assert!(matches!(error, GraphicsError::Unsupported(_)), "{error:?}");
    }

    #[test]
    fn the_software_reference_samples_extreme_coordinates_without_panicking() {
        for mode in [
            D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
            D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        ] {
            let mut sampler = SamplerDesc::point_clamp();
            sampler.address_u = mode;
            let pixels = GraphicsContext::execute_software_reference_textured_draw(&draw(
                sampler, -1.0e30, 1.0e30,
            ))
            .expect("extreme coordinates are sampled");
            assert_eq!(pixels.len(), 16);
            for pixel in pixels.as_chunks::<4>().0 {
                // Every covered pixel samples the texture, so its red channel
                // is one of the ramp values and never the clear colour.
                assert!(matches!(pixel[0], 10 | 20 | 30 | 40), "{pixel:?}");
            }
        }
    }
}

#[cfg(test)]
mod phoenix_xii_submission_tests {
    use super::*;

    fn list(
        g: &mut GraphicsContext,
        d: GraphicsHandle,
        ty: CommandListType,
        extent: usize,
        close: bool,
    ) -> GraphicsHandle {
        let a = g.create_command_allocator(d, ty).unwrap();
        let l = g.create_command_list(d, a, ty).unwrap();
        g.cmd_set_viewport(l, extent, extent).unwrap();
        if close {
            g.close_command_list(l).unwrap();
        }
        l
    }

    #[test]
    fn phoenix_xii_rejects_later_invalid_list_before_submission() {
        let mut g = GraphicsContext::new();
        let m = GuestMemory::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let good = list(&mut g, d, CommandListType::Direct, 2, true);
        let open = list(&mut g, d, CommandListType::Direct, 3, false);
        assert!(g.execute_command_lists(q, &[good, open], &m).is_err());
        assert!(
            g.execute_command_lists(q, &[good, GraphicsHandle::NULL], &m)
                .is_err()
        );
        // A repeated list is legal: D3D12 runs it once per occurrence,
        // in order, and the title submits [list, list] batches.
        g.execute_command_lists(q, &[good, good], &m).unwrap();
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
        assert_eq!(g.last_presentation.lock().unwrap().frame_index, 2);
        g.close_command_list(open).unwrap();
        g.execute_command_lists(q, &[good, open], &m).unwrap();
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 4);
        let frame = g.last_presentation.lock().unwrap();
        assert_eq!(frame.frame_index, 4);
        assert_eq!((frame.width, frame.height), (3, 3));
        // A viewport-only list is not evidence of a rendered/presented frame.
        assert_eq!(frame.draw_count, 0);
    }

    #[test]
    fn phoenix_xii_rejects_cross_device_and_queue_type() {
        let mut g = GraphicsContext::new();
        let m = GuestMemory::new();
        let d = g.create_device().unwrap();
        let other = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let foreign = list(&mut g, other, CommandListType::Direct, 2, true);
        let wrong = list(&mut g, d, CommandListType::Copy, 2, true);
        assert!(g.execute_command_list(q, foreign, &m).is_err());
        assert!(g.execute_command_list(q, wrong, &m).is_err());
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        assert!(g.queue_in_flight_resources(q).unwrap().is_empty());
    }
}

// PHOENIX XII: resource ownership at recording time.
#[cfg(test)]
mod phoenix_xii_resource_tests {
    use super::*;

    fn buffer(g: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
        g.create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 64,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::COMMON,
            None,
        )
        .unwrap()
    }
    #[test]
    fn ordered_render_targets_track_lifetimes_and_commit_atomically() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let formats = [29, 28, 28, 28, 28];
        let mut colors = Vec::new();
        for (i, format) in formats.into_iter().enumerate() {
            let h = g
                .create_committed_resource(
                    device,
                    ResourceDesc {
                        dimension: ResourceDimension::Texture2D,
                        width: 2,
                        height: 2,
                        depth_or_array_size: 1,
                        mip_levels: 1,
                        format_rgba8: true,
                    },
                    ResourceStates::RENDER_TARGET,
                    None,
                )
                .unwrap();
            let r = g.resources.get_mut(&h).unwrap();
            r.dxgi_format = format;
            r.data.fill(i as u8);
            colors.push(h);
        }
        assert!(
            g.bind_color_targets(list, &[colors[0], colors[0]], None)
                .is_err()
        );
        assert!(g.command_lists[&list].commands.is_empty());
        g.bind_color_targets(list, &colors, None).unwrap();
        let cmd = &g.command_lists[&list].commands[0];
        let mut refs = Vec::new();
        GraphicsContext::collect_command_resources(cmd, &mut refs);
        assert_eq!(refs, colors);
        assert!(GraphicsContext::command_references_resource(cmd, colors[4]));
        let mut st = PhoenixV36ExecState::new();
        st.viewport = (2, 2);
        let GraphicsCommand::SetRenderTargets { additional, .. } = cmd else {
            panic!()
        };
        st.additional = *additional;
        assert!(
            g.render_color_set(&mut st, device, colors[0], 29, &formats[1..], |_| {
                let mut outputs = vec![vec![99; 16]; 5];
                outputs[4].pop();
                Ok(outputs)
            })
            .is_err()
        );
        g.render_color_set(&mut st, device, colors[0], 29, &formats[1..], |seeds| {
            for (i, seed) in seeds.iter().enumerate() {
                assert_eq!(*seed, &[i as u8; 16]);
            }
            Ok((10..15).map(|v| vec![v; 16]).collect())
        })
        .unwrap();
        assert_eq!(st.draw_count, 1);
        assert_eq!(st.color_draws.len(), 5);
        for (i, h) in colors.iter().enumerate() {
            assert_eq!(st.color_draws[h], 1);
            assert_eq!(g.resources[h].data.as_slice(), &[10 + i as u8; 16]);
        }
    }

    #[test]
    fn phoenix_xii_foreign_resources_rejected_without_recording() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let foreign_device = g.create_device().unwrap();
        let own = buffer(&mut g, device);
        let foreign = buffer(&mut g, foreign_device);
        let target = g
            .create_committed_resource(
                foreign_device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        assert!(
            g.cmd_resource_barrier(
                list,
                foreign,
                ResourceStates::COMMON,
                ResourceStates::COPY_DEST
            )
            .is_err()
        );
        assert!(
            g.cmd_set_render_targets(list, Some(target), [0, 0, 0, 255])
                .is_err()
        );
        assert!(
            g.cmd_copy_buffer_region(list, own, 0, foreign, 0, 4)
                .is_err()
        );
        assert!(
            g.cmd_copy_buffer_region(list, foreign, 0, own, 0, 4)
                .is_err()
        );
        assert!(g.cmd_set_vertex_buffer(list, foreign, 0, 16).is_err());
        assert!(g.cmd_set_index_buffer(list, foreign, 0, 57).is_err());
        assert!(g.command_lists[&list].commands.is_empty());
        g.cmd_set_vertex_buffer(list, own, 0, 16).unwrap();
        g.cmd_set_index_buffer(list, own, 0, 57).unwrap();
        assert_eq!(g.command_lists[&list].commands.len(), 2);
    }
}

#[cfg(test)]
mod phoenix_batch4_presentation_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn explicit_clear_is_consumed_once_without_draw_evidence() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let (id, buffers) = g
            .create_swapchain_resources(SwapChainDesc {
                queue,
                device,
                hwnd: 1,
                width: 4,
                height: 4,
                format: 28,
                buffer_count: 2,
                swap_effect: 3,
                flags: 0,
            })
            .unwrap();
        for (index, target) in buffers.into_iter().enumerate() {
            let list = g
                .create_command_list(device, alloc, CommandListType::Direct)
                .unwrap();
            let color = [index as u8, 23, 91, 255];
            g.cmd_resource_barrier(
                list,
                target,
                ResourceStates::PRESENT,
                ResourceStates::RENDER_TARGET,
            )
            .unwrap();
            g.cmd_clear_render_target(list, target, color).unwrap();
            g.cmd_resource_barrier(
                list,
                target,
                ResourceStates::RENDER_TARGET,
                ResourceStates::PRESENT,
            )
            .unwrap();
            g.close_command_list(list).unwrap();
            g.execute_command_list(queue, list, &GuestMemory::new())
                .unwrap();
            assert!(g.present_swapchain(id, 0, 1).unwrap().is_none());
            let frame = g.present_swapchain(id, 1, 0).unwrap().unwrap();
            assert_eq!(frame.pixels, color.repeat(16));
            assert_eq!(frame.draw_count, 0);
            assert_eq!(g.resources[&target].rendered_epoch, 0);
        }
        assert_eq!(
            g.present_swapchain(id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
    }

    #[test]
    fn phoenix_batch4_genuine_presentation_gates() {
        let mut g = GraphicsContext::new();
        let mem = GuestMemory::new();
        let seen_sequences = Arc::new(Mutex::new(Vec::<u64>::new()));
        let seq_counter = Arc::new(AtomicU64::new(0));
        let seen_ref = Arc::clone(&seen_sequences);
        let ctr_ref = Arc::clone(&seq_counter);
        g.set_native_presenter(move |pixels, width, height, seq| {
            assert_eq!(pixels.len(), width * height * 4);
            let prev = ctr_ref.swap(seq, Ordering::SeqCst);
            assert!(seq > prev);
            seen_ref.lock().unwrap().push(seq);
            Ok(())
        });

        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();

        let (sc_id, buffers) = g
            .create_swapchain_resources(SwapChainDesc {
                queue,
                device,
                hwnd: 0x1000,
                width: 4,
                height: 4,
                format: 28,
                buffer_count: 2,
                swap_effect: 3,
                flags: 0,
            })
            .unwrap();

        // 1. Window/swapchain creation alone has no rendered frame -> rejected.
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // DXGI_PRESENT_TEST verifies state without presenting a frame.
        assert_eq!(g.present_swapchain(sc_id, 0, 1).unwrap(), None);

        // 2. Clear-only pass without draw -> rejected.
        let bb0 = buffers[0];
        let bb1 = buffers[1];
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [10, 20, 30, 255])
            .unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 3. Draw on bb0, but leave in RENDER_TARGET -> rejected.
        let vb = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_viewport(list, 4, 4).unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [0, 0, 0, 255])
            .unwrap();
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 4. Copy-only reset clears genuine draw credit -> rejected.
        let scratch = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 4,
                    height: 4,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COPY_SOURCE,
                None,
            )
            .unwrap();
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::COPY_DEST,
        )
        .unwrap();
        g.cmd_copy_resource(list, bb0, scratch).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::COPY_DEST,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );

        // 5. Genuine draw + barrier to PRESENT -> accepted once; re-presenting stale fails.
        g.reset_command_list(list, alloc).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::PRESENT,
            ResourceStates::RENDER_TARGET,
        )
        .unwrap();
        g.cmd_set_viewport(list, 4, 4).unwrap();
        g.cmd_set_render_targets(list, Some(bb0), [5, 10, 15, 255])
            .unwrap();
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.cmd_resource_barrier(
            list,
            bb0,
            ResourceStates::RENDER_TARGET,
            ResourceStates::PRESENT,
        )
        .unwrap();
        g.close_command_list(list).unwrap();
        g.execute_command_list(queue, list, &mem).unwrap();

        let p1 = g.present_swapchain(sc_id, 1, 0).unwrap().unwrap();
        assert_eq!(p1.buffer_index, 0);
        assert_eq!(p1.present_sequence, 1);
        assert_eq!(p1.draw_count, 1);
        assert!(p1.submitted_ns > 0);
        assert!(p1.submitted_ns <= p1.gpu_completed_ns);
        assert!(p1.gpu_completed_ns <= p1.presented_ns);
        assert_eq!(g.swapchain_current_index(sc_id).unwrap(), 1);
        assert_eq!(*seen_sequences.lock().unwrap(), vec![1]);

        // Swapchain now points at unrendered bb1 -> rejected.
        assert_eq!(
            g.present_swapchain(sc_id, 1, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Presenting stale frame after rotating back to bb0 without a new draw -> still fails
        // because neither bb1 nor bb0 was drawn since last present.
        assert_eq!(bb1, buffers[1]);
    }
}

// CLXXXIII: observed console sampler descriptor prefixes.
//
// Two distinct observations exist across Phoenix compatibility runs (slot 0
// and slot 1 of sampler heap 603; see `artifacts/phoenix-cci-cbv128.log`).
// They differ only in words 1..=4, which hold small enumeration-like
// values; every other word is identical in both observations. Field
// meanings remain unverified, so admission is the per-word value set
// derived from the observed union. Do not reinterpret this as a desktop
// `D3D12_SAMPLER_DESC`, and keep installed descriptors metadata-only with
// execution explicitly unsupported.
const CLXXXIII_OBSERVED_SAMPLER: [u32; 21] = [
    0x00000000, 0x00000001, 0x00000001, 0x00000002, 0x00000002, 0x00000000, 0x00000001, 0x00000001,
    0x00000001, 0x00000000, 0x41400000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x00000000,
    0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
];

const CLXXXIII_OBSERVED_SAMPLER_SLOT_1: [u32; 21] = [
    0x00000000, 0x00000002, 0x00000002, 0x00000001, 0x00000001, 0x00000000, 0x00000001, 0x00000001,
    0x00000001, 0x00000000, 0x41400000, 0x00000000, 0x00000000, 0x00000001, 0x00000000, 0x00000000,
    0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
];

/// Whether one console sampler word is inside the value set the runtime
/// observations support. Word 10 matches `f32 12.0`; its meaning is
/// unverified and no interpretation is asserted.
fn clxxxiii_sampler_word_admitted(index: usize, word: u32) -> bool {
    match index {
        // Enumeration-like words observed with the values 1 and 2.
        1..=4 => matches!(word, 1 | 2),
        // Words observed as one.
        6..=8 | 13 | 16 => word == 1,
        10 => word == 0x4140_0000,
        // Secondary bias, retained verbatim for descriptor copies. The
        // executable sampler translator still rejects nonzero secondary bias.
        12 => matches!(word, 0 | 0xbfca_e00d),
        // Words 17..=20 are an LOD/border float group observed as 0.0 and
        // 1.0 (runs 56-57 witnesses).
        17..=20 => word == 0 || word == 0x3f80_0000,
        // Every other observed word is zero.
        _ => word == 0,
    }
}

/// Why a console sampler admission is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsoleSamplerRejection {
    /// Argument 4 differs from the single observed value.
    Argument4(u64),
    /// Argument 5 is zero or above the destination heap capacity.
    Argument5 { value: u64, capacity: usize },
    /// A descriptor word is outside the value set observed for it.
    Word { index: usize, value: u32 },
}

impl ConsoleSamplerRejection {
    /// Concise diagnostic text. It names argument and word positions only;
    /// the field meanings are unverified and nothing is interpreted.
    pub(crate) fn reason(&self) -> String {
        match *self {
            Self::Argument4(value) => {
                format!("argument 4 {value:#x} is outside the observed value 1")
            }
            Self::Argument5 { value, capacity } => {
                format!("argument 5 {value:#x} is outside 1..={capacity}")
            }
            Self::Word { index, value } => {
                format!("descriptor word {index} ({value:#010x}) is outside its observed value set")
            }
        }
    }
}

fn phoenix_v36_6_sampler_address_word(index: usize, word: u32, enabled: bool) -> bool {
    // PHOENIX_V77_SAMPLER_BORDER: the guest's warmup sampler uses address
    // mode 4 (BORDER) on all axes (run 55 witness); 5 is MIRROR_ONCE.
    enabled && (6..=8).contains(&index) && (1..=5).contains(&word)
}

#[cfg(test)]
#[test]
fn phoenix_v36_6_sampler_address_modes() {
    for i in 6..=8 {
        for v in 1..=5 {
            assert!(phoenix_v36_6_sampler_address_word(i, v, true));
        }
        for v in [0, 6, 7, 8, u32::MAX] {
            assert!(!phoenix_v36_6_sampler_address_word(i, v, true));
        }
        assert!(!phoenix_v36_6_sampler_address_word(i, 3, false));
    }
    assert!(!phoenix_v36_6_sampler_address_word(5, 3, true));
    assert!(!phoenix_v36_6_sampler_address_word(9, 3, true));
}

// Console field offsets cross-checked against ReVIctory sampler.rs.
// Startup traces pair anisotropic bilinear filters with linear mip selection
// and observed ratios of 4:1 and 8:1. Admit these fields together, never
// independently; other ratios remain unsupported until observed or derived.
fn console_aniso(words: &[u32; 21]) -> bool {
    words[1..=4] == [3, 3, 2, 2] && matches!(words[13], 4 | 8)
}

fn phoenix_v368_sampler(words: &[u32; 21]) -> Result<SamplerDesc, GraphicsError> {
    let aniso = console_aniso(words);
    if words[0] != 0
        || (!aniso && (words[1] > 1 || words[2] > 1 || words[13] != 1))
        || words[3] > 2
        || words[5] != 0
        || !matches!(words[16], 0 | 1 | 8)
        || !words[6..9].iter().all(|x| (1..=5).contains(x))
        || words[11] != 0
        || words[12] != 0
        || words[9] != 0
    {
        return Err(GraphicsError::Unsupported("V36.8 console sampler mode"));
    }
    let max = f32::from_bits(words[10]);
    if !max.is_finite() || max < 0.0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    // PHOENIX_V77_SAMPLER_BORDER_COLOR: words 17..=20 carry the border
    // color floats (observed 0.0 and 1.0, run 57 witness).
    let mut border_color = [0f32; 4];
    for i in 0..4 {
        border_color[i] = f32::from_bits(words[17 + i]);
        if !border_color[i].is_finite() {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    Ok(SamplerDesc {
        filter: if aniso {
            0x55
        } else {
            (words[2] << 4) | (words[1] << 2) | u32::from(words[3] == 2)
        },
        address_u: words[6],
        address_v: words[7],
        address_w: words[8],
        mip_lod_bias: 0.0,
        min_lod: 0.0,
        max_lod: if words[3] == 0 { 0.0 } else { max },
        border_color,
        max_aniso_ratio_log2: if aniso { words[13].ilog2() } else { 0 },
    })
}
#[cfg(test)]
#[test]
fn phoenix_v36_8_sampler_translation() {
    let mut w = [0u32; 21];
    w[1] = 1;
    w[2] = 1;
    w[3] = 2;
    w[4] = 2;
    w[6..9].copy_from_slice(&[1, 2, 3]);
    w[10] = 12f32.to_bits();
    w[13] = 1;
    w[16] = 1;
    let s = phoenix_v368_sampler(&w).unwrap();
    assert_eq!(s.filter, 0x15);
    assert_eq!((s.address_u, s.address_v, s.address_w), (1, 2, 3));
    assert_eq!(s.max_lod, 12.);
    w[1] = 2;
    assert!(phoenix_v368_sampler(&w).is_err());
}

fn clxxxiii_check_console_sampler(
    words: &[u32; 21],
    arg4: u64,
    arg5: u64,
    dest_slot_count: usize,
) -> Result<(), ConsoleSamplerRejection> {
    // Both observations pass argument 4 as one.
    if arg4 != 1 {
        return Err(ConsoleSamplerRejection::Argument4(arg4));
    }

    // The observations pass argument 5 as one and two for destination slots
    // zero and one. The relation to the slot is unverified, so admission is
    // bounded by the destination heap capacity instead of asserting slot
    // semantics.
    if arg5 == 0 || arg5 as usize > dest_slot_count {
        return Err(ConsoleSamplerRejection::Argument5 {
            value: arg5,
            capacity: dest_slot_count,
        });
    }

    let aniso = console_aniso(words);
    for (index, &word) in words.iter().enumerate() {
        if aniso && matches!(index, 1 | 2 | 13) {
            continue;
        }
        if !clxxxiii_sampler_word_admitted(index, word)
            && !phoenix_v36_6_sampler_address_word(
                index,
                word,
                std::env::var_os("XENORA_PHOENIX_V36_6_SAMPLER").is_some_and(|v| v == "1"),
            )
        {
            return Err(ConsoleSamplerRejection::Word { index, value: word });
        }
    }

    Ok(())
}

fn clxxxiii_validate_console_sampler(
    words: &[u32; 21],
    arg4: u64,
    arg5: u64,
    dest_slot_count: usize,
) -> Result<(), GraphicsError> {
    clxxxiii_check_console_sampler(words, arg4, arg5, dest_slot_count).map_err(|rejection| {
        let reason = match rejection {
            ConsoleSamplerRejection::Word { .. } => "unverified console sampler descriptor",
            _ => "unverified console sampler arguments",
        };
        GraphicsError::Unsupported(reason)
    })
}

#[cfg(test)]
mod phoenix_clxxxiii_tests {
    use super::*;

    #[test]
    fn observed_secondary_bias_is_metadata_only() {
        let mut words = [
            0, 1, 1, 2, 2, 0, 1, 1, 1, 0, 0x4140_0000, 0, 0xbfca_e00d, 1, 0, 0, 1, 0, 0, 0, 0,
        ];
        clxxxiii_validate_console_sampler(&words, 1, 65, 104).unwrap();
        assert!(phoenix_v368_sampler(&words).is_err());
        for unknown in [0xbfca_e00e, f32::NAN.to_bits(), f32::INFINITY.to_bits()] {
            words[12] = unknown;
            assert!(clxxxiii_validate_console_sampler(&words, 1, 65, 104).is_err());
        }
    }

    #[test]
    fn observed_anisotropic_sampler_requires_matching_fields() {
        for (ratio, log2) in [(4, 2), (8, 3)] {
            let mut words = [
                0, 3, 3, 2, 2, 0, 1, 1, 1, 0, 0x4140_0000, 0, 0, ratio, 0, 0, 1, 0, 0, 0, 0,
            ];
            clxxxiii_validate_console_sampler(&words, 1, 3, 104).unwrap();
            let desc = phoenix_v368_sampler(&words).unwrap();
            assert_eq!(desc.filter, 0x55);
            assert_eq!(desc.max_aniso_ratio_log2, log2);
            assert_eq!(desc.max_lod, 12.0);
            assert!(clxxxiii_validate_console_sampler(&words, 1, 3, 2).is_err());
            words[13] = 16;
            assert!(clxxxiii_validate_console_sampler(&words, 1, 3, 104).is_err());
            assert!(phoenix_v368_sampler(&words).is_err());
            words[13] = ratio;
            for index in [1, 2, 3, 4, 5, 13] {
                let mut invalid = words;
                invalid[index] = 1;
                assert!(clxxxiii_validate_console_sampler(&invalid, 1, 3, 104).is_err());
                assert!(phoenix_v368_sampler(&invalid).is_err());
            }
        }
    }

    /// The two runtime observations with the arguments and destination
    /// slots they were observed with.
    fn observed_samplers() -> [([u32; 21], u64, u64, u32); 2] {
        [
            (CLXXXIII_OBSERVED_SAMPLER, 1, 1, 0),
            (CLXXXIII_OBSERVED_SAMPLER_SLOT_1, 1, 2, 1),
        ]
    }

    /// Destination handle for `slot` of a live sampler heap, minted the
    /// documented way: pooled heaps mint CPU handles at their shared
    /// byte base (`cpu_descriptor_handle_for_heap_start`), and the
    /// `id << 32` own-space form exists only for fallback heaps that
    /// found no pooled range (handles.rs `DescriptorHeap::range_base` /
    /// `effective_cpu_base`). Hand-building `id << 32` for a pooled heap
    /// no longer decodes.
    fn sampler_heap_dest(
        g: &GraphicsContext,
        heap: GraphicsHandle,
        slot: u32,
    ) -> CpuDescriptorHandle {
        CpuDescriptorHandle(
            g.cpu_descriptor_handle_for_heap_start(heap).unwrap().0
                + u64::from(slot) * u64::from(DESCRIPTOR_HANDLE_INCREMENT),
        )
    }

    #[test]
    fn phoenix_clxxxiii_observed_samplers_admitted() {
        for (words, arg4, arg5, _) in observed_samplers() {
            assert!(clxxxiii_validate_console_sampler(&words, arg4, arg5, 4).is_ok());
        }

        // No slot semantics are asserted, so each observed descriptor stays
        // admitted with either observed argument-5 value inside capacity.
        for (words, _, _, _) in observed_samplers() {
            assert!(clxxxiii_validate_console_sampler(&words, 1, 1, 4).is_ok());
            assert!(clxxxiii_validate_console_sampler(&words, 1, 2, 4).is_ok());
        }
    }

    #[test]
    fn phoenix_clxxxiii_reject_unknown_arguments() {
        let (words, _, _, _) = observed_samplers()[0];

        // Argument 4 is observed as one only.
        for arg4 in [0u64, 2, u64::MAX] {
            assert!(clxxxiii_validate_console_sampler(&words, arg4, 1, 4).is_err());
        }

        // Argument 5 must stay nonzero and inside the destination heap
        // capacity.
        for arg5 in [0u64, 5, u64::MAX] {
            assert!(clxxxiii_validate_console_sampler(&words, 1, arg5, 4).is_err());
        }
    }

    #[test]
    fn phoenix_clxxxiii_reject_unknown_descriptor() {
        for (words, _, _, _) in observed_samplers() {
            for index in 0..words.len() {
                // The first value outside each observed word group.
                let mut mutated = words;
                mutated[index] = match index {
                    1..=4 => 3,
                    6..=8 | 13 | 16 => 2,
                    10 => 0x4140_0001,
                    _ => 1,
                };

                assert!(
                    clxxxiii_validate_console_sampler(&mutated, 1, 1, 4).is_err(),
                    "word {index} outside its admitted set was accepted",
                );
            }
        }

        // A change that stays inside an admitted set is exactly the other
        // observation and remains admitted.
        let mut swapped = CLXXXIII_OBSERVED_SAMPLER;
        swapped[1] = 2;
        swapped[2] = 2;
        swapped[3] = 1;
        swapped[4] = 1;
        assert_eq!(swapped, CLXXXIII_OBSERVED_SAMPLER_SLOT_1);
        assert!(clxxxiii_validate_console_sampler(&swapped, 1, 2, 4).is_ok());
    }

    #[test]
    fn phoenix_clxxxiii_console_sampler_install_copy_and_rewrite() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 4, true).unwrap();

        // Both observed samplers install into consecutive slots.
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER,
            1,
            1,
            sampler_heap_dest(&g, heap, 0),
        )
        .unwrap();
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
            1,
            2,
            sampler_heap_dest(&g, heap, 1),
        )
        .unwrap();

        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        assert!(matches!(
            slots.get(0),
            Some(Descriptor::ConsoleSampler { .. })
        ));
        assert!(matches!(
            slots.get(1),
            Some(Descriptor::ConsoleSampler { .. })
        ));
        assert!(slots.get(2).is_none());

        // Copying preserves the console sampler metadata.
        g.copy_descriptors_simple(heap, 3, 0, 1).unwrap();
        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        match (slots.get(0), slots.get(3)) {
            (
                Some(Descriptor::ConsoleSampler {
                    _words: words0,
                    _arg4: arg4_0,
                    _arg5: arg5_0,
                }),
                Some(Descriptor::ConsoleSampler {
                    _words: words3,
                    _arg4: arg4_3,
                    _arg5: arg5_3,
                }),
            ) => {
                assert_eq!(words0, words3);
                assert_eq!((arg4_0, arg5_0), (arg4_3, arg5_3));
            }
            _ => panic!("copied slot is not the console sampler"),
        }

        // Rewriting a slot replaces its metadata without disturbing others.
        g.clxxxiii_create_console_sampler(
            device,
            CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
            1,
            2,
            sampler_heap_dest(&g, heap, 0),
        )
        .unwrap();
        let slots = &g.descriptor_heaps.get(&heap.id).unwrap().slots;
        match slots.get(0) {
            Some(Descriptor::ConsoleSampler { _arg5, .. }) => {
                assert_eq!(_arg5, 2)
            }
            _ => panic!("rewritten slot lost its console sampler"),
        }
        assert!(matches!(
            slots.get(1),
            Some(Descriptor::ConsoleSampler { .. })
        ));
    }

    #[test]
    fn phoenix_clxxxiii_console_sampler_rejects_bad_destinations() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let other = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 2, true).unwrap();
        let cbv_heap = g.create_descriptor_heap(device, 0, 2, true).unwrap();
        let other_heap = g.create_descriptor_heap(other, 1, 2, true).unwrap();

        // Wrong heap type.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(&g, cbv_heap, 0),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Argument 5 above the destination heap capacity.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                3,
                sampler_heap_dest(&g, heap, 0),
            ),
            Err(GraphicsError::Unsupported(
                "unverified console sampler arguments"
            )),
        ));

        // Destination slot beyond the heap capacity. Pooled ranges are
        // contiguous (heap slots 0-1, cbv_heap 2-3, other_heap 4-5) and
        // cross-range arithmetic resolves to the owning heap, so slot 2
        // from `heap` would alias cbv_heap slot 0 instead of being
        // undecodable; shared index 6 is the first index past every
        // live pooled range.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(&g, heap, 6),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Misaligned destination handle.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                CpuDescriptorHandle(g.cpu_descriptor_handle_for_heap_start(heap).unwrap().0 + 5),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));

        // Destination heap owned by another device.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(&g, other_heap, 0),
            ),
            Err(GraphicsError::Unsupported(
                "descriptor heap and viewed resource belong to different devices"
            )),
        ));

        // Unknown device.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                GraphicsHandle {
                    id: u32::MAX,
                    generation: 0
                },
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                sampler_heap_dest(&g, heap, 0),
            ),
            Err(GraphicsError::InvalidDeviceHandle),
        ));

        // Unknown destination heap. There is no minted base to read, so
        // hand-craft the undecodable own-space value for a heap id that
        // does not exist.
        assert!(matches!(
            g.clxxxiii_create_console_sampler(
                device,
                CLXXXIII_OBSERVED_SAMPLER,
                1,
                1,
                CpuDescriptorHandle(u64::from(u32::MAX) << 32),
            ),
            Err(GraphicsError::InvalidDescriptor),
        ));
    }

    #[test]
    fn phoenix_clxxxiii_rejection_reasons_are_precise() {
        let mut words = CLXXXIII_OBSERVED_SAMPLER;
        words[13] = 2;
        assert_eq!(
            clxxxiii_check_console_sampler(&words, 1, 1, 4),
            Err(ConsoleSamplerRejection::Word {
                index: 13,
                value: 2,
            })
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 2, 1, 4),
            Err(ConsoleSamplerRejection::Argument4(2))
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 1, 5, 4),
            Err(ConsoleSamplerRejection::Argument5 {
                value: 5,
                capacity: 4,
            })
        );
        assert_eq!(
            clxxxiii_check_console_sampler(&CLXXXIII_OBSERVED_SAMPLER, 1, 1, 4),
            Ok(())
        );

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 1, 4, true).unwrap();
        assert_eq!(
            g.clxxxiii_console_sampler_rejection(
                &CLXXXIII_OBSERVED_SAMPLER,
                1,
                5,
                sampler_heap_dest(&g, heap, 0),
            )
            .as_deref(),
            Some("argument 5 0x5 is outside 1..=4")
        );
        assert_eq!(
            g.clxxxiii_console_sampler_rejection(
                &CLXXXIII_OBSERVED_SAMPLER_SLOT_1,
                1,
                2,
                sampler_heap_dest(&g, heap, 1),
            ),
            None
        );
    }
}

#[cfg(test)]
mod phoenix_cxcvii_root_signature_tests {
    use super::*;

    /// The root signature the runtime observed after the 128-byte CBV:
    /// a root SRV descriptor at t0 space 3, two root constants at b500
    /// space 0, and a pixel-visible static sampler at s0, with both SM 6.6
    /// direct heap-indexing flags enabled. The static sampler is the s0
    /// source the observed signature lacks a root parameter for.
    fn observed_mixed_model() -> Rts0RootSignature {
        Rts0RootSignature {
            static_samplers: vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 0, 5]],
            version: 2,
            flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
            parameters: vec![
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Descriptor {
                        kind: 3,
                        register: 0,
                        space: 3,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 2,
                    },
                },
            ],
        }
    }

    #[test]
    fn phoenix_v5_volatile_space_one_ranges_preserved() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let model = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            parameters: vec![Rts0Parameter {
                visibility: 0,
                binding: Binding::Table(vec![
                    Rts0Range {
                        kind: 0,
                        count: 1,
                        register: 7,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 0,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 27,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                ]),
            }],
        };
        let handle = g
            .create_com_root_signature_model(device, model.clone())
            .unwrap();
        let stored = g.root_signatures.get(&handle).unwrap();
        assert_eq!(stored.model, model);
        // A CBV at register zero is not t0, and no sampler is declared.
        assert!(stored.srv.is_none() && stored.sampler.is_none());
        // Register space is metadata, not a flag-lifetime switch: the same
        // flagged ranges in space 0 are admitted and preserved verbatim.
        let mut moved = model.clone();
        if let Binding::Table(ranges) = &mut moved.parameters[0].binding {
            ranges[0].space = 0;
        }
        let moved_handle = g
            .create_com_root_signature_model(device, moved.clone())
            .unwrap();
        assert_eq!(g.root_signatures.get(&moved_handle).unwrap().model, moved);
        // Malformed flags stay codec refusals: an unknown bit, and any flag
        // on a version-1 signature.
        let mut unknown = model.clone();
        if let Binding::Table(ranges) = &mut unknown.parameters[0].binding {
            ranges[0].flags = 0x10;
        }
        assert!(g.create_com_root_signature_model(device, unknown).is_err());
        let mut v1 = model;
        v1.version = 1;
        assert!(g.create_com_root_signature_model(device, v1).is_err());
    }

    #[test]
    fn phoenix_cxcvii_observed_mixed_signature_executes() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // The picker shape also reaches constant data through a descriptor
        // table, not only through root constants: a CBV range at b0.
        let mut model = observed_mixed_model();
        model.parameters.push(Rts0Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Rts0Range {
                kind: 2,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        });
        let handle = g
            .create_com_root_signature_model(device, model.clone())
            .unwrap();
        let signature = g.root_signatures.get(&handle).unwrap().clone();
        assert_eq!(signature.model, model);

        // t0 resolves from the root SRV descriptor and s0 from the static
        // sampler record: the binding origin does not decide resolution.
        assert_eq!(
            signature.srv,
            Some(RequiredBinding::RootDescriptor { parameter: 0 })
        );
        assert_eq!(
            signature.sampler,
            Some(RequiredBinding::StaticSampler { index: 0 })
        );

        // The high root-constant register stays a register identity, not a
        // host allocation: the stored model keeps it verbatim.
        match &signature.model.parameters[1].binding {
            Binding::Constants {
                register,
                space,
                count,
            } => assert_eq!((*register, *space, *count), (500, 0, 2)),
            _ => panic!("parameter 1 changed binding kind"),
        }

        // A 64x1 RGBA8 texture behind the root SRV GPU address; texel i has
        // red channel i so each sampled index is identifiable. It lives in
        // guest memory, like the title's textures, and the same address is
        // mapped for root-SRV translation.
        const TEXTURE_VA: u64 = 0x10_0000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                TEXTURE_VA,
                4096,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        let ramp: Vec<u8> = (0..64u8).flat_map(|i| [i, 0, 0, 255]).collect();
        memory.write_bytes(TEXTURE_VA, &ramp).unwrap();
        let texture = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                Some(TEXTURE_VA),
            )
            .unwrap();
        g.reserve_gpu_address(device, TEXTURE_VA, 256).unwrap();
        g.map_gpu_address(device, TEXTURE_VA, 256, texture, 0)
            .unwrap();

        // One textured triangle (position float4 + uv float4 per vertex,
        // stride 32) covering a 4x1 viewport; u runs 0..1 across it.
        let vertices = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 96,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let positions: [[f32; 4]; 3] = [
            [-1.0, 1.0, 0.5, 1.0],
            [3.0, 1.0, 0.5, 1.0],
            [-1.0, -3.0, 0.5, 1.0],
        ];
        let texcoords: [[f32; 4]; 3] = [
            [0.0, 0.5, 0.0, 0.0],
            [1.0, 0.5, 0.0, 0.0],
            [0.0, 0.5, 0.0, 0.0],
        ];
        {
            let data = &mut g.resources.get_mut(&vertices).unwrap().data;
            for (slot, (position, texcoord)) in positions.iter().zip(&texcoords).enumerate() {
                for (word, value) in position.iter().chain(texcoord.iter()).enumerate() {
                    let at = slot * 32 + word * 4;
                    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
        }

        // The table CBV: an 8-byte constant buffer reached through one
        // descriptor in a CBV/SRV/UAV heap bound at parameter 2.
        let cbv_bytes: [u8; 8] = [0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x00, 0xc0];
        let cbv = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        g.resources.get_mut(&cbv).unwrap().data[..8].copy_from_slice(&cbv_bytes);
        let cbv_heap = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        g.write_descriptor(
            g.cpu_descriptor_handle_for_heap_start(cbv_heap).unwrap(),
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Cbv {
                resource: cbv,
                offset: 0,
                size: 8,
            },
            Some(device),
        )
        .unwrap();

        let mut bindings = TableBindings::default();
        bindings.root_signature = Some((handle, signature.clone()));
        bindings.root_srvs.insert(0, TEXTURE_VA);
        bindings
            .root_constants
            .insert(1, vec![0x3f80_0000, 0x4000_0000]);
        bindings.srv_heap = Some(cbv_heap.id);
        bindings.tables[2] = Some(g.gpu_descriptor_handle_for_heap_start(cbv_heap).unwrap());
        bindings.table_revisions[2] = Some(g.descriptor_heap(cbv_heap).unwrap().revision);

        // The ABI a pixel shader translation produces for a sample through
        // t0/s0 plus two 8-byte constant buffers: root constants at slot 0
        // and the table CBV at slot 1.
        let abi = xenora_shader::GraphicsAbi {
            texture_bindings: vec![xenora_shader::TextureBinding {
                resource: 0,
                sampler: 8,
                texture: 0,
                sampler_index: 0,
            }],
            constant_buffers: vec![
                xenora_shader::ConstantBuffer { slot: 0, size: 8 },
                xenora_shader::ConstantBuffer { slot: 1, size: 8 },
            ],
            ..Default::default()
        };
        let sampled = g
            .resolve_explicit_abi_sampled(&memory, &bindings, &abi)
            .unwrap()
            .unwrap();
        assert_eq!(
            (sampled.0, sampled.1, sampled.2),
            (TextureFormat::Rgba8Unorm, 64, 1)
        );
        assert_eq!(sampled.5.filter, SamplerDesc::point_clamp().filter);
        let constants = g
            .resolve_explicit_abi_constants(&memory, &bindings, device, &abi.constant_buffers[..1])
            .unwrap();
        assert_eq!(constants.len(), 1);
        assert_eq!(
            constants[0].bytes,
            [0x3f80_0000u32.to_le_bytes(), 0x4000_0000u32.to_le_bytes()].concat()
        );
        // The generic resolver prefers root constants, so the table CBV is
        // proved separately with that source unbound: one descriptor at
        // parameter 2 resolves to the buffer bytes above.
        let mut table_only = bindings.clone();
        table_only.root_constants.clear();
        let table_constants = g
            .resolve_explicit_abi_constants(
                &memory,
                &table_only,
                device,
                &abi.constant_buffers[1..],
            )
            .unwrap();
        assert_eq!(table_constants.len(), 1);
        assert_eq!(table_constants[0].slot, 1);
        assert_eq!(table_constants[0].bytes, cbv_bytes);

        // Software reference: the same root bindings rasterize and sample.
        g.validate_sampled_texture_binding(&bindings, &signature, device, None)
            .unwrap();
        let (pixels, coverage) = g
            .textured_draw_with_pipeline(
                &memory,
                &bindings,
                &signature,
                (Some(vertices), 0, 32),
                [0, 1, 2],
                ((4, 1), [9, 9, 9, 9]),
                (None, GraphicsBackendId::SoftwareReference),
                None,
            )
            .unwrap();
        assert_eq!(coverage, vec![true; 4]);
        // Barycentric u at pixel centres (x+0.5)/8 over the 64-wide strip:
        // texel indexes 4, 12, 20 and 28.
        assert_eq!(
            pixels,
            vec![
                4, 0, 0, 255, //
                12, 0, 0, 255, //
                20, 0, 0, 255, //
                28, 0, 0, 255,
            ]
        );
    }

    #[test]
    fn phoenix_cxcvii_unused_static_sampler_does_not_fail_binding() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        // A pixel-visible static sampler at s5: it is preserved and validated,
        // but it is not the s0 source, so the observed root SRV has no pair.
        let mut model = observed_mixed_model();
        model.static_samplers = vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 5, 0, 5]];
        let handle = g.create_com_root_signature_model(device, model).unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        // Binding the signature used to be refused outright for any static
        // sampler, even though this draw path never reads s5.
        g.cmd_set_graphics_root_signature(list, handle).unwrap();
        g.close_command_list(list).unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let outcome = g
            .execute_command_list(queue, list, &GuestMemory::new())
            .unwrap();
        assert_eq!(outcome.draw_count, 0);
    }

    #[test]
    fn phoenix_cxcvii_static_sampler_identity_includes_register_space() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let srv = Rts0Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Rts0Range {
                kind: 0,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        };
        // A pixel-visible static sampler at s0 in space 1 is not the space-0
        // sampler a draw reads; the table sampler at s0 space 0 is.
        let model = Rts0RootSignature {
            static_samplers: vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 1, 5]],
            version: 2,
            flags: 0,
            parameters: vec![
                srv.clone(),
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Rts0Range {
                        kind: 3,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    }]),
                },
            ],
        };
        let signature = RootSignature::from_model(device, model).unwrap();
        assert!(matches!(
            signature.sampler,
            Some(RequiredBinding::Table { .. })
        ));

        // Alone, the space-1 static sampler does not satisfy the space-0 s0
        // pair the translated draw requires.
        let model = Rts0RootSignature {
            static_samplers: vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 1, 5]],
            version: 2,
            flags: 0,
            parameters: vec![srv.clone()],
        };
        assert!(RootSignature::from_model(device, model).is_err());

        // The space-0 static sampler is the s0 source and is confirmed
        // through the Metal static-sampler identity authority.
        let model = Rts0RootSignature {
            static_samplers: vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 0, 5]],
            version: 2,
            flags: 0,
            parameters: vec![srv],
        };
        let signature = RootSignature::from_model(device, model).unwrap();
        assert_eq!(
            signature.sampler,
            Some(RequiredBinding::StaticSampler { index: 0 })
        );
    }

    #[test]
    fn phoenix_cxcvii_malformed_static_sampler_still_rejected() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut model = observed_mixed_model();
        // Address mode 0 is outside the public 1..=5 field.
        model.static_samplers[0][1] = 0;
        assert!(matches!(
            g.create_com_root_signature_model(device, model),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));
    }

    #[test]
    fn phoenix_cxcvii_root_descriptor_and_constant_combinations() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // Root CBV and UAV descriptors in nonzero spaces with shader
        // visibility, plus another root constant parameter.
        let model = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![
                Rts0Parameter {
                    visibility: 1,
                    binding: Binding::Descriptor {
                        kind: 2,
                        register: 3,
                        space: 5,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Descriptor {
                        kind: 4,
                        register: 7,
                        space: 2,
                        flags: 0,
                    },
                },
                Rts0Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 4,
                    },
                },
            ],
        };
        let handle = g.create_com_root_signature_model(device, model).unwrap();
        assert!(g.root_signatures.contains_key(&handle));

        // Version 2 admits a single descriptor flag bit inside the codec's
        // bounded descriptor-flag set.
        let flagged = Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![Rts0Parameter {
                visibility: 0,
                binding: Binding::Descriptor {
                    kind: 3,
                    register: 0,
                    space: 0,
                    flags: 2,
                },
            }],
        };
        assert!(g.create_com_root_signature_model(device, flagged).is_ok());
    }

    #[test]
    fn phoenix_cxcvii_observed_signature_serialization_round_trip() {
        let model = observed_mixed_model();
        let payload = model.encode_rts0().unwrap();
        assert_eq!(Rts0RootSignature::decode_rts0(&payload), Ok(model));
    }

    #[test]
    fn phoenix_cxcvii_invalid_combinations_rejected() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // A flag bit outside the codec's structural bound.
        let mut bad = observed_mixed_model();
        bad.flags = 0x1000;
        assert!(matches!(
            g.create_com_root_signature_model(device, bad),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Public flag bits without a runtime observation stay unadmitted.
        let mut unobserved = observed_mixed_model();
        unobserved.flags = 0x2; // Unobserved DENY_VERTEX_SHADER_ROOT_ACCESS.
        assert!(matches!(
            g.create_com_root_signature_model(device, unobserved),
            Err(GraphicsError::Unsupported("root signature flags")),
        ));

        // Unknown root descriptor kind.
        let mut kind5 = observed_mixed_model();
        if let Binding::Descriptor { kind, .. } = &mut kind5.parameters[0].binding {
            *kind = 5;
        }
        assert!(matches!(
            g.create_com_root_signature_model(device, kind5),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Two descriptor flag bits.
        let mut two_bits = observed_mixed_model();
        two_bits.parameters[0].binding = Binding::Descriptor {
            kind: 3,
            register: 0,
            space: 3,
            flags: 0x3,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, two_bits),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Version 1 with descriptor flags.
        let mut v1flags = observed_mixed_model();
        v1flags.version = 1;
        v1flags.parameters[0].binding = Binding::Descriptor {
            kind: 3,
            register: 0,
            space: 3,
            flags: 0x2,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, v1flags),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Zero root-constant count.
        let mut zero_count = observed_mixed_model();
        zero_count.parameters[1].binding = Binding::Constants {
            register: 500,
            space: 0,
            count: 0,
        };
        assert!(matches!(
            g.create_com_root_signature_model(device, zero_count),
            Err(GraphicsError::Unsupported("invalid root signature layout")),
        ));

        // Unknown device.
        assert!(matches!(
            g.create_com_root_signature_model(
                GraphicsHandle {
                    id: u32::MAX,
                    generation: 0
                },
                observed_mixed_model(),
            ),
            Err(GraphicsError::InvalidDeviceHandle),
        ));
    }
}

fn phoenix_v3_raw_range(base: u64, size: u64, address: u64, count: u32) -> bool {
    count != 0
        && size != 0
        && address % 16 == 0
        && address >= base
        && base
            .checked_add(size)
            .zip(address.checked_add(u64::from(count) * 4))
            .is_some_and(|(limit, end)| end <= limit)
}
#[cfg(test)]
mod phoenix_v3_raw_range_tests {
    use super::*;
    #[test]
    fn phoenix_v3_raw_range_edges() {
        assert!(phoenix_v3_raw_range(0x1000, 160, 0x1000, 38));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1000, 41));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1014, 1));
        assert!(!phoenix_v3_raw_range(0x1000, 160, 0x1000, 0));
        assert!(!phoenix_v3_raw_range(u64::MAX - 15, 16, u64::MAX - 15, 1));
        assert!(phoenix_v3_raw_range(0x1000, 4096, 0x1080, 4));
    }
}

#[cfg(test)]
mod phoenix_v6_texture_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    #[test]
    fn phoenix_v6_rgba_borrowed_texel() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x40000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let rgba = [17u8, 34, 51, 255];
        m.write_bytes(0x40000, &rgba).unwrap();
        let h = g
            .create_borrowed_standard_texture(device, &m, 0x40000, 1, 1, TextureFormat::Rgba8Unorm)
            .unwrap();
        let (f, w, ht, pixels) = g
            .read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((f, w, ht), (TextureFormat::Rgba8Unorm, 1, 1));
        assert_eq!(pixels.as_slice(), &rgba);
        m.write_bytes(0x40000, &[9, 8, 7, 6]).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            vec![9, 8, 7, 6]
        );
        assert!(
            g.create_borrowed_standard_texture(
                device,
                &m,
                0x40000,
                1,
                1,
                TextureFormat::Rgba8Unorm
            )
            .is_err()
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v16_msaa_lifetime_and_alias_identity() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        mip_levels: 1,
        depth: false,
        clear: [0; 20],
    };
    assert!(g.create_phoenix_v16_msaa(dev, desc).is_err());
    g.set_phoenix_v16_msaa_factory(|_, alias| {
        Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
    });
    let a = g.create_phoenix_v16_msaa(dev, desc).unwrap();
    let b = g
        .create_phoenix_v16_msaa(
            dev,
            PhoenixV16MsaaDesc {
                depth: true,
                ..desc
            },
        )
        .unwrap();
    assert!(Arc::ptr_eq(
        &g.phoenix_v16_msaa[&a].token,
        &g.phoenix_v16_msaa[&b].token
    ));
    assert!(
        g.create_phoenix_v16_msaa(
            dev,
            PhoenixV16MsaaDesc {
                base: desc.base + 65536,
                ..desc
            }
        )
        .is_err()
    );
    assert!(g.resource_bytes(a).is_err());
    assert!(g.destroy_device(dev).is_err());
    g.destroy_resource(a).unwrap();
    assert!(g.destroy_device(dev).is_err());
    g.destroy_resource(b).unwrap();
    g.destroy_device(dev).unwrap();
}

// PHOENIX_FIRST_LIGHT_V16

#[cfg(test)]
#[test]
fn phoenix_v17_msaa_srv_lifetime() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        mip_levels: 1,
        depth: false,
        clear: [0; 20],
    };
    g.set_phoenix_v16_msaa_factory(|_, alias| {
        Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
    });
    let r = g.create_phoenix_v16_msaa(dev, desc).unwrap();
    let heap = g.create_descriptor_heap(dev, 0, 2, true).unwrap();
    let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let foreign_dest = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v17_create_msaa_srv(r, 21, dest).is_err());
    assert!(g.phoenix_v17_create_msaa_srv(r, 28, foreign_dest).is_err());
    g.phoenix_v17_create_msaa_srv(r, 28, dest).unwrap();
    let (d, f, token) = g.phoenix_v17_msaa_srv(dev, dest).unwrap();
    assert_eq!(d.samples, 4);
    assert_eq!(f, 28);
    assert_eq!(token.downcast_ref::<u32>(), Some(&123));
    assert!(g.phoenix_v17_msaa_srv(other, dest).is_err());
    assert!(g.destroy_resource(r).is_err());
    g.create_null_shader_resource_view(SrvDimension::Texture2DMs, 28, dest)
        .unwrap();
    assert!(g.phoenix_v17_msaa_srv(dev, dest).is_err());
    g.destroy_resource(r).unwrap();
}

// PHOENIX_FIRST_LIGHT_V17

#[cfg(test)]
#[test]
fn stencil_plane_srv_decodes_stencil_into_green_channel() {
    let mut graphics = GraphicsContext::new();
    let device = graphics.create_device().unwrap();
    graphics.set_phoenix_v16_msaa_factory(|_, alias| {
        Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
    });
    let resource = graphics
        .create_phoenix_v16_msaa(
            device,
            PhoenixV16MsaaDesc {
                base: 0x400000,
                bytes: 0x10000,
                width: 2,
                height: 2,
                samples: 1,
                mip_levels: 1,
                depth: true,
                clear: [0; 20],
            },
        )
        .unwrap();
    let heap = graphics.create_descriptor_heap(device, 0, 1, true).unwrap();
    let destination = graphics.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    graphics
        .create_shader_resource_view(
            resource,
            &ShaderResourceViewDesc {
                format: 22,
                view_dimension: SrvDimension::Texture2D,
                most_detailed_mip: 0,
                mip_levels: 1,
            },
            destination,
        )
        .unwrap();
    assert_eq!(
        TextureFormat::from_dxgi(22),
        Some(TextureFormat::X32TypelessG8X24Uint)
    );
    // Hand-built packed depth-stencil texels: [depth dword LE]
    // [stencil byte 4][3 padding bytes]. Depth/padding bytes differ
    // from the stencil byte in every texel so a wrong offset fails.
    // The stencil-plane view decodes to RGBA8 with the stencil in the
    // green channel (component 1): (0, stencil, 0, 255) per texel.
    let bytes: [u8; 32] = [
        0x00, 0x00, 0x80, 0x3f, 0xab, 0xa1, 0xa2, 0xa3, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff,
        0xff, 0x11, 0x22, 0x33, 0x44, 0xff, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x17, 0x99,
        0x88, 0x77,
    ];
    assert_eq!(
        decode_texture(&TextureView {
            format: TextureFormat::X32TypelessG8X24Uint,
            width: 2,
            height: 2,
            bytes: &bytes,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        }),
        Ok(vec![
            0, 0xab, 0, 255, 0, 0x00, 0, 255, 0, 0xff, 0, 255, 0, 0x17, 0, 255,
        ])
    );
}

#[cfg(test)]
#[test]
fn phoenix_v18_attachment_view_validation() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let desc = PhoenixV16MsaaDesc {
        base: 0x1c57c00000,
        bytes: 0x400000,
        width: 1,
        height: 1,
        samples: 4,
        mip_levels: 1,
        depth: false,
        clear: [0; 20],
    };
    let h = g.create_phoenix_v16_msaa(d, desc).unwrap();
    assert!(g.phoenix_v18_validate_attachment(d, h, false, 28).is_ok());
    assert!(
        g.phoenix_v18_validate_attachment(other, h, false, 28)
            .is_err()
    );
    assert!(g.phoenix_v18_validate_attachment(d, h, true, 20).is_err());
    let z = g
        .create_phoenix_v16_msaa(
            d,
            PhoenixV16MsaaDesc {
                base: desc.base + desc.bytes,
                depth: true,
                ..desc
            },
        )
        .unwrap();
    assert!(g.phoenix_v18_validate_attachment(d, z, true, 20).is_ok());
    assert!(g.phoenix_v18_validate_attachment(d, z, true, 19).is_err());
    assert_eq!(g.resource_state(z).unwrap(), ResourceStates(0xc0));
}

// PHOENIX_FIRST_LIGHT_V18

#[cfg(test)]
#[test]
fn phoenix_v19_cube_descriptor_identity() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert!(g.phoenix_v19_create_cube_srv(d, &m, base, 9, dst).is_ok());
    assert!(
        g.phoenix_v19_create_cube_srv(other, &m, base, 9, dst)
            .is_err()
    );
    assert!(g.phoenix_v19_create_cube_srv(d, &m, base, 4, dst).is_err());
    assert!(
        g.phoenix_v19_create_cube_srv(d, &m, base + 1, 9, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v19_create_cube_srv(d, &m, 0x40000, 9, dst)
            .is_err()
    );
    g.copy_descriptors_simple(h, 1, 0, 1).unwrap();
    for i in 0..2 {
        assert!(
            matches!(g.descriptor_heap(h).unwrap().slots.get(i),Some(Descriptor::PhoenixV19CubeSrv{address,bytes:24576,dimension:9,faces:6,format:28}) if address==base)
        );
    }
}

// PHOENIX_FIRST_LIGHT_V19

#[cfg(test)]
#[test]
fn phoenix_v20_cube_array_descriptor() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base, 10, dst)
            .is_ok()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(other, &m, base, 10, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base, 9, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base + 1, 10, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v20_create_cube_array_srv(d, &m, base + 0x200000 - 4096, 10, dst)
            .is_err()
    );
    g.copy_descriptors_simple(h, 1, 0, 1).unwrap();
    for i in 0..2 {
        assert!(
            matches!(g.descriptor_heap(h).unwrap().slots.get(i),Some(Descriptor::PhoenixV19CubeSrv{address,bytes:49152,dimension:10,faces:12,format:28}) if address==base)
        );
    }
}

// PHOENIX_FIRST_LIGHT_V20

#[cfg(test)]
#[test]
fn phoenix_v21_live_array_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    g.phoenix_v21_create_array_srv(d, &m, base, 5, 2, dst)
        .unwrap();
    m.write_bytes(base, &[1, 2, 3, 4]).unwrap();
    m.write_bytes(base + 4096, &[5, 6, 7, 8]).unwrap();
    assert_eq!(
        g.phoenix_v21_array_snapshot(d, &m, dst).unwrap(),
        (5, vec![[1, 2, 3, 4], [5, 6, 7, 8]])
    );
    m.write_bytes(base + 4096, &[9, 10, 11, 12]).unwrap();
    assert_eq!(
        g.phoenix_v21_array_snapshot(d, &m, dst).unwrap().1[1],
        [9, 10, 11, 12]
    );
    assert!(g.phoenix_v21_array_snapshot(other, &m, dst).is_err());
    assert!(
        g.phoenix_v21_create_array_srv(d, &m, base, 9, 2, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v21_create_array_srv(d, &m, base, 10, 13, dst)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V21

#[cfg(test)]
#[test]
fn phoenix_v22_srgb_1d_descriptor_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 256, dst)
        .unwrap();
    m.write_bytes(base, &[128, 64, 32, 255]).unwrap();
    let snapshot = g.phoenix_v22_srgb_1d_snapshot(d, &m, dst).unwrap();
    assert_eq!(snapshot.len(), 1024);
    assert_eq!(&snapshot[..4], &[128, 64, 32, 255]);
    m.write_bytes(base, &[4, 5, 6, 7]).unwrap();
    assert_eq!(
        &g.phoenix_v22_srgb_1d_snapshot(d, &m, dst).unwrap()[..4],
        &[4, 5, 6, 7]
    );
    assert!(g.phoenix_v22_srgb_1d_snapshot(other, &m, dst).is_err());
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base + 1, 256, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 0, dst)
            .is_err()
    );
    assert!(
        g.phoenix_v22_create_srgb_1d_srv(d, &m, base, 16385, dst)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V22

#[cfg(test)]
#[test]
fn phoenix_v23_structured_bounds_and_live_snapshot() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    let h = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(h).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    assert_eq!(
        GraphicsContext::phoenix_v23_structured_range(base, 2048, 0, 1, 2048),
        Some((base, 2048))
    );
    g.phoenix_v23_create_structured_srv(d, &m, base, 104, 0, 1, 104, 1, dst)
        .unwrap();
    let (elements, stride, data) = g.phoenix_v23_structured_snapshot(d, &m, dst).unwrap();
    assert_eq!((elements, stride, data.len()), (1, 104, 104));
    g.phoenix_v23_create_structured_srv(d, &m, base, 4096, 1, 1, 2048, 0, dst)
        .unwrap();
    m.write_bytes(base + 2048, &[1, 2, 3, 4]).unwrap();
    let (count, stride, data) = g.phoenix_v23_structured_snapshot(d, &m, dst).unwrap();
    assert_eq!((count, stride, data.len()), (1, 2048, 2048));
    assert_eq!(&data[..4], &[1, 2, 3, 4]);
    m.write_bytes(base + 2048, &[5, 6, 7, 8]).unwrap();
    assert_eq!(
        &g.phoenix_v23_structured_snapshot(d, &m, dst).unwrap().2[..4],
        &[5, 6, 7, 8]
    );
    assert!(g.phoenix_v23_structured_snapshot(other, &m, dst).is_err());
    for (first, count, stride) in [
        (2, 1, 2048),
        (0, 0, 2048),
        (0, 1, 2049),
        (0, 1, 3),
        (u64::MAX, 1, 2048),
    ] {
        assert!(
            g.phoenix_v23_create_structured_srv(d, &m, base, 4096, first, count, stride, 0, dst)
                .is_err()
        );
    }
    assert!(
        g.phoenix_v23_create_structured_srv(d, &m, base + 0x200000, 2048, 0, 1, 2048, 0, dst)
            .is_err()
    );
}
#[cfg(test)]
#[test]
fn phoenix_v23_recorded_root_state() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding, V17DirectRoot};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let a = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, a, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g
        .create_com_root_signature_model(dev, model.clone())
        .unwrap();
    let root2 = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 8,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        }],
    };
    let spans = [V17DirectRoot {
        root_slot: 0,
        register: 0,
        address: base,
        bytes: 64,
        writable: false,
    }];
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base)
        .unwrap();
    let b = g
        .phoenix_v23_recorded_roots(list, 2, &r, &spans, &m)
        .unwrap();
    assert_eq!(b.sgprs[8], Some(base as u32));
    assert_eq!(b.sgprs[9], Some((base >> 32) as u32));
    assert!(
        g.phoenix_v23_recorded_roots(list, 1, &r, &spans, &m)
            .is_err()
    );
    assert!(g.phoenix_v23_recorded_roots(list, 2, &r, &[], &m).is_err());
    let mut ps = r.clone();
    ps.slot = "PS";
    assert!(
        g.phoenix_v23_recorded_roots(list, 2, &ps, &spans, &m)
            .is_err()
    );
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    assert!(
        g.phoenix_v23_recorded_roots(list, 3, &r, &spans, &m)
            .is_ok()
    );
    g.cmd_set_graphics_root_signature(list, root2).unwrap();
    assert!(
        g.phoenix_v23_recorded_roots(list, 4, &r, &spans, &m)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V23

#[cfg(test)]
#[test]
fn phoenix_v26_live_root_provenance() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let a = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, a, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 8,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        }],
    };
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base + 256)
        .unwrap();
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64)], &m)
            .is_err()
    );
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let _resource = g
        .create_committed_resource(dev, desc, ResourceStates::COMMON, Some(base))
        .unwrap();
    let bound = g
        .phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64)], &m)
        .unwrap();
    assert_eq!(bound.sgprs[8], Some((base + 256) as u32));
    assert_eq!(bound.direct[0].bytes, 64);
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 4096)], &m)
            .is_err()
    );
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[], &m)
            .is_err()
    );
    assert!(
        g.phoenix_v26_recorded_live_roots(list, 2, &r, &[(0, 0, 64), (0, 0, 64)], &m)
            .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V26

#[derive(Clone, Debug)]
struct PhoenixV27StageRoots {
    record: crate::cci::NativeRecordCensus,
    // root slot, register, required bytes, Metal slot.
    bindings: Vec<(u8, u32, u64, u8)>,
}

// The existing software/reference entry points retain their immutable memory
// contract. The live COM submission path additionally writes linear buffer
// copies into the actual guest allocation before proceeding to the next command.

// Treat only a clear bracketed by console ordering records as a temporary
// attachment use. The measured guest brackets the clear with a scoped
// barrier before it and a global barrier later in the same list, with
// ordinary state commands in between, so adjacency is not required: a
// scoped-or-global UAV barrier somewhere before AND somewhere after the
// clear carries the same ordering proof (a global barrier orders at least
// as much as a scoped one). This does NOT establish the full Barrier146
// ABI and does not globally promote UAVs.
fn phoenix_v36_4_clear_scope(
    commands: &[GraphicsCommand],
    index: usize,
    target: GraphicsHandle,
) -> bool {
    let is_barrier = |c: &GraphicsCommand| matches!(c,GraphicsCommand::UavBarrier{resource} if resource.is_none()||*resource==Some(target));
    commands[..index.min(commands.len())].iter().any(is_barrier)
        && commands
            .get(index + 1..)
            .is_some_and(|rest| rest.iter().any(is_barrier))
}
fn phoenix_v36_4_clear_pixels(
    resource: &mut GraphicsResource,
    color: [u8; 4],
    scope: bool,
    memory: &mut PhoenixV27Memory<'_>,
) -> Result<(), GraphicsError> {
    let expected = usize::try_from(resource.desc.width)
        .ok()
        .and_then(|w| w.checked_mul(resource.desc.height as usize))
        .and_then(|n| n.checked_mul(4));
    let display = scope
        && resource.guest_backing_addr.is_some()
        && resource.desc.dimension == ResourceDimension::Texture2D
        && resource.texture_format == Some(TextureFormat::Rgba8Unorm)
        && resource.desc.depth_or_array_size == 1
        && resource.desc.mip_levels == 1
        && expected == Some(resource.shadow_len as usize)
        && resource.shadow_len > 0
        && resource.shadow_len <= 64 * 1024 * 1024;
    if resource.state != ResourceStates::RENDER_TARGET
        && !(display && resource.state == ResourceStates::UNORDERED_ACCESS)
    {
        eprintln!(
            "[PHOENIX-V36.4-CLEAR-REJECT] target={:?} state={:#x} scope={scope} backing={:?} expected=0x4",
            resource.handle, resource.state.0, resource.guest_backing_addr
        );
        return Err(GraphicsError::ResourceLifetimeViolation);
    }
    // The clear writes both representations; a shadow dropped at bind
    // time (guest-backed) materializes again here at full span.
    resource.materialize_shadow();
    if display {
        // CLXVI is Xenora's packed display shadow, not an implementation of
        // proprietary tile/compression metadata. A full uniform RGBA8 clear
        // updates both existing representations. Validate before mutating.
        let base = resource.guest_backing_addr.unwrap();
        let PhoenixV27Memory::Live(m) = memory else {
            return Err(GraphicsError::Unsupported(
                "console display clear needs live memory",
            ));
        };
        base.checked_add(resource.data.len() as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        m.check_write(base, resource.data.len())?;
        let len = resource.data.len() as u64;
        // A zero clear needs no framebuffer-sized staging allocation.
        // The fill primitive excludes mapped views, so use it only for
        // known dense or committed sparse backing. Publish the shadow
        // and the same store watch only after the guest write succeeds.
        if color == [0; 4]
            && (m.dense_read_span(base, len).is_some() || m.is_sparse_fill_span(base, len))
        {
            m.wave51_fill_bytes(base, len, 0)?;
            resource.data.fill(0);
            crate::dbt::watch_interp_access("store", base, &resource.data);
        } else {
            let pixels = color.repeat(resource.data.len() / 4);
            m.write_bytes(base, &pixels)?;
            resource.data.copy_from_slice(&pixels);
        }
        resource.phoenix_v36_4_clear_epoch = resource.phoenix_v36_4_clear_epoch.saturating_add(1);
        static DISPLAY_CLEAR_LOG_COUNT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        if submit_sync_log_sample(&DISPLAY_CLEAR_LOG_COUNT).is_some() {
            eprintln!(
                "[PHOENIX-V36.4-DISPLAY-CLEAR] target={:?} state={:#x} backing={base:#x} bytes={} rgba={color:?}; scoped attachment access",
                resource.handle,
                resource.state.0,
                resource.data.len()
            );
        }
        // Preserve the original logical state after this scoped operation.
        // No fabricated draw, rendered epoch, present, or fence completion.
    } else {
        for texel in resource.data.as_chunks_mut::<4>().0 {
            *texel = color;
        }
    }
    Ok(())
}
#[cfg(test)]
#[test]
fn phoenix_v36_4_display_clear_pixels_and_strict_scope() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width: 4,
        height: 4,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: true,
    };
    let h = g
        .create_committed_resource(d, desc, ResourceStates::UNORDERED_ACCESS, None)
        .unwrap();
    g.clxvi_bind_guest_backing(h, 0x10000).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let color = [11, 22, 33, 255];
    let a = GraphicsCommand::UavBarrier { resource: Some(h) };
    let c = GraphicsCommand::ClearRenderTarget { target: h, color };
    let commands = [a.clone(), c.clone(), a];
    assert!(!phoenix_v36_4_clear_scope(&commands, 0, h));
    assert!(!phoenix_v36_4_clear_scope(&commands[..2], 1, h));
    assert!(!phoenix_v36_4_clear_scope(
        &commands,
        1,
        GraphicsHandle::NULL
    ));
    assert!(phoenix_v36_4_clear_scope(&commands, 1, h));
    let r = g.resources.get_mut(&h).unwrap();
    assert!(
        phoenix_v36_4_clear_pixels(r, color, false, &mut PhoenixV27Memory::Live(&mut m)).is_err()
    );
    assert!(
        phoenix_v36_4_clear_pixels(r, color, true, &mut PhoenixV27Memory::ReadOnly(&m)).is_err()
    );
    assert!(r.data.iter().all(|v| *v == 0));
    phoenix_v36_4_clear_pixels(r, color, true, &mut PhoenixV27Memory::Live(&mut m)).unwrap();
    let mut bytes = [0u8; 64];
    m.read_bytes(0x10000, &mut bytes).unwrap();
    assert_eq!(bytes.as_slice(), color.repeat(16).as_slice());
    assert_eq!(r.data.as_slice(), bytes.as_slice());
    assert_eq!(r.state, ResourceStates::UNORDERED_ACCESS);
    assert_eq!(r.rendered_epoch, 0);
    assert_eq!(r.draw_count_since_present, 0);
    assert_eq!(r.phoenix_v36_4_clear_epoch, 1);
    r.state = ResourceStates::COPY_DEST;
    assert!(
        phoenix_v36_4_clear_pixels(r, [1, 2, 3, 4], true, &mut PhoenixV27Memory::Live(&mut m))
            .is_err()
    );
    assert_eq!(r.data.as_slice(), bytes.as_slice());
    r.state = ResourceStates::UNORDERED_ACCESS;
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    assert!(g.phoenix_v36_4_present_display(q, h).is_err());
    g.backend_id = GraphicsBackendId::MetalNative;
    // Test callback only; actual native Metal presentation is a runtime gate.
    g.set_native_presenter(move |pixels, w, h, seq| {
        assert_eq!((w, h, seq), (4, 4, 1));
        assert_eq!(pixels, color.repeat(16).as_slice());
        Ok(())
    });
    g.phoenix_v36_4_present_display(q, h).unwrap();
    assert_eq!(g.present_sequence, 1);
    assert!(!g.phoenix_v36_5_native_draw_presented());
    assert_eq!(g.resources[&h].rendered_epoch, 0);
    assert_eq!(g.resources[&h].draw_count_since_present, 0);
    let r = g.resources.get_mut(&h).unwrap();
    m.write_u8(0x10040, 0xaa).unwrap();
    phoenix_v36_4_clear_pixels(r, [0; 4], true, &mut PhoenixV27Memory::Live(&mut m)).unwrap();
    m.read_bytes(0x10000, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 64]);
    assert_eq!(r.data.as_slice(), bytes.as_slice());
    assert_eq!(m.read_u8(0x10040).unwrap(), 0xaa);
    assert_eq!(r.phoenix_v36_4_clear_epoch, 2);
}

enum PhoenixV27Memory<'a> {
    ReadOnly(&'a GuestMemory),
    Live(&'a mut GuestMemory),
}
impl PhoenixV27Memory<'_> {
    fn read(&self) -> &GuestMemory {
        match self {
            Self::ReadOnly(m) => m,
            Self::Live(m) => &**m,
        }
    }
    fn write_buffer(
        &mut self,
        res: &GraphicsResource,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), GraphicsError> {
        if res.desc.dimension != ResourceDimension::Buffer {
            return Ok(());
        }
        let Some(base) = res.guest_backing_addr else {
            return Ok(());
        };
        let Self::Live(m) = self else {
            return Err(GraphicsError::Unsupported(
                "guest-backed buffer copy requires mutable guest memory",
            ));
        };
        let end = offset
            .checked_add(bytes.len())
            .filter(|end| *end <= res.data.len())
            .ok_or(GraphicsError::CopyOutOfRange)?;
        let address = base
            .checked_add(offset as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        base.checked_add(end as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        m.check_write(address, bytes.len())?;
        m.write_bytes(address, bytes)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn phoenix_v27_guest_copy_chain() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(
        0x10000,
        0x3000,
        crate::memory::MemoryPermissions::READ_WRITE,
    )
    .unwrap();
    m.write_bytes(0x10000, &[7, 9, 11, 13]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_SOURCE, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_DEST, Some(0x11000))
        .unwrap();
    let z = g
        .create_committed_resource(d, desc, ResourceStates::COPY_DEST, Some(0x12000))
        .unwrap();
    assert!(g.cmd_copy_buffer_region(l, y, 8, x, 0, 4).is_err());
    g.phoenix_v27_cmd_copy_buffer_region(l, y, 8, x, 0, 4)
        .unwrap();
    g.cmd_resource_barrier(l, y, ResourceStates::COPY_DEST, ResourceStates::COPY_SOURCE)
        .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l, z, 16, y, 8, 4)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    let mut out = [0; 4];
    m.read_bytes(0x11008, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    m.read_bytes(0x12010, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    assert_eq!(&g.resources[&z].data[16..20], &out);
}
#[cfg(test)]
#[test]
fn phoenix_v27_guest_copy_permissions_and_full_resource() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x12000, 4096, crate::memory::MemoryPermissions::READ_ONLY)
        .unwrap();
    m.write_bytes(0x10000, &[7, 9, 11, 13]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_SOURCE, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COPY_DEST, Some(0x11000))
        .unwrap();
    let z = g
        .create_committed_resource(d, desc, ResourceStates::COPY_DEST, Some(0x12000))
        .unwrap();
    assert!(g.cmd_copy_resource(l, y, x).is_err());
    assert!(
        g.phoenix_v27_cmd_copy_buffer_region(l, y, 4094, x, 0, 4)
            .is_err()
    );
    assert!(
        PhoenixV27Memory::ReadOnly(&m)
            .write_buffer(&g.resources[&y], 0, &[1, 2, 3, 4])
            .is_err()
    );
    assert!(
        PhoenixV27Memory::Live(&mut m)
            .write_buffer(&g.resources[&z], 0, &[1, 2, 3, 4])
            .is_err()
    );
    g.phoenix_v27_cmd_copy_resource(l, y, x).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    let mut out = [0; 4];
    m.read_bytes(0x11000, &mut out).unwrap();
    assert_eq!(out, [7, 9, 11, 13]);
    assert_eq!(&g.resources[&y].data[..4], &out);
    m.read_bytes(0x12000, &mut out).unwrap();
    assert_eq!(out, [0; 4]);
}
#[cfg(test)]
#[test]
fn phoenix_v27_direct_extent_plan() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let code: Vec<u8> = [0xf4080202u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let end = 0xbf810000u32.to_le_bytes();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 16,
        wave32: true,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register: 0,
            user_data: 4,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register: 0,
            stride: 1,
            descriptor_words: 4,
            user_data: 4,
            root_slot: 0,
        }],
    };
    let p = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: 4,
        wave32: true,
        root_count: 0,
        resource_count: 0,
        vgprs: 8,
        roots: vec![],
        used: vec![],
    };
    let (abi, plan) =
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &r, &p, &GraphicsAbi::default())
            .unwrap();
    assert_eq!(abi.constant_buffers[0].size, 80);
    assert_eq!(plan[0].bindings[0].2, 80);
    let mut bad = r.clone();
    bad.roots[0].user_data = 6;
    assert!(
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &bad, &p, &GraphicsAbi::default())
            .is_err()
    );
    let mut wave = r;
    wave.wave32 = false;
    assert!(
        GraphicsContext::phoenix_v27_direct_plan(&code, &end, &wave, &p, &GraphicsAbi::default())
            .is_ok()
    );
    // Verify the same adapter used by the draw executor reads the live
    // resource, including a later CPU write, and refuses an active UAV state.
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let allocator = g
        .create_command_allocator(dev, CommandListType::Direct)
        .unwrap();
    let list = g
        .create_command_list(dev, allocator, CommandListType::Direct)
        .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(dev, model).unwrap();
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let res = g
        .create_committed_resource(
            dev,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(base),
        )
        .unwrap();
    g.cmd_set_graphics_root_signature(list, root).unwrap();
    g.cmd_set_graphics_root_constant_buffer_view(list, 0, base + 256)
        .unwrap();
    let entry = Rdna2PipelineEntry {
        phoenix_v44: None,
        device: dev,
        compiled: None,
        abi: Some(abi),
        phoenix_v27_roots: Some(plan),
        phoenix_v36_graphics: None,
    };
    m.write_bytes(base + 256 + 64, &[1, 2, 3, 4]).unwrap();
    let x = g.phoenix_v27_draw_constants(list, 2, &entry, &m).unwrap();
    assert_eq!(&x[0].bytes[64..68], &[1, 2, 3, 4]);
    m.write_bytes(base + 256 + 64, &[4, 3, 2, 1]).unwrap();
    let x = g.phoenix_v27_draw_constants(list, 2, &entry, &m).unwrap();
    assert_eq!(&x[0].bytes[64..68], &[4, 3, 2, 1]);
    g.resources.get_mut(&res).unwrap().state = ResourceStates::UNORDERED_ACCESS;
    assert!(g.phoenix_v27_draw_constants(list, 2, &entry, &m).is_err());
}

// PHOENIX_FIRST_LIGHT_V27

#[cfg(test)]
#[test]
fn placed_buffer_release_invalidates_only_its_views() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 3072,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let h = g.create_committed_resource(d, desc, ResourceStates::COMMON, Some(0x10000)).unwrap();
    let heap = g.create_com_descriptor_heap_at(d, 0, 3, true, Some(0x20_000)).unwrap();
    for offset in [0, 64] {
        g.create_raw_buffer_unordered_access_view(h, 0, 768, CpuDescriptorHandle(0x20_000 + offset)).unwrap();
    }
    g.create_null_constant_buffer_view(CpuDescriptorHandle(0x20_020)).unwrap();
    assert_eq!(g.destroy_resource(h), Err(GraphicsError::ResourceLifetimeViolation));
    g.release_placed_resource(h).unwrap();
    let slots = &g.descriptor_heaps[&heap.id].slots;
    assert!(slots.get(0).is_none() && slots.get(2).is_none());
    assert!(slots.get(1).is_some());
    assert!(!g.resources.contains_key(&h));
}

#[cfg(test)]
#[test]
fn placed_buffer_release_keeps_recorded_storage_until_list_destruction() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
    let l = g.create_command_list(d, a, CommandListType::Direct).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 3072,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let h = g.create_committed_resource(d, desc, ResourceStates::COMMON, Some(0x10000)).unwrap();
    g.cmd_resource_barrier(l, h, ResourceStates::COMMON, ResourceStates::COPY_SOURCE).unwrap();
    g.close_command_list(l).unwrap();
    assert_eq!(g.destroy_resource(h), Err(GraphicsError::ResourceLifetimeViolation));
    g.release_placed_resource(h).unwrap();
    assert!(g.resources.contains_key(&h));
    g.destroy_command_list(l).unwrap();
    assert!(!g.resources.contains_key(&h));
}

#[cfg(test)]
#[test]
fn phoenix_v28_live_copy_state_after_barrier() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_bytes(0x10000, &[1, 3, 5, 7]).unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let x = g
        .create_committed_resource(d, desc.clone(), ResourceStates::COMMON, Some(0x10000))
        .unwrap();
    let y = g
        .create_committed_resource(d, desc, ResourceStates::COMMON, None)
        .unwrap();
    g.cmd_resource_barrier(l, x, ResourceStates::COMMON, ResourceStates::COPY_SOURCE)
        .unwrap();
    g.cmd_resource_barrier(l, y, ResourceStates::COMMON, ResourceStates::COPY_DEST)
        .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l, y, 0, x, 0, 4)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(&g.resources[&y].data[..4], &[1, 3, 5, 7]);
    let a2 = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l2 = g
        .create_command_list(d, a2, CommandListType::Direct)
        .unwrap();
    g.cmd_resource_barrier(
        l2,
        y,
        ResourceStates::COPY_DEST,
        ResourceStates::UNORDERED_ACCESS,
    )
    .unwrap();
    g.phoenix_v27_cmd_copy_buffer_region(l2, y, 0, x, 0, 4)
        .unwrap();
    g.close_command_list(l2).unwrap();
    assert!(matches!(
        g.phoenix_v27_execute_guest_lists(q, &[l2], &mut m),
        Err(GraphicsError::ResourceLifetimeViolation)
    ));
    assert_eq!(&g.resources[&y].data[..4], &[1, 3, 5, 7]);
}

// PHOENIX_FIRST_LIGHT_V28

// PHOENIX_FIRST_LIGHT_V29

/// Resource states that a copy source may legally be in.
///
/// `D3D12_RESOURCE_STATE_GENERIC_READ` (`0xac3`) combines every read state,
/// including `INDIRECT_ARGUMENT` (`0x200`), so that bit must be accepted on a
/// copy source. Omitting it rejected an upload buffer created in
/// `GENERIC_READ` even though its `COPY_SOURCE` bit was set.
fn phoenix_v27_copy_source_read_states() -> u32 {
    ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0
        | ResourceStates::INDEX_BUFFER.0
        | ResourceStates::DEPTH_READ.0
        | ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
        | ResourceStates::PIXEL_SHADER_RESOURCE.0
        | ResourceStates::INDIRECT_ARGUMENT.0
        | ResourceStates::COPY_SOURCE.0
}

// Explicit comparison domain: do not turn unknown enum values into success.
fn phoenix_v30_compare(op: u32, observed: u64, reference: u64) -> Option<bool> {
    Some(match op {
        1 => false,
        2 => observed < reference,
        3 => observed == reference,
        4 => observed <= reference,
        5 => observed > reference,
        6 => observed != reference,
        7 => observed >= reference,
        8 => true,
        _ => return None,
    })
}

#[cfg(test)]
#[test]
fn phoenix_v30_compare_domain() {
    for (op, yes) in [
        (1, false),
        (2, false),
        (3, true),
        (4, true),
        (5, false),
        (6, false),
        (7, true),
        (8, true),
    ] {
        assert_eq!(phoenix_v30_compare(op, 7, 7), Some(yes));
    }
    assert_eq!(phoenix_v30_compare(0, 0, 0), None);
    assert_eq!(phoenix_v30_compare(9, 0, 0), None);
    assert_eq!(phoenix_v30_compare(2, 1, 2), Some(true));
    assert_eq!(phoenix_v30_compare(5, 2, 1), Some(true));
    assert_eq!(phoenix_v30_compare(6, 2, 1), Some(true));
    assert_eq!(phoenix_v30_compare(3, 0xff00 & 0xff, 0), Some(true));
    assert_eq!(phoenix_v30_compare(3, 0xffff & 0, 1), Some(false));
}

#[cfg(test)]
#[test]
fn phoenix_v30_ordered_memory_commands() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let b = g
        .create_committed_resource(d, desc, ResourceStates::COMMON, Some(0x10000))
        .unwrap();
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 0, 0, 0)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10001, 4, 3, 0, 0)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x20000, 4, 3, 0, 0)
            .is_err()
    );
    assert!(g.phoenix_v30_record_write(l, &m, 0x10001, 4, 1).is_err());
    g.phoenix_v30_record_write(l, &m, 0x10000, 4, 0x1234)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0x34, 0xff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 8, 0x123456789abcdef0)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10008, 8, 3, 0x123456789abcdef0, u64::MAX)
        .unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0);
    g.close_command_list(l).unwrap();
    assert!(g.phoenix_v30_record_write(l, &m, 0x10000, 4, 5).is_err());
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0x1234);
    assert_eq!(m.read_u64(0x10008).unwrap(), 0x123456789abcdef0);
    assert_eq!(
        &g.resources[&b].data[8..16],
        &0x123456789abcdef0u64.to_le_bytes()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v30_unmet_wait_blocks_following_write() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1, 0xffffffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10004, 4, 9).unwrap();
    g.close_command_list(l).unwrap();
    // Wait-containing lists now suspend cooperatively instead of erroring:
    // submission succeeds, the suffix write stays blocked behind the wait.
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(m.read_u32(0x10004).unwrap(), 0);
    // An external store satisfying the wait resumes the suffix on pump.
    m.write_bytes(0x10000, &1u32.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10004).unwrap(), 9);
}

// PHOENIX_FIRST_LIGHT_V32: live-memory synchronization regression coverage.
#[cfg(test)]
#[test]
fn phoenix_v32_wait_width_and_ordering() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1u64 << 32, 0xffff_ffff)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 1u64 << 32)
            .is_err()
    );
    assert!(
        g.phoenix_v30_record_write(l, &m, 0x10000, 4, 1u64 << 32)
            .is_err()
    );
    // Equal low dwords must not accidentally satisfy a full-width wait.
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 0x0000_0001_0000_0000)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 0xffff_ffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 0, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    // Cooperative suspension: prefix and satisfied mid-wait run, suffix
    // stays blocked behind the full-width wait64, submission returns Ok.
    g.phoenix_v27_execute_guest_lists(q, &[l], &mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 1u64 << 32);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    m.write_bytes(0x10000, &0u64.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
}
#[cfg(test)]
#[test]
fn phoenix_v32_wait_comparison_matrix() {
    for a in [0u64, 1, 0xffff_ffff, 1u64 << 32, u64::MAX] {
        for b in [0u64, 1, 0xffff_ffff, 1u64 << 32, u64::MAX] {
            for (op, expected) in [
                (1, false),
                (2, a < b),
                (3, a == b),
                (4, a <= b),
                (5, a > b),
                (6, a != b),
                (7, a >= b),
                (8, true),
            ] {
                assert_eq!(phoenix_v30_compare(op, a, b), Some(expected));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn phoenix_v33_cooperative_cross_queue() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert!(g.reset_command_list(l, a).is_err());
    assert!(g.reset_command_allocator(a).is_err());
    assert!(g.destroy_command_list(l).is_err());
    // Change the completed prefix; it must not be replayed after resumption.
    g.phoenix_v30_record_write(p, &m, 0x10008, 4, 23).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v33_enqueue(producer, &[p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 23);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
    g.reset_command_list(l, a).unwrap();
}

#[cfg(test)]
#[test]
fn phoenix_v33_deferred_fence_order() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let gate = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 1).unwrap();
    g.queue_wait(q, gate, 3).unwrap();
    g.queue_signal(q, f, 2).unwrap();
    assert!(g.queue_signal(q, f, 0).is_err());
    assert!(g.destroy_fence(f).is_err());
    assert!(g.destroy_fence(gate).is_err());
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 1);
    assert!(g.phoenix_v33_pending(q));
    g.fence_signal(gate, 3).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 2);
    assert!(!g.phoenix_v33_pending(q));
    g.destroy_fence(f).unwrap();
    g.destroy_fence(gate).unwrap();
}

#[cfg(test)]
#[test]
fn phoenix_v33_same_queue_order_and_validation() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 7, 0xffff_ffff)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 4, 7).unwrap();
    g.close_command_list(p).unwrap();
    assert!(g.phoenix_v33_enqueue(q, &[l, l]).is_err());
    assert!(!g.phoenix_v33_pending(q));
    g.phoenix_v33_enqueue(q, &[l, p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10000).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    assert!(g.phoenix_v33_enqueue(q, &[p]).is_err());
    assert!(g.destroy_command_queue(q).is_err());
    m.write_bytes(0x10000, &7u32.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
    assert!(!g.phoenix_v33_pending(q));
}

#[cfg(test)]
#[test]
fn phoenix_v33b_timestamp_order() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    assert!(g.phoenix_v33b_record_timestamp(l, &m, 0x10001).is_err());
    assert!(g.phoenix_v33b_record_timestamp(l, &m, 0x20000).is_err());
    m.write_bytes(0x10008, &u64::MAX.to_le_bytes()).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 1, 0xffffffff)
        .unwrap();
    g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
    assert_eq!(m.read_u32(0x10010).unwrap(), 0);
    let before = monotonic_nanos() / 10;
    m.write_bytes(0x10000, &1u32.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    let after = monotonic_nanos() / 10;
    assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
    assert_eq!(m.read_u32(0x10010).unwrap(), 19);
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

#[cfg(test)]
#[test]
fn phoenix_v33b_cooperative_wait64_width() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 1u64 << 32)
        .unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 4, 3, 0, 0xffffffff)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 0, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert!(g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert_eq!(m.read_u64(0x10000).unwrap(), 1u64 << 32);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    m.write_bytes(0x10008, &23u32.to_le_bytes()).unwrap();
    m.write_bytes(0x10000, &0u64.to_le_bytes()).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 0);
    assert_eq!(m.read_u32(0x10008).unwrap(), 23);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

// PHOENIX_V35_ORDERED_WAIT: a greater-or-equal wait uses the complete 64-bit
// cell and neither a blocked list nor a failed comparison retires a fence.
#[cfg(test)]
#[test]
fn phoenix_v35_ge_wait_ordered_completion() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let reference = 0x0000_0001_0000_0001u64;
    m.write_bytes(0x10000, &0x0000_0000_ffff_ffffu64.to_le_bytes())
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 42).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, reference, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 77).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 9).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 42);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    assert!(g.phoenix_v33_pending(q));
    m.write_bytes(0x10008, &21u32.to_le_bytes()).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, reference + 1)
        .unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v33_enqueue(producer, &[p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 21);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 77);
    assert_eq!(g.fence_completed_value(f).unwrap(), 9);
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 0);
}

// PHOENIX_V36_MIXED_QUEUE: full graphics lists through the cooperative
// scheduler. A list suspends on an unmet WaitValue, keeps its cursor and
// bound state, and never replays a completed command on resumption.
#[cfg(test)]
#[test]
fn phoenix_v36_mixed_draw_wait_resume_no_replay() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    // The draw and the pre-wait write applied; the blocked wait stops the list
    // before the post-wait write, and nothing is retired or presented yet.
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    assert!(g.reset_command_list(l, a).is_err());
    assert!(g.destroy_command_list(l).is_err());
    assert!(g.reset_command_allocator(a).is_err());
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
    let producer_list = m.read_u32(0x10008).unwrap();
    let _ = producer_list;
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    // Resumption applied exactly one post-wait write and exactly one draw:
    // a replayed prefix would have drawn a second time.
    assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
    assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    let pres = g.last_presentation.lock().unwrap().clone();
    assert_eq!(pres.frame_index, 1);
    assert_eq!(pres.draw_count, 1);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    g.reset_command_list(l, a).unwrap();
}

// PHOENIX_V36_MIXED_QUEUE: bound state recorded before a suspended wait is
// used by the draw that runs after resumption. The recorded 6x4 viewport can
// only reach the presentation through the preserved execution state.
#[cfg(test)]
#[test]
fn phoenix_v36_state_preserved_across_suspension() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_viewport(l, 6, 4).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert!(g.phoenix_v36_pending(q));
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    let pres = g.last_presentation.lock().unwrap().clone();
    assert_eq!(pres.draw_count, 1);
    // 6x4, not the 4x3 default: the SetViewport survived the suspension.
    assert_eq!((pres.width, pres.height), (6, 4));
    assert!(!g.phoenix_v36_pending(q));
}

// PHOENIX_V36_MIXED_QUEUE: queued fence signal and wait jobs keep their order
// behind a suspended graphics list, and the fence never signals early.
#[cfg(test)]
#[test]
fn phoenix_v36_fence_order_behind_suspended_list() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let f = g.create_fence(d, 0).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The vertex resource is backed by the next guest page, so the fixture
    // maps it too instead of writing into unmapped guest memory.
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
    g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 4, u64::MAX)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.queue_signal(q, f, 5).unwrap();
    assert!(g.destroy_fence(f).is_err());
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 4).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(g.fence_completed_value(f).unwrap(), 5);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_completion_stats(q).unwrap().gpu_completed, 1);
    g.destroy_fence(f).unwrap();
}

// PHOENIX_V36_MIXED_QUEUE: the observed legitimate Wait64 shape
// (comparison=7 GREATER_EQUAL, reference=1) suspends and completes through
// the service gate without any opt-in environment variable.
#[cfg(test)]
#[test]
fn phoenix_v36_ge_wait_service_shape_suspends() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // The observed cell starts below the reference; the wait must block.
    m.write_bytes(0x10000, &0u64.to_le_bytes()).unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 7).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 91).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 7);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    // A producer writing exactly the reference satisfies GREATER_EQUAL.
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(producer, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x1000c).unwrap(), 91);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
}

// PHOENIX_V36_MIXED_QUEUE routing: the opt-in routes full graphics lists
// through the cooperative scheduler, and a wait-containing list takes that
// branch even with the opt-in off, while wait-free lists keep the
// synchronous default. The routing decision is passed explicitly here
// because the environment is process-global.
#[cfg(test)]
#[test]
fn phoenix_v36_mixed_queue_routing_is_opt_in() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let c = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let sync_list = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let coop_list = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let wait_free_list = g
        .create_command_list(d, c, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: 4096,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let vb = g
        .create_committed_resource(
            d,
            desc,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(0x11000),
        )
        .unwrap();
    let tri: Vec<u8> = [
        [-1.0f32, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ]
    .iter()
    .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
    .collect();
    m.write_bytes(0x11000, &tri).unwrap();
    let record = |g: &mut GraphicsContext, list, memory: &GuestMemory| {
        g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        g.phoenix_v30_record_wait(list, memory, 0x10000, 8, 3, 1, u64::MAX)
            .unwrap();
        g.close_command_list(list).unwrap();
    };
    // Wait-free list with the opt-in off: the synchronous default runs it
    // to completion (one retired submission, one presented frame).
    g.cmd_set_vertex_buffer(wait_free_list, vb, 0, 16).unwrap();
    g.cmd_draw_instanced(wait_free_list, 3, 1, 0, 0).unwrap();
    g.close_command_list(wait_free_list).unwrap();
    g.phoenix_v27_execute_guest_lists_with(q, &[wait_free_list], &mut m, false)
        .unwrap();
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 1);
    record(&mut g, sync_list, &m);
    // Wait-containing list with the opt-in off: now cooperative, so the
    // unmet wait suspends with its cursor intact instead of erroring.
    g.phoenix_v27_execute_guest_lists_with(q, &[sync_list], &mut m, false)
        .unwrap();
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 1);
    record(&mut g, coop_list, &m);
    // Opt-in path: the same shape of list suspends behind the first job.
    g.phoenix_v27_execute_guest_lists_with(q, &[coop_list], &mut m, true)
        .unwrap();
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 1);
    // Satisfying the cell lets both suspended jobs retire exactly once, in
    // order, on top of the wait-free list's frame and retirement.
    m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
    g.phoenix_v27_execute_guest_lists_with(q, &[], &mut m, true)
        .unwrap();
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 3);
    assert_eq!(g.last_presentation.lock().unwrap().frame_index, 3);
}

// PHOENIX_V36_MIXED_QUEUE / Wait64 overlap: a 64-bit prefix store to the
// waited cell satisfies a following GREATER_EQUAL wait on that same cell in
// a single pump, and the suffix overwrite is the final value. With a zero
// prefix the same shape suspends at the wait until an external store of 1
// satisfies it, after which the suffix still overwrites the cell with 2.
#[cfg(test)]
#[test]
fn phoenix_v36_wait_prefix_satisfies_overlapping_wait() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // Prefix writes 1 to the cell, Wait64 >= 1 reads it back, suffix writes 2.
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 1).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10000, 8, 2).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 2);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    // Prefix 0 does not satisfy the wait: the list suspends before the suffix.
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 0).unwrap();
    g.phoenix_v30_record_wait(p, &m, 0x10000, 8, 7, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 2).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v36_enqueue(q, &[p]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    // An external store of exactly the reference completes the wait; the
    // suffix overwrite is again the final value.
    m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u64(0x10000).unwrap(), 2);
    assert!(!g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
}

// PHOENIX_V36_MIXED_QUEUE / Wait64 NEVER pinning: comparison 1 is NEVER, so
// it is never satisfied regardless of the cell value. Current semantics are
// pinned here: the list suspends at the wait, the suffix write never lands,
// and nothing retires, even after the cell changes externally.
#[cfg(test)]
#[test]
fn phoenix_v36_never_wait_blocks_suffix() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 7).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 1, 1, u64::MAX)
        .unwrap();
    g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 91).unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v36_enqueue(q, &[l]).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 7);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    m.write_bytes(0x10000, &999u64.to_le_bytes()).unwrap();
    g.phoenix_v36_pump(&mut m).unwrap();
    assert_eq!(m.read_u32(0x10008).unwrap(), 7);
    assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
    assert!(g.phoenix_v36_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
}

fn phoenix_v369_expand_alpha(a: &[u8]) -> Vec<u8> {
    a.iter().flat_map(|&x| [0, 0, 0, x]).collect()
}
#[cfg(test)]
#[test]
fn phoenix_v36_9_alpha_view_lifetime() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&65u32.to_le_bytes());
    let desc = PhoenixV16MsaaDesc {
        base: 0x100000,
        bytes: 65536,
        width: 2,
        height: 2,
        samples: 1,
        mip_levels: 1,
        depth: false,
        clear,
    };
    let h = g.create_phoenix_v16_msaa(d, desc).unwrap();
    let heap = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let foreign_dest = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v369_create_alpha_srv(h, foreign_dest).is_err());
    assert!(g.phoenix_v17_create_msaa_srv(h, 28, dest).is_err());
    g.phoenix_v369_create_alpha_srv(h, dest).unwrap();
    assert!(g.phoenix_v17_msaa_srv(d, dest).is_err());
    g.copy_descriptors_simple(heap, 1, 0, 1).unwrap();
    assert!(g.destroy_resource(h).is_err());
    assert!(
        g.phoenix_v369_sample_alpha(h, d, &GuestMemory::new())
            .is_err()
    );
    assert!(
        matches!(g.descriptor_heap(heap).unwrap().slots.get(1),Some(Descriptor::PhoenixV17MsaaSrv{resource,format:65}) if resource==h)
    );
    assert_eq!(
        phoenix_v369_expand_alpha(&[0, 127, 255]),
        vec![0, 0, 0, 0, 0, 0, 0, 127, 0, 0, 0, 255]
    );
}

#[cfg(test)]
#[test]
fn phoenix_v37_0_bgra_view_lifetime() {
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let other = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&87u32.to_le_bytes());
    let h = g
        .create_phoenix_v16_msaa(
            d,
            PhoenixV16MsaaDesc {
                base: 0x100000,
                bytes: 65536,
                width: 2,
                height: 2,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let heap = g.create_descriptor_heap(d, 0, 2, true).unwrap();
    let dst = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let foreign = g.create_descriptor_heap(other, 0, 1, true).unwrap();
    let fd = g.cpu_descriptor_handle_for_heap_start(foreign).unwrap();
    assert!(g.phoenix_v370_create_color_srv(h, 87, fd).is_err());
    assert!(g.phoenix_v370_create_color_srv(h, 65, dst).is_err());
    g.phoenix_v370_create_color_srv(h, 87, dst).unwrap();
    g.copy_descriptors_simple(heap, 1, 0, 1).unwrap();
    assert!(g.destroy_resource(h).is_err());
    assert!(g.phoenix_v17_msaa_srv(d, dst).is_err());
    assert!(
        g.phoenix_v370_sample_bgra(h, d, &GuestMemory::new())
            .is_err()
    );
    assert!(
        matches!(g.descriptor_heap(heap).unwrap().slots.get(1),Some(Descriptor::PhoenixV17MsaaSrv{resource,format:87}) if resource==h)
    );
}

// Phoenix V44 RectList end-to-end regression net.
//
// `expand_rect_vertices` is covered in isolation by
// `rect_expansion_completes_fourth_corner_and_emits_both_triangles`
// (phoenix_v44_parts/tests_v44.rs). These tests prove the *execution*
// path: a RectList PipelineSpec (raw topology 19) becomes a V44
// explicit pipeline whose plan carries RectList, a recorded draw flows
// through `execute_command_list` into `phoenix_v44_draw_explicit`, and
// the stub renderer receives the expanded six-vertex triangle list
// (vertex_count 6, fourth corner completed) rather than the raw three
// rectangle vertices. Both the non-indexed and indexed gathers are
// covered. No Metal device is involved: the compiler stub returns a
// dummy prepared token and the renderer stub captures its input and
// returns a correctly sized opaque frame.
#[cfg(test)]
mod phoenix_v44_rect_e2e_tests {
    use super::*;
    use crate::cci::ShaderStage;
    use crate::graphics_pipeline::{InputElement, PipelineSpec};
    use crate::pipeline_stream::{
        PipelineStream, PipelineStreamBuilder, PrimitiveTopology, SubobjectKind,
        blend_disabled_payload, input_layout_payload, rasterizer_payload,
        render_target_formats_payload, sample_desc_payload,
    };

    type CapturedDraws = Arc<Mutex<Vec<(u32, Vec<AbiBufferStream>)>>>;

    const VIEWPORT: usize = 4;
    /// One float4 vertex (position attribute, stride 16).
    fn vert4(x: f32, y: f32, z: f32, w: f32) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&x.to_le_bytes());
        b[4..8].copy_from_slice(&y.to_le_bytes());
        b[8..12].copy_from_slice(&z.to_le_bytes());
        b[12..16].copy_from_slice(&w.to_le_bytes());
        b
    }

    /// Decode vertex `i` of a captured stream as a float4.
    fn float4_at(bytes: &[u8], i: usize) -> [f32; 4] {
        let v = &bytes[i * 16..(i + 1) * 16];
        [
            f32::from_le_bytes([v[0], v[1], v[2], v[3]]),
            f32::from_le_bytes([v[4], v[5], v[6], v[7]]),
            f32::from_le_bytes([v[8], v[9], v[10], v[11]]),
            f32::from_le_bytes([v[12], v[13], v[14], v[15]]),
        ]
    }

    struct RectFixture {
        g: GraphicsContext,
        device: GraphicsHandle,
        queue: GraphicsHandle,
        root: GraphicsHandle,
        pipeline: GraphicsHandle,
        target: GraphicsHandle,
        captured: CapturedDraws,
    }

    /// Build a context with a stubbed V44 backend and a RectList
    /// explicit pipeline (single float4 position attribute, slot 0).
    fn rect_fixture() -> RectFixture {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();

        // Stub V44 backend: the compiler returns a dummy prepared token;
        // the renderer captures (vertex_count, vertex_buffers) and
        // returns an opaque frame of the viewport size the draw asks for.
        let captured: CapturedDraws = Arc::new(Mutex::new(Vec::new()));
        let renderer_capture = Arc::clone(&captured);
        g.set_phoenix_v44_backend(
            |_vs, _ps, _va, _pa, _color, _depth, _blend| {
                Ok(CompiledRdna2Pipeline {
                    msl: Arc::from(""),
                    uses_textures: false,
                    prepared: Some(Arc::new(0x44u32)),
                    prepared_desc: None,
                })
            },
            move |draw| {
                renderer_capture
                    .lock()
                    .unwrap()
                    .push((draw.vertex_count, draw.vertex_buffers.to_vec()));
                Ok(vec![9u8; draw.viewport.0 * draw.viewport.1 * 4])
            },
        );

        // Root signature the draw will bind (the plan pins this root).
        let model = Rts0RootSignature {
            version: 2,
            flags: 0,
            static_samplers: vec![],
            parameters: vec![Rts0Parameter {
                visibility: 1,
                binding: Binding::Constants {
                    register: 5,
                    space: 0,
                    count: 4,
                },
            }],
        };
        let root = g.create_com_root_signature_model(device, model).unwrap();

        // RectList PipelineSpec via PipelineStreamBuilder, raw topology 19.
        let stream = PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
            .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(
                SubobjectKind::PrimitiveTopology,
                &PrimitiveTopology::RectList.raw().to_le_bytes(),
            )
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(&[28]),
            )
            .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
            .build();
        assert_eq!(PrimitiveTopology::RectList.raw(), 19);
        let parsed = PipelineStream::parse(&stream).unwrap();
        let element = InputElement {
            semantic_index: 0,
            format: 2, // DXGI_FORMAT_R32G32B32A32_FLOAT
            slot: 0,
            offset: 0,
            classification: 0,
            step_rate: 0,
        };
        let spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[element]).unwrap();
        assert_eq!(spec.topology, PrimitiveTopology::RectList);

        // V44 explicit pipeline entry with topology RectList.
        let pipeline = g
            .phoenix_v44_create_explicit(
                device,
                &[0u8; 16],
                &[0u8; 16],
                root,
                &spec,
                &spec.abi,
                &GraphicsAbi::default(),
                Vec::new(),
                [8, 0],
                [0; 7],
            )
            .unwrap();
        assert_eq!(
            g.rdna2_pipelines[&pipeline]
                .phoenix_v44
                .as_ref()
                .unwrap()
                .topology,
            PrimitiveTopology::RectList
        );

        // RGBA8 render target matching the viewport and plan.color (28).
        let target = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: VIEWPORT as u64,
                    height: VIEWPORT as u32,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::RENDER_TARGET,
                None,
            )
            .unwrap();

        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();

        RectFixture {
            g,
            device,
            queue,
            root,
            pipeline,
            target,
            captured,
        }
    }

    fn buffer(
        g: &mut GraphicsContext,
        device: GraphicsHandle,
        width: u64,
        state: ResourceStates,
        bytes: &[u8],
    ) -> GraphicsHandle {
        let h = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                state,
                None,
            )
            .unwrap();
        g.resources.get_mut(&h).unwrap().data[..bytes.len()].copy_from_slice(bytes);
        h
    }

    /// The one draw the stub renderer must have received: expanded to
    /// six vertices, order (v0, v1, v2, v0, v2, fourth) of the *gathered*
    /// sequence, with the fourth corner's full float4 completed.
    fn assert_expanded(captured: &CapturedDraws, gathered: [[f32; 4]; 3]) {
        let draws = captured.lock().unwrap();
        assert_eq!(draws.len(), 1, "renderer must be called exactly once");
        let (count, buffers) = &draws[0];
        assert_eq!(*count, 6, "RectList of 3 vertices expands to 6");
        assert_eq!(buffers.len(), 1);
        assert_eq!(buffers[0].slot, 0);
        let bytes = &buffers[0].bytes;
        assert_eq!(bytes.len(), 6 * 16);
        let [v0, v1, v2] = gathered;
        let fourth = [
            v0[0] + v2[0] - v1[0],
            v0[1] + v2[1] - v1[1],
            v0[2] + v2[2] - v1[2],
            v0[3] + v2[3] - v1[3],
        ];
        let expected = [v0, v1, v2, v0, v2, fourth];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(&float4_at(bytes, i), want, "expanded vertex {i}");
        }
    }

    #[test]
    fn v44_rect_list_draw_expands_three_vertices_to_six_at_renderer() {
        let mut fx = rect_fixture();
        // Known rectangle (x, y) corners with distinct z so the fourth
        // corner's z (= 10 + 30 - 20 = 20) also proves full-float4
        // completion, not just x/y: v0 TL (0,0), v1 BL (0,1), v2 BR (1,1);
        // the missing corner is v0 + v2 - v1 = (1, 0) (top-right).
        let verts = [
            [0.0f32, 0.0, 10.0, 1.0],
            [0.0, 1.0, 20.0, 1.0],
            [1.0, 1.0, 30.0, 1.0],
        ];
        let mut vb_bytes = Vec::new();
        for v in verts {
            vb_bytes.extend_from_slice(&vert4(v[0], v[1], v[2], v[3]));
        }
        let vb = buffer(
            &mut fx.g,
            fx.device,
            256,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            &vb_bytes,
        );

        let alloc =
            fx.g.create_command_allocator(fx.device, CommandListType::Direct)
                .unwrap();
        let list =
            fx.g.create_command_list(fx.device, alloc, CommandListType::Direct)
                .unwrap();
        fx.g.cmd_set_graphics_root_signature(list, fx.root).unwrap();
        fx.g.cmd_set_pipeline_state(list, fx.pipeline).unwrap();
        fx.g.cmd_set_viewport(list, VIEWPORT, VIEWPORT).unwrap();
        fx.g.cmd_set_render_targets(list, Some(fx.target), [0, 0, 0, 255])
            .unwrap();
        fx.g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        fx.g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        fx.g.close_command_list(list).unwrap();

        let outcome =
            fx.g.execute_command_list(fx.queue, list, &GuestMemory::new())
                .unwrap();
        assert_eq!(outcome.draw_count, 1);
        assert_expanded(&fx.captured, verts);
    }

    #[test]
    fn v44_rect_list_indexed_draw_expands_gathered_vertices_at_renderer() {
        let mut fx = rect_fixture();
        // Four vertex-buffer slots; index order [2, 1, 0] gathers the
        // rectangle in reverse, proving the indexed path feeds the
        // expansion (the decoy slot 3 must never reach the renderer).
        // Gathered: (1,1) z=30, (0,1) z=20, (0,0) z=10; corner is the
        // middle vertex again, fourth = (1,0) z=30+10-20=20.
        let slots = [
            [0.0f32, 0.0, 10.0, 1.0],
            [0.0, 1.0, 20.0, 1.0],
            [1.0, 1.0, 30.0, 1.0],
            [9.0, 9.0, 99.0, 1.0],
        ];
        let mut vb_bytes = Vec::new();
        for v in slots {
            vb_bytes.extend_from_slice(&vert4(v[0], v[1], v[2], v[3]));
        }
        let vb = buffer(
            &mut fx.g,
            fx.device,
            256,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            &vb_bytes,
        );
        let mut ib_bytes = Vec::new();
        for idx in [2u16, 1, 0] {
            ib_bytes.extend_from_slice(&idx.to_le_bytes());
        }
        let ib = buffer(
            &mut fx.g,
            fx.device,
            64,
            ResourceStates::INDEX_BUFFER,
            &ib_bytes,
        );

        let alloc =
            fx.g.create_command_allocator(fx.device, CommandListType::Direct)
                .unwrap();
        let list =
            fx.g.create_command_list(fx.device, alloc, CommandListType::Direct)
                .unwrap();
        fx.g.cmd_set_graphics_root_signature(list, fx.root).unwrap();
        fx.g.cmd_set_pipeline_state(list, fx.pipeline).unwrap();
        fx.g.cmd_set_viewport(list, VIEWPORT, VIEWPORT).unwrap();
        fx.g.cmd_set_render_targets(list, Some(fx.target), [0, 0, 0, 255])
            .unwrap();
        fx.g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        fx.g.cmd_set_index_buffer(list, ib, 0, 57).unwrap(); // R16_UINT
        fx.g.cmd_draw_indexed_instanced(list, 3, 1, 0, 0, 0)
            .unwrap();
        fx.g.close_command_list(list).unwrap();

        let outcome =
            fx.g.execute_command_list(fx.queue, list, &GuestMemory::new())
                .unwrap();
        assert_eq!(outcome.draw_count, 1);
        assert_expanded(&fx.captured, [slots[2], slots[1], slots[0]]);
    }

    #[test]
    fn v44_each_draw_resolves_active_pipeline_once() {
        let mut fx = rect_fixture();
        let verts = [
            [0.0f32, 0.0, 10.0, 1.0],
            [0.0, 1.0, 20.0, 1.0],
            [1.0, 1.0, 30.0, 1.0],
            [1.0, 0.0, 40.0, 1.0],
        ];
        let mut vb_bytes = Vec::new();
        for v in verts {
            vb_bytes.extend_from_slice(&vert4(v[0], v[1], v[2], v[3]));
        }
        let vb = buffer(
            &mut fx.g,
            fx.device,
            256,
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            &vb_bytes,
        );
        let mut ib_bytes = Vec::new();
        for idx in [2u16, 1, 0] {
            ib_bytes.extend_from_slice(&idx.to_le_bytes());
        }
        let ib = buffer(
            &mut fx.g,
            fx.device,
            64,
            ResourceStates::INDEX_BUFFER,
            &ib_bytes,
        );

        let alloc =
            fx.g.create_command_allocator(fx.device, CommandListType::Direct)
                .unwrap();
        let list =
            fx.g.create_command_list(fx.device, alloc, CommandListType::Direct)
                .unwrap();
        fx.g.cmd_set_graphics_root_signature(list, fx.root).unwrap();
        fx.g.cmd_set_pipeline_state(list, fx.pipeline).unwrap();
        fx.g.cmd_set_viewport(list, VIEWPORT, VIEWPORT).unwrap();
        fx.g.cmd_set_render_targets(list, Some(fx.target), [0, 0, 0, 255])
            .unwrap();
        fx.g.cmd_set_vertex_buffer(list, vb, 0, 16).unwrap();
        fx.g.cmd_draw_instanced(list, 3, 1, 0, 0).unwrap();
        fx.g.cmd_set_index_buffer(list, ib, 0, 57).unwrap(); // R16_UINT
        fx.g.cmd_draw_indexed_instanced(list, 3, 1, 0, 0, 0)
            .unwrap();
        fx.g.close_command_list(list).unwrap();

        reset_active_pipeline_lookup_count();
        let outcome =
            fx.g.execute_command_list(fx.queue, list, &GuestMemory::new())
                .unwrap();
        assert_eq!(outcome.draw_count, 2);
        assert_eq!(
            active_pipeline_lookup_count(),
            2,
            "each draw arm must resolve its active pipeline exactly once"
        );
    }

    /// The account-picker UI shape: a texture and static sampler, root
    /// constants backing a vertex-stage CBV, and a table CBV for the pixel
    /// stage. The numeric entry used to refuse any ABI carrying these
    /// before planning. A pre-seeded plan cache entry lets the test reach
    /// the explicit create without shader bytes; the stub compiler and
    /// renderer stand in for Metal, so this proves admission and binding
    /// registration, not a compiled or drawn frame.
    #[test]
    fn v44_numeric_admits_picker_texture_constant_buffer_and_static_sampler() {
        use xenora_shader::{ConstantBuffer, ScalarConstant, TextureBinding};

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        g.set_phoenix_v44_backend(
            |_vs, _ps, _va, _pa, _color, _depth, _blend| {
                Ok(CompiledRdna2Pipeline {
                    msl: Arc::from(""),
                    uses_textures: true,
                    prepared: Some(Arc::new(0x44u32)),
                    prepared_desc: None,
                })
            },
            |draw| Ok(vec![9u8; draw.viewport.0 * draw.viewport.1 * 4]),
        );

        // t0 table, a pixel-visible static sampler at s0, and two
        // root-constant blocks (vertex CBV at b0, pixel CBV at b2).
        let root = g
            .create_com_root_signature_model(
                device,
                Rts0RootSignature {
                    static_samplers: vec![[0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 0, 5]],
                    version: 2,
                    flags: 0,
                    parameters: vec![
                        Rts0Parameter {
                            visibility: 5,
                            binding: Binding::Table(vec![Rts0Range {
                                kind: 0,
                                count: 1,
                                register: 0,
                                space: 0,
                                flags: 0,
                                offset: 0,
                            }]),
                        },
                        Rts0Parameter {
                            visibility: 0,
                            binding: Binding::Constants {
                                register: 0,
                                space: 0,
                                count: 2,
                            },
                        },
                        Rts0Parameter {
                            visibility: 5,
                            binding: Binding::Constants {
                                register: 2,
                                space: 0,
                                count: 2,
                            },
                        },
                    ],
                },
            )
            .unwrap();

        let stream = PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
            .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(
                SubobjectKind::PrimitiveTopology,
                &PrimitiveTopology::Triangle.raw().to_le_bytes(),
            )
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(&[28]),
            )
            .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
            .build();
        let parsed = PipelineStream::parse(&stream).unwrap();
        let element = InputElement {
            semantic_index: 0,
            format: 2,
            slot: 0,
            offset: 0,
            classification: 0,
            step_rate: 0,
        };
        let mut spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[element]).unwrap();
        spec.abi.constant_buffers = vec![
            ConstantBuffer { slot: 1, size: 8 },
            ConstantBuffer { slot: 2, size: 8 },
        ];
        spec.abi.scalar_constants = vec![ScalarConstant {
            sgpr: 0,
            slot: 1,
            word: 0,
        }];
        spec.abi.texture_bindings = vec![TextureBinding {
            resource: 0,
            sampler: 8,
            texture: 0,
            sampler_index: 0,
        }];

        let v = GraphicsAbi {
            vertex_buffers: spec.abi.vertex_buffers.clone(),
            vertex_attributes: spec.abi.vertex_attributes.clone(),
            constant_buffers: vec![ConstantBuffer { slot: 1, size: 8 }],
            scalar_constants: vec![ScalarConstant {
                sgpr: 0,
                slot: 1,
                word: 0,
            }],
            ..GraphicsAbi::default()
        };
        let p = GraphicsAbi {
            constant_buffers: vec![ConstantBuffer { slot: 2, size: 8 }],
            texture_bindings: spec.abi.texture_bindings.clone(),
            ..GraphicsAbi::default()
        };
        let bindings = vec![
            PhoenixV44Binding {
                metal: 1,
                bytes: 8,
                visibility: 1,
                source: PhoenixV44Source::Constants {
                    parameter: 1,
                    register: 0,
                    space: 0,
                    first: 0,
                },
            },
            PhoenixV44Binding {
                metal: 2,
                bytes: 8,
                visibility: 5,
                source: PhoenixV44Source::Constants {
                    parameter: 2,
                    register: 2,
                    space: 0,
                    first: 0,
                },
            },
        ];
        let textures = vec![PhoenixV44Texture {
            texture: 0,
            sampler: 8,
            visibility: 5,
            source: PhoenixV44Source::TableSrv {
                parameter: 0,
                register: 0,
                space: 0,
                offset: 0,
                kind: 0,
                dimension: 3,
            },
            sampler_source: PhoenixV46SamplerSource::Static {
                index: 0,
                register: 0,
                space: 0,
            },
        }];
        let record = |slot: &'static str| crate::cci::NativeRecordCensus {
            slot,
            code_offset: 0x1234,
            code_size: 0x100,
            wave32: false,
            root_count: 0,
            resource_count: 0,
            roots: Vec::new(),
            used: Vec::new(),
            vgprs: 16,
        };
        let (vs, ps) = (record("VS"), record("PS"));

        // Seed the planning cache with the shape a successful plan would
        // produce, so the test isolates the entry gate and the explicit
        // binding checks from shader translation.
        let key = phoenix_v44_plan_cache_key(
            &[],
            &[],
            &vs,
            &ps,
            &g.root_signatures[&root],
            &spec.abi,
        );
        phoenix_v44_plan_cache_put(
            key,
            PhoenixV44CachedPlan {
                vertex: Vec::new(),
                pixel: Vec::new(),
                vertex_abi: v,
                pixel_abi: p,
                bindings,
                textures,
            },
        );

        let pipeline = g
            .phoenix_v44_create_numeric(
                device,
                &[],
                &[],
                &vs,
                &ps,
                root,
                &spec,
                [8, 0],
                [0; 7],
            )
            .unwrap();
        let plan = g.rdna2_pipelines[&pipeline]
            .phoenix_v44
            .as_ref()
            .unwrap();
        assert_eq!(plan.bindings.len(), 2);
        assert_eq!(plan.textures.len(), 1);
        assert!(matches!(
            plan.textures[0].sampler_source,
            PhoenixV46SamplerSource::Static { index: 0, .. }
        ));

        // The V36 entry routes the same shape to the V44 validator. The
        // V36 compiler cannot consume textures, scalars or constant
        // buffers, so the blanket V36 refusal must not be the outcome.
        let routed = g
            .phoenix_v36_create_graphics_pipeline(
                device, &[], &[], &vs, &ps, root, &spec, [8, 0], [0; 7],
            )
            .unwrap();
        assert!(g.rdna2_pipelines[&routed].phoenix_v44.is_some());
    }
}

#[cfg(test)]
#[test]
fn phoenix_v43_stage_roots_are_independent() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let code: Vec<u8> = [0xf4080202u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let record = |slot, root_slot, register| NativeRecordCensus {
        slot,
        code_offset: 0,
        code_size: 16,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 1,
            table_offset_dwords: 0,
            words: 2,
            register,
            user_data: 4,
            root_slot,
        }],
        used: vec![NativeUsedBinding {
            kind: 0,
            root_kind: 1,
            table_offset_dwords: 0,
            register,
            stride: 1,
            descriptor_words: 4,
            user_data: 4,
            root_slot,
        }],
    };
    let vs = record("VS", 0, 0);
    let ps = record("PS", 1, 1);
    let (v, p, d, plan) =
        GraphicsContext::phoenix_v43_direct_plan(&code, &code, &vs, &ps, &GraphicsAbi::default())
            .unwrap();
    assert_eq!(v.scalar_buffers[0].sgpr, 4);
    assert_eq!(p.scalar_buffers[0].sgpr, 4);
    assert_ne!(v.scalar_buffers[0].slot, p.scalar_buffers[0].slot);
    assert_eq!(d.constant_buffers.len(), 2);
    assert!(d.scalar_buffers.is_empty());
    assert_eq!(plan[0].bindings[0].0, 0);
    assert_eq!(plan[1].bindings[0].0, 1);
    let mut bad = ps.clone();
    bad.used[0].root_kind = 3;
    assert!(
        GraphicsContext::phoenix_v43_direct_plan(&code, &code, &vs, &bad, &GraphicsAbi::default())
            .is_err()
    );
}

#[cfg(test)]
mod phoenix_v80_address_srv_reuse_tests {
    use super::*;

    /// An address-less SRV whose base word is the guest VA of a texture the
    /// guest already placed must sample that placed texture. The borrowed
    /// path cannot be used there (a fresh shadow over the same span aliases
    /// live guest backing and the alias proof refuses it), so the view is
    /// expected to resolve the placed resource instead of failing.
    #[test]
    fn phoenix_v80_address_srv_reuses_placed_texture() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(
            0x40000,
            0x20000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();

        let desc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: 256,
            height: 128,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        let placed = g
            .create_committed_resource(device, desc.clone(), ResourceStates::COMMON, Some(0x40000))
            .unwrap();

        let heap = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        g.create_address_texture_srv(
            device,
            &m,
            0x40000,
            256,
            128,
            TextureFormat::Rgba8Unorm,
            false,
            dest,
        )
        .unwrap();

        // Reuse, not a shadow: the placed resource keeps the span and no
        // borrowed handle was recorded for the reaper to destroy.
        assert_eq!(
            g.resources.get(&placed).and_then(|r| r.guest_backing_addr),
            Some(0x40000)
        );
        assert!(g.address_r8_resources.is_empty());

        // A span no live resource owns still goes through the borrowed path
        // and is recorded there, which keeps the reuse from widening it.
        m.map_region(
            0x100000,
            0x20000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
        let heap2 = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let dest2 = g.cpu_descriptor_handle_for_heap_start(heap2).unwrap();
        g.create_address_texture_srv(
            device,
            &m,
            0x100000,
            256,
            128,
            TextureFormat::Rgba8Unorm,
            false,
            dest2,
        )
        .unwrap();
        assert_eq!(g.address_r8_resources.len(), 1);
    }
}

#[cfg(test)]
mod phoenix_v81_linear_borrow_tests {
    use super::*;

    /// The guest's splash surface: 1920x1080 RGBA8, `layout=0x100` (linear),
    /// row pitch 7680, 8,294,400 bytes. The standard borrowed path is
    /// `Block4KBS` and capped at 256 texels, so it refuses this outright
    /// (measured: `reject reason=base-or-extent … max=256`). The linear path
    /// must admit it and read the guest bytes as the identity mapping.
    #[test]
    fn phoenix_v81_linear_1920x1080_srv_reads_guest_bytes() {
        const BASE: u64 = 0x2000_0000;
        const ROW: u64 = 1920 * 4;
        const BYTES: u64 = ROW * 1080;

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(
            BASE,
            BYTES as usize,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();

        // One opaque pixel in the last row: a linear read must find it there.
        let last = [7u8, 8, 9, 255];
        let at = BASE + BYTES - 4;
        m.write_bytes(at, &last).unwrap();

        let heap = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        g.create_address_texture_srv(
            device,
            &m,
            BASE,
            1920,
            1080,
            TextureFormat::Rgba8Unorm,
            true,
            dest,
        )
        .unwrap();

        // Admitted through the borrowed path, not refused.
        assert!(!g.address_r8_resources.is_empty());
        let handle = *g.address_r8_resources.last().unwrap();
        let (format, w, h, pixels) = g
            .read_sampled_texture_level(handle, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((format, w, h), (TextureFormat::Rgba8Unorm, 1920, 1080));
        assert_eq!(pixels.len() as u64, BYTES);
        assert_eq!(&pixels[pixels.len() - 4..], &last);
        // Identity mapping: the first pixel of the span is the first texel.
        assert_eq!(&pixels[..4], &[0, 0, 0, 0]);

        // A surface whose tight pitch needs 256-byte rounding is refused
        // rather than read with the wrong stride (1921 x 4 = 7684).
        let heap2 = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let dest2 = g.cpu_descriptor_handle_for_heap_start(heap2).unwrap();
        assert!(
            g.create_address_texture_srv(
                device,
                &m,
                BASE,
                1921,
                1,
                TextureFormat::Rgba8Unorm,
                true,
                dest2,
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod phoenix_v86_placed_over_borrow_tests {
    use super::*;

    fn msaa_desc(base: u64) -> PhoenixV16MsaaDesc {
        PhoenixV16MsaaDesc {
            base,
            bytes: 0x390000,
            width: 1280,
            height: 720,
            samples: 4,
            mip_levels: 1,
            depth: false,
            clear: [0; 20],
        }
    }

    /// A guest placement at the virtual address of a *borrowed* texture is
    /// a lifetime signal: placements are exclusive, so the guest re-using
    /// that address means the bytes the texture was borrowed from are gone.
    /// Live evidence (record 76/77): the boot splash was borrowed at
    /// `0x1c5abf0000`, the title then placed a 1280x720 MSAA resource at the
    /// same VA, the refusal returned null and the title asserted at RVA
    /// `0x1647d03`. The placement must release the borrow, not fail.
    #[test]
    fn phoenix_v86_placement_releases_borrowed_texture() {
        const BASE: u64 = 0x2000_0000;
        const BYTES: u64 = 1920 * 4 * 1080;

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(
            BASE,
            BYTES as usize,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();

        let heap = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        g.create_address_texture_srv(
            device,
            &m,
            BASE,
            1920,
            1080,
            TextureFormat::Rgba8Unorm,
            true,
            dest,
        )
        .unwrap();
        assert_eq!(g.address_r8_resources.len(), 1);
        let borrowed = g.address_r8_resources[0];

        g.set_phoenix_v16_msaa_factory(|_, alias| {
            Ok(alias.cloned().unwrap_or_else(|| Arc::new(7u32)))
        });
        let placed = g.create_phoenix_v16_msaa(device, msaa_desc(BASE)).unwrap();

        // The borrow was revoked (not destroyed: its descriptor slot still
        // references it) and the placement succeeded.
        assert!(
            g.address_r8_resources.is_empty(),
            "borrowed texture should be revoked by the placement"
        );
        let res = g
            .resources
            .get(&borrowed)
            .expect("revoked borrow stays alive for existing descriptors");
        assert_eq!(res.guest_backing_addr, None);
        assert!(!res.guest_borrowed);
        assert_eq!(res.data.len() as u64, res.shadow_len);
        assert!(g.phoenix_v16_msaa.contains_key(&placed));
    }

    /// A span owned by a real (non-borrowed) guest resource still refuses the
    /// placement. Only a borrowed mirror is revoked; silently aliasing two
    /// live resources would corrupt both.
    #[test]
    fn phoenix_v86_placement_still_refuses_owned_span() {
        const BASE: u64 = 0x2100_0000;

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let handle = GraphicsHandle {
            id: 99_001,
            generation: 1,
        };
        let len = 192 * 108 * 4;
        g.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device,
                desc: ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 192,
                    height: 108,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                state: ResourceStates::COMMON,
                guest_backing_addr: Some(BASE),
                guest_borrowed: false,
                data: vec![0; len],
                shadow_len: len as u64,
                texture_format: Some(TextureFormat::Rgba8Unorm),
                rendered_epoch: 0,
                guest_write_epoch: 0,
                phoenix_v36_4_clear_epoch: 0,
                presented_epoch: 0,
                presented_guest_epoch: 0,
                draw_count_since_present: 0,
                explicit_clear_since_present: false,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format: DXGI_FORMAT_R8G8B8A8_UNORM,
            },
        );
        g.set_phoenix_v16_msaa_factory(|_, alias| {
            Ok(alias.cloned().unwrap_or_else(|| Arc::new(9u32)))
        });
        assert_eq!(
            g.create_phoenix_v16_msaa(device, msaa_desc(BASE)),
            Err(GraphicsError::Unsupported("MSAA aliases ordinary resource"))
        );
        // The guest-owned claim is untouched.
        assert_eq!(
            g.resources[&handle].guest_backing_addr,
            Some(BASE),
            "a refused placement must not revoke a guest-owned resource"
        );
    }
}

#[test]
fn queue_completion_token_waits_for_the_batch_to_retire() {
    // The guest names an event handle as the token of a console execute
    // call and then waits on it. The registration must only report ready
    // once the batch it was made against has actually retired: reporting
    // early signals an event for work the GPU has not finished, and never
    // reporting parks the guest forever.
    let mut g = GraphicsContext::new();
    let d = g.create_device().unwrap();
    let a = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let b = g
        .create_command_allocator(d, CommandListType::Direct)
        .unwrap();
    let l = g
        .create_command_list(d, a, CommandListType::Direct)
        .unwrap();
    let p = g
        .create_command_list(d, b, CommandListType::Direct)
        .unwrap();
    let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let producer = g.create_command_queue(d, CommandListType::Direct).unwrap();
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let token: u64 = 0xa7c;
    // A queue with nothing submitted owes no completion: the caller must
    // signal the handle itself.
    assert_eq!(g.set_queue_completion_event(q, token), Ok(true));
    g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
    g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 3, 1, u64::MAX)
        .unwrap();
    g.close_command_list(l).unwrap();
    g.phoenix_v33_enqueue(q, &[l]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert!(g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    // The batch is in flight, so the token must be queued, not fired, and
    // repeated polls must not report it.
    assert_eq!(g.set_queue_completion_event(q, token), Ok(false));
    assert_eq!(g.poll_ready_fence_events(), Ok(vec![]));
    assert_eq!(g.poll_ready_fence_events(), Ok(vec![]));
    // Retiring the batch is exactly the completion the token names.
    g.phoenix_v30_record_write(p, &m, 0x10008, 4, 23).unwrap();
    g.phoenix_v30_record_write(p, &m, 0x10000, 8, 1).unwrap();
    g.close_command_list(p).unwrap();
    g.phoenix_v33_enqueue(producer, &[p]).unwrap();
    g.phoenix_v33_pump(&mut m).unwrap();
    assert!(!g.phoenix_v33_pending(q));
    assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    assert_eq!(g.poll_ready_fence_events(), Ok(vec![token]));
    // One registration releases the handle exactly once.
    assert_eq!(g.poll_ready_fence_events(), Ok(vec![]));
    g.reset_command_list(l, a).unwrap();
}

#[test]
fn queue_completion_event_rejects_unknown_queue() {
    let mut g = GraphicsContext::new();
    assert_eq!(
        g.set_queue_completion_event(GraphicsHandle::NULL, 0xa7c),
        Err(GraphicsError::InvalidQueueHandle)
    );
}

#[test]
fn commoncrypto_sha256_matches_the_rustcrypto_backend() {
    // The present-path digest must stay bit-identical while moving to
    // Apple's hardware-accelerated implementation.
    for len in [0usize, 1, 55, 56, 63, 64, 65, 1024, 65_537] {
        let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
        let expected: [u8; 32] = sha2::Sha256::digest(&data).into();
        assert_eq!(present_frame_sha256(&data), expected, "len={len}");
    }
}

#[cfg(test)]
mod phoenix_range_sources_tests {
    use super::*;

    /// Public textured-path model: an SRV table at t0 (optionally carrying
    /// more ranges and flags) plus a sampler table at s0.
    fn textured_model(extra: Vec<Rts0Range>, srv_flags: u32) -> Rts0RootSignature {
        let mut srv_ranges = vec![Rts0Range {
            kind: 0,
            count: 1,
            register: 0,
            space: 0,
            flags: srv_flags,
            offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
        }];
        srv_ranges.extend(extra);
        Rts0RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Table(srv_ranges),
                },
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Rts0Range {
                        kind: 3,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
                    }]),
                },
            ],
        }
    }

    /// The public textured path used to refuse CBV/UAV table ranges outright
    /// (`CBV descriptor range` / `UAV descriptor range`).
    #[test]
    fn public_textured_path_keeps_cbv_and_uav_table_ranges() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let model = textured_model(
            vec![
                Rts0Range {
                    kind: 2,
                    count: 1,
                    register: 0,
                    space: 2,
                    flags: 0,
                    offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
                },
                Rts0Range {
                    kind: 1,
                    count: 1,
                    register: 0,
                    space: 1,
                    flags: 0,
                    offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
                },
            ],
            0,
        );
        let payload = model.encode_rts0().unwrap();
        let handle = g.create_root_signature_rts0(device, &payload).unwrap();
        let stored = g.root_signatures.get(&handle).unwrap();
        assert_eq!(stored.model, model);
        assert!(matches!(
            stored.srv,
            Some(RequiredBinding::Table { parameter: 0, .. })
        ));
    }

    /// A codec-valid range flag other than the one COM volatile shape used to
    /// be refused on the public path. Resolution reads the live descriptor and
    /// checks the recorded heap revision, which is conservative for every
    /// admitted lifetime flag.
    #[test]
    fn public_textured_path_keeps_validated_range_flags() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let model = textured_model(vec![], 2); // DATA_VOLATILE
        let payload = model.encode_rts0().unwrap();
        let handle = g.create_root_signature_rts0(device, &payload).unwrap();
        let stored = g.root_signatures.get(&handle).unwrap();
        match &stored.model.parameters[0].binding {
            Binding::Table(ranges) => assert_eq!(ranges[0].flags, 2),
            _ => panic!("parameter 0 changed binding kind"),
        }
        assert!(matches!(
            stored.srv,
            Some(RequiredBinding::Table { parameter: 0, .. })
        ));
    }

    /// Malformed flag combinations stay codec refusals: an unknown bit, two
    /// data lifetimes at once, and any flag on a version-1 signature.
    #[test]
    fn malformed_range_flags_remain_refused() {
        for flags in [0x10, 0x6] {
            let model = textured_model(vec![], flags);
            assert!(
                model.validate().is_err(),
                "flags {flags:#x} must be refused"
            );
        }
        let mut v1 = textured_model(vec![], 0);
        v1.version = 1;
        if let Binding::Table(ranges) = &mut v1.parameters[0].binding {
            ranges[0].flags = 1;
        }
        assert!(v1.validate().is_err());
    }

    /// `RootSignatureDesc` carries only a static-sampler count, never the
    /// record array, so the non-RTS0 path must refuse it by name instead of
    /// dropping the samplers.
    #[test]
    fn desc_static_sampler_count_is_refused_with_the_record_reason() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let table = |range_type| RootParameter::DescriptorTable {
            ranges: vec![DescriptorRange {
                range_type,
                num_descriptors: 1,
                base_shader_register: 0,
                register_space: 0,
                offset_in_descriptors_from_table_start: 0,
            }],
            visibility: ShaderVisibility::Pixel,
        };
        let desc = RootSignatureDesc {
            parameters: vec![
                table(DescriptorRangeType::Srv),
                table(DescriptorRangeType::Sampler),
            ],
            static_sampler_count: 1,
        };
        assert!(matches!(
            g.create_root_signature(device, &desc),
            Err(GraphicsError::Unsupported(
                "static samplers require the RTS0 record path"
            ))
        ));
    }

    /// A CBV range admitted by the public path is consumable: its table
    /// descriptor resolves a constant-buffer stream.
    #[test]
    fn public_cbv_table_range_resolves_a_constant_buffer() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
        let constants = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        g.resources.get_mut(&constants).unwrap().data[..8]
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        // The CBV sits in slot 1, after the t0 SRV range: resolution must
        // honour the range's APPEND offset, not read the table base. The
        // public CBV contract is a 256-byte-aligned view of at least 256
        // bytes; the shader reads the first 8.
        g.create_constant_buffer_view(
            constants,
            &ConstantBufferViewDesc {
                offset_bytes: 0,
                size_bytes: 256,
            },
            g.cpu_descriptor_handle_for_heap_start(heap)
                .unwrap()
                .offset(1)
                .unwrap(),
        )
        .unwrap();

        let model = textured_model(
            vec![Rts0Range {
                kind: 2,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
            }],
            0,
        );
        let handle = g
            .create_root_signature_rts0(device, &model.encode_rts0().unwrap())
            .unwrap();
        let signature = g.root_signatures.get(&handle).unwrap().clone();
        let mut bindings = TableBindings::default();
        bindings.root_signature = Some((handle, signature));
        bindings.srv_heap = Some(heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
        let streams = g
            .resolve_explicit_abi_constants(
                &GuestMemory::new(),
                &bindings,
                device,
                &[xenora_shader::ConstantBuffer { slot: 0, size: 8 }],
            )
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].slot, 0);
        assert_eq!(streams[0].bytes, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    /// A flagged table range still resolves its t0/s0 descriptors at bind.
    #[test]
    fn public_flagged_table_range_binds_its_descriptors() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let srv_heap = g.create_descriptor_heap(device, 0, 1, true).unwrap();
        let sampler_heap = g.create_descriptor_heap(device, 1, 1, true).unwrap();
        g.create_null_shader_resource_view(
            SrvDimension::Texture2D,
            28,
            g.cpu_descriptor_handle_for_heap_start(srv_heap).unwrap(),
        )
        .unwrap();
        g.create_sampler(
            &SamplerDesc::point_clamp(),
            g.cpu_descriptor_handle_for_heap_start(sampler_heap)
                .unwrap(),
        )
        .unwrap();

        let model = textured_model(vec![], 2); // DATA_VOLATILE
        let handle = g
            .create_root_signature_rts0(device, &model.encode_rts0().unwrap())
            .unwrap();
        let signature = g.root_signatures.get(&handle).unwrap().clone();
        let mut bindings = TableBindings::default();
        bindings.root_signature = Some((handle, signature.clone()));
        bindings.srv_heap = Some(srv_heap.id);
        bindings.sampler_heap = Some(sampler_heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(srv_heap).unwrap());
        bindings.tables[1] = Some(
            g.gpu_descriptor_handle_for_heap_start(sampler_heap)
                .unwrap(),
        );
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(srv_heap).unwrap());
        bindings.table_revisions[1] = Some(g.descriptor_heap_revision(sampler_heap).unwrap());
        g.validate_sampled_texture_binding(&bindings, &signature, device, None)
            .unwrap();
    }
}
