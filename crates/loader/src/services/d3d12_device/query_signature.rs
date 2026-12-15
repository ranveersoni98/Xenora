// CLXXI: public D3D12 query-heap creation. Query results are not fabricated;
// command-list query execution is outside this creation/lifetime contract.
const CLXXI_QUERY_HEAP_IID: [u8; 16] = [
    0xae, 0x58, 0x96, 0x0d, 0x45, 0xed, 0x9e, 0x46, 0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4,
];
const CLXXI_MAX_QUERIES: u32 = 65536;
const CLXXI_MAX_TOTAL_QUERIES: usize = 262144;

// Phoenix CLXXIX: public ID3D12CommandSignature ABI.
// Supports validated single-command signatures. ExecuteIndirect
// records them verbatim and expands at execution (types 0/1/2/105;
// type 10 mesh records but counted-drops at execution, no mesh
// executor in the V36 path: `dispatch-mesh-no-executor` in
// `graphics/submit_sync.rs`, kept loud and unchanged here).
//
// Multi-argument and root-signature signatures stay refused
// (prologue audit #3, item 1): no layout evidence for them exists
// in-tree. The only kinds with an in-tree record layout are the
// five single terminal actions in `clxxix_command_bytes` (0 draw
// 16B, 1 indexed draw 20B, 2 dispatch 12B, 10 dispatch mesh 12B,
// 105 console dispatch 12B), mirrored in `graphics/recording.rs`
// (`indirect_record_bytes`) and `graphics/submit_sync.rs`.
// Missing evidence, concretely:
//   * kind numbers/names for non-terminal (state-binding)
//     arguments -- vertex/index buffer views, constants, CBV/SRV/
//     UAV descriptors or any other kind preceding the terminal
//     draw/dispatch: no in-tree source maps any kind value other
//     than 0/1/2/10/105, so desktop D3D12 numbering cannot be
//     imported for the Xbox ABI (10 is mesh and 105 is console
//     dispatch here);
//   * each such argument's record size/offset within the stride
//     and the stride rule for a record that mixes state arguments
//     with a terminal action (current code reads only the Type
//     word at `arguments + 0`; `count * 16` below is an overlap
//     guard only, not a parsed per-argument layout);
//   * root-binding semantics for a nonzero root signature
//     (`r8`): which root parameter/register each state argument
//     binds, validation of the root object, and post-call state
//     reset;
//   * storage for a widened signature: `clxxix_signature` is a
//     single `[stride, kind, node]` triple, and recording/
//     execution (`cmd_execute_indirect`, the V36 apply arm) only
//     consume that triple, so admitting count > 1 here alone
//     would create signatures execution cannot expand.
// Until those four items are evidenced in-tree, count != 1 or a
// nonzero root returns UNSUPPORTED and creates nothing.

const CLXXIX_SIGNATURE_IID: [u8; 16] = [
    0x7c, 0x79, 0x6a, 0xc3, 0x80, 0xec, 0x0a, 0x4f, 0x89, 0x85, 0xa7, 0xb2, 0x47, 0x50, 0x82, 0xd1,
];

// CLXXX: observed console dispatch-related signature.
// Preserve its original type; execution semantics are not verified.
const CLXXX_CONSOLE_DISPATCH: u32 = 105;

// CLXXXI: public D3D12 mesh dispatch argument.
const CLXXXI_DISPATCH_MESH: u32 = 10;

fn clxxix_command_bytes(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(16), // DRAW
        1 => Some(20), // DRAW_INDEXED
        2 => Some(12), // DISPATCH
        CLXXX_CONSOLE_DISPATCH => Some(12),
        CLXXXI_DISPATCH_MESH => Some(12),
        _ => None,
    }
}

