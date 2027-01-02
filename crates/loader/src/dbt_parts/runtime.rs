/// Shared state for the EA watch (`XENORA_WATCH_VA`) and the PC watch
/// (`XENORA_WATCH_PC`): one process-wide `XENORA_WATCH_CAP` budget is spent
/// by whichever watch records an event, so a run with both watches enabled
/// prints a single `cap-reached` marker in total.
struct WatchState {
    va_ranges: Vec<std::ops::RangeInclusive<u64>>,
    pc_ranges: Vec<std::ops::RangeInclusive<u64>>,
    remaining: std::sync::atomic::AtomicUsize,
    pc_dedup: bool,
    pc_seen: std::sync::Mutex<std::collections::HashSet<u64>>,
    pc_suppressed: std::sync::atomic::AtomicUsize,
}

/// The one range syntax both watches share: comma-separated inclusive
/// `0xSTART:0xEND` pairs; any malformed pair (or `START > END`) rejects the
/// whole spec.
fn parse_watch_ranges(spec: &str) -> Option<Vec<std::ops::RangeInclusive<u64>>> {
    let parse = |s: &str| u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    spec.split(',')
        .map(|pair| {
            let (lo, hi) = pair.split_once(':')?;
            let (lo, hi) = (parse(lo)?, parse(hi)?);
            (lo <= hi).then_some(lo..=hi)
        })
        .collect()
}

static WATCH_STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn watch_state() -> Option<&'static WatchState> {
    static WATCH: std::sync::OnceLock<Option<WatchState>> = std::sync::OnceLock::new();
    WATCH.get_or_init(|| {
        // `Some(ranges)` only for a present spec that parsed; an absent or
        // invalid spec leaves that watch with no ranges (and one invalid
        // line when the spec was present but malformed).
        let va_valid_ranges = std::env::var("XENORA_WATCH_VA").ok().map(|spec| {
            parse_watch_ranges(&spec).or_else(|| {
                eprintln!("[watch-va] invalid XENORA_WATCH_VA, disabled");
                None
            })
        });
        let pc_valid_ranges = std::env::var("XENORA_WATCH_PC").ok().map(|spec| {
            parse_watch_ranges(&spec).or_else(|| {
                eprintln!("[watch-pc] invalid XENORA_WATCH_PC, disabled");
                None
            })
        });
        let va_ranges = va_valid_ranges.flatten().unwrap_or_default();
        let pc_ranges = pc_valid_ranges.flatten().unwrap_or_default();
        let va_valid = !va_ranges.is_empty();
        let pc_valid = !pc_ranges.is_empty();
        if !va_valid && !pc_valid {
            return None;
        }
        let pc_dedup = std::env::var("XENORA_WATCH_PC_DEDUP").ok().as_deref() == Some("1");
        let cap = std::env::var("XENORA_WATCH_CAP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256);
        if va_valid {
            eprintln!("[watch-va] coverage=dbt-inline,dbt-probe,dbt-helpers interp=covered (including fallback) transfers=successful-only cap={cap}");
        }
        if pc_valid {
            eprintln!("[watch-pc] coverage=dbt=block-entry interp=per-instruction fallback-inside-dbt=block-entry-only mid-block-dbt=uncovered cap={cap} dedup={}", if pc_dedup { "on" } else { "off" });
        }
        if cap == 0 {
            eprintln!("{}", if va_valid { "[watch-va] cap-reached" } else { "[watch-pc] cap-reached" });
            return None;
        }
        Some(WatchState {
            va_ranges,
            pc_ranges,
            remaining: std::sync::atomic::AtomicUsize::new(cap),
            pc_dedup,
            pc_seen: std::sync::Mutex::new(std::collections::HashSet::new()),
            pc_suppressed: std::sync::atomic::AtomicUsize::new(0),
        })
    }).as_ref()
}

#[inline]
fn va_watch_enabled() -> bool {
    watch_state().is_some_and(|watch| !watch.va_ranges.is_empty())
}

#[inline]
fn pc_watch_enabled() -> bool {
    watch_state().is_some_and(|watch| !watch.pc_ranges.is_empty())
}

// The dispatcher RIP can lag a linked block. Stamp the decoded PC before
// native memory instructions, independently for each execution thread.
thread_local! {
    static INTERP_PC: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static WATCH_PC: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Depth of DBT shared-semantics fallback execution on this thread.
    /// `x86_exec::execute` also runs inside DBT blocks (via
    /// `execute_helper`); those instructions belong to the DBT path, whose
    /// PC watch granularity is block entry, so `watch_instruction`
    /// suppresses per-instruction PC records while this is non-zero. EA
    /// records there keep their existing `via=interp` labelling.
    static IN_DBT_FALLBACK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

// Scope the PC to execution, excluding instruction fetch, host accesses and
// native helpers that use the same GuestMemory routines. Restore on early exits.
pub(crate) struct InterpWatchScope(Option<u64>);

impl Drop for InterpWatchScope {
    fn drop(&mut self) {
        INTERP_PC.set(self.0);
    }
}

struct DbtFallbackScope;

impl DbtFallbackScope {
    fn enter() -> Self {
        IN_DBT_FALLBACK.set(IN_DBT_FALLBACK.get() + 1);
        Self
    }
}

impl Drop for DbtFallbackScope {
    fn drop(&mut self) {
        IN_DBT_FALLBACK.set(IN_DBT_FALLBACK.get() - 1);
    }
}

#[inline]
pub(crate) fn watch_instruction(pc: u64) -> Option<InterpWatchScope> {
    let watch = watch_state()?;
    if IN_DBT_FALLBACK.get() == 0 {
        watch.record_pc(pc, "interp");
    }
    if watch.va_ranges.is_empty() {
        return None;
    }
    Some(InterpWatchScope(INTERP_PC.replace(Some(pc))))
}

#[inline]
pub(crate) fn watch_interp_access(kind: &str, ea: u64, bytes: &[u8]) {
    if let Some(pc) = INTERP_PC.get()
        && !bytes.is_empty()
        && let Some(watch) = watch_state()
    {
        watch.record_va(pc, "interp", kind, ea, bytes);
    }
}

extern "C" fn watch_set_pc(_ctx: *mut BlockContext, pc: u64) {
    WATCH_PC.set(pc);
}

/// DBT block-entry hook for the PC watch, emitted ahead of a block's
/// first instruction; linked entries branch to that same body, so this
/// fires once per block entry however the block was reached.
extern "C" fn watch_pc_block_entry(_ctx: *mut BlockContext, pc: u64) {
    if let Some(watch) = watch_state() {
        watch.record_pc(pc, "dbt");
    }
}

/// In-block counterpart of the `[wait-trace]` block-entry hook, emitted at
/// the traced RIP itself so a chained entry cannot hide it. Reads only.
/// Under a shared slice the raw memory pointer is not safe to inspect
/// concurrently, so the trace stays at the block-entry hook there.
extern "C" fn wait_trace_instruction(ctx: *mut BlockContext, cpu: *const CpuState, rip: u64) {
    unsafe {
        if (*ctx).shared != 0 {
            return;
        }
        let memory = &*(*ctx).memory_ptr;
        wait_trace_sample(&*cpu, memory, rip);
    }
}

#[inline]
fn watch_access(kind: &str, ea: u64, bytes: &[u8]) {
    if let Some(watch) = watch_state() {
        watch.record_va(WATCH_PC.get(), "dbt", kind, ea, bytes);
    }
}

impl WatchState {
    #[cold]
    fn record_pc(&self, pc: u64, via: &str) {
        use std::io::Write;
        use std::sync::atomic::Ordering::Relaxed;
        if self.remaining.load(Relaxed) == 0 || !self.pc_ranges.iter().any(|r| r.contains(&pc)) {
            return;
        }
        // Serialize reservations with output so the marker is always last.
        let mut out = std::io::stderr().lock();
        // Hold the seen set across reservation and output so concurrent
        // entries at the same PC cannot both pass the dedup check.
        let mut seen = self.pc_dedup.then(|| {
            self.pc_seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if let Some(seen) = &seen
            && seen.contains(&pc)
        {
            self.pc_suppressed.fetch_add(1, Relaxed);
            return;
        }
        let Ok(left) = self
            .remaining
            .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
        else {
            return;
        };
        if let Some(seen) = &mut seen {
            seen.insert(pc);
        }
        let _ = writeln!(out, "[watch-pc] pc={pc:#x} via={via}");
        if left == 1 {
            if self.pc_dedup {
                let _ = writeln!(
                    out,
                    "[watch-pc] cap-reached suppressed={}",
                    self.pc_suppressed.load(Relaxed)
                );
            } else {
                let _ = writeln!(out, "[watch-pc] cap-reached");
            }
        }
    }

    #[cold]
    fn record_va(&self, pc: u64, via: &str, kind: &str, ea: u64, bytes: &[u8]) {
        use std::io::Write;
        use std::sync::atomic::Ordering::Relaxed;
        if self.remaining.load(Relaxed) == 0 || !self.va_ranges.iter().any(|r| r.contains(&ea)) {
            return;
        }
        // Serialize reservations with output so the marker is always last.
        let mut out = std::io::stderr().lock();
        let Ok(left) = self
            .remaining
            .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
        else {
            return;
        };
        let hex = bytes
            .iter()
            .take(32)
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("?");
        let elapsed_ms = WATCH_STARTED.get_or_init(std::time::Instant::now).elapsed().as_millis();
        let _ = writeln!(
            out,
            "[watch-va] ms={elapsed_ms} thread={thread_name} pc={pc:#x} kind={kind} size={} ea={ea:#x} bytes={hex} via={via}",
            bytes.len()
        );
        if left == 1 {
            let _ = writeln!(out, "[watch-va] cap-reached");
        }
    }
}

extern "C" fn watch_inline_load(_ctx: *mut BlockContext, ea: u64, value: u64, size: u64) -> u64 {
    watch_access("load", ea, &value.to_le_bytes()[..size as usize]);
    value
}

extern "C" fn watch_inline_store(_ctx: *mut BlockContext, ea: u64, value: u64, size: u64) {
    watch_access("store", ea, &value.to_le_bytes()[..size as usize]);
}

/// Latch for the opt-in guest word watch in the DBT: unprobed until the first
/// translated access, then permanently disabled or armed. A run with the
/// diagnostic off pays one atomic load per sampled helper call.
const GUEST_WORD_UNPROBED: u8 = 0;
const GUEST_WORD_DISABLED: u8 = 1;
const GUEST_WORD_ARMED: u8 = 2;
static GUEST_WORD_WATCH: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(GUEST_WORD_UNPROBED);

thread_local! {
    /// Guest RIP and TEB (`GS` base) of the instruction whose runtime helper
    /// runs on this thread. The store helpers have no CPU parameter of their
    /// own, so a sample they take is attributed through this entry, installed
    /// by a helper that does have the CPU (the shared-semantics executor).
    /// Native translated stores call no such helper, so no entry means no
    /// sample.
    static GUEST_WORD_AT: std::cell::Cell<Option<(u64, u64)>> =
        const { std::cell::Cell::new(None) };
}

/// One runtime helper's guest RIP and TEB, restored when it returns.
struct GuestWordAt(Option<(u64, u64)>);

impl GuestWordAt {
    fn enter(rip: u64, teb: u64) -> Self {
        Self(GUEST_WORD_AT.replace(Some((rip, teb))))
    }
}

impl Drop for GuestWordAt {
    fn drop(&mut self) {
        GUEST_WORD_AT.set(self.0);
    }
}

/// Whether the guest word watch is armed, latching the answer on first use.
/// The first armed call records the baseline before the access it precedes,
/// so that access's change is reported instead of becoming the baseline.
#[inline]
fn guest_word_watch_armed(memory: &GuestMemory) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    match GUEST_WORD_WATCH.load(Relaxed) {
        GUEST_WORD_ARMED => true,
        GUEST_WORD_UNPROBED => {
            if !crate::guest_word_watch::enabled() {
                GUEST_WORD_WATCH.store(GUEST_WORD_DISABLED, Relaxed);
                return false;
            }
            crate::guest_word_watch::note_baseline(memory);
            GUEST_WORD_WATCH.store(GUEST_WORD_ARMED, Relaxed);
            true
        }
        _ => false,
    }
}

/// Sample after a store helper that has no CPU parameter, using the guest
/// context installed by the enclosing runtime helper (if one is running).
/// With the diagnostic off this is one atomic load and a branch.
#[inline]
fn sample_guest_word_here(ctx: *mut BlockContext) {
    let memory = unsafe { &*(*ctx).memory_ptr };
    if !guest_word_watch_armed(memory) {
        return;
    }
    if let Some((rip, teb)) = GUEST_WORD_AT.get() {
        crate::guest_word_watch::poll(memory, rip, teb);
    }
}

/// Number of fallback instruction classes in the opt-in histogram below.
pub const FALLBACK_HISTOGRAM_CLASSES: usize = 15;

/// Names of the fallback histogram classes, in index order.
pub const FALLBACK_HISTOGRAM_NAMES: [&str; FALLBACK_HISTOGRAM_CLASSES] = [
    "lock_atomic_rmw",
    "mul_imul",
    "div_idiv",
    "shift_rotate",
    "adc_sbb_mem",
    "alu_narrow",
    "packed_fp",
    "scalar_fp_cvt_movmsk",
    "simd_other",
    "avx_broadcast_permute_fma_gather",
    "string_ops",
    "system_misc",
    "ctrl_misc",
    "vex_other",
    "other",
];

/// Classify one instruction run through [`execute_helper`] for the opt-in
/// fallback histogram (`XENORA_DBT_FALLBACK_HIST`). Pure match on the decoded
/// form; the class order is the precedence order.
fn fallback_class(insn: &Insn) -> usize {
    if insn.lock {
        return 0;
    }
    match insn.op {
        Op::Mul | Op::Imul | Op::Imul2 | Op::Mulx => 1,
        Op::Div | Op::Idiv => 2,
        Op::Shl
        | Op::Shr
        | Op::Sar
        | Op::Rol
        | Op::Ror
        | Op::Rcl
        | Op::Rcr
        | Op::Shld
        | Op::Shrd => 3,
        Op::Adc | Op::Sbb if insn.memory().is_some() => 4,
        Op::Add
        | Op::Sub
        | Op::Cmp
        | Op::And
        | Op::Or
        | Op::Xor
        | Op::Test
        | Op::Inc
        | Op::Dec
        | Op::Neg
        | Op::Not
        | Op::Cmov
            if insn.size < 4 =>
        {
            5
        }
        Op::Cmpxchg if insn.memory().is_some() => 0,
        Op::Xadd => 0,
        Op::Movs | Op::Stos | Op::Lods | Op::Scas | Op::Cmps => 10,
        Op::Pushfq
        | Op::Popfq
        | Op::Lahf
        | Op::Sahf
        | Op::Clc
        | Op::Stc
        | Op::Cmc
        | Op::Cld
        | Op::Std
        | Op::Cpuid
        | Op::Rdtsc
        | Op::Rdtscp
        | Op::Fninit
        | Op::Fxsave
        | Op::Fxrstor
        | Op::Ldmxcsr
        | Op::Stmxcsr
        | Op::Clzero => 11,
        Op::Leave | Op::Loop | Op::Loopne | Op::Loope | Op::Jrcxz | Op::Pop => 12,
        Op::Aesenc
        | Op::Aesenclast
        | Op::Aesdec
        | Op::Aesdeclast
        | Op::Aesimc
        | Op::Aeskeygenassist
        | Op::Pclmulqdq => 8,
        Op::Fmaddsub132p
        | Op::Fmsubadd132p
        | Op::Fmadd132p
        | Op::Fmsub132p
        | Op::Fmadd213p
        | Op::Fmsub213p
        | Op::Fmadd231p
        | Op::Fmsub231p
        | Op::Fmaddsub213p
        | Op::Fmsubadd213p
        | Op::Fmaddsub231p
        | Op::Fmsubadd231p
        | Op::Fmadd132s
        | Op::Fmsub132s
        | Op::Fmadd213s
        | Op::Fmsub213s
        | Op::Fmadd231s
        | Op::Fmsub231s => 9,
        Op::Vbroadcastss
        | Op::Vbroadcastsd
        | Op::Vbroadcastf128
        | Op::Vbroadcasti128
        | Op::Vpbroadcastb
        | Op::Vpbroadcastw
        | Op::Vpbroadcastd
        | Op::Vpbroadcastq
        | Op::Vinsertf128
        | Op::Vextractf128
        | Op::Vinserti128
        | Op::Vextracti128
        | Op::Vpermilps
        | Op::Vpermilpd
        | Op::Vperm2f128
        | Op::Vpermd
        | Op::Vpermps
        | Op::Vpermq
        | Op::Vpermpd
        | Op::Vperm2i128
        | Op::Gatherdd
        | Op::Gatherdq
        | Op::Gatherqd
        | Op::Gatherqq
        | Op::Gatherdps
        | Op::Gatherqps
        | Op::Gatherdpd
        | Op::Gatherqpd
        | Op::Pmaskmov
        | Op::Maskmovps
        | Op::Maskmovpd
        | Op::Maskmovdqu => 9,
        Op::Addss
        | Op::Addsd
        | Op::Subss
        | Op::Subsd
        | Op::Mulss
        | Op::Mulsd
        | Op::Divss
        | Op::Divsd
        | Op::Minss
        | Op::Minsd
        | Op::Maxss
        | Op::Maxsd
        | Op::Sqrtss
        | Op::Sqrtsd
        | Op::Cmpss
        | Op::Cmpsd
        | Op::Comiss
        | Op::Comisd
        | Op::Ucomiss
        | Op::Ucomisd
        | Op::Cvtps2pd
        | Op::Cvtpd2ps
        | Op::Cvtss2sd
        | Op::Cvtsd2ss
        | Op::Cvtdq2ps
        | Op::Cvtps2dq
        | Op::Cvttps2dq
        | Op::Cvttpd2dq
        | Op::Cvtdq2pd
        | Op::Cvtpd2dq
        | Op::Cvtsi2ss
        | Op::Cvttss2si
        | Op::Cvtss2si
        | Op::Cvtsi2sd
        | Op::Cvttsd2si
        | Op::Cvtsd2si
        | Op::Vcvtph2ps
        | Op::Vcvtps2ph
        | Op::Movmskps
        | Op::Movmskpd
        | Op::Pmovmskb => 7,
        Op::Addps
        | Op::Addpd
        | Op::Subps
        | Op::Subpd
        | Op::Mulps
        | Op::Mulpd
        | Op::Divps
        | Op::Divpd
        | Op::Minps
        | Op::Minpd
        | Op::Maxps
        | Op::Maxpd
        | Op::Sqrtps
        | Op::Sqrtpd
        | Op::Cmpps
        | Op::Cmppd
        | Op::Haddps
        | Op::Haddpd
        | Op::Addsubps
        | Op::Addsubpd
        | Op::Testps
        | Op::Testpd => 6,
        _ if insn.vex.is_some() => 13,
        _ if insn.op.is_vector() => 8,
        _ => 14,
    }
}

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
    /// ran an instruction they could not prove cannot write translated code
    /// (see [`shared_semantics_epoch_effect`]). The dispatcher then advances
    /// the engine's epoch.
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
    /// Emitter-visible mirror of the dense-span cache, holding the two spans
    /// most recently proven by [`fast_load_probe`] or [`fast_store_probe`]:
    /// each `[fast_guest_base, fast_guest_end)` (second span in the `2`
    /// fields), its host base pointer, and the block epoch both proofs were
    /// made in. The emitted inline checks compare against these words and
    /// access directly on a hit; see [`fast_load_probe`] for why the host
    /// pointer stays valid for the rest of the epoch. The probes keep the
    /// full multi-entry cache in [`FAST_SPAN_CACHE`] (8 direct-mapped slots
    /// with independent load/store proofs) and mirror every hit or refill
    /// into these words, newest first: a load of one span no longer evicts
    /// another span's proof, and alternating accesses over two regions hit
    /// inline for both instead of calling the probe every other access. Bit
    /// 63 of `fast_host_base` ([`FAST_WRITABLE_BIT`], defined with the
    /// emitter) marks the mirrored region proven writable in this epoch; a
    /// hit store requires it, and a load *refill* (a fresh read proof)
    /// overwrites the whole word and so clears the mark, while a load *hit*
    /// on an entry keeps that entry's own writable proof. Zero-initialised,
    /// which can never match: a real epoch is never 0 or [`STOPPED_EPOCH`],
    /// and the empty range rejects every address. `fast_epoch == 0` also
    /// marks a fresh context, which the probes use to drop probe-cache
    /// entries left by an earlier call on this thread (see
    /// [`fast_span_cache_reset_if_fresh`]).
    fast_guest_base: u64,
    fast_guest_end: u64,
    fast_host_base: u64,
    fast_guest_base2: u64,
    fast_guest_end2: u64,
    fast_host_base2: u64,
    fast_epoch: u64,
    shared_page: crate::memory::SharedPageHint,
    /// A translated PAUSE or MWAITX, or a taken polling-loop backedge,
    /// ended this chain.
    wait_hint: u64,
    /// Per-call counts by [`fallback_class`]. Leave the payload uninitialized
    /// when `XENORA_DBT_FALLBACK_HIST` is off.
    fallback_hist: Option<[u32; FALLBACK_HISTOGRAM_CLASSES]>,
    /// 1 when this native call runs for a shared slice (concurrent executor):
    /// translated-code helpers then serve guest accesses through
    /// [`SharedMemory`] (each region's own lock) instead of an unchecked
    /// `&mut GuestMemory`. 0 is the unchanged exclusive path. Kept after the
    /// ABI-stable words so their offsets do not move.
    shared: u64,
    /// 1 when a helper needed an exclusive view it could not take mid-block:
    /// the block stops and the dispatcher re-executes the instruction at
    /// `cpu.rip` under an exclusive window before resuming.
    pending_exclusive: u64,
    /// Guest instructions a bulk REP MOVS/STOS completed beyond the one the
    /// block itself retires for the instruction. The interpreter steps once
    /// per element, so the dispatcher adds this to the block's count to keep
    /// the two engines' retirement equal. A fault contributes every element
    /// done before it, since neither engine retires the faulting element.
    rep_retired: u64,
    /// Instructions left in this slice when the block was dispatched. A bulk
    /// REP MOVS/STOS stops at a chunk boundary once it is spent, leaving the
    /// completed prefix for the next dispatch instead of running the whole
    /// repeat in one block.
    budget: u64,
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
const BLOCK_CTX_FAST_GUEST_BASE2_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_guest_base2) as u32;
const BLOCK_CTX_FAST_GUEST_END2_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_guest_end2) as u32;
const BLOCK_CTX_FAST_HOST_BASE2_OFFSET: u32 =
    std::mem::offset_of!(BlockContext, fast_host_base2) as u32;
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

