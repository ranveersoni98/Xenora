impl GraphicsContext {
    /// The host descriptor of a mirrored slot whose current guest
    /// record still exactly equals `record`, if any. The changed slot
    /// itself (`exclude_heap`, `exclude_slot`) is the only candidate
    /// excluded — a copy from another slot of the same heap is the
    /// common plain-store shape (a title building its bound table by
    /// copying records within its shader-visible heap), so same-heap
    /// sources are candidates like any other heap's.
    ///
    /// Resolution is one reverse-index hash lookup
    /// (`descriptor_mirror_index`): only slots whose mirrored bytes are
    /// exactly `record` are candidates, instead of scanning every heap's
    /// mirrored slots (up to the 4096-per-heap cap each) and re-reading
    /// guest memory per byte-match. Each candidate is still verified
    /// before adopting — its heap must still mirror `record` at that
    /// slot, and the live guest bytes must still read back equal — so a
    /// stale candidate whose guest record changed by a plain store
    /// since it was learned cannot lend its descriptor. Verification
    /// work is bounded by the number of slots holding these exact bytes
    /// (the duplicate set), never by the total mirror population. The
    /// changed slot cannot be its own source in any case (its new
    /// bytes are indexed only after this lookup), but excluding it
    /// explicitly keeps that invariant local, mirroring the reference
    /// model's per-slot key check at publish time.
    /// PHOENIX_V44_GUEST_RECORD_PARSE: parse a console constant-buffer
    /// descriptor record (32 bytes in a guest heap span) into a host CBV.
    /// Layout (GDK reference, cross-checked in the native reference port oracle's
    /// `guest_descriptor::buffer_words`): dword0 = address low, dword1 =
    /// address high (low 16 bits) | stride (16) << 16, dword2 = record
    /// count (16-byte units), dword3 = 0x0002_403C for constant buffers.
    /// Returns None for any other record shape.
    fn phoenix_guest_record_cbv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let word = |i: usize| u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        if word(3) != 0x0002_403C {
            return None;
        }
        let addr = u64::from(word(0)) | u64::from(word(1) & 0xffff) << 32;
        let size = u64::from(word(2)) * 16;
        if addr == 0 || size == 0 || size > 65536 {
            return None;
        }
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let (resource, offset) = self.translate_gpu_address(device, addr, size).ok()?;
        Some(Descriptor::Cbv {
            resource,
            offset: offset as u64,
            size: size as u32,
        })
    }

    /// PHOENIX_V44_GUEST_RECORD_PARSE: parse a console image SRV record
    /// (T# dwords 0-3 of a 32-byte guest heap record; dwords 4-7 are the
    /// S# sampler quad, ignored here). Layout per the RDNA2 reference
    /// validator in xenora-ref (`texture_sampling.rs`, guide Table 45):
    /// the four dwords pack into a little-endian u128 with the base
    /// address in bits 39:0 (address bits 47:8, so byte address = field
    /// << 8), data format in bits 60:52 (56 = 8_8_8_8_UNORM), width-1 in
    /// bits 77:62, height-1 in bits 93:78, channel select in bits 107:96
    /// (identity = 0xFAC), and type in bits 127:124 (9 = 2D). v1 admits
    /// only the linear RGBA8 2D shape (format code 56 is the sole
    /// Table-45 code in-tree; the ref crate defines no others) and
    /// resolves the resource by guest backing identity (same
    /// device/VA/extent/format) over both `resources` and placed
    /// `phoenix_v16_msaa` entries (wr114 slot100: placed 3840x2160
    /// DXGI28, resolved to the highest handle id like
    /// `phoenix_v79_resolve_placed_texture_base`). Anything else
    /// returns None (learn-only).
    fn phoenix_guest_record_srv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let packed = u128::from_le_bytes(record[0..16].try_into().unwrap());
        let field = |lo: u32, hi: u32| -> u128 {
            (packed >> lo) & ((1u128 << (hi - lo + 1)) - 1)
        };
        if field(124, 127) != 9 || field(52, 60) != 56 {
            return None;
        }
        if field(40, 51) != 0
            || field(61, 61) != 0
            || field(94, 94) != 0
            || field(95, 95) != 1
            || field(96, 107) != 0xFAC
            || field(108, 111) != 0
            || field(116, 120) != 0
            || field(121, 123) != 0
        {
            return None;
        }
        let addr = field(0, 39) << 8;
        if addr == 0 || addr >= 1 << 64 {
            return None;
        }
        let base = addr as u64;
        let width = (field(62, 77) + 1) as u32;
        let height = (field(78, 93) + 1) as u32;
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let resource = self
            .resources
            .values()
            .find(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(base)
                    && r.desc.dimension == ResourceDimension::Texture2D
                    && r.desc.width == u64::from(width)
                    && r.desc.height == height
                    && r.texture_format == Some(TextureFormat::Rgba8Unorm)
            })
            .map(|r| r.handle)
            .or_else(|| {
                // Placed single-sample entries (wr114 slot100): same
                // backing/extent/format identity over
                // `phoenix_v16_msaa`; ambiguity (identical re-placement
                // at one VA) takes the highest handle id, mirroring
                // `phoenix_v79_resolve_placed_texture_base`.
                self.phoenix_v16_msaa
                    .iter()
                    .filter(|(_handle, e)| {
                        e.device == device
                            && e.desc.base == base
                            && !e.desc.depth
                            && e.desc.samples == 1
                            && e.desc.width == width as usize
                            && e.desc.height == height as usize
                            && u32::from_le_bytes(e.desc.clear[..4].try_into().unwrap()) == 28
                    })
                    .max_by_key(|(handle, _)| handle.id)
                    .map(|(handle, _)| *handle)
            })?;
        Some(Descriptor::Srv {
            resource,
            format: TextureFormat::Rgba8Unorm,
            level: 0,
        })
    }

    /// Parse a Xenora-private buffer-SRV guest record (32 bytes) into a
    /// host buffer-view descriptor. This is the exact inverse of
    /// `encode_xenora_buffer_srv_record` in `handles.rs`: dword0 =
    /// resource backing address bits 31:0, dword1 = address bits
    /// 32..48 in bits 0..16 | stride in bits 16..30, dword2 = view
    /// offset (byte offset for codes 0-3; first element for
    /// structured; encoder refuses code 4), dword3 = `PRIVATE_BUFFER_SRV_TAG` **plus**
    /// `format_code << 16` (addition, not OR — see the encoder's
    /// collision analysis; the inverse checks low16 `0x4531` and top
    /// byte `0x58`, then `format_code = ((dword3 >> 16) & 0xFF)
    /// .wrapping_sub(0x42)`), dword4 = byte extent for raw, element
    /// count for the typed kinds,
    /// dword5 = flags (exactly 1 for raw, else 0), dwords 6-7 zero.
    /// Format codes are the `BUFFER_SRV_FORMAT_*` constants in
    /// `handles.rs`: RAW=0, R16_UINT=1, R32_UINT=2, R8_UINT=3,
    /// STRUCTURED=4. This format is Xenora-private, NOT a console V#
    /// record (the console layout in-tree is a marked guess); the guest
    /// only copies these bytes opaquely. The resource is resolved by
    /// guest backing identity (same search style as
    /// `phoenix_guest_record_srv`: same device,
    /// `guest_backing_addr == Some(base)`, Buffer dimension, view
    /// extent within the resource). Fail-closed `None` otherwise.
    fn phoenix_guest_record_buffer_srv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let word = |i: usize| u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        let tag_word = word(3);
        if tag_word & 0xffff != PRIVATE_BUFFER_SRV_TAG & 0xffff || tag_word >> 24 != 0x58 {
            return None;
        }
        let format_code = ((tag_word >> 16) & 0xff).wrapping_sub(0x42);
        if word(6) != 0 || word(7) != 0 {
            return None;
        }
        let is_raw = format_code == BUFFER_SRV_FORMAT_RAW;
        if word(5) != u32::from(is_raw) {
            return None;
        }
        let stride = (word(1) >> 16) & 0x3fff;
        let addr = u64::from(word(0)) | u64::from(word(1) & 0xffff) << 32;
        let offset = u64::from(word(2));
        if addr == 0 || word(4) == 0 {
            return None;
        }
        let element_bytes: u64 = match format_code {
            BUFFER_SRV_FORMAT_RAW | BUFFER_SRV_FORMAT_R32_UINT => 4,
            BUFFER_SRV_FORMAT_R16_UINT => 2,
            BUFFER_SRV_FORMAT_R8_UINT => 1,
            _ => typed_buffer_element_bytes(extended_buffer_format(format_code)?)?,
        };
        if u64::from(stride) != element_bytes || offset % element_bytes != 0 {
            return None;
        }
        // Landed encoder semantics: raw dword4 is a BYTE extent (the
        // descriptor stores 4-byte element counts), typed kinds carry
        // an element count. Structured (code 4) is refused above.
        let (element_count, extent_bytes) = if is_raw {
            if word(4) % 4 != 0 {
                return None;
            }
            (word(4) / 4, u64::from(word(4)))
        } else {
            (
                word(4),
                u64::from(word(4)).checked_mul(element_bytes)?,
            )
        };
        let end = offset.checked_add(extent_bytes)?;
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let resource = self
            .resources
            .values()
            .find(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(addr)
                    && r.desc.dimension == ResourceDimension::Buffer
                    && end <= r.desc.width
            })
            .map(|r| r.handle)?;
        Some(match format_code {
            BUFFER_SRV_FORMAT_RAW => Descriptor::RawBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            BUFFER_SRV_FORMAT_R16_UINT => Descriptor::R16UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            BUFFER_SRV_FORMAT_R8_UINT => Descriptor::R8UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            BUFFER_SRV_FORMAT_R32_UINT => Descriptor::R32UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            _ => Descriptor::TypedBufferSrv {
                format: extended_buffer_format(format_code)?,
                resource,
                _offset: offset,
                _element_count: element_count,
            },
        })
    }

    /// PHOENIX_V44_GUEST_RECORD_PARSE: fill an empty host slot from a
    /// guest-store record when it parses as a console CBV or image SRV.
    /// Returns true when the slot was filled (revision/epoch bumped).
    /// Used on first observation and on unchanged records — a record
    /// learned before its backing resource existed parses only later.
    /// `[PHOENIX-V44-RECORD-UNPARSED]` trace for a resolution failure,
    /// labelled by the remirror branch that failed (`first`, `unchanged`,
    /// or `changed`) so a run distinguishes a first-observation miss from
    /// a changed-record miss. Capped like the other record traces.
    fn phoenix_trace_unparsed(
        heap_id: u32,
        slot: usize,
        record: &[u8; 32],
        branch: &str,
        trace_record: bool,
    ) {
        if trace_record && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static RECORD_FAIL_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if RECORD_FAIL_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                eprintln!(
                    "[PHOENIX-V44-RECORD-UNPARSED] branch={branch} heap={heap_id} slot={slot} record={record:02x?}"
                );
            }
        }
    }

    fn phoenix_try_fill_guest_record(
        &mut self,
        heap_id: u32,
        slot: usize,
        record: &[u8; 32],
        trace_record: bool,
        branch: &str,
    ) -> bool {
        let Some(heap) = self.descriptor_heaps.get(&heap_id) else {
            return false;
        };
        if heap.slots.get(slot).is_some() {
            return false;
        }
        let is_sampler_heap = heap.heap_type == DescriptorHeapType::Sampler;
        let descriptor = self
            .phoenix_guest_record_cbv(record, heap_id)
            .or_else(|| {
                if is_sampler_heap {
                    None
                } else {
                    self.phoenix_guest_record_srv(record, heap_id)
                        .or_else(|| self.phoenix_guest_record_buffer_srv(record, heap_id))
                }
            });
        let Some(descriptor) = descriptor else {
            Self::phoenix_trace_unparsed(heap_id, slot, record, branch, trace_record);
            return false;
        };
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static FILL_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if FILL_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                let kind = match &descriptor {
                    Descriptor::Cbv { .. } => "Cbv",
                    Descriptor::Srv { .. } => "Srv",
                    Descriptor::RawBufferSrv { .. } => "RawBufferSrv",
                    Descriptor::R32UintBufferSrv { .. } => "R32UintBufferSrv",
                    Descriptor::R16UintBufferSrv { .. } => "R16UintBufferSrv",
                    Descriptor::R8UintBufferSrv { .. } => "R8UintBufferSrv",
                    _ => "other",
                };
                eprintln!("[PHOENIX-V44-RECORD-FILLED] heap={heap_id} slot={slot} kind={kind}");
            }
        }
        let Some(heap) = self.descriptor_heaps.get_mut(&heap_id) else {
            return false;
        };
        let _ = heap.slots.set(slot, Some(descriptor));
        heap.revision = heap.revision.saturating_add(1);
        heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
        true
    }
}
