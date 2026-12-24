fn register_dxil_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "ListDxilPipeline",
        "ListDxilRoot",
        "ListDxilTopology",
        "ListDxilTarget",
        "ListDxilDraw",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            dxil_method(name, &st, &o, a, m)
        });
    }
    for name in [
        "ListCopyTextureRegion",
        "ListCopyResource",
        "ListSetDescriptorHeaps",
        "ListSetRootTable",
        "ListSetRootConstant",
        "ListSetRootConstants",
        "ListSetRootCbv",
        "ListSetRootSrv",
        "ListSetIndexBuffer",
        "ListDrawIndexed",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            list_batch3_method(name, &st, &o, a, m)
        });
    }
    let mut root = vec![unsupported; 8];
    root[..3].copy_from_slice(base);
    root[6] = set_name;
    root[7] = get_device;
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateEmptyRootSignature",
        ServiceStatus::Partial,
        move |a, _, m| new_empty_root(&st, &o, &root, a, m),
    );
    let mut pipeline = vec![unsupported; 9];
    pipeline[..3].copy_from_slice(base);
    pipeline[6] = set_name;
    pipeline[7] = get_device;
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateDxilGraphicsPipeline",
        ServiceStatus::Partial,
        move |a, _, m| new_dxil_pipeline(&st, &o, &pipeline, a, m),
    );
}

fn register_rtv_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "RtvIncrement",
        "HeapGetDesc",
        "RtvCpuStart",
        "HeapGpuStart",
        "HeapCpuStartAbi",
        "HeapGpuStartAbi",
        "CreateCbv",
        "CreateSrv",
        "CreateUav",
        "CreateRtv",
        "CreateDsv",
        "CreateSampler",
        "CopyDescriptors",
        "CopyDescriptorsSimple",
        "ListClearRtv",
        "ListClearDsv",
        "ResourceGpuVa",
        "ListVertexBuffers",
        "ListViewport",
        "ListScissor",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            rtv_method(name, &st, &o, a, m)
        });
    }
    let tr = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let mut vt = vec![unsupported; 11];
    vt[..3].copy_from_slice(base);
    vt[6] = set_name;
    vt[7] = get_device;
    vt[8] = tr(registry, "HeapGetDesc");
    // One handle-return ABI serves every heap of the session. It is chosen on
    // its own and does not follow the input layout of any caller.
    match session_heap_handle_abi() {
        HeapHandleAbi::Register => {
            vt[9] = tr(registry, "HeapCpuStartAbi");
            vt[10] = tr(registry, "HeapGpuStartAbi");
        }
        HeapHandleAbi::OutputPointer => {
            vt[9] = tr(registry, "RtvCpuStart");
            vt[10] = tr(registry, "HeapGpuStart");
        }
    }
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateRtvHeap",
        ServiceStatus::Partial,
        move |a, _, m| new_rtv_heap(&st, &o, &vt, a, m),
    );
}

fn register_resource_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "ResourceMap",
        "ResourceUnmap",
        "ResourceGetDesc",
        "ListCopyBuffer",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            match name {
                "ResourceMap" => resource_map(&o, a, m),
                "ResourceUnmap" => resource_unmap(&o, a, m),
                "ResourceGetDesc" => resource_get_desc(&o, a, m),
                _ => list_copy_buffer(&st, &o, a, m),
            }
        });
    }
    let tr = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let mut vt = vec![unsupported; 15];
    vt[..3].copy_from_slice(base);
    vt[6] = set_name;
    vt[7] = get_device;
    vt[8] = tr(registry, "ResourceMap");
    vt[9] = tr(registry, "ResourceUnmap");
    vt[10] = tr(registry, "ResourceGetDesc");
    vt[11] = tr(registry, "ResourceGpuVa");
    objects.lock().unwrap().2 = vt.clone();
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource",
        ServiceStatus::Partial,
        move |a, _, m| new_resource(&st, &o, &vt, a, m),
    );
}

// CLXVI: use the existing guest callback dispatcher for display resources.
// The attribute is an experimental allocation class, not a general Xbox ABI.
const CLXVI_ATTR: u64 = 0x00808000;
const CLXVI_GRAN: u64 = 65536;
// Experimental display allocation for both profiles: a 64 KiB square tile contains
// 128 x 128 RGBA8 texels. Reserve complete tile rows and columns in guest
// memory while keeping the host-visible pixel payload tightly packed.
fn clxvi_display_tile_bytes(width: u64, height: u32) -> Option<u64> {
    let padded_width = width.checked_next_multiple_of(128)?;
    let padded_height = u64::from(height).checked_next_multiple_of(128)?;
    let footprint = padded_width.checked_mul(padded_height)?.checked_mul(4)?;
    clxvi_aligned(usize::try_from(footprint).ok()?)
}

