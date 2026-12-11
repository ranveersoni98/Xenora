/// State shared by the dispatcher and the blocks of one native call: the
/// block it enters and every block reached from it through links.
#[repr(C)]
struct BlockContext {
    memory_ptr: *mut GuestMemory,
    /// Set to 1 by a memory helper when a guest access faults. Translated code
    /// tests this word before committing any further architectural effect.
    faulted: u64,
    /// The engine's verification epoch for this call, or [`STOPPED_EPOCH`]
    /// once no further link may be followed: an exit or fault is recorded, a
    /// store may have written translated guest code, or the shared semantics
    /// ran. The dispatcher then advances the engine's epoch.
    epoch: u64,
    /// Instructions the running block and the blocks after it may still use
    /// beyond what the dispatcher needs left to select a full block. Following
    /// a link charges the length of the block it leaves. 0 while linking is
    /// disabled.
    headroom: u64,
    links_followed: u64,
    /// The [`LinkSlot`] the last exit stub could not follow, or 0.
    missed_slot: u64,
    /// See [`DbtEngine::code_start`].
    code_start: u64,
    code_end: u64,
    /// The runs of [`DbtEngine::code_pages`], unchanged while native code
    /// runs.
    code_pages: *const (u64, u64),
    code_page_runs: usize,
    exit_reason: Option<ExitReason>,
    /// Instructions executed through [`execute_helper`].
    helper_instructions: u64,
    /// Checked guest-memory helper calls made by this native call.
    guest_memory_calls: u64,
    /// Whether helper calls are counted for the profile.
    profile_helpers: bool,
    /// The 32 bytes a 256-bit VEX memory operand moves through: a load helper
    /// fills it and translated code reads it after the fault guard; translated
    /// code fills it before a store helper writes it. One helper call checks
    /// and transfers the whole operand, so a fault leaves no half written.
    vector_scratch: [u128; 2],
    /// Single-entry inline-load cache: the one dense region
    /// `[fast_guest_base, fast_guest_end)` last proven readable by
    /// [`fast_load_probe`], its host base pointer, and the block epoch the
    /// proof was made in. Translated loads compare against these words and
    /// load directly on a hit; see [`fast_load_probe`] for why the host
    /// pointer stays valid for the rest of the epoch. Zero-initialised, which
    /// can never match: a real epoch is never 0 or [`STOPPED_EPOCH`], and the
    /// empty range rejects every address.
    fast_guest_base: u64,
    fast_guest_end: u64,
    fast_host_base: u64,
    fast_epoch: u64,
}

const BLOCK_CTX_VECTOR_SCRATCH_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, vector_scratch) as u32;
// LDR/STR (SIMD, unsigned offset) scale a Q register's offset by 16.
const _: () = assert!(BLOCK_CTX_VECTOR_SCRATCH_OFFSET.is_multiple_of(16));

const BLOCK_CTX_FAST_GUEST_BASE_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_guest_base) as u32;
const BLOCK_CTX_FAST_GUEST_END_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_guest_end) as u32;
const BLOCK_CTX_FAST_HOST_BASE_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_host_base) as u32;
const BLOCK_CTX_FAST_EPOCH_OFFSET: u32 = std::mem::offset_of!(BlockContext, fast_epoch) as u32;

const BLOCK_CTX_FAULTED_OFFSET: u32 = 8;
const _: () = assert!(std::mem::offset_of!(BlockContext, faulted) == 8);
const BLOCK_CTX_EPOCH_OFFSET: u32 = std::mem::offset_of!(BlockContext, epoch) as u32;
const BLOCK_CTX_HEADROOM_OFFSET: u32 = std::mem::offset_of!(BlockContext, headroom) as u32;
const BLOCK_CTX_LINKS_FOLLOWED_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, links_followed) as u32;
const BLOCK_CTX_MISSED_SLOT_OFFSET: u32 = std::mem::offset_of!(BlockContext, missed_slot) as u32;

fn check_guest_address(ctx: *mut BlockContext, address: u64, size: u8) -> bool {
    if x86_exec::canonical_access(address, size) {
        return true;
    }
    fault(ctx, ExitReason::GeneralProtection);
    false
}