fn clxxix_validate_signature(stride: u32, count: u32, node: u32, kind: u32) -> Result<(), u64> {
    if count == 0 || !matches!(node, 0 | 1) {
        return Err(INVALID);
    }

    // Multi-argument signatures require additional root-binding
    // validation and execution support.
    if count != 1 {
        return Err(UNSUPPORTED);
    }

    if kind == CLXXX_CONSOLE_DISPATCH {
        if stride != 12 || node != 0 {
            return Err(UNSUPPORTED);
        }

        return Ok(());
    }

    let minimum = clxxix_command_bytes(kind).ok_or(UNSUPPORTED)?;

    if stride < minimum || stride % 4 != 0 {
        return Err(INVALID);
    }

    Ok(())
}

fn clxxix_create_command_signature(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;

    if a.rdx == 0 || a.r9 == 0 || out == 0 {
        return Ok(INVALID);
    }

    let mut o = objects.lock().map_err(|_| FAULT)?;

    let Some(dev) = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device) else {
        return Ok(INVALID);
    };

    let refs = dev.references;

    let mut raw = [0u8; 24];

    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;

    let stride = read32(&raw, 0);
    let count = read32(&raw, 4);
    let arguments = read64(&raw, 8);
    let node = read32(&raw, 16);

    let out_end = out.checked_add(8).ok_or(FAULT)?;

    let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|end| out < end && p < out_end);

    if overlaps(a.rdx, 24) || overlaps(a.r9, 16) {
        return Ok(INVALID);
    }

    if arguments != 0 {
        let argument_bytes = u64::from(count) * 16;

        if overlaps(arguments, argument_bytes) {
            return Ok(INVALID);
        }
    }

    // Never overwrite another live COM object's storage.
    for &ptr in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, ptr).ok_or(FAULT)?;

        if overlaps(ptr, size as u64) {
            return Ok(INVALID);
        }
    }

    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;

    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;

    let iid = read_iid(m, a.r9)?;

    if iid != Some(CLXXIX_SIGNATURE_IID) && iid != Some(UNKNOWN) {
        return Ok(NO_INTERFACE);
    }

    if arguments == 0 || count == 0 {
        return Ok(INVALID);
    }

    // Only single-command signatures with no root signature
    // dependency are currently admitted. Multi-argument and
    // root-bound signatures are refused here (not deferred to
    // execution): their per-argument layout and root binding are
    // not evidenced in-tree (see the header note), so creating
    // the object would admit work execution cannot expand.
    if count != 1 || a.r8 != 0 {
        eprintln!(
            "[CLXXIX] unsupported signature count={count} root={:#x} reason={} missing-evidence=multi-arg-record-layout+root-binding+signature-storage",
            a.r8,
            if count != 1 {
                "multi-argument"
            } else {
                "root-signature-bound"
            },
        );

        return Ok(UNSUPPORTED);
    }

    // Read the active Type field only.
    // The inactive union and ABI padding need not be initialized.
    let kind = m.read_u32(arguments).map_err(ExitReason::MemoryFault)?;

    eprintln!(
        "[CLXXIX] CreateCommandSignature device={:#x} stride={stride} count={count} type={kind} node={node} arguments={arguments:#x} out={out:#x}",
        a.rcx
    );

    if let Err(hr) = clxxix_validate_signature(stride, count, node, kind) {
        eprintln!("[CLXXIX] signature rejected type={kind} stride={stride} hr={hr:#x}");

        return Ok(hr);
    }

    if kind == CLXXXI_DISPATCH_MESH {
        eprintln!(
            "[CLXXXI] admitted DispatchMesh signature stride={stride} count={count} node={node} execution=recorded-counted-drop-at-submit"
        );
    }

    if kind == CLXXX_CONSOLE_DISPATCH {
        eprintln!(
            "[CLXXX] admitted console signature type={kind} stride={stride} node={node} execution=recorded-expanded-as-dispatch-at-submit"
        );
    }

    if refs == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }

    let Some(ptr) = allocate(
        m,
        &mut o,
        Kind::CommandSignature,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };

    o.0.get_mut(&ptr)
        .expect("new command signature")
        .clxxix_signature = Some([stride, kind, node]);

    // Roll back object creation if output publication fails.
    if let Err(error) = m.write_u64(out, ptr) {
        o.0.remove(&ptr);

        o.0.get_mut(&a.rcx).expect("parent device").references -= 1;

        if !m.release_heap_allocation(PROCESS_HEAP, ptr) {
            return Err(FAULT);
        }

        return Err(ExitReason::MemoryFault(error));
    }

    eprintln!(
        "[CLXXIX] command signature created object={ptr:#x} stride={stride} type={kind} execution=recorded-at-execute-indirect"
    );

    Ok(0)
}

