/// The bytes of a wide mode string, ASCII like the narrow one.
fn wide_ascii(memory: &GuestMemory, address: u64, limit: u64) -> Result<Vec<u8>, MemoryError> {
    let mut units = Vec::new();
    for index in 0..limit {
        let unit = memory.read_u16(address + index * 2)?;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    if !units.iter().all(|&unit| unit < 0x80) {
        return Err(MemoryError::UnmappedAddress(0));
    }
    Ok(units.iter().map(|&unit| unit as u8).collect())
}

pub(super) fn c_string(
    memory: &GuestMemory,
    address: u64,
    limit: u64,
) -> Result<Vec<u8>, MemoryError> {
    let mut bytes = Vec::new();
    for offset in 0..limit {
        let at = address.checked_add(offset).ok_or(MemoryError::Overflow)?;
        match memory.read_u8(at)? {
            0 => break,
            byte => bytes.push(byte),
        }
    }
    Ok(bytes)
}

/// Arguments from the guest's `va_list`: one 8-byte slot each, in order.
struct VaList<'a> {
    memory: &'a GuestMemory,
    next: u64,
}

impl Source for VaList<'_> {
    fn argument(&mut self) -> Result<u64, MemoryError> {
        let slot = self.memory.read_u64(self.next)?;
        self.next = self.next.checked_add(8).ok_or(MemoryError::Overflow)?;
        Ok(slot)
    }

    fn string(&mut self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        c_string(self.memory, address, limit as u64)
    }

    fn wide_unit(&mut self, address: u64) -> Result<u16, FormatError> {
        self.memory.read_u16(address).map_err(FormatError::Fault)
    }
}

/// What one format string and its arguments make.
enum Formatted {
    Text(Vec<u8>),
    Encoding,
    EncodingPartial(Vec<u8>),
    EncodingCharacter,
    /// The format itself is invalid: `%n` or a character that has no meaning
    /// as a type. Windows calls the invalid parameter handler; each caller
    /// says what it does when execution continues.
    Invalid,
}

/// Reads the format string and formats it with the arguments at `arguments`,
/// or explains why not. Shared by the stream and the buffer forms.
fn formatted(
    memory: &GuestMemory,
    options: u64,
    format: u64,
    locale: u64,
    arguments: u64,
    buffer_options: bool,
) -> Result<Formatted, ExitReason> {
    formatted_with_encoding(
        memory,
        options,
        format,
        locale,
        arguments,
        buffer_options,
        crt_format::GuestEncoding::Windows1252,
    )
}

fn formatted_with_encoding(
    memory: &GuestMemory,
    options: u64,
    format: u64,
    locale: u64,
    arguments: u64,
    buffer_options: bool,
    encoding: crt_format::GuestEncoding,
) -> Result<Formatted, ExitReason> {
    let mut source = VaList {
        memory,
        next: arguments,
    };
    format_with(
        memory,
        options,
        format,
        locale,
        &mut source,
        buffer_options,
        encoding,
    )
}

// Opt-in diagnostics only. Do not log guest strings, arguments or pointers.
fn lxxxv_narrow_format_limit(
    reason: &str,
    options: u64,
    known: u64,
    locale: u64,
    buffer_options: bool,
) -> ExitReason {
    if std::env::var_os("XENORA_CRT_FORMAT_TRACE").is_some() {
        eprintln!(
            "[narrow-format] reason={reason} options={options:#x} unknown={:#x} locale_present={} buffer_form={buffer_options}",
            options & !known,
            locale != 0,
        );
    }
    RUNTIME_LIMIT
}

