#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeapDescriptor {
    heap_type: u32,
    count: u32,
    flags: u32,
    node_mask: u32,
    requested_address: u64,
    byte_span: u64,
}

/// Input layout of the descriptor a caller passes to `CreateDescriptorHeap`.
///
/// The layout is chosen by the caller, never by how the bytes look. A caller
/// that declares the public 16-byte `D3D12_DESCRIPTOR_HEAP_DESC` owns exactly
/// those 16 bytes, and a caller that declares the experimental 32-byte
/// candidate owns all 32. Bytes past a caller's descriptor are not read to
/// decide which layout it meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapLayout {
    /// The public 16-byte `D3D12_DESCRIPTOR_HEAP_DESC`: four 32-bit words for
    /// type, count, flags and node mask.
    Standard16,
    /// Experimental candidate, inferred from local traces and not a verified
    /// Xbox ABI: the standard words followed by a 64-bit requested CPU address
    /// and a 64-bit byte span.
    Extended32,
}

impl HeapLayout {
    const fn len(self) -> usize {
        match self {
            Self::Standard16 => 16,
            Self::Extended32 => 32,
        }
    }

    const fn trace_name(self) -> &'static str {
        match self {
            Self::Standard16 => "Standard16",
            Self::Extended32 => "Extended32",
        }
    }
}

fn parse_heap_descriptor(raw: &[u8], layout: HeapLayout) -> Option<HeapDescriptor> {
    if raw.len() < layout.len() {
        return None;
    }
    let read64 = |offset| Some(u64::from_le_bytes(raw[offset..offset + 8].try_into().ok()?));
    Some(HeapDescriptor {
        heap_type: read32(raw, 0),
        count: read32(raw, 4),
        flags: read32(raw, 8),
        node_mask: read32(raw, 12),
        requested_address: if layout == HeapLayout::Extended32 {
            read64(16)?
        } else {
            0
        },
        byte_span: if layout == HeapLayout::Extended32 {
            read64(24)?
        } else {
            0
        },
    })
}

/// Bit separating GPU descriptor handles from CPU ones in the graphics
/// model (`graphics::handles` keeps the same boundary private there).
/// CPU token ranges stay below it: a handle at or past it decodes as a
/// GPU handle, not a CPU descriptor.
const GPU_DESCRIPTOR_SPACE: u64 = 1 << 63;

/// End of the half-open range `[base, base + span)`, or `None` when the
/// range wraps the guest address space. Heap creation fails closed on
/// `None` instead of wrapping into a false non-overlap or an alias of
/// low guest memory, which the unchecked additions this replaces could
/// do (a panic in debug builds, a silent wrap in release ones).
fn heap_range_end(base: u64, span: u64) -> Option<u64> {
    base.checked_add(span)
}

/// Whether `[base, base + span)` overlaps `[other_base, other_base +
/// other_span)`. A range whose end wraps counts as overlapping, so
/// creation is refused rather than admitted under a wrapped end.
fn heap_ranges_overlap(base: u64, span: u64, other_base: u64, other_span: u64) -> bool {
    match (heap_range_end(base, span), heap_range_end(other_base, other_span)) {
        (Some(end), Some(other_end)) => base < other_end && other_base < end,
        _ => true,
    }
}

/// How the heap-start vtable methods return their eight-byte handles. This is
/// a property of the whole session: every heap shares one vtable, so a caller
/// reads a handle the same way whichever input layout created the heap. It is
/// deliberately independent of [`HeapLayout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapHandleAbi {
    /// The Win64 aggregate return: `GetCPUDescriptorHandleForHeapStart`
    /// returns the eight-byte handle in `RAX`.
    Register,
    /// The authored desktop fixture form: the handle is written through the
    /// caller's output pointer, which is returned.
    OutputPointer,
}

/// Which input layout each `CreateDescriptorHeap` call site declares.
///
/// A call site is identified by the guest return address found just above its
/// stack frame when the service is entered. Unlisted call sites use the
/// session default. The layout is never inferred from the descriptor bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HeapLayoutPolicy {
    default: HeapLayout,
    standard_callers: Vec<u64>,
    extended_callers: Vec<u64>,
}