#[test]
fn clxvi_display_tile_footprints() {
    // 30 columns by 17 rows and 15 columns by 9 rows respectively.
    assert_eq!(clxvi_display_tile_bytes(3840, 2160), Some(0x1fe0000));
    assert_eq!(clxvi_display_tile_bytes(1920, 1080), Some(0x870000));
    assert_eq!(clxvi_display_tile_bytes(129, 129), Some(0x40000));
    assert_eq!(clxvi_display_tile_bytes(128, 128), Some(0x10000));
    assert_eq!(clxvi_display_tile_bytes(129, 128), Some(0x20000));
    assert_eq!(clxvi_display_tile_bytes(128, 129), Some(0x20000));
    assert_eq!(clxvi_display_tile_bytes(4096, 4096), Some(0x4000000));
    assert_eq!(clxvi_display_tile_bytes(128, 0), None);
    assert_eq!(clxvi_display_tile_bytes(0, 128), None);
    assert_eq!(clxvi_display_tile_bytes(u64::MAX, u32::MAX), None);
}

fn clxvi_aligned(bytes: usize) -> Option<u64> {
    u64::try_from(bytes)
        .ok()?
        .checked_add(CLXVI_GRAN - 1)
        .map(|n| n & !(CLXVI_GRAN - 1))
        .filter(|n| *n != 0)
}