/// [`formatted`] with the argument source the caller supplies: the legacy
/// variadic forms read their arguments from the calling convention rather
/// than a `va_list` in memory.
fn format_with(
    memory: &GuestMemory,
    options: u64,
    format: u64,
    locale: u64,
    source: &mut dyn Source,
    buffer_options: bool,
    encoding: crt_format::GuestEncoding,
) -> Result<Formatted, ExitReason> {
    // The behaviour bits belong to the buffer forms; passing them to a
    // stream form stops the guest, as an unknown bit does.
    let known = if buffer_options {
        KNOWN_OPTIONS
    } else {
        KNOWN_OPTIONS & !(LEGACY_VSPRINTF_NULL_TERMINATION | STANDARD_SNPRINTF_BEHAVIOR)
    };
    if options & !known != 0 || locale != 0 {
        let reason = if options & !known != 0 {
            "unsupported-options"
        } else {
            "unsupported-locale"
        };
        return Err(lxxxv_narrow_format_limit(
            reason,
            options,
            known,
            locale,
            buffer_options,
        ));
    }
    let template = c_string(memory, format, MAX_TRANSFER + 1).map_err(fault)?;
    if template.len() as u64 > MAX_TRANSFER {
        return Err(lxxxv_narrow_format_limit(
            "format-string-limit",
            options,
            known,
            locale,
            buffer_options,
        ));
    }
    let floats = Floats {
        three_digit_exponents: options & LEGACY_THREE_DIGIT_EXPONENTS != 0,
        standard_rounding: options & STANDARD_ROUNDING != 0,
    };
    match crt_format::format_with_encoding(&template, source, floats, encoding) {
        Ok(text) => Ok(Formatted::Text(text)),
        Err(FormatError::Invalid) => Ok(Formatted::Invalid),
        Err(FormatError::Encoding) => Ok(Formatted::Encoding),
        Err(FormatError::EncodingPartial(bytes)) => Ok(Formatted::EncodingPartial(bytes)),
        Err(FormatError::EncodingCharacter) => Ok(Formatted::EncodingCharacter),
        Err(FormatError::Unsupported) => Err(lxxxv_narrow_format_limit(
            "formatter-unsupported",
            options,
            known,
            locale,
            buffer_options,
        )),
        Err(FormatError::TooLong) => Err(lxxxv_narrow_format_limit(
            "formatter-output-limit",
            options,
            known,
            locale,
            buffer_options,
        )),
        Err(FormatError::Fault(error)) => Err(fault(error)),
    }
}

/// `__stdio_common_vsprintf` (#466). Which result and termination rules the
/// option bits select is in the comment at [`STANDARD_SNPRINTF_BEHAVIOR`];
/// the rules themselves are from Microsoft's `snprintf` and `_snprintf`
/// pages:
///
/// - Standard: the result is always the length the text would have, and a
///   terminator is written whenever `count` is not zero, even when the text
///   does not fit. A null buffer with a zero count is the documented size
///   query and writes nothing.
/// - Legacy: an exact fit returns the length without writing a terminator.
///   Truncation returns -1. Both forms support a size query with a null
///   buffer and zero count.
///
/// A null buffer with a nonzero count is an invalid parameter in both. The
/// writes never leave `[buffer, buffer + count)`. A fault inside the buffer
/// stops the guest.
#[allow(clippy::too_many_arguments)]
/// The wide va_list: argument slots as the narrow one reads them, wide
/// strings as units and narrow strings as bytes.
struct WideVaList<'a> {
    memory: &'a GuestMemory,
    next: u64,
}

impl super::crt_wformat::WideSource for WideVaList<'_> {
    fn argument(&mut self) -> Result<u64, MemoryError> {
        let value = self.memory.read_u64(self.next)?;
        self.next += 8;
        Ok(value)
    }

    fn wide_string(&mut self, address: u64, limit: usize) -> Result<Vec<u16>, MemoryError> {
        let mut units = Vec::new();
        for at in 0..limit as u64 {
            let unit = self.memory.read_u16(address + at * 2)?;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        Ok(units)
    }

    fn narrow_string(&mut self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        let mut bytes = Vec::new();
        for at in 0..limit as u64 {
            let byte = self.memory.read_u8(address + at)?;
            if byte == 0 {
                break;
            }
            bytes.push(byte);
        }
        Ok(bytes)
    }
}

/// The wide format string read from memory, bounded as the narrow one is.
fn wide_format_string(memory: &GuestMemory, format: u64) -> Result<Vec<u16>, ExitReason> {
    let mut units = Vec::new();
    for at in 0..MAX_TRANSFER + 1 {
        let unit = memory.read_u16(format + at * 2).map_err(fault)?;
        if unit == 0 {
            return Ok(units);
        }
        units.push(unit);
    }
    Err(RUNTIME_LIMIT)
}