fn clxxi_create_query_heap(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.rdx == 0 || a.r8 == 0 {
        return Ok(INVALID);
    }
    let mut o = objects.lock().map_err(|_| FAULT)?;
    if a.r9 != 0 {
        let end = a.r9.checked_add(8).ok_or(FAULT)?;
        let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|stop| a.r9 < stop && p < end);
        if overlaps(a.rdx, 12) || overlaps(a.r8, 16) {
            return Ok(INVALID);
        }
        // Never clear or publish through another live COM object's storage.
        for &p in o.0.keys() {
            let n = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
            if overlaps(p, n as u64) {
                return Ok(INVALID);
            }
        }
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    let Some(dev) = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    let refs = dev.references;
    let iid = read_iid(m, a.r8)?;
    if iid != Some(CLXXI_QUERY_HEAP_IID) && iid != Some(UNKNOWN) {
        return Ok(NO_INTERFACE);
    }
    let mut raw = [0u8; 12];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let desc = [read32(&raw, 0), read32(&raw, 4), read32(&raw, 8)];
    let [ty, count, node] = desc;
    eprintln!(
        "[CLXXI] CreateQueryHeap device={:#x} type={ty} count={count} node={node:#x} out={:#x}",
        a.rcx, a.r9
    );
    if count == 0 || !matches!(node, 0 | 1) {
        return Ok(INVALID);
    }
    // Public heap types: occlusion, timestamps, pipeline statistics.
    if !matches!(ty, 0..=2) {
        return Ok(UNSUPPORTED);
    }
    if count > CLXXI_MAX_QUERIES {
        return Ok(OUT_OF_MEMORY);
    }
    // NULL output is a documented descriptor-validation probe, not creation.
    if a.r9 == 0 {
        return Ok(1);
    }
    let live: usize =
        o.0.values()
            .filter_map(|x| x.clxxi_query_heap)
            .map(|d| d[1] as usize)
            .sum();
    if live
        .checked_add(count as usize)
        .is_none_or(|n| n > CLXXI_MAX_TOTAL_QUERIES)
        || refs == u32::MAX
    {
        return Ok(OUT_OF_MEMORY);
    }
    let Some(p) = allocate(
        m,
        &mut o,
        Kind::QueryHeap,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    // Keep the validated descriptor and reserved logical slots in the COM
    // object. No query is valid/resolved until a real execution path exists.
    o.0.get_mut(&p).expect("new query heap").clxxi_query_heap = Some(desc);
    if let Err(e) = m.write_u64(a.r9, p) {
        o.0.remove(&p);
        o.0.get_mut(&a.rcx).expect("parent device").references -= 1;
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(FAULT);
        }
        return Err(ExitReason::MemoryFault(e));
    }
    eprintln!(
        "[CLXXI] query heap created object={p:#x} type={ty} count={count} execution=unsupported"
    );
    Ok(0)
}

