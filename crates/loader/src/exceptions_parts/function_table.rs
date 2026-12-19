/// One image's function table: the image span and its `RUNTIME_FUNCTION` array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FunctionTable {
    base: u64,
    size: u64,
    table: u64,
    count: u64,
}

impl FunctionTable {
    /// Base address of the image this table describes, for release when the
    /// image unloads.
    pub(crate) fn image_base(&self) -> u64 {
        self.base
    }
}

pub(crate) fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// Refuse a guest structure at `address` whose `size` bytes would wrap the
/// address space, so field offsets inside it cannot overflow.
fn span(address: u64, size: u64) -> Result<(), ExitReason> {
    address
        .checked_add(size)
        .map(|_| ())
        .ok_or(fault(MemoryError::Overflow))
}

/// The most an `UNWIND_INFO` can span: its header, 256 code slots and a
/// trailing handler RVA or chained 12-byte entry.
const UNWIND_INFO_SPAN: u64 = 4 + 2 * 256 + 12;

/// Fixed bytes of one unwind-info chain link: header, whole aligned unwind
/// codes, and the trailing handler RVA or chained RUNTIME_FUNCTION entry.
/// Language-specific handler data is variable-sized and intentionally excluded.
fn fixed_unwind_span(header: u32) -> u64 {
    let bytes = header.to_le_bytes();
    let count = u64::from(bytes[2]);
    let codes = (count + 1) & !1;
    let flags = bytes[0] >> 3;
    let trailing = if flags & UNW_FLAG_CHAININFO != 0 {
        12
    } else if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
        4
    } else {
        0
    };
    4 + 2 * codes + trailing
}

pub(crate) fn at(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset).ok_or(fault(MemoryError::Overflow))
}

/// Read and check data directory 3 of a mapped image and record its function
/// table. A malformed table is refused here rather than missed at run time.
pub(crate) fn register_exception_directory(
    bytes: &[u8],
    base: u64,
    size_of_image: u32,
    memory: &mut GuestMemory,
) -> Result<u64, String> {
    register_exception_directory_impl(bytes, base, size_of_image, memory, None)
}

/// Read and check data directory 3 using the parsed image's committed header
/// and section backing, then record its function table.
pub(crate) fn register_exception_directory_for_image(
    pe: &ParsedPe,
    bytes: &[u8],
    base: u64,
    memory: &mut GuestMemory,
) -> Result<u64, String> {
    let backing = MappedImageBacking::new(pe);
    register_exception_directory_impl(bytes, base, pe.size_of_image, memory, Some(&backing))
}

fn register_exception_directory_impl(
    bytes: &[u8],
    base: u64,
    size_of_image: u32,
    memory: &mut GuestMemory,
    backing: Option<&MappedImageBacking>,
) -> Result<u64, String> {
    let u32_at = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let Some(lfanew) = u32_at(0x3C) else {
        return Ok(0);
    };
    let coff = lfanew as usize + 4;
    let optional = coff + 20;
    let optional_len = bytes
        .get(coff + 16..coff + 18)
        .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
    // PE32+: NumberOfRvaAndSizes at 108, the exception directory at 136.
    if optional_len < 144 || u32_at(optional + 108).unwrap_or(0) < 4 {
        return Ok(0);
    }
    let (Some(rva), Some(size)) = (u32_at(optional + 136), u32_at(optional + 140)) else {
        return Ok(0);
    };
    if rva == 0 && size == 0 {
        return Ok(0);
    }
    let bad = |why: &str| Err(format!("malformed exception directory: {why}"));
    if size == 0 || !size.is_multiple_of(12) || !rva.is_multiple_of(4) {
        return bad("its size is not a whole number of 12-byte entries, or it is misaligned");
    }
    if u64::from(rva) + u64::from(size) > u64::from(size_of_image) {
        return bad("it runs past the end of the image");
    }
    if backing.is_some_and(|backing| !backing.covers(rva, u64::from(size))) {
        return bad("its entries are not continuously backed by image memory");
    }
    let table = base + u64::from(rva);
    let count = u64::from(size / 12);
    let mut previous_end = 0;
    for index in 0..count {
        let read = |field: u64| {
            memory
                .read_u32(table + index * 12 + field)
                .map_err(|e| format!("malformed exception directory: entry {index}: {e}"))
        };
        let (begin, end, unwind) = (read(0)?, read(4)?, read(8)?);
        if begin >= end || end > size_of_image {
            return bad(&format!(
                "entry {index} has an empty range or one outside the image"
            ));
        }
        if begin < previous_end {
            return bad(&format!(
                "entry {index} is not sorted after the one before it"
            ));
        }
        if backing.is_some_and(|backing| !backing.covers(begin, u64::from(end - begin))) {
            return bad(&format!(
                "entry {index} has a function range outside committed image memory"
            ));
        }
        let unwind_address = base.checked_add(u64::from(unwind)).ok_or_else(|| {
            format!("malformed exception directory: entry {index}: unwind address overflows")
        })?;
        let unwind_header = memory.read_u32(unwind_address).map_err(|e| {
            format!("malformed exception directory: entry {index}: unwind header: {e}")
        })?;
        let fixed_span = fixed_unwind_span(unwind_header);
        if !unwind.is_multiple_of(4) || u64::from(unwind) + fixed_span > u64::from(size_of_image) {
            return bad(&format!("entry {index} has unwind data outside the image"));
        }
        if backing.is_some_and(|backing| !backing.covers(unwind, fixed_span)) {
            return bad(&format!(
                "entry {index} has unwind data outside committed image memory"
            ));
        }
        previous_end = end;
    }
    memory.function_tables.push(FunctionTable {
        base,
        size: u64::from(size_of_image),
        table,
        count,
    });
    Ok(count)
}

/// `RtlLookupFunctionEntry`: the image base and the guest address of the
/// entry covering `pc`, or `None` for leaf code and addresses in no image.
pub(crate) fn lookup(memory: &GuestMemory, pc: u64) -> Result<Option<(u64, u64)>, ExitReason> {
    let Some(table) = memory
        .function_tables
        .iter()
        .find(|t| pc >= t.base && pc - t.base < t.size)
    else {
        return Ok(None);
    };
    let rva = pc - table.base;
    let (mut low, mut high) = (0, table.count);
    while low < high {
        let middle = (low + high) / 2;
        let entry = table.table + middle * 12;
        let begin = u64::from(memory.read_u32(entry).map_err(fault)?);
        let end = u64::from(memory.read_u32(entry + 4).map_err(fault)?);
        if rva < begin {
            high = middle;
        } else if rva >= end {
            low = middle + 1;
        } else {
            return Ok(Some((table.base, entry)));
        }
    }
    Ok(None)
}

pub(crate) fn in_image(memory: &GuestMemory, pc: u64) -> bool {
    memory
        .function_tables
        .iter()
        .any(|t| pc >= t.base && pc - t.base < t.size)
}