const HEAP_LAYOUT_VAR: &str = "XENORA_CLXXII_HEAP_LAYOUT";
const HEAP_STANDARD_CALLERS_VAR: &str = "XENORA_CLXXII_STANDARD_HEAP_CALLERS";
const HEAP_EXTENDED_CALLERS_VAR: &str = "XENORA_CLXXII_EXTENDED_HEAP_CALLERS";
const HEAP_HANDLE_ABI_VAR: &str = "XENORA_CLXXII_HEAP_HANDLE_ABI";

/// Comma-separated guest return addresses. Each entry is hexadecimal with an
/// optional `0x` prefix or decimal, exactly as the heap trace prints it.
fn parse_caller_list(raw: &str) -> Result<Vec<u64>, String> {
    raw.split(',')
        .filter(|entry| !entry.trim().is_empty())
        .map(|entry| {
            let entry = entry.trim();
            let digits = entry
                .strip_prefix("0x")
                .or_else(|| entry.strip_prefix("0X"));
            match digits {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => entry.parse(),
            }
            .map_err(|_| format!("unrecognized guest address {entry:?}"))
        })
        .collect()
}

/// The older switches are enabled by any value, including `0`. Keep that
/// meaning so an existing command line behaves exactly as before.
fn env_var_present(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

impl HeapLayoutPolicy {
    /// Read the explicit per-call-site policy. A malformed list is reported
    /// once and disables that list rather than silently dropping entries.
    fn from_env() -> Self {
        let read_list = |name: &str, what: &str| {
            let Some(raw) = std::env::var_os(name) else {
                return Vec::new();
            };
            let text = raw.to_string_lossy();
            match parse_caller_list(&text) {
                Ok(list) => list,
                Err(error) => {
                    eprintln!("[phoenix-clxxii] ignoring {name}={text:?}: {error} ({what})");
                    Vec::new()
                }
            }
        };
        Self {
            default: session_heap_layout(),
            standard_callers: read_list(
                HEAP_STANDARD_CALLERS_VAR,
                "expected the public 16-byte callers",
            ),
            extended_callers: read_list(
                HEAP_EXTENDED_CALLERS_VAR,
                "expected the 32-byte candidate callers",
            ),
        }
    }

    fn select(&self, return_address: Option<u64>) -> HeapLayout {
        let Some(address) = return_address else {
            return self.default;
        };
        if self.standard_callers.contains(&address) {
            HeapLayout::Standard16
        } else if self.extended_callers.contains(&address) {
            HeapLayout::Extended32
        } else {
            self.default
        }
    }
}

/// Session default when a call site is not listed and no explicit layout is
/// configured. Without `XENORA_CLXXII_HEAP_LAYOUT`, the older
/// `XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning so existing
/// command lines are unchanged.
fn session_heap_layout() -> HeapLayout {
    if let Some(raw) = std::env::var_os(HEAP_LAYOUT_VAR) {
        return match raw.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "standard" | "standard16" => HeapLayout::Standard16,
            "extended" | "extended32" => HeapLayout::Extended32,
            _ => {
                eprintln!(
                    "[phoenix-clxxii] ignoring {HEAP_LAYOUT_VAR}={raw:?}: expected standard or extended"
                );
                HeapLayout::Standard16
            }
        };
    }
    if env_var_present("XENORA_CXXX_EXTENDED_HEAP") {
        HeapLayout::Extended32
    } else {
        HeapLayout::Standard16
    }
}

/// Session-wide handle-return ABI. Without `XENORA_CLXXII_HEAP_HANDLE_ABI`,
/// the older `XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning.
fn session_heap_handle_abi() -> HeapHandleAbi {
    if let Some(raw) = std::env::var_os(HEAP_HANDLE_ABI_VAR) {
        return match raw.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "rax" | "register" => HeapHandleAbi::Register,
            "out-pointer" | "pointer" => HeapHandleAbi::OutputPointer,
            _ => {
                eprintln!(
                    "[phoenix-clxxii] ignoring {HEAP_HANDLE_ABI_VAR}={raw:?}: expected rax or out-pointer"
                );
                HeapHandleAbi::OutputPointer
            }
        };
    }
    if env_var_present("XENORA_CXXX_EXTENDED_HEAP") {
        HeapHandleAbi::Register
    } else {
        HeapHandleAbi::OutputPointer
    }
}