pub(super) fn clxvi_register_arena(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
) {
    use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
    if std::env::var_os("XENORA_CLXVI_RESOURCE_ARENA").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    assert_eq!(
        std::env::var_os("XENORA_CLXIV_XMEM_HOOKS").as_deref(),
        Some(std::ffi::OsStr::new("1"))
    );
    for name in ["CreateCommittedResource3X", "Release"] {
        assert!(registry.can_attach_phoenix_callback(PRIVATE, name));
    }
    let tramp = registry.dynamic_trampolines();
    let alloc = tramp.expose(
        registry
            .service_index("xmem.dll", "XMemAlloc")
            .expect("XMemAlloc"),
    );
    let free = tramp.expose(
        registry
            .service_index("xmem.dll", "XMemFree")
            .expect("XMemFree"),
    );

    struct Create {
        state: Arc<ServicesState>,
        objects: Arc<Mutex<Objects>>,
        object: u64,
        out: u64,
        bytes: u64,
        free: u64,
        rollback: bool,
    }
    impl CallbackTask for Create {
        fn resume(
            &mut self,
            value: u64,
            _: u64,
            m: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            if self.rollback {
                return Ok(CallbackStep::Return(OUT_OF_MEMORY));
            }
            // Never publish a resource whose allocator returned null, a bad span,
            // an overlapping span, or a non-aligned address.
            let valid = value != 0
                && value % CLXVI_GRAN == 0
                && usize::try_from(self.bytes)
                    .ok()
                    .is_some_and(|n| m.validate_access(value, n, "write").is_ok())
                && value.checked_add(self.bytes).is_some()
                && m.check_write(self.out, 8).is_ok();
            let accepted = if valid {
                let mut o = self.objects.lock().map_err(|_| FAULT)?;
                let end = value + self.bytes;
                let overlaps = (self.out < end && value < self.out.saturating_add(8))
                    || o.0.iter().any(|(&p, x)| {
                        m.heap_allocation_size(PROCESS_HEAP, p)
                            .is_none_or(|n| p < end && value < p.saturating_add(n as u64))
                            || x.clxvi_backing
                                .is_some_and(|(p, n)| p < end && value < p.saturating_add(n))
                    });
                if overlaps {
                    false
                } else if let Some(obj) = o.0.get_mut(&self.object) {
                    let mut g = self.state.graphics.lock().map_err(|_| FAULT)?;
                    if g.clxvi_bind_guest_backing(obj.handle, value).is_ok() {
                        obj.clxvi_backing = Some((value, self.bytes));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if accepted {
                m.write_u64(self.out, self.object)
                    .map_err(ExitReason::MemoryFault)?;
                eprintln!(
                    "[CLXVI] display resource={:#x} guest_backing={value:#x} bytes={:#x} attr={CLXVI_ATTR:#x}",
                    self.object, self.bytes
                );
                return Ok(CallbackStep::Return(0));
            }
            eprintln!(
                "[CLXVI] allocator returned unusable backing={value:#x} size={:#x}",
                self.bytes
            );
            release(&self.objects, &self.state, m, self.object)?;
            if value == 0 {
                return Ok(CallbackStep::Return(OUT_OF_MEMORY));
            }
            self.rollback = true;
            Ok(CallbackStep::Call {
                entry: self.free,
                args: [value, CLXVI_ATTR, 0, 0],
            })
        }
    }

    struct Free;
    impl CallbackTask for Free {
        fn resume(
            &mut self,
            _: u64,
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            Ok(CallbackStep::Return(0))
        }
    }

    let st = state.clone();
    let objs = objects.clone();
    registry.attach_phoenix_callback(PRIVATE, "CreateCommittedResource3X", move |a, _, m, _| {
        if super::phoenix_clxiv_xmem::hooks(m)?.is_none() {
            eprintln!("[CLXVI] no mapped title allocator hook");
            return Ok(CallbackStart::Return(UNSUPPORTED));
        }
        // Reuse all CXLIX validation and host shadow allocation. The resource
        // remains unpublished during the callback; no graphics lock spans it.
        let out = a.get(10, m).map_err(ExitReason::MemoryFault)?;
        let hr = cxlix_create_committed_resource3_x(&st, &objs, a, m,
            std::env::var_os("XENORA_CXLIX_DISPLAY_RESOURCE").is_some_and(|v| v == "1"))?;
        if hr != 0 { return Ok(CallbackStart::Return(hr)); }
        let object = m.read_u64(out).map_err(ExitReason::MemoryFault)?;
        let bytes = {
            let o = objs.lock().map_err(|_| FAULT)?;
            let info = o.0.get(&object).and_then(|x| x.resource.as_ref()).ok_or(FAULT)?;
            clxvi_display_tile_bytes(info.width, info.height)
                .filter(|n| *n <= 64 * 1024 * 1024)
                .ok_or(FAULT)?
        };
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
        eprintln!("[CLXVI] request guest backing resource={object:#x} size={bytes:#x} attr={CLXVI_ATTR:#x}");
        Ok(CallbackStart::Call { entry: alloc, args: [bytes, CLXVI_ATTR, 0, 0],
            task: Box::new(Create { state: st.clone(), objects: objs.clone(), object, out, bytes, free, rollback: false }) })
    });

    let st = state.clone();
    let objs = objects.clone();
    registry.attach_phoenix_callback(PRIVATE, "Release", move |a, _, m, _| {
        let backing = {
            let mut o = objs.lock().map_err(|_| FAULT)?;
            match o.0.get_mut(&a.rcx) {
                Some(obj) if obj.references == 1 => obj.clxvi_backing.take(),
                _ => None,
            }
        };
        let Some((ptr, bytes)) = backing else {
            return release(&objs, &st, m, a.rcx).map(CallbackStart::Return);
        };
        match release(&objs, &st, m, a.rcx) {
            Ok(0) => {
                eprintln!("[CLXVI] release guest backing={ptr:#x} bytes={bytes:#x}");
                Ok(CallbackStart::Call {
                    entry: free,
                    args: [ptr, CLXVI_ATTR, 0, 0],
                    task: Box::new(Free),
                })
            }
            result => {
                if let Some(obj) = objs.lock().map_err(|_| FAULT)?.0.get_mut(&a.rcx) {
                    obj.clxvi_backing = Some((ptr, bytes));
                }
                result.and_then(|_| Err(FAULT))
            }
        }
    });
    eprintln!("[CLXVI] installed committed-resource allocator callbacks");
}

#[cfg(test)]
#[test]
fn phoenix_clxvi_allocation_rounding() {
    assert_eq!(clxvi_aligned(3840 * 2160 * 4), Some(33_226_752));
    assert_eq!(clxvi_aligned(0), None);
    assert_eq!(clxvi_aligned(1), Some(65536));
    assert_eq!(clxvi_aligned(65536), Some(65536));
    assert_eq!(clxvi_aligned(usize::MAX), None);
    assert_eq!(CLXVI_ATTR & 0xc000, 0x8000);
}

#[cfg(test)]
#[test]
fn phoenix_clxvi_backing_binding() {
    let mut g = crate::graphics::GraphicsContext::new();
    let device = g.create_device().unwrap();
    let res = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: 32,
                height: 32,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    assert!(g.clxvi_bind_guest_backing(res, 0x1234).is_err());
    g.clxvi_bind_guest_backing(res, 0x10000).unwrap();
    assert!(g.clxvi_bind_guest_backing(res, 0x20000).is_err());
    g.destroy_resource(res).unwrap();
}