/// End the chain before a guest store that may write bytes some cached block
/// was translated from. The test is conservative: it also covers data that
/// shares a page with translated code inside the hull of all cached blocks.
fn note_store(ctx: *mut BlockContext, address: u64, size: u64) {
    unsafe {
        if address < (*ctx).code_end
            && address.saturating_add(size) > (*ctx).code_start
            && CodePages::touches(
                std::slice::from_raw_parts((*ctx).code_pages, (*ctx).code_page_runs),
                address,
                size,
            )
        {
            (*ctx).epoch = STOPPED_EPOCH;
        }
    }
}

/// Count one checked guest-memory access made from translated code.
fn note_guest_memory_call(ctx: *mut BlockContext) {
    unsafe {
        if (*ctx).profile_helpers {
            (*ctx).guest_memory_calls += 1;
        }
    }
}

extern "C" fn write_u64_helper(ctx: *mut BlockContext, addr: u64, val: u64) {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return;
        }
        if !check_guest_address(ctx, addr, 8) {
            return;
        }
        note_store(ctx, addr, 8);
        let mem = &mut *(*ctx).memory_ptr;
        if let Err(e) = mem.guest_write_u64(addr, val) {
            fault(ctx, ExitReason::MemoryFault(e));
        }
    }
}

extern "C" fn read_u64_helper(ctx: *mut BlockContext, addr: u64) -> u64 {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, addr, 8) {
            return 0;
        }
        let mem = &mut *(*ctx).memory_ptr;
        match mem.guest_read_u64(addr) {
            Ok(v) => v,
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

/// Host address of the store helper for an operand of `size` bytes.
fn store_helper(size: u8) -> u64 {
    let helper = match size {
        1 => write_u8_helper as *const (),
        2 => write_u16_helper as *const (),
        4 => write_u32_helper as *const (),
        _ => write_u64_helper as *const (),
    };
    helper as u64
}

/// Host address of the zero-extending load helper for `size` bytes.
fn load_helper(size: u8) -> u64 {
    let helper = match size {
        1 => read_u8_helper as *const (),
        2 => read_u16_helper as *const (),
        4 => read_u32_helper as *const (),
        _ => read_u64_helper as *const (),
    };
    helper as u64
}

fn fault(ctx: *mut BlockContext, reason: ExitReason) {
    unsafe {
        (*ctx).faulted = 1;
        record_exit(ctx, reason);
    }
}

/// Record an exit that ends the native call, so no link is followed after it.
fn record_exit(ctx: *mut BlockContext, reason: ExitReason) {
    unsafe {
        (*ctx).epoch = STOPPED_EPOCH;
        (*ctx).exit_reason = Some(reason);
    }
}

/// Read 16 bytes at any alignment; returned in X0 (low) and X1 (high).
extern "C" fn read_u128_helper(ctx: *mut BlockContext, addr: u64) -> u128 {
    note_guest_memory_call(ctx);
    if !check_guest_address(ctx, addr, 16) {
        return 0;
    }
    let memory = unsafe { &mut *(*ctx).memory_ptr };
    let mut bytes = [0; 16];
    if let Err(error) = memory.guest_read_bytes(addr, &mut bytes) {
        fault(ctx, ExitReason::MemoryFault(error));
    }
    u128::from_le_bytes(bytes)
}

extern "C" fn read_aligned_u128_helper(ctx: *mut BlockContext, addr: u64) -> u128 {
    if !addr.is_multiple_of(16) {
        fault(ctx, ExitReason::GeneralProtection);
        return 0;
    }
    read_u128_helper(ctx, addr)
}

/// Write 16 bytes at any alignment; `value` arrives in X2 (low) and X3 (high).
extern "C" fn write_u128_helper(ctx: *mut BlockContext, addr: u64, value: u128) {
    note_guest_memory_call(ctx);
    if !check_guest_address(ctx, addr, 16) {
        return;
    }
    note_store(ctx, addr, 16);
    let memory = unsafe { &mut *(*ctx).memory_ptr };
    if let Err(error) = memory.guest_write_bytes(addr, &value.to_le_bytes()) {
        fault(ctx, ExitReason::MemoryFault(error));
    }
}

extern "C" fn write_aligned_u128_helper(ctx: *mut BlockContext, addr: u64, value: u128) {
    if !addr.is_multiple_of(16) {
        fault(ctx, ExitReason::GeneralProtection);
        return;
    }
    write_u128_helper(ctx, addr, value);
}

/// Read 32 bytes at any alignment into [`BlockContext::vector_scratch`]. The
/// whole operand is checked and read by one access, as the shared semantics
/// read it, so a fault names the same first bad byte and nothing is written.
extern "C" fn read_u256_helper(ctx: *mut BlockContext, addr: u64) {
    note_guest_memory_call(ctx);
    if !check_guest_address(ctx, addr, 32) {
        return;
    }
    let memory = unsafe { &mut *(*ctx).memory_ptr };
    let mut bytes = [0; 32];
    if let Err(error) = memory.guest_read_bytes(addr, &mut bytes) {
        fault(ctx, ExitReason::MemoryFault(error));
        return;
    }
    let (halves, _) = bytes.as_chunks::<16>();
    unsafe { (*ctx).vector_scratch = [halves[0], halves[1]].map(u128::from_le_bytes) };
}

extern "C" fn read_aligned_u256_helper(ctx: *mut BlockContext, addr: u64) {
    if !addr.is_multiple_of(32) {
        fault(ctx, ExitReason::GeneralProtection);
        return;
    }
    read_u256_helper(ctx, addr);
}

/// Write [`BlockContext::vector_scratch`] as 32 bytes at any alignment.
extern "C" fn write_u256_helper(ctx: *mut BlockContext, addr: u64) {
    note_guest_memory_call(ctx);
    if !check_guest_address(ctx, addr, 32) {
        return;
    }
    note_store(ctx, addr, 32);
    let [low, high] = unsafe { (*ctx).vector_scratch };
    let mut bytes = [0; 32];
    bytes[..16].copy_from_slice(&low.to_le_bytes());
    bytes[16..].copy_from_slice(&high.to_le_bytes());
    let memory = unsafe { &mut *(*ctx).memory_ptr };
    if let Err(error) = memory.guest_write_bytes(addr, &bytes) {
        fault(ctx, ExitReason::MemoryFault(error));
    }
}

extern "C" fn write_aligned_u256_helper(ctx: *mut BlockContext, addr: u64) {
    if !addr.is_multiple_of(32) {
        fault(ctx, ExitReason::GeneralProtection);
        return;
    }
    write_u256_helper(ctx, addr);
}

/// Execute one decoded instruction through the shared semantics.
extern "C" fn execute_helper<const PRESERVE_EPOCH: bool>(
    ctx: *mut BlockContext,
    cpu: *mut CpuState,
    insn: *const Insn,
) {
    unsafe {
        (*ctx).helper_instructions += 1;
        if !PRESERVE_EPOCH {
            // General shared semantics can store translated code without
            // passing through `note_store`.
            (*ctx).epoch = STOPPED_EPOCH;
        }
        // Preserving an epoch never re-enables a chain stopped by an earlier
        // store. Fault and exit paths below always stop the chain.
        match x86_exec::execute(&mut *cpu, &mut *(*ctx).memory_ptr, &*insn) {
            Ok(None) => {}
            Ok(Some(reason)) => record_exit(ctx, reason),
            Err(reason) => fault(ctx, reason),
        }
    }
}

/// Push `value` below `sp` and return the new stack pointer.
extern "C" fn push_helper(ctx: *mut BlockContext, sp: u64, value: u64) -> u64 {
    let Some(address) = sp.checked_sub(8) else {
        fault(ctx, ExitReason::StackUnderflow);
        return sp;
    };
    write_u64_helper(ctx, address, value);
    address
}

extern "C" fn write_u16_helper(ctx: *mut BlockContext, addr: u64, val: u64) {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return;
        }
        if !check_guest_address(ctx, addr, 2) {
            return;
        }
        note_store(ctx, addr, 2);
        let mem = &mut *(*ctx).memory_ptr;
        if let Err(e) = mem.guest_write_u16(addr, val as u16) {
            fault(ctx, ExitReason::MemoryFault(e));
        }
    }
}