/// Whether a shared access was refused because its backing is not dense:
/// only dense regions carry the per-region lock the shared handle writes
/// through. Such a write is not a guest fault - the dispatcher retries the
/// instruction under an exclusive window instead.
fn shared_backing_refused(error: &MemoryError) -> bool {
    matches!(
        error,
        MemoryError::PermissionViolation {
            required: "dense-shared",
            ..
        }
    )
}

/// Whether a shared-memory access error means the instruction must be
/// retried under an exclusive window: writes touching non-dense backing and
/// guard-page faults (which consume the guard marker) both mutate state the
/// shared view does not own.
fn shared_access_needs_exclusive(error: &MemoryError) -> bool {
    matches!(
        error,
        MemoryError::PermissionViolation {
            required: "dense-shared" | "guard",
            ..
        }
    )
}

/// A zero- or one-element repeat always finishes in one scalar step on
/// success. Keep resumed comparisons exclusive: a guard refusal would
/// otherwise consume their saved flags before the dispatcher retries.
fn shared_execution_exclusive_only(insn: &Insn, cpu: &CpuState) -> bool {
    // Any LOCK-prefixed form that reaches the shared semantics is one not
    // lowered natively; its read-modify-write pair must not run torn.
    insn.lock
        || matches!(insn.op, Op::Fxsave | Op::Fxrstor)
        || (insn.rep
            && matches!(
                insn.op,
                Op::Movs | Op::Stos | Op::Lods | Op::Scas | Op::Cmps
            )
            && (cpu.get(Register::Rcx) > 1
                || (matches!(insn.op, Op::Scas | Op::Cmps) && cpu.repeat_flags.is_some())))
}

/// Report a failed helper write: a non-dense shared refusal stops the block
/// for an exclusive retry (`BlockContext::pending_exclusive`); anything else
/// is the guest fault it is.
fn report_write_error(ctx: *mut BlockContext, error: MemoryError) {
    if shared_backing_refused(&error) {
        unsafe { (*ctx).pending_exclusive = 1 };
        fault(ctx, ExitReason::GuestYield);
    } else {
        fault(ctx, ExitReason::MemoryFault(error));
    }
}