/// The guest return address of the service call, or `None` when the stack
/// slot is unreadable or holds no code address.
fn caller_return_address(m: &GuestMemory, a: &Win64Args) -> Option<u64> {
    m.read_u64(a.rsp).ok().filter(|address| *address != 0)
}

/// `8efb471d-616c-4f49-90f7-127b7b63fa51`, the text order of a GUID in memory.
fn guid_text(iid: &[u8; 16]) -> String {
    let word = |at| u16::from_le_bytes([iid[at], iid[at + 1]]);
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_le_bytes([iid[0], iid[1], iid[2], iid[3]]),
        word(4),
        word(6),
        iid[8],
        iid[9],
        iid[10],
        iid[11],
        iid[12],
        iid[13],
        iid[14],
        iid[15]
    )
}

fn new_rtv_heap(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let trace = std::env::var_os("XENORA_CXXX_HEAP_TRACE").is_some();
    let policy = HeapLayoutPolicy::from_env();
    let return_address = caller_return_address(m, a);
    let layout = policy.select(return_address);
    let mut reason = "none";
    let result = new_rtv_heap_core(state, objects, vt, a, m, layout, &mut reason);
    if trace {
        eprintln!(
            "[phoenix-cxxx] CreateDescriptorHeap device={:#x} layout={} return={} desc_ptr={:#x} iid={} output={:#x} {} hresult={} reason={reason}",
            a.rcx,
            layout.trace_name(),
            return_address.map_or_else(|| "none".to_owned(), |address| format!("{address:#x}")),
            a.rdx,
            heap_caller_identity(m, a),
            a.r9,
            HeapCallerBytes::read(m, a.rdx),
            match &result {
                Ok(hr) => format!("{hr:#010x}"),
                Err(error) => format!("trap={error:?}"),
            }
        );
    }
    result
}

/// Interface identity of a heap creation call, for the trace only: the
/// requested IID in text order, or why it could not be read.
fn heap_caller_identity(m: &GuestMemory, a: &Win64Args) -> String {
    if a.r8 == 0 {
        return "iid=none".to_owned();
    }
    let mut iid = [0u8; 16];
    match m.read_bytes(a.r8, &mut iid) {
        Ok(()) => format!("iid={}", guid_text(&iid)),
        Err(_) => "iid=unreadable".to_owned(),
    }
}

/// The bytes at the descriptor pointer, for the trace only. The first four
/// words are every layout's descriptor. The last four are read when mapped so
/// the log shows what follows a `Standard16` caller's descriptor, but they
/// never take part in selecting or validating a layout.
struct HeapCallerBytes {
    head: [Option<u32>; 4],
    tail: [Option<u32>; 4],
}

impl HeapCallerBytes {
    fn read(m: &GuestMemory, at: u64) -> Self {
        let word = |index: usize| {
            let mut bytes = [0u8; 4];
            at.checked_add((index * 4) as u64)
                .and_then(|address| m.read_bytes(address, &mut bytes).ok())
                .map(|_| u32::from_le_bytes(bytes))
        };
        let all: Vec<Option<u32>> = (0..8).map(word).collect();
        Self {
            head: [all[0], all[1], all[2], all[3]],
            tail: [all[4], all[5], all[6], all[7]],
        }
    }
}

impl std::fmt::Display for HeapCallerBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "desc_words=[")?;
        for (index, word) in self.head.iter().enumerate() {
            if index > 0 {
                write!(f, ",")?;
            }
            match word {
                Some(value) => write!(f, "{value:08x}")?,
                None => write!(f, "unreadable")?,
            }
        }
        write!(f, "] following=[")?;
        for (index, word) in self.tail.iter().enumerate() {
            if index > 0 {
                write!(f, ",")?;
            }
            match word {
                Some(value) => write!(f, "{value:08x}")?,
                None => write!(f, "unreadable")?,
            }
        }
        write!(f, "]")
    }
}

