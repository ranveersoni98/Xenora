/// Opaque synthesizer/stream handle values. They are never dereferenced by
/// Xenora; every later speech call accepts and ignores them.
const SPEECH_SYNTHESIZER: u64 = 0x51_0001;
const SPEECH_STREAM: u64 = 0x51_0002;
/// The one silent stream: a 16 kHz mono 16-bit WAVE header with no samples.
const SPEECH_SILENCE: [u8; 44] = [
    b'R', b'I', b'F', b'F', 0x24, 0, 0, 0, b'W', b'A', b'V', b'E', b'f', b'm', b't', b' ', 0x10, 0,
    0, 0, 1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0x00, 0x7d, 0, 0, 2, 0, 16, 0, b'd', b'a', b't', b'a', 0,
    0, 0, 0,
];

/// Speech enumerate-voices: no voice is installed, so the callback never
/// runs (reference offline model); the call itself answers `S_OK`.
fn speech_enumerate_voices(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Speech create-synthesizer / create-stream: write the opaque handle.
/// Synthesizer creation takes `(this, &out)`; stream creation takes
/// `(this, synthesizer, text, &out)` — the out argument position differs.
fn speech_write_handle(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    handle: u64,
    out_in_r9: bool,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let output = if out_in_r9 { args.r9 } else { args.rdx };
    if output == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(output, 8).map_err(fault)?;
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

/// Speech close / set-voice calls: accepted and ignored.
fn speech_accept(inner: &Arc<Mutex<Inner>>, args: &Win64Args) -> u64 {
    if owned(inner, args.rcx) {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Speech stream size: the silent WAVE length.
fn speech_stream_size(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if args.r8 == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(args.r8, 8).map_err(fault)?;
    memory
        .write_u64(args.r8, SPEECH_SILENCE.len() as u64)
        .map_err(fault)?;
    Ok(S_OK)
}

/// Speech stream data: copy the silent WAVE when the buffer fits, else the
/// insufficient-buffer error. `used` (5th arg) receives the byte count.
fn speech_stream_data(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let size = args.r8 as usize;
    let buffer = args.r9;
    if buffer == 0 || size < SPEECH_SILENCE.len() {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory.write_bytes(buffer, &SPEECH_SILENCE).map_err(fault)?;
    let used = args.get(4, memory).map_err(fault)?;
    if used != 0 {
        memory.check_write(used, 8).map_err(fault)?;
        memory
            .write_u64(used, SPEECH_SILENCE.len() as u64)
            .map_err(fault)?;
    }
    Ok(S_OK)
}

