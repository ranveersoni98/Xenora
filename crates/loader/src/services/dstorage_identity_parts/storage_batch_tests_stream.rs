#[test]
fn phoenix_v2_large_queue_metadata() {
    let state = Arc::new(super::super::ServicesState::new(Arc::new(
        super::super::MockClock::new(0),
    )));
    let mut reg = ImportRegistry::new();
    register_impl(&mut reg, true, state);
    let mut m = GuestMemory::new();
    let p = m.map_heap_allocation(PROCESS_HEAP, 256 * 1024).unwrap();
    let run = |m: &mut GuestMemory, dll: &str, name: &str, args: [u64; 4]| {
        let b = reg.binding(dll, name).unwrap();
        (b.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: p + 0x500,
            },
            &mut CpuState::new(0, 0),
            m,
        )
    };
    m.write_bytes(p, &UNKNOWN).unwrap();
    assert_eq!(
        run(&mut m, DLL, "DStorageGetFactory", [p, p + 64, 0, 0]),
        Ok(0)
    );
    let f = m.read_u64(p + 64).unwrap();
    let mut desc = [0u8; 32];
    desc[..8].copy_from_slice(&1u64.to_le_bytes());
    desc[8..10].copy_from_slice(&4159u16.to_le_bytes());
    desc[24] = 1; // explicit submit until an enqueue needs room
    m.write_bytes(p + 128, &desc).unwrap();
    assert_eq!(
        run(&mut m, PRIVATE, "FactorySlot10", [f, p + 128, p, p + 80]),
        Ok(0)
    );
    let queue = m.read_u64(p + 80).unwrap();
    let mut req = [0u8; 72];
    for (at, v) in [
        (0, 1u64 << 22),
        (8, p + 0x20000),
        (32, p + 0x10000),
        (56, 7),
    ] {
        req[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    req[24..28].copy_from_slice(&65536u32.to_le_bytes());
    req[48..52].copy_from_slice(&65536u32.to_le_bytes());
    m.write_bytes(p + 0x180, &req).unwrap();
    m.write_u32(p + 0x10000, 0x12345678).unwrap();
    // Usable capacity is capacity-1 (4158 of 4159): the next enqueue
    // below drains the pending queue before accepting its command.
    for _ in 0..4158 {
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueRequest",
                [queue, p + 0x180, 0, 0]
            ),
            Ok(0)
        );
    }
    assert_eq!(m.read_u32(p + 0x20000).unwrap(), 0);
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "QueueEnqueueRequest",
            [queue, p + 0x180, 0, 0]
        ),
        Ok(0)
    );
    assert_eq!(m.read_u32(p + 0x20000).unwrap(), 0x12345678);
    m.write_u32(p + 0x20000, 0).unwrap();
    assert_eq!(
        run(&mut m, PRIVATE, "QueueCancel", [queue, u64::MAX, 7, 0]),
        Ok(0)
    );
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "QueueEnqueueRequest",
            [queue, p + 0x180, 0, 0]
        ),
        Ok(0)
    );
    assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    assert_eq!(m.read_u32(p + 0x20000).unwrap(), 0x12345678);
    assert_eq!(
        run(&mut m, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
        Ok(0)
    );
}

#[cfg(unix)]
#[test]
fn phoenix_stream_batch_file_and_zlib() {
    check_file_batch(phoenix_storage_batch::FileWorkerConfig::Inline);
}

#[cfg(unix)]
#[test]
fn phoenix_stream_parallel_file_and_zlib() {
    check_file_batch(phoenix_storage_batch::FileWorkerConfig::Parallel(2));
}

#[cfg(unix)]
#[test]
fn phoenix_stream_group_size_pool_handles_truncated_file_and_zlib() {
    check_file_batch(phoenix_storage_batch::FileWorkerConfig::Parallel(16));
}

