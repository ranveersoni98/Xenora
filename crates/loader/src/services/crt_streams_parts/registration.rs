/// The option bits the legacy CRT's printf family behaves with: the legacy
/// wide meaning of `%S` and `%C`, three-digit exponents, and the legacy
/// termination rules. The legacy rounding of floating-point conversions is
/// not modelled, so they are refused, as they are for the modern forms
/// without the rounding bit.
const LEGACY_PRINTF_OPTIONS: u64 =
    LEGACY_WIDE_SPECIFIERS | LEGACY_THREE_DIGIT_EXPONENTS | LEGACY_VSPRINTF_NULL_TERMINATION;

/// The legacy stream forms carry no buffer behaviour bits: their options
/// are the wide-specifier and exponent ones only.
const LEGACY_STREAM_PRINTF_OPTIONS: u64 = LEGACY_WIDE_SPECIFIERS | LEGACY_THREE_DIGIT_EXPONENTS;

/// Arguments of a legacy variadic form, read from the calling convention:
/// the positions after the fixed ones, registers first and then the stack,
/// as `Win64Args` extracts them. A floating-point variadic argument reaches
/// its integer slot as well, which is where this reads it.
struct VariadicArguments<'a> {
    args: &'a Win64Args,
    memory: &'a GuestMemory,
    next: usize,
}

impl Source for VariadicArguments<'_> {
    fn argument(&mut self) -> Result<u64, MemoryError> {
        let value = self.args.get(self.next, self.memory)?;
        self.next += 1;
        Ok(value)
    }

    fn string(&mut self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        c_string(self.memory, address, limit as u64)
    }

    fn wide_unit(&mut self, address: u64) -> Result<u16, FormatError> {
        self.memory.read_u16(address).map_err(FormatError::Fault)
    }
}

/// The registry answer of a legacy printf form: the value, with `errno` set
/// when the form failed.
fn printf_answer(
    memory: &mut GuestMemory,
    teb: u64,
    outcome: Outcome<i32>,
) -> Result<u64, ExitReason> {
    match outcome? {
        Ok(value) => Ok(value as u32 as u64),
        Err(Failed(value, errno)) => {
            super::crt::set_errno(memory, teb, errno)?;
            Ok(value as u32 as u64)
        }
    }
}

/// The legacy CRT's printf buffer forms (`msvcrt.dll`). `_vsnprintf`
/// terminates only when the text fits with room, as the legacy contract
/// says, and `_vscprintf` is the size query. `sprintf` is uncounted: the
/// terminator always follows the text, and a short buffer is the guest's
/// own overrun, exactly as on Windows.
/// The legacy CRT's `_iobuf` is 48 bytes on x64, as the mingw-w64 header
/// fixes it: `_ptr` 0, `_cnt` 8, `_base` 16, `_flag` 24, `_file` 28.
pub(super) const LEGACY_FILE_BYTES: u64 = 48;