#[cfg(test)]
mod phoenix_clxxi_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_clxxi_query_heap_lifetime() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        m.write_u32(0x10000, 2).unwrap();
        m.write_u32(0x10004, 32).unwrap();
        m.write_u32(0x10008, 1).unwrap();
        m.write_bytes(0x10020, &CLXXI_QUERY_HEAP_IID).unwrap();
        let mut a = Win64Args {
            rcx: dev,
            rdx: 0x10000,
            r8: 0x10020,
            r9: 0x10040,
            rsp: 0,
        };
        let vt = [0x1234u64; 8];
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            0
        );
        let p = m.read_u64(a.r9).unwrap();
        assert_ne!(p, 0);
        {
            let o = objects.lock().unwrap();
            assert!(o.0[&p].kind == Kind::QueryHeap);
            assert_eq!(o.0[&p].clxxi_query_heap, Some([2, 32, 1]));
            assert_eq!(o.0[&p].parent, Some(dev));
            assert_eq!(o.0[&dev].references, 2);
        }
        a.rcx = p;
        a.rdx = 0x10020;
        a.r8 = 0x10060;
        assert_eq!(query(&objects, &a, &mut m).unwrap(), 0);
        assert_eq!(m.read_u64(0x10060).unwrap(), p);
        assert_eq!(release(&objects, &state, &mut m, p).unwrap(), 1);
        assert_eq!(release(&objects, &state, &mut m, p).unwrap(), 0);
        assert!(!objects.lock().unwrap().0.contains_key(&p));
        assert_eq!(objects.lock().unwrap().0[&dev].references, 1);
        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }

    #[test]
    fn phoenix_clxxi_query_heap_validation() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        m.write_bytes(0x10020, &CLXXI_QUERY_HEAP_IID).unwrap();
        let mut a = Win64Args {
            rcx: dev,
            rdx: 0x10000,
            r8: 0x10020,
            r9: 0x10040,
            rsp: 0,
        };
        let vt = [0x1234u64; 8];
        for (ty, count, node, expected) in [
            (0, 0, 1, INVALID),
            (2, 1, 3, INVALID),
            (4, 1, 1, UNSUPPORTED),
            (0, CLXXI_MAX_QUERIES + 1, 1, OUT_OF_MEMORY),
        ] {
            m.write_u32(0x10000, ty).unwrap();
            m.write_u32(0x10004, count).unwrap();
            m.write_u32(0x10008, node).unwrap();
            assert_eq!(
                clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
                expected
            );
            assert_eq!(m.read_u64(a.r9).unwrap(), 0);
        }
        m.write_u32(0x10000, 0).unwrap();
        m.write_u32(0x10004, 8).unwrap();
        m.write_u32(0x10008, 1).unwrap();
        a.r9 = 0;
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            1
        );
        a.r9 = 0x10000;
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            INVALID
        );
        assert_eq!(objects.lock().unwrap().0.len(), 1);
        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }
}

#[cfg(test)]
mod phoenix_clxxv_tests {
    use super::*;

    fn descriptor(format: u32, count: u32, flags: u32, extension: u32) -> [u8; 48] {
        let mut raw = [0u8; 48];

        for (at, value) in [
            (0, format),
            (4, 1),
            (8, 5768),
            (24, count),
            (32, flags),
            (36, extension),
        ] {
            raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }

        raw[40..48].copy_from_slice(&0x20000u64.to_le_bytes());
        raw
    }

