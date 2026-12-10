/// The pipe cap of the kernel pipes, so a CRT write plays by the same
/// rules as a `WriteFile` one.
const PIPE_CAP: usize = 16 * 1024 * 1024;

/// The access bits of a kernel file object, as CreateFile takes them.
const FILE_READ: u32 = 0x8000_0000;
const FILE_WRITE: u32 = 0x4000_0000;

fn release_file_handle(drive: &mut ObjectState, handle: Arc<u64>) {
    if let Some(handle) = Arc::into_inner(handle) {
        drive.handles.remove(&handle);
    }
}

/// `_read` of a handle descriptor: the pipe drains, the oldest byte first.
/// An empty pipe with its write end still open cannot block — the guest is
/// the only thread that could fill it — so the read answers what is there,
/// and the end-of-file emptiness is honest only once the write end closes.
fn handle_read(drive: &super::ObjectState, handle: u64, limit: usize) -> Result<Vec<u8>, u32> {
    let found = drive.handles.get(&handle);
    match found {
        Some(GuestObject::Pipe { state, write }) => {
            if *write {
                return Err(EACCES);
            }
            let mut pipe = state.lock().expect("pipe state");
            let mut bytes = Vec::new();
            while bytes.len() < limit {
                let Some(byte) = pipe.buffer.pop_front() else {
                    break;
                };
                bytes.push(byte);
            }
            Ok(bytes)
        }
        Some(GuestObject::File(file)) => {
            use std::sync::atomic::Ordering;
            if file.access & FILE_READ == 0 {
                return Err(EACCES);
            }
            let file_arc = drive.drive_file_arc(file.path()).ok_or(EBADF)?;
            let file_data = file_arc.lock().expect("synthetic file");
            let position = file.position().load(Ordering::Relaxed);
            let available = file_data.len().saturating_sub(position);
            let taken = usize::try_from(available).unwrap_or(usize::MAX).min(limit);
            let mut bytes = vec![0; taken];
            file_data.read_at(position, &mut bytes);
            file.position()
                .store(position + taken as u64, Ordering::Relaxed);
            Ok(bytes)
        }
        _ => Err(EBADF),
    }
}

/// `_write` of one: the pipe fills, within the same cap the kernel applies.
fn handle_write(drive: &mut super::ObjectState, handle: u64, bytes: &[u8]) -> Result<(), u32> {
    match drive.handles.get(&handle) {
        Some(GuestObject::Pipe { state, write }) => {
            if !*write {
                return Err(EACCES);
            }
            let mut pipe = state.lock().expect("pipe state");
            if !pipe.read_open {
                return Err(EPIPE);
            }
            if pipe.buffer.len() + bytes.len() > PIPE_CAP {
                return Err(ENOSPC);
            }
            pipe.buffer.extend(bytes);
            Ok(())
        }
        Some(GuestObject::File(_)) => {
            use std::sync::atomic::Ordering;
            // The object lookup ends before the drive write, which borrows
            // the state again: the path and the position cell are the file's.
            let Some(GuestObject::File(file)) = drive.handles.get(&handle) else {
                return Err(EBADF);
            };
            if file.access & FILE_WRITE == 0 {
                return Err(EACCES);
            }
            let path = file.path().to_owned();
            let cell = std::sync::Arc::clone(file.position());
            let position = cell.load(Ordering::Relaxed);
            if !bytes.is_empty() {
                let written = drive.drive_write(&path, position, bytes).ok_or(EBADF)?;
                if !written {
                    return Err(ENOSPC);
                }
            }
            cell.store(position + bytes.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        _ => Err(EBADF),
    }
}
