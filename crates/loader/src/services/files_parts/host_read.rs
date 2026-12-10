// Reads from an admitted descriptor or the ordinary synthetic drive. The
// object-state mutex serializes host seeks/reads. Short host reads and I/O
// errors are failures, not zero-filled successes. Guest offsets are 64-bit.
fn cxiii_read_exact(
    stream: Option<&std::fs::File>, storage: &SparsePageStorage,
    position: u64, output: &mut [u8],
) -> std::io::Result<()> {
    if let Some(file) = stream {
        let mut file = file;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(position))?;
        std::io::Read::read_exact(&mut file, output)?;
        if std::env::var_os("XENORA_CXIII_STREAM_TRACE").is_some() {
            static LINES: AtomicU64 = AtomicU64::new(0);
            let n = LINES.fetch_add(1, Ordering::Relaxed);
            if n < 512 || n % 1024 == 0 {
                eprintln!("[phoenix-cxiii] host-read offset={position:#x} bytes={} sequence={n}", output.len());
            }
        }
    } else if storage.read_at(position, output) != output.len() {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}


// PHOENIX_STREAM_BATCH_V1: pin an already admitted file's backing independently
// of the guest handle, and read without disturbing its current file position.
pub(super) struct PhoenixReadSource {
    storage: Arc<Mutex<SparsePageStorage>>,
    stream: Option<std::fs::File>,
}

impl PhoenixReadSource {
    pub(super) fn read_at(&self, offset: u64, output: &mut [u8]) -> std::io::Result<()> {
        let storage = self.storage.lock().expect("synthetic file");
        let end = offset.checked_add(output.len() as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        if end > storage.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(file) = &self.stream {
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
        if storage.read_at(offset, output) != output.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

pub(super) fn phoenix_pin_read_source(state: &ServicesState, handle: u64)
    -> std::io::Result<PhoenixReadSource>
{
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&handle) else {
        return Err(std::io::ErrorKind::NotFound.into());
    };
    if file.directory || file.reparse || file.access & READ == 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let storage = objects.files.get(&file.path).cloned()
        .ok_or(std::io::ErrorKind::NotFound)?;
    let stream = objects.cxiii_streams.get(&file.path)
        .map(std::fs::File::try_clone).transpose()?;
    Ok(PhoenixReadSource { storage, stream })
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