pub(super) fn register_legacy(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    registry.register(MSVCRT, "_vsnprintf", |args, cpu, memory| {
        let outcome = print_to_buffer(
            memory,
            LEGACY_PRINTF_OPTIONS,
            args.rcx,
            args.rdx,
            args.r8,
            0,
            args.r9,
        );
        printf_answer(memory, cpu.gs_base, outcome)
    });
    registry.register(MSVCRT, "_vscprintf", |args, cpu, memory| {
        let outcome = print_to_buffer(memory, LEGACY_PRINTF_OPTIONS, 0, 0, args.rcx, 0, args.rdx);
        printf_answer(memory, cpu.gs_base, outcome)
    });
    registry.register(MSVCRT, "sprintf", |args, cpu, memory| {
        if args.rcx == 0 || args.rdx == 0 {
            super::crt::set_errno(memory, cpu.gs_base, EINVAL)?;
            return Ok(u64::from(u32::MAX));
        }
        let formatted = {
            let mut source = VariadicArguments {
                args,
                memory,
                next: 2,
            };
            format_with(
                memory,
                LEGACY_PRINTF_OPTIONS,
                args.rdx,
                0,
                &mut source,
                true,
                crt_format::GuestEncoding::Windows1252,
            )?
        };
        let mut text = match formatted {
            Formatted::Invalid => {
                super::crt::set_errno(memory, cpu.gs_base, EINVAL)?;
                return Ok(u64::from(u32::MAX));
            }
            Formatted::EncodingPartial(_) | Formatted::Encoding => {
                super::crt::set_errno(memory, cpu.gs_base, EILSEQ)?;
                return Ok(u64::from(u32::MAX));
            }
            Formatted::EncodingCharacter => {
                super::crt::set_errno(memory, cpu.gs_base, EILSEQ)?;
                return Ok(0);
            }
            Formatted::Text(text) => text,
        };
        let len = text.len() as u32;
        text.push(0);
        memory.write_bytes(args.rcx, &text).map_err(fault)?;
        Ok(u64::from(len))
    });

    // `vfprintf` formats through the argument pointer the caller passes, in
    // the same shape the modern common entry point receives — the Win64
    // `va_list` is that pointer in both CRTs.
    let vfprintf_state = Arc::clone(state);
    registry.register(MSVCRT, "vfprintf", move |args, cpu, memory| {
        let outcome = {
            let mut streams = vfprintf_state.crt_streams();
            let mut drive = vfprintf_state.objects.lock().expect("guest object state");
            streams.print(
                memory,
                &mut drive,
                LEGACY_STREAM_PRINTF_OPTIONS,
                args.rcx,
                args.rdx,
                0,
                args.r8,
            )
        };
        printf_answer(memory, cpu.gs_base, outcome)
    });

    // `fprintf` reads its variadic arguments from the calling convention:
    // the stream and the format take the first two slots, so the arguments
    // start at the third. The formatted text is then written as the modern
    // entry point writes it.
    let fprintf_state = Arc::clone(state);
    registry.register(MSVCRT, "fprintf", move |args, cpu, memory| {
        if args.rcx == 0 || args.rdx == 0 {
            super::crt::set_errno(memory, cpu.gs_base, EINVAL)?;
            return Ok(u64::from(u32::MAX));
        }
        let formatted = {
            let mut source = VariadicArguments {
                args,
                memory,
                next: 2,
            };
            format_with(
                memory,
                LEGACY_STREAM_PRINTF_OPTIONS,
                args.rdx,
                0,
                &mut source,
                false,
                crt_format::GuestEncoding::Windows1252,
            )?
        };
        let text = match formatted {
            Formatted::Invalid => {
                super::crt::set_errno(memory, cpu.gs_base, EINVAL)?;
                return Ok(u64::from(u32::MAX));
            }
            Formatted::EncodingPartial(_) | Formatted::Encoding => {
                super::crt::set_errno(memory, cpu.gs_base, EILSEQ)?;
                return Ok(u64::from(u32::MAX));
            }
            Formatted::EncodingCharacter => {
                super::crt::set_errno(memory, cpu.gs_base, EILSEQ)?;
                return Ok(0);
            }
            Formatted::Text(text) => text,
        };
        let outcome = {
            let mut streams = fprintf_state.crt_streams();
            let mut drive = fprintf_state.objects.lock().expect("guest object state");
            streams.write_formatted(&mut drive, args.rcx, &text)
        };
        printf_answer(memory, cpu.gs_base, outcome)
    });

    // `sscanf` scans the string its first argument names through the
    // variadic pointers the calling convention passes after the format.
    registry.register(MSVCRT, "sscanf", |args, _, memory| {
        if args.rcx == 0 || args.rdx == 0 {
            return Ok(u64::from(u32::MAX));
        }
        let input = crt_scan::scan_input_string(memory, args.rcx)?;
        let format = crt_scan::scan_input_string(memory, args.rdx)?;
        // The scan writes through the same memory the variadic reader
        // reads, so the slots are read first — as many as the format
        // consumes, no more.
        let needed = crt_scan::count_assignments(&format);
        let mut slots = Vec::with_capacity(needed);
        {
            let mut source = VariadicArguments {
                args,
                memory,
                next: 2,
            };
            for _ in 0..needed {
                slots.push(source.argument().map_err(fault)?);
            }
        }
        let mut next_slot = slots.iter();
        let scan = crt_scan::scan(memory, input, &format, || {
            Ok(*next_slot.next().unwrap_or(&0))
        });
        match scan {
            Ok(count) => Ok(count as u32 as u64),
            Err(crt_scan::ScanError::Unsupported) => Err(RUNTIME_LIMIT),
            Err(crt_scan::ScanError::Memory(error)) => Err(fault(error)),
        }
    });
}
