    pub fn get_last_error(context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(context.state.last_error(context.teb))
    }

    pub fn set_last_error(context: &mut ServiceContext<'_>, code: u32) -> Outcome<()> {
        context.state.set_last_error(context.teb, code);
        Ok(())
    }

    // The encoding conversions: `services/codepages.rs` says which pages
    // Xenora serves and how each converts.

    fn wide_input(
        memory: &crate::memory::GuestMemory,
        address: u64,
        count: i32,
    ) -> Result<Vec<u16>, MemoryError> {
        if count == 0 || address == 0 {
            return Err(MemoryError::Overflow);
        }
        if count > 0 {
            let mut units = Vec::with_capacity(count as usize);
            for index in 0..count as u64 {
                let at = address
                    .checked_add(index * 2)
                    .ok_or(MemoryError::Overflow)?;
                units.push(memory.read_u16(at)?);
            }
            return Ok(units);
        }
        // -1: up to and including the terminating zero.
        let mut units = Vec::new();
        for index in 0..(u32::MAX as u64 + 1) {
            let at = address
                .checked_add(index * 2)
                .ok_or(MemoryError::Overflow)?;
            let unit = memory.read_u16(at)?;
            units.push(unit);
            if unit == 0 {
                return Ok(units);
            }
        }
        Err(MemoryError::Overflow)
    }

    pub fn multibyte_to_wide_char(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        flags: u32,
        input: u64,
        input_count: i32,
        output: u64,
        output_count: i32,
    ) -> Outcome<i32> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let memory = &mut *context.memory;
        let Some(page) = pages::resolve(codepage) else {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        };
        // MB_ERR_INVALID_CHARS is the only flag these pages take.
        if flags & !0x8 != 0 {
            return state.fail(teb, pages::ERROR_INVALID_FLAGS, 0);
        }
        if input_count == 0 || input_count < -1 || input == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        let bytes = if input_count > 0 {
            let mut bytes = vec![0u8; input_count as usize];
            memory
                .read_bytes(input, &mut bytes)
                .map_err(ExitReason::MemoryFault)?;
            bytes
        } else {
            // -1: up to and including the terminating zero.
            let mut bytes = Vec::new();
            for offset in 0..(u32::MAX as u64 + 1) {
                let at = input
                    .checked_add(offset)
                    .ok_or(MemoryError::Overflow)
                    .map_err(ExitReason::MemoryFault)?;
                let mut one = [0u8];
                memory
                    .read_bytes(at, &mut one)
                    .map_err(ExitReason::MemoryFault)?;
                bytes.push(one[0]);
                if one[0] == 0 {
                    break;
                }
            }
            bytes
        };
        let (units, malformed) = pages::decode(page, &bytes);
        if !malformed.is_empty() && flags & 0x8 != 0 {
            return state.fail(teb, pages::ERROR_NO_UNICODE_TRANSLATION, 0);
        }
        if output_count == 0 {
            return Ok(units.len() as i32);
        }
        if output == 0 || (output_count as usize) < units.len() {
            return state.fail(teb, pages::ERROR_INSUFFICIENT_BUFFER, 0);
        }
        for (index, &unit) in units.iter().enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(units.len() as i32)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wide_char_to_multibyte(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        flags: u32,
        input: u64,
        input_count: i32,
        output: u64,
        output_count: i32,
        default_char: u64,
        used_default: u64,
    ) -> Outcome<i32> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let memory = &mut *context.memory;
        let Some(page) = pages::resolve(codepage) else {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        };
        // The flags these pages take: WC_ERR_INVALID_CHARS (0x80) refuses
        // the characters the page cannot represent, and WC_NO_BEST_FIT_CHARS
        // (0x400) declines the best-fit mappings — which the conversions
        // never apply anyway, so the flag is accepted without an effect.
        // For UTF-8 the default-character arguments must both be null, as
        // Microsoft's page requires.
        if flags & !0x480 != 0 {
            return state.fail(teb, pages::ERROR_INVALID_FLAGS, 0);
        }
        if page == pages::CodePage::Utf8 && (default_char != 0 || used_default != 0) {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        if input_count == 0 || input_count < -1 || input == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, 0);
        }
        let units = wide_input(memory, input, input_count).map_err(ExitReason::MemoryFault)?;
        let default = if default_char != 0 {
            let mut one = [0u8];
            memory
                .read_bytes(default_char, &mut one)
                .map_err(ExitReason::MemoryFault)?;
            one[0]
        } else {
            b'?'
        };
        let (bytes, unrepresentable) = pages::encode(page, &units, default);
        if !unrepresentable.is_empty() && flags & 0x80 != 0 {
            return state.fail(teb, pages::ERROR_NO_UNICODE_TRANSLATION, 0);
        }
        if output_count == 0 {
            return Ok(bytes.len() as i32);
        }
        if output == 0 || (output_count as usize) < bytes.len() {
            return state.fail(teb, pages::ERROR_INSUFFICIENT_BUFFER, 0);
        }
        memory
            .write_bytes(output, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        if used_default != 0 {
            let used = u32::from(!unrepresentable.is_empty());
            memory
                .write_u32(used_default, used)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(bytes.len() as i32)
    }

    pub fn get_ansi_codepage(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::codepages::ansi_page())
    }

    pub fn get_oem_codepage(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::codepages::oem_page())
    }

    pub fn is_valid_codepage(_context: &mut ServiceContext<'_>, codepage: u32) -> Outcome<bool> {
        // `CP_ACP` and `CP_OEMCP` are pseudo-values, not pages: only the
        // numbers themselves answer true.
        Ok(crate::services::codepages::serves(codepage))
    }

    pub fn get_codepage_info(
        context: &mut ServiceContext<'_>,
        codepage: u32,
        info: OutPtr<18>,
    ) -> Outcome<bool> {
        use crate::services::codepages as pages;
        let state = context.state;
        let teb = context.teb;
        let valid = pages::serves(codepage);
        if !valid || info.0 == 0 {
            return state.fail(teb, pages::ERROR_INVALID_PARAMETER, false);
        }
        // CPINFO: the widest character in bytes, the default character as a
        // byte pair, and twelve zero lead-byte entries (none of these pages
        // is a lead-byte page, UTF-8 included).
        let widest = match codepage {
            pages::CP_UTF8 => 4u32,
            _ => 1,
        };
        let mut bytes = [0u8; 18];
        bytes[..4].copy_from_slice(&widest.to_le_bytes());
        bytes[4] = b'?';
        if info.store(context.memory, bytes).is_err() {
            return state.fail(teb, ERROR_NOACCESS, false);
        }
        Ok(true)
    }

    // The locale identity: `services/locale.rs` says why one locale and
    // what it answers.

    pub fn get_system_default_lcid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_lcid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_langid(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(crate::services::locale::EN_US)
    }

    pub fn get_user_default_locale_name(
        context: &mut ServiceContext<'_>,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        let state = context.state;
        let teb = context.teb;
        let name = crate::services::locale::EN_US_NAME;
        if count == 0 {
            return Ok(name.len() as i32);
        }
        if output == 0 || (count as usize) < name.len() {
            return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
        }
        let memory = &mut *context.memory;
        for (index, &unit) in name.iter().enumerate() {
            memory
                .write_u16(output + index as u64 * 2, unit)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(name.len() as i32)
    }

    /// The shared body of the locale-info forms: the string for a type, or
    /// the failure. `wide` chooses the output encoding; every string of the
    /// table is ASCII, so the narrow form is the same bytes.
    fn locale_info(
        context: &mut ServiceContext<'_>,
        kind: u32,
        output: u64,
        count: i32,
        wide: bool,
    ) -> Outcome<i32> {
        let state = context.state;
        let teb = context.teb;
        let Some(text) = crate::services::locale::lookup(kind) else {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        };
        let len = text.len() + 1;
        if count == 0 {
            return Ok(len as i32);
        }
        if output == 0 || (count as usize) < len {
            return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
        }
        let memory = &mut *context.memory;
        if wide {
            for (index, &byte) in text.as_bytes().iter().chain(&[0]).enumerate() {
                memory
                    .write_u16(output + index as u64 * 2, u16::from(byte))
                    .map_err(ExitReason::MemoryFault)?;
            }
        } else {
            memory
                .write_bytes(output, text.as_bytes())
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_bytes(output + text.len() as u64, &[0])
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(len as i32)
    }

    pub fn get_locale_info_w(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        if lcid != crate::services::locale::EN_US {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        locale_info(context, kind, output, count, true)
    }

    pub fn get_locale_info_a(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        if lcid != crate::services::locale::EN_US {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        locale_info(context, kind, output, count, false)
    }

    pub fn get_locale_info_ex(
        context: &mut ServiceContext<'_>,
        name: u64,
        kind: u32,
        output: u64,
        count: i32,
    ) -> Outcome<i32> {
        let state = context.state;
        let teb = context.teb;
        // A null name is the user default, as the page documents; anything
        // else must name the one locale, letter case aside.
        if name != 0 {
            let memory = &mut *context.memory;
            let mut text = Vec::new();
            for index in 0..64u64 {
                let unit = memory
                    .read_u16(name + index * 2)
                    .map_err(ExitReason::MemoryFault)?;
                if unit == 0 {
                    break;
                }
                text.push(unit as u8);
            }
            if !text.is_empty() && !text.eq_ignore_ascii_case(b"en-us") {
                return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
            }
        }
        locale_info(context, kind, output, count, true)
    }

    // String comparison, classification and case mapping for the one locale,
    // package 7 third part of #459. `services/compare.rs` documents the scope.

    fn read_narrow_string(
        memory: &crate::memory::GuestMemory,
        address: u64,
    ) -> Result<Vec<u8>, crate::cpu::ExitReason> {
        let mut bytes = Vec::new();
        for index in 0..65536u64 {
            let byte = memory
                .read_u8(address + index)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
            if byte == 0 {
                return Ok(bytes);
            }
            bytes.push(byte);
        }
        Err(crate::cpu::ExitReason::MemoryFault(
            crate::memory::MemoryError::UnmappedAddress(address),
        ))
    }

    fn read_wide_units(
        memory: &crate::memory::GuestMemory,
        address: u64,
        count: i32,
    ) -> Result<Vec<u16>, crate::cpu::ExitReason> {
        // count -1 reads up to and excluding the terminator; a positive count
        // reads exactly that many units, including embedded nulls.
        let mut units = Vec::new();
        if count < 0 {
            for index in 0..32768u64 {
                let unit = memory
                    .read_u16(address + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?;
                if unit == 0 {
                    return Ok(units);
                }
                units.push(unit);
            }
            return Err(crate::cpu::ExitReason::MemoryFault(
                crate::memory::MemoryError::UnmappedAddress(address),
            ));
        }
        for index in 0..count as u64 {
            units.push(
                memory
                    .read_u16(address + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        Ok(units)
    }

    fn read_narrow_counted(
        memory: &crate::memory::GuestMemory,
        address: u64,
        count: i32,
    ) -> Result<Vec<u8>, crate::cpu::ExitReason> {
        if count < 0 {
            return read_narrow_string(memory, address);
        }
        let mut bytes = Vec::new();
        for index in 0..count as u64 {
            bytes.push(
                memory
                    .read_u8(address + index)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        Ok(bytes)
    }

    pub fn lstrlen_a(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let bytes = read_narrow_string(context.memory, text)?;
        Ok(bytes.len() as i32)
    }

    pub fn lstrlen_w(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
        let units = read_wide_units(context.memory, text, -1)?;
        Ok(units.len() as i32)
    }

    pub fn lstrcpy_a(
        context: &mut ServiceContext<'_>,
        destination: u64,
        source: u64,
    ) -> Outcome<u64> {
        let memory = &mut *context.memory;
        let mut bytes = read_narrow_string(memory, source)?;
        bytes.push(0);
        memory
            .write_bytes(destination, &bytes)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(destination)
    }

    pub fn lstrcmp_a(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_narrow_string(context.memory, left)?;
        let b = read_narrow_string(context.memory, right)?;
        Ok(compare::compare_bytes(&a, &b, false))
    }

    /// `lstrcmpW` compares wide units in order. Windows uses en-US collation;
    /// for ASCII text the order is the same, and non-ASCII unit order is
    /// documented in `services/compare.rs` as a simplification.
    pub fn lstrcmp_w(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_wide_units(context.memory, left, -1)?;
        let b = read_wide_units(context.memory, right, -1)?;
        Ok(match a.cmp(&b) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    }

    pub fn lstrcmpi_a(context: &mut ServiceContext<'_>, left: u64, right: u64) -> Outcome<i32> {
        let a = read_narrow_string(context.memory, left)?;
        let b = read_narrow_string(context.memory, right)?;
        Ok(compare::compare_bytes(&a, &b, true))
    }

    const NORM_IGNORECASE: u32 = 0x1;
    const CSTR_LESS_THAN: i32 = 1;
    const CSTR_EQUAL: i32 = 2;
    // Flags beyond the case fold are refused rather than silently ignored:
    // the module documents that Xenora compares in byte order, not the
    // linguistic order of Windows en-US.

    fn compare_string(
        context: &mut ServiceContext<'_>,
        wide: bool,
        flags: u32,
        left: u64,
        left_count: i32,
        right: u64,
        right_count: i32,
    ) -> Outcome<i32> {
        if flags & !NORM_IGNORECASE != 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let fold = flags & NORM_IGNORECASE != 0;
        let order = if wide {
            let a = read_wide_units(context.memory, left, left_count)?;
            let b = read_wide_units(context.memory, right, right_count)?;
            let narrow = |units: &[u16]| -> Vec<u8> {
                units
                    .iter()
                    .map(|unit| {
                        let byte = u8::try_from(*unit).unwrap_or(0xff);
                        if fold { compare::fold(byte) } else { byte }
                    })
                    .collect()
            };
            compare::compare_bytes(&narrow(&a), &narrow(&b), false)
        } else {
            let a = read_narrow_counted(context.memory, left, left_count)?;
            let b = read_narrow_counted(context.memory, right, right_count)?;
            compare::compare_bytes(&a, &b, fold)
        };
        Ok(if order < 0 {
            CSTR_LESS_THAN
        } else if order > 0 {
            CSTR_LESS_THAN + 2
        } else {
            CSTR_EQUAL
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_string_a(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        flags: u32,
        left: u64,
        left_count: i32,
        right: u64,
        right_count: i32,
    ) -> Outcome<i32> {
        if lcid != 0x0409 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        compare_string(context, false, flags, left, left_count, right, right_count)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_string_w(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        flags: u32,
        left: u64,
        left_count: i32,
        right: u64,
        right_count: i32,
    ) -> Outcome<i32> {
        if lcid != 0x0409 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        compare_string(context, true, flags, left, left_count, right, right_count)
    }

    pub fn get_string_type_w(
        context: &mut ServiceContext<'_>,
        kind: u32,
        source: u64,
        count: i32,
        output: u64,
    ) -> Outcome<bool> {
        // CT_CTYPE1 is 1. The numeric and locale-specific type 2 and 3 tables
        // are refused rather than answered wrong; compare.rs documents it.
        if kind != 1 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let memory = &mut *context.memory;
        let units = read_wide_units(memory, source, count)?;
        let total = if count < 0 {
            units.len() + 1
        } else {
            units.len()
        };
        for index in 0..total {
            let unit = units.get(index).copied().unwrap_or(0);
            memory
                .write_u16(output + index as u64 * 2, compare::ctype1(unit))
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(true)
    }

    const LCMAP_LOWERCASE: u32 = 0x100;
    const LCMAP_UPPERCASE: u32 = 0x200;

    #[allow(clippy::too_many_arguments)]
    pub fn lcmap_string_w(
        context: &mut ServiceContext<'_>,
        lcid: u32,
        flags: u32,
        source: u64,
        count: i32,
        destination: u64,
        destination_count: i32,
    ) -> Outcome<i32> {
        if lcid != 0x0409 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        // Exactly one case operation, nothing else: sort keys, the byte
        // reversal and the linguistic modifiers are refused. compare.rs
        // documents that only ASCII letters change.
        if flags != LCMAP_UPPERCASE && flags != LCMAP_LOWERCASE {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let memory = &mut *context.memory;
        let units = read_wide_units(memory, source, count)?;
        let total = if count < 0 {
            units.len() + 1
        } else {
            units.len()
        };
        let mapped: Vec<u16> = (0..total)
            .map(|index| {
                let unit = units.get(index).copied().unwrap_or(0);
                match u8::try_from(unit) {
                    Ok(byte) if flags == LCMAP_UPPERCASE => u16::from(byte.to_ascii_uppercase()),
                    Ok(byte) => u16::from(byte.to_ascii_lowercase()),
                    Err(_) => unit,
                }
            })
            .collect();
        if destination_count == 0 {
            return Ok(total as i32);
        }
        if (destination_count as usize) < total {
            return context
                .state
                .fail(context.teb, ERROR_INSUFFICIENT_BUFFER, 0);
        }
        for (index, unit) in mapped.iter().enumerate() {
            memory
                .write_u16(destination + index as u64 * 2, *unit)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(total as i32)
    }

    // The console identity and the standard handles, package 8 first part of
    // #459. `services/console.rs` documents the scope.

    pub fn get_std_handle(context: &mut ServiceContext<'_>, kind: u32) -> Outcome<u64> {
        match context.state.console().handle(kind) {
            Some(handle) => Ok(handle),
            None => context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0),
        }
    }

    pub fn set_std_handle(
        context: &mut ServiceContext<'_>,
        kind: u32,
        handle: u64,
    ) -> Outcome<bool> {
        let mut console = context.state.console();
        console.initialize();
        match kind {
            console::STD_INPUT => console.input_handle = Some(handle),
            console::STD_OUTPUT => console.output_handle = Some(handle),
            console::STD_ERROR => console.error_handle = Some(handle),
            _ => {
                return context
                    .state
                    .fail(context.teb, ERROR_INVALID_PARAMETER, false);
            }
        }
        Ok(true)
    }

    pub fn get_console_cp(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(65001)
    }

    pub fn get_console_output_cp(_context: &mut ServiceContext<'_>) -> Outcome<u32> {
        Ok(65001)
    }

    fn console_device(_context: &ServiceContext<'_>, handle: u64) -> Option<bool> {
        // Some(false) output, Some(true) error, None input or unknown. The
        // match is on the fixed console devices, not on what the standard
        // handles were redirected to: redirecting output to the error device
        // writes to the error capture, and redirecting it to a value that is
        // no console at all fails, as it does on Windows.
        if handle == console::OUTPUT_HANDLE {
            Some(false)
        } else if handle == console::ERROR_HANDLE {
            Some(true)
        } else {
            None
        }
    }

    pub fn get_console_mode(
        context: &mut ServiceContext<'_>,
        handle: u64,
        output: u64,
    ) -> Outcome<bool> {
        let memory = &mut *context.memory;
        let mut console = context.state.console();
        console.initialize();
        // The modes belong to the console devices themselves, like the
        // writes: redirection does not move them.
        let known = handle == console::INPUT_HANDLE
            || handle == console::OUTPUT_HANDLE
            || handle == console::ERROR_HANDLE;
        if !known {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let mode = if handle == console::INPUT_HANDLE {
            console.input_mode
        } else {
            console.output_mode
        };
        memory
            .write_u32(output, mode)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(true)
    }

    pub fn set_console_mode(
        context: &mut ServiceContext<'_>,
        handle: u64,
        mode: u32,
    ) -> Outcome<bool> {
        let mut console = context.state.console();
        console.initialize();
        let known = handle == console::INPUT_HANDLE
            || handle == console::OUTPUT_HANDLE
            || handle == console::ERROR_HANDLE;
        if !known {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        if handle == console::INPUT_HANDLE {
            console.input_mode = mode;
        } else {
            console.output_mode = mode;
        }
        Ok(true)
    }

    fn write_console(
        context: &mut ServiceContext<'_>,
        handle: u64,
        bytes: &[u8],
        characters: u32,
        written: u64,
    ) -> Outcome<bool> {
        let error = match console_device(context, handle) {
            Some(error) => error,
            None => return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false),
        };
        let memory = &mut *context.memory;
        context.state.crt_streams().console_write(error, bytes);
        if written != 0 {
            memory
                .write_u32(written, characters)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(true)
    }

    pub fn write_console_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        text: u64,
        characters: u32,
        written: u64,
        reserved: u64,
    ) -> Outcome<bool> {
        if reserved != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let mut bytes = Vec::new();
        for index in 0..characters as u64 {
            bytes.push(
                context
                    .memory
                    .read_u8(text + index)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        write_console(context, handle, &bytes, characters, written)
    }

    pub fn write_console_w(
        context: &mut ServiceContext<'_>,
        handle: u64,
        text: u64,
        characters: u32,
        written: u64,
        reserved: u64,
    ) -> Outcome<bool> {
        if reserved != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let mut units = Vec::new();
        for index in 0..characters as u64 {
            units.push(
                context
                    .memory
                    .read_u16(text + index * 2)
                    .map_err(crate::cpu::ExitReason::MemoryFault)?,
            );
        }
        // Wide to UTF-8: the console code page is UTF-8, so the conversion
        // is the encoding, not a code page mapping.
        let text = String::from_utf16_lossy(&units);
        write_console(context, handle, text.as_bytes(), characters, written)
    }

    pub fn read_console_a(
        context: &mut ServiceContext<'_>,
        handle: u64,
        buffer: u64,
        size: u32,
        read: u64,
        control: u64,
    ) -> Outcome<bool> {
        if control != 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        if handle != console::INPUT_HANDLE {
            return context.state.fail(context.teb, ERROR_INVALID_HANDLE, false);
        }
        let memory = &mut *context.memory;
        let line = context.state.crt_streams().console_line(size as usize);
        let length = line.len() as u32;
        if length != 0 {
            memory
                .write_bytes(buffer, &line)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        if read != 0 {
            memory
                .write_u32(read, length)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        Ok(true)
    }

    // Queries about the hosted process environment and the console identity.
    // The process environment is empty: no host variable passes through, so
    // every query misses, which is what an empty environment answers on
    // Windows rather than a stub.

    pub fn environment_variable_narrow(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        environment_variable_impl(context, name, buffer, size, false)
    }

    pub fn environment_variable_wide(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        environment_variable_impl(context, name, buffer, size, true)
    }

    /// The shared body of the narrow and wide environment queries: the answer
    /// is the value length without the terminator when it fits, the size it
    /// needs with the terminator when it does not.
    fn environment_variable_impl(
        context: &mut ServiceContext<'_>,
        name: u64,
        buffer: u64,
        size: u32,
        wide: bool,
    ) -> Outcome<u32> {
        let fault = crate::cpu::ExitReason::MemoryFault;
        let text = if wide {
            let mut units = Vec::new();
            loop {
                let unit = context
                    .memory
                    .read_u16(name + 2 * units.len() as u64)
                    .map_err(fault)?;
                if unit == 0 {
                    break;
                }
                units.push(unit);
                if units.len() > 32768 {
                    return context.state.fail(context.teb, ERROR_ENVVAR_NOT_FOUND, 0);
                }
            }
            String::from_utf16_lossy(&units)
        } else {
            read_narrow_string(context.memory, name)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?
        };
        let value = match context.state.environment_variable_value(&text) {
            Some(value) if !value.is_empty() => value,
            _ => return context.state.fail(context.teb, ERROR_ENVVAR_NOT_FOUND, 0),
        };
        let units: Vec<u16> = value.encode_utf16().collect();
        let length = units.len() as u32;
        if length + 1 > size {
            return Ok(length + 1);
        }
        if wide {
            for (index, unit) in units.iter().enumerate() {
                context
                    .memory
                    .write_u16(buffer + 2 * index as u64, *unit)
                    .map_err(fault)?;
            }
            context
                .memory
                .write_u16(buffer + 2 * u64::from(length), 0)
                .map_err(fault)?;
        } else {
            context
                .memory
                .write_bytes(buffer, value.as_bytes())
                .map_err(fault)?;
            context
                .memory
                .write_u8(buffer + u64::from(length), 0)
                .map_err(fault)?;
        }
        Ok(length)
    }

    /// The hosted runtime has no console window: the answer is a null handle.
    pub fn console_window(_context: &mut ServiceContext<'_>) -> Outcome<u64> {
        Ok(0)
    }

    pub fn set_console_title_wide(context: &mut ServiceContext<'_>, title: u64) -> Outcome<bool> {
        if title == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let units = read_wide_units(context.memory, title, -1)?;
        context.state.console().title = units;
        Ok(true)
    }

    pub fn console_title_wide(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        if buffer == 0 || size == 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let title = context.state.console().title.clone();
        let length = title.len() as u32;
        // What fits with its terminator; the answer is the full length even
        // then, so a caller can size its buffer and ask again.
        let room = size.saturating_sub(1) as usize;
        let copied = room.min(title.len());
        for (index, unit) in title[..copied].iter().enumerate() {
            context
                .memory
                .write_u16(buffer + 2 * index as u64, *unit)
                .map_err(crate::cpu::ExitReason::MemoryFault)?;
        }
        context
            .memory
            .write_u16(buffer + 2 * copied as u64, 0)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(length)
    }

    pub fn set_console_title_narrow(context: &mut ServiceContext<'_>, title: u64) -> Outcome<bool> {
        if title == 0 {
            return context
                .state
                .fail(context.teb, ERROR_INVALID_PARAMETER, false);
        }
        let bytes = read_narrow_string(context.memory, title)?;
        // The console code page is UTF-8, so the narrow text is UTF-8.
        let text = String::from_utf8_lossy(&bytes);
        context.state.console().title = text.encode_utf16().collect();
        Ok(true)
    }

    pub fn console_title_narrow(
        context: &mut ServiceContext<'_>,
        buffer: u64,
        size: u32,
    ) -> Outcome<u32> {
        if buffer == 0 || size == 0 {
            return context.state.fail(context.teb, ERROR_INVALID_PARAMETER, 0);
        }
        let title = context.state.console().title.clone();
        let bytes: Vec<u8> = String::from_utf16_lossy(&title).into_bytes();
        let length = bytes.len() as u32;
        let room = size.saturating_sub(1) as usize;
        let copied = room.min(bytes.len());
        context
            .memory
            .write_bytes(buffer, &bytes[..copied])
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        context
            .memory
            .write_u8(buffer + copied as u64, 0)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        Ok(length)
    }

    // What a hosted C program's startup code hands to `main` (#392).
    // `crt_arguments.rs` says what is documented, inferred and Xenora's choice.

    pub fn argc_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Argc)
    }

    pub fn argv_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Argv)
    }

    pub fn environ_pointer(context: &mut ServiceContext<'_>) -> Outcome<u64> {
        let mut arguments = context.state.crt_arguments();
        arguments.address(context.memory, crt_arguments::Variable::Environ)
    }

    pub fn configure_narrow_argv(context: &mut ServiceContext<'_>, mode: i32) -> Outcome<i32> {
        context
            .state
            .crt_arguments()
            .configure(context.memory, mode)
    }

    pub fn initialize_narrow_environment(context: &mut ServiceContext<'_>) -> Outcome<i32> {
        let entries = context.state.environment_block_entries();
        // The arguments guard is taken before the CRT environment's here and
        // at every other site that needs both, so no two locks ever order
        // against each other.
        let mut arguments = context.state.crt_arguments();
        let mut crt_environment = context
            .state
            .crt_environment
            .lock()
            .expect("crt environment");
        arguments.initialize_environment(context.memory, &entries, &mut crt_environment)
    }