/// `__stdio_common_vswprintf` (#459) counts UTF-16 units. The default
/// bounded form reserves a terminator and reports insufficient capacity.
/// The legacy flag permits filling the buffer without a terminator, and
/// the sizing flag returns the full length even when the output is truncated.
#[allow(clippy::too_many_arguments)]
pub(super) fn print_to_wide_buffer(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    // PHOENIX 187: wide-format diagnostics
    let known = KNOWN_OPTIONS | LEGACY_MSVCRT_COMPATIBILITY;
    let legacy_msvcrt = options & LEGACY_MSVCRT_COMPATIBILITY != 0;
    let diagnostic = std::env::var_os("XENORA_CRT_FORMAT_TRACE").is_some();
    let report = |reason: &str, memory: &GuestMemory| {
        if !diagnostic {
            return;
        }
        let mut preview = Vec::new();
        for i in 0..256u64 {
            let Some(addr) = format.checked_add(i * 2) else {
                break;
            };
            match memory.read_u16(addr) {
                Ok(0) | Err(_) => break,
                Ok(unit) => preview.push(unit),
            }
        }
        eprintln!(
            "[wide-format] reason={reason} options={options:#x} unknown={:#x} buffer={buffer:#x} count={count:#x} format={format:#x} locale={locale:#x} va={arguments:#x} template={:?}",
            options & !known,
            String::from_utf16_lossy(&preview)
        );
    };
    let standard = options & STANDARD_SNPRINTF_BEHAVIOR != 0;
    let legacy = options & LEGACY_VSPRINTF_NULL_TERMINATION != 0;
    if standard && legacy {
        report("conflicting-termination-options", memory);
        return Err(RUNTIME_LIMIT);
    }
    // Default vswprintf and the explicit sizing mode accept a null buffer
    // with zero capacity as a size query.
    let invalid = format == 0 || buffer == 0 && (count != 0 || legacy);
    if invalid {
        return Ok(Err(Failed(-1, EINVAL)));
    }
    // The current wide parser models legacy wide character/string defaults.
    // Do not claim the other default-width policy in this compatibility mode.
    if options & !known != 0
        || locale != 0
        || (legacy_msvcrt && options & LEGACY_WIDE_SPECIFIERS == 0)
    {
        report("unsupported-options-or-locale", memory);
        return Err(RUNTIME_LIMIT);
    }
    let template = wide_format_string(memory, format).map_err(|error| {
        report("format-string-read-or-limit", memory);
        error
    })?;
    let mut source = WideVaList {
        memory,
        next: arguments,
    };
    let floats = crt_format::Floats {
        three_digit_exponents: options & LEGACY_THREE_DIGIT_EXPONENTS != 0,
        standard_rounding: options & STANDARD_ROUNDING != 0,
    };
    let mut units = match super::crt_wformat::wformat_with_legacy(
        &template,
        &mut source,
        floats,
        legacy_msvcrt,
    ) {
        Ok(units) => units,
        Err(crt_format::FormatError::Invalid) => return Ok(Err(Failed(-1, EINVAL))),
        Err(
            crt_format::FormatError::Unsupported
            | crt_format::FormatError::Encoding
            | crt_format::FormatError::EncodingPartial(_)
            | crt_format::FormatError::EncodingCharacter,
        ) => {
            report("formatter-unsupported", memory);
            return Err(RUNTIME_LIMIT);
        }
        Err(crt_format::FormatError::TooLong) => {
            report("formatter-output-limit", memory);
            return Err(RUNTIME_LIMIT);
        }
        Err(crt_format::FormatError::Fault(error)) => return Err(fault(error)),
    };
    let len = units.len() as u64;
    if buffer == 0 {
        return Ok(Ok(len as i32));
    }
    if count != 0 {
        let capacity = count - u64::from(!legacy);
        units.truncate(len.min(capacity) as usize);
        if !legacy || len < count {
            units.push(0);
        }
        let mut stored = Vec::with_capacity(units.len() * 2);
        for unit in &units {
            stored.extend(unit.to_le_bytes());
        }
        memory.write_bytes(buffer, &stored).map_err(fault)?;
    }
    Ok(Ok(if standard || len < count || (legacy && len == count) {
        len as i32
    } else {
        -1
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn print_to_wide_secure(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    maximum: Option<u64>,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    if maximum == Some(0) && buffer == 0 && count == 0 {
        return Ok(Ok(0));
    }

    if buffer == 0 || count == 0 {
        return Ok(Err(Failed(-1, EINVAL)));
    }

    if format == 0 {
        memory.write_u16(buffer, 0).map_err(fault)?;
        return Ok(Err(Failed(-1, EINVAL)));
    }

    if options & !KNOWN_OPTIONS != 0 || locale != 0 {
        return Err(RUNTIME_LIMIT);
    }

    let template = wide_format_string(memory, format)?;
    let mut source = WideVaList {
        memory,
        next: arguments,
    };

    let floats = crt_format::Floats {
        three_digit_exponents: options & LEGACY_THREE_DIGIT_EXPONENTS != 0,
        standard_rounding: options & STANDARD_ROUNDING != 0,
    };

    let mut units = match super::crt_wformat::wformat(&template, &mut source, floats) {
        Ok(units) => units,
        Err(crt_format::FormatError::Invalid) => {
            memory.write_u16(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(-1, EINVAL)));
        }
        Err(
            crt_format::FormatError::Unsupported
            | crt_format::FormatError::Encoding
            | crt_format::FormatError::EncodingPartial(_)
            | crt_format::FormatError::EncodingCharacter
            | crt_format::FormatError::TooLong,
        ) => {
            return Err(RUNTIME_LIMIT);
        }
        Err(crt_format::FormatError::Fault(error)) => {
            return Err(fault(error));
        }
    };

    let len = units.len() as u64;

    let truncation_allowed = maximum.is_some_and(|max| max == u64::MAX || max < count);

    if len >= count && !truncation_allowed {
        memory.write_u16(buffer, 0).map_err(fault)?;
        return Ok(Err(Failed(-1, ERANGE)));
    }

    let capacity = maximum.unwrap_or(u64::MAX).min(count - 1);

    let truncated = len > capacity;

    units.truncate(capacity.min(len) as usize);
    units.push(0);

    let mut stored = Vec::with_capacity(units.len() * 2);
    for unit in units {
        stored.extend(unit.to_le_bytes());
    }

    memory.write_bytes(buffer, &stored).map_err(fault)?;

    Ok(Ok(if truncated { -1 } else { len as i32 }))
}

// Only the witnessed option pair on the ordinary narrow buffer entry point
// is admitted. Secure/stream forms keep their existing option validation.
fn formatted_legacy_narrow(
    memory: &GuestMemory,
    format: u64,
    arguments: u64,
    encoding: crt_format::GuestEncoding,
) -> Result<Formatted, ExitReason> {
    let options = STANDARD_SNPRINTF_BEHAVIOR | LEGACY_MSVCRT_COMPATIBILITY;
    let known = KNOWN_OPTIONS | LEGACY_MSVCRT_COMPATIBILITY;
    let template = c_string(memory, format, MAX_TRANSFER + 1).map_err(fault)?;
    if template.len() as u64 > MAX_TRANSFER {
        return Err(lxxxv_narrow_format_limit(
            "format-string-limit",
            options,
            known,
            0,
            true,
        ));
    }
    let mut source = VaList {
        memory,
        next: arguments,
    };
    let floats = Floats {
        three_digit_exponents: false,
        standard_rounding: false,
    };
    match crt_format::format_legacy_subset_with_encoding(&template, &mut source, floats, encoding) {
        Ok(text) => Ok(Formatted::Text(text)),
        Err(FormatError::Invalid) => Ok(Formatted::Invalid),
        Err(FormatError::Encoding) => Ok(Formatted::Encoding),
        Err(FormatError::EncodingPartial(bytes)) => Ok(Formatted::EncodingPartial(bytes)),
        Err(FormatError::EncodingCharacter) => Ok(Formatted::EncodingCharacter),
        Err(FormatError::Unsupported) => Err(lxxxv_narrow_format_limit(
            "legacy-subset-unsupported",
            options,
            known,
            0,
            true,
        )),
        Err(FormatError::TooLong) => Err(lxxxv_narrow_format_limit(
            "formatter-output-limit",
            options,
            known,
            0,
            true,
        )),
        Err(FormatError::Fault(error)) => Err(fault(error)),
    }
}

pub(super) fn print_to_buffer(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    print_to_buffer_with_encoding(
        memory,
        options,
        buffer,
        count,
        format,
        locale,
        arguments,
        crt_format::GuestEncoding::Windows1252,
    )
}

pub(super) fn print_to_buffer_with_encoding(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
    encoding: crt_format::GuestEncoding,
) -> Outcome<i32> {
    let standard = options & STANDARD_SNPRINTF_BEHAVIOR != 0;
    let legacy = options & LEGACY_VSPRINTF_NULL_TERMINATION != 0;
    if standard && legacy {
        return Err(lxxxv_narrow_format_limit(
            "conflicting-termination-options",
            options,
            KNOWN_OPTIONS,
            locale,
            true,
        ));
    }
    if format == 0 || buffer == 0 && count != 0 {
        return Ok(Err(Failed(-1, EINVAL)));
    }
    let rendered =
        if options == (STANDARD_SNPRINTF_BEHAVIOR | LEGACY_MSVCRT_COMPATIBILITY) && locale == 0 {
            formatted_legacy_narrow(memory, format, arguments, encoding)?
        } else {
            formatted_with_encoding(memory, options, format, locale, arguments, true, encoding)?
        };
    let mut text = match rendered {
        // Xenora's choice for when execution continues after the invalid
        // parameter handler: nothing is written and the result is -1.
        Formatted::Invalid => return Ok(Err(Failed(-1, EINVAL))),
        Formatted::EncodingPartial(mut prefix) => {
            if buffer != 0 && count != 0 {
                if standard {
                    let capacity = usize::try_from(count - 1).unwrap_or(usize::MAX);
                    prefix.truncate(prefix.len().min(capacity));
                    if !prefix.is_empty() {
                        memory.write_bytes(buffer, &prefix).map_err(fault)?;
                    }
                }
                memory.write_u8(buffer, 0).map_err(fault)?;
            }
            return Ok(Err(Failed(-1, EILSEQ)));
        }
        Formatted::Encoding => {
            if buffer != 0 && count != 0 {
                memory.write_u8(buffer, 0).map_err(fault)?;
            }
            return Ok(Err(Failed(-1, EILSEQ)));
        }
        Formatted::EncodingCharacter => {
            if buffer != 0 && count != 0 {
                memory.write_u8(buffer, 0).map_err(fault)?;
            }
            return Ok(Err(Failed(0, EILSEQ)));
        }
        Formatted::Text(text) => text,
    };
    let len = text.len() as u64;
    if buffer == 0 {
        return Ok(Ok(len as i32));
    }
    if count != 0 {
        let capacity = count - u64::from(standard);
        text.truncate(len.min(capacity) as usize);
        if standard || len < count {
            text.push(0);
        }
        memory.write_bytes(buffer, &text).map_err(fault)?;
    }
    // Microsoft's page does not set errno for a truncated legacy write.
    Ok(Ok(if standard || len <= count {
        len as i32
    } else {
        -1
    }))
}

/// `__stdio_common_vsprintf_s` (#466), the secure form. Microsoft's
/// `sprintf_s` page: a null buffer, a zero count or a null format invokes the
/// invalid parameter handler, and so does an invalid format string; a buffer
/// too small for the text and its terminator is set to the empty string and
/// the result is -1. When execution continues the error is `EINVAL`, or
/// `ERANGE` for the small buffer. Xenora does not model the handler, so
/// execution always continues.
#[allow(clippy::too_many_arguments)]
pub(super) fn print_to_buffer_secure(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    if buffer == 0 || count == 0 || format == 0 {
        return Ok(Err(Failed(-1, EINVAL)));
    }
    let mut text = match formatted(memory, options, format, locale, arguments, true)? {
        Formatted::Invalid => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(-1, EINVAL)));
        }
        Formatted::EncodingPartial(_) | Formatted::Encoding => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(-1, EILSEQ)));
        }
        Formatted::EncodingCharacter => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(0, EILSEQ)));
        }
        Formatted::Text(text) => text,
    };
    let len = text.len() as u64;
    if len >= count {
        memory.write_u8(buffer, 0).map_err(fault)?;
        return Ok(Err(Failed(-1, ERANGE)));
    }
    text.push(0);
    memory.write_bytes(buffer, &text).map_err(fault)?;
    Ok(Ok(len as i32))
}