    #[test]
    fn phoenix_clxxv_typed_r16_layout() {
        let raw = descriptor(57, 3072, 0, 0);
        assert_eq!(clxxv_parse_r16_srv(&raw), Some((0x20000, 0, 3072)));
        assert!(cxliii_parse_raw_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_raw_layout_preserved() {
        let raw = descriptor(39, 64, 1, 0xffff);
        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x20000, 0, 64)));
        assert!(clxxv_parse_r16_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_reject_invalid_typed_layouts() {
        for raw in [
            descriptor(57, 0, 0, 0),
            descriptor(57, 3072, 1, 0),
            descriptor(57, 3072, 0, 0xffff),
            descriptor(39, 3072, 0, 0),
        ] {
            assert!(clxxv_parse_r16_srv(&raw).is_none());
        }

        let mut raw = descriptor(57, 3072, 0, 0);
        raw[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(clxxv_parse_r16_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_two_byte_element_offset() {
        let mut raw = descriptor(57, 16, 0, 0);
        raw[16..24].copy_from_slice(&3u64.to_le_bytes());

        assert_eq!(clxxv_parse_r16_srv(&raw), Some((0x20000, 6, 16)));
    }
}

#[cfg(test)]
mod phoenix_clxxvi_tests {
    use super::*;

    #[test]
    fn phoenix_clxxvi_contained_typed_view() {
        assert_eq!(
            clxxvi_buffer_relative_offset(0x10000, 65536, 0x12000, 6144, 0, 6144),
            Some(8192)
        );

        assert_eq!(
            clxxvi_buffer_relative_offset(0x10000, 65536, 0x12000, 6144, 6, 32),
            Some(8198)
        );
    }

    /// PHOENIX_V83: the measured pair of raw views over one live placed
    /// buffer. The boot flow created the same 32-element R32 raw view at the
    /// resource base (0x1d1d34de20, extension 0) and again 0x20000 bytes
    /// further into the same allocation (0x1d1d36de20, extension 0x3ff).
    /// Both are windows of the same buffer, so both resolve to a bounded
    /// relative offset; before this, the second one was refused because its
    /// base did not equal the resource base.
    #[test]
    fn phoenix_v83_windowed_raw_view_inside_placed_buffer() {
        const PARENT: u64 = 0x1d1d34de20;
        const CAPACITY: u64 = 0x40000;

        assert_eq!(
            clxxvi_buffer_relative_offset(PARENT, CAPACITY, PARENT, 128, 0, 128),
            Some(0)
        );
        assert_eq!(
            clxxvi_buffer_relative_offset(PARENT, CAPACITY, PARENT + 0x20000, 128, 0, 128),
            Some(0x20000)
        );
        // The same window is still refused when it does not fit the buffer,
        // so widening the resolution did not drop the bound.
        assert_eq!(
            clxxvi_buffer_relative_offset(PARENT, 128, PARENT + 0x20000, 128, 0, 128),
            None
        );
    }

    #[test]
    fn phoenix_clxxvi_reject_invalid_ranges() {
        for args in [
            (0x10000, 65536, 0xffff, 6144, 0, 6144),
            (0x10000, 65536, 0x1f000, 6144, 0, 6144),
            (0x10000, 65536, 0x12000, 6144, 2, 6144),
            (0x10000, 65536, 0x12000, 0, 0, 0),
            (u64::MAX - 16, 65536, u64::MAX - 8, 8, 0, 8),
        ] {
            assert_eq!(
                clxxvi_buffer_relative_offset(args.0, args.1, args.2, args.3, args.4, args.5),
                None
            );
        }
    }
}

#[cfg(test)]
mod phoenix_clxxix_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_clxxix_command_sizes() {
        assert_eq!(clxxix_command_bytes(0), Some(16));
        assert_eq!(clxxix_command_bytes(1), Some(20));
        assert_eq!(clxxix_command_bytes(2), Some(12));
        assert_eq!(clxxix_command_bytes(255), None);
    }

    #[test]
    fn phoenix_clxxix_valid_signatures() {
        assert!(clxxix_validate_signature(16, 1, 0, 0).is_ok());

        assert!(clxxix_validate_signature(20, 1, 0, 1).is_ok());

        assert!(clxxix_validate_signature(16, 1, 0, 2).is_ok());

        assert!(clxxix_validate_signature(12, 1, 1, 2).is_ok());
    }

    #[test]
    fn phoenix_clxxix_invalid_signatures() {
        for (stride, count, node, kind) in [
            (0, 1, 0, 0),
            (12, 1, 0, 0),
            (16, 1, 0, 1),
            (17, 1, 0, 0),
            (16, 0, 0, 0),
            (16, 2, 0, 0),
            (16, 1, 3, 0),
            (16, 1, 0, 255),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, kind).is_err());
        }
    }

    #[test]
    fn phoenix_clxxix_signature_lifecycle() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));

        let mut registry = ImportRegistry::new();

        let objects = register_objects(&mut registry, &state);

        let mut m = GuestMemory::new();

        for base in [0x8000, 0x10000] {
            m.map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }

        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100,).unwrap(),
            0
        );

        let dev = m.read_u64(0x10100).unwrap();

        // D3D12_COMMAND_SIGNATURE_DESC
        m.write_u32(0x10200, 16).unwrap();
        m.write_u32(0x10204, 1).unwrap();
        m.write_u64(0x10208, 0x10300).unwrap();
        m.write_u32(0x10210, 0).unwrap();

        // DRAW
        m.write_u32(0x10300, 0).unwrap();

        m.write_bytes(0x10400, &CLXXIX_SIGNATURE_IID).unwrap();

        m.write_u64(0x8028, 0x10108).unwrap();

        let a = Win64Args {
            rcx: dev,
            rdx: 0x10200,
            r8: 0,
            r9: 0x10400,
            rsp: 0x8000,
        };

        let vt = [0x1234u64; 8];

        assert_eq!(
            clxxix_create_command_signature(&objects, &vt, &a, &mut m).unwrap(),
            0
        );

        let sig = m.read_u64(0x10108).unwrap();

        assert_ne!(sig, 0);

        {
            let o = objects.lock().unwrap();

            assert!(o.0[&sig].kind == Kind::CommandSignature);

            assert_eq!(o.0[&sig].clxxix_signature, Some([16, 0, 0]));

            assert_eq!(o.0[&sig].parent, Some(dev));

            assert_eq!(o.0[&dev].references, 2);
        }

        let dvt = m.read_u64(dev).unwrap();

        let expected = registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, "CreateCommandSignature")
                .unwrap(),
        );

        assert_eq!(m.read_u64(dvt + 41 * 8).unwrap(), expected);

        assert_eq!(release(&objects, &state, &mut m, sig).unwrap(), 0);

        {
            let o = objects.lock().unwrap();

            assert!(!o.0.contains_key(&sig));
            assert_eq!(o.0[&dev].references, 1);
        }

        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }

    /// Prologue audit #3 item 1: multi-argument and root-bound
    /// signatures have no in-tree record layout or root-binding
    /// evidence (see the header note), so creation must refuse
    /// them with UNSUPPORTED, publish nothing, and create no
    /// object -- through the COM entry point, not only the
    /// `clxxix_validate_signature` helper. Item 3 guard: a
    /// single-argument mesh signature (kind 10) is still admitted
    /// and recorded here; its counted drop happens at execution
    /// in `graphics/submit_sync.rs`, unchanged by this refusal.
    #[test]
    fn phoenix_clxxix_multi_arg_and_root_refused_mesh_still_recorded() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));

        let mut registry = ImportRegistry::new();

        let objects = register_objects(&mut registry, &state);

        let mut m = GuestMemory::new();

        for base in [0x8000, 0x10000] {
            m.map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }

        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );

        let dev = m.read_u64(0x10100).unwrap();

        // D3D12_COMMAND_SIGNATURE_DESC, rewritten per case below;
        // the argument array carries two DRAW type words so a
        // count=2 descriptor is well-formed guest memory.
        m.write_u64(0x10208, 0x10300).unwrap();
        m.write_u32(0x10210, 0).unwrap();
        m.write_u32(0x10300, 0).unwrap();
        m.write_u32(0x10310, 0).unwrap();
        m.write_bytes(0x10400, &CLXXIX_SIGNATURE_IID).unwrap();
        m.write_u64(0x8028, 0x10108).unwrap();

        let mut a = Win64Args {
            rcx: dev,
            rdx: 0x10200,
            r8: 0,
            r9: 0x10400,
            rsp: 0x8000,
        };

        let vt = [0x1234u64; 8];

        for (stride, count, root) in [(32, 2, 0), (16, 1, 0x10500)] {
            m.write_u32(0x10200, stride).unwrap();
            m.write_u32(0x10204, count).unwrap();
            a.r8 = root;

            assert_eq!(
                clxxix_create_command_signature(&objects, &vt, &a, &mut m).unwrap(),
                UNSUPPORTED,
                "count={count} root={root:#x} must be refused, not admitted"
            );
            assert_eq!(m.read_u64(0x10108).unwrap(), 0);

            let o = objects.lock().unwrap();

            assert_eq!(o.0.len(), 1, "refusal must create no object");
            assert!(o.0[&dev].kind == Kind::Device);
            assert_eq!(o.0[&dev].references, 1);
        }

        // Mesh kind 10, single argument, no root: still admitted
        // and stored verbatim (execution counted-drops it later).
        m.write_u32(0x10200, 12).unwrap();
        m.write_u32(0x10204, 1).unwrap();
        m.write_u32(0x10300, CLXXXI_DISPATCH_MESH).unwrap();
        a.r8 = 0;

        assert_eq!(
            clxxix_create_command_signature(&objects, &vt, &a, &mut m).unwrap(),
            0
        );

        let sig = m.read_u64(0x10108).unwrap();

        assert_ne!(sig, 0);
        assert_eq!(
            objects.lock().unwrap().0[&sig].clxxix_signature,
            Some([12, CLXXXI_DISPATCH_MESH, 0])
        );

        assert_eq!(release(&objects, &state, &mut m, sig).unwrap(), 0);
        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }
}