/// Serve one guest access from translated code: the shared arm (concurrent
/// executor) goes through [`SharedMemory`], whose per-region locks make the
/// bytes safe from several host threads; the exclusive arm is the original
/// unchecked `&mut GuestMemory` path, byte for byte.
#[inline]
fn with_helper_memory<R>(
    ctx: *mut BlockContext,
    exclusive: impl FnOnce(&mut GuestMemory) -> R,
    shared: impl FnOnce(SharedMemory<'_>) -> R,
) -> R {
    unsafe {
        if (*ctx).shared != 0 {
            shared(SharedMemory::new(&*(*ctx).memory_ptr))
        } else {
            exclusive(&mut *(*ctx).memory_ptr)
        }
    }
}

/// End the chain before a guest store that may write bytes some cached block
/// was translated from. The test is conservative: it also covers data that
/// shares a page with translated code inside the hull of all cached blocks.
fn note_store(ctx: *mut BlockContext, address: u64, size: u64) {
    unsafe {
        if address < (*ctx).code_end
            && address.saturating_add(size) > (*ctx).code_start
            && (*ctx).code_page_runs != 0
            && (*ctx).epoch != STOPPED_EPOCH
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
        let result = with_helper_memory(
            ctx,
            |mem| mem.guest_write_u64(addr, val),
            |mem| mem.write_u64(addr, val),
        );
        if let Err(e) = result {
            report_write_error(ctx, e);
        } else {
            watch_access("store", addr, &val.to_le_bytes());
            sample_guest_word_here(ctx);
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
        let read = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u64(addr),
            |mem| mem.read_u64(addr),
        );
        match read {
            Ok(v) => {
                watch_access("load", addr, &v.to_le_bytes());
                v
            }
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
    let mut bytes = [0; 16];
    let read = unsafe {
        if (*ctx).shared != 0 {
            SharedMemory::new(&*(*ctx).memory_ptr).read_bytes(addr, &mut bytes)
        } else {
            (&mut *(*ctx).memory_ptr).guest_read_bytes(addr, &mut bytes)
        }
    };
    if let Err(error) = read {
        fault(ctx, ExitReason::MemoryFault(error));
    } else {
        watch_access("load", addr, &bytes);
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
    let written = value.to_le_bytes();
    let write = unsafe {
        if (*ctx).shared != 0 {
            SharedMemory::new(&*(*ctx).memory_ptr).write_bytes(addr, &written)
        } else {
            (&mut *(*ctx).memory_ptr).guest_write_bytes(addr, &written)
        }
    };
    if let Err(error) = write {
        report_write_error(ctx, error);
    } else {
        watch_access("store", addr, &written);
        sample_guest_word_here(ctx);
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
    let mut bytes = [0; 32];
    let read = unsafe {
        if (*ctx).shared != 0 {
            SharedMemory::new(&*(*ctx).memory_ptr).read_bytes(addr, &mut bytes)
        } else {
            (&mut *(*ctx).memory_ptr).guest_read_bytes(addr, &mut bytes)
        }
    };
    if let Err(error) = read {
        fault(ctx, ExitReason::MemoryFault(error));
        return;
    }
    watch_access("load", addr, &bytes);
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
    let write = unsafe {
        if (*ctx).shared != 0 {
            SharedMemory::new(&*(*ctx).memory_ptr).write_bytes(addr, &bytes)
        } else {
            (&mut *(*ctx).memory_ptr).guest_write_bytes(addr, &bytes)
        }
    };
    if let Err(error) = write {
        report_write_error(ctx, error);
    } else {
        watch_access("store", addr, &bytes);
        sample_guest_word_here(ctx);
    }
}

extern "C" fn write_aligned_u256_helper(ctx: *mut BlockContext, addr: u64) {
    if !addr.is_multiple_of(32) {
        fault(ctx, ExitReason::GeneralProtection);
        return;
    }
    write_u256_helper(ctx, addr);
}

/// What one shared-semantics ([`x86_exec::execute`]) instruction may do to
/// the chain epoch, decided from its decoded form before it runs.
enum SharedEpochEffect {
    /// The instruction cannot write guest memory, or writes only bytes
    /// [`note_store`] has shown to lie outside every cached block's pages.
    /// The epoch (and with it every verified link target and the inline-load
    /// cache) survives the call.
    Preserve,
    /// A store through the explicit memory operand at this address and width.
    /// [`note_store`] stops the epoch iff they touch a code page, exactly as
    /// for a native store helper.
    Store { address: u64, size: u64 },
    /// Anything not proven above: implicit-memory writes (stack pushes,
    /// string destinations, `CLZERO`), multi-address forms, and every
    /// SIMD/float/AVX fallback. Stop the chain before the instruction runs,
    /// as this helper always did.
    Stop,
}

/// Classify one instruction run through the shared semantics.
///
/// The classification is a whitelist over the integer arms of
/// `x86_exec::execute`, verified arm by arm against that function: each
/// `Preserve`/`Store` case names the `write_reg`/`write_rm` path the arm
/// takes for that encoding. With no memory operand, `write_rm` writes a
/// register, so the register forms of those arms cannot touch guest memory;
/// with one, an arm either only reads it (`read_rm` into a register), or
/// stores through `write_rm` at [`x86_exec::address`] with `rm_size` bytes,
/// computed here from the pre-instruction CPU exactly as the arm computes it
/// (no listed writer changes a base/index register before its store).
/// Excluded on purpose, and therefore `Stop`: `POP` with a memory operand
/// (its store address uses the incremented `RSP`), `PUSH`/`CALL`/`PUSHFQ`
/// (implicit stack store), the string operations (implicit `RDI` store or
/// reads this helper does not model), `CMPXCHG8B` and `FXSAVE` (wide stores
/// whose span is not `rm_size`), gathers (VSIB: several addresses), the
/// masked vector moves (per-lane accesses only; see the guard below), and
/// all ops that fall through to the SIMD/float/AVX executors.
fn shared_semantics_epoch_effect(cpu: &CpuState, insn: &Insn) -> SharedEpochEffect {
    use SharedEpochEffect::{Preserve, Stop};
    // Masked vector moves are never whole-vector accesses in the DBT. A
    // masked-off lane must neither be read nor written: a whole-vector
    // store would resurrect values concurrent writers have replaced in
    // masked-off lanes (the latch counters this engine protects are
    // exactly such lanes), the shared semantics instead store per lane,
    // and a whole-vector load would fault on lanes the architecture
    // suppresses. Both forms therefore stop the epoch here and run only
    // through the per-lane shared semantics; they must never join the
    // `Store`/`reads_only` whitelist below or be lowered natively as a
    // whole-vector RMW. `Maskmovdqu` is included although its address is
    // the implicit RDI, so it has no explicit memory operand to classify.
    // The guard runs before any lock/whitelist logic, so a lock-prefixed
    // form is stopped the same way and never reaches a native RMW.
    if matches!(
        insn.op,
        Op::Pmaskmov | Op::Maskmovps | Op::Maskmovpd | Op::Maskmovdqu
    ) {
        return Stop;
    }
    // Pause/Mwaitx/Monitorx are lowered natively today (Pause and Mwaitx
    // end the block and set `wait_hint`; Monitorx arms the per-thread
    // monitor), so they do not reach this helper. Classify them Stop anyway:
    // if one ever fell back here it must stop the chain (and
    // `execute_helper` sets `wait_hint` for Pause/Mwaitx) rather than
    // preserve the epoch into a tight translated spin.
    if matches!(insn.op, Op::Pause | Op::Mwaitx | Op::Monitorx) {
        return Stop;
    }
    // Whether the arm's destination is the ModRM register field rather than
    // the `rm` operand (see `write_dst` in `x86_exec`).
    let dest_is_reg = matches!(
        insn.encoding,
        Encoding::RegRm | Encoding::RegRmImm | Encoding::AccImm
    );
    match insn.memory() {
        Some(operand) if !operand.vsib => {
            if matches!(
                insn.op,
                Op::Push
                    | Op::Pop
                    | Op::Call
                    | Op::Cmpxchg8b
                    | Op::Fxsave
                    | Op::Movs
                    | Op::Stos
                    | Op::Lods
                    | Op::Scas
                    | Op::Cmps
            ) {
                return Stop;
            }
            let writes = match insn.op {
                Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::And | Op::Or | Op::Xor => !dest_is_reg,
                Op::Inc
                | Op::Dec
                | Op::Neg
                | Op::Not
                | Op::Movnti
                | Op::Setcc
                | Op::Xadd
                | Op::Cmpxchg
                | Op::Shld
                | Op::Shrd
                | Op::Rol
                | Op::Ror
                | Op::Rcl
                | Op::Rcr
                | Op::Shl
                | Op::Shr
                | Op::Sar
                | Op::Bts
                | Op::Btr
                | Op::Btc => true,
                Op::Mov => insn.encoding != Encoding::RegRm,
                Op::Movbe => insn.encoding == Encoding::RmReg,
                Op::Xchg => insn.encoding != Encoding::OpReg,
                _ => false,
            };
            if writes {
                let address = x86_exec::address(cpu, &operand);
                let size = u64::from(insn.rm_size.max(1));
                // A LOCK-prefixed RMW straddling a 16-byte boundary is
                // legal on x86 but must never join a native atomic path
                // (ARM64 atomics fault across 16-byte boundaries); stop
                // the chain so it runs only through the shared semantics'
                // per-byte guest accesses. Locked forms are never lowered
                // natively; this keeps the epoch stopped regardless.
                if insn.lock && address % 16 + size > 16 {
                    return Stop;
                }
                return SharedEpochEffect::Store { address, size };
            }
            let reads_only = match insn.op {
                Op::Add | Op::Adc | Op::Sub | Op::Sbb | Op::And | Op::Or | Op::Xor => dest_is_reg,
                Op::Cmp
                | Op::Test
                | Op::Movzx
                | Op::Movsx
                | Op::Movsxd
                | Op::Lea
                | Op::Mul
                | Op::Imul
                | Op::Imul2
                | Op::Div
                | Op::Idiv
                | Op::Cmov
                | Op::Bt
                | Op::Bsf
                | Op::Bsr
                | Op::Popcnt
                | Op::Crc32
                | Op::Tzcnt
                | Op::Lzcnt
                | Op::Andn
                | Op::Blsi
                | Op::Blsmsk
                | Op::Blsr
                | Op::Bextr
                | Op::Bzhi
                | Op::Shlx
                | Op::Shrx
                | Op::Sarx
                | Op::Rorx
                | Op::Pdep
                | Op::Pext
                | Op::Mulx
                | Op::Fxrstor
                | Op::Clwb
                | Op::Clflushopt
                | Op::Jmp => true,
                Op::Mov | Op::Movbe => insn.encoding == Encoding::RegRm,
                _ => false,
            };
            if reads_only { Preserve } else { Stop }
        }
        Some(_) => Stop,
        None => {
            // No explicit operand: only the enumerated integer arms whose
            // every no-memory path writes registers/flags or merely reads
            // the stack. Implicit writers (`Push`, `Pushfq`, `Call`,
            // `Clzero`) and all SIMD fallbacks are absent on purpose.
            let register_only = !insn.lock
                && matches!(
                    insn.op,
                    Op::Add
                        | Op::Or
                        | Op::Adc
                        | Op::Sbb
                        | Op::And
                        | Op::Sub
                        | Op::Xor
                        | Op::Cmp
                        | Op::Test
                        | Op::Inc
                        | Op::Dec
                        | Op::Neg
                        | Op::Not
                        | Op::Mov
                        | Op::Movzx
                        | Op::Movsx
                        | Op::Movsxd
                        | Op::Lea
                        | Op::Xchg
                        | Op::Xadd
                        | Op::Cmpxchg
                        | Op::Bswap
                        | Op::Cwde
                        | Op::Cdq
                        | Op::Shld
                        | Op::Shrd
                        | Op::Rol
                        | Op::Ror
                        | Op::Rcl
                        | Op::Rcr
                        | Op::Shl
                        | Op::Shr
                        | Op::Sar
                        | Op::Mul
                        | Op::Imul
                        | Op::Imul2
                        | Op::Div
                        | Op::Idiv
                        | Op::Cmov
                        | Op::Setcc
                        | Op::Bt
                        | Op::Bts
                        | Op::Btr
                        | Op::Btc
                        | Op::Bsf
                        | Op::Bsr
                        | Op::Popcnt
                        | Op::Tzcnt
                        | Op::Lzcnt
                        | Op::Crc32
                        | Op::Andn
                        | Op::Blsi
                        | Op::Blsmsk
                        | Op::Blsr
                        | Op::Bextr
                        | Op::Bzhi
                        | Op::Shlx
                        | Op::Shrx
                        | Op::Sarx
                        | Op::Rorx
                        | Op::Pdep
                        | Op::Pext
                        | Op::Mulx
                        | Op::Pop
                        | Op::Leave
                        | Op::Popfq
                        | Op::Ret
                        | Op::Jmp
                        | Op::Jcc
                        | Op::Loop
                        | Op::Loope
                        | Op::Loopne
                        | Op::Jrcxz
                        | Op::Nop
                        | Op::Lfence
                        | Op::Mfence
                        | Op::Sfence
                        | Op::Fninit
                        | Op::Cpuid
                        | Op::Rdtsc
                        | Op::Rdtscp
                        | Op::Cld
                        | Op::Std
                        | Op::Clc
                        | Op::Stc
                        | Op::Cmc
                        | Op::Lahf
                        | Op::Sahf
                );
            if register_only { Preserve } else { Stop }
        }
    }
}

/// Elements one probed chunk of a repeated string operation moves. A chunk
/// is validated as a whole before it is touched, so this trades probe
/// overhead against the granularity at which an inaccessible range falls
/// back to one element at a time (the exact architectural step).
const REP_STRING_CHUNK_ELEMENTS: u64 = 64;

/// Whether `[address, address + len)` stays inside one canonical half of the
/// 64-bit address space. `len` can exceed the `u8` width of
/// [`x86_exec::canonical_access`], so the ends are checked here instead.
fn canonical_span(address: u64, len: usize) -> bool {
    len > 0
        && x86_exec::is_canonical(address)
        && address
            .checked_add(len as u64 - 1)
            .is_some_and(x86_exec::is_canonical)
}

/// Execute one element of a repeated MOVS or STOS exactly as the shared
/// semantics does: read the source (MOVS), write the destination, then move
/// RSI (MOVS) and RDI by the operand size in the DF direction and decrement
/// RCX. A fault returns before any register update, so the pointers and the
/// count stay at the faulting element.
fn move_string_element(
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    insn: &Insn,
    stored: u64,
) -> Result<(), ExitReason> {
    let size = insn.size;
    let destination = cpu.gpr[Register::Rdi as usize];
    match insn.op {
        Op::Movs => {
            let operand = insn.memory().ok_or(ExitReason::IllegalInstruction(0))?;
            let source = x86_exec::address(cpu, &operand);
            let value = x86_exec::read_mem(memory, source, size)?;
            x86_exec::write_mem(memory, destination, size, value)?;
        }
        Op::Stos => x86_exec::write_mem(memory, destination, size, stored)?,
        _ => return Err(ExitReason::IllegalInstruction(0)),
    }
    let step = if cpu.df {
        u64::from(size).wrapping_neg()
    } else {
        u64::from(size)
    };
    if insn.op == Op::Movs {
        cpu.gpr[Register::Rsi as usize] =
            cpu.gpr[Register::Rsi as usize].wrapping_add(step);
    }
    cpu.gpr[Register::Rdi as usize] = cpu.gpr[Register::Rdi as usize].wrapping_add(step);
    cpu.gpr[Register::Rcx as usize] -= 1;
    Ok(())
}

/// Execute a repeated MOVS or STOS in one helper call, so the whole repeat
/// costs one block dispatch instead of one per element. `None` means the
/// instruction is not one this helper completes (an unusual prefix or form)
/// and the caller runs the shared semantics unchanged.
///
/// The architectural element loop is preserved exactly. Every completed
/// element moves RSI (MOVS only) and RDI by the operand size in the DF
/// direction and decrements RCX, so a fault leaves the count and pointers at
/// the faulting element with the elements already done visible in memory.
/// A chunk is copied whole only after [`GuestMemory::can_read`] and
/// [`GuestMemory::can_write`] proved every byte accessible and both spans
/// canonical; anything else falls back to [`move_string_element`], whose
/// accesses and faults are the shared semantics' own. A chunk also never
/// spans more elements than the byte distance between source and destination,
/// so overlapping ranges keep their element-by-element propagation (in both
/// directions) instead of behaving like memmove.
fn execute_rep_string(
    ctx: *mut BlockContext,
    budget: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    insn: &Insn,
) -> Option<Result<(), ExitReason>> {
    if !insn.rep
        || insn.repne
        || insn.lock
        || insn.vex.is_some()
        || insn.addr32
        || insn.encoding != Encoding::String
        || !matches!(insn.op, Op::Movs | Op::Stos)
        || !matches!(insn.size, 1 | 2 | 4 | 8)
        || insn.rm_size != insn.size
        || (insn.op == Op::Movs && insn.memory().is_none())
    {
        return None;
    }
    Some(move_rep_string(ctx, budget, cpu, memory, insn))
}

/// Records the elements a bulk REP MOVS/STOS completed into
/// [`BlockContext::rep_retired`] when it goes out of scope, whether the
/// repeat finished or faulted.
///
/// The interpreter retires one step per element, while the block retires the
/// whole instruction once. A completed repeat therefore records `elements`-
/// one extra retirements; a fault records every element done, because
/// neither engine retires the faulting element.
struct RepRetirement {
    ctx: *mut BlockContext,
    elements: u64,
    completed: bool,
}

impl RepRetirement {
    fn element(&mut self, elements: u64) {
        self.elements += elements;
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for RepRetirement {
    fn drop(&mut self) {
        let extra = self.elements.saturating_sub(u64::from(self.completed));
        // SAFETY: the context outlives every call to the helper that owns it.
        unsafe { (*self.ctx).rep_retired += extra };
    }
}

fn move_rep_string(
    ctx: *mut BlockContext,
    budget: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    insn: &Insn,
) -> Result<(), ExitReason> {
    let size = insn.size;
    let element = u64::from(size);
    let backward = cpu.df;
    // MOVS reads through DS:[RSI], which FS or GS may override; the
    // destination is ES:[RDI], which in 64-bit mode takes no override. STOS
    // has no source. This is exactly how the shared semantics computes them.
    let segment = match (insn.op, insn.memory().and_then(|operand| operand.segment)) {
        (Op::Movs, Some(Segment::Fs)) => cpu.fs_base,
        (Op::Movs, Some(Segment::Gs)) => cpu.gs_base,
        _ => 0,
    };
    let stored = cpu.gpr[Register::Rax as usize] & (u64::MAX >> (64 - 8 * u32::from(size)));
    let stored_bytes = stored.to_le_bytes();
    let mut buffer = [0u8; REP_STRING_CHUNK_ELEMENTS as usize * 8];
    let mut retirement = RepRetirement {
        ctx,
        elements: 0,
        completed: false,
    };
    let mut remaining = budget;
    while cpu.gpr[Register::Rcx as usize] != 0 {
        if remaining == 0 {
            // The slice budget is spent mid-repeat. Keep the completed
            // prefix and stop the block at this instruction: the fault guard
            // returns to the dispatcher with RIP on the repeat, which the
            // next dispatch resumes. The instruction itself is not retired,
            // so `RepRetirement` records every element done.
            // SAFETY: the context outlives this helper call.
            unsafe { (*ctx).faulted = 1 };
            return Ok(());
        }
        let source = cpu.gpr[Register::Rsi as usize].wrapping_add(segment);
        let destination = cpu.gpr[Register::Rdi as usize];
        let mut elements = cpu.gpr[Register::Rcx as usize]
            .min(REP_STRING_CHUNK_ELEMENTS)
            .min(remaining);
        if insn.op == Op::Movs {
            // No element of a chunk may read a byte another element of the
            // same chunk writes: cap the chunk at the byte distance between
            // the pointers. At least one element always runs, which is the
            // plain element step when the ranges are closer than one element.
            elements = elements.min((source.abs_diff(destination) / element).max(1));
        }
        let bytes = elements as usize * usize::from(size);
        // Lowest element address of the chunk, whichever way DF walks it.
        let (source_at, destination_at) = if backward {
            (
                source.wrapping_sub((elements - 1) * element),
                destination.wrapping_sub((elements - 1) * element),
            )
        } else {
            (source, destination)
        };
        let accessible = canonical_span(destination_at, bytes)
            && memory.can_write(destination_at, bytes)
            && (insn.op == Op::Stos
                || (canonical_span(source_at, bytes) && memory.can_read(source_at, bytes)));
        if !accessible {
            move_string_element(cpu, memory, insn, stored)?;
            remaining -= 1;
            retirement.element(1);
            continue;
        }
        let chunk = &mut buffer[..bytes];
        if insn.op == Op::Movs {
            memory
                .guest_read_bytes(source_at, &mut chunk[..])
                .map_err(ExitReason::MemoryFault)?;
        } else if size == 1 {
            chunk.fill(stored_bytes[0]);
        } else {
            for lane in chunk.chunks_mut(usize::from(size)) {
                lane.copy_from_slice(&stored_bytes[..usize::from(size)]);
            }
        }
        memory
            .guest_write_bytes(destination_at, &chunk[..])
            .map_err(ExitReason::MemoryFault)?;
        let moved = elements * element;
        let delta = if backward {
            moved.wrapping_neg()
        } else {
            moved
        };
        if insn.op == Op::Movs {
            cpu.gpr[Register::Rsi as usize] =
                cpu.gpr[Register::Rsi as usize].wrapping_add(delta);
        }
        cpu.gpr[Register::Rdi as usize] = cpu.gpr[Register::Rdi as usize].wrapping_add(delta);
        cpu.gpr[Register::Rcx as usize] -= elements;
        remaining -= elements;
        retirement.element(elements);
    }
    cpu.rip = insn.next_rip();
    retirement.complete();
    Ok(())
}

/// Execute one decoded instruction through the shared semantics.
extern "C" fn execute_helper<const PRESERVE_EPOCH: bool>(
    ctx: *mut BlockContext,
    cpu: *mut CpuState,
    insn: *const Insn,
) {
    unsafe {
        (*ctx).helper_instructions += 1;
        if let Some(hist) = (*ctx).fallback_hist.as_mut() {
            hist[fallback_class(&*insn)] += 1;
        }
        if !PRESERVE_EPOCH {
            // The shared semantics can store guest memory without passing
            // through the store helpers. Stop the chain unless the decoded
            // form proves the store (if any) cannot touch translated code:
            // register-only and read-only forms keep the epoch, explicit
            // stores go through the same `note_store` code-page test as
            // native stores, and everything else still stops the chain
            // before it runs. Fault and exit paths below stop it regardless.
            match shared_semantics_epoch_effect(&*cpu, &*insn) {
                SharedEpochEffect::Preserve => {}
                SharedEpochEffect::Stop => (*ctx).epoch = STOPPED_EPOCH,
                SharedEpochEffect::Store { address, size } => note_store(ctx, address, size),
            }
        }
        // Preserving an epoch never re-enables a chain stopped by an earlier
        // store. Fault and exit paths below always stop the chain. The
        // fallback scope keeps the PC watch at DBT block-entry granularity
        // for instructions run here (see `IN_DBT_FALLBACK`).
        if (*ctx).shared != 0 {
            // Shared slices run fallback instructions in place through the
            // per-region-locked shared memory view, so a fallback no longer
            // serializes every direct/concurrent thread through a global
            // exclusive window. Only forms that need the exclusive handle or
            // the bulk repeat path stop the block with `pending_exclusive`,
            // and the dispatcher retries them under an exclusive window.
            if shared_execution_exclusive_only(&*insn, &*cpu) {
                (*ctx).pending_exclusive = 1;
                fault(ctx, ExitReason::GuestYield);
                return;
            }
            let outcome = {
                let _fallback = DbtFallbackScope::enter();
                // The native block's shared permit pins the cached mappings
                // until this helper returns, including on an exclusive retry.
                let mut memory = crate::memory::SharedExecMemory::new(
                    &*(*ctx).memory_ptr,
                    &mut (*ctx).shared_page,
                );
                x86_exec::execute(&mut *cpu, &mut memory, &*insn)
            };
            match outcome {
                Ok(None) => {
                    if matches!((*insn).op, Op::Pause | Op::Mwaitx) {
                        (*ctx).wait_hint = 1;
                    }
                }
                Ok(Some(reason)) => record_exit(ctx, reason),
                Err(ExitReason::MemoryFault(ref error)) if shared_access_needs_exclusive(error) => {
                    (*ctx).pending_exclusive = 1;
                    fault(ctx, ExitReason::GuestYield);
                }
                Err(reason) => fault(ctx, reason),
            }
            return;
        }
        let guest_rip = (*cpu).rip;
        let guest_teb = (*cpu).gs_base;
        let guest_word = guest_word_watch_armed(&*(*ctx).memory_ptr);
        let _guest_word_at = guest_word.then(|| GuestWordAt::enter(guest_rip, guest_teb));
        let outcome = {
            let _fallback = DbtFallbackScope::enter();
            // A repeated MOVS/STOS completes here in one dispatch; every
            // other form keeps the shared semantics' per-instruction step.
            // The slice budget bounds a bulk repeat. Blocks linked earlier in
            // this native call are not in `budget` (stamped at dispatch), but
            // their lengths were charged against `headroom`; charging a
            // linked dispatch against the headroom is conservative, never an
            // overshoot of more than one block.
            let budget = if (*ctx).links_followed == 0 {
                (*ctx).budget
            } else {
                (*ctx)
                    .budget
                    .min((*ctx).headroom.saturating_add(MAX_BLOCK_INSTRUCTIONS as u64))
            };
            let bulk = execute_rep_string(ctx, budget, &mut *cpu, &mut *(*ctx).memory_ptr, &*insn);
            match bulk {
                Some(outcome) => outcome.map(|()| None),
                None => x86_exec::execute(&mut *cpu, &mut *(*ctx).memory_ptr, &*insn),
            }
        };
        let completed = outcome.is_ok();
        match outcome {
            Ok(None) => {
                // A Pause/Mwaitx that reached the shared semantics (they
                // are normally lowered natively, where the emitter sets
                // the same word) still ends the scheduled slice at the
                // dispatcher instead of spinning inside the chain.
                if matches!((*insn).op, Op::Pause | Op::Mwaitx) {
                    (*ctx).wait_hint = 1;
                }
            }
            Ok(Some(reason)) => record_exit(ctx, reason),
            Err(reason) => fault(ctx, reason),
        }
        if guest_word && completed {
            crate::guest_word_watch::poll(&*(*ctx).memory_ptr, guest_rip, guest_teb);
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
        let result = with_helper_memory(
            ctx,
            |mem| mem.guest_write_u16(addr, val as u16),
            |mem| mem.write_bytes(addr, &(val as u16).to_le_bytes()),
        );
        if let Err(e) = result {
            report_write_error(ctx, e);
        } else {
            watch_access("store", addr, &(val as u16).to_le_bytes());
            sample_guest_word_here(ctx);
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
        let result = with_helper_memory(
            ctx,
            |mem| mem.guest_write_u32(addr, val as u32),
            |mem| mem.write_u32(addr, val as u32),
        );
        if let Err(e) = result {
            report_write_error(ctx, e);
        } else {
            watch_access("store", addr, &(val as u32).to_le_bytes());
            sample_guest_word_here(ctx);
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
        let read = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u32(addr),
            |mem| mem.read_u32(addr),
        );
        match read {
            Ok(v) => {
                watch_access("load", addr, &v.to_le_bytes());
                u64::from(v)
            }
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

/// AMD `MONITORX`: arm this guest thread's monitor with the 32-bit word at
/// `address` (RAX at the instruction). ECX/EDX carry extensions and hints no
/// current part defines, so they are ignored like any hint. The word goes
/// through the same shared-safe memory handle as every other helper load.
extern "C" fn monitorx_helper(ctx: *mut BlockContext, cpu: *mut CpuState, address: u64) {
    unsafe {
        if (*ctx).exit_reason.is_some() {
            return;
        }
        let read = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u32(address),
            |mem| mem.read_u32(address),
        );
        // A monitor is a hint: an unreadable address leaves it unarmed
        // instead of faulting the guest.
        if let Ok(value) = read {
            (*cpu).arm_monitor(address, value);
        }
    }
}

/// Longest single park a `MWAITX` waiter takes, whatever its hint timeout.
/// Xenora's guest TSC is a synthetic counter with no modelled frequency, so a
/// TSC timeout cannot be converted to wall time; a short bounded park keeps
/// the thread off the CPU and re-checks the word afterwards, and `MWAITX` may
/// return spuriously by contract. A store to the word ends the park earlier.
const MONITOR_PARK_BACKSTOP: std::time::Duration = std::time::Duration::from_millis(1);

/// The park bound for one `MWAITX` from its ECX extensions and EBX timer value.
/// ECX[1] enables the timer and EBX is its maximum in TSC clocks; with the
/// timer disabled, or EBX zero (which the APM defines as no timer exit even
/// when ECX[1] is set), there is no guest deadline and only the safety backstop
/// bounds the park. A nonzero EBX is an upper bound in nanoseconds (see the
/// helper) and is capped by the same backstop.
fn monitor_park_timeout(ecx: u32, ebx: u32) -> std::time::Duration {
    if ecx & 2 != 0 && ebx != 0 {
        std::time::Duration::from_nanos(u64::from(ebx)).min(MONITOR_PARK_BACKSTOP)
    } else {
        MONITOR_PARK_BACKSTOP
    }
}

/// AMD `MWAITX`: when the monitor armed by `MONITORX` still names an unchanged
/// word, park the calling guest slice on that word. Only a shared slice may
/// block (it runs beside other guest slices, so the writer can progress); an
/// exclusive slice holds the execution token and only takes the yield hint.
/// The monitor is consumed either way: it is one-shot.
extern "C" fn mwaitx_helper(ctx: *mut BlockContext, cpu: *mut CpuState) {
    unsafe {
        // Same slice break as before: the hint ends the block at the
        // dispatcher, whether or not the park actually slept.
        (*ctx).wait_hint = 1;
        let Some((address, expected)) = (*cpu).take_monitor() else {
            return;
        };
        // AMD APM Vol. 3, MWAITX: EAX holds C-state/sub-state hints (ignored:
        // hints may be ignored), ECX[0] lets an interrupt break the wait with
        // IF=0, ECX[1] enables the EBX timer, ECX[31:2] are reserved, and EBX
        // is the maximum wait in TSC clocks. With ECX[1]=1 and EBX=0 the timer
        // is not an exit condition, exactly as with ECX[1]=0.
        let ecx = (*cpu).gpr[Register::Rcx as usize] as u32;
        let ebx = (*cpu).gpr[Register::Rbx as usize] as u32;
        if (*ctx).shared == 0 || !crate::host_threads::monitor_park_enabled() {
            return;
        }
        let current = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u32(address),
            |mem| mem.read_u32(address),
        );
        let Ok(current) = current else {
            return;
        };
        if current != expected {
            return;
        }
        // Only a dense, writable, 4-byte-aligned guest word has a stable host
        // address Mach ULW can wait on; anything else keeps the yield hint.
        if address % 4 != 0 {
            return;
        }
        let memory = &*(*ctx).memory_ptr;
        let Some((host, guest_base, _)) = memory.dense_write_span(address, 4) else {
            return;
        };
        let Ok(offset) = usize::try_from(address - guest_base) else {
            return;
        };
        let host = host.wrapping_add(offset) as usize;
        // A TSC timeout is an upper bound in nanoseconds: with no modelled
        // TSC frequency, a real TSC at 1 GHz or faster expires no later than
        // that, and an early return from MWAITX is architecturally allowed.
        let timeout = monitor_park_timeout(ecx, ebx);
        let _ = crate::host_threads::park_on_monitor(address, host, expected, Some(timeout));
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
        let result = with_helper_memory(
            ctx,
            |mem| mem.guest_write_u8(addr, val as u8),
            |mem| mem.write_bytes(addr, &[val as u8]),
        );
        if let Err(e) = result {
            report_write_error(ctx, e);
        } else {
            watch_access("store", addr, &(val as u8).to_le_bytes());
            sample_guest_word_here(ctx);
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
        let mut byte = [0u8; 1];
        let read = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u8(addr),
            |mem| mem.read_bytes(addr, &mut byte).map(|()| byte[0]),
        );
        match read {
            Ok(v) => {
                watch_access("load", addr, &v.to_le_bytes());
                v as u64
            }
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
        let mut half = [0u8; 2];
        let read = with_helper_memory(
            ctx,
            |mem| mem.guest_read_u16(addr),
            |mem| {
                mem.read_bytes(addr, &mut half)
                    .map(|()| u16::from_le_bytes(half))
            },
        );
        match read {
            Ok(v) => {
                watch_access("load", addr, &v.to_le_bytes());
                v as u64
            }
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

/// Slots in the probes' multi-entry dense-span cache. Direct-mapped by
/// guest page, small enough that every slot stays in L1 beside the block
/// context on the probe path.
const FAST_SPAN_SLOTS: usize = 8;

/// One dense-span proof in [`FAST_SPAN_CACHE`]: a guest span
/// `[guest_base, guest_end)` inside one dense region, the region's host
/// base pointer (bit 63 set iff a store in `epoch` proved the span
/// writable, exactly as in the emitter-visible mirror), the epoch the
/// proof was made in, and the identity of the native call's block context.
/// Zero (`EMPTY`) never matches: epochs are never 0 and an empty span
/// rejects every address.
#[derive(Clone, Copy)]
struct FastSpanSlot {
    guest_base: u64,
    guest_end: u64,
    host_base: u64,
    epoch: u64,
    ctx: u64,
}

impl FastSpanSlot {
    const EMPTY: Self = Self {
        guest_base: 0,
        guest_end: 0,
        host_base: 0,
        epoch: 0,
        ctx: 0,
    };
}

thread_local! {
    /// The probes' dense-span cache, one array per executing thread (a
    /// native call never migrates threads, and helpers only ever run on
    /// the thread executing the block). Entries are served only to the
    /// context and epoch that filled them, and a fresh context
    /// (`fast_epoch == 0`, before its first dense proof) drops the whole
    /// array, so an entry can never outlive the call that proved it even
    /// when a later call reuses the same context address at the same
    /// epoch. A nested call on this thread may clear the outer call's
    /// entries; the outer call then simply re-proves them (a miss costs
    /// the resolver walk, never a wrong pointer). `UnsafeCell`, not
    /// `Cell`: a lookup must copy out one 40-byte slot, not the whole
    /// array, and the array is only ever touched from this thread's
    /// probes, never re-entrantly during an access.
    static FAST_SPAN_CACHE: std::cell::UnsafeCell<[FastSpanSlot; FAST_SPAN_SLOTS]> =
        const { std::cell::UnsafeCell::new([FastSpanSlot::EMPTY; FAST_SPAN_SLOTS]) };
}

/// The slot an access to `address` is cached in: by guest page, so spans
/// in the same region share an entry, and the alternating code/stack/heap
/// pages of an executing guest do not evict each other as the single
/// emitter-visible entry did. Only a hash — a collision replaces the slot
/// and the next access re-proves it through the resolver.
#[inline]
fn fast_span_slot_index(address: u64) -> usize {
    let page = (address >> 12) as usize;
    (page ^ (page >> 3)) & (FAST_SPAN_SLOTS - 1)
}

/// Drop every probe-cache entry when `ctx` is fresh (its emitter-visible
/// `fast_epoch` is still the zero initialiser, i.e. no dense span has been
/// proven yet in this native call). Called at the top of both probes, so
/// entries from an earlier call on this thread are gone before the first
/// lookup of a new call; mid-call this is a single predictable branch
/// because a proven span leaves `fast_epoch` at the live epoch.
#[inline]
fn fast_span_cache_reset_if_fresh(ctx: *mut BlockContext) {
    unsafe {
        if (*ctx).fast_epoch == 0 {
            FAST_SPAN_CACHE
                .with(|cache| unsafe { *cache.get() = [FastSpanSlot::EMPTY; FAST_SPAN_SLOTS] });
        }
    }
}

/// The cached proof for `[address, address + size)` if the slot for
/// `address` holds this call's span in this call's epoch (and, when
/// `need_writable`, its writable mark): the region's untagged host base,
/// guest span, and the tagged host word (so a load hit can mirror the
/// entry's writable proof into the emitter-visible words). This is the
/// probe-side analogue of the emitted inline check, with the same
/// validity argument as [`fast_load_probe`]'s: within one epoch no helper
/// can move a dense region's bytes, and any path that could stops the
/// epoch first, which the epoch equality here then rejects.
#[inline]
fn fast_span_lookup(
    ctx: *mut BlockContext,
    address: u64,
    size: u64,
    need_writable: bool,
) -> Option<(*const u8, u64, u64, u64)> {
    unsafe {
        let epoch = (*ctx).epoch;
        if epoch == STOPPED_EPOCH {
            return None;
        }
        let slot =
            FAST_SPAN_CACHE.with(|cache| unsafe { (*cache.get())[fast_span_slot_index(address)] });
        if slot.ctx != ctx as u64 || slot.epoch != epoch {
            return None;
        }
        if need_writable && slot.host_base & FAST_WRITABLE_BIT == 0 {
            return None;
        }
        let span = slot.guest_end.checked_sub(slot.guest_base)?;
        let offset = address.checked_sub(slot.guest_base)?;
        if offset.checked_add(size).is_none_or(|end| end > span) {
            return None;
        }
        Some((
            (slot.host_base & !FAST_WRITABLE_BIT) as *const u8,
            slot.guest_base,
            slot.guest_end,
            slot.host_base,
        ))
    }
}

/// Record a fresh proof for `address`'s slot and mirror it into the
/// emitter-visible words (so repeated accesses to the most recent span
/// hit inline with no helper call at all). The previous mirror entry is
/// demoted to the second mirrored span, so two alternating regions stay
/// inline-hit for both; across an epoch change the old entry is dropped
/// instead, because a proof is valid for one epoch only and the shared
/// `fast_epoch` word would otherwise stamp it as current. `tagged_host_base`
/// carries the writable mark exactly when the proof is a store proof.
/// Callers hold a live epoch; the mirrored `fast_epoch` is that epoch.
#[inline]
fn fast_span_remember(
    ctx: *mut BlockContext,
    address: u64,
    guest_base: u64,
    guest_end: u64,
    tagged_host_base: u64,
) {
    mirror_span(ctx, guest_base, guest_end, tagged_host_base);
    FAST_SPAN_CACHE.with(|cache| unsafe {
        (*cache.get())[fast_span_slot_index(address)] = FastSpanSlot {
            guest_base,
            guest_end,
            host_base: tagged_host_base,
            epoch: (*ctx).epoch,
            ctx: ctx as u64,
        };
    });
}

// Shared image spans expire with the block permit. Only exclusive probes
// populate the separate thread-local cache above.
#[inline]
fn mirror_span(ctx: *mut BlockContext, guest_base: u64, guest_end: u64, tagged_host_base: u64) {
    unsafe {
        let epoch = (*ctx).epoch;
        if (*ctx).fast_epoch == epoch {
            (*ctx).fast_guest_base2 = (*ctx).fast_guest_base;
            (*ctx).fast_guest_end2 = (*ctx).fast_guest_end;
            (*ctx).fast_host_base2 = (*ctx).fast_host_base;
        } else {
            (*ctx).fast_guest_base2 = 0;
            (*ctx).fast_guest_end2 = 0;
            (*ctx).fast_host_base2 = 0;
        }
        (*ctx).fast_guest_base = guest_base;
        (*ctx).fast_guest_end = guest_end;
        (*ctx).fast_host_base = tagged_host_base;
        (*ctx).fast_epoch = epoch;
    }
}

/// Probe and load for an eligible inline scalar load (see
/// `Emitter::emit_inline_load`): the emitted code has already computed the
/// effective address in X1 and missed the cached-region check, so this helper
/// performs the access exactly as the `read_u*_helper` for `size` would —
/// same helper-call accounting, same already-recorded-exit shortcut, same
/// canonical-address fault, and on any failure the same
/// `ExitReason::MemoryFault` naming the same first bad byte — and records
/// the span in the probe cache ([`FAST_SPAN_CACHE`]), mirroring it into the
/// cached-region words, when the whole span lies in one readable, non-guard
/// dense region. A later call for any cached span is then an array lookup
/// instead of a resolver walk, and a repeat of the most recent span needs
/// no call at all.
///
/// The cached host pointer stays valid until the epoch changes. Within one
/// epoch no helper can move a dense region's bytes: store helpers write dense
/// bytes in place, read helpers only split a region while consuming a guard
/// page on a fault that ends the block before any further inline load, and
/// the shared-semantics paths that preserve the epoch are register-only
/// forms, memory reads (a faulting one records an exit, which stops the
/// epoch before any further inline load), and explicit stores
/// [`note_store`] has just proven lie outside every code page before the
/// store runs — they write data bytes in place like the store helpers do.
/// Every other memory-touching path sets `epoch` to [`STOPPED_EPOCH`] before
/// it can mutate anything, which the emitted check treats as a miss.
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
        // Concurrent writes still require the region lock. Only immutable
        // image reads may populate the block-local read mirror.
        // A shared block already requires this path regardless of scheduler width.
        if (*ctx).shared != 0 || crate::scheduler::guest_overlap_possible() {
            return shared_probe_load(ctx, address, size);
        }
        fast_span_cache_reset_if_fresh(ctx);
        let mem = &mut *(*ctx).memory_ptr;
        // A probe-cache hit mirrors the entry (keeping its writable proof,
        // if any) into the emitter-visible words; a miss falls back to the
        // resolver and records the fresh *read* proof, whose untagged host
        // word carries no writable mark, so an inline store to this span
        // must still take the store probe until a successful store
        // re-marks it. Other slots' entries are untouched either way.
        let resolved = if (*ctx).epoch == STOPPED_EPOCH {
            None
        } else {
            match fast_span_lookup(ctx, address, size, false) {
                Some((host_base, guest_base, guest_end, tagged)) => {
                    fast_span_remember(ctx, address, guest_base, guest_end, tagged);
                    Some((host_base, guest_base))
                }
                None => {
                    mem.dense_read_span(address, size)
                        .map(|(host_base, guest_base, guest_end)| {
                            fast_span_remember(
                                ctx,
                                address,
                                guest_base,
                                guest_end,
                                host_base as u64,
                            );
                            (host_base, guest_base)
                        })
                }
            }
        };
        if let Some((host_base, guest_base)) = resolved {
            // The span lies inside the dense allocation, so the unaligned
            // read is in bounds; guest and host are both little-endian.
            let ptr = host_base.add((address - guest_base) as usize);
            let value = match size {
                1 => u64::from(ptr.read_unaligned()),
                2 => u64::from((ptr as *const u16).read_unaligned()),
                4 => u64::from((ptr as *const u32).read_unaligned()),
                _ => (ptr as *const u64).read_unaligned(),
            };
            return watch_inline_load(ctx, address, value, size);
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
            Ok(value) => watch_inline_load(ctx, address, value, size),
            Err(e) => {
                fault(ctx, ExitReason::MemoryFault(e));
                0
            }
        }
    }
}

/// Host base pointer and guest span of the single dense region that wholly
/// contains `[address, address + size)` and is proven readable and writable
/// for it: [`GuestMemory::dense_write_span`] resolves that region once,
/// where the previous `dense_read_span` + `can_write` pair resolved it
/// twice. A write-only dense region still returns `None` here: the caller
/// then takes the checked fallback, which writes it correctly, just without
/// caching an inline proof. Sparse, guard, straddling and read-only spans
/// likewise return `None`.
fn dense_write_span(
    memory: &GuestMemory,
    address: u64,
    size: u64,
) -> Option<(*const u8, u64, u64)> {
    let (host, guest_base, guest_end) = memory.dense_write_span(address, size)?;
    Some((host.cast_const(), guest_base, guest_end))
}

/// Checked scalar load through [`SharedMemory`] for the concurrent executor:
/// the region's own lock protects the bytes on a miss,
/// and a fault is recorded exactly as the ordinary load helper records it.
fn shared_probe_load(ctx: *mut BlockContext, address: u64, size: u64) -> u64 {
    let memory = unsafe { &*(*ctx).memory_ptr };
    let shared = SharedMemory::new(memory);
    let mut buf = [0u8; 8];
    // SAFETY: after entering the block the dispatcher invalidates mappings
    // from earlier windows. Linked blocks keep this permit uninterrupted.
    // An exclusive slice can also reach this probe when overlap is
    // possible. Its helpers can change mappings, so never cache there.
    let hint = unsafe { ((*ctx).shared != 0).then(|| &mut (*ctx).shared_page) };
    let dst = &mut buf[..size as usize];
    if hint.as_ref().is_some_and(|hint| unsafe { hint.read(address, dst) }) {
        return watch_inline_load(ctx, address, u64::from_le_bytes(buf), size);
    }
    match shared.read_with_page_hint::<true>(address, dst, hint) {
        Ok(span) => {
            // The shared block permit covers this call and every linked
            // block using this context. Its mirrors start empty and expire
            // before the permit drops. Never set the writable tag or put a
            // shared pointer in the thread-local exclusive probe cache.
            if let Some((host, base, end)) = span {
                unsafe {
                    if (*ctx).shared != 0 && (*ctx).epoch != STOPPED_EPOCH {
                        mirror_span(ctx, base, end, host as u64);
                    }
                }
            }
            let value = u64::from_le_bytes(buf);
            watch_inline_load(ctx, address, value, size)
        }
        Err(error) => {
            fault(ctx, ExitReason::MemoryFault(error));
            0
        }
    }
}

/// Checked scalar store through [`SharedMemory`] for the concurrent executor;
/// the write reports itself to the counted guest-write scope inside the
/// shared handle, exactly as the checked store helper's write does.
fn shared_probe_store(ctx: *mut BlockContext, address: u64, value: u64, size: u64) {
    let memory = unsafe { &*(*ctx).memory_ptr };
    let shared = SharedMemory::new(memory);
    let data = value.to_le_bytes();
    let src = &data[..size as usize];
    // SAFETY: the dispatcher checks the mapping generation under the
    // current permit. Exclusive slices cannot use the hint.
    let result = if unsafe { (*ctx).shared != 0 } {
        unsafe { shared.write_scalar_with_hint(&mut (*ctx).shared_page, address, src) }
    } else {
        shared.write_bytes(address, src)
    };
    match result {
        Ok(()) => {
            watch_inline_store(ctx, address, value, size);
            sample_guest_word_here(ctx);
        }
        Err(error) => report_write_error(ctx, error),
    }
}

/// Probe and store for an eligible inline scalar store (see
/// `Emitter::emit_inline_store`): the emitted code has already computed the
/// effective address in X1 and the value in X2 and missed the
/// epoch/writable/span/code-hull check, so this helper performs the access
/// exactly as the `write_u*_helper` for `size` would — same helper-call
/// accounting, same already-recorded-exit shortcut, same canonical-address
/// fault, [`note_store`] before the write (so a store touching a cached
/// code page stops the epoch before anything is cached or marked), and on
/// any failure the same `ExitReason::MemoryFault` naming the same first
/// bad byte. When the whole span lies in one writable dense region (see
/// [`dense_write_span`]) and the epoch is live, it fills the cached-region
/// words in the current epoch with the writable mark set in
/// `fast_host_base` bit 63, writes the bytes in place through the host
/// pointer, and reports the store to the counted guest-write scope
/// exactly as the checked write path does. Every other shape takes the
/// checked guest write unchanged and caches nothing, so a faulting or
/// non-dense store can never leave an inline proof behind. The emitted
/// code re-stamps the mark after a successful return (see
/// `Emitter::emit_store_writable_mark`); the mark set here covers the
/// store that filled the cache.
///
/// `value` arrives in X2 and `size` in X3 (1, 2, 4 or 8). The argument
/// order mirrors the ordinary store helpers' `(ctx, address, value)` with
/// the width appended, as in [`fast_load_probe`]'s `(ctx, address, size)`.
extern "C" fn fast_store_probe(ctx: *mut BlockContext, address: u64, value: u64, size: u64) {
    debug_assert!(matches!(size, 1 | 2 | 4 | 8));
    unsafe {
        note_guest_memory_call(ctx);
        if (*ctx).exit_reason.is_some() {
            return;
        }
        if !check_guest_address(ctx, address, size as u8) {
            return;
        }
        note_store(ctx, address, size);
        // Concurrent executor: no inline proof may be cached (see
        // `fast_load_probe`); write through the shared handle instead.
        if (*ctx).shared != 0 || crate::scheduler::guest_overlap_possible() {
            shared_probe_store(ctx, address, value, size);
            return;
        }
        fast_span_cache_reset_if_fresh(ctx);
        let mem = &mut *(*ctx).memory_ptr;
        // A writable probe-cache hit reuses this slot's store proof (the
        // [`note_store`] above already re-ran the exact code-page test, so
        // a code-page store has stopped the epoch and misses here); a miss
        // re-proves writability through [`dense_write_span`] and records
        // the tagged entry. Either way only this address's slot changes.
        let resolved = if (*ctx).epoch == STOPPED_EPOCH {
            None
        } else {
            match fast_span_lookup(ctx, address, size, true) {
                Some((host_base, guest_base, guest_end, tagged)) => {
                    fast_span_remember(ctx, address, guest_base, guest_end, tagged);
                    Some((host_base, guest_base))
                }
                None => dense_write_span(mem, address, size).map(
                    |(host_base, guest_base, guest_end)| {
                        fast_span_remember(
                            ctx,
                            address,
                            guest_base,
                            guest_end,
                            (host_base as u64) | FAST_WRITABLE_BIT,
                        );
                        (host_base, guest_base)
                    },
                ),
            }
        };
        if let Some((host_base, guest_base)) = resolved {
            // The span lies inside the dense allocation, so the unaligned
            // write is in bounds; guest and host are both little-endian.
            let ptr = host_base.add((address - guest_base) as usize);
            match size {
                1 => (ptr as *mut u8).write_unaligned(value as u8),
                2 => (ptr as *mut u16).write_unaligned(value as u16),
                4 => (ptr as *mut u32).write_unaligned(value as u32),
                _ => (ptr as *mut u64).write_unaligned(value),
            }
            // The checked write paths report successful stores to the
            // counted guest-write scope from inside `GuestMemory`; this
            // in-place write bypasses them, so report it here.
            crate::graphics::note_cpu_store(mem, address, size as usize);
            watch_inline_store(ctx, address, value, size);
            sample_guest_word_here(ctx);
            return;
        }
        // Not one dense writable span (unmapped, read-only, guard, sparse,
        // straddling regions, a stopped epoch, or a code-page touch the
        // `note_store` above just stopped): the checked guest write
        // reproduces the ordinary store helper's fault exactly.
        let result = match size {
            1 => mem.guest_write_u8(address, value as u8),
            2 => mem.guest_write_u16(address, value as u16),
            4 => mem.guest_write_u32(address, value as u32),
            _ => mem.guest_write_u64(address, value),
        };
        match result {
            Ok(()) => {
                watch_inline_store(ctx, address, value, size);
                sample_guest_word_here(ctx);
            }
            Err(e) => fault(ctx, ExitReason::MemoryFault(e)),
        }
    }
}

extern "C" fn rdpru_helper(_ctx: *mut BlockContext, selector: u32) -> u64 {
    x86_exec::rdpru_count(selector)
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
            shared: 0,
            pending_exclusive: 0,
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
            fast_guest_base2: 0,
            fast_guest_end2: 0,
            fast_host_base2: 0,
            fast_epoch: 0,
            shared_page: Default::default(),
            wait_hint: 0,
            fallback_hist: None,
            rep_retired: 0,
            budget: u64::MAX,
        }
    }

    #[test]
    fn probe_fills_the_cache_and_returns_the_value() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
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
            Some(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                0x9000
            )))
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
            Some(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                0x3004
            )))
        );

        // Execute-only region: a permission fault naming "read".
        ctx.exit_reason = None;
        ctx.faulted = 0;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 4), 0);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: 0x2000,
                required: "read",
            }))
        );
    }

    #[test]
    fn probe_never_caches_in_a_stopped_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[9u8; 16])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.epoch = STOPPED_EPOCH;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 1), 9);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.exit_reason, None);
    }

    #[test]
    fn store_probe_writes_marks_writable_and_caches_the_span() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        // The writable span proof covers the whole dense region.
        let (host_base, guest_base, guest_end) =
            dense_write_span(&memory, 0x2002, 4).expect("dense writable span");
        assert_eq!((guest_base, guest_end), (0x2000, 0x2010));
        assert!(!host_base.is_null());

        let mut ctx = ctx_for(&mut memory);
        fast_store_probe(&mut ctx, 0x2002, 0xAABB_CCDD, 4);
        assert_eq!(ctx.faulted, 0);
        assert_eq!(ctx.exit_reason, None);
        assert_eq!(ctx.guest_memory_calls, 1);
        assert_eq!(ctx.fast_guest_base, 0x2000);
        assert_eq!(ctx.fast_guest_end, 0x2010);
        assert_eq!(ctx.fast_epoch, 7);
        assert_ne!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
        assert_ne!(ctx.fast_host_base & !FAST_WRITABLE_BIT, 0);
        assert_eq!(memory.read_u32(0x2002).unwrap(), 0xAABB_CCDD);

        // A later load of the same span hits its slot and keeps the slot's
        // writable proof in the mirrored word (only a fresh read *refill*
        // of an unproven span overwrites the word untagged).
        assert_eq!(fast_load_probe(&mut ctx, 0x2002, 4), 0xAABB_CCDD);
        assert_ne!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
        assert!(fast_span_lookup(&mut ctx, 0x2002, 4, true).is_some());
    }

    #[test]
    fn alternating_spans_keep_independent_load_and_store_proofs() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        let mut memory = GuestMemory::new();
        for base in [0x2000u64, 0x3000, 0x4000] {
            memory
                .map_region_with_data(base, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
        }
        // Distinct pages land in distinct slots.
        assert_ne!(fast_span_slot_index(0x2000), fast_span_slot_index(0x3000));
        assert_ne!(fast_span_slot_index(0x2000), fast_span_slot_index(0x4000));
        assert_ne!(fast_span_slot_index(0x3000), fast_span_slot_index(0x4000));

        let mut ctx = ctx_for(&mut memory);
        fast_store_probe(&mut ctx, 0x2000, 0x1111_1111_1111_1111, 8);
        fast_store_probe(&mut ctx, 0x3000, 0x2222_2222_2222_2222, 8);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_some());
        assert!(fast_span_lookup(&mut ctx, 0x3000, 8, true).is_some());

        // Loads of each span hit their own slots and disturb neither
        // slot's writable proof (the single-entry cache cleared the other
        // span's proof on every refill).
        assert_eq!(fast_load_probe(&mut ctx, 0x3000, 8), 0x2222_2222_2222_2222);
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 8), 0x1111_1111_1111_1111);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_some());
        assert!(fast_span_lookup(&mut ctx, 0x3000, 8, true).is_some());

        // A fresh read proof for a third span mirrors untagged (no write
        // proof of its own) but leaves the first two slots' proofs intact.
        assert_eq!(fast_load_probe(&mut ctx, 0x4000, 8), 0);
        assert!(fast_span_lookup(&mut ctx, 0x4000, 8, false).is_some());
        assert!(fast_span_lookup(&mut ctx, 0x4000, 8, true).is_none());
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_some());
        assert!(fast_span_lookup(&mut ctx, 0x3000, 8, true).is_some());

        // A store through the first span's retained proof lands correctly.
        fast_store_probe(&mut ctx, 0x2000, 0x3333_3333_3333_3333, 8);
        assert_eq!(ctx.faulted, 0);
        assert_eq!(memory.read_u64(0x2000).unwrap(), 0x3333_3333_3333_3333);
        assert_eq!(memory.read_u64(0x3000).unwrap(), 0x2222_2222_2222_2222);
    }

    #[test]
    fn colliding_spans_evict_and_reprove_without_wrong_bytes() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        let mut memory = GuestMemory::new();
        for base in [0x2000u64, 0xB000] {
            memory
                .map_region_with_data(base, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
                .unwrap();
        }
        // 0x2000 (page 2) and 0xB000 (page 11) hash to the same slot.
        assert_eq!(fast_span_slot_index(0x2000), fast_span_slot_index(0xB000));

        let mut ctx = ctx_for(&mut memory);
        fast_store_probe(&mut ctx, 0x2000, 0xAAAA_AAAA_AAAA_AAAA, 8);
        fast_store_probe(&mut ctx, 0xB000, 0xBBBB_BBBB_BBBB_BBBB, 8);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_none());
        assert!(fast_span_lookup(&mut ctx, 0xB000, 8, true).is_some());

        // The evicted span re-proves through the resolver and reads its
        // own bytes, never the colliding span's.
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 8), 0xAAAA_AAAA_AAAA_AAAA);
        fast_store_probe(&mut ctx, 0xB000, 0xCCCC_CCCC_CCCC_CCCC, 8);
        assert_eq!(memory.read_u64(0x2000).unwrap(), 0xAAAA_AAAA_AAAA_AAAA);
        assert_eq!(memory.read_u64(0xB000).unwrap(), 0xCCCC_CCCC_CCCC_CCCC);
    }

    #[test]
    fn fresh_context_drops_the_previous_calls_entries() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[9u8; 16])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        fast_store_probe(&mut ctx, 0x2000, 0x1111_1111_1111_1111, 8);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_some());

        // A new native call arrives with a zero-initialised context; its
        // first probe drops every entry the previous call left behind, so
        // the old context can no longer be served proofs.
        let mut fresh = ctx_for(&mut memory);
        fast_span_cache_reset_if_fresh(&mut fresh);
        assert!(fast_span_lookup(&mut ctx, 0x2000, 8, true).is_none());
        assert_eq!(
            fast_load_probe(&mut fresh, 0x2000, 8),
            0x1111_1111_1111_1111
        );
    }

    /// Opt-in timing for the probe-cache hit against the resolver paths it
    /// replaces, in a deep region table. Run in release on an idle host:
    ///
    /// ```text
    /// cargo test --release -p xenora-loader --lib fast_span_lookup_timing -- --ignored --nocapture
    /// ```
    ///
    /// Every sample is checked: alternating accesses across eight cached
    /// spans must return each span's own value throughout.
    #[test]
    #[ignore = "manual dense-span probe timing run; release build on an otherwise idle host"]
    fn fast_span_lookup_timing() {
        use std::hint::black_box;
        use std::time::Instant;

        let accesses = 65_536usize;
        let samples = 9usize;
        let mut memory = GuestMemory::new();
        for index in 0..1024u64 {
            memory
                .map_region(
                    0x100_0000 + index * 0x2000,
                    4096,
                    MemoryPermissions::READ_WRITE,
                )
                .unwrap();
        }
        let targets: Vec<u64> = (0..8u64)
            .map(|index| 0x100_0000 + 1024 * 0x2000 + index * 0x1000)
            .collect();
        let mut slots: Vec<usize> = targets.iter().map(|&at| fast_span_slot_index(at)).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), targets.len(), "targets must not collide");
        for (index, &base) in targets.iter().enumerate() {
            memory
                .map_region_with_data(base, 4096, MemoryPermissions::READ_WRITE, &[0u8; 4096])
                .unwrap();
            memory.write_u64(base, 0x1000 + index as u64).unwrap();
        }

        let mut ctx = ctx_for(&mut memory);
        for &base in &targets {
            fast_store_probe(&mut ctx, base, 0x1000 + (base / 0x1000 % 8), 8);
        }
        // Re-stamp distinct values through the checked path so each span
        // holds `0x1000 + index` for the read loops below.
        for (index, &base) in targets.iter().enumerate() {
            memory.write_u64(base, 0x1000 + index as u64).unwrap();
        }
        let ctx_ptr = &mut ctx as *mut BlockContext;

        let median = |label: &str, mut run: Box<dyn FnMut() -> u64>| {
            let mut timings = Vec::with_capacity(samples);
            for sample in 0..samples + 2 {
                let started = Instant::now();
                let checked = run();
                let elapsed = started.elapsed();
                let _ = black_box(checked);
                if sample >= 2 {
                    timings.push(elapsed.as_nanos() as f64 / accesses as f64);
                }
            }
            timings.sort_by(f64::total_cmp);
            println!(
                "fast-span op={label} accesses={accesses} samples={samples} median_ns_per_access={:.3}",
                timings[timings.len() / 2]
            );
        };

        let expected_read: u64 = (0..accesses)
            .map(|step| 0x1000u64 + (step & 7) as u64)
            .sum();
        median(
            "probe_lookup_hit_read",
            Box::new(|| {
                let mut sum = 0u64;
                for step in 0..accesses {
                    let base = black_box(targets[step & 7]);
                    let (host, guest_base, _, _) =
                        fast_span_lookup(ctx_ptr, base, 8, true).expect("probe hit");
                    sum += unsafe {
                        (host.add((base - guest_base) as usize) as *const u64).read_unaligned()
                    };
                }
                assert_eq!(sum, expected_read);
                sum
            }),
        );
        median(
            "dense_read_span_resolver",
            Box::new(|| {
                let mut sum = 0u64;
                for step in 0..accesses {
                    let base = black_box(targets[step & 7]);
                    let (host, guest_base, _) =
                        memory.dense_read_span(base, 8).expect("dense span");
                    sum += unsafe {
                        (host.add((base - guest_base) as usize) as *const u64).read_unaligned()
                    };
                }
                assert_eq!(sum, expected_read);
                sum
            }),
        );
        median(
            "dense_write_span_resolver",
            Box::new(|| {
                let mut found = 0u64;
                for step in 0..accesses {
                    let base = black_box(targets[step & 7]);
                    if dense_write_span(&memory, base, 8).is_some() {
                        found += 1;
                    }
                }
                assert_eq!(found, accesses as u64);
                found
            }),
        );
        median(
            "store_probe_alternating",
            Box::new(|| {
                for step in 0..accesses {
                    let base = black_box(targets[step & 7]);
                    fast_store_probe(ctx_ptr, base, step as u64, 8);
                }
                assert_eq!(ctx.faulted, 0);
                accesses as u64
            }),
        );
    }

    #[test]
    fn store_probe_write_only_region_writes_without_caching() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x2000,
                16,
                MemoryPermissions {
                    read: false,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        // No read proof, hence no dense write span to cache; the checked
        // fallback must still land the store.
        assert!(dense_write_span(&memory, 0x2000, 4).is_none());
        let mut ctx = ctx_for(&mut memory);
        fast_store_probe(&mut ctx, 0x2000, 0x1122_3344_5566_7788, 8);
        assert_eq!(ctx.faulted, 0);
        assert_eq!(ctx.exit_reason, None);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
        assert_eq!(
            memory.read_u64_bypass(0x2000).unwrap(),
            0x1122_3344_5566_7788
        );
    }

    #[test]
    fn store_probe_faults_exactly_like_the_store_helpers() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_ONLY, &[7u8; 16])
            .unwrap();
        memory
            .map_region(0x3000, 4, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(0x3000, 0xDEAD_BEEF).unwrap();
        let mut ctx = ctx_for(&mut memory);

        // Unmapped: the fault names the access address.
        fast_store_probe(&mut ctx, 0x9000, 1, 8);
        assert_eq!(ctx.faulted, 1);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                0x9000
            )))
        );
        assert_eq!(ctx.fast_epoch, 0);

        // Writable span straddling the end of the 4-byte region at 0x3000:
        // the fault names the first byte past the region and the first
        // piece is left untouched, as the resolver checks the whole span.
        ctx.exit_reason = None;
        ctx.faulted = 0;
        fast_store_probe(&mut ctx, 0x3002, 0xFFFF_FFFF, 4);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                0x3004
            )))
        );
        assert_eq!(memory.read_u32(0x3000).unwrap(), 0xDEAD_BEEF);
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);

        // Read-only region: a permission fault naming "write", no mark.
        ctx.exit_reason = None;
        ctx.faulted = 0;
        fast_store_probe(&mut ctx, 0x2000, 1, 4);
        assert_eq!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: 0x2000,
                required: "write",
            }))
        );
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0x0707_0707);
    }

    #[test]
    fn store_probe_never_caches_or_marks_in_a_stopped_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[9u8; 16])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.epoch = STOPPED_EPOCH;
        fast_store_probe(&mut ctx, 0x2000, 0x34, 1);
        // The store itself still runs through the checked fallback.
        assert_eq!(ctx.exit_reason, None);
        assert_eq!(memory.read_u8(0x2000).unwrap(), 0x34);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
    }

    #[test]
    fn store_probe_to_a_code_page_stops_the_epoch_without_marking() {
        let code_page_runs = [(0x2, 0x3)];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.code_start = 0x2000;
        ctx.code_end = 0x2010;
        ctx.code_pages = code_page_runs.as_ptr();
        ctx.code_page_runs = code_page_runs.len();
        fast_store_probe(&mut ctx, 0x2000, 0xAABB_CCDD, 4);
        // The store lands (self-modifying code is architecturally a plain
        // store), but the epoch stops before any cache/mark is installed,
        // exactly as `note_store` stops it for the store helpers.
        assert_eq!(memory.read_u32(0x2000).unwrap(), 0xAABB_CCDD);
        assert_eq!(ctx.epoch, STOPPED_EPOCH);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
    }

    fn decode_one(code: &[u8]) -> Insn {
        crate::x86_decode::decode(0x1000, |at| {
            code.get((at - 0x1000) as usize).copied().ok_or(())
        })
        .unwrap()
    }

    fn cpu_with(reg: Register, value: u64) -> CpuState {
        let mut cpu = CpuState::new(0x1000, 0);
        cpu.gpr[reg as usize] = value;
        cpu
    }

    #[test]
    fn shared_short_repeats_finish_without_retry() {
        for opcode in [0xa4, 0xaa, 0xac, 0xae, 0xa6] {
            let insn = decode_one(&[0xf3, opcode]);
            for count in 0..=2 {
                let mut memory = GuestMemory::new();
                memory
                    .map_region_with_data(0x2000, 2, MemoryPermissions::READ_WRITE, &[7, 0])
                    .unwrap();
                let mut ctx = ctx_for(&mut memory);
                ctx.shared = 1;
                let mut cpu = cpu_with(Register::Rcx, count);
                cpu.set(Register::Rax, 7);
                if count != 0 {
                    cpu.set(Register::Rsi, 0x2000);
                    cpu.set(Register::Rdi, 0x2001);
                }
                execute_helper::<false>(&mut ctx, &mut cpu, &insn);
                assert_eq!(ctx.rep_retired, 0);
                assert_eq!(ctx.pending_exclusive, u64::from(count > 1));
                assert_eq!(cpu.rip, if count > 1 { 0x1000 } else { 0x1002 });
                assert_eq!(cpu.get(Register::Rcx), if count > 1 { count } else { 0 });
                let stored = count == 1 && matches!(opcode, 0xa4 | 0xaa);
                assert_eq!(memory.read_u8(0x2001).unwrap(), if stored { 7 } else { 0 });
            }
        }
    }

    #[test]
    fn shared_last_movs_fault_does_not_retire_or_advance() {
        let mut memory = GuestMemory::new();
        let mut ctx = ctx_for(&mut memory);
        ctx.shared = 1;
        let mut cpu = cpu_with(Register::Rcx, 1);
        cpu.set(Register::Rsi, 0x2000);
        execute_helper::<false>(&mut ctx, &mut cpu, &decode_one(&[0xf3, 0xa4]));
        assert!(matches!(
            ctx.exit_reason,
            Some(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x2000)))
        ));
        assert_eq!(ctx.pending_exclusive, 0);
        assert_eq!(ctx.faulted, 1);
        assert_eq!(ctx.rep_retired, 0);
        assert_eq!(cpu.rip, 0x1000);
        assert_eq!(cpu.get(Register::Rcx), 1);
        assert_eq!(cpu.get(Register::Rsi), 0x2000);
    }

    #[test]
    fn shared_effect_preserves_register_and_read_only_forms() {
        let cpu = cpu_with(Register::Rax, 0x3000);
        let preserve: &[&[u8]] = &[
            &[0x48, 0xC1, 0xE0, 0x03], // shl rax, 3
            &[0x48, 0xF7, 0xF0],       // div rax
            &[0x48, 0x0F, 0xAF, 0xC1], // imul rax, rcx
            &[0x48, 0x8B, 0x00],       // mov rax, [rax]
            &[0x48, 0x3B, 0x00],       // cmp rax, [rax]
            &[0x48, 0x6B, 0x00, 0x03], // imul rax, [rax], 3
            &[0x0F, 0xB6, 0x00],       // movzx eax, byte [rax]
            &[0x58],                   // pop rax (stack read, register write)
        ];
        for code in preserve {
            let insn = decode_one(code);
            assert!(
                matches!(
                    shared_semantics_epoch_effect(&cpu, &insn),
                    SharedEpochEffect::Preserve
                ),
                "{code:02x?} ({:?}) must preserve the epoch",
                insn.op
            );
        }
    }

    #[test]
    fn shared_effect_reports_explicit_stores_with_address_and_size() {
        let cpu = cpu_with(Register::Rax, 0x3000);
        let store = |code: &[u8]| {
            let insn = decode_one(code);
            match shared_semantics_epoch_effect(&cpu, &insn) {
                SharedEpochEffect::Store { address, size } => (address, size),
                _ => panic!("{code:02x?} ({:?}) must be an explicit store", insn.op),
            }
        };
        assert_eq!(store(&[0x48, 0xC1, 0x20, 0x02]), (0x3000, 8)); // shl qword [rax], 2
        assert_eq!(store(&[0x89, 0x08]), (0x3000, 4)); // mov [rax], ecx
        assert_eq!(store(&[0x01, 0x08]), (0x3000, 4)); // add [rax], ecx
        assert_eq!(store(&[0xF0, 0x01, 0x08]), (0x3000, 4)); // lock add [rax], ecx
        // RIP-relative: the 8-byte instruction ends at 0x1008, displacement 0.
        assert_eq!(
            store(&[0x48, 0xC1, 0x25, 0x00, 0x00, 0x00, 0x00, 0x02]),
            (0x1008, 8)
        );
    }

    #[test]
    fn shared_effect_stops_everything_unproven() {
        let cpu = cpu_with(Register::Rax, 0x3000);
        let stop: &[&[u8]] = &[
            &[0x50],                   // push rax (implicit stack store)
            &[0xFF, 0x30],             // push qword [rax]
            &[0xFF, 0xD0],             // call rax (implicit stack store)
            &[0x8F, 0x00],             // pop qword [rax] (RSP-shifted address)
            &[0x0F, 0xAE, 0x00],       // fxsave [rax]
            &[0xA5],                   // movsw (implicit RDI store)
            &[0x0F, 0x01, 0xFC],       // clzero (implicit 64-byte store)
            &[0x66, 0x0F, 0xEB, 0xC0], // por xmm0, xmm0 (SIMD fallback)
        ];
        for code in stop {
            let insn = decode_one(code);
            assert!(
                matches!(
                    shared_semantics_epoch_effect(&cpu, &insn),
                    SharedEpochEffect::Stop
                ),
                "{code:02x?} ({:?}) must stop the epoch",
                insn.op
            );
        }
    }

    #[test]
    fn shared_effect_stops_masked_vector_moves_and_wait_hints() {
        let cpu = cpu_with(Register::Rax, 0x3000);
        // Every masked form, load and store, plus the implicit-RDI
        // Maskmovdqu in both its legacy and VEX shapes. A whole-vector
        // lowering of any of these would read or overwrite masked-off
        // lanes the architecture never accesses.
        let stop: &[&[u8]] = &[
            &[0xC4, 0xE2, 0x7D, 0x2C, 0x08], // vmaskmovps ymm1, ymm0, [rax]
            &[0xC4, 0xE2, 0x7D, 0x2E, 0x08], // vmaskmovps [rax], ymm0, ymm1
            &[0xC4, 0xE2, 0x7D, 0x8C, 0x08], // vpmaskmovd ymm1, ymm0, [rax]
            &[0xC4, 0xE2, 0x7D, 0x8E, 0x08], // vpmaskmovd [rax], ymm0, ymm1
            &[0x66, 0x0F, 0xF7, 0xDB],       // maskmovdqu xmm3, xmm3 (implicit RDI)
            &[0xC5, 0xF9, 0xF7, 0xDB],       // vmaskmovdqu xmm3, xmm3 (implicit RDI)
            &[0xF3, 0x90],                   // pause
            &[0x0F, 0x01, 0xFB],             // mwaitx
            &[0x0F, 0x01, 0xFA],             // monitorx
        ];
        for code in stop {
            let insn = decode_one(code);
            assert!(
                matches!(
                    shared_semantics_epoch_effect(&cpu, &insn),
                    SharedEpochEffect::Stop
                ),
                "{code:02x?} ({:?}, encoding {:?}) must stop the epoch",
                insn.op,
                insn.encoding
            );
        }
    }

    #[test]
    fn helper_masked_store_writes_only_enabled_lanes_and_stops_epoch() {
        // vmaskmovps [rax], ymm0, ymm1: VEX.vvvv (ymm0) is the mask,
        // ModRM.reg (ymm1) is the value. Lanes 0, 2 and 5 are enabled.
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 32, MemoryPermissions::READ_WRITE, &[0xAA; 32])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        let mut cpu = cpu_with(Register::Rax, 0x2000);
        let lanes = |values: [u32; 8]| {
            // Low half first in memory order: lane 0 is the lowest dword.
            let low = values[..4]
                .iter()
                .enumerate()
                .fold(0u128, |acc, (i, v)| acc | u128::from(*v) << (32 * i));
            let high = values[4..]
                .iter()
                .enumerate()
                .fold(0u128, |acc, (i, v)| acc | u128::from(*v) << (32 * i));
            (low, high)
        };
        let (value_low, value_high) = lanes([
            0x1111_1111,
            0x2222_2222,
            0x3333_3333,
            0x4444_4444,
            0x5555_5555,
            0x6666_6666,
            0x7777_7777,
            0x8888_8888,
        ]);
        let (mask_low, mask_high) = lanes([0x8000_0000, 0, 0x8000_0000, 0, 0, 0x8000_0000, 0, 0]);
        cpu.xmm[0] = mask_low;
        cpu.ymm_high[0] = mask_high;
        cpu.xmm[1] = value_low;
        cpu.ymm_high[1] = value_high;
        let insn = decode_one(&[0xC4, 0xE2, 0x7D, 0x2E, 0x08]);
        assert_eq!(insn.op, Op::Maskmovps);
        assert_eq!(insn.encoding, Encoding::RmXmm);
        execute_helper::<false>(&mut ctx, &mut cpu, &insn);
        assert_eq!(ctx.exit_reason, None);
        assert_eq!(ctx.faulted, 0);
        assert_eq!(ctx.epoch, STOPPED_EPOCH);
        // Enabled lanes hold the stored values; masked-off lanes keep the
        // seeded bytes a whole-vector store would have overwritten.
        let mut stored = [0u8; 32];
        memory.read_bytes(0x2000, &mut stored).unwrap();
        let dword =
            |lane: usize| u32::from_le_bytes(stored[lane * 4..lane * 4 + 4].try_into().unwrap());
        assert_eq!(dword(0), 0x1111_1111);
        assert_eq!(dword(1), 0xAAAA_AAAA);
        assert_eq!(dword(2), 0x3333_3333);
        assert_eq!(dword(3), 0xAAAA_AAAA);
        assert_eq!(dword(4), 0xAAAA_AAAA);
        assert_eq!(dword(5), 0x6666_6666);
        assert_eq!(dword(6), 0xAAAA_AAAA);
        assert_eq!(dword(7), 0xAAAA_AAAA);
        // The store writes memory only; both source registers survive.
        assert_eq!(cpu.xmm[0], mask_low);
        assert_eq!(cpu.ymm_high[0], mask_high);
        assert_eq!(cpu.xmm[1], value_low);
        assert_eq!(cpu.ymm_high[1], value_high);
    }

    #[test]
    fn helper_pause_and_mwaitx_set_wait_hint_but_monitorx_does_not() {
        // Through the shared semantics these are NOPs (as in the
        // interpreter); Pause/Mwaitx additionally end the scheduled slice
        // via `wait_hint`, matching their native lowering, while Monitorx
        // stays a plain NOP with no yield of its own.
        for (code, want_hint) in [
            (&[0xF3, 0x90][..], 1u64),       // pause
            (&[0x0F, 0x01, 0xFB][..], 1u64), // mwaitx
            (&[0x0F, 0x01, 0xFA][..], 0u64), // monitorx
        ] {
            let mut memory = GuestMemory::new();
            let mut ctx = ctx_for(&mut memory);
            let mut cpu = cpu_with(Register::Rax, 0x3000);
            let insn = decode_one(code);
            execute_helper::<false>(&mut ctx, &mut cpu, &insn);
            assert_eq!(ctx.exit_reason, None, "{code:02x?}");
            assert_eq!(ctx.epoch, STOPPED_EPOCH, "{code:02x?} ({:?})", insn.op);
            assert_eq!(ctx.wait_hint, want_hint, "{code:02x?} ({:?})", insn.op);
        }
    }

    #[test]
    fn shared_effect_stops_locked_rmw_crossing_16_byte_boundary() {
        // lock add [rax], ecx: 4-byte operand at 0x300e crosses a 16-byte
        // boundary (legal on x86, fatal to ARM64 atomics) -> Stop; the
        // same form inside one boundary stays a plain Store.
        let insn = decode_one(&[0xF0, 0x01, 0x08]);
        assert!(insn.lock);
        let crossing = cpu_with(Register::Rax, 0x300E);
        assert!(matches!(
            shared_semantics_epoch_effect(&crossing, &insn),
            SharedEpochEffect::Stop
        ));
        let inside = cpu_with(Register::Rax, 0x3000);
        assert!(matches!(
            shared_semantics_epoch_effect(&inside, &insn),
            SharedEpochEffect::Store {
                address: 0x3000,
                size: 4
            }
        ));
    }

    #[test]
    fn helper_shift_register_keeps_epoch_and_links() {
        let mut memory = GuestMemory::new();
        let mut ctx = ctx_for(&mut memory);
        let mut cpu = cpu_with(Register::Rax, 0x21);
        let insn = decode_one(&[0x48, 0xC1, 0xE0, 0x03]); // shl rax, 3
        execute_helper::<false>(&mut ctx, &mut cpu, &insn);
        assert_eq!(cpu.gpr[Register::Rax as usize], 0x21 << 3);
        assert_eq!(ctx.epoch, 7);
        assert_eq!(ctx.exit_reason, None);
    }

    #[test]
    fn helper_memory_read_keeps_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x2000,
                8,
                MemoryPermissions::READ_WRITE,
                &3u64.to_le_bytes(),
            )
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        let mut cpu = cpu_with(Register::Rbx, 0x2000);
        let insn = decode_one(&[0x48, 0x8B, 0x03]); // mov rax, [rbx]
        execute_helper::<false>(&mut ctx, &mut cpu, &insn);
        assert_eq!(cpu.gpr[Register::Rax as usize], 3);
        assert_eq!(ctx.epoch, 7);
        assert_eq!(ctx.exit_reason, None);
    }

    #[test]
    fn helper_store_to_data_keeps_epoch_but_store_to_code_stops_it() {
        for code_page in [false, true] {
            let code_page_runs = [(0x2, 0x3)];
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(
                    0x2000,
                    8,
                    MemoryPermissions::READ_WRITE,
                    &3u64.to_le_bytes(),
                )
                .unwrap();
            let mut ctx = ctx_for(&mut memory);
            if code_page {
                ctx.code_start = 0x2000;
                ctx.code_end = 0x2008;
                ctx.code_pages = code_page_runs.as_ptr();
                ctx.code_page_runs = code_page_runs.len();
            }
            let mut cpu = cpu_with(Register::Rax, 0x2000);
            let insn = decode_one(&[0x48, 0xC1, 0x20, 0x02]); // shl qword [rax], 2
            execute_helper::<false>(&mut ctx, &mut cpu, &insn);
            // The store itself always runs; only the chain epoch differs.
            assert_eq!(memory.read_u64(0x2000).unwrap(), 12);
            assert_eq!(ctx.exit_reason, None);
            if code_page {
                assert_eq!(ctx.epoch, STOPPED_EPOCH);
            } else {
                assert_eq!(ctx.epoch, 7);
            }
        }
    }

    #[test]
    fn helper_push_still_stops_the_epoch() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x3000, 0x20, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        let mut cpu = CpuState::new(0x1000, 0x3010);
        cpu.gpr[Register::Rax as usize] = 0xdead;
        let insn = decode_one(&[0x50]); // push rax
        execute_helper::<false>(&mut ctx, &mut cpu, &insn);
        assert_eq!(ctx.epoch, STOPPED_EPOCH);
        assert_eq!(cpu.gpr[Register::Rsp as usize], 0x3008);
        assert_eq!(memory.read_u64(0x3008).unwrap(), 0xdead);
    }

    #[test]
    fn guest_word_watch_samples_a_dbt_store_with_rip_and_teb() {
        const CHILD: &str = "XENORA_GUEST_WORD_WATCH_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // Interpreter construction records the baseline; the DBT path has
            // no construction hook, so the test records it before the store.
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(
                    0x2000,
                    8,
                    MemoryPermissions::READ_WRITE,
                    &2u64.to_le_bytes(),
                )
                .unwrap();
            crate::guest_word_watch::note_baseline(&memory);
            let mut ctx = ctx_for(&mut memory);
            let _at = GuestWordAt::enter(0x1a2b3c4, 0x7ff6c000);
            write_u64_helper(&mut ctx, 0x2000, 0);
            assert_eq!(ctx.exit_reason, None);
            return;
        }

        let child = "dbt::fast_load_probe_tests::guest_word_watch_samples_a_dbt_store_with_rip_and_teb";
        let run = |armed: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", child, "--nocapture"]).env(CHILD, "1");
            if armed {
                command.env("XENORA_GUEST_WORD_WATCH", "0x2000:u64");
            } else {
                command.env_remove("XENORA_GUEST_WORD_WATCH");
            }
            let output = command.output().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            eprint!("{stderr}");
            assert!(output.status.success(), "{stderr}");
            stderr
        };

        let armed = run(true);
        assert_eq!(
            armed
                .lines()
                .filter(|line| line.starts_with("[guest-word] va=0x2000"))
                .collect::<Vec<_>>(),
            vec![
                "[guest-word] va=0x2000 old=0x2 new=0x0 teb=0x7ff6c000 rip=0x1a2b3c4"
            ]
        );

        let disabled = run(false);
        assert!(!disabled.contains("[guest-word]"), "{disabled}");
    }

    #[test]
    fn shared_scalar_probes_count_accesses_even_without_scheduler_overlap() {
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x2000, 16, MemoryPermissions::READ_WRITE, &[0xff; 16])
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.shared = 1;
        ctx.profile_helpers = true;
        for size in [1, 2, 4, 8] {
            fast_store_probe(&mut ctx, 0x2001, 0x42, size);
            assert_eq!(fast_load_probe(&mut ctx, 0x2001, size), 0x42);
            assert_eq!(fast_load_probe(&mut ctx, 0x2001 + size, 1), 0xff);
        }
        assert_eq!(ctx.guest_memory_calls, 12);
        assert_eq!(ctx.fast_epoch, 0);
        assert_eq!(ctx.faulted, 0);
    }

    #[test]
    fn shared_page_probe_sees_snapshot_detach_and_checks_edges() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        memory.write_u64(base, 1).unwrap();
        memory.write_u64(base + 4092, 0x1122_3344_5566_7788).unwrap();
        let snapshot = memory.clone();
        let mut ctx = ctx_for(&mut memory);
        ctx.shared = 1;
        assert_eq!(fast_load_probe(&mut ctx, base, 8), 1);
        // SAFETY: no mapping mutations during this simulated native call.
        let shared = SharedMemory::new(unsafe { &*ctx.memory_ptr });
        shared.write_bytes(base, &9u64.to_le_bytes()).unwrap();
        assert_eq!(fast_load_probe(&mut ctx, base, 8), 9);
        assert_eq!(snapshot.read_u64(base), Ok(1));
        assert_eq!(fast_load_probe(&mut ctx, base + 4092, 8), 0x1122_3344_5566_7788);
        assert_eq!(fast_load_probe(&mut ctx, base + 4096, 4), 0x1122_3344);
        assert_eq!(fast_load_probe(&mut ctx, base + 8192, 8), 0);
        assert_eq!(ctx.faulted, 0);
    }

    #[test]
    fn shared_image_mirrors_keep_two_spans_only_in_the_live_epoch() {
        let mut memory = GuestMemory::new();
        for address in [0x2000, 0x4000, 0x6000] {
            memory
                .map_region_with_data(address, 16, MemoryPermissions::READ_EXECUTE, &[7; 16])
                .unwrap();
        }
        let mut ctx = ctx_for(&mut memory);
        ctx.shared = 1;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 1), 7);
        assert_eq!(fast_load_probe(&mut ctx, 0x4000, 1), 7);
        assert_eq!((ctx.fast_guest_base, ctx.fast_guest_base2), (0x4000, 0x2000));
        assert_eq!(ctx.fast_guest_end2, 0x2010);
        assert_eq!((ctx.fast_host_base | ctx.fast_host_base2) & FAST_WRITABLE_BIT, 0);
        ctx.epoch += 1;
        assert_eq!(fast_load_probe(&mut ctx, 0x6000, 1), 7);
        assert_eq!((ctx.fast_guest_end2, ctx.fast_host_base2), (0, 0));
    }

    #[test]
    fn shared_image_probe_only_mirrors_readable_immutable_bytes() {
        let mut memory = GuestMemory::new();
        memory.map_region_with_data(
            0x2000, 16, MemoryPermissions::READ_EXECUTE, &[1, 2, 3, 4],
        ).unwrap();
        memory.map_region(0x2010, 16, MemoryPermissions::READ_WRITE).unwrap();
        let mut ctx = ctx_for(&mut memory);
        ctx.shared = 1;
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 4), 0x04030201);
        assert_eq!(ctx.fast_epoch, ctx.epoch);
        assert_eq!((ctx.fast_guest_base, ctx.fast_guest_end), (0x2000, 0x2010));
        assert_eq!(ctx.fast_host_base & FAST_WRITABLE_BIT, 0);
        assert_eq!(fast_load_probe(&mut ctx, 0x2010, 4), 0);
        assert_eq!(ctx.fast_guest_end, 0x2010);
        let mut stopped = ctx_for(&mut memory);
        stopped.shared = 1;
        stopped.epoch = STOPPED_EPOCH;
        assert_eq!(fast_load_probe(&mut stopped, 0x2000, 1), 1);
        assert_eq!(stopped.fast_epoch, 0);
    }

    /// For writable memory the concurrent probes cache no inline span proof: the mirror
    /// stays cold (so every emitted inline check misses) while the access is
    /// still served correctly through the region-locked shared handle.
    #[test]
    fn concurrent_probe_serves_the_access_without_caching_a_span() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x2000,
                16,
                MemoryPermissions::READ_WRITE,
                &[0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0],
            )
            .unwrap();
        let mut ctx = ctx_for(&mut memory);
        {
            let _concurrent = crate::scheduler::ConcurrentOverride::set(true);
            assert_eq!(fast_load_probe(&mut ctx, 0x2000, 4), 0x4433_2211);
            fast_store_probe(&mut ctx, 0x2004, 0xaabb_ccdd, 4);
            assert_eq!(
                ctx.fast_epoch, 0,
                "the concurrent probe must not cache an inline proof"
            );
        }
        assert_eq!(memory.read_u32(0x2004).unwrap(), 0xaabb_ccdd);
        // The exclusive probe still caches, so the gate is what changed.
        let _exclusive = crate::scheduler::ConcurrentOverride::set(false);
        assert_eq!(fast_load_probe(&mut ctx, 0x2000, 4), 0x4433_2211);
        assert_ne!(ctx.fast_epoch, 0);
    }

    /// Opt-in timing for the chunked REP MOVS/STOS helper, which moves guest
    /// bytes through a fixed 512-byte stack buffer. Run in release on an idle
    /// host:
    ///
    /// ```text
    /// cargo test --release -p xenora-loader --lib rep_string_chunk_timing -- --ignored --nocapture
    /// ```
    ///
    /// Every sample is checked: the copy must move the seeded source word to
    /// the destination and exhaust RCX.
    #[test]
    #[ignore = "manual REP string timing run; release build on an otherwise idle host"]
    fn rep_string_chunk_timing() {
        use std::hint::black_box;
        use std::time::Instant;

        const LEN: u64 = 1 << 20;
        let samples = 9usize;
        let mut median = |label: &str, mut run: Box<dyn FnMut()>| {
            let mut timings = Vec::with_capacity(samples);
            for sample in 0..samples + 2 {
                let started = Instant::now();
                run();
                let elapsed = started.elapsed();
                if sample >= 2 {
                    timings.push(elapsed.as_nanos() as f64 / LEN as f64);
                }
            }
            timings.sort_by(f64::total_cmp);
            println!(
                "rep-string op={label} bytes={LEN} samples={samples} median_ns_per_byte={:.4}",
                timings[timings.len() / 2]
            );
        };

        for (label, code, size) in [
            ("movsb", &[0xF3, 0xA4][..], 1u64),
            ("movsq", &[0xF3, 0x48, 0xA5][..], 8),
        ] {
            let insn = decode_one(code);
            median(
                label,
                Box::new(move || {
                    let mut memory = GuestMemory::new();
                    memory
                        .map_region(0x10_0000, LEN as usize, MemoryPermissions::READ_WRITE)
                        .unwrap();
                    memory
                        .map_region(0x30_0000, LEN as usize, MemoryPermissions::READ_WRITE)
                        .unwrap();
                    memory.write_u64(0x10_0000, 0x0123_4567_89AB_CDEF).unwrap();
                    let mut cpu = CpuState::new(0x1000, 0);
                    cpu.gpr[Register::Rsi as usize] = 0x10_0000;
                    cpu.gpr[Register::Rdi as usize] = 0x30_0000;
                    cpu.gpr[Register::Rcx as usize] = LEN / size;
                    let mut ctx = ctx_for(&mut memory);
                    move_rep_string(&mut ctx, u64::MAX, &mut cpu, &mut memory, &insn).unwrap();
                    assert_eq!(cpu.gpr[Register::Rcx as usize], 0);
                    assert_eq!(memory.read_u64(0x30_0000).unwrap(), 0x0123_4567_89AB_CDEF);
                    black_box(&memory);
                }),
            );
        }

        let insn = decode_one(&[0xF3, 0x48, 0xAB]); // rep stosq
        median(
            "stosq",
            Box::new(move || {
                let mut memory = GuestMemory::new();
                memory
                    .map_region(0x30_0000, LEN as usize, MemoryPermissions::READ_WRITE)
                    .unwrap();
                let mut cpu = CpuState::new(0x1000, 0);
                cpu.gpr[Register::Rax as usize] = 0xA5A5_A5A5_A5A5_A5A5;
                cpu.gpr[Register::Rdi as usize] = 0x30_0000;
                cpu.gpr[Register::Rcx as usize] = LEN / 8;
                let mut ctx = ctx_for(&mut memory);
                move_rep_string(&mut ctx, u64::MAX, &mut cpu, &mut memory, &insn).unwrap();
                assert_eq!(cpu.gpr[Register::Rcx as usize], 0);
                assert_eq!(memory.read_u64(0x30_0000).unwrap(), 0xA5A5_A5A5_A5A5_A5A5);
                black_box(&memory);
            }),
        );
    }
}

