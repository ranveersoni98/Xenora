/// Copies a narrow string with its terminator; bounded, the copy is zero
/// padded like strncpy when the source is shorter than the count.
fn copy_string(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<(), ExitReason> {
    let length = string_length(memory, source, count, StringUnit::Byte)?;
    let copied = if count == u64::MAX {
        length + 1
    } else {
        length.min(count)
    };
    if copied != 0 {
        let mut bytes = transfer_buffer(copied, 0)?;
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    if count != u64::MAX && copied < count {
        let zeroes = transfer_buffer(count - copied, 0)?;
        memory
            .write_bytes(
                dest.checked_add(copied)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
                &zeroes,
            )
            .map_err(ExitReason::MemoryFault)?;
    } else if count == u64::MAX || length >= count {
        // The unbounded form always terminates; the bounded one does not
        // when the source fills the count exactly.
        if count == u64::MAX {
            memory
                .write_u8(
                    dest.checked_add(length)
                        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
                    0,
                )
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    Ok(())
}

// The remaining small CRT utilities of the survey: string reversal and
// case conversion in place, duplication, the C-locale collation forms,
// the Annex K copy forms, the missing character classes, the integer
// formatting family and `getenv_s` over the empty environment.
// ---- typed string utilities, one per catalog handler ----

/// strrchr finds the last occurrence, the terminator included in the scan.
pub(super) fn crt_strrchr(
    memory: &mut GuestMemory,
    text: u64,
    wanted: u64,
) -> Result<u64, ExitReason> {
    let wanted = wanted as u8;
    let mut address = text;
    let mut last = 0u64;
    loop {
        let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
        if byte == wanted {
            last = address;
        }
        if byte == 0 {
            return Ok(last);
        }
        address = address
            .checked_add(1)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    }
}

/// The ASCII case conversion in place answers the input, C locale exact.
pub(super) fn crt_strcase(
    memory: &mut GuestMemory,
    text: u64,
    upper: bool,
) -> Result<u64, ExitReason> {
    let mut address = text;
    loop {
        let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
        if byte == 0 {
            return Ok(text);
        }
        let converted = if upper {
            byte.to_ascii_uppercase()
        } else {
            byte.to_ascii_lowercase()
        };
        if converted != byte {
            memory
                .write_u8(address, converted)
                .map_err(ExitReason::MemoryFault)?;
        }
        address = address
            .checked_add(1)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    }
}

/// _strrev reverses the string in place and answers the input.
pub(super) fn crt_strrev(memory: &mut GuestMemory, text: u64) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    for index in 0..length / 2 {
        let a = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        let b = memory
            .read_u8(text + length - 1 - index)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u8(text + index, b)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u8(text + length - 1 - index, a)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(text)
}

/// strcoll is strcmp in the C locale.
pub(super) fn crt_strcoll(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Byte)
}

/// wcscoll is wcscmp in the C locale.
pub(super) fn crt_wcscoll(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Wide)
}

/// strxfrm is the identity transformation in the C locale.
pub(super) fn crt_strxfrm(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    transform_collated_string(memory, dest, source, count, StringUnit::Byte)
}

/// wcsxfrm is the wide identity transformation in the C locale.
pub(super) fn crt_wcsxfrm(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    transform_collated_string(memory, dest, source, count, StringUnit::Wide)
}

/// The Annex K bounded copy: null pointers are invalid, a count over the
/// destination size zeroes the destination and answers ERANGE, and the
/// non-overlapping form rejects actual overlap, exactly as documented.
pub(super) fn crt_memcpy_s(
    memory: &mut GuestMemory,
    teb: u64,
    dest: u64,
    dest_size: u64,
    source: u64,
    count: u64,
    overlapping: bool,
) -> Result<u64, ExitReason> {
    if dest == 0 || source == 0 {
        set_errno(memory, teb, EINVAL)?;
        return Ok(u64::from(EINVAL));
    }
    if count > dest_size {
        if dest_size != 0 {
            let zeroes = transfer_buffer(dest_size, 0)?;
            memory
                .write_bytes(dest, &zeroes)
                .map_err(ExitReason::MemoryFault)?;
        }
        set_errno(memory, teb, ERANGE)?;
        return Ok(u64::from(ERANGE));
    }
    if count != 0 {
        if !overlapping {
            let dest_end = dest.wrapping_add(count);
            let source_end = source.wrapping_add(count);
            if dest < source_end && source < dest_end {
                let zeroes = transfer_buffer(dest_size.max(1), 0)?;
                memory
                    .write_bytes(dest, &zeroes[..dest_size as usize])
                    .map_err(ExitReason::MemoryFault)?;
                set_errno(memory, teb, EINVAL)?;
                return Ok(u64::from(EINVAL));
            }
        }
        let mut bytes = transfer_buffer(count, 0)?;
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

/// The integer formatting family: radix 2 through 36, lowercase digits, a
/// minus sign for signed negative input in radix ten only.
pub(super) fn crt_format_integer(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    radix: u64,
    bits: u32,
    signed: bool,
) -> Result<u64, ExitReason> {
    format_integer(memory, teb, value, buffer, radix as u32, 0, bits, signed)
}

/// The Annex K integer formatting form checks the buffer size.
pub(super) fn crt_itoa_s(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    size: u64,
    radix: u64,
) -> Result<u64, ExitReason> {
    format_integer(memory, teb, value, buffer, radix as u32, size, 32, true)
}

/// strcpy copies with the terminator and answers the destination.
pub(super) fn crt_strcpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    copy_string(memory, dest, source, u64::MAX)?;
    Ok(dest)
}

/// strncpy copies zero-padded to the count and answers the destination.
pub(super) fn crt_strncpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    copy_string(memory, dest, source, count)?;
    Ok(dest)
}

/// strcat appends at the end and answers the destination.
pub(super) fn crt_strcat(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, dest, u64::MAX, StringUnit::Byte)?;
    let end = dest
        .checked_add(length)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    copy_string(memory, end, source, u64::MAX)?;
    Ok(dest)
}

/// strncat appends at most the count and always terminates.
pub(super) fn crt_strncat(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, dest, u64::MAX, StringUnit::Byte)?;
    let end = dest
        .checked_add(length)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    copy_string(memory, end, source, count)?;
    memory
        .write_u8(
            end.checked_add(string_length(memory, source, count, StringUnit::Byte)?)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
            0,
        )
        .map_err(ExitReason::MemoryFault)?;
    Ok(dest)
}