extern "C" fn write_u32_helper(ctx: *mut BlockContext, addr: u64, val: u64) {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return;
        }
        if !check_guest_address(ctx, addr, 4) {
            return;
        }
        note_store(ctx, addr, 4);
        let mem = &mut *(*ctx).memory_ptr;
        if let Err(e) = mem.guest_write_u32(addr, val as u32) {
            fault(ctx, ExitReason::MemoryFault(e));
        }
    }
}

extern "C" fn read_u32_helper(ctx: *mut BlockContext, addr: u64) -> u64 {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, addr, 4) {
            return 0;
        }
        let mem = &mut *(*ctx).memory_ptr;
        match mem.guest_read_u32(addr) {
            Ok(v) => u64::from(v),
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

extern "C" fn write_u8_helper(ctx: *mut BlockContext, addr: u64, val: u64) {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return;
        }
        if !check_guest_address(ctx, addr, 1) {
            return;
        }
        note_store(ctx, addr, 1);
        let mem = &mut *(*ctx).memory_ptr;
        if let Err(e) = mem.guest_write_u8(addr, val as u8) {
            fault(ctx, ExitReason::MemoryFault(e));
        }
    }
}

extern "C" fn read_u8_helper(ctx: *mut BlockContext, addr: u64) -> u64 {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, addr, 1) {
            return 0;
        }
        let mem = &mut *(*ctx).memory_ptr;
        match mem.guest_read_u8(addr) {
            Ok(v) => v as u64,
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

extern "C" fn read_u16_helper(ctx: *mut BlockContext, addr: u64) -> u64 {
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, addr, 2) {
            return 0;
        }
        let mem = &mut *(*ctx).memory_ptr;
        match mem.guest_read_u16(addr) {
            Ok(v) => v as u64,
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

/// Probe and load for an eligible inline scalar load (see
/// `Emitter::emit_inline_load`): the emitted code has already computed the
/// effective address in X1 and missed the cached-region check, so this helper
/// performs the access exactly as the `read_u*_helper` for `size` would —
/// same helper-call accounting, same already-recorded-exit shortcut, same
/// canonical-address fault, and on any failure the same
/// `ExitReason::MemoryFault` naming the same first bad byte — and fills the
/// cached-region words when the whole span lies in one readable, non-guard
/// dense region. The next load from that region in this epoch then needs no
/// call at all.
///
/// The cached host pointer stays valid until the epoch changes. Within one
/// epoch no helper can move a dense region's bytes: store helpers write dense
/// bytes in place, read helpers only split a region while consuming a guard
/// page on a fault that ends the block before any further inline load, and
/// the only shared-semantics path that preserves the epoch is the
/// register-only packed arithmetic that cannot touch guest memory. Every
/// other memory-touching path sets `epoch` to [`STOPPED_EPOCH`] before it can
/// mutate anything, which the emitted check treats as a miss.
///
/// `size` arrives in X2 and is 1, 2, 4 or 8; the value is returned zero
/// extended in X0, as the ordinary load helpers return it.
extern "C" fn fast_load_probe(ctx: *mut BlockContext, address: u64, size: u64) -> u64 {
    debug_assert!(matches!(size, 1 | 2 | 4 | 8));
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return 0;
        }
        if !check_guest_address(ctx, address, size as u8) {
            return 0;
        }
        let mem = &mut *(*ctx).memory_ptr;
        if (*ctx).epoch != STOPPED_EPOCH
            && let Some((host_base, guest_base, guest_end)) =
                mem.dense_read_span(address, size)
        {
            (*ctx).fast_guest_base = guest_base;
            (*ctx).fast_guest_end = guest_end;
            (*ctx).fast_host_base = host_base as u64;
            (*ctx).fast_epoch = (*ctx).epoch;
            // The span lies inside the dense allocation, so the unaligned
            // read is in bounds; guest and host are both little-endian.
            let ptr = host_base.add((address - guest_base) as usize);
            return match size {
                1 => u64::from(ptr.read_unaligned()),
                2 => u64::from((ptr as *const u16).read_unaligned()),
                4 => u64::from((ptr as *const u32).read_unaligned()),
                _ => (ptr as *const u64).read_unaligned(),
            };
        }
        // Not one dense readable span (unmapped, forbidden, guard, or
        // straddling regions): the checked guest read reproduces the
        // ordinary load helper's fault exactly.
        let result = match size {
            1 => mem.guest_read_u8(address).map(u64::from),
            2 => mem.guest_read_u16(address).map(u64::from),
            4 => mem.guest_read_u32(address).map(u64::from),
            _ => mem.guest_read_u64(address),
        };
        match result {
            Ok(value) => value,
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

extern "C" fn set_exit_reason_helper(ctx: *mut BlockContext, code: u64) {
    unsafe {
        if code == 1 && (*ctx).exit_reason.is_none() {
            record_exit(ctx, ExitReason::Halt);
        }
    }
}

#[cfg(test)]
mod fast_load_probe_tests {
    use super::*;

    fn ctx_for(memory: &mut GuestMemory) -> BlockContext {
        BlockContext {
            memory_ptr: memory as *mut GuestMemory,
            faulted: 0,
            epoch: 7,
            headroom: 0,
            links_followed: 0,
            missed_slot: 0,
            code_start: u64::MAX,
            code_end: 0,
            code_pages: std::ptr::null(),
            code_page_runs: 0,
            exit_reason: None,
            helper_instructions: 0,
            guest_memory_calls: 0,
            profile_helpers: true,
            vector_scratch: [0; 2],
            fast_guest_base: 0,
            fast_guest_end: 0,
            fast_host_base: 0,
            fast_epoch: 0,
        }
    }

    #[test]
    fn probe_fills_the_cache_and_returns_the_value() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x2000,
                16,
                MemoryPermissions::READ_WRITE,
                &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            )
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        // Unaligned 32-bit load at base + 2.
        assert_eq!(fast_load_probe(&mut ctx, 0x2002, 4), 0x0605_0403);
        assert_eq!(ctx.fast_guest_base, 0x2000);
        assert_eq!(ctx.fast_guest_end, 0x2010);
        assert_eq!(ctx.fast_epoch, 7);
        assert_ne!(ctx.fast_host_base, 0);
        assert_eq!(ctx.faulted, 0);
        assert_eq!(ctx.guest_memory_calls, 1);
        // An 8-bit load inside the same span returns the byte itself.
        assert_eq!(fast_load_probe(&mut ctx, 0x2001, 1), 2);
    }

    #[test]
    fn probe_faults_exactly_like_the_load_helpers() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x2000,
                16,
                MemoryPermissions {
                    read: false,
                    write: false,
                    execute: true,
                },
                &[0u8; 16],
            )
            .unwrap();
        memory
            .map_region(0x3000, 4, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut ctx = ctx_for(&mut memory);

        // Unmapped: the fault names the access address.
        assert_eq!(fast_load_probe(&mut ctx, 0x9000, 8), 0);
        assert_eq!(ctx.faulted, 1);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(
                MemoryError::UnmappedAddress(0x9000)
            ))
        );
        assert_eq!(ctx.fast_epoch, 0);

        // Readable span straddling the end of the 4-byte region at 0x3000:
        // the fault names the first byte past the region, as the resolver
        // reports it.
        ctx.exit_reason = None;
        ctx.faulted = 0;
        assert_eq!(fast_load_probe(&mut ctx, 0x3002, 4), 0);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(
                MemoryError::UnmappedAddress(0x3004)
            ))
        );

        // Execute-only region: a permission fault naming "read".
        ctx.exit_reason = None;
        ctx.faulted = 0;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 4), 0);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(
                MemoryError::PermissionViolation {
                    address: 0x2000,
                    required: "read",
                }
            ))
        );
    }

    #[test]
    fn probe_never_caches_in_a_stopped_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x2000,
                16,
                MemoryPermissions::READ_WRITE,
                &[9u8; 16],
            )
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.epoch = STOPPED_EPOCH;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 1), 9);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.exit_reason, None);
    }
}