#[cfg(test)]
mod monitor_park_tests {
    use super::{MONITOR_PARK_BACKSTOP, monitor_park_timeout};
    use std::time::Duration;

    /// AMD APM Vol. 3, MWAITX: ECX[1] enables the EBX timer; a zero EBX with
    /// ECX[1] set is the same as no timer, so neither case invents a guest
    /// deadline - only the safety backstop bounds the park.
    #[test]
    fn a_zero_or_disabled_timer_invents_no_guest_timeout() {
        assert_eq!(monitor_park_timeout(0, 1_000), MONITOR_PARK_BACKSTOP);
        assert_eq!(monitor_park_timeout(2, 0), MONITOR_PARK_BACKSTOP);
        assert_eq!(monitor_park_timeout(0, 0), MONITOR_PARK_BACKSTOP);
    }

    /// An enabled nonzero timer is an upper bound in nanoseconds, capped by
    /// the backstop so one park stays bounded.
    #[test]
    fn an_enabled_timer_bounds_the_park() {
        assert_eq!(monitor_park_timeout(2, 500), Duration::from_nanos(500));
        assert_eq!(monitor_park_timeout(2, u32::MAX), MONITOR_PARK_BACKSTOP);
        // ECX[0] (interrupt break) does not change the bound.
        assert_eq!(monitor_park_timeout(3, 500), Duration::from_nanos(500));
    }
}
