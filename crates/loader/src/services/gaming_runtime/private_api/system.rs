/// Write an opaque handle through `output` (`E_INVALIDARG` on null, as the
/// reference `put` does). Later calls accept and ignore the value.
fn write_opaque_handle(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    handle: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    memory.check_write(output, 8).map_err(fault)?;
    memory.write_u64(output, handle).map_err(fault)?;
    Ok(S_OK)
}

/// System identity getters `(this, size, buffer, &used)`: the reference
/// `put_string` rule — a null or too-small buffer answers
/// `E_NOT_SUFFICIENT_BUFFER`, else text plus NUL and `used` = length + 1.
fn system_put_string(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    text: &str,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let required = text.len() as u64 + 1;
    if args.r8 == 0 || args.rdx < required {
        return Ok(E_NOT_SUFFICIENT_BUFFER);
    }
    memory
        .check_write(args.r8, required as usize)
        .map_err(fault)?;
    memory
        .write_bytes(args.r8, text.as_bytes())
        .and_then(|_| memory.write_bytes(args.r8 + text.len() as u64, &[0]))
        .map_err(fault)?;
    if args.r9 != 0 {
        memory.check_write(args.r9, 8).map_err(fault)?;
        memory.write_u64(args.r9, required).map_err(fault)?;
    }
    Ok(S_OK)
}

/// Analytics info `(this, out)`: a 144-byte record (two 8-byte OS versions,
/// 64-byte family, 64-byte form) in the caller's buffer, whose address is
/// also the return value; null out returns null. OS version is the fixed
/// reference value (10.0.22000.0), family "Xbox", and the form names the
/// console profile (`XENORA_CONSOLE`, default Series X), matching the
/// reference implementations, which report the console name there.
fn analytics_info(
    inner: &Arc<Mutex<Inner>>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !owned(inner, args.rcx) {
        return Ok(E_INVALIDARG);
    }
    let out = args.rdx;
    if out == 0 {
        return Ok(0);
    }
    memory.check_write(out, 144).map_err(fault)?;
    let mut record = [0u8; 144];
    for base in [0usize, 8] {
        record[base..base + 2].copy_from_slice(&10_u16.to_le_bytes());
        record[base + 4..base + 6].copy_from_slice(&22000_u16.to_le_bytes());
    }
    record[16..20].copy_from_slice(b"Xbox");
    // The form field (offset 80) is the console profile name; a PC build
    // would leave it empty, and a title reading it to pick a device flow
    // must not see an empty form on a console profile.
    let console = if std::env::var_os("XENORA_CONSOLE").is_some_and(|v| v == "series-s") {
        "Xbox Series S"
    } else {
        "Xbox Series X"
    };
    record[80..80 + console.len()].copy_from_slice(console.as_bytes());
    memory.write_bytes(out, &record).map_err(fault)?;
    Ok(out)
}