#[cfg(test)]
mod phoenix_clxxx_tests {
    use super::*;

    #[test]
    fn phoenix_clxxx_console_signature() {
        assert_eq!(clxxix_command_bytes(CLXXX_CONSOLE_DISPATCH), Some(12));

        assert_eq!(clxxix_validate_signature(12, 1, 0, 105), Ok(()));
    }

    #[test]
    fn phoenix_clxxx_reject_invalid_console_signatures() {
        for (stride, count, node) in [
            (8, 1, 0),
            (16, 1, 0),
            (12, 0, 0),
            (12, 2, 0),
            (12, 1, 1),
            (12, 1, 2),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, 105).is_err());
        }
    }

    #[test]
    fn phoenix_clxxx_standard_signatures_preserved() {
        assert_eq!(clxxix_validate_signature(16, 1, 0, 0), Ok(()));

        assert_eq!(clxxix_validate_signature(20, 1, 0, 1), Ok(()));

        assert_eq!(clxxix_validate_signature(12, 1, 0, 2), Ok(()));

        assert!(clxxix_validate_signature(12, 1, 0, 106).is_err());
    }
}

#[cfg(test)]
mod phoenix_clxxxi_tests {
    use super::*;

    #[test]
    fn phoenix_clxxxi_mesh_argument_size() {
        assert_eq!(clxxix_command_bytes(CLXXXI_DISPATCH_MESH), Some(12));
    }

    #[test]
    fn phoenix_clxxxi_mesh_validation() {
        assert_eq!(clxxix_validate_signature(12, 1, 0, 10), Ok(()));

        assert_eq!(clxxix_validate_signature(16, 1, 0, 10), Ok(()));

        for (stride, count, node) in [
            (0, 1, 0),
            (8, 1, 0),
            (13, 1, 0),
            (12, 0, 0),
            (12, 2, 0),
            (12, 1, 3),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, 10).is_err());
        }
    }

    #[test]
    fn phoenix_clxxxi_previous_contracts() {
        for (stride, kind) in [(16, 0), (20, 1), (12, 2), (12, 105)] {
            assert_eq!(clxxix_validate_signature(stride, 1, 0, kind), Ok(()));
        }
    }
}