#[cfg(test)]
fn new_rtv_heap_inner(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    layout: HeapLayout,
) -> Result<u64, ExitReason> {
    let mut reason = "none";
    new_rtv_heap_core(state, objects, vt, a, m, layout, &mut reason)
}

fn new_rtv_heap_core(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    layout: HeapLayout,
    reason: &mut &'static str,
) -> Result<u64, ExitReason> {
    macro_rules! reject {
        ($hr:expr, $why:literal) => {{
            *reason = $why;
            return Ok($hr);
        }};
    }
    if a.r9 == 0 {
        reject!(INVALID, "null output pointer");
    }
    m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    if read_iid(m, a.r8)? != Some(RTV_HEAP) {
        reject!(NO_INTERFACE, "unsupported descriptor heap IID");
    }
    if a.rdx == 0 {
        reject!(INVALID, "null heap descriptor");
    }
    let mut d = [0u8; 32];
    // Read exactly the bytes the caller's declared layout owns.
    m.read_bytes(a.rdx, &mut d[..layout.len()])
        .map_err(ExitReason::MemoryFault)?;
    let desc = parse_heap_descriptor(&d, layout).ok_or(FAULT)?;
    let HeapDescriptor {
        heap_type,
        count,
        flags,
        node_mask,
        requested_address,
        byte_span,
    } = desc;
    if !(1..=MAX_COM_HEAP_DESCRIPTORS).contains(&count) {
        reject!(
            UNSUPPORTED,
            "descriptor count outside experimental capacity"
        );
    }
    if node_mask > 1 {
        reject!(UNSUPPORTED, "unsupported node mask");
    }
    if layout == HeapLayout::Extended32 {
        let expected = u64::from(count) * RTV_INCREMENT;
        if byte_span != 0 && byte_span != expected
            || requested_address != 0 && byte_span != expected
        {
            reject!(
                INVALID,
                "byte span differs from descriptor count times increment"
            );
        }
        if requested_address != 0 {
            if requested_address % RTV_INCREMENT != 0 {
                reject!(INVALID, "requested address is not increment aligned");
            }
            if requested_address.checked_add(byte_span).is_none() {
                reject!(INVALID, "requested range overflows guest address space");
            }
            let Ok(size) = usize::try_from(byte_span) else {
                reject!(INVALID, "byte span does not fit host size")
            };
            if m.check_write(requested_address, size).is_err() {
                reject!(
                    INVALID,
                    "requested range is not wholly writable guest memory"
                );
            }
        }
        if requested_address >= 0x6000_0000_0000 {
            reject!(INVALID, "requested address overlaps reserved token space");
        }
    }
    if matches!(heap_type, 2 | 3) {
        if flags != 0 {
            reject!(UNSUPPORTED, "RTV or DSV heap cannot be shader visible");
        }
    } else if matches!(heap_type, 0 | 1) {
        if flags > 1 {
            reject!(UNSUPPORTED, "unsupported shader heap flags");
        }
    } else {
        reject!(UNSUPPORTED, "unsupported heap type");
    }
    let mut o = objects.lock().unwrap();
    let Some(dev) = o.0.get(&a.rcx) else {
        reject!(INVALID, "device object not found");
    };
    if dev.kind != Kind::Device {
        reject!(INVALID, "receiver is not a device");
    }
    if dev.references == u32::MAX {
        reject!(OUT_OF_MEMORY, "device reference count exhausted");
    }
    let dev_handle = dev.handle;
    // In the extended form, a zero requested address and a complete span
    // requests a new writable guest range. The COM object owns its lifetime.
    // A standard descriptor names no range, so it never owns guest backing.
    // Ranges above 4 MiB are demand-backed sparse HostCom regions, not a
    // dense host allocation of the full span (see
    // `map_descriptor_backing_allocation`); release by exact base through
    // `release_heap_allocation` is unchanged.
    let backing = if layout == HeapLayout::Extended32 && requested_address == 0 && byte_span != 0 {
        let Ok(size) = usize::try_from(byte_span) else {
            reject!(INVALID, "byte span does not fit host size");
        };
        match m.map_descriptor_backing_allocation(size) {
            Ok(address) => Some(address),
            Err(_) => reject!(OUT_OF_MEMORY, "writable guest backing allocation failed"),
        }
    } else {
        None
    };
    let cpu_address = backing.unwrap_or(requested_address);
    macro_rules! refuse_heap {
        ($hr:expr, $why:literal) => {{
            *reason = $why;
            if let Some(address) = backing {
                m.release_heap_allocation(PROCESS_HEAP, address);
            }
            return Ok($hr);
        }};
    }
    let requested_span = u64::from(count) * RTV_INCREMENT;
    if cpu_address != 0
        && o.0
            .values()
            .filter_map(|obj| obj.rtv.as_ref())
            .any(|other| {
                heap_ranges_overlap(
                    cpu_address,
                    requested_span,
                    other.base,
                    other.slots.len() as u64 * RTV_INCREMENT,
                )
            })
    {
        refuse_heap!(INVALID, "CPU range overlaps an RTV or DSV heap");
    }
    if cpu_address != 0
        && state
            .graphics
            .lock()
            .unwrap()
            .cpu_descriptor_range_overlaps(cpu_address, requested_span)
    {
        refuse_heap!(INVALID, "CPU range overlaps a shader descriptor heap");
    }
    if matches!(heap_type, 0 | 1) {
        let mut g = state.graphics.lock().unwrap();
        let h = match g.create_com_descriptor_heap_at(
            dev_handle,
            heap_type,
            count,
            flags == 1,
            (cpu_address != 0).then_some(cpu_address),
        ) {
            Ok(handle) => handle,
            Err(GraphicsError::InvalidDescriptor) => {
                refuse_heap!(INVALID, "graphics heap address conflict")
            }
            Err(GraphicsError::Unsupported("descriptor heap allocation failed")) => {
                refuse_heap!(OUT_OF_MEMORY, "graphics descriptor slot allocation failed");
            }
            Err(_) => refuse_heap!(UNSUPPORTED, "graphics heap model rejected descriptor"),
        };
        // The CPU handles guests receive (and dereference) start at the
        // heap's effective CPU base: its pooled byte base when it holds a
        // shared-pool range, else its own `id << 32` space. Mapping or
        // alias-checking any other base leaves the minted range unmapped.
        let synthetic_base = (cpu_address == 0).then(|| {
            g.cpu_descriptor_handle_for_heap_start(h)
                .map(|handle| handle.0)
                .unwrap_or(u64::from(h.id) << 32)
        });
        if let Some(synthetic_base) = synthetic_base {
            // Synthetic ranges share the RTV token space (`heap_id << 32`
            // reaches the token base `0x6000_0000_0000` at id `0x6000`):
            // refuse a heap aliasing a live RTV/DSV heap instead of
            // mapping guest memory over both.
            let synthetic_span = u64::from(count) * RTV_INCREMENT;
            let aliases_rtv = o
                .0
                .values()
                .filter_map(|obj| obj.rtv.as_ref())
                .any(|other| {
                    heap_ranges_overlap(
                        synthetic_base,
                        synthetic_span,
                        other.base,
                        other.slots.len() as u64 * RTV_INCREMENT,
                    )
                });
            if aliases_rtv {
                g.destroy_descriptor_heap(h).map_err(|_| FAULT)?;
                refuse_heap!(INVALID, "synthetic heap range overlaps an RTV or DSV heap");
            }
        }
        match allocate(m, &mut o, Kind::ViewHeap, h, Some(a.rcx), vt) {
            Ok(Some(ptr)) => {
                o.0.get_mut(&ptr).ok_or(FAULT)?.descriptor_backing = backing;
                if let Some(base) = synthetic_base {
                    // Synthetic handle bases are not guest mappings; console
                    // guests write descriptor structs directly into heap
                    // memory, so map the handle range (best-effort: host
                    // slots stay authoritative for binds). Ranges above
                    // 4 MiB are demand-backed sparse regions, not a dense
                    // host allocation of the full span (see
                    // `map_descriptor_heap_range`).
                    let span = u64::from(count) * RTV_INCREMENT;
                    // A wrapped range would alias low guest memory when
                    // mapped; skip it (host slots stay authoritative).
                    if heap_range_end(base, span).is_none() {
                        eprintln!(
                            "[descriptor-heap] guest mapping skipped base={base:#x} span={span:#x}: range wraps guest address space"
                        );
                    } else if let Ok(size) = usize::try_from(span) {
                        if let Err(e) = m.map_descriptor_heap_range(
                            base,
                            size,
                            crate::memory::MemoryPermissions::READ_WRITE,
                        ) {
                            eprintln!(
                                "[descriptor-heap] guest mapping skipped base={base:#x} span={span:#x}: {e:?}"
                            );
                        }
                    }
                }
                m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
                return Ok(0);
            }
            result => {
                *reason = "COM heap object allocation failed";
                g.destroy_descriptor_heap(h).map_err(|_| FAULT)?;
                if let Some(address) = backing {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                }
                return match result {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }
    // Extended RTV/DSV ranges use validated guest addresses as CPU handles.
    // Desktop heaps retain opaque monotonically assigned CPU tokens.
    let Some(token_base) =
        o.1.checked_mul(4096)
            .and_then(|x| x.checked_add(0x6000_0000_0000))
    else {
        refuse_heap!(OUT_OF_MEMORY, "RTV token space exhausted");
    };
    let span = u64::from(count) * RTV_INCREMENT;
    let token_pages = span.div_ceil(4096).max(1);
    let Some(next) = o.1.checked_add(token_pages) else {
        refuse_heap!(OUT_OF_MEMORY, "RTV token space exhausted");
    };
    let base = if cpu_address != 0 {
        cpu_address
    } else {
        token_base
    };
    // A token range must stay below the GPU handle space: past it, its
    // handles decode as GPU handles in the graphics model. The checked
    // token arithmetic above only bounds the range below 2^64.
    if cpu_address == 0
        && heap_range_end(base, span).is_none_or(|end| end > GPU_DESCRIPTOR_SPACE)
    {
        refuse_heap!(OUT_OF_MEMORY, "RTV token space exhausted");
    }
    if o.0
        .values()
        .filter_map(|obj| obj.rtv.as_ref())
        .any(|other| {
            heap_ranges_overlap(
                base,
                span,
                other.base,
                other.slots.len() as u64 * RTV_INCREMENT,
            )
        })
    {
        refuse_heap!(INVALID, "RTV or DSV CPU range overlaps existing heap");
    }
    // Token bases share the synthetic handle space shader heaps use
    // (`heap_id << 32`, reaching `0x6000_0000_0000` at heap id `0x6000`):
    // refuse a token range aliasing a live shader heap instead of
    // mapping guest memory over both. Explicit-address ranges were
    // already checked above; token ranges were not.
    if cpu_address == 0
        && state
            .graphics
            .lock()
            .unwrap()
            .cpu_descriptor_range_overlaps(base, span)
    {
        refuse_heap!(INVALID, "CPU range overlaps a shader descriptor heap");
    }
    let mut slots = Vec::new();
    if slots.try_reserve_exact(count as usize).is_err() {
        refuse_heap!(OUT_OF_MEMORY, "RTV or DSV slots allocation failed");
    }
    slots.resize(count as usize, None);
    let result = allocate(
        m,
        &mut o,
        Kind::RtvHeap,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    );
    let ptr = match result {
        Ok(Some(ptr)) => ptr,
        Ok(None) => refuse_heap!(OUT_OF_MEMORY, "COM heap object allocation failed"),
        Err(error) => {
            if let Some(address) = backing {
                m.release_heap_allocation(PROCESS_HEAP, address);
            }
            return Err(error);
        }
    };
    o.1 = next;
    o.0.get_mut(&ptr).unwrap().rtv = Some(RtvInfo {
        heap_type,
        base,
        // Only DSV heaps carry per-slot depth/stencil view metadata; RTV
        // heaps keep the vector empty so a 200k-slot heap does not pay for
        // a parallel metadata array it can never use.
        dsv_views: if heap_type == 3 {
            vec![None; count as usize]
        } else {
            Vec::new()
        },
        slots,
    });
    o.0.get_mut(&ptr).unwrap().descriptor_backing = backing;
    if cpu_address == 0 {
        // Token bases are synthetic handles, not guest mappings; map the
        // range best-effort so direct guest writes do not fault. A wrapped
        // range is never mapped: it would alias low guest memory. Ranges
        // above 4 MiB are demand-backed sparse regions, not a dense host
        // allocation of the full span (see `map_descriptor_heap_range`).
        if heap_range_end(base, span).is_none() {
            eprintln!(
                "[descriptor-heap] guest mapping skipped base={base:#x} span={span:#x}: range wraps guest address space"
            );
        } else if let Ok(size) = usize::try_from(span) {
            if let Err(e) = m.map_descriptor_heap_range(
                base,
                size,
                crate::memory::MemoryPermissions::READ_WRITE,
            ) {
                eprintln!(
                    "[descriptor-heap] guest mapping skipped base={base:#x} span={span:#x}: {e:?}"
                );
            }
        }
    }
    m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

#[cfg(test)]
mod heap_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    /// `heap_range_end` is the checked replacement for the unchecked
    /// `base + span` additions heap creation used while testing range
    /// overlap: a wrapped end must be reported, never wrapped into a
    /// false non-overlap.
    #[test]
    fn heap_range_end_reports_wrap() {
        assert_eq!(heap_range_end(0x1000, 0x20), Some(0x1020));
        assert_eq!(heap_range_end(0x1000, 0), Some(0x1000));
        assert_eq!(heap_range_end(u64::MAX, 0), Some(u64::MAX));
        assert_eq!(heap_range_end(u64::MAX, 1), None);
        assert_eq!(heap_range_end(u64::MAX - 31, 32), None);
        assert_eq!(heap_range_end(u64::MAX - 32, 32), Some(u64::MAX));
    }

    #[test]
    fn heap_ranges_overlap_is_half_open_and_fails_closed_on_wrap() {
        // Adjacent ranges share no slot.
        assert!(!heap_ranges_overlap(0x1000, 0x20, 0x1020, 0x20));
        assert!(!heap_ranges_overlap(0x1020, 0x20, 0x1000, 0x20));
        // Contained and partial overlaps, from either side.
        assert!(heap_ranges_overlap(0x1000, 0x100, 0x1040, 0x20));
        assert!(heap_ranges_overlap(0x1000, 0x100, 0x10f0, 0x20));
        assert!(heap_ranges_overlap(0x1040, 0x20, 0x1000, 0x100));
        // A range whose end wraps counts as overlapping (creation then
        // fails closed) whichever side wraps.
        assert!(heap_ranges_overlap(u64::MAX - 31, 32, 0x1000, 0x20));
        assert!(heap_ranges_overlap(0x1000, 0x20, u64::MAX - 31, 32));
    }

    /// Shared device setup for the token-aliasing tests: a device object
    /// plus the argument block every `new_rtv_heap_inner` caller builds.
    fn heap_test_device(
        state: &Arc<ServicesState>,
        objects: &Mutex<Objects>,
    ) -> (GuestMemory, Win64Args) {
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(state, objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        (memory, args)
    }

    fn heap_write_rtv_desc(memory: &mut GuestMemory, args: &Win64Args) {
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
    }

    /// An RTV heap whose synthetic token range aliases a live shader
    /// heap must be refused, not mapped over it. Token bases start at
    /// `0x6000_0000_0000`, the synthetic base of shader heap id `0x6000`;
    /// the pre-created shader heap below sits exactly there.
    #[test]
    fn heap_rtv_token_range_aliasing_shader_heap_is_refused() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let (mut memory, args) = heap_test_device(&state, &objects);
        let device_handle = objects.lock().unwrap().0.get(&args.rcx).unwrap().handle;
        state
            .graphics
            .lock()
            .unwrap()
            .create_com_descriptor_heap_at(device_handle, 0, 64, true, Some(0x6000_0000_0000))
            .unwrap();
        heap_write_rtv_desc(&mut memory, &args);
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16,
                &mut reason
            )
            .unwrap(),
            INVALID
        );
        assert_eq!(reason, "CPU range overlaps a shader descriptor heap");
        assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
    }

    /// The same RTV creation succeeds when no shader heap aliases its
    /// token range.
    /// A pooled shader-visible heap's CPU handles start at its pooled byte
    /// base, not at `id << 32`: the guest range minted by
    /// `HeapCpuStartAbi` must be mapped guest memory, or title code that
    /// writes descriptor records in place (32-byte stores) faults on the
    /// very first slot past the heap start.
    #[test]
    fn pooled_view_heap_cpu_range_is_guest_mapped() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let (mut memory, args) = heap_test_device(&state, &objects);
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        let cpu_base_of = |memory: &GuestMemory| {
            let ptr = memory.read_u64(args.r9).unwrap();
            let o = objects.lock().unwrap();
            let object = o.0.get(&ptr).unwrap();
            assert_eq!(object.kind, Kind::ViewHeap);
            state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(object.handle)
                .unwrap()
                .0
        };
        // First heap takes pooled slots [0, 64); the second heap's pooled
        // byte base is therefore 64 * 32, the shape (not the magnitude) of
        // the faulting range at 0x2602000.
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16,
                &mut reason
            )
            .unwrap(),
            0
        );
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16,
                &mut reason
            )
            .unwrap(),
            0
        );
        let base = cpu_base_of(&memory);
        assert_eq!(base, 64 * RTV_INCREMENT, "second heap is pooled");
        let record = [0xa5u8; 32];
        let at = base + 0x1e0;
        memory.write_bytes(at, &record).unwrap();
        let mut back = [0u8; 32];
        memory.read_bytes(at, &mut back).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn heap_rtv_token_heap_without_alias_is_created() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let (mut memory, args) = heap_test_device(&state, &objects);
        heap_write_rtv_desc(&mut memory, &args);
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        assert_ne!(memory.read_u64(args.r9).unwrap(), 0);
    }

    /// A shader-visible heap's minted CPU range must be guest-mapped in
    /// full: guests dereference the CPU base (plus slot offsets) directly
    /// when copying descriptor structs. The base is the heap's effective
    /// CPU base (pooled byte base for a pooled heap), not `id << 32`.
    #[test]
    fn heap_shader_heap_mints_mapped_cpu_range() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let (mut memory, args) = heap_test_device(&state, &objects);
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16,
                &mut reason
            )
            .unwrap(),
            0
        );
        let ptr = memory.read_u64(args.r9).unwrap();
        assert_ne!(ptr, 0);
        let base = {
            let o = objects.lock().unwrap();
            let handle = o.0.get(&ptr).unwrap().handle;
            state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(handle)
                .unwrap()
                .0
        };
        memory.check_write(base, 64 * 32).unwrap();
        let slot15 = base + 15 * 32;
        memory.write_bytes(slot15, &[0xab; 32]).unwrap();
        let mut back = [0u8; 32];
        memory.read_bytes(slot15, &mut back).unwrap();
        assert_eq!(back, [0xab; 32]);
    }

    /// A token heap above the 4 MiB dense threshold maps its CPU range
    /// demand-backed sparse instead of a dense host allocation of the
    /// full span: the far end reads zero and round-trips a descriptor
    /// write, and no dense fast-path span is offered over the range.
    #[test]
    fn heap_large_rtv_token_range_is_sparse_and_writable_at_far_end() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let (mut memory, args) = heap_test_device(&state, &objects);
        let count: u32 = 200_000; // 6.4 MiB at RTV_INCREMENT, above 4 MiB.
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&count.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16,
                &mut reason
            )
            .unwrap(),
            0,
            "reason={reason}"
        );
        let ptr = memory.read_u64(args.r9).unwrap();
        assert_ne!(ptr, 0);
        let base = {
            let o = objects.lock().unwrap();
            o.0.get(&ptr).unwrap().rtv.as_ref().unwrap().base
        };
        let span = u64::from(count) * RTV_INCREMENT;
        assert!(memory.dense_read_span(base, 8).is_none(), "sparse range");
        let last = base + span - 32;
        let mut back = [0u8; 32];
        memory.read_bytes(last, &mut back).unwrap();
        assert_eq!(back, [0u8; 32]);
        memory.write_bytes(last, &[0xcd; 32]).unwrap();
        memory.read_bytes(last, &mut back).unwrap();
        assert_eq!(back, [0xcd; 32]);
    }
}