/// strstr finds the needle in the haystack, the empty needle answering the
/// haystack itself exactly as documented.
pub(super) fn crt_strstr(
    memory: &mut GuestMemory,
    haystack_text: u64,
    needle_text: u64,
) -> Result<u64, ExitReason> {
    let needle = string_length(memory, needle_text, u64::MAX, StringUnit::Byte)?;
    if needle == 0 {
        return Ok(haystack_text);
    }
    let haystack = string_length(memory, haystack_text, u64::MAX, StringUnit::Byte)?;
    let first = memory
        .read_u8(needle_text)
        .map_err(ExitReason::MemoryFault)?;
    let mut offset = 0u64;
    while offset + needle <= haystack {
        let candidate = memory
            .read_u8(haystack_text + offset)
            .map_err(ExitReason::MemoryFault)?;
        if candidate == first {
            let mut matched = true;
            for index in 1..needle {
                let a = memory
                    .read_u8(haystack_text + offset + index)
                    .map_err(ExitReason::MemoryFault)?;
                let b = memory
                    .read_u8(needle_text + index)
                    .map_err(ExitReason::MemoryFault)?;
                if a != b {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Ok(haystack_text + offset);
            }
        }
        offset += 1;
    }
    Ok(0)
}

/// strcspn measures the leading run of bytes outside the reject set.
pub(super) fn crt_strcspn(
    memory: &mut GuestMemory,
    text: u64,
    reject_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let reject = string_length(memory, reject_set, u64::MAX, StringUnit::Byte)?;
    let mut rejects = [false; 256];
    for index in 0..reject {
        let byte = memory
            .read_u8(reject_set + index)
            .map_err(ExitReason::MemoryFault)?;
        rejects[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if rejects[usize::from(byte)] {
            return Ok(index);
        }
    }
    Ok(length)
}

/// strspn measures the leading run of bytes inside the accept set.
pub(super) fn crt_strspn(
    memory: &mut GuestMemory,
    text: u64,
    accept_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let accept = string_length(memory, accept_set, u64::MAX, StringUnit::Byte)?;
    let mut accepts = [false; 256];
    for index in 0..accept {
        let byte = memory
            .read_u8(accept_set + index)
            .map_err(ExitReason::MemoryFault)?;
        accepts[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if !accepts[usize::from(byte)] {
            return Ok(index);
        }
    }
    Ok(length)
}

/// strpbrk finds the first byte inside the accept set.
pub(super) fn crt_strpbrk(
    memory: &mut GuestMemory,
    text: u64,
    accept_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let accept = string_length(memory, accept_set, u64::MAX, StringUnit::Byte)?;
    let mut accepts = [false; 256];
    for index in 0..accept {
        let byte = memory
            .read_u8(accept_set + index)
            .map_err(ExitReason::MemoryFault)?;
        accepts[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if accepts[usize::from(byte)] {
            return Ok(text + index);
        }
    }
    Ok(0)
}

/// strtok tokenizes in place, keeping its scan position in the CRT-instance
/// state shared by every thread exactly as documented.
pub(super) fn crt_strtok(
    state: &ServicesState,
    memory: &mut GuestMemory,
    text: u64,
    delimiters_text: u64,
) -> Result<u64, ExitReason> {
    let start = if text != 0 {
        text
    } else {
        *state
            .crt_strtok_position
            .lock()
            .expect("strtok scan position")
    };
    if start == 0 {
        return Ok(0);
    }
    let length = string_length(memory, start, u64::MAX, StringUnit::Byte)?;
    let delimiters = string_length(memory, delimiters_text, u64::MAX, StringUnit::Byte)?;
    let mut delims = [false; 256];
    for index in 0..delimiters {
        let byte = memory
            .read_u8(delimiters_text + index)
            .map_err(ExitReason::MemoryFault)?;
        delims[usize::from(byte)] = true;
    }
    let mut index = 0u64;
    while index < length {
        let byte = memory
            .read_u8(start + index)
            .map_err(ExitReason::MemoryFault)?;
        if !delims[usize::from(byte)] {
            break;
        }
        index += 1;
    }
    if index >= length {
        *state
            .crt_strtok_position
            .lock()
            .expect("strtok scan position") = 0;
        return Ok(0);
    }
    let token = start + index;
    while index < length {
        let byte = memory
            .read_u8(start + index)
            .map_err(ExitReason::MemoryFault)?;
        if delims[usize::from(byte)] {
            memory
                .write_u8(start + index, 0)
                .map_err(ExitReason::MemoryFault)?;
            *state
                .crt_strtok_position
                .lock()
                .expect("strtok scan position") = start + index + 1;
            return Ok(token);
        }
        index += 1;
    }
    *state
        .crt_strtok_position
        .lock()
        .expect("strtok scan position") = 0;
    Ok(token)
}

/// The case-insensitive comparison folds the ASCII letters; bytes outside
/// ASCII compare as themselves.
pub(super) fn crt_stricmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
    bounded: u64,
) -> Result<u64, ExitReason> {
    let fold = |byte: u8| -> u8 {
        if byte.is_ascii_uppercase() {
            byte + 32
        } else {
            byte
        }
    };
    let budget = SCAN_BUDGET.min(bounded);
    for offset in 0..budget {
        let a = fold(
            memory
                .read_u8(left + offset)
                .map_err(ExitReason::MemoryFault)?,
        );
        let b = fold(
            memory
                .read_u8(right + offset)
                .map_err(ExitReason::MemoryFault)?,
        );
        if a != b || a == 0 {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
    }
    Ok(0)
}

pub(super) fn register_utilities(registry: &mut ImportRegistry) {
    // The string utilities are served by the typed registry; the aliases of
    // the forms still handwritten elsewhere stay handwritten with them.
    for symbol in [
        "strlen", "strcmp", "strncmp", "strnlen", "_strdup", "memcpy", "memmove", "memset",
        "memcmp", "memchr", "strchr",
    ] {
        registry.alias(MSVCRT, UCRT, symbol);
    }
    registry.alias(CRT_STRING_API, UCRT, "_strdup");
    registry.set_status(UCRT, "_strdup", ServiceStatus::Partial);
}

#[allow(clippy::too_many_arguments)]
fn format_integer(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    radix: u32,
    size: u64,
    bits: u32,
    signed: bool,
) -> Result<u64, ExitReason> {
    if buffer == 0 || !(2..=36).contains(&radix) {
        if signed || bits == 32 {
            set_errno(memory, teb, EINVAL)?;
        }
        return Ok(if size == 0 { 0 } else { u64::from(EINVAL) });
    }
    // Normalize to the width the function formats.
    let normalized = if bits == 32 {
        u64::from(value as u32)
    } else {
        value
    };
    let negative = signed && radix == 10 && {
        let sign_bit = 1u64 << (bits - 1);
        normalized & sign_bit != 0
    };
    let magnitude = if negative {
        // The two's complement magnitude, correct for the minimum value.
        if bits == 32 {
            u64::from((normalized as u32).wrapping_neg())
        } else {
            normalized.wrapping_neg()
        }
    } else {
        normalized
    };
    let mut digits = Vec::new();
    let mut remaining = magnitude;
    loop {
        let digit = (remaining % u64::from(radix)) as u8;
        digits.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        });
        remaining /= u64::from(radix);
        if remaining == 0 {
            break;
        }
    }
    if negative {
        digits.push(b'-');
    }
    digits.reverse();
    digits.push(0);
    let needed = digits.len() as u64;
    if size != 0 {
        // The _s form: too small is an invalid parameter with zeroed start.
        if needed > size {
            memory
                .write_u8(buffer, 0)
                .map_err(ExitReason::MemoryFault)?;
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::from(EINVAL));
        }
        memory
            .write_bytes(buffer, &digits)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(0);
    }
    memory
        .write_bytes(buffer, &digits)
        .map_err(ExitReason::MemoryFault)?;
    Ok(buffer)
}
