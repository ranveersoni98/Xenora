pub const XENORA_MAX_INSPECT_BYTES: u64 = 256 * 1024 * 1024;

/// Writes a report into a bounded store while always counting its full length.
///
/// The two-call protocol only needs the length when the caller's buffer is too
/// small, so a probe with capacity 1 stores nothing and the report is never
/// materialized in full. A call with enough capacity stores the whole text.
struct BoundedReport {
    stored: Vec<u8>,
    limit: usize,
    total: usize,
}

impl BoundedReport {
    fn new(capacity: u64) -> Self {
        let limit = usize::try_from(capacity.saturating_sub(1)).unwrap_or(usize::MAX);
        Self {
            stored: Vec::new(),
            limit,
            total: 0,
        }
    }
}

impl std::fmt::Write for BoundedReport {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.total = self.total.saturating_add(text.len());
        let room = self.limit.saturating_sub(self.stored.len());
        if room > 0 {
            let take = room.min(text.len());
            self.stored.extend_from_slice(&text.as_bytes()[..take]);
        }
        Ok(())
    }
}

/// Build the read-only inspection report into `out` and return its status:
/// `XENORA_OK`, `XENORA_PE_ERROR` for a rejected file, or `XENORA_INTERNAL_ERROR`
/// if Xenora's own probe failed.
fn inspection_report_into<W: std::fmt::Write>(bytes: &[u8], out: &mut W) -> i32 {
    let _ = writeln!(
        out,
        "Xenora read-only inspection: nothing in this file was executed."
    );
    let _ = writeln!(out, "file_size: {} bytes", bytes.len());
    let probed = catch_unwind(AssertUnwindSafe(|| {
        probe_pe_bytes(bytes, &ProbeConfig::default())
    }));
    let report = match probed {
        Ok(Ok(report)) => report,
        Ok(Err(e)) => {
            let _ = writeln!(out, "verdict: not a supported PE32+ (x86-64) image: {e}");
            return XENORA_PE_ERROR;
        }
        Err(_) => {
            let _ = out.write_str(
                "verdict: inspection failed inside Xenora's static probe. This is a Xenora \
                 defect, not a finding about the file.\n",
            );
            return XENORA_INTERNAL_ERROR;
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
        Ok(_) => {
            let _ = out.write_str("loader_validation: accepted\n");
        }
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
    let _ = out.write_str(
        "\nInspection is read-only. The experimental runner can attempt execution separately.\n",
    );
    XENORA_OK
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
        let mut rendered = BoundedReport::new(capacity);
        let status = inspection_report_into(input, &mut rendered);
        let required = rendered.total as u64 + 1;
        // SAFETY: non-null, checked above.
        unsafe { out_required.write(required) };
        if capacity < required {
            return XENORA_BUFFER_TOO_SMALL;
        }
        debug_assert_eq!(rendered.stored.len(), rendered.total);
        // SAFETY: `capacity >= required`, checked above, and the store holds the whole text.
        unsafe {
            std::ptr::copy_nonoverlapping(
                rendered.stored.as_ptr(),
                out_report.cast::<u8>(),
                rendered.stored.len(),
            );
            out_report.add(rendered.stored.len()).write(0);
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

#[cfg(test)]
mod capacity_probe_tests {
    use super::*;

    #[test]
    fn capacity_probe_counts_the_report_without_storing_it() {
        let mut probe = BoundedReport::new(1);
        let status = inspection_report_into(FIXTURE, &mut probe);
        assert!(matches!(
            status,
            XENORA_OK | XENORA_PE_ERROR | XENORA_INTERNAL_ERROR
        ));
        assert!(probe.total > 0, "the report has a length");
        assert_eq!(
            probe.stored.len(),
            0,
            "a capacity-1 probe must not materialize the report"
        );

        // The same render with the exact capacity stores exactly the counted text.
        let capacity = probe.total as u64 + 1;
        let mut full = BoundedReport::new(capacity);
        assert_eq!(inspection_report_into(FIXTURE, &mut full), status);
        assert_eq!(full.total, probe.total);
        assert_eq!(full.stored.len(), full.total);
    }

    #[test]
    fn ffi_probe_reports_the_exact_required_size_and_writes_nothing() {
        let (mut required, mut sentinel) = (0u64, 0x5a as std::ffi::c_char);
        let status = unsafe {
            xenora_inspect_executable(
                FIXTURE.as_ptr(),
                FIXTURE.len() as u64,
                &mut sentinel,
                1,
                &mut required,
            )
        };
        assert_eq!(status, XENORA_BUFFER_TOO_SMALL);
        assert_eq!(
            sentinel, 0x5a,
            "nothing written when the buffer is too small"
        );

        let mut text = vec![0 as std::ffi::c_char; required as usize];
        let status = unsafe {
            xenora_inspect_executable(
                FIXTURE.as_ptr(),
                FIXTURE.len() as u64,
                text.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        let text = unsafe { std::ffi::CStr::from_ptr(text.as_ptr()) }
            .to_str()
            .unwrap();
        assert_eq!(text.len() as u64 + 1, required);
        assert!(matches!(
            status,
            XENORA_OK | XENORA_PE_ERROR | XENORA_INTERNAL_ERROR
        ));
    }
}
