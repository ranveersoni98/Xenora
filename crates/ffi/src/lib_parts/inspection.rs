pub const XENORA_MAX_INSPECT_BYTES: u64 = 256 * 1024 * 1024;

/// Build the read-only inspection report and its status: `XENORA_OK`, `XENORA_PE_ERROR`
/// for a rejected file, or `XENORA_INTERNAL_ERROR` if Xenora's own probe failed.
fn inspection_report(bytes: &[u8]) -> (i32, String) {
    let mut out = String::from("Xenora read-only inspection: nothing in this file was executed.\n");
    let _ = writeln!(out, "file_size: {} bytes", bytes.len());
    let probed = catch_unwind(AssertUnwindSafe(|| {
        probe_pe_bytes(bytes, &ProbeConfig::default())
    }));
    let report = match probed {
        Ok(Ok(report)) => report,
        Ok(Err(e)) => {
            let _ = writeln!(out, "verdict: not a supported PE32+ (x86-64) image: {e}");
            return (XENORA_PE_ERROR, out);
        }
        Err(_) => {
            out.push_str(
                "verdict: inspection failed inside Xenora's static probe. This is a Xenora \
                 defect, not a finding about the file.\n",
            );
            return (XENORA_INTERNAL_ERROR, out);
        }
    };
    let pe = &report.parsed;
    let _ = writeln!(out, "sha256: {}", report.sha256);
    let _ = writeln!(
        out,
        "machine: {:#06x}  image_base: {:#x}  entry_rva: {:#x}  size_of_image: {:#x}",
        pe.machine, pe.image_base, pe.entry_point_rva, pe.size_of_image
    );
    match ParsedPe::parse(bytes) {
        Ok(_) => out.push_str("loader_validation: accepted\n"),
        Err(e) => {
            let _ = writeln!(out, "loader_validation: rejected: {e}");
        }
    }
    let _ = writeln!(out, "\nsections ({}):", pe.sections.len());
    for s in &pe.sections {
        let p = s.permissions;
        let _ = writeln!(
            out,
            "  {:<8} rva {:#010x}  vsize {:#x}  raw {:#x}  {}{}{}",
            s.name,
            s.virtual_address,
            s.virtual_size,
            s.raw_data_size,
            if p.read { 'r' } else { '-' },
            if p.write { 'w' } else { '-' },
            if p.execute { 'x' } else { '-' },
        );
    }
    let missing: Vec<_> = report.imports.iter().filter(|i| !i.is_supported).collect();
    let _ = writeln!(
        out,
        "\nimports: {} total, {} provided by Xenora's standard runtime services, {} not provided",
        report.imports.len(),
        report.imports.len() - missing.len(),
        missing.len()
    );
    for i in &missing {
        let _ = writeln!(out, "  not provided: {}!{}", i.dll, i.symbol);
    }
    let decoded = report.instruction_records.len();
    let unsupported = report
        .instruction_records
        .iter()
        .filter(|r| !r.is_supported_dbt)
        .count();
    let _ = writeln!(
        out,
        "\nstatic disassembly (bounded): {decoded} instructions decoded, {unsupported} not supported by the ARM64 DBT"
    );
    if let Some(first) = &report.first_unsupported_dbt_insn {
        let hex: String = first.bytes.iter().map(|b| format!("{b:02x}")).collect();
        let _ = writeln!(
            out,
            "  first unsupported: rva {:#x}  {}  [{hex}]",
            first.rva, first.mnemonic
        );
    }
    let _ = writeln!(
        out,
        "\nrelocations: {} entries\ntls callbacks: {}",
        report.relocations.total_entries,
        report.tls.callback_targets.len()
    );
    out.push_str(
        "\nInspection is read-only. The experimental runner can attempt execution separately.\n",
    );
    (XENORA_OK, out)
}

/// # Safety
/// `bytes` must be valid for `length` reads; `out_report` must be null or valid
/// for `capacity` writes; `out_required` must be null or valid for one `u64` write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_inspect_executable(
    bytes: *const u8,
    length: u64,
    out_report: *mut std::ffi::c_char,
    capacity: u64,
    out_required: *mut u64,
) -> i32 {
    guarded(|| {
        if bytes.is_null() || out_report.is_null() || out_required.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        if length > XENORA_MAX_INSPECT_BYTES {
            return XENORA_LIMIT_EXCEEDED;
        }
        // SAFETY: non-null, and the caller guarantees `length` readable bytes.
        let input = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
        let (status, text) = inspection_report(input);
        let required = text.len() as u64 + 1;
        // SAFETY: non-null, checked above.
        unsafe { out_required.write(required) };
        if capacity < required {
            return XENORA_BUFFER_TOO_SMALL;
        }
        // SAFETY: `capacity >= required`, checked above.
        unsafe {
            std::ptr::copy_nonoverlapping(text.as_ptr(), out_report.cast::<u8>(), text.len());
            out_report.add(text.len()).write(0);
        }
        status
    })
}

/// Produce the additive versioned static compatibility report as JSON.
///
/// # Safety
/// `bytes` must be valid for `length` reads; `out_report` must be valid for
/// `capacity` writes; `out_required` must be valid for one `u64` write.
/// `XENORA_OK` means a report was produced; its `status` field says
/// whether the PE was accepted or rejected. `XENORA_PE_ERROR` is not returned
/// here because rejection is part of the structured report.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_compat_report_executable(
    bytes: *const u8,
    length: u64,
    out_report: *mut std::ffi::c_char,
    capacity: u64,
    out_required: *mut u64,
) -> i32 {
    guarded(|| {
        if bytes.is_null() || out_report.is_null() || out_required.is_null() {
            return XENORA_INVALID_ARGUMENT;
        }
        if length > XENORA_MAX_INSPECT_BYTES {
            return XENORA_LIMIT_EXCEEDED;
        }
        // SAFETY: non-null, and the caller guarantees `length` readable bytes.
        let input = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
        let (status, text) = match catch_unwind(AssertUnwindSafe(|| compat_report_json(input))) {
            Ok(Ok(json)) => (XENORA_OK, json),
            Ok(Err(err)) => (XENORA_OK, compat_report_error_json(&err.to_string())),
            Err(_) => (
                XENORA_INTERNAL_ERROR,
                compat_report_error_json("Xenora's static compatibility probe failed"),
            ),
        };
        let required = text.len() as u64 + 1;
        // SAFETY: non-null, checked above.
        unsafe { out_required.write(required) };
        if capacity < required {
            return XENORA_BUFFER_TOO_SMALL;
        }
        // SAFETY: `capacity >= required`, checked above.
        unsafe {
            std::ptr::copy_nonoverlapping(text.as_ptr(), out_report.cast::<u8>(), text.len());
            out_report.add(text.len()).write(0);
        }
        status
    })
}