#[cfg(unix)]
fn check_file_batch(config: phoenix_storage_batch::FileWorkerConfig) {
    let state = Arc::new(super::super::ServicesState::new(Arc::new(
        super::super::MockClock::new(0),
    )));
    let mut reg = ImportRegistry::new();
    register_configured(&mut reg, true, Arc::clone(&state), config);
    let mut m = GuestMemory::new();
    let scratch = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let run = |m: &mut GuestMemory, dll: &str, name: &str, args: [u64; 4]| {
        let b = reg.binding(dll, name).unwrap();
        (b.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: scratch + 0x500,
            },
            &mut CpuState::new(0, 0),
            m,
        )
    };
    let plain = b"asset-stream";
    let alternate = b"final-stream";
    let packed = crate::zlib::compress_zlib_stored(plain);
    let name = format!(
        "phoenix-stream-{}-{:?}.rpf",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')'], "");
    let path = std::env::temp_dir().join(name);
    let mut bytes = plain.to_vec();
    bytes.extend_from_slice(&packed);
    let alternate_offset = bytes.len() as u64;
    bytes.extend_from_slice(alternate);
    let live_length = bytes.len() as u64;
    // The pinned range remains valid against the file's admitted length.
    // Truncate the backing before submitting to exercise an actual short read.
    bytes.resize(bytes.len() + 32, 0);
    let mut host = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut host, &bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    state.provision_asset_stream("fixture.bin", file).unwrap();
    m.write_bytes(scratch, &UNKNOWN).unwrap();
    assert_eq!(
        run(
            &mut m,
            DLL,
            "DStorageGetFactory",
            [scratch, scratch + 0x40, 0, 0]
        ),
        Ok(0)
    );
    let factory = m.read_u64(scratch + 0x40).unwrap();
    let path: Vec<u8> = "fixture.bin"
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    m.write_bytes(scratch + 0x80, &path).unwrap();
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "FactorySlot4",
            [factory, scratch + 0x80, scratch, scratch + 0x48]
        ),
        Ok(0)
    );
    let file = m.read_u64(scratch + 0x48).unwrap();
    let mut desc = [0u8; 32];
    desc[8..10].copy_from_slice(&8u16.to_le_bytes());
    desc[24] = 1;
    m.write_bytes(scratch + 0x100, &desc).unwrap();
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "FactorySlot10",
            [factory, scratch + 0x100, scratch, scratch + 0x50]
        ),
        Ok(0)
    );
    let queue = m.read_u64(scratch + 0x50).unwrap();
    let revoked = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let target = |index: u64| scratch + 0x300 + index * 32;
    let requests = [
        (1, plain.len() as u64, packed.len(), target(0)),
        (0, live_length - 2, plain.len(), target(1)),
        (0, 0, plain.len(), target(2)),
        (1, 0, plain.len(), target(3)),
        (1, plain.len() as u64, packed.len(), target(4)),
        (0, alternate_offset, alternate.len(), target(4)),
        (0, 0, plain.len(), revoked),
    ];
    for (options, offset, input_len, destination) in requests {
        m.write_bytes(destination, b"unchanged!!!").unwrap();
        let mut request = [0u8; 72];
        for (at, value) in [(0, options), (8, destination), (32, file), (40, offset)] {
            request[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        request[24..28].copy_from_slice(&(plain.len() as u32).to_le_bytes());
        request[48..52].copy_from_slice(&(input_len as u32).to_le_bytes());
        m.write_bytes(scratch + 0x180, &request).unwrap();
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueRequest",
                [queue, scratch + 0x180, 0, 0]
            ),
            Ok(0)
        );
    }
    assert!(m.release_heap_allocation(PROCESS_HEAP, revoked));
    host.set_len(live_length).unwrap();
    assert_eq!(m.write_fault, None);
    // Each transfer retains the file even when the guest releases its handle.
    assert_eq!(run(&mut m, PRIVATE, "FileRelease", [file, 0, 0, 0]), Ok(0));
    assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    let outputs = [plain, b"unchanged!!!", plain, b"unchanged!!!", alternate];
    for (index, expected) in outputs.iter().enumerate() {
        let mut actual = [0; 12];
        m.read_bytes(target(index as u64), &mut actual).unwrap();
        assert_eq!(&actual, *expected);
    }
    assert_eq!(m.write_fault, None);

    // A failed command in an earlier submit is reported to one marker only.
    m.write_u64(scratch + 0x500 + 40, scratch + 0x58).unwrap();
    assert_eq!(
        run(&mut m, PRIVATE, "FactorySlot5", [factory, 2, 0, scratch]),
        Ok(0)
    );
    let status = m.read_u64(scratch + 0x58).unwrap();
    // FileRelease invalidated the handle. This request must not stop the
    // queue or overwrite the first error retained from the previous submit.
    m.write_u64(scratch + 0x180 + 8, target(1)).unwrap();
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "QueueEnqueueRequest",
            [queue, scratch + 0x180, 0, 0]
        ),
        Ok(0)
    );
    let event = Arc::new(Mutex::new(super::super::events::Waitable::Event {
        manual_reset: true,
        signaled: false,
        pending: 0,
        pulse_epoch: 0,
    }));
    state.objects.lock().unwrap().handles.insert(
        0xfffc,
        super::super::GuestObject::Waitable {
            state: Arc::clone(&event),
            access: super::super::events::EVENT_MODIFY_STATE,
        },
    );
    assert_eq!(
        run(&mut m, PRIVATE, "QueueSetEvent", [queue, 0xfffc, 0, 0]),
        Ok(0)
    );
    for index in 0..2 {
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueStatus",
                [queue, status, index, 0]
            ),
            Ok(0)
        );
        // A young poll observes pending work without executing it.
        assert_eq!(
            run(&mut m, PRIVATE, "StatusIsComplete", [status, index, 0, 0]),
            Ok(0)
        );
        assert_eq!(
            run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]),
            Ok(0)
        );
        // Submission publishes the marker and its preceding work.
        assert_eq!(
            run(&mut m, PRIVATE, "StatusIsComplete", [status, index, 0, 0]),
            Ok(1)
        );
    }
    assert_eq!(run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]), Ok(0));
    assert!(matches!(
        &*event.lock().unwrap(),
        super::super::events::Waitable::Event { signaled: true, .. }
    ));
    // First failure in queue order is the truncated file read above
    // (host shortened after enqueue): ERROR_HANDLE_EOF shape, not
    // generic FAIL. The released-handle copy behind it must not
    // overwrite it, and the clean marker reports success.
    for (index, expected) in [(0, 0x80070026), (1, 0)] {
        assert_eq!(
            run(&mut m, PRIVATE, "StatusIsComplete", [status, index, 0, 0]),
            Ok(1)
        );
        assert_eq!(
            run(&mut m, PRIVATE, "StatusGetHResult", [status, index, 0, 0]),
            Ok(expected)
        );
    }
    assert_eq!(
        run(&mut m, PRIVATE, "StatusRelease", [status, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        run(&mut m, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
        Ok(0)
    );
}

/// Cohort cap interaction: with a 2-worker cohort and six plain
/// file copies ahead of one status marker, copies past the second
/// can only start after a worker slot frees (prime-after-release
/// in the drain loop), and the marker behind all six must still
/// publish — completions beyond the cohort cap are not stranded
/// behind it, and the guest poll then observes the completion.
#[cfg(unix)]
#[test]
fn phoenix_stream_parallel_beyond_cohort_marker_publishes() {
    check_stream_marker(2);
}

#[cfg(unix)]
#[test]
fn phoenix_stream_grouped_plain_marker_publishes() {
    check_stream_marker(16);
}

#[cfg(unix)]
fn check_stream_marker(workers: usize) {
    let state = Arc::new(super::super::ServicesState::new(Arc::new(
        super::super::MockClock::new(0),
    )));
    let mut reg = ImportRegistry::new();
    register_configured(
        &mut reg,
        true,
        Arc::clone(&state),
        phoenix_storage_batch::FileWorkerConfig::Parallel(workers),
    );
    let mut m = GuestMemory::new();
    let scratch = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let run = |m: &mut GuestMemory, dll: &str, name: &str, args: [u64; 4]| {
        let b = reg.binding(dll, name).unwrap();
        (b.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: scratch + 0x500,
            },
            &mut CpuState::new(0, 0),
            m,
        )
    };
    let chunks: Vec<[u8; 8]> = (0..6u8)
        .map(|index| {
            let text = format!("chunk-{index:02}");
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&text.as_bytes()[..8]);
            chunk
        })
        .collect();
    let mut bytes = Vec::new();
    for chunk in &chunks {
        bytes.extend_from_slice(chunk);
    }
    let name = format!("phoenix-stream-beyondcohort-{}-{workers}.rpf", std::process::id());
    let path = std::env::temp_dir().join(name);
    let mut host = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut host, &bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    state.provision_asset_stream("fixture.bin", file).unwrap();
    m.write_bytes(scratch, &UNKNOWN).unwrap();
    assert_eq!(
        run(
            &mut m,
            DLL,
            "DStorageGetFactory",
            [scratch, scratch + 0x40, 0, 0]
        ),
        Ok(0)
    );
    let factory = m.read_u64(scratch + 0x40).unwrap();
    let path: Vec<u8> = "fixture.bin"
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    m.write_bytes(scratch + 0x80, &path).unwrap();
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "FactorySlot4",
            [factory, scratch + 0x80, scratch, scratch + 0x48]
        ),
        Ok(0)
    );
    let file = m.read_u64(scratch + 0x48).unwrap();
    let mut desc = [0u8; 32];
    desc[8..10].copy_from_slice(&16u16.to_le_bytes());
    desc[24] = 1;
    m.write_bytes(scratch + 0x100, &desc).unwrap();
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "FactorySlot10",
            [factory, scratch + 0x100, scratch, scratch + 0x50]
        ),
        Ok(0)
    );
    let queue = m.read_u64(scratch + 0x50).unwrap();
    m.write_u64(scratch + 0x500 + 40, scratch + 0x58).unwrap();
    assert_eq!(
        run(&mut m, PRIVATE, "FactorySlot5", [factory, 2, 0, scratch]),
        Ok(0)
    );
    let status = m.read_u64(scratch + 0x58).unwrap();
    let target = |index: u64| scratch + 0x300 + index * 16;
    for index in 0..6u64 {
        let mut request = [0u8; 72];
        for (at, value) in [(8, target(index)), (32, file), (40, index * 8)] {
            request[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        request[24..28].copy_from_slice(&8u32.to_le_bytes());
        request[48..52].copy_from_slice(&8u32.to_le_bytes());
        m.write_bytes(scratch + 0x180, &request).unwrap();
        assert_eq!(
            run(
                &mut m,
                PRIVATE,
                "QueueEnqueueRequest",
                [queue, scratch + 0x180, 0, 0]
            ),
            Ok(0)
        );
    }
    assert_eq!(
        run(
            &mut m,
            PRIVATE,
            "QueueEnqueueStatus",
            [queue, status, 0, 0]
        ),
        Ok(0)
    );
    for index in 0..6u64 {
        assert_eq!(m.read_u64(target(index)).unwrap(), 0);
    }
    assert_eq!(
        run(&mut m, PRIVATE, "QueueSubmit", [queue, 0, 0, 0]),
        Ok(0)
    );
    for (index, expected) in chunks.iter().enumerate() {
        let mut actual = [0u8; 8];
        m.read_bytes(target(index as u64), &mut actual).unwrap();
        assert_eq!(&actual, expected);
    }
    assert_eq!(
        state
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        6
    );
    assert_eq!(
        state
            .storage_failed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        run(&mut m, PRIVATE, "StatusIsComplete", [status, 0, 0, 0]),
        Ok(1)
    );
    assert_eq!(
        run(&mut m, PRIVATE, "StatusGetHResult", [status, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        run(&mut m, PRIVATE, "StatusRelease", [status, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        run(&mut m, PRIVATE, "QueueRelease", [queue, 0, 0, 0]),
        Ok(0)
    );
}
