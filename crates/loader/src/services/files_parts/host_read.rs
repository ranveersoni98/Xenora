// Reads from an admitted descriptor or the ordinary synthetic drive. The
// stream branch is a position-independent pread, so it needs neither the
// shared descriptor's file position nor any lock; callers keep the storage
// lock only for the sparse branch, whose pages it guards. Short host reads
// and I/O errors are failures, not zero-filled successes. Guest offsets
// are 64-bit.
fn cxiii_read_exact(
    stream: Option<&std::fs::File>,
    storage: &SparsePageStorage,
    position: u64,
    output: &mut [u8],
) -> std::io::Result<()> {
    cxiii_read_exact_inner(stream, Some(storage), position, output)
}

/// `cxiii_read_exact` with the storage optional: the stream branch never
/// touches sparse pages (a streamed entry holds length only), so stream
/// callers can drop the storage lock — and the reference — entirely.
fn cxiii_read_exact_inner(
    stream: Option<&std::fs::File>,
    storage: Option<&SparsePageStorage>,
    position: u64,
    output: &mut [u8],
) -> std::io::Result<()> {
    if let Some(file) = stream {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            file.read_exact_at(output, position)?;
        }
        #[cfg(not(unix))]
        {
            let mut file = file;
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(position))?;
            std::io::Read::read_exact(&mut file, output)?;
        }
        if std::env::var_os("XENORA_CXIII_STREAM_TRACE").is_some() {
            static LINES: AtomicU64 = AtomicU64::new(0);
            let n = LINES.fetch_add(1, Ordering::Relaxed);
            if n < 512 || n % 1024 == 0 {
                eprintln!(
                    "[phoenix-cxiii] host-read offset={position:#x} bytes={} sequence={n}",
                    output.len()
                );
            }
        }
    } else if let Some(storage) = storage {
        if storage.read_at(position, output) != output.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
    } else {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum CxiiiGuestRead {
    /// Bytes landed directly in the guest span.
    Landed,
    /// Span is not one writable dense region; caller uses its Vec path
    /// (which preserves the old buffer-check ordering exactly).
    NotDense,
}

/// Read `len` bytes at file `position` straight into the guest span at
/// `buffer` when that span is one writable dense region — the guest
/// backing is host memory, so the staging Vec, its zero-fill and the
/// Vec-to-guest copy all disappear. Any other span shape answers
/// `NotDense` without touching guest memory. A read error propagates
/// (a direct landing may already hold the prefix the exact read filled
/// before failing, where the Vec path left the span untouched).
fn cxiii_read_into_guest(
    memory: &GuestMemory,
    buffer: u64,
    len: usize,
    stream: Option<&std::fs::File>,
    storage: Option<&SparsePageStorage>,
    position: u64,
) -> std::io::Result<CxiiiGuestRead> {
    try_guest_read(memory, buffer, len, stream, storage, position)
        .unwrap_or(Ok(CxiiiGuestRead::NotDense))
}

// Offset reads must reject an invalid destination before any host I/O.
// Sequential reads retain their staged read's error precedence above.
fn try_guest_read(
    memory: &GuestMemory,
    buffer: u64,
    len: usize,
    stream: Option<&std::fs::File>,
    storage: Option<&SparsePageStorage>,
    position: u64,
) -> Option<std::io::Result<CxiiiGuestRead>> {
    if len == 0 || buffer == 0 || memory.check_write(buffer, len).is_err() {
        return None;
    }
    let Some((host_base, guest_base, _)) = memory.dense_read_span(buffer, len as u64) else {
        return Some(Ok(CxiiiGuestRead::NotDense));
    };
    // SAFETY: check_write proved `[buffer, +len)` mapped, writable and
    // non-guard, and dense_read_span proved it lies wholly inside one
    // dense region's allocation. No GuestMemory call runs while `dst`
    // is live, so the region cannot move or resize under it.
    let dst = unsafe {
        std::slice::from_raw_parts_mut(
            host_base.cast_mut().add((buffer - guest_base) as usize),
            len,
        )
    };
    Some(cxiii_read_exact_inner(stream, storage, position, dst).map(|()| CxiiiGuestRead::Landed))
}

// PHOENIX_STREAM_BATCH_V1: pin an already admitted file's backing independently
// of the guest handle, and read without disturbing its current file position.
pub(super) struct PhoenixReadSource {
    storage: Arc<Mutex<SparsePageStorage>>,
    stream: Option<std::fs::File>,
    // Admitted length captured at pin time, `Some` exactly when `stream`
    // is. The pread branch bounds-checks against it so that branch takes
    // no storage lock at all; the sparse branch ignores it and keeps
    // checking the live length under the lock.
    stream_len: Option<u64>,
}

impl PhoenixReadSource {
    pub(super) fn is_host_stream(&self) -> bool {
        self.stream.is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn advise(&self, offset: u64, len: usize) -> bool {
        use std::os::fd::AsRawFd;
        let (Some(file), Some(limit)) = (&self.stream, self.stream_len) else {
            return false;
        };
        if len == 0 || offset.checked_add(len as u64).is_none_or(|end| end > limit) {
            return false;
        }
        let Ok(ra_offset) = i64::try_from(offset) else {
            return false;
        };
        let advice = libc::radvisory {
            ra_offset,
            ra_count: len.min(256 * 1024) as i32,
        };
        // SAFETY: the descriptor and input structure live through fcntl.
        // Only read_at determines the guest's bytes and error result.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &advice) == 0 }
    }

    pub(super) fn read_at(&self, offset: u64, output: &mut [u8]) -> std::io::Result<()> {
        let end = offset
            .checked_add(output.len() as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        if let Some(file) = &self.stream {
            // Position-independent pread on the shared descriptor is
            // thread-safe and needs no lock; holding the storage mutex
            // across it serialized every worker sharing this source.
            // A host file truncated after provisioning still fails the
            // exact read, as it did under the lock.
            if let Some(stream_len) = self.stream_len
                && end > stream_len
            {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                return file.read_exact_at(output, offset);
            }
            #[cfg(not(unix))]
            {
                let _ = file;
                return Err(std::io::ErrorKind::Unsupported.into());
            }
        }
        // Sparse branch: the lock stays, and with it the live-length
        // bounds check and page reads, exactly as before.
        let storage = self.storage.lock().expect("synthetic file");
        if end > storage.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if storage.read_at(offset, output) != output.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

pub(super) fn phoenix_pin_read_source(
    state: &ServicesState,
    handle: u64,
) -> std::io::Result<PhoenixReadSource> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return Err(std::io::ErrorKind::NotFound.into());
    };
    if file.directory || file.reparse || file.access & READ == 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let storage = objects
        .files
        .get(&file.path)
        .cloned()
        .ok_or(std::io::ErrorKind::NotFound)?;
    let stream = objects
        .cxiii_streams
        .get(&file.path)
        .map(std::fs::File::try_clone)
        .transpose()?;
    // Brief lock at pin time only (not per read): the snapshot lets the
    // pread branch bounds-check without the storage mutex. A stream's
    // admitted length is fixed at provisioning, so the snapshot matches
    // the live length for every read that does not race a later
    // synthetic-length change on the same storage.
    let stream_len = stream
        .as_ref()
        .map(|_| storage.lock().expect("synthetic file").len());
    Ok(PhoenixReadSource {
        storage,
        stream,
        stream_len,
    })
}

fn storage_used_bytes(storage: &SparsePageStorage) -> usize {
    usize::try_from(storage.len().min(storage.allocated_bytes() as u64)).unwrap_or(usize::MAX)
}

fn storage_write_growth(storage: &SparsePageStorage, position: u64, bytes: &[u8]) -> usize {
    let old_used = storage_used_bytes(storage);
    let new_pages = storage
        .pages
        .len()
        .saturating_add(storage.new_pages_for_write(position, bytes));
    let new_allocated = (new_pages as u64).saturating_mul(SPARSE_PAGE_SIZE as u64);
    let new_len = storage
        .len()
        .max(position.saturating_add(bytes.len() as u64));
    let new_used = usize::try_from(new_len.min(new_allocated)).unwrap_or(usize::MAX);
    new_used.saturating_sub(old_used)
}

fn files_used_bytes(files: &BTreeMap<String, Arc<Mutex<SparsePageStorage>>>) -> usize {
    files
        .values()
        .map(|file| storage_used_bytes(&file.lock().expect("synthetic file")))
        .sum()
}

/// GetDiskFreeSpace answers the confined synthetic volume exactly as
/// documented: the drive's byte budget and the bytes its files hold, in
/// clusters of one 4096-byte sector.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_disk_free_space_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    root_ptr: u64,
    sectors_out: u64,
    bytes_out: u64,
    free_out: u64,
    total_out: u64,
    narrow: bool,
) -> Result<u64, ExitReason> {
    // A null root selects the current drive. An explicit C:\ root keeps its
    // root anchor in both string readers since #1342.
    if root_ptr != 0 {
        let read = if narrow {
            read_guest_path_a
        } else {
            read_guest_path
        };
        match read(memory, root_ptr) {
            Ok(Some(root)) if is_volume_root(&root) => {}
            Ok(Some(_)) => return state.fail(teb, PATH_NOT_FOUND, 0),
            Ok(None) => return state.fail(teb, INVALID_NAME, 0),
            Err(_) => return state.fail(teb, ERROR_NOACCESS, 0),
        }
    }
    let outputs = [sectors_out, bytes_out, free_out, total_out];
    if outputs
        .iter()
        .any(|&at| at == 0 || memory.check_write(at, 4).is_err())
    {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let used = objects.drive_used_bytes();
    const SECTOR_BYTES: usize = 4096;
    let clusters = |bytes: usize| (bytes / SECTOR_BYTES) as u32;
    for (at, value) in outputs.into_iter().zip([
        1,
        SECTOR_BYTES as u32,
        clusters(MAX_BYTES.saturating_sub(used)),
        clusters(MAX_BYTES),
    ]) {
        memory
            .write_u32(at, value)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

#[cfg(test)]
mod phoenix_read_source_tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions, SparsePageStorage};
    use std::sync::mpsc;
    use std::time::Duration;

    const CHUNKS: usize = 8;
    const CHUNK: usize = 64;

    fn chunk_bytes(index: usize) -> [u8; CHUNK] {
        [(index + 11) as u8; CHUNK]
    }

    /// Parallel reads at distinct offsets of one shared source each
    /// return their own bytes: the pread branch must neither serialize
    /// on the storage mutex nor disturb a sibling read's position.
    #[cfg(unix)]
    #[test]
    fn parallel_pread_reads_return_distinct_offsets() {
        let path = std::env::temp_dir().join(format!(
            "xenora-read-source-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let mut content = Vec::new();
        for index in 0..CHUNKS {
            content.extend_from_slice(&chunk_bytes(index));
        }
        // The host range past the admitted length exists on disk; the
        // pin-time bound must still refuse reads that reach into it.
        content.extend_from_slice(&[0xee; CHUNK]);
        let admitted = (CHUNKS * CHUNK) as u64;
        std::fs::write(&path, &content).unwrap();
        let mut storage = SparsePageStorage::default();
        storage.set_len(admitted);
        let source = Arc::new(PhoenixReadSource {
            storage: Arc::new(Mutex::new(storage)),
            stream: Some(std::fs::File::open(&path).unwrap()),
            stream_len: Some(admitted),
        });
        #[cfg(target_os = "macos")]
        {
            assert!(!source.advise(admitted, 1));
            assert!(!source.advise(u64::MAX, 2));
            assert!(!source.advise(0, 0));
            // Filesystems may reject advice. Exact reads below must still work.
            let _ = source.advise(0, CHUNK);
        }

        std::thread::scope(|scope| {
            for index in 0..CHUNKS {
                let source = &source;
                scope.spawn(move || {
                    let expected = chunk_bytes(index);
                    for _ in 0..100 {
                        let mut buf = [0u8; CHUNK];
                        source
                            .read_at(index as u64 * CHUNK as u64, &mut buf)
                            .unwrap();
                        assert_eq!(buf, expected);
                    }
                });
            }
        });

        // The pread branch completes while the storage mutex is held by
        // another thread: it takes no lock, unlike the sparse branch.
        let guard = source.storage.lock().unwrap();
        let (send, recv) = mpsc::channel();
        let worker = {
            let source = Arc::clone(&source);
            std::thread::spawn(move || {
                let mut buf = [0u8; CHUNK];
                let result = source.read_at(0, &mut buf).map(|()| buf);
                let _ = send.send(result);
            })
        };
        let got = recv
            .recv_timeout(Duration::from_secs(10))
            .expect("pread branch blocked on the storage mutex");
        assert_eq!(got.unwrap(), chunk_bytes(0));
        drop(guard);
        worker.join().unwrap();

        // Admitted-length bound and offset overflow keep their errors.
        let mut buf = [0u8; CHUNK];
        let past = source
            .read_at(admitted - CHUNK as u64 / 2, &mut buf)
            .unwrap_err();
        assert_eq!(past.kind(), std::io::ErrorKind::UnexpectedEof);
        let overflow = source.read_at(u64::MAX - 10, &mut buf).unwrap_err();
        assert_eq!(overflow.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// The sparse branch keeps its locked semantics under parallel
    /// reads: distinct offsets still return their own bytes, and the
    /// live-length bound still refuses reads past the end.
    #[test]
    fn parallel_sparse_reads_return_distinct_offsets() {
        let mut storage = SparsePageStorage::default();
        for index in 0..CHUNKS {
            storage
                .write_at(index as u64 * CHUNK as u64, &chunk_bytes(index))
                .unwrap();
        }
        let source = Arc::new(PhoenixReadSource {
            storage: Arc::new(Mutex::new(storage)),
            stream: None,
            stream_len: None,
        });

        std::thread::scope(|scope| {
            for index in 0..CHUNKS {
                let source = &source;
                scope.spawn(move || {
                    let expected = chunk_bytes(index);
                    for _ in 0..100 {
                        let mut buf = [0u8; CHUNK];
                        source
                            .read_at(index as u64 * CHUNK as u64, &mut buf)
                            .unwrap();
                        assert_eq!(buf, expected);
                    }
                });
            }
        });

        let mut buf = [0u8; CHUNK];
        let end = (CHUNKS * CHUNK) as u64;
        source.read_at(end - CHUNK as u64, &mut buf).unwrap();
        assert_eq!(buf, chunk_bytes(CHUNKS - 1));
        let past = source.read_at(end, &mut buf).unwrap_err();
        assert_eq!(past.kind(), std::io::ErrorKind::UnexpectedEof);
        let overflow = source.read_at(u64::MAX - 10, &mut buf).unwrap_err();
        assert_eq!(overflow.kind(), std::io::ErrorKind::InvalidInput);
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "xenora-{tag}-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn chunks_content() -> Vec<u8> {
        let mut content = Vec::new();
        for index in 0..CHUNKS {
            content.extend_from_slice(&chunk_bytes(index));
        }
        content
    }

    /// Two descriptors of one admitted stream read at interleaved
    /// offsets: the pread branch moves neither descriptor's position,
    /// so each read returns its own range, and a short host read is a
    /// failure rather than a partial success.
    #[cfg(unix)]
    #[test]
    fn cxiii_interleaved_handles_read_independent_positions() {
        use std::io::Seek;
        let path = temp_path("cxiii-interleaved");
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        std::fs::write(&path, chunks_content()).unwrap();
        // The sparse entry is ignored on the stream branch.
        let storage = SparsePageStorage::default();
        let first = std::fs::File::open(&path).unwrap();
        let second = first.try_clone().unwrap();
        for (file, index) in [
            (&first, 0usize),
            (&second, CHUNKS - 1),
            (&first, 3),
            (&second, 0),
            (&first, CHUNKS - 1),
            (&second, 5),
        ] {
            let mut buf = [0u8; CHUNK];
            cxiii_read_exact(Some(file), &storage, index as u64 * CHUNK as u64, &mut buf).unwrap();
            assert_eq!(buf, chunk_bytes(index));
        }
        let mut first = first;
        assert_eq!(first.stream_position().unwrap(), 0);
        let mut second = second;
        assert_eq!(second.stream_position().unwrap(), 0);

        let mut buf = [0u8; CHUNK];
        let end = (CHUNKS * CHUNK) as u64;
        let err =
            cxiii_read_exact(Some(&first), &storage, end - CHUNK as u64 / 2, &mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn staged_page_rereads_source_and_never_publishes_a_short_read() {
        let path = temp_path("staged-page");
        let mut writer = std::fs::File::create(&path).unwrap();
        let stream = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut memory = GuestMemory::new();
        for base in [0x10_000, 0x11_000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        let mut scratch = Vec::new();
        let mut back = [0; 4096];
        for byte in [0xab, 0xcd] {
            std::io::Seek::rewind(&mut writer).unwrap();
            std::io::Write::write_all(&mut writer, &[byte; 4096]).unwrap();
            super::stage_stream_chunk(&mut memory, &stream, 0x10_800, 0, 4096, &mut scratch)
                .unwrap();
            assert_eq!(scratch.capacity(), 0);
            memory.read_bytes(0x10_800, &mut back).unwrap();
            assert_eq!(back, [byte; 4096]);
        }
        memory.write_bytes(0x10_800, &[0xee; 4096]).unwrap();
        writer.set_len(4095).unwrap();
        let error =
            super::stage_stream_chunk(&mut memory, &stream, 0x10_800, 0, 4096, &mut scratch)
                .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        memory.read_bytes(0x10_800, &mut back).unwrap();
        assert_eq!(back, [0xee; 4096]);
    }

    /// Dense guest spans are filled in place (sparse and stream alike,
    /// content-equal to the source bytes); a span straddling two
    /// regions reports `NotDense` untouched, and a short stream read
    /// keeps failing with `UnexpectedEof`.
    #[test]
    fn dense_guest_read_lands_and_straddle_reports_not_dense() {
        let path = temp_path("cxiii-dense");
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        std::fs::write(&path, chunks_content()).unwrap();
        let stream = std::fs::File::open(&path).unwrap();

        let mut memory = GuestMemory::new();
        let rw = MemoryPermissions::READ_WRITE;
        memory.map_region(0x10_000, 0x1000, rw).unwrap();
        memory.map_region(0x11_000, 0x1000, rw).unwrap();
        memory.write_bytes(0x10_000, &[0xaa; CHUNK * 2]).unwrap();

        let mut storage = SparsePageStorage::default();
        storage.write_at(0, &chunk_bytes(0)).unwrap();
        storage.write_at(CHUNK as u64, &chunk_bytes(1)).unwrap();
        let landed =
            cxiii_read_into_guest(&memory, 0x10_000, CHUNK, None, Some(&storage), 0).unwrap();
        assert_eq!(landed, CxiiiGuestRead::Landed);
        let mut back = [0u8; CHUNK];
        memory.read_bytes(0x10_000, &mut back).unwrap();
        assert_eq!(back, chunk_bytes(0));

        let landed = cxiii_read_into_guest(
            &memory,
            0x10_000 + CHUNK as u64,
            CHUNK,
            Some(&stream),
            None,
            CHUNK as u64,
        )
        .unwrap();
        assert_eq!(landed, CxiiiGuestRead::Landed);
        memory
            .read_bytes(0x10_000 + CHUNK as u64, &mut back)
            .unwrap();
        assert_eq!(back, chunk_bytes(1));

        memory.write_bytes(0x10_ff0, &[0xbb; 32]).unwrap();
        let landed = cxiii_read_into_guest(&memory, 0x10_ff0, 32, None, Some(&storage), 0).unwrap();
        assert_eq!(landed, CxiiiGuestRead::NotDense);
        let mut straddle = [0u8; 32];
        memory.read_bytes(0x10_ff0, &mut straddle).unwrap();
        assert_eq!(straddle, [0xbb; 32]);

        let end = (CHUNKS * CHUNK) as u64;
        let err = cxiii_read_into_guest(
            &memory,
            0x10_000,
            CHUNK,
            Some(&stream),
            None,
            end - CHUNK as u64 / 2,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}
